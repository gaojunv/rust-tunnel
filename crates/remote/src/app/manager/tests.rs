use super::io::apply_session_stats;
use super::state::*;
use super::*;
use crate::screen::{DecodedFrame, DisplayInfo, EncodeOptions};
use crate::session::SessionEnd;
use crate::stats::SessionStats;
use crate::transport::{
    EstablishRequest, EstablishedStream, Role, TransportEstablisher, TransportPath,
};
use async_trait::async_trait;
use rust_tunnel_common::protocol::RemotePeerInfo;

/// 一个永不成功的建立器（仅用于状态机单测，不触发真实会话）。
struct NeverEstablisher;

#[async_trait]
impl TransportEstablisher for NeverEstablisher {
    async fn establish(
        &self,
        _request: EstablishRequest,
        _role: Role,
    ) -> RemoteResult<EstablishedStream> {
        Err(RemoteError::Signaling("测试用建立器".to_owned()))
    }
}

/// 记录 `prepare` 调用的建立器替身（验证预登记时序）。
#[derive(Default)]
struct SpyEstablisher {
    /// 已收到的 `prepare` 调用：(本端客户端名, 会合主机)。
    prepared: std::sync::Mutex<Vec<(String, String)>>,
}

impl SpyEstablisher {
    /// 取已记录调用的快照。
    fn calls(&self) -> Vec<(String, String)> {
        self.prepared.lock().unwrap().clone()
    }
}

#[async_trait]
impl TransportEstablisher for SpyEstablisher {
    async fn prepare(&self, params: &RemoteParams, local_name: &str) -> RemoteResult<()> {
        self.prepared
            .lock()
            .unwrap()
            .push((local_name.to_owned(), params.rendezvous_host.clone()));
        Ok(())
    }

    async fn establish(
        &self,
        _request: EstablishRequest,
        _role: Role,
    ) -> RemoteResult<EstablishedStream> {
        Err(RemoteError::Signaling("测试用建立器".to_owned()))
    }
}

/// 捕获 `EstablishRequest` 的建立器替身（验证 `punch_cookie` 传递）。
#[derive(Default)]
struct CaptureEstablisher {
    /// 收到的全部建立请求。
    requests: std::sync::Mutex<Vec<EstablishRequest>>,
}

impl CaptureEstablisher {
    /// 取已捕获请求的 `punch_cookie` 快照。
    fn cookies(&self) -> Vec<[u8; 8]> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.punch_cookie)
            .collect()
    }
}

#[async_trait]
impl TransportEstablisher for CaptureEstablisher {
    async fn establish(
        &self,
        request: EstablishRequest,
        _role: Role,
    ) -> RemoteResult<EstablishedStream> {
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(request);
        Err(RemoteError::Signaling("测试用建立器".to_owned()))
    }
}

/// 以指定建立器构造管理器（`server_host` 固定为 `tunnel.example:8080`）。
fn manager_with(enabled: bool, establisher: Arc<dyn TransportEstablisher>) -> Arc<RemoteManager> {
    RemoteManager::new(RemoteManagerConfig {
        server_host: "tunnel.example:8080".to_owned(),
        self_client_name: "home-nas".to_owned(),
        platform: "linux".to_owned(),
        displays: 1,
        enabled,
        establisher,
        allow_native_resolution: false,
        encode: EncodeOptions::default(),
        share_dir: None,
        download_dir: std::path::PathBuf::from("/tmp/rt-remote-test"),
        approval_policy: ApprovalPolicy::Auto,
        h264_encoder_factory: None,
        h264_decoder_factory: None,
        h265_encoder_factory: None,
        h265_decoder_factory: None,
        lazy_decoder_factories: None,
        controller_prefer_h265: true,
        controller_prefer_444: false,
        allow_444: false,
        audio_source: None,
        audio_sink: None,
        audio_enabled: false,
        audio_allowed: Arc::new(AtomicBool::new(true)),
        punch_migration: false,
    })
}

/// 轮询等待条件成立（`prewarm` 在派生任务里跑，需要让出调度）。
async fn wait_until(mut cond: impl FnMut() -> bool) -> bool {
    for _ in 0..200 {
        if cond() {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    cond()
}

/// `RemoteCapability` 到达且本端允许被控时，应**提前**登记数据面。
///
/// 回归用例：signal_server 会静默丢弃「目标尚未登记」的中继请求，而控制器的请求往往在被控端登记
/// 之前就发出（控制器只需一个 RTT，被控端要等用户/桥接接受）。不预登记则会话必现超时。
#[tokio::test]
async fn capability_prewarms_data_plane_when_enabled() {
    let spy = Arc::new(SpyEstablisher::default());
    let mgr = manager_with(true, spy.clone());

    mgr.handle_control_message(ControlMessage::RemoteCapability {
        params: Some(params()),
    });

    assert!(
        wait_until(|| !spy.calls().is_empty()).await,
        "允许被控时应预登记数据面"
    );
    assert_eq!(
        spy.calls(),
        vec![("home-nas".to_owned(), "tunnel.example:8080".to_owned())],
        "预登记应带上本端客户端名与补齐后的会合主机"
    );
}

/// 未开启「允许被远程控制」时不应登记（默认关闭，不该对外宣告在线）。
#[tokio::test]
async fn capability_does_not_prewarm_when_disabled() {
    let spy = Arc::new(SpyEstablisher::default());
    let mgr = manager_with(false, spy.clone());

    mgr.handle_control_message(ControlMessage::RemoteCapability {
        params: Some(params()),
    });

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(spy.calls().is_empty(), "未开启被控时不应预登记");
}

/// `punch_cookie` 必须是**会话一次性 token** 派生的打洞标识——控制器与被控端两条路径都要在
/// `EstablishRequest` 里带上它，否则打洞会话无法建立（`PunchHole` 协议本身不带任何会话标识，
/// 两端只能各自从 token 算出同一个值来对上会话）。
#[tokio::test]
async fn establish_request_carries_punch_cookie_from_session_token() {
    let cap = Arc::new(CaptureEstablisher::default());
    let mgr = manager_with(true, cap.clone());

    // 控制器路径：capability → grant(token = "t1") → accepted。
    mgr.handle_control_message(ControlMessage::RemoteCapability {
        params: Some(params()),
    });
    mgr.handle_control_message(ControlMessage::RemoteConnectGrant {
        session_id: "s-ctl".to_owned(),
        token: "t1".to_owned(),
        target_client: "987654321".to_owned(),
        target_platform: "linux".to_owned(),
        params: params(),
    });
    mgr.handle_control_message(ControlMessage::RemoteSessionResponse {
        session_id: "s-ctl".to_owned(),
        accepted: true,
        reason: None,
    });
    assert!(
        wait_until(|| !cap.cookies().is_empty()).await,
        "控制器应发起建立并带上 punch_cookie"
    );
    assert!(
        wait_until(|| mgr.snapshot().active.is_none()).await,
        "控制器会话应先收尾，被控端才不会被「已有进行中的会话」拒掉"
    );

    // 被控端路径：装平台 → RemoteSessionIncoming(token = "t2")（Auto 策略直接接受）。
    mgr.install_platform(
        Arc::new(crate::controlled::EmptyScreenSource),
        Arc::new(crate::controlled::NullInputSink),
    );
    mgr.handle_control_message(ControlMessage::RemoteSessionIncoming {
        session_id: "s-ctl2".to_owned(),
        token: "t2".to_owned(),
        from_name: "peer".to_owned(),
        mode: RemoteMode::Control,
    });
    assert!(
        wait_until(|| cap.cookies().len() >= 2).await,
        "被控端也应发起建立并带上 punch_cookie，实得 {:?}",
        cap.cookies()
    );

    let cookies = cap.cookies();
    assert!(
        cookies.contains(&crate::punch::conn_id_from_token("t1").to_be_bytes()),
        "控制器侧 cookie 应由 token t1 派生，实得 {cookies:?}"
    );
    assert!(
        cookies.contains(&crate::punch::conn_id_from_token("t2").to_be_bytes()),
        "被控端侧 cookie 应由 token t2 派生，实得 {cookies:?}"
    );
}

/// 先收到能力、后打开开关：打开时应补登记（托盘/UI 切换路径）。
#[tokio::test]
async fn enabling_after_capability_prewarms() {
    let spy = Arc::new(SpyEstablisher::default());
    let mgr = manager_with(false, spy.clone());

    mgr.handle_control_message(ControlMessage::RemoteCapability {
        params: Some(params()),
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(spy.calls().is_empty(), "关闭状态不应预登记");

    mgr.set_enabled(true);
    assert!(
        wait_until(|| !spy.calls().is_empty()).await,
        "打开开关应补一次预登记"
    );
    assert_eq!(spy.calls().len(), 1, "只应登记一次");
}

/// 记录调用的假 FrameSink。
#[derive(Default)]
struct RecordingSink;

impl FrameSink for RecordingSink {
    fn on_displays(&self, _displays: Vec<DisplayInfo>) {}
    fn on_frame(&self, _frame: DecodedFrame) {}
    fn on_closed(&self, _reason: String) {}
}

fn manager(enabled: bool) -> Arc<RemoteManager> {
    RemoteManager::new(RemoteManagerConfig {
        server_host: "tunnel.example:8080".to_owned(),
        self_client_name: "home-nas".to_owned(),
        platform: "linux".to_owned(),
        displays: 1,
        enabled,
        establisher: Arc::new(NeverEstablisher),
        allow_native_resolution: false,
        encode: EncodeOptions::default(),
        share_dir: None,
        download_dir: std::path::PathBuf::from("/tmp/rt-remote-test"),
        approval_policy: ApprovalPolicy::Auto,
        h264_encoder_factory: None,
        h264_decoder_factory: None,
        h265_encoder_factory: None,
        h265_decoder_factory: None,
        lazy_decoder_factories: None,
        controller_prefer_h265: true,
        controller_prefer_444: false,
        allow_444: false,
        audio_source: None,
        audio_sink: None,
        audio_enabled: false,
        audio_allowed: Arc::new(AtomicBool::new(true)),
        punch_migration: false,
    })
}

fn params() -> RemoteParams {
    RemoteParams {
        rendezvous_host: String::new(),
        rendezvous_port: 21116,
        relay_port: 21117,
        relay_server: String::new(),
        always_use_relay: false,
    }
}

#[test]
fn capability_triggers_announce_with_expected_fields() {
    let mgr = manager(true);
    let (tx, mut rx) = mpsc::channel(8);
    mgr.attach(tx);

    let consumed = mgr.handle_control_message(ControlMessage::RemoteCapability {
        params: Some(params()),
    });
    assert!(consumed, "远程变体应被消费");

    let sent = rx.try_recv().expect("应回发 RemoteAnnounce");
    match sent {
        ControlMessage::RemoteAnnounce {
            enabled,
            platform,
            displays,
        } => {
            assert!(enabled, "enabled 应来自初始配置");
            assert_eq!(platform, "linux");
            assert_eq!(displays, 1);
        }
        other => panic!("应为 RemoteAnnounce，实得 {other:?}"),
    }

    // capability 应写入 UI 状态，rendezvous_host 用本机 server 补齐。
    let snap = mgr.snapshot();
    assert!(snap.capability);
    assert_eq!(
        mgr.current_params().unwrap().rendezvous_host,
        "tunnel.example:8080"
    );
}

#[test]
fn non_remote_messages_are_not_consumed() {
    let mgr = manager(true);
    // 明确的非远程消息返回 false（交给调用方的兜底分支）。
    assert!(
        !mgr.handle_control_message(ControlMessage::ClientMappingSummary {
            summary: rust_tunnel_common::protocol::MappingSummary {
                connected_at: None,
                active_tunnels: 0,
                rtt_ms: None,
                rules: Vec::new(),
                truncated: false,
            },
        })
    );
}

#[tokio::test]
async fn all_nine_remote_variants_are_consumed() {
    let mgr = manager(true);
    let variants = vec![
        ControlMessage::RemoteCapability { params: None },
        ControlMessage::RemoteAnnounce {
            enabled: false,
            platform: "linux".into(),
            displays: 0,
        },
        ControlMessage::RemotePeerListRequest,
        ControlMessage::RemotePeerList { peers: vec![] },
        ControlMessage::RemoteConnectRequest {
            target_client: "peer".into(),
            mode: RemoteMode::Control,
        },
        ControlMessage::RemoteConnectGrant {
            session_id: "s".into(),
            token: "t".into(),
            target_client: "1".into(),
            target_platform: "linux".into(),
            params: params(),
        },
        ControlMessage::RemoteSessionIncoming {
            session_id: "s".into(),
            token: "t".into(),
            from_name: "peer".into(),
            mode: RemoteMode::Control,
        },
        ControlMessage::RemoteSessionResponse {
            session_id: "s".into(),
            accepted: true,
            reason: None,
        },
        ControlMessage::RemoteSessionEnd {
            session_id: "s".into(),
            reason: "x".into(),
        },
    ];
    for msg in variants {
        assert!(
            mgr.handle_control_message(msg.clone()),
            "变体应被消费: {msg:?}"
        );
    }
}

#[test]
fn set_enabled_announces_and_updates_state() {
    let mgr = manager(false);
    let (tx, mut rx) = mpsc::channel(8);
    mgr.attach(tx);
    mgr.handle_control_message(ControlMessage::RemoteCapability {
        params: Some(params()),
    });
    let _ = rx.try_recv(); // 丢弃 capability 触发的 announce

    mgr.set_enabled(true);
    assert!(mgr.snapshot().enabled);
    match rx.try_recv().expect("set_enabled 应上报") {
        ControlMessage::RemoteAnnounce { enabled, .. } => assert!(enabled),
        other => panic!("应为 RemoteAnnounce，实得 {other:?}"),
    }
}

/// 编解码职责拆分后的四个开关：setter/getter 往返，并同步进 `RemoteUiState`（UI 镜像）。
/// 构造时的初始值也必须写入 UI 状态（旧字段 `prefer_h265` 默认 `true`）。
#[test]
fn codec_role_switches_roundtrip_and_mirror_ui() {
    let mgr = manager(false);
    for flag in [true, false] {
        mgr.set_allow_native_resolution(flag);
        mgr.set_controller_prefer_h265(flag);
        mgr.set_controller_prefer_444(flag);
        mgr.set_allow_444(flag);
        assert_eq!(mgr.allow_native_resolution(), flag);
        assert_eq!(mgr.controller_prefer_h265(), flag);
        assert_eq!(mgr.controller_prefer_444(), flag);
        assert_eq!(mgr.allow_444(), flag);
        let snap = mgr.snapshot();
        assert_eq!(snap.allow_native_resolution, flag);
        assert_eq!(snap.controller_prefer_h265, flag);
        assert_eq!(snap.controller_prefer_444, flag);
        assert_eq!(snap.allow_444, flag);
    }
    // 构造初始值：请求偏好 `controller_prefer_h265` 默认开、其余上限/请求默认关。
    let mgr = manager(false);
    assert!(mgr.controller_prefer_h265());
    assert!(!mgr.controller_prefer_444());
    assert!(!mgr.allow_444());
    assert!(!mgr.allow_native_resolution());
    let snap = mgr.snapshot();
    assert!(snap.controller_prefer_h265);
    assert!(!snap.controller_prefer_444);
    assert!(!snap.allow_444);
    assert!(!snap.allow_native_resolution);
}

/// 控制器会话的 `peer_name` 应是**展示名**，不是数字 ID。
#[tokio::test]
async fn grant_resolves_peer_display_name_from_list() {
    let mgr = manager(true);
    mgr.handle_control_message(ControlMessage::RemoteCapability {
        params: Some(params()),
    });
    mgr.handle_control_message(ControlMessage::RemotePeerList {
        peers: vec![RemotePeerInfo {
            client_name: "office-pc".into(),
            display_name: "Office PC".into(),
            platform: "windows".into(),
            displays: 2,
        }],
    });
    mgr.handle_control_message(ControlMessage::RemoteConnectGrant {
        session_id: "s1".into(),
        token: "t1".into(),
        target_client: "office-pc".into(),
        target_platform: "windows".into(),
        params: params(),
    });

    let active = mgr.snapshot().active.expect("应进入控制器会话");
    assert_eq!(active.peer_name, "Office PC", "应显示对端展示名");
}

/// 列表里查不到（对端刚离线）时回落到客户端名，而不是留空。
#[tokio::test]
async fn grant_falls_back_to_client_name_when_peer_unknown() {
    let mgr = manager(true);
    mgr.handle_control_message(ControlMessage::RemoteCapability {
        params: Some(params()),
    });
    mgr.handle_control_message(ControlMessage::RemoteConnectGrant {
        session_id: "s1".into(),
        token: "t1".into(),
        target_client: "987654321".into(),
        target_platform: "windows".into(),
        params: params(),
    });

    let active = mgr.snapshot().active.expect("应进入控制器会话");
    assert_eq!(active.peer_name, "987654321");
}

#[test]
fn peer_list_updates_state() {
    let mgr = manager(true);
    mgr.handle_control_message(ControlMessage::RemotePeerList {
        peers: vec![RemotePeerInfo {
            client_name: "peer-a".into(),
            display_name: "Peer A".into(),
            platform: "macos".into(),
            displays: 2,
        }],
    });
    let peers = mgr.snapshot().peers;
    assert_eq!(peers.len(), 1);
    assert_eq!(peers[0].client_name, "peer-a");
}

#[test]
fn request_connect_without_capability_sets_error() {
    let mgr = manager(true);
    let (tx, mut rx) = mpsc::channel(8);
    mgr.attach(tx);
    mgr.request_connect("peer-a", RemoteMode::Control);
    assert!(mgr.snapshot().last_error.is_some(), "无能力时应记错误");
    assert!(rx.try_recv().is_err(), "不应发出连接请求");
}

#[test]
fn incoming_while_disabled_is_rejected() {
    let mgr = manager(false);
    let (tx, mut rx) = mpsc::channel(8);
    mgr.attach(tx);
    mgr.handle_control_message(ControlMessage::RemoteSessionIncoming {
        session_id: "s1".into(),
        token: "t".into(),
        from_name: "peer".into(),
        mode: RemoteMode::Control,
    });
    match rx.try_recv().expect("应回一条拒绝") {
        ControlMessage::RemoteSessionResponse {
            accepted, reason, ..
        } => {
            assert!(!accepted);
            assert!(reason.is_some());
        }
        other => panic!("应为 RemoteSessionResponse，实得 {other:?}"),
    }
}

#[test]
fn incoming_without_platform_is_rejected() {
    let mgr = manager(true);
    let (tx, mut rx) = mpsc::channel(8);
    mgr.attach(tx);
    mgr.handle_control_message(ControlMessage::RemoteSessionIncoming {
        session_id: "s1".into(),
        token: "t".into(),
        from_name: "peer".into(),
        mode: RemoteMode::Control,
    });
    match rx.try_recv().expect("应回一条拒绝") {
        ControlMessage::RemoteSessionResponse { accepted, .. } => assert!(!accepted),
        other => panic!("应为 RemoteSessionResponse，实得 {other:?}"),
    }
}

/// 只读模式（macOS 登录窗口）只接受「仅观看」：完全控制/文件传输在
/// `RemoteSessionIncoming` 阶段就被明确拒绝，而不是让控制器拿到会话后输入全落空。
#[test]
fn read_only_accepts_view_only_and_rejects_control_and_file_transfer() {
    let mgr = manager(true);
    mgr.set_read_only(true);
    let (tx, mut rx) = mpsc::channel(8);
    mgr.attach(tx);
    for mode in [RemoteMode::Control, RemoteMode::FileTransfer] {
        mgr.handle_control_message(ControlMessage::RemoteSessionIncoming {
            session_id: "s1".into(),
            token: "t".into(),
            from_name: "peer".into(),
            mode,
        });
        match rx.try_recv().expect("只读模式下应拒绝") {
            ControlMessage::RemoteSessionResponse {
                accepted,
                reason: Some(reason),
                ..
            } => {
                assert!(!accepted);
                assert!(reason.contains("只读"), "拒绝原因应说明只读：{reason}");
            }
            other => panic!("应为带原因的拒绝，实得 {other:?}"),
        }
    }
    // ViewOnly 不被只读策略拦下；这里没有安装平台实现，落到「缺少屏幕/输入实现」。
    mgr.handle_control_message(ControlMessage::RemoteSessionIncoming {
        session_id: "s1".into(),
        token: "t".into(),
        from_name: "peer".into(),
        mode: RemoteMode::ViewOnly,
    });
    match rx.try_recv().expect("无平台实现仍应拒绝") {
        ControlMessage::RemoteSessionResponse {
            accepted,
            reason: Some(reason),
            ..
        } => {
            assert!(!accepted);
            assert!(
                !reason.contains("只读"),
                "ViewOnly 不应被只读策略拒绝：{reason}"
            );
        }
        other => panic!("应为带原因的拒绝，实得 {other:?}"),
    }
}

#[test]
fn on_disconnected_clears_connection_state() {
    let mgr = manager(true);
    let (tx, _rx) = mpsc::channel(8);
    mgr.attach(tx);
    assert!(mgr.snapshot().connected);
    mgr.on_disconnected();
    assert!(!mgr.snapshot().connected);
    assert!(mgr.snapshot().active.is_none());
}

#[test]
fn frame_sink_default_is_installed() {
    let mgr = manager(true);
    // 未安装 sink 时不应 panic（走 NullFrameSink）。
    let _ = mgr.frame_sink_arc();
    mgr.install_frame_sink(Arc::new(RecordingSink));
}

// ── 加固用例 ───────────────────────────────────────────────────────

/// `establish` 永久挂起的建立器，模拟 DNS 慢 / 连接挂住 / 信令卡死。
#[derive(Clone)]
struct HangingEstablisher {
    /// 是否已进入 `establish`（测试据此确认建立阶段已开始，再触发取消/超时）。
    entered: Arc<std::sync::atomic::AtomicBool>,
}

impl HangingEstablisher {
    fn new() -> Self {
        Self {
            entered: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }
}

#[async_trait]
impl TransportEstablisher for HangingEstablisher {
    async fn establish(
        &self,
        _request: EstablishRequest,
        _role: Role,
    ) -> RemoteResult<EstablishedStream> {
        self.entered
            .store(true, std::sync::atomic::Ordering::SeqCst);
        // 永不返回：只有取消或超时才能让这个 future 结束。
        std::future::pending::<RemoteResult<EstablishedStream>>().await
    }
}

/// 把控制器会话推进到「正在建立数据面」（capability → grant → accepted）。
fn drive_controller_to_establish(mgr: &Arc<RemoteManager>) {
    mgr.handle_control_message(ControlMessage::RemoteCapability {
        params: Some(params()),
    });
    mgr.handle_control_message(ControlMessage::RemoteConnectGrant {
        session_id: "s1".to_owned(),
        token: "t1".to_owned(),
        target_client: "987654321".to_owned(),
        target_platform: "linux".to_owned(),
        params: params(),
    });
    mgr.handle_control_message(ControlMessage::RemoteSessionResponse {
        session_id: "s1".to_owned(),
        accepted: true,
        reason: None,
    });
}

/// 建立阶段必须**可取消**：`establish` 挂起时点「中断」应立即结束任务并清空 active，
/// 而不是永久停在「连接中」（旧实现把取消令牌漏给了建立阶段）。
#[tokio::test]
async fn establish_is_cancellable() {
    let est = Arc::new(HangingEstablisher::new());
    let mgr = manager_with(true, est.clone());
    drive_controller_to_establish(&mgr);
    assert!(
        wait_until(|| est.entered.load(std::sync::atomic::Ordering::SeqCst)).await,
        "应进入建立阶段（establish 已被调用）"
    );

    // 只取消令牌（不调 abort_active），以验证会话任务自身对取消敏感并完成收尾。
    let cancel = mgr
        .lock_inner()
        .session("s1")
        .expect("应处于控制器会话")
        .handle
        .cancel
        .clone();
    cancel.cancel();

    assert!(
        wait_until(|| mgr.snapshot().active.is_none()).await,
        "取消后应清空 active，UI 回到无会话"
    );
    assert!(
        mgr.snapshot().last_error.is_some(),
        "取消应记为一次会话失败"
    );
}

/// 建立阶段必须有**超时兜底**：即使无人取消，挂起的 `establish` 也应在超时后收尾。
#[tokio::test]
async fn establish_times_out_and_cleans_up() {
    let est = Arc::new(HangingEstablisher::new());
    let mgr = manager_with(true, est.clone());
    mgr.set_establish_timeout(Duration::from_millis(80));
    drive_controller_to_establish(&mgr);
    assert!(
        wait_until(|| est.entered.load(std::sync::atomic::Ordering::SeqCst)).await,
        "应进入建立阶段"
    );

    assert!(
        wait_until(|| mgr.snapshot().active.is_none()).await,
        "超时后应清空 active，不留悬挂会话"
    );
    assert!(
        mgr.snapshot().last_error.is_some(),
        "超时应记为一次会话失败"
    );
}

/// 关键生命周期消息**不因控制通道拥塞而丢**：容量 1 的通道先塞满，随后触发的
/// `accepted:true` 仍会在通道腾出后按序到达。旧实现用 `try_send` 会在此静默丢弃，
/// 控制器只能白等到 `APPROVAL_WAIT_TIMEOUT`。
#[tokio::test]
async fn lifecycle_message_survives_upstream_congestion() {
    let mgr = manager(true);
    let (tx, mut rx) = mpsc::channel(1);
    // 占满容量为 1 的控制通道（模拟隧道/心跳/agent 流量抢占带宽）。
    tx.send(ControlMessage::RemotePeerListRequest)
        .await
        .unwrap();
    mgr.attach(tx);

    // 触发一条关键生命周期消息（控制器侧的 accepted 响应）。
    mgr.send(ControlMessage::RemoteSessionResponse {
        session_id: "s1".to_owned(),
        accepted: true,
        reason: None,
    });

    // 开始 drain：占位消息先出来，随后那条 accepted 必须到达（保序、未丢）。
    match rx.recv().await.unwrap() {
        ControlMessage::RemotePeerListRequest => {}
        other => panic!("首条应为占位消息，实得 {other:?}"),
    }
    let arrived = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("关键生命周期消息不能因拥塞被丢弃")
        .unwrap();
    match arrived {
        ControlMessage::RemoteSessionResponse {
            accepted,
            session_id,
            ..
        } => {
            assert!(accepted, "应收到 accepted:true");
            assert_eq!(session_id, "s1");
        }
        other => panic!("应为 accepted 响应，实得 {other:?}"),
    }
}

/// 关闭「允许被远程控制」**不得**中断本机作为**控制方**的会话，也不得动它的待确认授权。
#[tokio::test]
async fn disabling_does_not_abort_controller_session() {
    let mgr = manager(true);
    mgr.handle_control_message(ControlMessage::RemoteCapability {
        params: Some(params()),
    });
    mgr.handle_control_message(ControlMessage::RemoteConnectGrant {
        session_id: "s-control".to_owned(),
        token: "t".to_owned(),
        target_client: "987654321".to_owned(),
        target_platform: "linux".to_owned(),
        params: params(),
    });
    assert_eq!(
        mgr.snapshot().active.as_ref().map(|a| a.role),
        Some(SessionRole::Controller)
    );

    mgr.set_enabled(false);

    assert!(!mgr.snapshot().enabled, "开关应已关闭");
    assert_eq!(
        mgr.snapshot().active.as_ref().map(|a| a.role),
        Some(SessionRole::Controller),
        "关闭被控开关不得中断本机作为控制方的会话"
    );
    assert!(
        mgr.lock_inner()
            .pending_grants
            .iter()
            .any(|g| g.session_id == "s-control"),
        "也不得清掉控制器会话的待确认授权"
    );
}

/// 关闭开关应中断本机作为**被控端**的会话（与上一条形成对照）。
#[tokio::test]
async fn disabling_aborts_controlled_session() {
    let mgr = manager(true);
    // 安装空平台实现，让被控端路径可用。
    mgr.install_platform(
        Arc::new(crate::controlled::EmptyScreenSource),
        Arc::new(crate::controlled::NullInputSink),
    );
    mgr.handle_control_message(ControlMessage::RemoteCapability {
        params: Some(params()),
    });
    // 策略为 Auto + 已装平台：直接接受，进入被控 active（未 attach，不会真发消息）。
    mgr.handle_control_message(ControlMessage::RemoteSessionIncoming {
        session_id: "s-ctl".to_owned(),
        token: "t".to_owned(),
        from_name: "peer".to_owned(),
        mode: RemoteMode::Control,
    });
    assert_eq!(
        mgr.snapshot().active.as_ref().map(|a| a.role),
        Some(SessionRole::Controlled),
        "应进入被控会话"
    );

    mgr.set_enabled(false);

    assert!(mgr.snapshot().active.is_none(), "关闭开关应中断被控会话");
}

/// 空 `session_id` 的拒绝也必须清掉 active：它会把 `pending_grant` 清空，使兜底的
/// `on_wait_timeout` 失效；若在这里直接 `return`，UI 将永久停在 `Negotiating`。
#[tokio::test]
async fn empty_sid_rejection_clears_active() {
    let mgr = manager(true);
    mgr.handle_control_message(ControlMessage::RemoteCapability {
        params: Some(params()),
    });
    // 请求 A 先拿到授权。
    mgr.handle_control_message(ControlMessage::RemoteConnectGrant {
        session_id: "s-a".to_owned(),
        token: "t".to_owned(),
        target_client: "987654321".to_owned(),
        target_platform: "linux".to_owned(),
        params: params(),
    });
    // 请求 B 到来：多开后两条并存（不再取代 A），焦点落在最新的 B。
    mgr.handle_control_message(ControlMessage::RemoteConnectGrant {
        session_id: "s-b".to_owned(),
        token: "t".to_owned(),
        target_client: "987654321".to_owned(),
        target_platform: "linux".to_owned(),
        params: params(),
    });
    assert_eq!(
        mgr.snapshot()
            .active
            .as_ref()
            .map(|a| a.session_id.as_str()),
        Some("s-b")
    );

    // 服务端在会话签发前拒绝（空 sid，如目标离线/未开启被控）：只清**最早一个**未建立的
    // 占位（s-a），后来的 s-b 不受影响。
    mgr.handle_control_message(ControlMessage::RemoteSessionResponse {
        session_id: String::new(),
        accepted: false,
        reason: Some("目标不在线".to_owned()),
    });

    let sids: Vec<String> = mgr
        .snapshot()
        .sessions
        .iter()
        .map(|s| s.session_id.clone())
        .collect();
    assert_eq!(
        sids,
        vec!["s-b".to_owned()],
        "空 sid 拒绝应只清最早的占位 s-a"
    );
    assert_eq!(
        mgr.snapshot()
            .active
            .as_ref()
            .map(|a| a.session_id.as_str()),
        Some("s-b"),
        "s-b 应保留且仍是焦点"
    );
    assert_eq!(
        mgr.snapshot().last_error.as_deref(),
        Some("目标不在线"),
        "应记录拒绝原因"
    );
    {
        let inner = mgr.lock_inner();
        assert!(
            inner.pending_grants.iter().all(|g| g.session_id != "s-a"),
            "s-a 的授权应被清掉"
        );
        assert!(
            inner.pending_grants.iter().any(|g| g.session_id == "s-b"),
            "s-b 的授权不得被误伤"
        );
    }

    // 单会话场景（唯一占位）：空 sid 拒绝后会话清空、不留 Negotiating（与旧行为等价）。
    let mgr = manager(true);
    mgr.handle_control_message(ControlMessage::RemoteCapability {
        params: Some(params()),
    });
    mgr.handle_control_message(ControlMessage::RemoteConnectGrant {
        session_id: "s-only".to_owned(),
        token: "t".to_owned(),
        target_client: "987654321".to_owned(),
        target_platform: "linux".to_owned(),
        params: params(),
    });
    mgr.handle_control_message(ControlMessage::RemoteSessionResponse {
        session_id: String::new(),
        accepted: false,
        reason: Some("目标不在线".to_owned()),
    });
    assert!(
        mgr.snapshot().active.is_none(),
        "空 sid 拒绝后不得把 active 留在 Negotiating"
    );
    assert_eq!(mgr.snapshot().sessions.len(), 0, "单会话占位清掉后应无会话");
    assert_eq!(
        mgr.snapshot().last_error.as_deref(),
        Some("目标不在线"),
        "应记录拒绝原因"
    );
}

/// 空 `session_id` 的拒绝只该清「尚未建立」的占位协商，**不得**掐断已建立的会话。
///
/// 回归用例：控制器在一条会话正跑着时又去点另一个离线对端，服务端在签发会话之前就拒绝
/// （`session_id` 为空）。`conclude_session(None, _)` 的 `None` 语义是「当前任意会话」，于是
/// 会把那条**已建立**的会话一并中断，还把「对端离线」写成它的失败原因——用户看到的是
/// 「好好的会话被人点没了」。
#[tokio::test]
async fn empty_sid_denial_keeps_established_session() {
    for role in [SessionRole::Controller, SessionRole::Controlled] {
        let mgr = manager(true);
        // 直接摆出「已建立」状态（真实路径由 `mark_active` 置位，这里不必跑真实会话）。
        let cancel = mgr.seed_session("s1", role, true);

        mgr.handle_control_message(ControlMessage::RemoteSessionResponse {
            session_id: String::new(),
            accepted: false,
            reason: Some("对端离线".to_owned()),
        });

        let snap = mgr.snapshot();
        assert!(
            snap.active.is_some(),
            "{role:?} 已建立的会话不得被空 sid 拒绝掐断"
        );
        assert_eq!(
            snap.active.expect("应保留会话").session_id,
            "s1",
            "{role:?} 应保留原会话"
        );
        assert_eq!(
            snap.last_error.as_deref(),
            Some("对端离线"),
            "用户仍应看到拒绝原因"
        );
        assert!(!cancel.is_cancelled(), "{role:?} 的中断信号不得被触发");
    }
}

/// 乱序防御（被控端确认先于授权到达）：确认按 sid 暂存，授权后到时立即消费并建立，
/// 不得退化成空等 `approval_wait_timeout`（60s）。
#[tokio::test]
async fn early_accept_survives_grant_start() {
    let mgr = manager(true);
    mgr.handle_control_message(ControlMessage::RemoteCapability {
        params: Some(params()),
    });
    // 确认先到（授权还没来）→ 按 sid 暂存。
    mgr.handle_control_message(ControlMessage::RemoteSessionResponse {
        session_id: "s3".into(),
        accepted: true,
        reason: None,
    });
    assert!(
        mgr.lock_inner().early_accepts.iter().any(|s| s == "s3"),
        "确认应先被暂存"
    );

    // 授权后到 → 必须立即建立（授权当场被消费），而不是重新武装等待。
    mgr.handle_control_message(ControlMessage::RemoteConnectGrant {
        session_id: "s3".into(),
        token: "t3".into(),
        target_client: "987654321".into(),
        target_platform: "linux".into(),
        params: params(),
    });

    assert!(
        mgr.lock_inner().pending_grants.is_empty(),
        "确认已到，授权应被立即消费（修复前会退化成 arm_wait_timeout 空等 60s）"
    );
    assert!(
        mgr.lock_inner().early_accepts.is_empty(),
        "暂存应被消费掉，不留残留"
    );
}

/// `finish_session` 按输入定 `deliberate`：`Ok(deliberate:true)` → `true`（主动结束）；
/// `Ok(deliberate:false)` 与 `Err(_)` → `false`（连接是断的/失败的）。`false` 是断线自动
/// 重连的唯一判据，判错会让「用户主动挂断」被当成断线而自动重连回来。
#[tokio::test]
async fn finish_session_records_end_and_deliberate_flag() {
    let cases = [
        (
            Ok(SessionEnd {
                reason: "用户中断".to_owned(),
                deliberate: true,
            }),
            true,
        ),
        (
            Ok(SessionEnd {
                reason: "对端已关闭连接".to_owned(),
                deliberate: false,
            }),
            false,
        ),
        (Err(RemoteError::Signaling("boom".to_owned())), false),
    ];
    for (input, expected_deliberate) in cases {
        let mgr = manager(true);
        // 摆出一个已建立的会话槽位；会话级读数现在存在槽位的 `SessionReadings` 里。
        let _cancel = mgr.seed_session("s1", SessionRole::Controller, true);
        mgr.apply_readings("s1", |r| {
            r.latency_ms = Some(42);
            r.transport = Some(TransportPath::Relay);
            // 阶段 3 的编解码读数同样是**会话级**的，必须一起清（曾经漏掉，旧值跨会话残留）。
            r.encode_ms = Some(8);
            r.encode_capture_us = Some(5000);
            r.encode_skipped = Some(7);
            r.encode_fps = Some(12);
            r.encode_kbps = Some(4000);
            r.encode_keyframes = Some(1);
            r.encode_idr_kbps = Some(300);
            r.encode_p_kbps = Some(3700);
            r.encode_changed_permille = Some(30);
            r.decode_ms = Some(11);
            r.recv_kbps = Some(3800);
            r.decode_frames = Some(55);
            r.decode_packets = Some(400);
            r.decode_dropped = Some(3);
            // v8 新增的会话级读数同样必须被清（否则角标会显示上一场的「对端平台/编码器」）。
            r.codec = Some(crate::session::CodecId::H264);
            r.encode_dims = Some((1920, 1080));
            r.decode_backend = Some("MF DXVA".to_owned());
            r.decode_adapter = Some("NVIDIA".to_owned());
            r.decode_hardware = Some(true);
            r.host = Some(crate::session::HostStats::default());
            r.transport_stats = Some(crate::stats::TransportStats::default());
            r.e2e_ms = Some(42);
            r.jitter_ms = Some(3);
            r.decode_backlog = Some(2);
            r.clock_offset_us = Some(1234);
        });

        mgr.finish_session("s1", input);

        let snap = mgr.snapshot();
        assert!(snap.active.is_none(), "会话应被清空");
        assert!(snap.sessions.is_empty(), "会话摘要列表应清空");
        assert_eq!(snap.latency_ms, None, "延迟读数应清零");
        assert_eq!(snap.transport, None, "路径应清零");
        assert_eq!(snap.encode_ms, None, "编码耗时读数应清零");
        assert_eq!(snap.encode_capture_us, None, "采集耗时读数应清零");
        assert_eq!(snap.encode_skipped, None, "跳过帧数读数应清零");
        assert_eq!(snap.encode_fps, None, "编码帧率读数应清零");
        assert_eq!(snap.encode_kbps, None, "编码码率读数应清零");
        assert_eq!(snap.encode_keyframes, None, "关键帧数读数应清零");
        assert_eq!(snap.encode_idr_kbps, None, "关键帧码率读数应清零");
        assert_eq!(snap.encode_p_kbps, None, "普通帧码率读数应清零");
        assert_eq!(snap.encode_changed_permille, None, "变化面积读数应清零");
        assert_eq!(snap.decode_ms, None, "解码耗时读数应清零");
        assert_eq!(snap.recv_kbps, None, "收码率读数应清零");
        assert_eq!(snap.decode_frames, None, "解码帧数读数应清零");
        assert_eq!(snap.decode_packets, None, "收包数读数应清零");
        assert_eq!(snap.decode_dropped, None, "丢包数读数应清零");
        assert_eq!(snap.codec, None, "codec 读数应清零");
        assert_eq!(snap.encode_dims, None, "编码尺寸读数应清零");
        assert_eq!(snap.decode_backend, None, "解码后端读数应清零");
        assert_eq!(snap.decode_adapter, None, "解码适配器读数应清零");
        assert_eq!(snap.decode_hardware, None, "硬件解码标志应清零");
        assert_eq!(snap.host, None, "对端遥测应清零");
        assert_eq!(snap.transport_stats, None, "可靠层读数应清零");
        assert_eq!(snap.e2e_ms, None, "端到端读数应清零");
        assert_eq!(snap.jitter_ms, None, "抖动读数应清零");
        assert_eq!(snap.decode_backlog, None, "解码积压应清零");
        assert_eq!(snap.clock_offset_us, None, "时钟偏差应清零");
        let (sid, end) = snap.session_end.expect("应写入 session_end");
        assert_eq!(sid, "s1");
        assert_eq!(
            end.deliberate, expected_deliberate,
            "deliberate 判定错误：{end:?}"
        );
    }
}

// ── 多开（多会话）用例 ─────────────────────────────────────────────

/// 注入一次控制器授权（`RemoteConnectGrant`）。
fn grant_controller(mgr: &Arc<RemoteManager>, session_id: &str, target: &str) {
    mgr.handle_control_message(ControlMessage::RemoteConnectGrant {
        session_id: session_id.to_owned(),
        token: format!("tok-{session_id}"),
        target_client: target.to_owned(),
        target_platform: "linux".to_owned(),
        params: params(),
    });
}

/// ① 两个控制器会话并发存在且互不干扰：统计事件按 sid 写进各自槽位，摘要/投影各归各的。
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "用例要一次性覆盖槽位隔离、投影、摘要与错位事件防御，拆开反而看不出全貌"
)]
async fn two_controller_sessions_coexist_with_isolated_readings() {
    let mgr = manager(true);
    mgr.handle_control_message(ControlMessage::RemoteCapability {
        params: Some(params()),
    });
    grant_controller(&mgr, "s-a", "peer-a");
    grant_controller(&mgr, "s-b", "peer-b");

    let snap = mgr.snapshot();
    assert_eq!(snap.sessions.len(), 2, "两个控制器会话应并存");
    assert_eq!(snap.sessions[0].session_id, "s-a");
    assert_eq!(snap.sessions[1].session_id, "s-b");
    assert!(!snap.sessions[0].focused, "a 不应是焦点");
    assert!(snap.sessions[1].focused, "最新受理的 b 应为焦点");
    assert_eq!(
        snap.active.as_ref().map(|a| a.session_id.as_str()),
        Some("s-b")
    );
    assert_eq!(snap.sessions[0].peer_client, "peer-a");
    assert_eq!(snap.sessions[1].peer_client, "peer-b");

    // 统计事件按会话写进各自槽位。
    apply_session_stats(&mgr, "s-a", SessionStats::Rtt(Duration::from_millis(120)));
    apply_session_stats(&mgr, "s-b", SessionStats::Rtt(Duration::from_millis(40)));
    apply_session_stats(
        &mgr,
        "s-a",
        SessionStats::TransportPath {
            session_id: "s-a".to_owned(),
            path: TransportPath::Relay,
        },
    );
    apply_session_stats(
        &mgr,
        "s-b",
        SessionStats::TransportPath {
            session_id: "s-b".to_owned(),
            path: TransportPath::Direct,
        },
    );
    // 事件自带的 sid 与泵绑定 sid 不一致时不得写入（迟到/错位事件防御）。
    apply_session_stats(
        &mgr,
        "s-b",
        SessionStats::TransportPath {
            session_id: "s-a".to_owned(),
            path: TransportPath::Punch,
        },
    );

    let snap_b = mgr.snapshot();
    assert_eq!(snap_b.latency_ms, Some(40), "焦点 b 应投影 b 的延迟");
    assert_eq!(snap_b.transport, Some(TransportPath::Direct));
    assert_eq!(
        snap_b
            .sessions
            .iter()
            .find(|s| s.session_id == "s-a")
            .and_then(|s| s.latency_ms),
        Some(120),
        "摘要里 a 的延迟应来自 a 的槽位"
    );
    assert_eq!(
        snap_b
            .sessions
            .iter()
            .find(|s| s.session_id == "s-a")
            .and_then(|s| s.transport),
        Some(TransportPath::Relay),
        "摘要里 a 的路径应来自 a 的槽位"
    );

    let snap_a = mgr.snapshot_for("s-a").expect("a 应存在");
    assert_eq!(
        snap_a.latency_ms,
        Some(120),
        "snapshot_for(a) 应取 a 的读数"
    );
    assert_eq!(
        snap_a.transport,
        Some(TransportPath::Relay),
        "错位事件不得覆盖 a 的路径"
    );
    assert_eq!(
        snap_a.active.as_ref().map(|a| a.session_id.as_str()),
        Some("s-a")
    );
    assert!(
        snap_a
            .sessions
            .iter()
            .any(|s| s.session_id == "s-b" && s.focused),
        "focused 标志按真实焦点保留"
    );
    assert!(
        mgr.snapshot_for("nope").is_none(),
        "不存在的会话应返回 None"
    );
    assert_eq!(
        mgr.snapshot()
            .active
            .as_ref()
            .map(|a| a.session_id.as_str()),
        Some("s-b"),
        "snapshot_for 只读，焦点仍是 b"
    );
    {
        let inner = mgr.lock_inner();
        assert_eq!(
            inner
                .session("s-a")
                .expect("a 槽位应存在")
                .readings
                .latency_ms,
            Some(120)
        );
        assert_eq!(
            inner
                .session("s-b")
                .expect("b 槽位应存在")
                .readings
                .latency_ms,
            Some(40)
        );
    }
}

/// ② focus 切换后 `snapshot()` / `active` 投影到新焦点，`snapshot_for` 各取各的；不存在返回 false。
#[tokio::test]
async fn focus_switch_projects_new_focus() {
    let mgr = manager(true);
    grant_controller(&mgr, "s-a", "peer-a");
    grant_controller(&mgr, "s-b", "peer-b");
    apply_session_stats(&mgr, "s-a", SessionStats::Rtt(Duration::from_millis(90)));
    apply_session_stats(&mgr, "s-b", SessionStats::Rtt(Duration::from_millis(30)));

    assert!(mgr.focus_session("s-a"), "切入已存在的会话应成功");
    let snap = mgr.snapshot();
    assert_eq!(
        snap.active.as_ref().map(|a| a.session_id.as_str()),
        Some("s-a")
    );
    assert_eq!(snap.latency_ms, Some(90), "切焦点后读数应投影到新焦点");
    assert_eq!(mgr.focused_session().as_deref(), Some("s-a"));
    let a = snap
        .sessions
        .iter()
        .find(|s| s.session_id == "s-a")
        .expect("摘要应含 a");
    let b = snap
        .sessions
        .iter()
        .find(|s| s.session_id == "s-b")
        .expect("摘要应含 b");
    assert!(a.focused && !b.focused, "摘要 focused 标记应同步");

    assert!(
        mgr.focus_session("s-a"),
        "已在焦点的会话仍返回 true（幂等）"
    );
    assert!(!mgr.focus_session("missing"), "不存在的会话返回 false");
    assert_eq!(
        mgr.focused_session().as_deref(),
        Some("s-a"),
        "失败的切换不改变焦点"
    );

    // snapshot_for(b) 给出 b 自己的读数与 active 信息，但 focused 标记仍是真实焦点 a。
    let sb = mgr.snapshot_for("s-b").expect("b 应存在");
    assert_eq!(
        sb.active.as_ref().map(|a| a.session_id.as_str()),
        Some("s-b")
    );
    assert_eq!(sb.latency_ms, Some(30));
    assert!(sb
        .sessions
        .iter()
        .any(|s| s.session_id == "s-a" && s.focused));
    assert!(sb
        .sessions
        .iter()
        .any(|s| s.session_id == "s-b" && !s.focused));
    assert_eq!(
        mgr.snapshot()
            .active
            .as_ref()
            .map(|a| a.session_id.as_str()),
        Some("s-a"),
        "snapshot_for 不改焦点"
    );
}

/// ③ `abort_session(a)` 只结束 a：b 不受影响并接管焦点；会话句柄随状态同步。
#[tokio::test]
async fn abort_session_only_ends_that_session() {
    let mgr = manager(true);
    let (tx, mut rx) = mpsc::channel(16);
    mgr.attach(tx);
    grant_controller(&mgr, "s-a", "peer-a");
    grant_controller(&mgr, "s-b", "peer-b");

    let handle_a = mgr.session_handle("s-a");
    assert_eq!(handle_a.id(), "s-a");
    assert!(handle_a.is_alive());
    assert!(handle_a.snapshot().active.is_some());

    assert_eq!(
        mgr.snapshot()
            .active
            .as_ref()
            .map(|a| a.session_id.as_str()),
        Some("s-b")
    );
    mgr.abort_session("s-a");

    // 只发了 a 的 RemoteSessionEnd。
    let mut ended = Vec::new();
    while let Ok(msg) = rx.try_recv() {
        if let ControlMessage::RemoteSessionEnd { session_id, reason } = msg {
            ended.push((session_id, reason));
        }
    }
    assert_eq!(ended, vec![("s-a".to_owned(), "用户中断".to_owned())]);

    let snap = mgr.snapshot();
    assert_eq!(snap.sessions.len(), 1, "只应剩 b");
    assert_eq!(snap.sessions[0].session_id, "s-b");
    assert!(snap.sessions[0].focused);
    assert_eq!(
        snap.active.as_ref().map(|a| a.session_id.as_str()),
        Some("s-b"),
        "b 不受影响且成为焦点"
    );
    assert!(!handle_a.is_alive(), "a 的句柄应报告不再存活");
    assert!(mgr.session_handle("s-b").is_alive());
    assert!(mgr.snapshot_for("s-a").is_none());
    {
        let inner = mgr.lock_inner();
        assert!(
            inner.pending_grants.iter().all(|g| g.session_id != "s-a"),
            "a 的待确认授权应一并清掉"
        );
        assert!(
            inner.pending_grants.iter().any(|g| g.session_id == "s-b"),
            "b 的待确认授权不得被误伤"
        );
    }
    // 幂等：重复中止不 panic、不影响 b。
    mgr.abort_session("s-a");
    assert_eq!(mgr.snapshot().sessions.len(), 1);
    assert!(mgr.session_handle("s-b").is_alive());
}

/// 后台重连（`request_connect_background`）建出的新会话不抢焦点：多开时用户正在看的那条
/// 会话保持焦点（单窗口里不被切标签）；但没有会话焦点时仍接管。
#[tokio::test]
async fn background_reconnect_does_not_steal_focus() {
    let mgr = manager(true);
    mgr.handle_control_message(ControlMessage::RemoteCapability {
        params: Some(params()),
    });
    grant_controller(&mgr, "s-a", "peer-a");
    assert_eq!(
        mgr.snapshot().active.as_ref().map(|a| a.session_id.as_str()),
        Some("s-a")
    );

    mgr.request_connect_background("peer-b", RemoteMode::Control);
    grant_controller(&mgr, "s-b", "peer-b");
    let snap = mgr.snapshot();
    assert_eq!(snap.sessions.len(), 2);
    assert_eq!(
        snap.active.as_ref().map(|a| a.session_id.as_str()),
        Some("s-a"),
        "后台重连建出的会话不得抢走焦点"
    );
    assert!(
        snap.sessions
            .iter()
            .any(|s| s.session_id == "s-b" && !s.focused),
        "新会话应存在但非焦点"
    );

    // 没有任何会话时，后台重连仍要接管焦点（否则会话窗口不显示它）。
    let empty = manager(true);
    empty.handle_control_message(ControlMessage::RemoteCapability {
        params: Some(params()),
    });
    empty.request_connect_background("peer-c", RemoteMode::ViewOnly);
    grant_controller(&empty, "s-c", "peer-c");
    assert_eq!(
        empty
            .snapshot()
            .active
            .as_ref()
            .map(|a| a.session_id.as_str()),
        Some("s-c")
    );
}

/// ④ request_connect 可并发多次：各 grant 按 target_client 取各自最早一条请求的 mode。
#[tokio::test]
async fn request_connect_matches_each_grant_by_target_fifo() {
    let mgr = manager(true);
    mgr.handle_control_message(ControlMessage::RemoteCapability {
        params: Some(params()),
    });
    let (tx, mut rx) = mpsc::channel(32);
    mgr.attach(tx);
    let _ = rx.try_recv(); // attach 的 announce

    mgr.request_connect("peer-a", RemoteMode::ViewOnly);
    mgr.request_connect("peer-b", RemoteMode::FileTransfer);
    mgr.request_connect("peer-a", RemoteMode::Control);

    // 发出的连接请求按调用顺序，且没有被后续请求中止/覆盖。
    let mut sent = Vec::new();
    while let Ok(msg) = rx.try_recv() {
        if let ControlMessage::RemoteConnectRequest {
            target_client,
            mode,
        } = msg
        {
            sent.push((target_client, mode));
        }
    }
    assert_eq!(
        sent,
        vec![
            ("peer-a".to_owned(), RemoteMode::ViewOnly),
            ("peer-b".to_owned(), RemoteMode::FileTransfer),
            ("peer-a".to_owned(), RemoteMode::Control),
        ]
    );

    // 先授权 peer-b：取到 FileTransfer，且不消耗 peer-a 的请求。
    grant_controller(&mgr, "s-b", "peer-b");
    assert_eq!(
        mgr.snapshot_for("s-b")
            .expect("b 应存在")
            .active
            .expect("b 应有 active")
            .mode,
        RemoteMode::FileTransfer
    );
    // 两次授权 peer-a：分别取到最早的 ViewOnly 与随后的 Control。
    grant_controller(&mgr, "s-a1", "peer-a");
    grant_controller(&mgr, "s-a2", "peer-a");
    assert_eq!(
        mgr.snapshot_for("s-a1")
            .expect("a1 应存在")
            .active
            .expect("a1 应有 active")
            .mode,
        RemoteMode::ViewOnly
    );
    assert_eq!(
        mgr.snapshot_for("s-a2")
            .expect("a2 应存在")
            .active
            .expect("a2 应有 active")
            .mode,
        RemoteMode::Control
    );

    // 没有匹配请求的授权回退 Control。
    grant_controller(&mgr, "s-unknown", "peer-z");
    assert_eq!(
        mgr.snapshot_for("s-unknown")
            .expect("unknown 应存在")
            .active
            .expect("unknown 应有 active")
            .mode,
        RemoteMode::Control
    );
    assert_eq!(mgr.snapshot().sessions.len(), 4, "四次授权应并存四个会话");
}

/// ⑤ 会话结束自动转移焦点：交给剩余会话中 `started_at_ms` 最大的一个；全部结束则回到无会话。
#[tokio::test]
async fn finish_session_transfers_focus() {
    let mgr = manager(true);
    grant_controller(&mgr, "s-a", "peer-a");
    grant_controller(&mgr, "s-b", "peer-b");
    grant_controller(&mgr, "s-c", "peer-c");
    assert_eq!(
        mgr.snapshot()
            .active
            .as_ref()
            .map(|a| a.session_id.as_str()),
        Some("s-c")
    );

    // 结束焦点 c：移交给剩下 a/b 中 started_at_ms 最大的（b）。
    mgr.finish_session(
        "s-c",
        Ok(SessionEnd {
            reason: "对端已关闭连接".to_owned(),
            deliberate: false,
        }),
    );
    let snap = mgr.snapshot();
    assert_eq!(
        snap.active.as_ref().map(|a| a.session_id.as_str()),
        Some("s-b"),
        "焦点应移交给最新的剩余会话 b"
    );
    assert_eq!(snap.sessions.len(), 2);
    assert_eq!(
        snap.session_end,
        Some((
            "s-c".to_owned(),
            SessionEnd {
                reason: "对端已关闭连接".to_owned(),
                deliberate: false,
            }
        ))
    );
    assert_eq!(snap.last_error, None, "正常结束不记 last_error");

    // 结束非焦点会话 a：焦点不动，失败写 last_error。
    mgr.finish_session("s-a", Err(RemoteError::Signaling("boom".to_owned())));
    let snap = mgr.snapshot();
    assert_eq!(
        snap.active.as_ref().map(|a| a.session_id.as_str()),
        Some("s-b"),
        "结束非焦点会话不动焦点"
    );
    assert_eq!(snap.last_error.as_deref(), Some("signaling error: boom"));
    assert_eq!(snap.sessions.len(), 1);

    // 结束最后一个：焦点清空、active 为 None、读数清零。
    mgr.finish_session(
        "s-b",
        Ok(SessionEnd {
            reason: "用户中断".to_owned(),
            deliberate: true,
        }),
    );
    let snap = mgr.snapshot();
    assert!(snap.active.is_none());
    assert_eq!(snap.sessions.len(), 0, "全部结束后会话列表应为空");
    assert_eq!(mgr.focused_session(), None);
    // 迟到的 finish 不改变任何状态。
    mgr.finish_session("s-b", Err(RemoteError::Signaling("late".to_owned())));
    assert_eq!(mgr.snapshot().sessions.len(), 0, "迟到 finish 不得复活会话");
}

/// `abort_active` 只中止焦点会话（单会话时与旧行为一致）；`on_disconnected` 清空全部会话。
#[tokio::test]
async fn abort_active_is_focus_only_and_disconnect_clears_all() {
    let mgr = manager(true);
    let (tx, _rx) = mpsc::channel(16);
    mgr.attach(tx);
    grant_controller(&mgr, "s-a", "peer-a");
    grant_controller(&mgr, "s-b", "peer-b");
    assert_eq!(
        mgr.snapshot()
            .active
            .as_ref()
            .map(|a| a.session_id.as_str()),
        Some("s-b")
    );

    mgr.abort_active();
    let snap = mgr.snapshot();
    assert_eq!(
        snap.sessions
            .iter()
            .map(|s| s.session_id.as_str())
            .collect::<Vec<_>>(),
        vec!["s-a"],
        "只应中止焦点的 b"
    );
    assert_eq!(
        snap.active.as_ref().map(|a| a.session_id.as_str()),
        Some("s-a"),
        "焦点自动移交给剩下的 a"
    );
    assert!(mgr.session_handle("s-a").is_alive());

    // 控制通道断开：取消并清空全部会话与 pending 状态。
    grant_controller(&mgr, "s-c", "peer-c");
    mgr.on_disconnected();
    let snap = mgr.snapshot();
    assert!(!snap.connected);
    assert!(snap.sessions.is_empty(), "断开后应清空全部会话");
    assert!(snap.active.is_none());
    assert!(mgr.focused_session().is_none());
    let inner = mgr.lock_inner();
    assert_eq!(inner.sessions.len(), 0, "断开后槽位表应为空");
    assert_eq!(inner.pending_grants.len(), 0, "断开后授权表应为空");
    assert_eq!(inner.early_accepts.len(), 0, "断开后乱序暂存应为空");
    assert_eq!(
        inner.pending_connects.len(),
        0,
        "断开后待匹配连接请求应为空"
    );
}

/// 画面上报目标按会话独立：factory 在槽位创建时按 session_id 调用一次并固定给该会话。
#[tokio::test]
async fn frame_sink_factory_is_called_once_per_session() {
    let mgr = manager(true);
    let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorder = Arc::clone(&seen);
    mgr.install_frame_sink_factory(Arc::new(move |session_id: &str| {
        recorder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(session_id.to_owned());
        Arc::new(RecordingSink) as Arc<dyn FrameSink>
    }));
    grant_controller(&mgr, "s-a", "peer-a");
    grant_controller(&mgr, "s-b", "peer-b");
    let got = seen
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert_eq!(got, vec!["s-a".to_owned(), "s-b".to_owned()]);
    // 每个槽位各自持有 sink（两个不同实例，不是共享单例）。
    let inner = mgr.lock_inner();
    let a = inner.session("s-a").and_then(|s| s.frame_sink.clone());
    let b = inner.session("s-b").and_then(|s| s.frame_sink.clone());
    let (Some(a), Some(b)) = (a, b) else {
        panic!("两个控制器槽位都应持有 frame_sink");
    };
    assert!(
        !Arc::ptr_eq(&a, &b),
        "不同会话应各自持有专属 sink，而不是共享单例"
    );
}

/// 会话作用域命令互不串台：输入缓冲、显示器选择、命令通道都按会话独立。
#[tokio::test]
async fn session_scoped_commands_do_not_leak_between_sessions() {
    let mgr = manager(true);
    grant_controller(&mgr, "s-a", "peer-a");
    grant_controller(&mgr, "s-b", "peer-b"); // 焦点 = b

    // 输入：只投给 a 的事件不得出现在 b 的缓冲里。
    let mv = InputEvent::MouseMove {
        x: 7,
        y: 9,
        display: 0,
    };
    mgr.send_input_for("s-a", mv);
    {
        let inner = mgr.lock_inner();
        let a = inner.session("s-a").expect("a 槽位应存在");
        let b = inner.session("s-b").expect("b 槽位应存在");
        assert!(
            a.input.as_ref().is_some_and(|i| i.has_pending()),
            "a 的输入缓冲应有事件"
        );
        assert!(
            !b.input.as_ref().is_some_and(|i| i.has_pending()),
            "b 的输入缓冲不得收到 a 的事件"
        );
    }

    // 显示器选择：只写 a 的读数并发命令到 a 的命令通道。
    mgr.select_display_for("s-a", 2);
    assert_eq!(
        mgr.snapshot_for("s-a").expect("a 应存在").selected_display,
        2
    );
    assert_eq!(
        mgr.snapshot_for("s-b").expect("b 应存在").selected_display,
        0,
        "b 的读数不受 a 的命令影响"
    );
    assert_eq!(
        mgr.snapshot().selected_display,
        0,
        "焦点 b 的投影仍是 b 的读数"
    );

    // 命令通道：a 的命令只到 a 的 cmd_rx。
    mgr.send_clipboard_for("s-a", "hello-a".to_owned());
    let mut inner = mgr.lock_inner();
    let grant_a = inner
        .pending_grants
        .iter_mut()
        .find(|g| g.session_id == "s-a")
        .expect("a 的授权应存在");
    assert!(matches!(
        grant_a.cmd_rx.try_recv(),
        Ok(ControllerCommand::SelectDisplay(2))
    ));
    assert!(matches!(
        grant_a.cmd_rx.try_recv(),
        Ok(ControllerCommand::Clipboard(text)) if text == "hello-a"
    ));
    let grant_b = inner
        .pending_grants
        .iter_mut()
        .find(|g| g.session_id == "s-b")
        .expect("b 的授权应存在");
    assert!(
        grant_b.cmd_rx.try_recv().is_err(),
        "b 的命令通道不得收到 a 的命令"
    );
}

/// 惰性解码器探测：构造管理器不探测；第一次取控制器解码器工厂才调一次，此后走缓存。
#[test]
fn lazy_decoder_probe_runs_once_on_first_controller_session() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let mgr = RemoteManager::new(RemoteManagerConfig {
        server_host: "tunnel.example:8080".to_owned(),
        self_client_name: "lazy-probe".to_owned(),
        platform: "linux".to_owned(),
        displays: 1,
        enabled: false,
        establisher: Arc::new(NeverEstablisher),
        allow_native_resolution: false,
        encode: EncodeOptions::default(),
        share_dir: None,
        download_dir: std::env::temp_dir(),
        approval_policy: ApprovalPolicy::Auto,
        h264_encoder_factory: None,
        h264_decoder_factory: None,
        h265_encoder_factory: None,
        h265_decoder_factory: None,
        lazy_decoder_factories: Some(Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            (None, None)
        })),
        controller_prefer_h265: true,
        controller_prefer_444: false,
        allow_444: false,
        audio_source: None,
        audio_sink: None,
        audio_enabled: false,
        audio_allowed: Arc::new(AtomicBool::new(true)),
        punch_migration: false,
    });
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "构造管理器阶段不得探测解码器"
    );
    let _ = mgr.controller_decoder_factories();
    let _ = mgr.controller_decoder_factories();
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "只在第一次构造控制器会话时探测一次，之后走缓存"
    );
}
