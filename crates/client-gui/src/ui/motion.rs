//! 动效原语（视觉方向 v2 §7）：时长档、缓动曲线与自管插值器。
//!
//! # 为什么颜色过渡用 `animate_bool_with_time`、几何位移必须自管
//!
//! egui 的 `animate_bool_with_time` 是**线性**插值且只输出 0..1 的标量，用它驱动 ≤120ms 的
//! 颜色/透明度过渡肉眼不可辨、还自带重绘调度；但 ≥160ms 的**几何位移**（面板上移、段控滑块、
//! 开关 knob、胶囊宽高）用线性会"顿"在起点和终点，必须走 cubic-out。
//!
//! 这个模块只放纯函数与一个极小的插值器，不碰 `egui::Context`：调用方自己决定何时
//! `request_repaint_after`（**只在动画未结束时**，见 [`Ease::is_running`]），避免自绘控件
//! 每帧无谓重绘。

/// 动效时长档（秒）。四档 + 折叠胶囊的 240ms（视觉方向 v2 §7 表）。
pub mod dur {
    /// 按钮/图标按钮颜色、按下反馈。
    pub const FAST: f32 = 0.100;
    /// 列表行 hover、tab hover、Tooltip fade、Check 弹入。
    pub const HOVER: f32 = 0.120;
    /// 面板/下拉/Toast 展开、开关滑块、段控滑块。
    pub const EXPAND: f32 = 0.160;
    /// Modal/命令面板入场、scrim fade、页面切换 fade。
    pub const MODAL: f32 = 0.180;
    /// 折叠胶囊 ↔ 展开胶囊（宽度插值）。
    #[cfg_attr(not(test), expect(dead_code, reason = "折叠胶囊几何在 3C 重做时接入"))]
    pub const CAPSULE: f32 = 0.240;
}

/// 缓动曲线。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Curve {
    /// `1 - (1 - t)^3`：所有「进入 / 位移 / 展开」。
    CubicOut,
    /// `t < 0.5 ? 4t³ : 1 - (-2t+2)³/2`：段控滑块、开关滑块（来回都要顺）。
    CubicInOut,
    /// 线性：只给 `animate_bool_with_time` 那种极短过渡（本模块提供以便统一口径）。
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "本批所有位移都用 cubic-out / cubic-in-out；线性只为统一口径预留"
        )
    )]
    Linear,
}

impl Curve {
    /// 把线性进度 `t`（0..=1）映射为缓动后的进度。
    #[must_use]
    pub fn apply(self, t: f32) -> f32 {
        let t = t.clamp(0.0, 1.0);
        match self {
            Self::CubicOut => {
                let inv = 1.0 - t;
                1.0 - inv * inv * inv
            }
            Self::CubicInOut => {
                if t < 0.5 {
                    4.0 * t * t * t
                } else {
                    let inv = -2.0 * t + 2.0;
                    1.0 - inv * inv * inv / 2.0
                }
            }
            Self::Linear => t,
        }
    }
}

/// 一个自管的标量插值器：知道起点值、终点值、起点时刻与时长。
///
/// 用法：每帧 `ease.animate(ui.ctx(), target)` 推进并取当前值；`is_running()` 为真时调用方
/// 才需要排下一次重绘（`ctx.request_repaint_after`）——动画结束后不再唤醒 UI 线程。
#[derive(Debug, Clone, Copy)]
pub struct Ease {
    /// 动画起点值。
    from: f32,
    /// 动画终点值（= 当前目标）。
    to: f32,
    /// 当前插值出的值。
    value: f32,
    /// 起点时刻（egui 的 `input.time`，秒）。
    start: f64,
    /// 时长（秒）。
    duration: f32,
    /// 曲线。
    curve: Curve,
    /// 是否在跑。
    running: bool,
}

impl Ease {
    /// 构造一个「已在目标值上」的插值器（首帧不播动画）。
    #[must_use]
    pub fn new(value: f32, curve: Curve) -> Self {
        Self {
            from: value,
            to: value,
            value,
            start: 0.0,
            duration: 0.0,
            curve,
            running: false,
        }
    }

    /// 当前值（不推进时间）。
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "只给需要无推进读数的调用方（3B/3C）；本批直接用 animate 返回值"
        )
    )]
    #[must_use]
    pub fn value(&self) -> f32 {
        self.value
    }

    /// 是否还在动画中。
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.running
    }

    /// 推进到 `now` 秒：目标变了就起一段新动画（从**当前值**出发，避免中途跳变）。
    ///
    /// 返回当前值。`duration <= 0` 时立即落到目标值。
    pub fn animate(&mut self, now: f64, target: f32, duration: f32, curve: Curve) -> f32 {
        if (target - self.to).abs() > f32::EPSILON {
            self.from = self.value;
            self.to = target;
            self.start = now;
            self.duration = duration.max(0.0);
            self.curve = curve;
            // 零时长 = 直接落到目标（用于「首帧不播动画」/ 关闭过渡动效）。
            if self.duration <= 0.0 {
                self.value = target;
                self.running = false;
                return self.value;
            }
            self.running = (target - self.from).abs() > f32::EPSILON;
        }
        if self.running {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "动画时长为亚秒级，秒数转 f32 的精度远高于一帧（16ms）"
            )]
            let elapsed = (now - self.start).max(0.0) as f32;
            let t = if self.duration <= 0.0 {
                1.0
            } else {
                elapsed / self.duration
            };
            if t >= 1.0 {
                self.value = self.to;
                self.running = false;
            } else {
                let eased = self.curve.apply(t);
                self.value = self.from + (self.to - self.from) * eased;
            }
        }
        self.value
    }
}

/// 按 egui 的当前时间推进一个 `Ease`，并**只在未结束时**排一次重绘。
///
/// 调用方拿到值直接用即可，不需要再关心 `request_repaint_after`——这也保证自绘控件在
/// 静止时不产生无谓重绘（性能要求见 3A 任务约束）。
pub fn animate(
    ctx: &egui::Context,
    ease: &mut Ease,
    target: f32,
    duration: f32,
    curve: Curve,
) -> f32 {
    let now = ctx.input(|i| i.time);
    let value = ease.animate(now, target, duration, curve);
    if ease.is_running() {
        // 下一帧再来：按剩余时间排重绘（上限一帧 16ms，避免摊主线程）。
        ctx.request_repaint_after(std::time::Duration::from_millis(16));
    }
    value
}

/// 颜色线性插值（`t` 0..=1）。自管 `Ease` 的标量直接喂给它做 hover 色过渡。
#[must_use]
pub fn lerp_color(from: egui::Color32, to: egui::Color32, t: f32) -> egui::Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |a: u8, b: u8| -> u8 {
        let a = f32::from(a);
        let b = f32::from(b);
        // 0..=255 的两个 u8 做线性插值后仍落在区间内，取整不会越界。
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "结果被 clamp 到 0..=255，转换安全"
        )]
        {
            (a + (b - a) * t).round().clamp(0.0, 255.0) as u8
        }
    };
    // `Color32` 内部是**预乘**存储：直接插值预乘分量会让半透明色（hover/scrim）的色相随
    // 透明度漂移，必须换到非预乘 sRGBA 空间做插值再量化回去。
    let [r0, g0, b0, a0] = from.to_srgba_unmultiplied();
    let [r1, g1, b1, a1] = to.to_srgba_unmultiplied();
    egui::Color32::from_rgba_unmultiplied(mix(r0, r1), mix(g0, g1), mix(b0, b1), mix(a0, a1))
}

/// 浮点线性插值。
#[must_use]
pub fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t.clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::{lerp, Curve, Ease};

    /// 三条曲线的端点与单调性：`apply(0)==0`、`apply(1)==1`、区间内单调不减。
    #[test]
    #[expect(clippy::cast_precision_loss, reason = "1..=20 的步序号转 f32 是精确值")]
    fn curves_hit_endpoints_and_are_monotonic() {
        for curve in [Curve::CubicOut, Curve::CubicInOut, Curve::Linear] {
            assert!((curve.apply(0.0) - 0.0).abs() < 1e-6, "{curve:?}");
            assert!((curve.apply(1.0) - 1.0).abs() < 1e-6, "{curve:?}");
            let mut prev = 0.0_f32;
            for step in 1..=20 {
                let v = curve.apply(step as f32 / 20.0);
                assert!(v >= prev - 1e-6, "{curve:?} 不单调：{prev} → {v}");
                prev = v;
            }
            // 越界输入被夹住（不产生 NaN / 负值）。
            assert!((curve.apply(-1.0) - 0.0).abs() < 1e-6);
            assert!((curve.apply(2.0) - 1.0).abs() < 1e-6);
        }
    }

    /// cubic-out 必须比线性"先快后慢"：中点进度 > 线性的 0.5。
    #[test]
    fn cubic_out_leads_linear() {
        assert!(Curve::CubicOut.apply(0.5) > 0.5);
        assert!((Curve::CubicOut.apply(0.5) - 0.875).abs() < 1e-6);
        // cubic-in-out 在四分之一处慢入、四分之三处与对称点相等。
        assert!(Curve::CubicInOut.apply(0.25) < 0.25);
        assert!((Curve::CubicInOut.apply(0.5) - 0.5).abs() < 1e-6);
        assert!((Curve::CubicInOut.apply(0.25) + Curve::CubicInOut.apply(0.75) - 1.0).abs() < 1e-6);
    }

    /// 自管插值器：起动画 → 中途按曲线推进 → 到点落到目标并停止（停止后不再需要重绘）。
    #[test]
    fn ease_interpolates_and_stops() {
        let mut ease = Ease::new(0.0, Curve::CubicOut);
        assert!(!ease.is_running(), "初值即目标值，不该在跑");
        // 目标变 100，时长 0.16s。
        assert_eq!(ease.animate(1.0, 100.0, 0.16, Curve::CubicOut), 0.0);
        assert!(ease.is_running());
        // 中点（t=0.5）：cubic-out 给 87.5。
        let mid = ease.animate(1.08, 100.0, 0.16, Curve::CubicOut);
        assert!((mid - 87.5).abs() < 0.01, "中点应走 cubic-out：{mid}");
        // 到点：精确落在目标并停止。
        let done = ease.animate(1.2, 100.0, 0.16, Curve::CubicOut);
        assert!((done - 100.0).abs() < 1e-6);
        assert!(!ease.is_running(), "动画结束必须停，否则会一直重绘");
        // 目标不变时不重新起动画（幂等）。
        assert!((ease.animate(1.3, 100.0, 0.16, Curve::CubicOut) - 100.0).abs() < 1e-6);
        assert!(!ease.is_running());
        // 无推进读数与 animate 返回值一致（`Ease::value`）。
        assert!((ease.value() - 100.0).abs() < 1e-6);
    }

    /// 时长档必须单调递增（v2 §7 表：100 / 120 / 160 / 180 / 240ms）。
    #[test]
    fn duration_steps_are_ordered() {
        use super::dur;
        // `black_box`：这些是常量，直接断言常量会被 `assertions_on_constants` 判为恒真。
        let steps =
            std::hint::black_box([dur::FAST, dur::HOVER, dur::EXPAND, dur::MODAL, dur::CAPSULE]);
        assert!(
            steps.windows(2).all(|pair| pair[0] < pair[1]),
            "时长档必须严格递增：{steps:?}"
        );
        assert!((steps[4] - 0.240).abs() < 1e-6);
    }

    /// 中途改目标：从**当前值**出发（不跳回 0），且新动画会重新跑起来。
    #[test]
    fn ease_retargets_from_current_value() {
        let mut ease = Ease::new(0.0, Curve::CubicOut);
        ease.animate(0.0, 100.0, 1.0, Curve::CubicOut);
        let mid = ease.animate(0.5, 100.0, 1.0, Curve::CubicOut);
        assert!(mid > 50.0 && mid < 100.0);
        // 中途掉头回 0：起点必须是 mid 而不是 0。
        let retarget = ease.animate(0.5, 0.0, 1.0, Curve::CubicOut);
        assert!(
            (retarget - mid).abs() < 1e-6,
            "改目标不能跳变：{mid} → {retarget}"
        );
        assert!(ease.is_running());
    }

    /// 零时长：直接落到目标（用于"首帧不播动画"的场景）。
    #[test]
    fn zero_duration_snaps() {
        let mut ease = Ease::new(0.0, Curve::CubicOut);
        assert!((ease.animate(0.0, 42.0, 0.0, Curve::CubicOut) - 42.0).abs() < 1e-6);
        assert!(!ease.is_running());
    }

    /// 颜色与标量插值：端点精确、中点取中。
    #[test]
    fn color_and_scalar_lerp() {
        use super::lerp_color;
        let a = egui::Color32::from_rgba_unmultiplied(0, 0, 0, 0);
        let b = egui::Color32::from_rgba_unmultiplied(200, 100, 50, 255);
        assert_eq!(lerp_color(a, b, 0.0), a);
        assert_eq!(lerp_color(a, b, 1.0), b);
        let mid = lerp_color(a, b, 0.5);
        assert_eq!(
            mid,
            egui::Color32::from_rgba_unmultiplied(100, 50, 25, 128),
            "中点必须是 sRGBA 空间的半值（不是预乘分量插值）"
        );
        assert!((lerp(0.0, 10.0, 0.25) - 2.5).abs() < 1e-6);
        assert!((lerp(0.0, 10.0, 5.0) - 10.0).abs() < 1e-6, "越界 t 被夹住");
    }
}
