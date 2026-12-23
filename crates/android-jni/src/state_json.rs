//! 状态/显示器列表的 JSON 序列化（契约 §3、§5）。
//!
//! 纯函数：只依赖 `rust-tunnel-controller-core` 与 `rust-tunnel-remote` 的类型，
//! 不触碰 JNI，故可在主机上完整单测。
//!
//! # 字段口径
//!
//! 除契约 §5 的最小字段集外，本模块还追加了 `peers`（在线客户端列表，含 `name`/`platform`/
//! `quality`、`latency_ms`、`codec`、`session_id`、`capability`、
//! `connected`。
//!
//! **会话模式与文件传输字段**：`mode`（`control|view_only|file_transfer`，无活跃会话为
//! `null`）、`remote_dir`、`remote_entries`、`transfers`、`transfer_note` 取自聚合快照的
//! `active` 与引擎 `RemoteUiState`，供 Kotlin 展示会话模式与文件浏览/传输进度。
//!
//! **压测监控字段**（2026-12）：控制器侧解码/端到端读数与被控端编码侧读数一并序列化，供
//! Android 的 `StatsRecorder` 每秒写进 CSV——没有这些字段时，「延迟高」只能看到心跳 RTT，
//! 无法区分是采集/编码慢、链路排队、还是本机解码慢。字段全部为 `Option`，无会话时为 `null`，
//! 不影响既有 UI（Kotlin 侧按契约忽略未知字段）。
//!
//! **`fps` 的口径**：`fps` 是**实测上屏更新率**（本秒解码完成交给 sink 的整帧数
//! `decode_frames` + 已应用补丁批数 `decode_patches`），不是控制器设置的帧率上限；后者单独
//! 放在 `target_fps`（来自 `snap.frame_rate`）。旧实现把 `fps` 直接填成 `frame_rate`，Android
//! HUD 的「实测帧率」因此永远显示 30/60。
//!
//! **`encode_*` 的回退**：Android 控制器不会收到进程内的 `SessionStats::Encode`（那只有被控端
//! 本机 UI 有），编码侧读数实际来自线上 `HostStats`。因此 `encode_ms` / `capture_us` /
//! `encode_fps` / `encode_kbps` / `keyframes` / `idr_bytes` / `changed_permille` 在
//! `remote.encode_*` 为空时回退到 `host.*`，避免 Android 状态 JSON 与 CSV 的 `encode_*` 列恒空。
//!
//! # 与原型的差异（有意为之）
//!
//! - `session` 取 `none|awaiting_approval|connecting|active|ended`。控制器内部的
//!   `Connecting`（已批准、正在建数据面）单独用 `connecting` 表示——若折算成
//!   `awaiting_approval`，用户在批准之后仍会看到「等待被控端确认」，与事实不符。
//! - `connection` 的 `Idle` / `Stopped` 都折算为 `disconnected`（契约只有四个值）。
//! - `kbps` 恒为数字：尚无样本时为 `0`（而非 `null`），方便 Kotlin 直接显示。

use rust_tunnel_common::RemoteMode;
use rust_tunnel_controller_core::{ConnectionState, ControllerSnapshot, SessionPhase};
use rust_tunnel_remote::{
    CodecId, DisplayInfo, QualityPreset, RemoteUiState, SessionRole, SessionState,
    TransferDirection, TransportPath,
};
use serde_json::{json, Value};

/// 最近一帧「解码完成 → swap 返回」耗时（微秒）。Android 渲染线程持续更新；主机单测恒 0。
#[cfg(target_os = "android")]
fn last_present_us() -> u32 {
    crate::render::last_present_us()
}

#[cfg(not(target_os = "android"))]
fn last_present_us() -> u32 {
    0
}

/// 最近一帧远端画面的几何信息（由 [`FrameSink`](rust_tunnel_remote::FrameSink) 更新）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct FrameGeometry {
    /// 远端画面宽度（像素）。
    pub(crate) width: u32,
    /// 远端画面高度（像素）。
    pub(crate) height: u32,
    /// 当前画面来源显示器编号。
    pub(crate) display: u32,
}

/// 构造 `nativeSnapshot` / `onState` 的状态 JSON。
///
/// 参数：
/// - `snap`：宿主聚合快照（连接/会话/在线列表）；
/// - `remote`：引擎原始状态（补 `selected_display`、`recv_kbps`、`audio_available` 等快照外的读数）；
/// - `frame`：最近一帧远端画面的尺寸（`onFrameInfo` 的同一份数据）；
/// - `target`：最近一次 `nativeConnect` 的目标客户端名（无活动会话时用作 `target`）。
#[expect(
    clippy::too_many_lines,
    reason = "状态 JSON 一次性序列化契约字段与压测监控字段；拆成多个构造函数反而会让字段口径分散"
)]
#[must_use]
pub(crate) fn state_json(
    snap: &ControllerSnapshot,
    remote: &RemoteUiState,
    frame: FrameGeometry,
    target: &str,
) -> String {
    let (width, height) = if frame.width == 0 || frame.height == 0 {
        // 还没出帧时回落到协商出的编码尺寸（也是逻辑「远端画面尺寸」）。
        remote.encode_dims.unwrap_or((0, 0))
    } else {
        (frame.width, frame.height)
    };

    let active_target = snap
        .active
        .as_ref()
        .map(|active| active.peer_name.clone())
        .filter(|name| !name.is_empty());
    let session_id = snap.active.as_ref().map(|active| active.session_id.clone());

    let peers: Vec<Value> = snap
        .peers
        .iter()
        .map(|peer| {
            let name = if peer.display_name.trim().is_empty() {
                peer.client_name.clone()
            } else {
                peer.display_name.clone()
            };
            json!({
                "name": name,
                "display_name": peer.display_name,
                "client_name": peer.client_name,
                "platform": peer.platform,
                "displays": peer.displays,
            })
        })
        .collect();

    // 会话模式（无活跃会话时为 null）：Kotlin 据此区分控制 / 仅观看 / 仅文件传输。
    let mode = snap.active.as_ref().map(|active| mode_str(active.mode));

    // 全部活动会话摘要（多开切换条用）：按 `started_at_ms` 升序，`focused` 标出焦点会话；
    // 没有会话时为空数组。会话级读数（`fps`/`kbps`/`mode` 等）仍只属于焦点会话。
    let sessions: Vec<Value> = snap
        .sessions
        .iter()
        .map(|session| {
            json!({
                "session_id": session.session_id,
                "peer_name": session.peer_name,
                "peer_client": session.peer_client,
                "peer_platform": session.peer_platform,
                "role": session_role_str(session.role),
                "mode": mode_str(session.mode),
                "state": session_state_str(session.state),
                "started_at_ms": session.started_at_ms,
                "latency_ms": session.latency_ms,
                "transport": session.transport.map(path_str),
                "focused": session.focused,
            })
        })
        .collect();

    // 文件浏览器当前目录项（虚拟路径；`path` 已含目录前缀，根目录项为空串）。
    let remote_entries: Vec<Value> = remote
        .remote_entries
        .iter()
        .map(|entry| {
            json!({
                "name": entry.name,
                "path": entry.path,
                "is_dir": entry.is_dir,
                "size": entry.size,
                "modified_ms": entry.modified_ms,
            })
        })
        .collect();

    // 在途/刚结束的传输进度（`total == 0` 表示总大小未知）。
    let transfers: Vec<Value> = remote
        .transfers
        .iter()
        .map(|transfer| {
            json!({
                "id": transfer.id,
                "name": transfer.name,
                "direction": direction_str(transfer.direction),
                "done": transfer.done,
                "total": transfer.total,
            })
        })
        .collect();

    // 被控端整机遥测（协议 v8 的 `HostStats`）：控制器侧收到的唯一一份「主机侧」读数，
    // 压测时用它判断「帧率上不去」是采集/编码慢、还是出站队列背压。
    let host = remote.host.as_ref();
    // 实测上屏更新率 = 解出并交给 sink 的整帧数 + 已应用补丁批数（补丁模式下几乎全是后者）。
    let measured_fps = remote
        .decode_frames
        .unwrap_or(0)
        .saturating_add(remote.decode_patches.unwrap_or(0));
    // 上屏耗时：0 = 尚无样本（新会话已 reset）。真值毫秒为 0（亚毫秒 swap）时仍输出 0。
    let raw_present = last_present_us();
    let present_ms = (raw_present > 0).then_some(raw_present / 1000);
    // 编码侧读数：被控端本机 UI 走 SessionStats::Encode；Android 控制器只有 HostStats，故回退。
    let encode_ms = remote.encode_ms.or(host.map(|h| h.encode_ms));
    let capture_us = remote.encode_capture_us.or(host.map(|h| h.capture_us));
    let encode_fps = remote.encode_fps.or(host.map(|h| h.fps));
    let encode_kbps = remote.encode_kbps.or(host.map(|h| h.bitrate_kbps));
    let keyframes = remote.encode_keyframes.or(host.map(|h| h.keyframes));
    let idr_bytes = remote.encode_idr_bytes.or(host.map(|h| h.idr_bytes));
    let changed_permille = remote
        .encode_changed_permille
        .or(host.map(|h| h.changed_permille));
    let encode_dims = remote
        .encode_dims
        .or_else(|| host.map(|h| (h.encode_width, h.encode_height)));
    let value = json!({
        "connection": connection_str(&snap.connection),
        "session": session_str(snap.phase),
        "target": active_target.unwrap_or_else(|| target.to_owned()),
        "reason": snap.session_end.as_ref().map(|(_, end)| end.reason.clone()),
        "remote_width": width,
        "remote_height": height,
        "display": remote.selected_display,
        // 实测上屏更新帧率（整帧 + 补丁批）；控制器设置的帧率上限见 target_fps。
        "fps": measured_fps,
        // 控制器设置的帧率上限（30 / 60），与实测 fps 区分，工具条选中态用它同步。
        "target_fps": snap.frame_rate,
        "kbps": remote.recv_kbps.unwrap_or(0),
        "path": snap.transport.map(path_str),
        "audio_available": remote.audio_available,
        "error": snap.last_error,
        "peers": peers,
        // 多开：全部活动会话摘要（新增字段；旧键语义不变，仍指焦点会话）。
        "sessions": sessions,
        "quality": quality_str(snap.quality),
        "latency_ms": snap.latency_ms,
        "codec": snap.codec.map(codec_str),
        "session_id": session_id,
        "capability": snap.capability,
        "connected": snap.is_connected(),
        // ── 会话模式与文件传输 ──
        // 会话模式：control / view_only / file_transfer；无活跃会话时为 null。
        "mode": mode,
        // 文件浏览器当前虚拟路径（默认空串 = 尚未浏览）与目录项列表。
        "remote_dir": remote.remote_dir,
        "remote_entries": remote_entries,
        // 在途传输进度（id 用于 nativeCancelTransfer）与最近一次结果提示（成功落盘路径或失败原因）。
        "transfers": transfers,
        "transfer_note": remote.transfer_note,
        // ── 压测监控（控制器侧） ──
        // 解码耗时 / 端到端用 0 表示「尚无样本 / 时钟偏差未知」，JSON 里转成 null 让 UI 显示 —
        // 而非「0 ms」。
        "decode_ms": remote.decode_ms.filter(|ms| *ms > 0),
        "e2e_ms": remote.e2e_ms.filter(|ms| *ms > 0),
        // 解码完成 → EGL swap 返回（各渲染路径都在 swap 后写入；无样本为 null）。
        "present_ms": present_ms,
        "jitter_ms": remote.jitter_ms,
        "decode_frames": remote.decode_frames,
        "decode_dropped": remote.decode_dropped,
        "decode_packets": remote.decode_packets,
        "decode_patches": remote.decode_patches,
        "decode_backlog": remote.decode_backlog,
        "decode_hardware": remote.decode_hardware,
        "decode_backend": remote.decode_backend,
        "clock_offset_us": remote.clock_offset_us,
        // ── 压测监控（被控端编码侧；Encode 事件优先，控制器侧回退到 HostStats） ──
        "encode_width": encode_dims.map(|(w, _)| w),
        "encode_height": encode_dims.map(|(_, h)| h),
        "encode_ms": encode_ms,
        "capture_us": capture_us,
        "encode_fps": encode_fps,
        "encode_kbps": encode_kbps,
        "keyframes": keyframes,
        "idr_bytes": idr_bytes,
        "changed_permille": changed_permille,
        // ── 压测监控（可靠层，仅 UDP 打洞路径有值） ──
        "transport_rto": remote.transport_stats.as_ref().map(|s| s.rto),
        "transport_fast_retransmit": remote.transport_stats.as_ref().map(|s| s.fast_retransmit),
        "transport_out_of_order": remote.transport_stats.as_ref().map(|s| s.out_of_order),
        // ── 被控端整机遥测（HostStats） ──
        "host_capture": host.map(|h| h.capture_backend.clone()),
        "host_encoder": host.map(|h| h.encoder_backend.clone()),
        "host_gpu_capture": host.map(|h| h.gpu_capture),
        "host_gpu_encode": host.map(|h| h.gpu_encode),
        "host_native": host.map(|h| h.native_resolution),
        "host_capture_us": host.map(|h| h.capture_us),
        "host_encode_ms": host.map(|h| h.encode_ms),
        "host_fps": host.map(|h| h.fps),
        "host_sent_kbps": host.map(|h| h.sent_kbps),
        "host_bitrate_kbps": host.map(|h| h.bitrate_kbps),
        "host_skipped": host.map(|h| h.skipped),
        "host_keyframes": host.map(|h| h.keyframes),
        "host_idr_bytes": host.map(|h| h.idr_bytes),
        "host_changed_permille": host.map(|h| h.changed_permille),
        "host_patch_mode": host.map(|h| h.patch_mode),
        "host_out_queue_depth": host.map(|h| h.out_queue_depth),
        "host_out_queue_skips": host.map(|h| h.out_queue_skips),
        "host_display_width": host.map(|h| h.display_width),
        "host_display_height": host.map(|h| h.display_height),
        "host_encode_width": host.map(|h| h.encode_width),
        "host_encode_height": host.map(|h| h.encode_height),
    });
    value.to_string()
}

/// 构造 `onDisplays` 的显示器列表 JSON（契约 §3）。
#[must_use]
pub(crate) fn displays_json(displays: &[DisplayInfo]) -> String {
    let list: Vec<Value> = displays
        .iter()
        .map(|display| {
            json!({
                "id": display.id,
                "width": display.width,
                "height": display.height,
                "primary": display.primary,
                "name": display.name,
            })
        })
        .collect();
    Value::Array(list).to_string()
}

/// 连接状态 → 契约取值。
fn connection_str(state: &ConnectionState) -> &'static str {
    match state {
        ConnectionState::Connected => "connected",
        ConnectionState::Connecting => "connecting",
        ConnectionState::Rejected { .. } => "rejected",
        // `Disconnected` 是退避重连中；`Idle`/`Stopped` 对 UI 而言同样是「没有连接」。
        ConnectionState::Disconnected { .. } | ConnectionState::Idle | ConnectionState::Stopped => {
            "disconnected"
        }
    }
}

/// 会话阶段 → 契约取值。
fn session_str(phase: SessionPhase) -> &'static str {
    match phase {
        SessionPhase::Idle => "none",
        SessionPhase::AwaitingApproval => "awaiting_approval",
        SessionPhase::Connecting => "connecting",
        SessionPhase::Active => "active",
        SessionPhase::Ended => "ended",
    }
}

/// 画质档位 → 字符串。
fn quality_str(preset: QualityPreset) -> &'static str {
    match preset {
        QualityPreset::Smooth => "smooth",
        QualityPreset::Balanced => "balanced",
        QualityPreset::Hd => "hd",
        QualityPreset::Native => "native",
    }
}

/// 数据面路径 → 字符串。
fn path_str(path: TransportPath) -> &'static str {
    match path {
        TransportPath::Direct => "direct",
        TransportPath::Relay => "relay",
        TransportPath::Punch => "punch",
    }
}

/// codec → 字符串。
fn codec_str(codec: CodecId) -> &'static str {
    match codec {
        CodecId::Vp9 => "vp9",
        CodecId::H264 => "h264",
        CodecId::H265 => "h265",
    }
}

/// 会话角色 → 字符串（`controller` = 本端控制方，Android 控制端恒为此值）。
fn session_role_str(role: SessionRole) -> &'static str {
    match role {
        SessionRole::Controller => "controller",
        SessionRole::Controlled => "controlled",
    }
}

/// 会话生命周期状态 → 字符串。
fn session_state_str(state: SessionState) -> &'static str {
    match state {
        SessionState::Negotiating => "negotiating",
        SessionState::Connecting => "connecting",
        SessionState::Active => "active",
        SessionState::Ended => "ended",
    }
}

/// 会话模式 → 契约取值。
fn mode_str(mode: RemoteMode) -> &'static str {
    match mode {
        RemoteMode::Control => "control",
        RemoteMode::ViewOnly => "view_only",
        RemoteMode::FileTransfer => "file_transfer",
    }
}

/// 传输方向 → 契约取值。
fn direction_str(direction: TransferDirection) -> &'static str {
    match direction {
        TransferDirection::Download => "download",
        TransferDirection::Upload => "upload",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_tunnel_common::{RemoteMode, RemotePeerInfo};
    use rust_tunnel_controller_core::LoopPhase;
    use rust_tunnel_remote::{
        ActiveSessionInfo, CodecId, FileEntry, SessionEnd, SessionRole, SessionState,
        SessionSummary, TransferProgress, TransportPath,
    };

    fn snapshot_default() -> ControllerSnapshot {
        ControllerSnapshot {
            connection: ConnectionState::Connected,
            phase: SessionPhase::Idle,
            active: None,
            sessions: Vec::new(),
            session_end: None,
            last_error: None,
            peers: Vec::new(),
            quality: QualityPreset::Balanced,
            frame_rate: 30,
            latency_ms: None,
            self_platform: "android".into(),
            capability: true,
            transport: None,
            codec: None,
        }
    }

    fn parse(json: &str) -> Value {
        serde_json::from_str(json).expect("JSON 应可解析")
    }

    #[test]
    fn minimal_fields_present_and_typed() {
        let snap = snapshot_default();
        let remote = RemoteUiState::default();
        let json = state_json(
            &snap,
            &remote,
            FrameGeometry {
                width: 0,
                height: 0,
                display: 0,
            },
            "home-pc",
        );
        let v = parse(&json);

        assert_eq!(v["connection"], "connected");
        assert_eq!(v["session"], "none");
        assert_eq!(v["target"], "home-pc");
        assert!(v["reason"].is_null());
        assert_eq!(v["remote_width"], 0);
        assert_eq!(v["remote_height"], 0);
        assert_eq!(v["display"], 0);
        assert_eq!(v["fps"], 0, "无解码/补丁样本时实测帧率为 0");
        assert_eq!(v["target_fps"], 30, "target_fps 才是控制器设置的帧率上限");
        assert_eq!(v["kbps"], 0);
        assert!(v["path"].is_null());
        assert_eq!(v["audio_available"], false);
        assert!(v["error"].is_null());
        assert_eq!(v["peers"].as_array().expect("peers 数组").len(), 0);
        assert_eq!(v["sessions"].as_array().expect("sessions 数组").len(), 0);
        // 追加字段
        assert_eq!(v["quality"], "balanced");
        assert_eq!(v["capability"], true);
        assert_eq!(v["connected"], true);
        // 会话模式与文件传输的默认值
        assert!(v["mode"].is_null(), "无活跃会话时 mode 为 null");
        assert_eq!(v["remote_dir"], "");
        assert_eq!(
            v["remote_entries"]
                .as_array()
                .expect("remote_entries 数组")
                .len(),
            0
        );
        assert_eq!(v["transfers"].as_array().expect("transfers 数组").len(), 0);
        assert!(v["transfer_note"].is_null());
    }

    #[test]
    fn mode_and_file_transfer_fields() {
        // 三种会话模式各自映射到契约字符串。
        let mut snap = snapshot_default();
        snap.phase = SessionPhase::Active;
        for (mode, expected) in [
            (RemoteMode::Control, "control"),
            (RemoteMode::ViewOnly, "view_only"),
            (RemoteMode::FileTransfer, "file_transfer"),
        ] {
            snap.active = Some(ActiveSessionInfo {
                session_id: "sid-x".into(),
                role: SessionRole::Controller,
                peer_name: "office-pc".into(),
                peer_platform: "windows".into(),
                mode,
                state: SessionState::Active,
                started_at_ms: 1,
            });
            let v = parse(&state_json(
                &snap,
                &RemoteUiState::default(),
                FrameGeometry::default(),
                "pc",
            ));
            assert_eq!(v["mode"], expected);
        }

        let remote = RemoteUiState {
            remote_dir: "/docs".into(),
            remote_entries: vec![
                FileEntry {
                    name: "sub".into(),
                    path: "/docs/sub".into(),
                    is_dir: true,
                    size: 0,
                    modified_ms: 1_700_000_000_000,
                },
                FileEntry {
                    name: "report.pdf".into(),
                    path: "/docs/report.pdf".into(),
                    is_dir: false,
                    size: 123_456,
                    modified_ms: 1_700_000_123_456,
                },
            ],
            transfers: vec![
                TransferProgress {
                    id: 7,
                    name: "report.pdf".into(),
                    direction: TransferDirection::Download,
                    done: 1_024,
                    total: 123_456,
                },
                TransferProgress {
                    id: 8,
                    name: "photo.jpg".into(),
                    direction: TransferDirection::Upload,
                    done: 50,
                    total: 0,
                },
            ],
            transfer_note: Some("已保存到 /sdcard/Download/report.pdf".into()),
            ..RemoteUiState::default()
        };
        let v = parse(&state_json(&snap, &remote, FrameGeometry::default(), "pc"));
        // 循环最后一轮是 FileTransfer，快照沿用该轮。
        assert_eq!(v["mode"], "file_transfer");
        assert_eq!(v["remote_dir"], "/docs");

        let entries = v["remote_entries"].as_array().expect("remote_entries 数组");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["name"], "sub");
        assert_eq!(entries[0]["path"], "/docs/sub");
        assert_eq!(entries[0]["is_dir"], true);
        assert_eq!(entries[0]["size"], 0);
        assert_eq!(entries[0]["modified_ms"], 1_700_000_000_000_u64);
        assert_eq!(entries[1]["name"], "report.pdf");
        assert_eq!(entries[1]["path"], "/docs/report.pdf");
        assert_eq!(entries[1]["is_dir"], false);
        assert_eq!(entries[1]["size"], 123_456);
        assert_eq!(entries[1]["modified_ms"], 1_700_000_123_456_u64);
        assert!(entries[0]["size"].is_u64(), "size 是 JSON 数字（u64）");
        assert!(
            entries[0]["modified_ms"].is_u64(),
            "modified_ms 是 JSON 数字（u64）"
        );

        let transfers = v["transfers"].as_array().expect("transfers 数组");
        assert_eq!(transfers.len(), 2);
        assert_eq!(transfers[0]["id"], 7);
        assert_eq!(transfers[0]["name"], "report.pdf");
        assert_eq!(transfers[0]["direction"], "download");
        assert_eq!(transfers[0]["done"], 1_024);
        assert_eq!(transfers[0]["total"], 123_456);
        assert!(transfers[0]["id"].is_u64(), "id 是 JSON 数字（u64）");
        assert_eq!(transfers[1]["id"], 8);
        assert_eq!(transfers[1]["name"], "photo.jpg");
        assert_eq!(transfers[1]["direction"], "upload");
        assert_eq!(transfers[1]["done"], 50);
        assert_eq!(transfers[1]["total"], 0);

        assert_eq!(v["transfer_note"], "已保存到 /sdcard/Download/report.pdf");
    }

    #[test]
    fn sessions_array_serializes_all_summaries() {
        let mut snap = snapshot_default();
        snap.sessions = vec![
            SessionSummary {
                session_id: "s-a".into(),
                role: SessionRole::Controller,
                peer_name: "office-pc".into(),
                peer_client: "office-pc".into(),
                peer_platform: "windows".into(),
                mode: RemoteMode::Control,
                state: SessionState::Connecting,
                started_at_ms: 1_700_000_000_000,
                latency_ms: None,
                transport: None,
                focused: false,
            },
            SessionSummary {
                session_id: "s-b".into(),
                role: SessionRole::Controller,
                peer_name: "home-nas".into(),
                peer_client: "home-nas".into(),
                peer_platform: "linux".into(),
                mode: RemoteMode::ViewOnly,
                state: SessionState::Active,
                started_at_ms: 1_700_000_001_000,
                latency_ms: Some(14),
                transport: Some(TransportPath::Relay),
                focused: true,
            },
        ];
        let v = parse(&state_json(
            &snap,
            &RemoteUiState::default(),
            FrameGeometry::default(),
            "pc",
        ));
        let sessions = v["sessions"].as_array().expect("sessions 数组");
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0]["session_id"], "s-a");
        assert_eq!(sessions[0]["peer_name"], "office-pc");
        assert_eq!(sessions[0]["peer_client"], "office-pc");
        assert_eq!(sessions[0]["peer_platform"], "windows");
        assert_eq!(sessions[0]["role"], "controller");
        assert_eq!(sessions[0]["mode"], "control");
        assert_eq!(sessions[0]["state"], "connecting");
        assert_eq!(sessions[0]["started_at_ms"], 1_700_000_000_000_u64);
        assert!(sessions[0]["latency_ms"].is_null(), "无样本延迟为 null");
        assert!(
            sessions[0]["transport"].is_null(),
            "未建立数据面时路径为 null"
        );
        assert_eq!(sessions[0]["focused"], false);

        assert_eq!(sessions[1]["session_id"], "s-b");
        assert_eq!(sessions[1]["peer_name"], "home-nas");
        assert_eq!(sessions[1]["peer_platform"], "linux");
        assert_eq!(sessions[1]["mode"], "view_only");
        assert_eq!(sessions[1]["state"], "active");
        assert_eq!(sessions[1]["latency_ms"], 14);
        assert_eq!(sessions[1]["transport"], "relay");
        assert_eq!(sessions[1]["focused"], true);
    }

    #[test]
    fn frame_geometry_wins_over_encode_dims() {
        let mut snap = snapshot_default();
        snap.active = Some(ActiveSessionInfo {
            session_id: "sid-1".into(),
            role: SessionRole::Controller,
            peer_name: "office-pc".into(),
            peer_platform: "windows".into(),
            mode: RemoteMode::Control,
            state: SessionState::Active,
            started_at_ms: 1,
        });
        snap.phase = SessionPhase::Active;
        snap.transport = Some(TransportPath::Punch);
        snap.codec = Some(CodecId::H264);
        snap.latency_ms = Some(23);

        let remote = RemoteUiState {
            encode_dims: Some((1920, 1080)),
            selected_display: 2,
            recv_kbps: Some(2400),
            audio_available: true,
            ..RemoteUiState::default()
        };

        let v = parse(&state_json(
            &snap,
            &remote,
            FrameGeometry {
                width: 3840,
                height: 2160,
                display: 2,
            },
            "ignored-because-active",
        ));
        // 有活跃会话时 target 取会话对端名，而不是最后一次连接请求。
        assert_eq!(v["target"], "office-pc");
        assert_eq!(v["session"], "active");
        assert_eq!(v["remote_width"], 3840);
        assert_eq!(v["remote_height"], 2160);
        assert_eq!(v["display"], 2);
        assert_eq!(v["kbps"], 2400);
        assert_eq!(v["path"], "punch");
        assert_eq!(v["codec"], "h264");
        assert_eq!(v["latency_ms"], 23);
        assert_eq!(v["audio_available"], true);
        assert_eq!(v["session_id"], "sid-1");
    }

    #[test]
    fn encode_dims_used_before_first_frame() {
        let snap = snapshot_default();
        let remote = RemoteUiState {
            encode_dims: Some((1280, 720)),
            ..RemoteUiState::default()
        };
        let v = parse(&state_json(&snap, &remote, FrameGeometry::default(), "pc"));
        assert_eq!(v["remote_width"], 1280);
        assert_eq!(v["remote_height"], 720);
    }

    #[test]
    fn ended_session_reports_reason() {
        let mut snap = snapshot_default();
        snap.phase = SessionPhase::Ended;
        snap.session_end = Some((
            "sid-9".into(),
            SessionEnd {
                reason: "对端关闭".into(),
                deliberate: false,
            },
        ));
        let v = parse(&state_json(
            &snap,
            &RemoteUiState::default(),
            FrameGeometry::default(),
            "pc",
        ));
        assert_eq!(v["session"], "ended");
        assert_eq!(v["reason"], "对端关闭");
    }

    #[test]
    fn connecting_session_is_distinct_from_awaiting_approval() {
        let mut snap = snapshot_default();
        snap.phase = SessionPhase::Connecting;
        let v = parse(&state_json(
            &snap,
            &RemoteUiState::default(),
            FrameGeometry::default(),
            "pc",
        ));
        assert_eq!(v["session"], "connecting");

        snap.phase = SessionPhase::AwaitingApproval;
        let v = parse(&state_json(
            &snap,
            &RemoteUiState::default(),
            FrameGeometry::default(),
            "pc",
        ));
        assert_eq!(v["session"], "awaiting_approval");
    }

    #[test]
    fn connection_state_strings() {
        assert_eq!(connection_str(&ConnectionState::Connecting), "connecting");
        assert_eq!(connection_str(&ConnectionState::Connected), "connected");
        assert_eq!(
            connection_str(&ConnectionState::Disconnected { reason: None }),
            "disconnected"
        );
        assert_eq!(
            connection_str(&ConnectionState::Rejected {
                reason: "认证失败".into()
            }),
            "rejected"
        );
        assert_eq!(connection_str(&ConnectionState::Stopped), "disconnected");
        assert_eq!(connection_str(&ConnectionState::Idle), "disconnected");
        // 四个契约取值之外的枚举确实不影响取值集合。
        let snapshot = snapshot_default();
        let v = parse(&state_json(
            &snapshot,
            &RemoteUiState::default(),
            FrameGeometry::default(),
            "pc",
        ));
        assert_eq!(v["connection"], "connected");
    }

    #[test]
    fn error_and_backoff_surfaces() {
        let mut snap = snapshot_default();
        snap.connection = ConnectionState::Disconnected {
            reason: Some("reset".into()),
        };
        snap.last_error = Some("reset".into());
        let v = parse(&state_json(
            &snap,
            &RemoteUiState::default(),
            FrameGeometry::default(),
            "pc",
        ));
        assert_eq!(v["connection"], "disconnected");
        assert_eq!(v["error"], "reset");
    }

    #[test]
    fn peers_include_name_and_platform() {
        let mut snap = snapshot_default();
        snap.peers = vec![
            RemotePeerInfo {
                client_name: "home-nas".into(),
                display_name: "Home NAS".into(),
                platform: "linux".into(),
                displays: 1,
            },
            RemotePeerInfo {
                client_name: "bare".into(),
                display_name: String::new(),
                platform: "windows".into(),
                displays: 2,
            },
        ];
        let v = parse(&state_json(
            &snap,
            &RemoteUiState::default(),
            FrameGeometry::default(),
            "pc",
        ));
        let peers = v["peers"].as_array().expect("peers 数组");
        assert_eq!(peers.len(), 2);
        assert_eq!(peers[0]["name"], "Home NAS");
        assert_eq!(peers[0]["platform"], "linux");
        // 展示名为空时回落到客户端名。
        assert_eq!(peers[1]["name"], "bare");
        assert_eq!(peers[1]["displays"], 2);
    }

    #[test]
    fn displays_json_shape() {
        let displays = vec![
            DisplayInfo {
                id: 0,
                width: 1920,
                height: 1080,
                name: "主显示器".into(),
                primary: true,
            },
            DisplayInfo {
                id: 1,
                width: 2560,
                height: 1440,
                name: "副屏".into(),
                primary: false,
            },
        ];
        let v = parse(&displays_json(&displays));
        let list = v.as_array().expect("数组");
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["id"], 0);
        assert_eq!(list[0]["width"], 1920);
        assert_eq!(list[0]["primary"], true);
        assert_eq!(list[1]["height"], 1440);
        assert_eq!(list[1]["primary"], false);
        assert_eq!(displays_json(&[]), "[]");
    }

    #[test]
    fn measured_fps_combines_decoded_frames_and_patches() {
        let snap = snapshot_default();
        let remote = RemoteUiState {
            decode_frames: Some(58),
            decode_patches: Some(2),
            ..RemoteUiState::default()
        };
        let v = parse(&state_json(&snap, &remote, FrameGeometry::default(), "pc"));
        assert_eq!(v["fps"], 60);
        assert_eq!(v["target_fps"], 30);
        assert_eq!(v["decode_frames"], 58);
        assert_eq!(v["decode_patches"], 2);

        // 补丁模式下整帧很少，实测帧率来自补丁批数。
        let patch_only = RemoteUiState {
            decode_frames: Some(0),
            decode_patches: Some(7),
            ..RemoteUiState::default()
        };
        let v = parse(&state_json(
            &snap,
            &patch_only,
            FrameGeometry::default(),
            "pc",
        ));
        assert_eq!(v["fps"], 7);
    }

    #[test]
    fn encode_fields_fall_back_to_host_stats_on_controller() {
        let snap = snapshot_default();
        let host = rust_tunnel_remote::HostStats {
            capture_us: 1_234,
            encode_ms: 5,
            fps: 42,
            bitrate_kbps: 6_000,
            keyframes: 3,
            idr_bytes: 99_000,
            changed_permille: 250,
            encode_width: 2560,
            encode_height: 1440,
            ..rust_tunnel_remote::HostStats::default()
        };
        let remote = RemoteUiState {
            host: Some(host),
            ..RemoteUiState::default()
        };
        let v = parse(&state_json(&snap, &remote, FrameGeometry::default(), "pc"));
        assert_eq!(v["encode_ms"], 5);
        assert_eq!(v["capture_us"], 1_234);
        assert_eq!(v["encode_fps"], 42);
        assert_eq!(v["encode_kbps"], 6_000);
        assert_eq!(v["keyframes"], 3);
        assert_eq!(v["idr_bytes"], 99_000);
        assert_eq!(v["changed_permille"], 250);
        assert_eq!(v["encode_width"], 2560);
        assert_eq!(v["encode_height"], 1440);
        assert_eq!(v["host_fps"], 42);
    }

    #[test]
    fn phase_strings_are_from_contract_set() {
        let mut snap = snapshot_default();
        for (phase, expected) in [
            (SessionPhase::Idle, "none"),
            (SessionPhase::AwaitingApproval, "awaiting_approval"),
            (SessionPhase::Connecting, "connecting"),
            (SessionPhase::Active, "active"),
            (SessionPhase::Ended, "ended"),
        ] {
            snap.phase = phase;
            let v = parse(&state_json(
                &snap,
                &RemoteUiState::default(),
                FrameGeometry::default(),
                "pc",
            ));
            assert_eq!(v["session"], expected);
        }
        // LoopPhase 与快照无关，但确保导入的类型仍可用（保持测试与宿主 API 同步）。
        let _ = LoopPhase::Connecting;
    }
}
