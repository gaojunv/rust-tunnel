use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::Duration;

fn timing() -> MigrateTiming {
    MigrateTiming {
        first_delay: Duration::ZERO,
        retry_backoff: Vec::new(),
        // 既有用例都只看「一次尝试」的语义；显式给 1，避免将来默认值变动把它们变成重试用例。
        max_attempts: 1,
        establish_timeout: Duration::from_secs(1),
        state_timeout: Duration::from_secs(2),
    }
}

/// 写方向切换必须**原样保序**：屏障之前的字节留在旧流，之后的字节去新流。
#[tokio::test]
async fn write_switch_routes_bytes_to_the_active_stream() {
    let (old_app, mut old_peer) = tokio::io::duplex(1024);
    let (mut wrapper, handle) = MigratableDuplex::new(Box::new(old_app), Role::Controller);

    wrapper.write_all(b"before").await.unwrap();
    let mut buf = [0u8; 6];
    old_peer.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"before");

    let (new_app, mut new_peer) = tokio::io::duplex(1024);
    handle.want(1);
    handle
        .install_pending(1, Box::new(new_app), TransportPath::Punch, None)
        .unwrap();
    assert!(handle.activate_write(1), "已装好的流必须能激活");

    wrapper.write_all(b"after").await.unwrap();
    let mut buf = [0u8; 5];
    new_peer.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"after");
    // 旧流不再收到任何字节。
    let mut extra = [0u8; 1];
    assert!(
        tokio::time::timeout(Duration::from_millis(50), old_peer.read(&mut extra))
            .await
            .is_err(),
        "切换后旧流不应再收到写入"
    );
}

/// 读方向切换同样必须保序。
#[tokio::test]
async fn read_switch_pulls_bytes_from_the_active_stream() {
    let (old_app, mut old_peer) = tokio::io::duplex(1024);
    let (mut wrapper, handle) = MigratableDuplex::new(Box::new(old_app), Role::Controlled);

    old_peer.write_all(b"left").await.unwrap();
    let mut buf = [0u8; 4];
    wrapper.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"left");

    let (new_app, mut new_peer) = tokio::io::duplex(1024);
    handle.want(1);
    handle
        .install_pending(1, Box::new(new_app), TransportPath::Punch, None)
        .unwrap();
    assert!(handle.activate_read(1));

    new_peer.write_all(b"right").await.unwrap();
    let mut buf = [0u8; 5];
    wrapper.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"right");
}

/// 没有登记过 attempt 就 install，必须被拒（防止陈旧的建立任务污染新尝试）。
#[test]
fn install_without_want_is_rejected() {
    let (app, _peer) = tokio::io::duplex(16);
    let (_wrapper, handle) = MigratableDuplex::new(Box::new(app), Role::Controller);
    let (new_app, _new_peer) = tokio::io::duplex(16);
    assert_eq!(
        handle.install_pending(1, Box::new(new_app), TransportPath::Punch, None),
        Err(MigrateInstallError::NotWanted)
    );
}

/// 没有 pending 时激活返回 false（调用方据此判定为故障，而不是静默继续）。
#[test]
fn activate_without_pending_reports_false() {
    let (app, _peer) = tokio::io::duplex(16);
    let (_wrapper, handle) = MigratableDuplex::new(Box::new(app), Role::Controller);
    assert!(!handle.activate_read(1));
    assert!(!handle.activate_write(1));
}

fn assert_actions(actions: &[MigrateAction], f: impl Fn(&MigrateAction) -> bool, what: &str) {
    assert!(actions.iter().any(f), "缺少动作：{what}；实得 {actions:?}");
}

#[test]
fn controller_happy_path_commits_then_reports() {
    let mut m = MigrateMachine::new(Role::Controller, timing());
    let now = Instant::now();

    let a = m.on_tick(now);
    assert_actions(
        &a,
        |x| {
            matches!(
                x,
                MigrateAction::Send(SessionMessage::PathMigratePrepare { attempt: 1 })
            )
        },
        "Prepare",
    );
    // 建立必须与 Prepare **同时**发起，否则真机上两端互等（见 `start_attempt` 的注释）。
    assert_actions(
        &a,
        |x| matches!(x, MigrateAction::SpawnEstablish(1)),
        "SpawnEstablish",
    );

    // 本端建立完成、但对端还没 Ready：**不得**发 Freeze（对端可能还没装好新流）。
    let a = m.on_event(
        MigrateEvent::Established {
            attempt: 1,
            path: TransportPath::Punch,
        },
        now,
    );
    assert!(a.is_empty(), "对端未就绪前不得提交");

    // 对端 Ready：两个条件齐了，提交。
    let a = m
        .on_message(&SessionMessage::PathMigrateReady { attempt: 1 }, now)
        .unwrap_or_default();
    assert_actions(
        &a,
        |x| {
            matches!(
                x,
                MigrateAction::Send(SessionMessage::PathFreeze { attempt: 1 })
            )
        },
        "Freeze",
    );

    let a = m
        .on_message(&SessionMessage::PathFrozen { attempt: 1 }, now)
        .unwrap_or_default();
    assert_actions(
        &a,
        |x| matches!(x, MigrateAction::ActivateRead(1)),
        "ActivateRead",
    );
    assert_actions(
        &a,
        |x| {
            matches!(
                x,
                MigrateAction::Send(SessionMessage::PathCommit { attempt: 1 })
            )
        },
        "Commit",
    );

    let a = m.on_event(MigrateEvent::WriteActivated { attempt: 1 }, now);
    assert_actions(
        &a,
        |x| matches!(x, MigrateAction::ReportPath(TransportPath::Punch)),
        "ReportPath",
    );
    assert!(m.is_done());
}

#[test]
fn controlled_happy_path_reports_only_after_commit() {
    let now = Instant::now();
    let mut m = MigrateMachine::new(Role::Controlled, timing());

    let a = m
        .on_message(&SessionMessage::PathMigratePrepare { attempt: 1 }, now)
        .unwrap_or_default();
    assert_actions(
        &a,
        |x| matches!(x, MigrateAction::SpawnEstablish(1)),
        "SpawnEstablish",
    );

    let a = m.on_event(
        MigrateEvent::Established {
            attempt: 1,
            path: TransportPath::Punch,
        },
        now,
    );
    assert_actions(
        &a,
        |x| {
            matches!(
                x,
                MigrateAction::Send(SessionMessage::PathMigrateReady { attempt: 1 })
            )
        },
        "Ready",
    );

    let a = m
        .on_message(&SessionMessage::PathFreeze { attempt: 1 }, now)
        .unwrap_or_default();
    assert_actions(
        &a,
        |x| {
            matches!(
                x,
                MigrateAction::Send(SessionMessage::PathFrozen { attempt: 1 })
            )
        },
        "Frozen",
    );

    // 本地写激活不改变状态，也不上报路径。
    let a = m.on_event(MigrateEvent::WriteActivated { attempt: 1 }, now);
    assert!(a.is_empty());

    let a = m
        .on_message(&SessionMessage::PathCommit { attempt: 1 }, now)
        .unwrap_or_default();
    assert_actions(
        &a,
        |x| matches!(x, MigrateAction::ActivateRead(1)),
        "ActivateRead",
    );
    assert_actions(
        &a,
        |x| matches!(x, MigrateAction::ReportPath(TransportPath::Punch)),
        "ReportPath",
    );
    assert!(m.is_done());
}

/// 提交点之前失败：清 pending + 发 Abort，且**绝不激活任何方向**。
#[test]
fn failure_before_freeze_aborts_without_activation() {
    let mut m = MigrateMachine::new(Role::Controller, timing());
    let now = Instant::now();
    m.on_tick(now);

    let a = m.on_event(
        MigrateEvent::EstablishFailed {
            attempt: 1,
            reason: "打洞失败".to_owned(),
        },
        now,
    );
    assert_actions(
        &a,
        |x| matches!(x, MigrateAction::ClearPending(1)),
        "ClearPending",
    );
    assert_actions(
        &a,
        |x| matches!(x, MigrateAction::Send(SessionMessage::PathAbort { .. })),
        "Abort",
    );
    assert!(
        !a.iter()
            .any(|x| matches!(x, MigrateAction::ActivateRead(_))),
        "失败绝不能激活读方向"
    );
    assert!(m.is_idle());
}

/// 提交点之后超时：只能按会话故障处理，**绝不回滚**。
#[test]
fn deadline_after_commit_is_fatal() {
    let mut m = MigrateMachine::new(Role::Controller, timing());
    let now = Instant::now();
    m.on_tick(now);
    m.on_message(&SessionMessage::PathMigrateReady { attempt: 1 }, now);
    m.on_event(
        MigrateEvent::Established {
            attempt: 1,
            path: TransportPath::Punch,
        },
        now,
    );

    let later = now + Duration::from_secs(3);
    let a = m.on_tick(later);
    assert_actions(&a, |x| matches!(x, MigrateAction::Fatal(_)), "Fatal");
    assert!(
        !a.iter()
            .any(|x| matches!(x, MigrateAction::ClearPending(_))),
        "提交点之后不能回滚"
    );
}

/// 提交点之后收到 Abort：忽略（两端可能已经各切了一个方向）。
#[test]
fn abort_after_commit_is_ignored() {
    let mut m = MigrateMachine::new(Role::Controller, timing());
    let now = Instant::now();
    m.on_tick(now);
    m.on_message(&SessionMessage::PathMigrateReady { attempt: 1 }, now);
    m.on_event(
        MigrateEvent::Established {
            attempt: 1,
            path: TransportPath::Punch,
        },
        now,
    );
    let a = m
        .on_message(
            &SessionMessage::PathAbort {
                attempt: 1,
                reason: "对端放弃".to_owned(),
            },
            now,
        )
        .unwrap_or_default();
    assert!(a.is_empty(), "提交点之后的 Abort 必须被忽略");
}

/// 退避序列必须逐级取表、用尽后按 `max_attempts` 停下；手动触发**不消耗**自动次数。
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "一条连续的时间线：逐次失败推进时钟、校验退避档位，再验证手动触发不消耗自动次数，断开后状态无法复用"
)]
fn retry_backoff_sequence_and_attempt_cap() {
    let mut m = MigrateMachine::new(
        Role::Controller,
        MigrateTiming {
            first_delay: Duration::ZERO,
            retry_backoff: vec![Duration::from_secs(10), Duration::from_secs(20)],
            max_attempts: 3,
            establish_timeout: Duration::from_secs(1),
            state_timeout: Duration::from_secs(2),
        },
    );
    let t0 = Instant::now();

    // 第 1 次（自动）→ 失败 → 退避第 1 项 10s。
    let a = m.on_tick(t0);
    assert_actions(
        &a,
        |x| {
            matches!(
                x,
                MigrateAction::Send(SessionMessage::PathMigratePrepare { attempt: 1 })
            )
        },
        "第 1 次 Prepare",
    );
    let t1 = t0 + Duration::from_millis(5);
    m.on_event(
        MigrateEvent::EstablishFailed {
            attempt: 1,
            reason: "第一次失败".to_owned(),
        },
        t1,
    );
    assert_eq!(
        m.next_attempt_at(),
        Some(t1 + Duration::from_secs(10)),
        "第 1 次退避 10s"
    );

    // 第 2 次 → 失败 → 退避第 2 项 20s。
    let t2 = t1 + Duration::from_secs(10);
    let a = m.on_tick(t2);
    assert_actions(
        &a,
        |x| {
            matches!(
                x,
                MigrateAction::Send(SessionMessage::PathMigratePrepare { attempt: 2 })
            )
        },
        "第 2 次 Prepare",
    );
    let t3 = t2 + Duration::from_millis(5);
    m.on_event(
        MigrateEvent::EstablishFailed {
            attempt: 2,
            reason: "第二次失败".to_owned(),
        },
        t3,
    );
    assert_eq!(
        m.next_attempt_at(),
        Some(t3 + Duration::from_secs(20)),
        "第 2 次退避 20s"
    );

    // 第 3 次（用掉最后一个自动名额）→ 失败 → 没有任何后续尝试。
    let t4 = t3 + Duration::from_secs(20);
    let a = m.on_tick(t4);
    assert_actions(
        &a,
        |x| {
            matches!(
                x,
                MigrateAction::Send(SessionMessage::PathMigratePrepare { attempt: 3 })
            )
        },
        "第 3 次 Prepare",
    );
    let t5 = t4 + Duration::from_millis(5);
    m.on_event(
        MigrateEvent::EstablishFailed {
            attempt: 3,
            reason: "第三次失败".to_owned(),
        },
        t5,
    );
    assert_eq!(
        m.next_attempt_at(),
        None,
        "达到 max_attempts 后不应再排自动尝试"
    );
    assert!(m.is_idle());
    // 再 tick 多远都不会再发 Prepare。
    assert!(m.on_tick(t5 + Duration::from_secs(3600)).is_empty());

    // 手动触发：不受上限约束，attempt 号继续递增。
    let a = m.force_start(t5 + Duration::from_secs(1));
    assert_actions(
        &a,
        |x| {
            matches!(
                x,
                MigrateAction::Send(SessionMessage::PathMigratePrepare { attempt: 4 })
            )
        },
        "手动 Prepare（attempt 4）",
    );
    // 手动这次失败后同样不得排自动尝试（它没有消耗名额，但名额本来就已经用尽）。
    let t6 = t5 + Duration::from_secs(2);
    m.on_event(
        MigrateEvent::EstablishFailed {
            attempt: 4,
            reason: "手动失败".to_owned(),
        },
        t6,
    );
    assert_eq!(m.next_attempt_at(), None, "手动尝试失败不应排自动重试");
}

/// `Establishing` 的超时必须用 `establish_timeout`（信令 + 握手预算），不是消息往返的 2s。
///
/// 回归用例：两者混用时，真实链路上任何超过 2s 的建立（打洞预算 3s、直连 3s 连接 + 2s
/// 前导）都会被状态机提前 abort，建立任务事后 `install_pending` 得到 `NotWanted`——迁移
/// **永远**失败，而且每次失败都要等一整段退避。
#[test]
fn establishing_uses_the_establish_budget() {
    let mut m = MigrateMachine::new(
        Role::Controller,
        MigrateTiming {
            first_delay: Duration::ZERO,
            retry_backoff: vec![Duration::from_secs(10)],
            max_attempts: 3,
            establish_timeout: Duration::from_secs(5),
            state_timeout: Duration::from_secs(2),
        },
    );
    let t0 = Instant::now();
    m.on_tick(t0); // → Establishing（Prepare + 建立同时发起）
    let t1 = t0 + Duration::from_millis(100);
    m.on_message(&SessionMessage::PathMigrateReady { attempt: 1 }, t1); // → Establishing

    // 超过 `state_timeout`(2s) 但仍在 `establish_timeout`(5s) 内：必须继续等，不得 abort。
    let mid = t1 + Duration::from_secs(3);
    let a = m.on_tick(mid);
    assert!(a.is_empty(), "建立预算内不得有任何动作（实得 {a:?}）");

    // 超过建立预算：按「提交点之前」的规则安全放弃。
    let late = t1 + Duration::from_secs(5) + Duration::from_millis(1);
    let a = m.on_tick(late);
    assert_actions(
        &a,
        |x| matches!(x, MigrateAction::Send(SessionMessage::PathAbort { .. })),
        "建立超时后 Abort",
    );
    assert_actions(
        &a,
        |x| matches!(x, MigrateAction::ClearPending(1)),
        "ClearPending",
    );
    assert!(m.is_idle());
}

/// 被控端收到过期的 attempt：回 Abort，且不启动建立任务。
#[test]
fn controlled_rejects_stale_attempt() {
    let now = Instant::now();
    let mut m = MigrateMachine::new(Role::Controlled, timing());
    m.on_message(&SessionMessage::PathMigratePrepare { attempt: 5 }, now);
    let a = m
        .on_message(&SessionMessage::PathMigratePrepare { attempt: 5 }, now)
        .unwrap_or_default();
    assert_actions(
        &a,
        |x| matches!(x, MigrateAction::Send(SessionMessage::PathAbort { .. })),
        "Abort",
    );
}
