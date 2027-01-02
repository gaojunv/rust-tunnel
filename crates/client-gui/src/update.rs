//! 客户端自更新：控制通道桥接、下载状态机与就地替换。
//!
//! 数据面复用**既有加密控制通道**，不新开 HTTP 鉴权面——GUI 客户端只有客户端
//! token，没有管理员 JWT。
//!
//! # 流程
//!
//! 1. 服务端注册后下发 [`ControlMessage::ClientUpdateAvailable`]（或
//!    `ClientUpdateUpToDate`，它同时是「服务端支持自更新」的能力信号）。
//! 2. GUI 弹窗显示新版本号；用户确认后 `start_download` 发 `ClientUpdateRequest`。
//! 3. 服务端按分片回传；本模块**流式**写入临时文件（每个分片到达即 `write_all`，同时
//!    增量更新 SHA-256），收完后校验摘要并原子改名——整包不再驻留内存（旧实现用
//!    `Vec<u8>` 拼装，下载期间峰值 = 安装包大小）。
//! 4. GUI 线程取走 `take_staged`，调用 [`spawn_apply`]：
//!    - **Windows** 不能覆盖正在运行的 exe，故以**下载到的新 exe** 作为 updater
//!      （`--apply-update <target>`）拉起，本进程退出；updater 轮询到文件锁释放后
//!      复制自身并重启目标。
//!    - **Unix** 直接在同目录写临时文件 + 原子 rename，再拉起新进程。
//!
//! # 无人值守模式（单 exe）也自动更新
//!
//! 无人值守已并入同一个客户端 exe（`--service-run` 的服务主机监督 `--instance` 实例）。
//! 开启无人值守时，后台实例（SYSTEM）通过同一条控制通道拿到更新通告后**自动**下载
//! 新 exe，就地换掉 `%ProgramFiles%\rust-tunnel\rust-tunnel-client-gui.exe`，然后退出；
//! 服务主机（仍是旧映像、但只做监督）立刻用该路径拉起**新版本实例**。不需要 UAC、
//! 不需要停止服务，也不会把机器留在「停止了但没人重启」的状态。
//!
//! 只更新一个文件：服务主机与实例就是同一个 exe，不再有第二份服务程序需要同步版本。

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rust_tunnel_common::{ClientUpdateBridge, ClientUpdateFile, ControlMessage};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc::Sender;

/// 自动检查更新的间隔（6 小时）。服务端在每次注册时也会主动推送一次。
pub const UPDATE_CHECK_INTERVAL: Duration = Duration::from_hours(6);

/// 单个更新文件的合理上限（512 MiB）：防止异常清单把临时目录写爆。
const MAX_UPDATE_SIZE: u64 = 512 * 1024 * 1024;

/// 无人值守实例自动更新失败后的重试冷却。
const INSTANCE_RETRY_COOLDOWN: Duration = Duration::from_mins(5);

/// GUI 主程序在归档里的文件名前缀（服务端 `is_auto_update_file` 同一把尺子）。
const GUI_FILE_PREFIX: &str = "rust-tunnel-client-gui-";

/// 服务端可用的更新项（已按本机平台筛好）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailableUpdate {
    /// 版本目录名（如 `v0.36.0`）。
    pub version: String,
    /// 与本机 `os`/`arch` 匹配的客户端主程序。
    pub file: ClientUpdateFile,
}

/// 下载进度（UI 只读视图）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadProgress {
    /// 正在下载的版本。
    pub version: String,
    /// 当前文件名。
    pub name: String,
    /// 已接收字节数。
    pub received: u64,
    /// 文件总字节数（来自服务端清单）。
    pub total: u64,
    /// 当前是第几个文件（从 1 开始）。
    pub index: u32,
    /// 本轮一共几个文件。
    pub total_files: u32,
}

/// 校验完成、等待 GUI 线程执行替换的更新包。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedUpdate {
    /// 版本目录名。
    pub version: String,
    /// 已落盘的客户端 exe 临时文件。
    pub gui_path: PathBuf,
    /// 文件的期望摘要（替换前**再校验一次**，见 [`verify_staged`]）。
    pub gui_sha256: String,
}

/// UI 每帧读取的状态快照。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdateSnapshot {
    /// 有可用更新时为 `Some`。
    pub available: Option<AvailableUpdate>,
    /// 最近一次「已是最新」的版本号。
    pub up_to_date: Option<String>,
    /// 在途下载进度。
    pub download: Option<DownloadProgress>,
    /// 最近一次错误（用户关闭或重试后清空）。
    pub error: Option<String>,
    /// 是否收到过服务端更新消息（= 服务端支持自更新；老服务端恒为 `false`）。
    pub supported: bool,
    /// 用户点了「稍后」：隐藏弹窗，但保留 `available` 供设置页再次进入。
    pub dismissed: bool,
    /// 用户「跳过此版本」的版本号（与 `GuiPrefs` 镜像，供托盘线程判断是否唤醒窗口）。
    pub skipped: Option<String>,
    /// 正在执行替换（后台线程在跑，弹窗据此显示「正在更新」）。
    pub applying: bool,
}

/// 内部控制通道（`UpdateBridge` 与 `spawn_blocking` 的收尾任务共享）。
#[derive(Default)]
struct Inner {
    /// UI 可见状态。
    shared: Mutex<Shared>,
    /// 当前控制通道上行发送端（重连时热替换）。
    control: Mutex<Option<Sender<ControlMessage>>>,
    /// 无人值守实例的退出标志；`None` = GUI 模式。
    ///
    /// 实例模式下更新成功后要**退出进程**，让服务立刻拉起 `%ProgramFiles%` 里的新 exe
    /// ——这是唯一能让正在运行的 exe 映像换掉的干净办法。
    instance_exit: Option<Arc<AtomicBool>>,
}

impl Inner {
    /// 当前是否是无人值守实例（无头、由 SYSTEM 服务拉起）。
    fn is_instance(&self) -> bool {
        self.instance_exit.is_some()
    }
}

/// 桥接内部的可变状态（与 [`UpdateSnapshot`] 的只读视图分开）。
#[derive(Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "独立状态位（见过服务端消息 / 用户稍后 / 手动检查在途 / 正在替换），拆状态机更难读"
)]
struct Shared {
    /// 可用更新。
    available: Option<AvailableUpdate>,
    /// 已是最新的版本。
    up_to_date: Option<String>,
    /// 在途下载。
    download: Option<Download>,
    /// 错误文本。
    error: Option<String>,
    /// 是否见过服务端更新消息。
    supported: bool,
    /// 「稍后」标记。
    dismissed: bool,
    /// 校验完成、待替换。
    staged: Option<StagedUpdate>,
    /// 最近一次检查时间（自动/手动/服务端主动推送都算）。
    last_check: Option<Instant>,
    /// 手动检查在途：用于把「没有适用包」这类无声失败显式告诉用户。
    check_pending: bool,
    /// 「跳过此版本」的镜像（真实持久化在 `GuiPrefs`）。
    skipped: Option<String>,
    /// 替换正在进行（后台线程）。
    applying: bool,
    /// 实例模式最近一次自动更新的尝试时间（冷却用）。
    instance_attempt: Option<Instant>,
}

/// 在途下载。
struct Download {
    /// 服务端回显的传输 ID。
    transfer_id: u32,
    /// 目标版本。
    version: String,
    /// 当前文件元数据。
    file: ClientUpdateFile,
    /// 已接收字节数（同时也是下一分片的期望偏移）。
    received: u64,
    /// 流式落盘的半成品路径（`<staging>.part`）：分片到达即写入，不再整包驻留内存。
    part: PathBuf,
    /// 半成品文件的写入句柄（收完/中止时置 `None` 以在改名/删除前关闭句柄）。
    sink: Option<std::fs::File>,
    /// 增量 SHA-256：与分片写入同步更新，收完后 `finalize` 与清单摘要比对。
    hasher: Sha256,
}

impl Drop for Download {
    fn drop(&mut self) {
        // 中止路径（乱序 / 超长 / 断线 / 校验失败）落地清理：先关句柄（Windows 上打开着的
        // 文件删不掉），再删半成品。成功路径里半成品已被 rename 成正式文件，remove 失败无害。
        drop(self.sink.take());
        let _ = std::fs::remove_file(&self.part);
    }
}

/// GUI 客户端自更新桥接。
#[derive(Clone, Default)]
pub struct UpdateBridge {
    /// 共享状态。
    inner: Arc<Inner>,
}

impl UpdateBridge {
    /// 新建 GUI 模式的桥接。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 无人值守实例（`--instance`）用的桥接：**自动**下载并就地替换，不弹任何 UI。
    ///
    /// `exit` 在替换成功后置位，实例主线程据此退出，服务随即拉起新 exe。
    #[must_use]
    pub fn for_instance(exit: Arc<AtomicBool>) -> Self {
        Self {
            inner: Arc::new(Inner {
                shared: Mutex::new(Shared::default()),
                control: Mutex::new(None),
                instance_exit: Some(exit),
            }),
        }
    }

    /// 取 UI 快照。
    #[must_use]
    pub fn snapshot(&self) -> UpdateSnapshot {
        let shared = self.lock_shared();
        UpdateSnapshot {
            available: shared.available.clone(),
            up_to_date: shared.up_to_date.clone(),
            download: shared.download.as_ref().map(|d| DownloadProgress {
                version: d.version.clone(),
                name: d.file.name.clone(),
                received: d.received,
                total: d.file.size,
                index: 1,
                total_files: 1,
            }),
            error: shared.error.clone(),
            supported: shared.supported,
            dismissed: shared.dismissed,
            skipped: shared.skipped.clone(),
            applying: shared.applying,
        }
    }

    /// 同步「跳过此版本」的镜像。
    pub fn set_skipped(&self, version: Option<String>) {
        self.lock_shared().skipped = version;
    }

    /// 用户点「稍后」：隐藏弹窗（不丢 `available`）。
    pub fn dismiss(&self) {
        self.lock_shared().dismissed = true;
    }

    /// 取消「稍后」隐藏。
    pub fn undismiss(&self) {
        self.lock_shared().dismissed = false;
    }

    /// 清除错误文本。
    pub fn clear_error(&self) {
        self.lock_shared().error = None;
    }

    /// 记录一次替换失败（GUI 线程调用）。
    pub fn fail(&self, message: impl Into<String>) {
        let mut shared = self.lock_shared();
        shared.error = Some(message.into());
    }

    /// 标记「正在执行替换」。
    pub fn mark_applying(&self) {
        self.lock_shared().applying = true;
    }

    /// 清除「正在执行替换」。
    pub fn clear_applying(&self) {
        self.lock_shared().applying = false;
    }

    /// 取走校验完成的更新包（GUI 每帧调用；成功替换后进程会退出）。
    #[must_use]
    pub fn take_staged(&self) -> Option<StagedUpdate> {
        self.lock_shared().staged.take()
    }

    /// 手动检查更新。
    ///
    /// # Errors
    /// 服务端尚未证明支持自更新或上行队列已满时返回错误文本。
    pub fn check_now(&self) -> Result<(), String> {
        let sender = self.control_sender()?;
        {
            let mut shared = self.lock_shared();
            if !shared.supported {
                return Err("当前服务端或连接不支持自动更新".to_owned());
            }
            shared.check_pending = true;
            shared.error = None;
        }
        if let Err(e) = sender.try_send(ControlMessage::ClientUpdateCheck) {
            let mut shared = self.lock_shared();
            shared.check_pending = false;
            return Err(format!("检查更新请求发送失败：{e}"));
        }
        self.lock_shared().last_check = Some(Instant::now());
        Ok(())
    }

    /// 到点自动检查（GUI 每帧调用）。
    pub fn maybe_check(&self, auto: bool) {
        if !auto {
            return;
        }
        let due = {
            let shared = self.lock_shared();
            shared.supported
                && shared.download.is_none()
                && shared.staged.is_none()
                && shared
                    .last_check
                    .is_none_or(|t| t.elapsed() >= UPDATE_CHECK_INTERVAL)
        };
        if due {
            let _ = self.check_now();
        }
    }

    /// 开始下载当前可用的更新文件。
    ///
    /// # Errors
    /// 没有可用更新、更新包已就绪、控制通道未就绪或上行队列已满时返回错误文本。
    pub fn start_download(&self) -> Result<(), String> {
        let sender = self.control_sender()?;
        let mut shared = self.lock_shared();
        if shared.download.is_some() {
            return Ok(());
        }
        if shared.staged.is_some() {
            return Err("更新包已下载，等待安装".to_owned());
        }
        let Some(available) = shared.available.clone() else {
            return Err("没有可用的更新".to_owned());
        };
        if available.file.size == 0 || available.file.size > MAX_UPDATE_SIZE {
            let msg = format!("更新包过大（{} bytes），已拒绝", available.file.size);
            shared.error = Some(msg.clone());
            return Err(msg);
        }
        let transfer_id = next_transfer_id();
        // 半成品文件现在就建好：后面每个分片直接写进去，不再在内存里攒整包。
        let version = available.version.clone();
        let part = part_path(&version);
        if let Some(parent) = part.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                let msg = format!("更新包临时目录创建失败：{e}");
                shared.error = Some(msg.clone());
                return Err(msg);
            }
        }
        let sink = match std::fs::File::create(&part) {
            Ok(file) => file,
            Err(e) => {
                let msg = format!("更新包临时文件创建失败：{e}");
                shared.error = Some(msg.clone());
                return Err(msg);
            }
        };
        shared.download = Some(Download {
            transfer_id,
            version: version.clone(),
            file: available.file.clone(),
            received: 0,
            part,
            sink: Some(sink),
            hasher: Sha256::new(),
        });
        shared.error = None;
        shared.dismissed = false;
        shared.applying = false;
        let file = available.file.name;
        drop(shared);

        sender
            .try_send(ControlMessage::ClientUpdateRequest {
                transfer_id,
                version,
                file,
            })
            .map_err(|e| {
                let msg = format!("下载请求发送失败：{e}");
                let mut shared = self.lock_shared();
                shared.download = None;
                shared.error = Some(msg.clone());
                msg
            })
    }

    /// 上行的控制通道发送端；未连接/老连接时返回错误。
    fn control_sender(&self) -> Result<Sender<ControlMessage>, String> {
        self.inner
            .control
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| "控制通道未就绪（尚未连接服务器）".to_owned())
    }

    /// 锁定共享状态（毒锁按 inner 处理，UI 不能因此崩溃）。
    fn lock_shared(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.inner
            .shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl ClientUpdateBridge for UpdateBridge {
    fn attach(&self, sender: Sender<ControlMessage>) {
        *self
            .inner
            .control
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(sender);
    }

    fn handle_control_message(&self, msg: ControlMessage) -> bool {
        match msg {
            ControlMessage::ClientUpdateAvailable { version, files } => {
                self.on_available(version, files);
                true
            }
            ControlMessage::ClientUpdateUpToDate { version } => {
                self.on_up_to_date(version);
                true
            }
            ControlMessage::ClientUpdateChunk {
                transfer_id,
                offset,
                data,
                last,
            } => {
                self.on_chunk(transfer_id, offset, &data, last);
                true
            }
            ControlMessage::ClientUpdateFailed {
                transfer_id,
                message,
            } => {
                self.on_failed(transfer_id, &message);
                true
            }
            _ => false,
        }
    }

    fn on_disconnected(&self) {
        *self
            .inner
            .control
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
        let mut shared = self.lock_shared();
        let interrupted = shared.download.take().is_some();
        if interrupted {
            shared.error = Some("连接已断开，更新下载中断".to_owned());
        }
        shared.check_pending = false;
    }
}

impl UpdateBridge {
    /// 处理服务端下发的可用更新。
    fn on_available(&self, version: String, files: Vec<ClientUpdateFile>) {
        let instance = self.inner.is_instance();
        let auto_start = 'offer: {
            let mut shared = self.lock_shared();
            shared.supported = true;
            shared.last_check = Some(Instant::now());
            let manual = std::mem::take(&mut shared.check_pending);

            if shared.download.is_some() || shared.staged.is_some() || shared.applying {
                break 'offer false;
            }

            let Some(new_key) = version_key(&version) else {
                if manual {
                    shared.error = Some(format!("服务端返回了无法解析的版本号：{version}"));
                }
                break 'offer false;
            };
            let current_key = version_key(env!("CARGO_PKG_VERSION"));
            if current_key.is_some_and(|current| new_key <= current) {
                shared.up_to_date = Some(version);
                break 'offer false;
            }

            let Some(file) = select_offer(files) else {
                if manual {
                    shared.error = Some("服务端暂无适用于本机平台的可自动安装更新包".to_owned());
                }
                break 'offer false;
            };

            shared.available = Some(AvailableUpdate { version, file });
            shared.up_to_date = None;
            shared.error = None;
            shared.dismissed = false;
            true
        };

        if auto_start && instance {
            let due = {
                let mut shared = self.lock_shared();
                let due = shared
                    .instance_attempt
                    .is_none_or(|at| at.elapsed() >= INSTANCE_RETRY_COOLDOWN);
                if due {
                    shared.instance_attempt = Some(Instant::now());
                }
                due
            };
            if due {
                // 实例没有用户可点「立即更新」：收到服务端通告就自动开始下载。
                if let Err(e) = self.start_download() {
                    tracing::warn!("无人值守实例自动更新未能开始：{e}");
                }
            }
        }
    }

    /// 处理「已是最新」。
    fn on_up_to_date(&self, version: String) {
        let mut shared = self.lock_shared();
        shared.supported = true;
        shared.last_check = Some(Instant::now());
        shared.check_pending = false;
        shared.error = None;
        let latest = version_key(&version);
        let current = version_key(env!("CARGO_PKG_VERSION"));
        if matches!((latest, current), (Some(l), Some(c)) if l < c) {
            return;
        }
        shared.up_to_date = Some(version);
    }

    /// 处理一个下载分片。
    fn on_chunk(&self, transfer_id: u32, offset: u64, data: &[u8], last: bool) {
        let mut shared = self.lock_shared();
        let Some(download) = shared.download.as_mut() else {
            return;
        };
        if download.transfer_id != transfer_id {
            return;
        }
        if offset != download.received {
            let msg = format!(
                "更新分片乱序（期望偏移 {}，收到 {}）",
                download.received, offset
            );
            shared.download = None;
            shared.error = Some(msg);
            return;
        }
        let Some(next) = download
            .received
            .checked_add(u64::try_from(data.len()).unwrap_or(u64::MAX))
        else {
            shared.download = None;
            shared.error = Some("更新包大小溢出".to_owned());
            return;
        };
        if next > download.file.size {
            shared.download = None;
            shared.error = Some("更新包内容超过服务端声明的长度".to_owned());
            return;
        }
        // 流式落盘：分片顺序与偏移已校验，直接追加写 + 增量更新摘要。
        let written = match download.sink.as_mut() {
            Some(sink) => sink
                .write_all(data)
                .map_err(|e| format!("更新包写入失败：{e}")),
            None => Err("更新包写入句柄已关闭".to_owned()),
        };
        if let Err(msg) = written {
            shared.download = None;
            shared.error = Some(msg);
            return;
        }
        download.hasher.update(data);
        download.received = next;

        if !last {
            return;
        }
        let Some(download) = shared.download.take() else {
            return;
        };
        drop(shared);
        let inner = Arc::clone(&self.inner);
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::task::spawn_blocking(move || finish_download(&inner, download));
        } else {
            finish_download(&self.inner, download);
        }
    }

    /// 处理服务端拒绝/中止。
    fn on_failed(&self, transfer_id: u32, message: &str) {
        let mut shared = self.lock_shared();
        if shared
            .download
            .as_ref()
            .is_some_and(|d| d.transfer_id == transfer_id)
        {
            shared.download = None;
            shared.error = Some(format!("更新下载失败：{message}"));
        }
        shared.check_pending = false;
    }
}

/// 从服务端清单里挑出本机平台的客户端主程序（忽略服务 exe 等其它产物）。
fn select_offer(files: Vec<ClientUpdateFile>) -> Option<ClientUpdateFile> {
    files.into_iter().find(|file| {
        platform_matches(file)
            && !file.sha256.is_empty()
            && file.size > 0
            && file.name.starts_with(GUI_FILE_PREFIX)
    })
}

/// 校验并落盘一个已完成下载（内容已在 `download.part` 里，这里只做收尾）。
fn finish_download(inner: &Inner, mut download: Download) {
    // 先关闭写入句柄再校验/改名：Windows 上还开着的文件无法 rename。
    let closed = match download.sink.take() {
        Some(mut sink) => sink.flush(),
        None => Ok(()),
    };
    if let Err(e) = closed {
        set_error(inner, format!("更新包写入失败：{e}"));
        return;
    }
    let actual = format!("{:x}", download.hasher.clone().finalize());
    if !actual.eq_ignore_ascii_case(&download.file.sha256) {
        set_error(
            inner,
            format!(
                "更新包校验失败（期望 {}，实际 {actual}），已拒绝安装",
                download.file.sha256
            ),
        );
        return;
    }
    if download.file.size != download.received {
        set_error(
            inner,
            format!(
                "更新包不完整（声明 {} bytes，收到 {} bytes）",
                download.file.size, download.received
            ),
        );
        return;
    }
    let path = match promote_part_file(&download.part, &download.version) {
        Ok(path) => path,
        Err(e) => {
            set_error(inner, format!("更新包写入失败：{e}"));
            return;
        }
    };

    if inner.is_instance() {
        apply_instance_update(inner, &download.version, &path);
        return;
    }
    let mut shared = inner.shared.lock().unwrap_or_else(PoisonError::into_inner);
    shared.error = None;
    shared.staged = Some(StagedUpdate {
        version: download.version.clone(),
        gui_path: path,
        gui_sha256: download.file.sha256.clone(),
    });
}

/// 无人值守实例：把新 exe 换进 `%ProgramFiles%`，成功后让实例退出。
///
/// 服务主机与实例是同一个 exe：换入后实例退出，服务主机（旧映像）立刻按路径拉起新实例。
/// 整个过程不需要 UAC、不需要停止服务。
fn apply_instance_update(inner: &Inner, version: &str, gui: &Path) {
    #[cfg(windows)]
    {
        let target = rust_tunnel_win_platform::paths::installed_instance_exe();
        match swap_in_file(gui, &target) {
            Ok(outcome) => {
                let _ = std::fs::remove_file(&outcome.old);
                tracing::warn!(version, "无人值守实例已就地更新，退出以让服务拉起新版本");
                if let Some(exit) = &inner.instance_exit {
                    exit.store(true, Ordering::SeqCst);
                }
            }
            Err(e) => {
                tracing::error!(version, "无人值守实例自动更新失败，继续运行旧版本：{e}");
                let mut shared = inner.shared.lock().unwrap_or_else(PoisonError::into_inner);
                shared.error = Some(format!("自动更新失败：{e}"));
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (inner, version, gui);
    }
}

/// 一次换名留下的旧文件位置。
#[cfg(any(windows, test))]
struct SwapOutcome {
    /// 被换下来的旧文件（可能仍在被运行中的映像占用）。
    old: PathBuf,
}

/// 用 `source` 原子地替换 `target`，返回被换下来的旧文件路径。
///
/// Windows 不允许覆盖正在运行的 exe，但**允许改名**；所以先把新文件写成目标目录里的
/// `.new`，再把 `target` 改名成 `.old`，最后把 `.new` 改名成 `target`。
#[cfg(any(windows, test))]
fn swap_in_file(source: &Path, target: &Path) -> Result<SwapOutcome, String> {
    let file_name = target
        .file_name()
        .ok_or_else(|| format!("目标没有文件名：{}", target.display()))?
        .to_string_lossy()
        .into_owned();
    let parent = target
        .parent()
        .ok_or_else(|| format!("目标没有父目录：{}", target.display()))?;
    let new = parent.join(format!(".{file_name}.new"));
    let mut old = parent.join(format!(".{file_name}.old"));

    std::fs::copy(source, &new)
        .map_err(|err| format!("写入新版本 {} 失败：{err}", new.display()))?;
    let _ = std::fs::remove_file(&old);
    if old.exists() {
        old = parent.join(format!(".{file_name}.old-{}", next_transfer_id()));
    }
    if target.exists() {
        std::fs::rename(target, &old)
            .map_err(|err| format!("暂存旧版本 {} 失败：{err}", target.display()))?;
    }
    if let Err(err) = std::fs::rename(&new, target) {
        let _ = std::fs::rename(&old, target);
        let _ = std::fs::remove_file(&new);
        return Err(format!("换入新版本 {} 失败：{err}", target.display()));
    }
    Ok(SwapOutcome { old })
}

/// 把校验通过的字节写到临时目录，返回落盘路径。
/// 把下载中的半成品文件转正：补可执行权限（Unix）后原子改名为正式落盘路径。
fn promote_part_file(part: &Path, version: &str) -> std::io::Result<PathBuf> {
    let path = staging_path(version);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(part, std::fs::Permissions::from_mode(0o755))?;
    }
    std::fs::rename(part, &path)?;
    Ok(path)
}

/// 半成品文件路径（`<staging>.part`）：目录与正式路径相同，确保随后的 rename 同盘原子。
fn part_path(version: &str) -> PathBuf {
    staging_path(version).with_extension("part")
}

/// 更新包的临时落盘路径（单文件）。
fn staging_path(version: &str) -> PathBuf {
    let name = if cfg!(windows) {
        "rust-tunnel-client-gui-update.exe"
    } else {
        "rust-tunnel-client-gui-update"
    };
    let safe_version: String = version
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'))
        .collect();
    let safe_version = if safe_version.is_empty() {
        "unknown".to_owned()
    } else {
        safe_version
    };
    std::env::temp_dir()
        .join("rust-tunnel-update")
        .join(safe_version)
        .join(name)
}

/// 设置错误并清掉在途下载。
fn set_error(inner: &Inner, message: String) {
    let mut shared = inner.shared.lock().unwrap_or_else(PoisonError::into_inner);
    shared.download = None;
    shared.error = Some(message);
}

/// 计算 SHA-256 小写十六进制摘要。
fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// 生成一个传输 ID（用它区分旧分片）。
fn next_transfer_id() -> u32 {
    use std::time::{SystemTime, UNIX_EPOCH};
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    nanos ^ (std::process::id() << 16) ^ counter.wrapping_mul(0x9E37_79B9)
}

/// 本机平台是否匹配该产物。
fn platform_matches(file: &ClientUpdateFile) -> bool {
    file.os == std::env::consts::OS && file.arch == std::env::consts::ARCH
}

/// 解析 `x.y.z` / `vx.y.z`（剥掉 `+build` / `-pre` 后缀）。
fn version_key(version: &str) -> Option<(u64, u64, u64)> {
    let s = version.strip_prefix('v').unwrap_or(version);
    let s = s.split(['+', '-']).next().unwrap_or(s);
    let mut parts = s.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// 替换本机程序并重启；返回后调用方应退出当前进程。
///
/// # Errors
/// 临时文件复制、权限设置、重命名或子进程拉起失败时返回错误文本。
pub fn apply_and_restart(staged: &Path) -> Result<(), String> {
    let current =
        std::env::current_exe().map_err(|e| format!("无法确定当前可执行文件路径：{e}"))?;
    if !staged.is_file() {
        return Err(format!("更新包不存在：{}", staged.display()));
    }

    #[cfg(windows)]
    {
        std::process::Command::new(staged)
            .arg("--apply-update")
            .arg(&current)
            .spawn()
            .map_err(|e| format!("无法启动更新程序：{e}"))?;
        Ok(())
    }

    #[cfg(not(windows))]
    {
        let file_name = current
            .file_name()
            .ok_or_else(|| "当前可执行文件没有文件名".to_owned())?
            .to_string_lossy()
            .into_owned();
        let parent = current
            .parent()
            .ok_or_else(|| "当前可执行文件没有父目录".to_owned())?;
        let tmp = parent.join(format!(".{file_name}.new"));
        std::fs::copy(staged, &tmp)
            .map_err(|e| format!("写入新程序失败（{}）：{e}", parent.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))
                .map_err(|e| format!("设置可执行权限失败：{e}"))?;
        }
        std::fs::rename(&tmp, &current)
            .map_err(|e| format!("替换当前程序失败（{}）：{e}", current.display()))?;
        std::process::Command::new(&current)
            .spawn()
            .map_err(|e| format!("重启失败：{e}"))?;
        Ok(())
    }
}

/// 在后台线程执行替换，结果经通道回灌给 GUI 线程。
#[must_use]
pub fn spawn_apply(staged: StagedUpdate) -> Receiver<Result<(), String>> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let result = apply_updates(&staged);
        let _ = tx.send(result);
    });
    rx
}

/// [`spawn_apply`] 的同步主体。
///
/// **落盘后、替换前再校验一次**：暂存文件在用户临时目录里，从写入到安装之间有一段
/// 真实的时间窗。第二次哈希把「同账户进程在这段窗口里替换文件」的攻击面压到最小。
fn apply_updates(staged: &StagedUpdate) -> Result<(), String> {
    verify_staged(&staged.gui_path, &staged.gui_sha256)?;
    apply_and_restart(&staged.gui_path)
}

/// 安装前复验一个暂存文件：内容必须仍与下载时校验过的摘要一致。
fn verify_staged(path: &Path, expected: &str) -> Result<(), String> {
    let bytes =
        std::fs::read(path).map_err(|err| format!("读取更新包 {} 失败：{err}", path.display()))?;
    let actual = sha256_hex(&bytes);
    if !actual.eq_ignore_ascii_case(expected) {
        return Err(format!(
            "更新包 {} 在安装前发生变化（期望 {expected}，实际 {actual}），已中止",
            path.display()
        ));
    }
    Ok(())
}

/// `--apply-update <target>` 模式：等待旧进程释放文件锁，复制自身并重启目标。
///
/// # Errors
/// 等待超时、复制或拉起新进程失败时返回错误。
pub fn run_apply_update(target: &Path) -> anyhow::Result<()> {
    let self_exe = std::env::current_exe()?;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match std::fs::copy(&self_exe, target) {
            Ok(_) => break,
            Err(e) => {
                if Instant::now() >= deadline {
                    anyhow::bail!("等待旧进程退出超时（{}）：{e}", target.display());
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
    std::process::Command::new(target).spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 建一个已附着控制通道的桥接。
    fn temp_bridge() -> (UpdateBridge, tokio::sync::mpsc::Receiver<ControlMessage>) {
        let bridge = UpdateBridge::new();
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        bridge.attach(tx);
        (bridge, rx)
    }

    /// 服务端下发的一个文件描述。
    fn wire_file(name: &str, payload: &[u8]) -> ClientUpdateFile {
        ClientUpdateFile {
            name: name.into(),
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            size: u64::try_from(payload.len()).unwrap(),
            sha256: sha256_hex(payload),
        }
    }

    /// 版本目录名。
    fn staged_version(tag: &str) -> String {
        format!("v9.9.9-{tag}-{}", std::process::id())
    }

    #[test]
    fn chunks_assemble_verify_and_stage() {
        let (bridge, _rx) = temp_bridge();
        let payload = b"new-binary-contents".to_vec();
        let version = staged_version("gui");
        bridge.handle_control_message(ControlMessage::ClientUpdateUpToDate {
            version: "v1.0.0".into(),
        });
        bridge.handle_control_message(ControlMessage::ClientUpdateAvailable {
            version: version.clone(),
            files: vec![wire_file(
                "rust-tunnel-client-gui-windows-x86_64.exe",
                &payload,
            )],
        });
        bridge.start_download().unwrap();
        let transfer_id = bridge.lock_shared().download.as_ref().unwrap().transfer_id;
        let (a, b) = payload.split_at(5);
        bridge.handle_control_message(ControlMessage::ClientUpdateChunk {
            transfer_id,
            offset: 0,
            data: a.to_vec(),
            last: false,
        });
        bridge.handle_control_message(ControlMessage::ClientUpdateChunk {
            transfer_id,
            offset: a.len() as u64,
            data: b.to_vec(),
            last: true,
        });
        let staged = bridge.take_staged().expect("应已校验并落盘");
        assert_eq!(staged.version, version);
        assert_eq!(std::fs::read(&staged.gui_path).unwrap(), payload);
        let _ = std::fs::remove_dir_all(staged.gui_path.parent().unwrap());
    }

    #[test]
    fn select_offer_ignores_service_artifact_and_requires_platform_match() {
        let gui = wire_file("rust-tunnel-client-gui-windows-x86_64.exe", b"gui");
        let service = wire_file("rust-tunnel-client-service-windows-x86_64.exe", b"service");
        let picked = select_offer(vec![service.clone(), gui.clone()]).expect("应选中 GUI");
        assert_eq!(picked.name, gui.name);
        assert!(
            select_offer(vec![service]).is_none(),
            "旧服务产物不再需要，单 exe 形态只更新客户端本体"
        );
        let other = ClientUpdateFile {
            name: "rust-tunnel-client-gui-other".into(),
            os: "plan9".into(),
            arch: "vax".into(),
            size: 1,
            sha256: "a".repeat(64),
        };
        assert!(select_offer(vec![other]).is_none());
    }

    #[test]
    fn bad_hash_is_rejected() {
        let (bridge, _rx) = temp_bridge();
        let payload = b"tampered".to_vec();
        let version = staged_version("bad");
        let mut file = wire_file("rust-tunnel-client-gui-windows-x86_64.exe", &payload);
        file.sha256 = "0".repeat(64);
        bridge.handle_control_message(ControlMessage::ClientUpdateUpToDate {
            version: "v1.0.0".into(),
        });
        bridge.handle_control_message(ControlMessage::ClientUpdateAvailable {
            version,
            files: vec![file],
        });
        bridge.start_download().unwrap();
        let transfer_id = bridge.lock_shared().download.as_ref().unwrap().transfer_id;
        bridge.handle_control_message(ControlMessage::ClientUpdateChunk {
            transfer_id,
            offset: 0,
            data: payload,
            last: true,
        });
        assert!(bridge.take_staged().is_none());
        assert!(bridge.snapshot().error.unwrap().contains("校验失败"));
    }

    #[test]
    fn same_or_older_version_is_not_offered() {
        let (bridge, _rx) = temp_bridge();
        bridge.handle_control_message(ControlMessage::ClientUpdateAvailable {
            version: "v0.0.1".into(),
            files: vec![ClientUpdateFile {
                name: "rust-tunnel-client-gui-x".into(),
                os: std::env::consts::OS.into(),
                arch: std::env::consts::ARCH.into(),
                size: 1,
                sha256: "a".repeat(64),
            }],
        });
        let snap = bridge.snapshot();
        assert!(snap.available.is_none());
        assert_eq!(snap.up_to_date.as_deref(), Some("v0.0.1"));
        assert!(snap.supported);
    }

    #[test]
    fn out_of_order_chunk_aborts() {
        let (bridge, _rx) = temp_bridge();
        let payload = b"0123456789".to_vec();
        let version = staged_version("order");
        bridge.handle_control_message(ControlMessage::ClientUpdateUpToDate {
            version: "v1.0.0".into(),
        });
        bridge.handle_control_message(ControlMessage::ClientUpdateAvailable {
            version,
            files: vec![wire_file("rust-tunnel-client-gui-x", &payload)],
        });
        bridge.start_download().unwrap();
        let transfer_id = bridge.lock_shared().download.as_ref().unwrap().transfer_id;
        bridge.handle_control_message(ControlMessage::ClientUpdateChunk {
            transfer_id,
            offset: 3,
            data: b"x".to_vec(),
            last: false,
        });
        let snap = bridge.snapshot();
        assert!(snap.download.is_none());
        assert!(snap.error.unwrap().contains("乱序"));
    }

    #[test]
    fn version_key_parses() {
        assert_eq!(version_key("v0.15.0"), Some((0, 15, 0)));
        assert_eq!(version_key("1.2.3+agent"), Some((1, 2, 3)));
        assert_eq!(version_key("1.2"), Some((1, 2, 0)));
        assert_eq!(version_key("garbage"), None);
    }

    #[test]
    fn staging_path_rejects_traversal() {
        let path = staging_path("../../etc");
        assert!(path
            .components()
            .all(|c| !matches!(c, std::path::Component::ParentDir)));
        assert!(path.starts_with(std::env::temp_dir()));
    }

    #[test]
    fn verify_staged_rejects_tampering() {
        let dir = std::env::temp_dir().join(format!(
            "rust-tunnel-verify-{}-{}",
            std::process::id(),
            next_transfer_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("payload.exe");
        std::fs::write(&path, b"payload").unwrap();
        let expected = sha256_hex(b"payload");
        assert!(verify_staged(&path, &expected).is_ok());
        std::fs::write(&path, b"tampered").unwrap();
        assert!(verify_staged(&path, &expected)
            .unwrap_err()
            .contains("发生变化"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn swap_in_file_replaces_the_target_and_keeps_the_old_copy() {
        let dir = std::env::temp_dir().join(format!(
            "rust-tunnel-swap-{}-{}",
            std::process::id(),
            next_transfer_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("source.exe");
        let target = dir.join("target.exe");
        std::fs::write(&source, b"new").unwrap();
        std::fs::write(&target, b"old").unwrap();

        let outcome = swap_in_file(&source, &target).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert_eq!(std::fs::read(&outcome.old).unwrap(), b"old");
        assert!(!dir.join(".target.exe.new").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn swap_in_file_works_when_the_target_is_absent() {
        let dir = std::env::temp_dir().join(format!(
            "rust-tunnel-swap-absent-{}-{}",
            std::process::id(),
            next_transfer_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("source.exe");
        let target = dir.join("target.exe");
        std::fs::write(&source, b"new").unwrap();
        swap_in_file(&source, &target).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
