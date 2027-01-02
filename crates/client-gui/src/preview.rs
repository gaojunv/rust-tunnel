//! 截图评审用的演示数据（`RUST_TUNNEL_GUI_DEMO=1` 时启用）。
//!
//! **只在隔离的配置目录里使用**：本模块不发起任何网络连接，也不写配置；它只是把一份
//! 合成的 `ClientStatus` 与几条日志塞进 `AppState`，让状态页/映射页/日志页在没有真实
//! 服务端的情况下也能展示完整布局（空状态看不出卡片、趋势线与表格的层次）。
//!
//! 正常启动不设置该变量，这段代码不会被触达。

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rust_tunnel_client::ClientStatus;
use rust_tunnel_common::protocol::{
    BackendSummary, ClientLogEntry, MappingSummary, RouteSummary, RuleSummary,
};

use crate::app::AppState;

/// 是否启用演示数据。
#[must_use]
pub fn enabled() -> bool {
    std::env::var("RUST_TUNNEL_GUI_DEMO").as_deref() == Ok("1")
}

/// 注入演示状态与日志。
pub fn seed(app_state: &AppState) {
    let mut status = ClientStatus::new(
        "tunnel.example.com:3000".to_owned(),
        "home-nas".to_owned(),
        env!("CARGO_PKG_VERSION").to_owned(),
    );
    status.connected = true;
    status.connected_at =
        Some(SystemTime::now() - (Duration::from_hours(2) + Duration::from_mins(14)));
    status.active_tunnels = 3;
    status.pending_tunnels = 0;
    status.rtt_ms = Some(12.0);
    status.recent_tunnels = (1u64..=6)
        .map(|i| {
            (
                i,
                format!("192.168.1.{}:{}", 10 + i, 8000 + i),
                SystemTime::now() - Duration::from_secs((7 - i) * 9),
            )
        })
        .collect();
    status.mapping_summary = Some(demo_mappings());
    let _ = app_state.status_tx.send(status);

    for entry in demo_logs() {
        app_state.log_buffer.push(entry);
    }

    // 远程页 / 远程弹窗 / 会话窗口的演示状态
    // （`RUST_TUNNEL_GUI_DEMO_REMOTE=local|other|tabs|approval|controlled`）。
    // 只有显式设置时才构造引擎，未设置时远程页维持「引擎尚未就绪」的原有空状态。
    if let Some(mode) = demo_remote_mode() {
        seed_remote(app_state, &mode);
    }
}

/// 演示模式下的会话窗口界面状态。
///
/// `RUST_TUNNEL_GUI_DEMO_SESSION=` 取值：
/// - 面板：`settings`（旧名，兼容已有截图脚本 → 画质面板）、`quality` / `window` / `sound` /
///   `interact` / `tools` / `display`；
/// - 其它：`stats` / `detail`（统计角标）、`fullscreen`（强制按全屏渲染：只画画面 + 顶部倒梯形
///   HUD，截图评审用，见 [`demo_fullscreen`]）；
/// - `tabs`：**不是**视图开关，而是给 `RUST_TUNNEL_GUI_DEMO_REMOTE=other` 的演示会话追加
///   第二条控制器会话（「Mac mini」，不持焦点），用来截多会话标签条。
///
/// 仅 `RUST_TUNNEL_GUI_DEMO=1` 时生效。演示的合成会话在 `RemoteView::reconcile` 里走「开始会话」，
/// 会把面板复位，所以由 `GuiApp::update` **每帧收敛后**调用一次（仅演示模式；正常启动直接返回）。
pub fn apply_view_flags(view: &mut crate::remote::RemoteView) {
    use crate::remote::ControlPanelKind;
    static FLAGS: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    let flag = FLAGS
        .get_or_init(|| {
            if !enabled() {
                return None;
            }
            std::env::var("RUST_TUNNEL_GUI_DEMO_SESSION").ok()
        })
        .as_deref();
    match flag {
        // 面板：`settings` 是旧截图脚本里的名字（原来的设置弹层），现在落在画质面板。
        Some("settings" | "quality") => {
            view.panel = Some(ControlPanelKind::Quality);
            view.stats_overlay = false;
        }
        Some("window") => view.panel = Some(ControlPanelKind::Window),
        Some("sound") => view.panel = Some(ControlPanelKind::Sound),
        Some("interact") => view.panel = Some(ControlPanelKind::Interact),
        Some("tools") => view.panel = Some(ControlPanelKind::Tools),
        Some("display") => view.panel = Some(ControlPanelKind::Display),
        Some("stats") => view.stats_overlay = true,
        Some("detail") => {
            view.stats_overlay = true;
            view.stats_detail = true;
        }
        _ => {}
    }
}

/// 演示模式下允许「首帧前也画统计角标」（`RUST_TUNNEL_GUI_DEMO_SESSION=stats|detail`）。
///
/// 真实会话要等首帧到达才画角标（`frame_dims().0 > 0`），而演示快照没有真实解码帧；
/// 截图评审需要看到统计胶囊/详细卡，故在演示模式下放行。正常启动恒为 `false`。
#[must_use]
pub fn demo_stats() -> bool {
    enabled()
        && matches!(
            std::env::var("RUST_TUNNEL_GUI_DEMO_SESSION").ok().as_deref(),
            Some("stats" | "detail")
        )
}

/// 演示模式下自动弹出托盘卡片（`RUST_TUNNEL_GUI_DEMO_TRAY=1`），供截图评审：
/// 正常启动恒为 `false`。
#[must_use]
pub fn demo_tray() -> bool {
    enabled() && std::env::var("RUST_TUNNEL_GUI_DEMO_TRAY").as_deref() == Ok("1")
}

/// 演示模式下的「全屏画面 + 顶部 HUD」截图开关（`RUST_TUNNEL_GUI_DEMO_SESSION=fullscreen`）。
///
/// 不改真实窗口状态、只让 `session_window` 按全屏分支渲染：自动化截图没法稳定把窗口切到真
/// 全屏，但 HUD 的几何/读数/配色与全屏时走的是同一段代码。正常启动恒为 `false`。
#[must_use]
pub fn demo_fullscreen() -> bool {
    enabled()
        && std::env::var("RUST_TUNNEL_GUI_DEMO_SESSION")
            .ok()
            .as_deref()
            == Some("fullscreen")
}

/// 演示用的远程状态预设名。
fn demo_remote_mode() -> Option<String> {
    std::env::var("RUST_TUNNEL_GUI_DEMO_REMOTE")
        .ok()
        .map(|mode| mode.trim().to_ascii_lowercase())
        .filter(|mode| !mode.is_empty())
}

/// 演示用建立器：不建立任何连接（演示模式不会真的发起会话）。
struct PreviewEstablisher;

#[async_trait::async_trait]
impl rust_tunnel_remote::TransportEstablisher for PreviewEstablisher {
    async fn establish(
        &self,
        _request: rust_tunnel_remote::EstablishRequest,
        _role: rust_tunnel_remote::Role,
    ) -> rust_tunnel_remote::RemoteResult<rust_tunnel_remote::EstablishedStream> {
        Err(rust_tunnel_remote::RemoteError::Unavailable(
            "演示模式不建立传输".to_owned(),
        ))
    }
}

/// 构造一份**不联网**的远程引擎并把合成状态写进 UI 快照，供远程页 / 弹窗截图评审。
///
/// 引擎不挂控制通道、不安装平台实现、不打开任何套接字；只有 UI 读取的快照里有数据。
#[expect(
    clippy::too_many_lines,
    reason = "演示数据一次性列完各预设模式的合成快照；拆开只会把 manager 与 mode 反复传递"
)]
fn seed_remote(app_state: &AppState, mode: &str) {
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    use rust_tunnel_common::protocol::RemoteMode;
    use rust_tunnel_remote::{
        ActiveSessionInfo, ApprovalPolicy, EncodeOptions, PendingApproval, RemoteManager,
        RemoteManagerConfig, SessionRole, SessionState, SessionSummary, TransportPath,
    };

    let manager = RemoteManager::new(RemoteManagerConfig {
        server_host: "tunnel.example.com:3000".to_owned(),
        self_client_name: "home-pc".to_owned(),
        platform: "windows".to_owned(),
        displays: 2,
        enabled: true,
        establisher: Arc::new(PreviewEstablisher),
        allow_native_resolution: true,
        encode: EncodeOptions::default(),
        share_dir: Some(std::path::PathBuf::from(r"D:\rust-tunnel-share")),
        download_dir: std::env::temp_dir().join("rust-tunnel-preview"),
        approval_policy: ApprovalPolicy::Confirm,
        h264_encoder_factory: None,
        h264_decoder_factory: None,
        h265_encoder_factory: None,
        h265_decoder_factory: None,
        lazy_decoder_factories: None,
        controller_prefer_h265: true,
        controller_prefer_444: false,
        allow_444: true,
        audio_source: None,
        audio_sink: None,
        audio_enabled: true,
        audio_allowed: Arc::new(AtomicBool::new(true)),
        punch_migration: true,
    });
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    manager.preview_seed_ui(|s| {
        s.connected = true;
        s.capability = true;
        s.enabled = true;
        "windows".clone_into(&mut s.self_platform);
        s.approval_policy = ApprovalPolicy::Confirm;
        s.auto_lock_on_disconnect = true;
        match mode {
            "approval" => {
                s.trusted_peers = vec!["home-tablet".to_owned()];
                s.pending_approval = Some(PendingApproval {
                    session_id: "preview-approval".to_owned(),
                    from_name: "office-laptop".to_owned(),
                    mode: RemoteMode::Control,
                    deadline_ms: now_ms + 32_000,
                });
            }
            "controlled" => {
                // 多开后 UI 的会话列表 / 摘要读 `sessions`：合成快照必须同时给出 `active` 与对应
                // 的 `sessions` 条目（`SessionViews::sync` 据此认领会话；被控会话不建独立窗口）。
                let started_at_ms = now_ms.saturating_sub(420_000);
                s.active = Some(ActiveSessionInfo {
                    session_id: "preview-controlled".to_owned(),
                    role: SessionRole::Controlled,
                    peer_name: "office-pc".to_owned(),
                    peer_platform: "windows".to_owned(),
                    mode: RemoteMode::Control,
                    state: SessionState::Active,
                    started_at_ms,
                });
                s.sessions = vec![SessionSummary {
                    session_id: "preview-controlled".to_owned(),
                    role: SessionRole::Controlled,
                    peer_name: "office-pc".to_owned(),
                    peer_client: String::new(),
                    peer_platform: "windows".to_owned(),
                    mode: RemoteMode::Control,
                    state: SessionState::Active,
                    started_at_ms,
                    latency_ms: Some(8),
                    transport: Some(TransportPath::Direct),
                    focused: true,
                }];
                s.latency_ms = Some(8);
                s.transport = Some(TransportPath::Direct);
                s.audio_available = true;
                s.audio_enabled = true;
            }
            "other" | "tabs" => {
                s.peers = demo_peers();
                let started_at_ms = now_ms.saturating_sub(95_000);
                s.active = Some(ActiveSessionInfo {
                    session_id: "preview-controller".to_owned(),
                    role: SessionRole::Controller,
                    peer_name: "HOME-NAS".to_owned(),
                    peer_platform: "windows".to_owned(),
                    mode: RemoteMode::Control,
                    state: SessionState::Active,
                    started_at_ms,
                });
                s.sessions = vec![SessionSummary {
                    session_id: "preview-controller".to_owned(),
                    role: SessionRole::Controller,
                    peer_name: "HOME-NAS".to_owned(),
                    peer_client: "home-nas".to_owned(),
                    peer_platform: "windows".to_owned(),
                    mode: RemoteMode::Control,
                    state: SessionState::Active,
                    started_at_ms,
                    latency_ms: Some(18),
                    transport: Some(TransportPath::Punch),
                    focused: true,
                }];
                // 多会话截图：`RUST_TUNNEL_GUI_DEMO_SESSION=tabs`（或 `DEMO_REMOTE=tabs`）再追加一条
                // 控制器会话（不持焦点），让会话窗口顶部画成标签条而不是单会话标题。
                let want_tabs = mode == "tabs"
                    || std::env::var("RUST_TUNNEL_GUI_DEMO_SESSION").as_deref() == Ok("tabs");
                if want_tabs {
                    s.sessions.push(SessionSummary {
                        session_id: "preview-controller-mac".to_owned(),
                        role: SessionRole::Controller,
                        peer_name: "Mac mini".to_owned(),
                        peer_client: "mac-mini".to_owned(),
                        peer_platform: "macos".to_owned(),
                        mode: RemoteMode::Control,
                        state: SessionState::Active,
                        started_at_ms: now_ms.saturating_sub(36_000),
                        latency_ms: Some(31),
                        transport: Some(TransportPath::Direct),
                        focused: false,
                    });
                }
                s.latency_ms = Some(18);
                s.recv_kbps = Some(6200);
                s.transport = Some(TransportPath::Punch);
                s.audio_available = true;
                s.audio_enabled = false;
            }
            _ => {
                s.trusted_peers = vec!["office-laptop".to_owned(), "mac-mini".to_owned()];
            }
        }
    });
    app_state.set_remote(manager);
}

/// 演示用的在线客户端列表（与 `demo_mappings` 里的 `home-nas` 同一套命名）。
fn demo_peers() -> Vec<rust_tunnel_common::protocol::RemotePeerInfo> {
    use rust_tunnel_common::protocol::RemotePeerInfo;
    vec![
        RemotePeerInfo {
            client_name: "home-nas".to_owned(),
            display_name: "HOME-NAS".to_owned(),
            platform: "windows".to_owned(),
            displays: 2,
        },
        RemotePeerInfo {
            client_name: "mac-mini".to_owned(),
            display_name: "Mac mini".to_owned(),
            platform: "macos".to_owned(),
            displays: 1,
        },
    ]
}

fn demo_mappings() -> MappingSummary {
    MappingSummary {
        connected_at: None,
        active_tunnels: 3,
        rtt_ms: Some(12.0),
        truncated: false,
        rules: vec![
            RuleSummary {
                id: "rule_7f3a".to_owned(),
                name: "web-app".to_owned(),
                listen: "0.0.0.0:443".to_owned(),
                domains: vec!["app.example.com".to_owned(), "www.example.com".to_owned()],
                tls_enabled: true,
                routes: vec![
                    RouteSummary {
                        path: "/".to_owned(),
                        backends: vec![
                            backend("Client", "127.0.0.1:8080", Some("home-nas"), 1),
                            backend("Client", "127.0.0.1:8080", Some("office-pc"), 2),
                        ],
                    },
                    RouteSummary {
                        path: "/api".to_owned(),
                        backends: vec![backend("Direct", "10.0.0.5:9000", None, 1)],
                    },
                ],
            },
            RuleSummary {
                id: "rule_2b91".to_owned(),
                name: "ssh-gateway".to_owned(),
                listen: "0.0.0.0:2222".to_owned(),
                domains: Vec::new(),
                tls_enabled: false,
                routes: vec![RouteSummary {
                    path: "/".to_owned(),
                    backends: vec![backend("Client", "127.0.0.1:22", Some("home-nas"), 1)],
                }],
            },
            RuleSummary {
                id: "rule_c04d".to_owned(),
                name: "media".to_owned(),
                listen: "0.0.0.0:8096".to_owned(),
                domains: vec!["media.example.com".to_owned()],
                tls_enabled: true,
                routes: vec![RouteSummary {
                    path: "/".to_owned(),
                    backends: vec![backend("Client", "192.168.1.20:8096", Some("media-box"), 1)],
                }],
            },
        ],
    }
}

fn backend(kind: &str, addr: &str, client: Option<&str>, weight: u32) -> BackendSummary {
    BackendSummary {
        kind: kind.to_owned(),
        addr: addr.to_owned(),
        client_name: client.map(str::to_owned),
        weight,
    }
}

fn demo_logs() -> Vec<ClientLogEntry> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_micros()).unwrap_or(i64::MAX));
    let rows = [
        (
            "INFO",
            "rust_tunnel_client::control",
            "控制通道已连接，协议版本 9",
        ),
        ("INFO", "rust_tunnel_client::control", "注册成功：home-nas"),
        (
            "INFO",
            "rust_tunnel_client::proxy",
            "打开隧道 #1 → 127.0.0.1:8080",
        ),
        (
            "DEBUG",
            "rust_tunnel_client::control",
            "心跳 RTT 12 ms，质量评分 98",
        ),
        (
            "INFO",
            "rust_tunnel_client::proxy",
            "打开隧道 #2 → 127.0.0.1:22",
        ),
        (
            "WARN",
            "rust_tunnel_client::control",
            "服务端推送的映射摘要被 1MB 上限截断",
        ),
        (
            "ERROR",
            "rust_tunnel_client::proxy",
            "连接 192.168.1.42:9000 超时（目标未监听）",
        ),
        ("INFO", "rust_tunnel_remote::manager", "允许被远程控制：开"),
        (
            "DEBUG",
            "rust_tunnel_remote::controller",
            "关键帧请求 1/s，补丁 24/s，解码 2.1 ms",
        ),
        (
            "INFO",
            "rust_tunnel_client::proxy",
            "隧道 #1 已关闭（对端 EOF）",
        ),
        (
            "INFO",
            "rust_tunnel_client::control",
            "心跳正常，控制通道保持连接",
        ),
    ];
    rows.iter()
        .enumerate()
        .map(|(i, (level, target, message))| ClientLogEntry {
            timestamp: now - i64::try_from(i).unwrap_or(0) * 2_500_000,
            level: (*level).to_owned(),
            target: (*target).to_owned(),
            message: (*message).to_owned(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::demo_mappings;

    #[test]
    fn demo_mappings_have_routes_and_backends() {
        let summary = demo_mappings();
        assert_eq!(summary.rules.len(), 3);
        assert!(summary
            .rules
            .iter()
            .any(|rule| rule.routes.iter().any(|route| !route.backends.is_empty())));
    }
}
