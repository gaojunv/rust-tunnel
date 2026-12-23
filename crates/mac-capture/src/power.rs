//! macOS 电源管理：远程会话期间唤醒显示器并防止显示器空闲熄灭。
//!
//! # 为什么需要
//!
//! 被控端锁屏后显示器闲置熄灭（display sleep）时，ScreenCaptureKit 拿不到新帧，引擎的
//! 首帧等待超时——控制器表现为「锁屏熄屏后连上却没有首帧画面」。Apple 文档对这类
//! 「需要访问 framebuffer / GPU 的远程客户端」给出的正规做法是：
//!
//! 1. [`wake_display`]（`IOPMAssertionDeclareUserActivity` + `kIOPMUserActiveRemote`）：
//!    把已熄灭的显示器**点亮**并推迟显示器休眠；
//! 2. [`DisplayAwakeGuard`]（`PreventUserIdleDisplaySleep` 断言）：会话进行期间持续
//!    阻止显示器空闲熄灭，会话结束 `Drop` 时释放，让系统恢复原有节能行为。
//!
//! # 平台
//!
//! 真实现只在 macOS 编译（IOKit `IOPMAssertion*`）；其它平台是空操作，保证本 crate
//! 在 Windows/Linux 上空壳可编译。

/// 远程会话期间持有的「显示器保持常亮」断言；`Drop` 时释放。
#[derive(Debug)]
pub struct DisplayAwakeGuard {
    /// IOKit 返回的断言 ID；`None` 表示创建失败（不阻断采集，只是少了防休眠）。
    #[cfg(target_os = "macos")]
    assertion: Option<u32>,
}

impl DisplayAwakeGuard {
    /// 唤醒显示器并持有「阻止显示器空闲休眠」断言。失败只记日志，不阻断采集。
    #[must_use]
    pub fn acquire() -> Self {
        #[cfg(target_os = "macos")]
        {
            imp::declare_user_activity();
            let assertion = imp::create_display_assertion();
            if assertion.is_none() {
                tracing::warn!(
                    "创建 PreventUserIdleDisplaySleep 断言失败，会话期间显示器可能再次空闲熄灭"
                );
            }
            Self { assertion }
        }
        #[cfg(not(target_os = "macos"))]
        {
            Self {}
        }
    }
}

impl Drop for DisplayAwakeGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        if let Some(id) = self.assertion.take() {
            imp::release(id);
        }
    }
}

/// 声明一次「远端用户活动」：点亮已熄灭的显示器并推迟显示器休眠。
///
/// 会话初始化由 [`DisplayAwakeGuard::acquire`] 负责调用；此函数单独导出供需要在
/// 会话中途再次唤起显示器的调用方使用。
pub fn wake_display() {
    #[cfg(target_os = "macos")]
    imp::declare_user_activity();
}

#[cfg(target_os = "macos")]
mod imp {
    use objc2_core_foundation::CFString;

    /// `kIOReturnSuccess`（IOKit 返回码 0）。
    const K_IO_RETURN_SUCCESS: i32 = 0;
    /// `kIOPMUserActiveRemote`（`IOPMUserActiveType`：Local = 0、Remote = 1）。
    const K_IOPM_USER_ACTIVE_REMOTE: i32 = 1;
    /// `kIOPMAssertionLevelOn`。
    const K_IOPM_ASSERTION_LEVEL_ON: u32 = 255;
    /// 「阻止显示器空闲休眠」断言类型名（`kIOPMAssertPreventUserIdleDisplaySleep` 的值）。
    const ASSERTION_TYPE_DISPLAY: &str = "PreventUserIdleDisplaySleep";
    /// 声明用户活动时上报的调用方名称（Apple 要求非空、不超过 128 字符）。
    const ACTIVITY_NAME: &str = "RustTunnel Remote Control";
    /// 断言的人类可读原因（`pmset -g assertions` 里可见）。
    const ASSERTION_REASON: &str = "RustTunnel 远程会话进行中";

    // IOKit 电源管理（IOKit/pwr_mgt/IOPMLib.h）。
    #[link(name = "IOKit", kind = "framework")]
    extern "C" {
        fn IOPMAssertionDeclareUserActivity(
            assertion_name: &CFString,
            user_type: i32,
            assertion_id: *mut u32,
        ) -> i32;
        fn IOPMAssertionCreateWithName(
            assertion_type: &CFString,
            assertion_level: u32,
            assertion_name: &CFString,
            assertion_id: *mut u32,
        ) -> i32;
        fn IOPMAssertionRelease(assertion_id: u32) -> i32;
    }

    /// `IOPMAssertionDeclareUserActivity(kIOPMUserActiveRemote)`：点亮显示器并推迟其休眠。
    ///
    /// 头文件明确把该调用指给「需要访问 framebuffer / GPU 的远程客户端」。
    pub(super) fn declare_user_activity() {
        let name = CFString::from_static_str(ACTIVITY_NAME);
        let mut id = 0_u32;
        // SAFETY: `name` 在本次调用期间存活；`id` 是本地可写出参。
        let rc = unsafe {
            IOPMAssertionDeclareUserActivity(&name, K_IOPM_USER_ACTIVE_REMOTE, &raw mut id)
        };
        if rc == K_IO_RETURN_SUCCESS {
            tracing::info!("已声明远端用户活动（唤醒/保持显示器点亮）");
        } else {
            tracing::warn!(
                code = rc,
                "IOPMAssertionDeclareUserActivity 失败，显示器可能未被唤醒"
            );
        }
    }

    /// 创建 `PreventUserIdleDisplaySleep` 断言并返回其 ID；失败返回 `None`。
    pub(super) fn create_display_assertion() -> Option<u32> {
        let kind = CFString::from_static_str(ASSERTION_TYPE_DISPLAY);
        let reason = CFString::from_static_str(ASSERTION_REASON);
        let mut id = 0_u32;
        // SAFETY: 两个 CFString 在本次调用期间存活；`id` 是本地可写出参。
        let rc = unsafe {
            IOPMAssertionCreateWithName(&kind, K_IOPM_ASSERTION_LEVEL_ON, &reason, &raw mut id)
        };
        (rc == K_IO_RETURN_SUCCESS).then_some(id)
    }

    /// 释放断言。调用方保证 `id` 来自 [`create_display_assertion`] 且只释放一次。
    pub(super) fn release(id: u32) {
        // SAFETY: `id` 由 [`create_display_assertion`] 成功返回；`DisplayAwakeGuard::drop`
        // 通过 `Option::take` 保证只释放一次。
        let rc = unsafe { IOPMAssertionRelease(id) };
        if rc != K_IO_RETURN_SUCCESS {
            tracing::warn!(code = rc, "IOPMAssertionRelease 失败");
        }
    }
}
