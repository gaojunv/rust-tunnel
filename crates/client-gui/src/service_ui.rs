//! 无人值守模式的界面逻辑：**可移植纯逻辑** + `#[cfg(windows)]` 胶水。
//!
//! # 一个开关，而不是一套安装流程
//!
//! 无人值守被控端已并入客户端本体：同一个 `rust-tunnel-client-gui.exe` 既是对外窗口，
//! 也是 SCM 拉起的 SYSTEM 服务（`--service-run`）与无头实例（`--instance`）。
//! 界面只暴露一个**开关**：
//!
//! - 开启：记下当前客户端配置生成的 `host.toml` 临时文件，提权拉起**当前 exe 自己**
//!   的 `--unattended-install`（一次 UAC）：它停旧服务 → 把当前 exe 复制进
//!   `%ProgramFiles%\rust-tunnel\` 并加固 → 写 `host.toml` → 注册服务（`ImagePath`
//!   指向该副本 + `--service-run`）→ 启动并确认真的在跑。
//! - 关闭：提权拉起**当前 exe 自己**的 `--unattended-uninstall`（一次 UAC）：停服务并
//!   等实例退出 → 删除服务登记。本窗口随即恢复承载客户端身份。
//!
//! 不再有「安装服务 / 启动服务 / 停止服务 / 卸载服务」四个按钮，也不再需要旁边放一个
//! 什么 `rust-tunnel-client-service.exe`。
//!
//! # 为什么每个操作都在后台线程上跑
//!
//! `elevate::run_elevated` **阻塞到子进程结束**（`WaitForSingleObject(INFINITE)`），
//! 而提权助手要复制 exe、加固 DACL、启停服务（各有几十秒上限）。放到 UI 线程上就是
//! 界面卡死。故每个操作起一条 `std::thread`，结果经 `std::sync::mpsc` 回灌，
//! UI 每帧 [`ServiceOps::poll`] 一次；在途期间开关禁用（见 [`ServiceOps::in_flight`]）。

#![cfg_attr(
    not(windows),
    allow(dead_code, reason = "非 Windows 无服务；这些纯逻辑只被单测使用")
)]

use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use rust_tunnel_remote::ApprovalPolicy;

use crate::service_watch::{IdentityOwner, ServicePresence};

/// 本平台是否有「无人值守模式」这个概念（Windows 服务）。
pub const SERVICE_SUPPORTED: bool = cfg!(target_os = "windows");

/// 开关对应的两种后台操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceOp {
    /// 开启无人值守模式（后台写入 host.toml 快照并注册/启动服务）。
    Enable,
    /// 关闭无人值守模式（停服务并删除登记）。
    Disable,
}

impl ServiceOp {
    /// 动作名（日志与结果文案用）。
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Enable => "开启无人值守模式",
            Self::Disable => "关闭无人值守模式",
        }
    }
}

/// 开启时交给提权助手的 `host.toml` 内容。
///
/// # 为什么由 GUI 生成
///
/// GUI 本来就持有当前客户端配置（server / password / name / tls）。后台实例要的是
/// **同一份**身份，所以开启时直接把这份配置写成 `host.toml`，由提权助手落到
/// `%ProgramData%\rust-tunnel\host.toml`（那个目录只有 SYSTEM 与 Administrators 能写）。
/// 用户不必再手工去找 token、手工建文件。
///
/// # 审批策略
///
/// `approval` 取用户当前的偏好。注意 **`Confirm` 在无人值守下无人可点**：实例是无头的，
/// 接入请求会在 45 秒后超时。UI 必须把这个后果说出来（见 `ui/settings.rs`），不要静默。
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "字段与 host.toml 的键一一对应，按配置文件形状建模"
)]
pub struct HostSeed {
    /// 服务端地址（`host:port`）。
    server: String,
    /// 客户端 token（与服务端 Web 里该客户端的一致）。
    password: String,
    /// 客户端名；`None` = 实例回落到主机名（与服务端身份规则一致）。
    name: Option<String>,
    /// 是否启用 TLS。
    tls: bool,
    /// TLS SNI。
    tls_server_name: Option<String>,
    /// 是否跳过证书校验（自签证书的 TOFU 模式）。
    tls_insecure: bool,
    /// 实例日志级别。
    log: String,
    /// 接入确认策略。
    approval: ApprovalPolicy,
    /// 会话结束后是否自动锁定屏幕。
    auto_lock: bool,
    /// 被控端上限：是否允许对端请求原生分辨率（4K）编码。
    allow_native_resolution: bool,
    /// 被控端上限：是否允许对端请求 4:4:4（文字优先）。
    allow_444: bool,
    /// 是否允许向对端转发系统声音。
    audio: bool,
    /// 分阶段延迟诊断日志。
    latency_log: bool,
    /// 延迟诊断日志是否每帧一行。
    latency_log_frames: bool,
}

impl HostSeed {
    /// 从当前客户端配置构造（不改配置本身，只做一次快照）。
    #[expect(
        clippy::fn_params_excessive_bools,
        clippy::too_many_arguments,
        reason = "参数就是 host.toml 里那几组开关，打包成结构体只会让调用点多一层样板"
    )]
    #[must_use]
    pub fn from_config(
        config: &rust_tunnel_client::ClientConfig,
        approval: ApprovalPolicy,
        auto_lock: bool,
        allow_native_resolution: bool,
        allow_444: bool,
        audio: bool,
        latency_log: bool,
        latency_log_frames: bool,
    ) -> Self {
        Self {
            server: config.server.clone(),
            password: config.password.clone(),
            name: config.name.clone(),
            tls: config.tls,
            tls_server_name: config.tls_server_name.clone(),
            tls_insecure: config.tls_insecure,
            log: config.log.clone(),
            approval,
            auto_lock,
            allow_native_resolution,
            allow_444,
            audio,
            latency_log,
            latency_log_frames,
        }
    }

    /// 接入确认策略（UI 用来提示 Confirm 在无人值守下的后果）。
    #[must_use]
    pub const fn approval(&self) -> ApprovalPolicy {
        self.approval
    }

    /// 序列化成 `host.toml`（**纯函数**，可在任何平台单测）。
    ///
    /// # Errors
    ///
    /// 序列化失败时返回一句给用户看的说明（正常不会发生）。
    pub fn to_toml(&self) -> Result<String, String> {
        #[derive(serde::Serialize)]
        #[expect(
            clippy::struct_excessive_bools,
            reason = "字段与 host.toml 的键一一对应，按配置文件形状建模"
        )]
        struct File<'a> {
            server: &'a str,
            password: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            name: Option<&'a str>,
            tls: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            tls_server_name: Option<&'a str>,
            tls_insecure: bool,
            log: &'a str,
            approval: ApprovalPolicy,
            auto_lock: bool,
            allow_native_resolution: bool,
            allow_444: bool,
            audio: bool,
            latency_log: bool,
            latency_log_frames: bool,
        }
        let file = File {
            server: &self.server,
            password: &self.password,
            name: self.name.as_deref(),
            tls: self.tls,
            tls_server_name: self.tls_server_name.as_deref(),
            tls_insecure: self.tls_insecure,
            log: &self.log,
            approval: self.approval,
            auto_lock: self.auto_lock,
            allow_native_resolution: self.allow_native_resolution,
            allow_444: self.allow_444,
            audio: self.audio,
            latency_log: self.latency_log,
            latency_log_frames: self.latency_log_frames,
        };
        toml::to_string(&file).map_err(|err| format!("生成 host.toml 失败：{err}"))
    }
}

/// 把 `host.toml` 写到一个**进程私有**的临时文件，返回路径。
///
/// 提权后的助手只接受一个路径（不把 token 放进命令行，避免出现在其它用户可见的进程
/// 命令行里）。`create_new` 保证不会跟随攻击者预置的符号链接/已存在文件。
#[cfg(windows)]
fn write_temp_host_toml(seed: &HostSeed) -> Result<PathBuf, String> {
    use std::io::Write;

    let content = seed.to_toml()?;
    let dir = std::env::temp_dir();
    for attempt in 0..16_u32 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path = dir.join(format!(
            "rust-tunnel-host-{}-{nanos}-{attempt}.toml",
            std::process::id()
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                file.write_all(content.as_bytes())
                    .map_err(|err| format!("写临时 host.toml 失败（{}）：{err}", path.display()))?;
                return Ok(path);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                return Err(format!(
                    "创建临时 host.toml 失败（{}）：{err}",
                    path.display()
                ));
            }
        }
    }
    Err(String::from("创建临时 host.toml 失败：连续 16 次撞名"))
}

/// 一次开关操作的 argv（**纯函数**）。
///
/// 都交给**当前 GUI exe 自己**的提权助手入口（不再有独立服务 exe）。
#[must_use]
pub fn op_args(op: ServiceOp, host_config: Option<&Path>) -> Vec<String> {
    match op {
        ServiceOp::Enable => {
            let mut args = vec![String::from("--unattended-install")];
            if let Some(path) = host_config {
                args.push(String::from("--host-config"));
                args.push(path.to_string_lossy().into_owned());
            }
            args
        }
        ServiceOp::Disable => vec![String::from("--unattended-uninstall")],
    }
}

/// 一次操作的结果（`ElevationOutcome` 的可移植镜像）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceOpOutcome {
    /// 操作完成（子进程退出码为 0）。
    Ok,
    /// 用户在 UAC 提示上点了「否」。**不是错误**——调用方应当**静默**处理。
    Cancelled,
    /// 失败，附一句给用户看的说明。
    Failed(String),
}

/// 结果文案：`Ok` → 一行成功语；`Cancelled` → **`None`（静默）**；`Failed` → 错误文本。
#[must_use]
pub fn outcome_message(op: ServiceOp, outcome: &ServiceOpOutcome) -> Option<String> {
    match outcome {
        ServiceOpOutcome::Ok => Some(match op {
            ServiceOp::Enable => String::from("无人值守模式已开启"),
            ServiceOp::Disable => String::from("无人值守模式已关闭"),
        }),
        ServiceOpOutcome::Cancelled => None,
        ServiceOpOutcome::Failed(err) => Some(format!("{}失败：{err}", op.label())),
    }
}

/// 服务在场情况的短标签（托盘与设置页共用，措辞与 `crate::service_watch` 一致）。
///
/// 面向用户的是「开关开没开」，不是「服务装没装」。
#[must_use]
pub fn presence_label(presence: ServicePresence) -> &'static str {
    match presence {
        ServicePresence::Unknown => "未知",
        ServicePresence::Absent => "未开启",
        ServicePresence::Stopped => "已开启（未运行）",
        ServicePresence::Pending => "切换中",
        ServicePresence::Running => "已开启",
    }
}

/// 托盘只读项那一行：`无人值守：<状态>`（非 Windows 上明说仅 Windows 可用）。
#[must_use]
pub fn service_menu_text(presence: ServicePresence) -> String {
    if SERVICE_SUPPORTED {
        format!("无人值守：{}", presence_label(presence))
    } else {
        String::from("无人值守：仅 Windows 可用")
    }
}

/// 谁在承载客户端身份（设置页与状态页说法一致）。
#[must_use]
pub fn owner_label(owner: IdentityOwner) -> &'static str {
    match owner {
        IdentityOwner::Gui => "本窗口",
        IdentityOwner::Service => "无人值守后台",
    }
}

/// `host.toml` 的路径（给用户看的那一行）。
#[must_use]
pub fn host_config_path_display() -> String {
    #[cfg(windows)]
    {
        rust_tunnel_win_platform::paths::host_config_path()
            .display()
            .to_string()
    }
    #[cfg(not(windows))]
    {
        String::from("%ProgramData%\\rust-tunnel\\host.toml")
    }
}

/// 开关操作与状态的跨帧持有物：在途操作、最近结果、服务在场情况的缓存。
#[derive(Debug, Default)]
pub struct ServiceOps {
    /// 在途操作（`None` = 空闲）。同时在途只允许一个（开关在途期间禁用）。
    in_flight: Option<ServiceOp>,
    /// 最近一次操作的结果文案（`None` = 不显示；`Cancelled` 也留 `None`，即静默）。
    last_message: Option<String>,
    /// 后台线程回灌结果的接收端（有它即代表有操作在途）。
    rx: Option<Receiver<ServiceOpOutcome>>,
    /// 服务在场情况的 1 秒缓存：设置页与托盘每帧都要读，而一次查询要开 SCM 三次系统调用。
    state_cache: Option<(Instant, ServicePresence)>,
}

impl ServiceOps {
    /// 是否有操作在途（开关据此禁用）。
    #[must_use]
    pub fn in_flight(&self) -> Option<ServiceOp> {
        self.in_flight
    }

    /// 最近一次操作的结果文案。
    #[must_use]
    pub fn last_message(&self) -> Option<&str> {
        self.last_message.as_deref()
    }

    /// 在界面上留一条本地提示（未发起后台操作，例如缺少服务器配置）。
    pub fn note(&mut self, message: impl Into<String>) {
        self.last_message = Some(message.into());
    }

    /// 当前服务在场情况（windows 上带 1 秒缓存；非 windows 恒 `Unknown`）。
    #[must_use]
    pub fn presence(&mut self) -> ServicePresence {
        /// 缓存有效期：够长以省下每帧的 SCM 查询，够短以让启停/装完后的状态及时反映。
        const TTL: Duration = Duration::from_secs(1);
        if let Some((at, cached)) = self.state_cache {
            if at.elapsed() < TTL {
                return cached;
            }
        }
        let fresh = query_presence();
        self.state_cache = Some((Instant::now(), fresh));
        fresh
    }

    /// 抽干结果通道；返回 `true` 表示状态有更新（调用方据此 `request_repaint`）。
    pub fn poll(&mut self) -> bool {
        let Some(rx) = self.rx.as_ref() else {
            return false;
        };
        let result = rx.try_recv();
        match result {
            Err(TryRecvError::Empty) => false,
            Ok(outcome) => {
                if let Some(op) = self.in_flight.take() {
                    self.last_message = outcome_message(op, &outcome);
                }
                self.rx = None;
                self.state_cache = None;
                true
            }
            Err(TryRecvError::Disconnected) => {
                if let Some(op) = self.in_flight.take() {
                    self.last_message = Some(format!("{}失败：后台任务异常结束", op.label()));
                }
                self.rx = None;
                self.state_cache = None;
                true
            }
        }
    }

    /// 开启无人值守模式：带上由当前客户端配置生成的 `host.toml`，一次 UAC 完成全部步骤。
    pub fn spawn_enable(&mut self, seed: HostSeed) {
        self.spawn_op_with_seed(ServiceOp::Enable, Some(seed));
    }

    /// 关闭无人值守模式：一次 UAC 停服务并删除登记。
    pub fn spawn_disable(&mut self) {
        self.spawn_op_with_seed(ServiceOp::Disable, None);
    }

    /// 统一的入队实现：后台线程只跑 [`run_op`]，UI 线程永不阻塞。
    #[cfg(windows)]
    fn spawn_op_with_seed(&mut self, op: ServiceOp, seed: Option<HostSeed>) {
        if self.in_flight.is_some() {
            return;
        }
        self.in_flight = Some(op);
        self.last_message = None;
        let (tx, rx) = std::sync::mpsc::channel();
        self.rx = Some(rx);
        std::thread::spawn(move || {
            let outcome = run_op(op, seed);
            let _ = tx.send(outcome);
        });
    }

    #[cfg(not(windows))]
    fn spawn_op_with_seed(&mut self, op: ServiceOp, _seed: Option<HostSeed>) {
        self.last_message = Some(format!("{}：无人值守模式仅在 Windows 上可用", op.label()));
    }
}

/// 查询 SCM 并映射成本模块的 [`ServicePresence`]。
#[cfg(windows)]
fn query_presence() -> ServicePresence {
    match rust_tunnel_win_platform::service::query_state() {
        Ok(state) => crate::service_watch::presence_from_state(state),
        Err(err) => {
            tracing::debug!(?err, "查询 Windows 服务状态失败");
            ServicePresence::Unknown
        }
    }
}

#[cfg(not(windows))]
fn query_presence() -> ServicePresence {
    ServicePresence::Unknown
}

/// 执行一次开关操作：提权拉起**当前 exe 自己**的助手入口（UAC），等它结束并读退出码。
///
/// `seed` 只在 `Enable` 上生效：先写一份临时 `host.toml`，作为 `--host-config` 传给
/// 提权助手。临时文件在子进程退出后无论成败都删掉。
#[cfg(windows)]
fn run_op(op: ServiceOp, seed: Option<HostSeed>) -> ServiceOpOutcome {
    use rust_tunnel_win_platform::elevate;

    let seed = (op == ServiceOp::Enable).then_some(seed).flatten();
    let temp_host = match seed.as_ref() {
        Some(seed) => match write_temp_host_toml(seed) {
            Ok(path) => Some(path),
            Err(err) => return ServiceOpOutcome::Failed(err),
        },
        None => None,
    };

    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(err) => {
            if let Some(path) = temp_host {
                let _ = std::fs::remove_file(path);
            }
            return ServiceOpOutcome::Failed(format!("拿不到当前程序路径：{err}"));
        }
    };
    let args = op_args(op, temp_host.as_deref());
    let result = match elevate::run_elevated(&exe, &args) {
        Ok(elevate::ElevationOutcome::Completed { exit_code: 0 }) => ServiceOpOutcome::Ok,
        Ok(elevate::ElevationOutcome::Completed { exit_code }) => ServiceOpOutcome::Failed(
            format!("助手退出码 {exit_code}（详见 %ProgramData%\\rust-tunnel\\service.log）"),
        ),
        Ok(elevate::ElevationOutcome::Cancelled) => ServiceOpOutcome::Cancelled,
        Err(err) => ServiceOpOutcome::Failed(err.to_string()),
    };

    if let Some(path) = temp_host {
        let _ = std::fs::remove_file(path);
    }
    result
}

#[cfg(test)]
mod tests {
    //! 纯逻辑单测（不碰 Win32/SCM/提权，故任何平台可跑）。

    use super::*;
    use crate::service_watch::ServicePresence::{Absent, Pending, Running, Stopped, Unknown};

    #[test]
    fn op_args_enable_and_disable() {
        let host = Path::new(r"C:\Temp\host.toml");
        assert_eq!(
            op_args(ServiceOp::Enable, None),
            vec![String::from("--unattended-install")]
        );
        assert_eq!(
            op_args(ServiceOp::Enable, Some(host)),
            vec![
                String::from("--unattended-install"),
                String::from("--host-config"),
                r"C:\Temp\host.toml".to_owned(),
            ]
        );
        assert_eq!(
            op_args(ServiceOp::Disable, Some(host)),
            vec![String::from("--unattended-uninstall")]
        );
    }

    #[test]
    fn host_seed_serialises_the_same_identity_and_approval() {
        let config = rust_tunnel_client::ClientConfig {
            server: "example.com:8080".to_owned(),
            password: "to\"ken\\x".to_owned(),
            name: Some("home nas".to_owned()),
            tls: true,
            tls_insecure: false,
            log: "debug".to_owned(),
            ..Default::default()
        };
        let seed = HostSeed::from_config(
            &config,
            ApprovalPolicy::Auto,
            true,
            true,
            true,
            true,
            true,
            false,
        );
        assert_eq!(seed.approval(), ApprovalPolicy::Auto);
        let text = seed.to_toml().unwrap();
        let parsed: toml::Value = toml::from_str(&text).unwrap();
        assert_eq!(parsed["server"].as_str(), Some("example.com:8080"));
        assert_eq!(parsed["password"].as_str(), Some("to\"ken\\x"));
        assert_eq!(parsed["name"].as_str(), Some("home nas"));
        assert_eq!(parsed["approval"].as_str(), Some("Auto"));
        assert_eq!(parsed["auto_lock"].as_bool(), Some(true));
        assert_eq!(parsed["allow_native_resolution"].as_bool(), Some(true));
        assert_eq!(parsed["allow_444"].as_bool(), Some(true));
        assert_eq!(parsed["audio"].as_bool(), Some(true));
        assert_eq!(parsed["latency_log"].as_bool(), Some(true));
        assert_eq!(parsed["latency_log_frames"].as_bool(), Some(false));
        assert!(parsed.get("tls_server_name").is_none());
    }

    #[cfg(windows)]
    #[test]
    fn temp_host_config_is_created_with_the_expected_contents() {
        let config = rust_tunnel_client::ClientConfig {
            server: "127.0.0.1:8080".to_owned(),
            password: "token".to_owned(),
            ..Default::default()
        };
        let seed = HostSeed::from_config(
            &config,
            ApprovalPolicy::Confirm,
            false,
            false,
            false,
            false,
            false,
            false,
        );
        let path = write_temp_host_toml(&seed).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("server = \"127.0.0.1:8080\""), "{text}");
        assert!(text.contains("approval = \"Confirm\""), "{text}");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn outcome_message_is_silent_on_cancellation() {
        for op in [ServiceOp::Enable, ServiceOp::Disable] {
            let ok = outcome_message(op, &ServiceOpOutcome::Ok).unwrap();
            assert!(ok.contains("无人值守模式"), "{ok}");
            assert_eq!(outcome_message(op, &ServiceOpOutcome::Cancelled), None);
            let failed =
                outcome_message(op, &ServiceOpOutcome::Failed(String::from("boom"))).unwrap();
            assert!(failed.contains(op.label()), "{failed}");
            assert!(failed.contains("boom"), "{failed}");
        }
    }

    #[test]
    fn presence_label_covers_every_state_uniquely() {
        let cases = [
            (Unknown, "未知"),
            (Absent, "未开启"),
            (Stopped, "已开启（未运行）"),
            (Pending, "切换中"),
            (Running, "已开启"),
        ];
        for (presence, expected) in cases {
            assert_eq!(presence_label(presence), expected, "{presence:?}");
        }
        let mut labels: Vec<&str> = cases.iter().map(|(_, label)| *label).collect();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(labels.len(), cases.len());
    }

    #[test]
    fn service_menu_text_reflects_the_platform() {
        if SERVICE_SUPPORTED {
            assert_eq!(service_menu_text(Running), "无人值守：已开启");
            assert_eq!(service_menu_text(Absent), "无人值守：未开启");
        } else {
            assert_eq!(service_menu_text(Running), "无人值守：仅 Windows 可用");
        }
    }

    #[test]
    fn owner_label_names_both_owners() {
        assert!(owner_label(IdentityOwner::Gui).contains("本窗口"));
        assert!(owner_label(IdentityOwner::Service).contains("无人值守"));
    }

    #[test]
    fn a_fresh_service_ops_is_idle() {
        let mut ops = ServiceOps::default();
        assert!(ops.in_flight().is_none());
        assert!(ops.last_message().is_none());
        assert!(!ops.poll());
    }
}
