//! MFT 编码器的**渐进式帧内刷新（intra-refresh / GDR）**纯逻辑：周期、比例与降级决策。
//!
//! # 与 NVENC 对齐的期望参数
//!
//! NVENC 路径用 `INTRA_REFRESH_SECONDS = 1`、`intraRefreshPeriod = intraRefreshCnt = fps`：
//! 一轮刷新覆盖 `fps × 1` 帧（每秒刷完整屏一次），每帧只把约 `1/fps` 的画面强制为帧内。
//! 这里给出同样的期望值，用于日志、观测与单测。
//!
//! # MFT 侧能表达的只有布尔开关
//!
//! Windows `codecapi.h`（以及 `windows` 0.62 导出）里与本功能对应的属性只有
//! `CODECAPI_AVEncVideoGradualIntraRefresh`（GUID `8f347dee-cb0d-49ba-b462-db6927ee2101`；
//! **不存在** `CODECAPI_AVEncVideoIntraRefresh`）。它是布尔开关，没有「周期帧数」或
//! 「每帧刷新比例」参数，实际刷新节奏由各厂商 MFT 决定（通常与 GOP 长度相关）。因此
//! [`IntraRefreshPlan`] 的 `period_frames` / `refresh_ratio_ppm` 只是**与 NVENC 对齐的期望值**，
//! 真正写进 MFT 的只有开关值（见 `super::configure_intra_refresh`）。
//!
//! # 降级策略（尽力而为，绝不拖垮编码器创建）
//!
//! - **软件 MFT 一律不启用**：`H264 Encoder MFT` 虽对 `IsSupported` / `SetValue(VT_UI4(1))`
//!   返回成功，语义无保证；软编继续靠引擎 10 s 周期 IDR 兜底。
//! - 硬件 MFT：`IsSupported` 失败 → [`IntraRefreshOutcome::Unsupported`]；`SetValue` 被拒
//!   （或写入成功但 `GetValue` 回读不是开启）→ [`IntraRefreshOutcome::NotApplied`]。
//! - 无论结论如何，**无限 GOP 不变**：[`gop_size_with_intra_refresh`] 恒返回
//!   `u32::MAX`（[`super::GOP_SIZE_INFINITE`]），intra refresh 与无限 GOP / 10 s 周期
//!   IDR 兜底互不覆盖。

/// 与 NVENC 路径对齐：一轮 intra refresh 覆盖的秒数。
pub(super) const INTRA_REFRESH_SECONDS: u32 = 1;

/// 每帧刷新比例的定点分母（ppm，百万分之一）。
pub(super) const REFRESH_RATIO_PPM: u32 = 1_000_000;

/// 与 NVENC 对齐的期望 intra refresh 参数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct IntraRefreshPlan {
    /// 一轮刷新覆盖的帧数：`fps × INTRA_REFRESH_SECONDS`（至少 1）。
    pub(super) period_frames: u32,
    /// 每帧刷新的画面比例（ppm）：约 `1 / period_frames`。
    pub(super) refresh_ratio_ppm: u32,
}

/// 对 MFT 的 `CODECAPI_AVEncVideoGradualIntraRefresh` 写入尝试的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EnableAttempt {
    /// `SetValue` 成功且 `GetValue` 回读为开启。
    Verified,
    /// `SetValue` 成功但回读不是开启（回读为 0 / 未知类型 / 回读失败）。
    Unverified,
    /// 所有 VARIANT 编码的 `SetValue` 都被拒绝。
    Rejected,
}

/// intra refresh 的最终结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum IntraRefreshOutcome {
    /// 不支持（`IsSupported` 失败、软件 MFT 按策略跳过，或 fps 非法）。
    Unsupported,
    /// 声明支持但设置未生效（被拒 / 回读未开启）。
    NotApplied,
    /// 已写入并回读确认生效。
    Enabled(IntraRefreshPlan),
}

impl IntraRefreshOutcome {
    /// 是否真的启用（只有 [`Self::Enabled`] 为真）。
    pub(super) fn is_enabled(self) -> bool {
        matches!(self, Self::Enabled(_))
    }

    /// 已启用时的期望周期帧数；未启用为 0。
    pub(super) fn period_frames(self) -> u32 {
        match self {
            Self::Enabled(plan) => plan.period_frames,
            Self::Unsupported | Self::NotApplied => 0,
        }
    }

    /// 已启用时的每帧刷新比例（ppm）；未启用为 0。
    pub(super) fn refresh_ratio_ppm(self) -> u32 {
        match self {
            Self::Enabled(plan) => plan.refresh_ratio_ppm,
            Self::Unsupported | Self::NotApplied => 0,
        }
    }
}

/// 期望的 intra refresh 计划：`fps == 0`（非法）或编码器不支持时返回 `None`。
///
/// `fps == 0` 不做除法；极大 `fps` 走饱和乘法，比例至少 1 ppm（不返回 0）。
pub(super) fn plan_intra_refresh(fps: u32, supported: bool) -> Option<IntraRefreshPlan> {
    if !supported || fps == 0 {
        return None;
    }
    let period_frames = fps.saturating_mul(INTRA_REFRESH_SECONDS).max(1);
    let refresh_ratio_ppm = (REFRESH_RATIO_PPM / period_frames).max(1);
    Some(IntraRefreshPlan {
        period_frames,
        refresh_ratio_ppm,
    })
}

/// 是否启用 intra refresh 的**纯决策**（不接触 COM）。
///
/// 只有「硬件路径 + 声明支持 + fps 合法 + [`EnableAttempt::Verified`]」才启用；
/// 其余情况一律保持关闭（[`IntraRefreshOutcome::Unsupported`] 或
/// [`IntraRefreshOutcome::NotApplied`]），由引擎 10 s 周期 IDR 兜底。
pub(super) fn refresh_policy(
    fps: u32,
    hardware: bool,
    is_supported: bool,
    attempt: EnableAttempt,
) -> IntraRefreshOutcome {
    let plan = if hardware {
        plan_intra_refresh(fps, is_supported)
    } else {
        None
    };
    let Some(plan) = plan else {
        return IntraRefreshOutcome::Unsupported;
    };
    match attempt {
        EnableAttempt::Verified => IntraRefreshOutcome::Enabled(plan),
        EnableAttempt::Unverified | EnableAttempt::Rejected => IntraRefreshOutcome::NotApplied,
    }
}

/// 与 intra refresh 共存的 GOP 大小：**恒为无限 GOP**（`CODECAPI_AVEncMPVGOPSize = 0xFFFFFFFF`）。
///
/// intra refresh 只写 `CODECAPI_AVEncVideoGradualIntraRefresh`，不覆盖、不放宽、也不
/// 依赖 GOP；[`super::configure_gop`] 用本函数取 GOP 值，单测锁住两个分支都等于
/// [`super::GOP_SIZE_INFINITE`]。
pub(super) fn gop_size_with_intra_refresh(_outcome: IntraRefreshOutcome) -> u32 {
    super::GOP_SIZE_INFINITE
}

#[cfg(test)]
mod tests {
    use super::*;

    /// fps 1..=120 全覆盖：周期 = fps × 1 秒，每帧刷新 ≈ 1/fps 画面，与 NVENC 对齐。
    #[test]
    fn period_and_ratio_cover_every_fps_up_to_120() {
        assert_eq!(INTRA_REFRESH_SECONDS, 1, "与 NVENC 的 1 秒周期对齐");
        for fps in 1..=120u32 {
            let plan = plan_intra_refresh(fps, true).expect("支持且 fps 合法时应有计划");
            assert_eq!(plan.period_frames, fps * INTRA_REFRESH_SECONDS);
            assert_eq!(plan.period_frames, fps, "fps={fps}");
            assert_eq!(plan.refresh_ratio_ppm, REFRESH_RATIO_PPM / fps, "fps={fps}");
            // 取整误差 < 1 帧对应的 1/fps ppm。
            let total = u64::from(plan.refresh_ratio_ppm) * u64::from(fps);
            assert!(
                total.abs_diff(u64::from(REFRESH_RATIO_PPM)) <= u64::from(fps),
                "fps={fps} 每帧比例 × 周期应约等于整屏"
            );
        }
    }

    /// 非法参数（fps=0）、不支持、软件 MFT：一律回退关闭，周期/比例为 0。
    #[test]
    fn invalid_or_unsupported_inputs_fall_back_to_disabled() {
        assert_eq!(plan_intra_refresh(0, true), None, "fps=0 非法，回退关闭");
        assert_eq!(plan_intra_refresh(30, false), None, "不支持时没有计划");

        let invalid_fps = refresh_policy(0, true, true, EnableAttempt::Verified);
        assert_eq!(invalid_fps, IntraRefreshOutcome::Unsupported);
        assert!(!invalid_fps.is_enabled());

        let unsupported = refresh_policy(30, true, false, EnableAttempt::Verified);
        assert_eq!(unsupported, IntraRefreshOutcome::Unsupported);

        let software = refresh_policy(30, false, true, EnableAttempt::Verified);
        assert_eq!(
            software,
            IntraRefreshOutcome::Unsupported,
            "软件 MFT 即使声称支持也不启用"
        );
        assert!(!software.is_enabled());
        assert_eq!(software.period_frames(), 0);
        assert_eq!(software.refresh_ratio_ppm(), 0);
    }

    /// `SetValue` 被拒或回读未开启（QSV 情形）：保持关闭，继续靠周期 IDR。
    #[test]
    fn rejected_or_unverified_attempts_stay_disabled() {
        for attempt in [EnableAttempt::Rejected, EnableAttempt::Unverified] {
            let outcome = refresh_policy(30, true, true, attempt);
            assert_eq!(outcome, IntraRefreshOutcome::NotApplied, "{attempt:?}");
            assert!(!outcome.is_enabled());
            assert_eq!(outcome.period_frames(), 0);
            assert_eq!(outcome.refresh_ratio_ppm(), 0);
        }
        let enabled = refresh_policy(60, true, true, EnableAttempt::Verified);
        assert!(enabled.is_enabled());
        assert_eq!(enabled.period_frames(), 60);
        assert_eq!(enabled.refresh_ratio_ppm(), 16_666);
    }

    /// 极大 fps 饱和不溢出，比例至少 1 ppm；fps=1 时每帧整屏刷新（比例 100%）。
    #[test]
    fn extreme_fps_saturates_and_keeps_ratio_nonzero() {
        let plan = plan_intra_refresh(u32::MAX, true).expect("极大 fps 仍应给出计划");
        assert_eq!(plan.period_frames, u32::MAX);
        assert_eq!(plan.refresh_ratio_ppm, 1, "取整后至少 1 ppm");
        assert_eq!(
            plan_intra_refresh(1, true).map(|plan| plan.refresh_ratio_ppm),
            Some(REFRESH_RATIO_PPM)
        );
    }

    /// intra refresh 与无限 GOP 共存：任何结论下 GOP 都保持 `0xFFFFFFFF`，互不覆盖。
    #[test]
    fn intra_refresh_never_overrides_infinite_gop() {
        let outcomes = [
            IntraRefreshOutcome::Unsupported,
            IntraRefreshOutcome::NotApplied,
            refresh_policy(30, true, true, EnableAttempt::Rejected),
            refresh_policy(60, true, true, EnableAttempt::Verified),
            refresh_policy(120, true, true, EnableAttempt::Verified),
        ];
        for outcome in outcomes {
            assert_eq!(gop_size_with_intra_refresh(outcome), u32::MAX);
            assert_eq!(
                gop_size_with_intra_refresh(outcome),
                crate::mft_encoder::GOP_SIZE_INFINITE
            );
        }
        // 启用 intra refresh 时周期仍独立计算，不依赖 GOP 值。
        let enabled = outcomes[3];
        assert!(enabled.is_enabled());
        assert_eq!(enabled.period_frames(), 60);
    }
}
