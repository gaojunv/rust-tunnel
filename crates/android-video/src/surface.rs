//! 解码输出 Surface 槽位与渲染信用闸门（渲染线程 ↔ 解码任务）。
//!
//! # 角色
//!
//! - **槽位**：[`DecoderSurface`] 持有渲染线程创建的 `ANativeWindow*`
//!   （[`install`](DecoderSurface::install) 内部 `ANativeWindow_acquire` 一份引用）。
//!   解码任务在创建 `MediaCodec` 时通过 [`acquire_lease`](DecoderSurface::acquire_lease)
//!   借一份窗口引用与当前代次；`install` / `uninstall` 都会推进代次，解码任务据此
//!   判断窗口是否被替换或卸下并重建解码器。
//! - **信用**：初值 [`CREDIT_CAPACITY`]（1，严格单缓冲）。解码任务在
//!   `releaseOutputBuffer(render=true)` 之前先
//!   [`acquire_credit`](DecoderSurface::acquire_credit)，渲染线程在 `updateTexImage()`
//!   之后**立刻** [`release_credit`](DecoderSurface::release_credit)。显示 Surface 丢失时
//!   渲染线程 [`revoke_credit`](DecoderSurface::revoke_credit)，恢复时
//!   [`reset_credit`](DecoderSurface::reset_credit)。
//!
//!   信用为 1：解码必须等渲染线程取走上一帧才能排下一帧，呈现与解码一一对应、节拍稳定。
//!   试过 2（允许解码领先一帧）避免 `CREDIT_WAIT` 超时丢帧，但真机 4K HEVC 60fps A/B
//!   显示稳态到帧率从 59 降到 57–58、波动变大、e2e 均值 +3 ms（多一帧在途，且
//!   `SurfaceTexture.updateTexImage` 可能覆盖更早已排队的帧）。改为**保持 1 个信用 +
//!   等待上限放宽到 100 ms**（见 [`CREDIT_WAIT`]）：渲染慢一拍时等而不是丢帧。
//! - **开关**：[`surface_decode_enabled`] 决定输出通路是否走 Surface（默认开），
//!   优先级：显式 [`set_surface_decode`] > 环境变量 > 系统属性 > 默认 `true`。
//!
//! 本模块在非 Android 平台也可编译：`ANativeWindow_*` FFI 用
//! `#[cfg(target_os = "android")]` 隔离，非 Android 下 `install` / `acquire_lease`
//! 恒返回 `None` 且不引用任何 Android 符号，便于在宿主上跑纯逻辑单测。

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// 渲染信用总数（1 = 严格单缓冲：解码与渲染一一对应，节拍最稳；渲染慢时在
/// [`CREDIT_WAIT`] 内等待而不是丢帧）。
pub const CREDIT_CAPACITY: u32 = 1;

/// 无渲染信用时解码线程单帧最多等待多久。
///
/// 这是**挂死兜底**而不是延迟预算：正常信用由渲染线程 `updateTexImage` 后立即归还、
/// `Condvar` 立刻唤醒；只有渲染线程卡住/显示 Surface 丢失才等满超时。取 100 ms（约 6 个
/// 60Hz 周期）覆盖 `eglSwapBuffers` 等 vsync + 偶发掉拍；20 ms 在真机 4K HEVC 60fps 上会
/// 把正常抖动误判成「无信用」丢帧。
pub const CREDIT_WAIT: Duration = Duration::from_millis(100);

/// 环境变量开关名：`0/false/off/no` 强制 ByteBuffer，`1/true/on/yes` 强制 Surface。
const ENV_SWITCH: &str = "RUST_TUNNEL_ANDROID_SURFACE_DECODE";

/// 系统属性开关名（NUL 结尾，仅 Android）。
#[cfg(target_os = "android")]
const PROP_SWITCH: &[u8] = b"debug.rusttunnel.surface_decode\0";

/// 显式开关：未设置。
const SWITCH_UNSET: u8 = 0;
/// 显式开关：强制开。
const SWITCH_ON: u8 = 1;
/// 显式开关：强制关。
const SWITCH_OFF: u8 = 2;

/// 运行期显式开关（`set_surface_decode`），0 未设置 / 1 开 / 2 关。
static SWITCH: AtomicU8 = AtomicU8::new(SWITCH_UNSET);

/// 运行期强制开/关 Surface 解码输出（`nativeSetSurfaceDecode` / 单测用）。
///
/// 优先级高于环境变量与系统属性；当前已创建的解码器在下一个 `decode()` 入口发现
/// 开关翻转后自行拆解并报错，由控制器重建解码器。
pub fn set_surface_decode(enabled: bool) {
    SWITCH.store(
        if enabled { SWITCH_ON } else { SWITCH_OFF },
        Ordering::Relaxed,
    );
}

/// 当前是否启用 Surface 解码输出。
///
/// 优先级从高到低：显式 [`set_surface_decode`]、环境变量
/// `RUST_TUNNEL_ANDROID_SURFACE_DECODE`、系统属性 `debug.rusttunnel.surface_decode`、
/// 默认 `true`。取值修剪空白并忽略大小写：`0/false/off/no` 为关，`1/true/on/yes`
/// 为开，其它值忽略并继续看下一优先级。
#[must_use]
pub fn surface_decode_enabled() -> bool {
    match SWITCH.load(Ordering::Relaxed) {
        SWITCH_ON => true,
        SWITCH_OFF => false,
        _ => resolve_switch(),
    }
}

/// 解析开关字符串；无法识别返回 `None`。
fn parse_switch(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "0" | "false" | "off" | "no" => Some(false),
        "1" | "true" | "on" | "yes" => Some(true),
        _ => None,
    }
}

/// 按优先级合并环境变量与系统属性，无法识别的值忽略，最终默认 `true`。
fn resolve_switch_from(env: Option<&str>, prop: Option<&str>) -> bool {
    env.and_then(parse_switch)
        .or_else(|| prop.and_then(parse_switch))
        .unwrap_or(true)
}

/// 读取环境变量与系统属性并解析开关。
fn resolve_switch() -> bool {
    let env = std::env::var(ENV_SWITCH).ok();
    let prop = read_system_property();
    resolve_switch_from(env.as_deref(), prop.as_deref())
}

/// 读取 Android 系统属性 `debug.rusttunnel.surface_decode`（非 Android 恒为 `None`）。
#[cfg(target_os = "android")]
fn read_system_property() -> Option<String> {
    use std::ffi::{c_char, c_int};

    #[link(name = "c")]
    extern "C" {
        fn __system_property_get(name: *const c_char, value: *mut c_char) -> c_int;
    }
    let mut buf = [0u8; 92];
    // SAFETY: PROP_SWITCH 是 NUL 结尾的静态字节串；buf 是 PROP_VALUE_MAX（92）字节的可写缓冲。
    let len = unsafe {
        __system_property_get(
            PROP_SWITCH.as_ptr().cast(),
            buf.as_mut_ptr().cast::<c_char>(),
        )
    };
    let len = usize::try_from(len).ok()?;
    let bytes = buf.get(..len)?;
    std::str::from_utf8(bytes).ok().map(str::to_owned)
}

/// 非 Android 平台没有系统属性。
#[cfg(not(target_os = "android"))]
fn read_system_property() -> Option<String> {
    None
}

#[cfg(target_os = "android")]
#[link(name = "android")]
extern "C" {
    fn ANativeWindow_acquire(window: *mut c_void);
    fn ANativeWindow_release(window: *mut c_void);
}

/// 一份 `ANativeWindow` 引用（`Drop` 时归还）。
pub(crate) struct SurfaceTarget {
    /// 窗口指针；本类型独占这份引用。
    window: NonNull<c_void>,
}

// SAFETY: ANativeWindow 是 Surface 生产者端窗口代理，acquire/release 允许任意线程调用；
// 本类型独占一份引用且只在 Drop 时释放，不暴露内部可变状态。
unsafe impl Send for SurfaceTarget {}

impl SurfaceTarget {
    /// 获取一份窗口引用（调用方保证 `window` 有效）。
    ///
    /// # Safety
    /// `window` 必须是有效的 `ANativeWindow*`（或空指针，空指针返回 `None`）。
    #[cfg(target_os = "android")]
    unsafe fn acquire(window: *mut c_void) -> Option<Self> {
        let window = NonNull::new(window)?;
        // SAFETY: 调用方保证 window 是有效 ANativeWindow*；acquire 增加一份引用。
        unsafe { ANativeWindow_acquire(window.as_ptr()) };
        Some(Self { window })
    }

    /// 非 Android 平台不触碰任何 FFI 符号；窗口指针只做非空包装（实际不会由
    /// `install` 产生，供宿主单测注入伪目标）。
    #[cfg(not(target_os = "android"))]
    fn acquire(window: *mut c_void) -> Option<Self> {
        NonNull::new(window).map(|window| Self { window })
    }

    /// 取原始窗口指针（传给 `AMediaCodec_configure`）。
    pub(crate) fn raw(&self) -> *mut c_void {
        self.window.as_ptr()
    }

    /// 再取一份引用（用于把槽位里的窗口借给解码器）。
    fn clone_ref(&self) -> Option<Self> {
        #[cfg(target_os = "android")]
        {
            // SAFETY: self.window 持有有效引用，acquire 再取一份。
            unsafe { Self::acquire(self.window.as_ptr()) }
        }
        #[cfg(not(target_os = "android"))]
        {
            Self::acquire(self.window.as_ptr())
        }
    }

    /// 测试用伪目标（非 Android 下单测注入，`Drop` 为空操作）。
    #[cfg(all(test, not(target_os = "android")))]
    fn fake() -> Self {
        Self {
            window: NonNull::dangling(),
        }
    }
}

impl Drop for SurfaceTarget {
    fn drop(&mut self) {
        #[cfg(target_os = "android")]
        {
            // SAFETY: self.window 由 acquire 获得一份引用，Drop 时恰好释放一次。
            unsafe { ANativeWindow_release(self.window.as_ptr()) };
        }
        // 非 Android 平台没有真实窗口引用需要释放。
    }
}

/// 槽位与信用的受锁状态。
struct Slot {
    /// 当前安装的窗口（渲染线程 `install` 写入，`uninstall` 清空）。
    window: Option<SurfaceTarget>,
    /// 代次：`install` / `uninstall` 递增，解码器按它判断窗口是否变化。
    generation: u64,
    /// 解码器 `configure` 声明的默认缓冲尺寸。
    default_size: Option<(u32, u32)>,
    /// 渲染线程已应用到 `SurfaceTexture` 的尺寸。
    applied_size: Option<(u32, u32)>,
    /// 当前借出的窗口引用数（`> 0` 时渲染线程不得回收旧 `SurfaceTexture`）。
    leases: u32,
    /// 剩余渲染信用（0..=[`CREDIT_CAPACITY`]）。
    credit: u32,
    /// 信用是否被渲染线程撤销（显示 Surface 丢失），`reset_credit` 清除。
    credit_revoked: bool,
}

/// 渲染线程 ↔ 解码任务的解码输出槽位（`Send + Sync`）。
pub struct DecoderSurface {
    /// 受锁槽位（窗口、代次、尺寸、lease 计数、信用）。
    inner: Mutex<Slot>,
    /// 信用变化通知（`acquire_credit` 在其上等待）。
    ready: Condvar,
}

impl DecoderSurface {
    /// 构造空槽位（无窗口、代次 0、信用初值 [`CREDIT_CAPACITY`]）。
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(Slot {
                window: None,
                generation: 0,
                default_size: None,
                applied_size: None,
                leases: 0,
                credit: CREDIT_CAPACITY,
                credit_revoked: false,
            }),
            ready: Condvar::new(),
        })
    }

    /// 渲染线程装入 `SurfaceTexture` 的窗口；内部 `ANativeWindow_acquire` 一份引用，
    /// 代次 +1 并返回新代次。`window` 为空指针时返回 `None` 且不改动槽位。
    ///
    /// # Safety
    /// `window` 必须是有效的 `ANativeWindow*`（`ANativeWindow_fromSurface` 的返回值），
    /// 调用期间保持有效；调用方保留自己的引用，本类型内部额外 acquire 一份。
    pub unsafe fn install(&self, window: *mut c_void) -> Option<u64> {
        #[cfg(target_os = "android")]
        {
            // SAFETY: 调用方保证 window 是有效 ANativeWindow*；空指针由 acquire 返回 None。
            let target = unsafe { SurfaceTarget::acquire(window) }?;
            let mut slot = self.lock();
            slot.window = Some(target);
            slot.generation = slot.generation.wrapping_add(1);
            Some(slot.generation)
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = window;
            None
        }
    }

    /// 卸下窗口（仅线程退出 / GL 上下文销毁时调用）：清空窗口、代次 +1。
    ///
    /// 已经 [`acquire_lease`](Self::acquire_lease) 借出的窗口引用继续有效直到被丢弃。
    pub fn uninstall(&self) {
        let mut slot = self.lock();
        slot.window = None;
        slot.generation = slot.generation.wrapping_add(1);
    }

    /// 解码任务 `configure` 时声明编码尺寸；渲染线程轮询到未应用的尺寸后调用
    /// `SurfaceTexture.setDefaultBufferSize` 再 [`confirm_default_size`](Self::confirm_default_size)。
    pub fn set_default_size(&self, width: u32, height: u32) {
        self.lock().default_size = Some((width, height));
    }

    /// 取尚未应用到 `SurfaceTexture` 的默认尺寸（`default_size != applied_size` 时返回）。
    #[must_use]
    pub fn pending_default_size(&self) -> Option<(u32, u32)> {
        let slot = self.lock();
        let size = slot.default_size?;
        if slot.applied_size == Some(size) {
            None
        } else {
            Some(size)
        }
    }

    /// 渲染线程确认已把尺寸应用到 `SurfaceTexture`。
    pub fn confirm_default_size(&self, width: u32, height: u32) {
        self.lock().applied_size = Some((width, height));
    }

    /// 当前窗口代次。
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.lock().generation
    }

    /// 当前是否还有借出的窗口引用（渲染线程回收旧 `SurfaceTexture` 的判据）。
    #[must_use]
    pub fn has_leases(&self) -> bool {
        self.lock().leases > 0
    }

    /// 当前是否装有窗口（`install` 成功且尚未 `uninstall`）。
    #[must_use]
    pub(crate) fn has_window(&self) -> bool {
        self.lock().window.is_some()
    }

    /// 解码端等渲染信用：最多等 `timeout`（正常由渲染线程归还信用时的事件唤醒，超时只是
    /// 挂死兜底），拿到则信用减 1 返回 `true`；超时或被
    /// [`revoke_credit`](Self::revoke_credit) 撤销则返回 `false`。
    ///
    /// 被 `revoke_credit` / `reset_credit` / `release_credit` 唤醒后会重新检查状态：
    /// 撤销期间返回 `false`（不会拿到过期许可），`reset_credit` 后立即拿到许可。
    pub fn acquire_credit(&self, timeout: Duration) -> bool {
        let deadline = Instant::now().checked_add(timeout);
        let mut slot = self.lock();
        loop {
            if slot.credit_revoked {
                return false;
            }
            if slot.credit > 0 {
                slot.credit -= 1;
                return true;
            }
            match deadline {
                Some(deadline) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return false;
                    }
                    let remaining = deadline.saturating_duration_since(now);
                    let (guard, _timed_out) = self
                        .ready
                        .wait_timeout(slot, remaining)
                        .unwrap_or_else(PoisonError::into_inner);
                    slot = guard;
                }
                None => {
                    slot = self
                        .ready
                        .wait(slot)
                        .unwrap_or_else(PoisonError::into_inner);
                }
            }
        }
    }

    /// 渲染线程在 `updateTexImage()` 之后**立刻**归还信用（上限 [`CREDIT_CAPACITY`]，饱和）。
    pub fn release_credit(&self) {
        let mut slot = self.lock();
        slot.credit = slot.credit.saturating_add(1).min(CREDIT_CAPACITY);
        drop(slot);
        self.ready.notify_one();
    }

    /// 渲染线程拿到显示 Surface 时复位信用（置满 [`CREDIT_CAPACITY`] 并唤醒等待者）。
    pub fn reset_credit(&self) {
        let mut slot = self.lock();
        slot.credit = CREDIT_CAPACITY;
        slot.credit_revoked = false;
        drop(slot);
        self.ready.notify_all();
    }

    /// 显示 Surface 丢失时撤销信用（置 0 并唤醒等待者，使其立即返回 `false`）。
    pub fn revoke_credit(&self) {
        let mut slot = self.lock();
        slot.credit = 0;
        slot.credit_revoked = true;
        drop(slot);
        self.ready.notify_all();
    }

    /// 解码任务借一份窗口引用与当前代次；槽位为空时返回 `None`（解码器走 ByteBuffer）。
    pub(crate) fn acquire_lease(&self) -> Option<(SurfaceTarget, u64)> {
        let mut slot = self.lock();
        let window = slot.window.as_ref()?.clone_ref()?;
        slot.leases = slot.leases.saturating_add(1);
        Some((window, slot.generation))
    }

    /// 解码器 teardown 后归还一份窗口引用（饱和减 1，不下溢）。
    pub(crate) fn release_lease(&self) {
        let mut slot = self.lock();
        slot.leases = slot.leases.saturating_sub(1);
    }

    /// 测试用：伪窗口写入槽位并推进代次（仅非 Android 宿主单测）。
    #[cfg(all(test, not(target_os = "android")))]
    fn install_fake(&self) -> u64 {
        let mut slot = self.lock();
        slot.window = Some(SurfaceTarget::fake());
        slot.generation = slot.generation.wrapping_add(1);
        slot.generation
    }

    /// 取锁；锁毒化时取回内层继续使用。
    fn lock(&self) -> MutexGuard<'_, Slot> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn parse_switch_accepts_documented_values() {
        for raw in ["0", "false", "off", "no", " FALSE ", "Off\n"] {
            assert_eq!(parse_switch(raw), Some(false), "raw={raw:?}");
        }
        for raw in ["1", "true", "on", "yes", " YES ", "True"] {
            assert_eq!(parse_switch(raw), Some(true), "raw={raw:?}");
        }
        for raw in ["", "2", "enable", "disabled", "  ", "on1"] {
            assert_eq!(parse_switch(raw), None, "raw={raw:?}");
        }
    }

    #[test]
    fn switch_priority_env_over_prop_over_default() {
        assert!(resolve_switch_from(None, None));
        assert!(!resolve_switch_from(Some("0"), Some("1")));
        assert!(resolve_switch_from(Some("1"), Some("0")));
        assert!(!resolve_switch_from(Some("bogus"), Some("0")));
        assert!(resolve_switch_from(Some("bogus"), Some("1")));
        assert!(resolve_switch_from(Some("bogus"), Some("bogus")));
        assert!(resolve_switch_from(None, Some("yes")));
        assert!(!resolve_switch_from(None, Some("no")));
    }

    #[test]
    fn explicit_switch_overrides_resolved_value() {
        set_surface_decode(false);
        assert!(!surface_decode_enabled());
        set_surface_decode(true);
        assert!(surface_decode_enabled());
    }

    #[test]
    fn default_size_pending_until_confirmed() {
        let surface = DecoderSurface::new();
        assert_eq!(surface.pending_default_size(), None);
        surface.set_default_size(1920, 1080);
        assert_eq!(surface.pending_default_size(), Some((1920, 1080)));
        surface.confirm_default_size(1920, 1080);
        assert_eq!(surface.pending_default_size(), None);
        surface.set_default_size(3840, 2160);
        assert_eq!(surface.pending_default_size(), Some((3840, 2160)));
        surface.confirm_default_size(1920, 1080);
        assert_eq!(surface.pending_default_size(), Some((3840, 2160)));
        surface.confirm_default_size(3840, 2160);
        assert_eq!(surface.pending_default_size(), None);
    }

    #[test]
    fn install_uninstall_bump_generation() {
        let surface = DecoderSurface::new();
        assert_eq!(surface.generation(), 0);
        // 非 Android 平台 install 恒返回 None（不链接任何 Android 符号）。
        #[cfg(not(target_os = "android"))]
        {
            // SAFETY: 空指针由实现拒绝，不会解引用；非 Android 分支不触碰 FFI。
            assert!(unsafe { surface.install(std::ptr::null_mut()) }.is_none());
            assert_eq!(surface.generation(), 0);
        }
        surface.uninstall();
        assert_eq!(surface.generation(), 1);
        surface.uninstall();
        assert_eq!(surface.generation(), 2);
    }

    #[test]
    #[cfg(not(target_os = "android"))]
    fn install_fake_and_leases_without_leak() {
        let surface = DecoderSurface::new();
        assert!(surface.acquire_lease().is_none());
        assert!(!surface.has_leases());

        let gen = surface.install_fake();
        assert_eq!(gen, 1);
        assert_eq!(surface.generation(), 1);
        assert!(surface.has_window());
        assert!(!surface.has_leases());

        let (target, lease_gen) = surface.acquire_lease().unwrap();
        assert_eq!(lease_gen, 1);
        assert!(!target.raw().is_null());
        assert!(surface.has_leases());

        // 卸载只清空槽位并推进代次：已借出的引用仍有效，新借出失败。
        surface.uninstall();
        assert!(!surface.has_window());
        assert_eq!(surface.generation(), 2);
        assert!(surface.acquire_lease().is_none());
        assert!(surface.has_leases());

        surface.release_lease();
        assert!(!surface.has_leases());
        // 多余释放饱和为 0，不下溢。
        surface.release_lease();
        assert!(!surface.has_leases());

        // 重新安装推进代次，新 lease 拿到新代次与独立引用。
        let gen2 = surface.install_fake();
        assert_eq!(gen2, 3);
        let (target2, lease_gen2) = surface.acquire_lease().unwrap();
        assert_eq!(lease_gen2, 3);
        assert!(surface.has_leases());
        drop(target);
        drop(target2);
        surface.release_lease();
        assert!(!surface.has_leases());
    }

    #[test]
    fn credit_acquire_release_and_timeout() {
        let surface = DecoderSurface::new();
        // 单缓冲：初始拿 1 个信用后耗尽，第 2 次等待超时。
        assert!(surface.acquire_credit(Duration::from_millis(5)));
        let started = Instant::now();
        assert!(!surface.acquire_credit(Duration::from_millis(15)));
        assert!(started.elapsed() >= Duration::from_millis(10));

        // 重复归还饱和到 CREDIT_CAPACITY（1）。
        surface.release_credit();
        surface.release_credit();
        assert!(surface.acquire_credit(Duration::from_millis(5)));
        assert!(!surface.acquire_credit(Duration::from_millis(1)));
    }

    #[test]
    fn release_credit_wakes_waiter() {
        let surface = DecoderSurface::new();
        assert!(surface.acquire_credit(Duration::from_millis(1)));
        let waiter_surface = Arc::clone(&surface);
        let waiter =
            thread::spawn(move || waiter_surface.acquire_credit(Duration::from_millis(500)));
        thread::sleep(Duration::from_millis(20));
        surface.release_credit();
        assert!(waiter.join().unwrap());
    }

    #[test]
    fn reset_credit_wakes_waiter() {
        let surface = DecoderSurface::new();
        assert!(surface.acquire_credit(Duration::from_millis(1)));
        let waiter_surface = Arc::clone(&surface);
        let waiter =
            thread::spawn(move || waiter_surface.acquire_credit(Duration::from_millis(500)));
        thread::sleep(Duration::from_millis(20));
        surface.reset_credit();
        assert!(waiter.join().unwrap());
    }

    #[test]
    fn revoke_credit_wakes_waiter_and_blocks_until_reset() {
        let surface = DecoderSurface::new();
        assert!(surface.acquire_credit(Duration::from_millis(1)));
        let waiter_surface = Arc::clone(&surface);
        let waiter = thread::spawn(move || {
            let started = Instant::now();
            let got = waiter_surface.acquire_credit(Duration::from_secs(5));
            (got, started.elapsed())
        });
        thread::sleep(Duration::from_millis(30));
        let revoked_at = Instant::now();
        surface.revoke_credit();
        let (got, _elapsed) = waiter.join().unwrap();
        assert!(!got, "revoke_credit 期间等待者不得拿到信用");
        assert!(revoked_at.elapsed() < Duration::from_secs(1));
        assert!(!surface.acquire_credit(Duration::from_millis(5)));

        // 撤销期间即使有归还也不放行（显示 Surface 仍丢失）。
        surface.release_credit();
        assert!(!surface.acquire_credit(Duration::from_millis(5)));

        // reset_credit 恢复信用。
        surface.reset_credit();
        assert!(surface.acquire_credit(Duration::from_millis(5)));
        // 超时 0 在无信用时立即返回。
        assert!(!surface.acquire_credit(Duration::ZERO));
    }
}
