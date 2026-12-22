//! 应用主题：Fluent 风格的令牌、全局 `Style` 与常用 `Frame`。
//!
//! 设计约束（决定了这里的形状）：
//! - **实色层次，不做 Mica**：用背景 / 卡片 / 抬升面 / 输入框四层色阶表达层次。透明交换链
//!   在 wgpu/glow 两条后端上行为不一，截图与录屏还可能发黑，收益不抵风险。
//! - **默认固定品牌强调色**（见 [`crate::ui::accent`]）：品牌蓝青是设计期算好的色阶，
//!   不读系统、不走亮度钳制；「跟随系统强调色」降级为设置页里的显式选项，那时才回到
//!   「钳到可读区间」的旧逻辑（否则深色主题下用户选的深色强调色会读不出来）。
//! - **会话窗口跟随应用主题**：这里从不硬编码 `dark_mode`，所有颜色都由 [`palette`] 依据
//!   `style.visuals.dark_mode` 选择。会话视口仍用 [`scoped_session_style`] 做作用域覆盖
//!   （eframe 的视口回调串行执行，守卫析构时原样恢复，因此不会污染主窗口）。
//!
//! 色板取值与用途逐条对应 01-visual-direction §2.2；圆角阶梯见 §3.1，投影四档见 §3.3。

use std::sync::{Arc, OnceLock};

use crate::prefs::AccentSource;

/// 会话窗口配色令牌。深色/浅色各一套，由 [`palette`] 按当前 `Style` 选择。
#[derive(Debug, Clone, Copy)]
pub struct Palette {
    /// 窗口/场景底色。
    pub bg: egui::Color32,
    /// 卡片、工具栏等表层底色。
    pub surface: egui::Color32,
    /// 比 `surface` 再抬升一层的控件底色（次级按钮、内嵌卡）。
    pub surface_raised: egui::Color32,
    /// 悬停/选中行的浅色填充。
    pub surface_alt: egui::Color32,
    /// 常规描边。
    pub stroke: egui::Color32,
    /// 强调描边（白色/黑色低透明度）。
    pub stroke_strong: egui::Color32,
    /// 分隔线（比 `stroke` 更弱）。
    pub divider: egui::Color32,
    /// 主强调色。
    pub accent: egui::Color32,
    /// 强调色悬停态。
    pub accent_hover: egui::Color32,
    /// 主强调色的低透明度填充（选中态背景、图标砖）。
    pub accent_dim: egui::Color32,
    /// 强调色底上的文字色（按亮度自动选黑/白）。
    pub on_accent: egui::Color32,
    /// 正文颜色。
    pub text: egui::Color32,
    /// 次要文本颜色。
    pub text_weak: egui::Color32,
    /// 禁用文本颜色。
    pub text_disabled: egui::Color32,
    /// 成功/在线。
    pub ok: egui::Color32,
    /// 警告/重连中。
    pub warn: egui::Color32,
    /// 错误/断开。
    pub err: egui::Color32,
    /// 阴影颜色（已带透明度）。
    pub shadow: egui::Color32,
    /// 当前是否深色。
    pub dark: bool,
    /// 输入框 / 搜索框底色（替代 `fluent_style` 里的硬编码）。
    pub input_bg: egui::Color32,
    /// 左导航底板（替代 `nav_frame` 里的硬编码）。
    pub nav_bg: egui::Color32,
    /// 强调色按下态。
    pub accent_pressed: egui::Color32,
    /// 品牌渐变起点（= `accent`）。
    pub brand_from: egui::Color32,
    /// 品牌渐变终点（蓝青）。
    pub brand_to: egui::Color32,
    /// 辅助色：只表达两种含义——**P2P 直连**、**服务实例托管**。
    pub teal: egui::Color32,
    /// `teal` 的浅底（直连徽标、服务接管徽标）。
    #[allow(dead_code, reason = "暂无调用点：P2P 直连改用 teal 文字色，浅底未用")]
    pub teal_dim: egui::Color32,
    /// 键盘焦点外圈（已带透明度）。
    pub focus_ring: egui::Color32,
    /// Modal 遮罩。
    #[allow(
        dead_code,
        reason = "Modal 遮罩令牌：会话窗口的锁屏确认走 egui::Modal 自带背景，暂无调用点"
    )]
    pub scrim: egui::Color32,
    /// 玻璃填充（已带透明度，α 230–235）。
    pub glass_fill: egui::Color32,
    /// 玻璃 1px 描边。
    pub glass_stroke: egui::Color32,
    /// 玻璃顶部 1px 高光（模拟玻璃上沿受光）。
    pub glass_highlight: egui::Color32,
    /// 开关关闭轨道。
    pub toggle_off: egui::Color32,
    /// 开关关闭轨道 · 悬停。
    pub toggle_off_hover: egui::Color32,
}

/// Fluent 蓝的回退值：浅色 `#0067C0`、深色 `#60CDFF`（仅在「跟随系统」且读不到系统色时用）。
const FALLBACK_ACCENT_LIGHT: [u8; 3] = [0x00, 0x67, 0xC0];
const FALLBACK_ACCENT_DARK: [u8; 3] = [0x60, 0xCD, 0xFF];

/// 固定品牌强调色（浅色 `#1B7FF2` / 深色 `#3E8EF7`）——**不走 `clamp_luminance`**：
/// 这两个值是设计期按对比度校验过的（01 §2.3），钳制反而会把它改掉。
const BRAND_ACCENT_LIGHT: [u8; 3] = [0x1B, 0x7F, 0xF2];
const BRAND_ACCENT_DARK: [u8; 3] = [0x3E, 0x8E, 0xF7];
/// 品牌渐变终点（蓝青）。
const BRAND_TO_LIGHT: [u8; 3] = [0x1F, 0xC8, 0xD6];
const BRAND_TO_DARK: [u8; 3] = [0x2F, 0xD3, 0xDB];
/// 辅助色：P2P 直连 / 服务实例托管。
const TEAL_LIGHT: [u8; 3] = [0x0F, 0xB3, 0xB8];
const TEAL_DARK: [u8; 3] = [0x2E, 0xD0, 0xD4];

/// 系统强调色只解析一次（`palette` 每帧都会调用）。仅在「跟随系统」来源下被读取。
fn accent_hint() -> Option<[u8; 3]> {
    static HINT: OnceLock<Option<[u8; 3]>> = OnceLock::new();
    *HINT.get_or_init(crate::ui::accent::system_accent_rgb)
}

/// 一组强调色（常态 / 悬停 / 按下）：三者必须来自同一底色，否则悬停会「跳色」。
#[derive(Debug, Clone, Copy)]
struct AccentSet {
    /// 常态。
    accent: [u8; 3],
    /// 悬停。
    hover: [u8; 3],
    /// 按下。
    pressed: [u8; 3],
}

/// 由一枚底色派生悬停/按下态（品牌常量与系统色共用同一套派生规则，除品牌色另有定值）。
fn derive_accent(base: [u8; 3], dark: bool) -> AccentSet {
    AccentSet {
        accent: base,
        hover: if dark {
            mix(base, [255, 255, 255], 0.14)
        } else {
            mix(base, [0, 0, 0], 0.12)
        },
        pressed: if dark {
            mix(base, [255, 255, 255], 0.06)
        } else {
            mix(base, [0, 0, 0], 0.24)
        },
    }
}

/// 解析当前模式的强调色组。
///
/// 优先级：`RUST_TUNNEL_ACCENT` 环境变量（截图评审用，两种来源下都生效、不钳制）→
/// 品牌常量（默认，不读系统）→ 系统色 + 亮度钳制（`AccentSource::System`）。
fn accent_set(dark: bool) -> AccentSet {
    if let Some(raw) = crate::ui::accent::env_accent_rgb() {
        return derive_accent(raw, dark);
    }
    if crate::ui::accent::source() == AccentSource::System {
        return match (accent_hint(), dark) {
            (Some(raw), true) => derive_accent(clamp_luminance(raw, 0.55, 0.82), true),
            (Some(raw), false) => derive_accent(clamp_luminance(raw, 0.22, 0.58), false),
            (None, true) => derive_accent(FALLBACK_ACCENT_DARK, true),
            (None, false) => derive_accent(FALLBACK_ACCENT_LIGHT, false),
        };
    }
    // 品牌蓝青：accent / hover / pressed 都是设计定值（01 §2.2），不读系统、不钳制。
    if dark {
        AccentSet {
            accent: BRAND_ACCENT_DARK,
            hover: [0x59, 0x9E, 0xF8],
            pressed: [0x30, 0x6F, 0xC1],
        }
    } else {
        AccentSet {
            accent: BRAND_ACCENT_LIGHT,
            hover: [0x18, 0x70, 0xD5],
            pressed: [0x15, 0x63, 0xBD],
        }
    }
}

/// 粗略感知亮度（0.0–1.0）。
#[must_use]
pub fn luminance(color: egui::Color32) -> f32 {
    (0.299 * f32::from(color.r()) + 0.587 * f32::from(color.g()) + 0.114 * f32::from(color.b()))
        / 255.0
}

fn rgb([r, g, b]: [u8; 3]) -> egui::Color32 {
    egui::Color32::from_rgb(r, g, b)
}

/// 带透明度的颜色（令牌表里大量「同色不同 alpha」的写法靠它少写一遍 r/g/b）。
fn with_alpha(color: egui::Color32, alpha: u8) -> egui::Color32 {
    egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "颜色通道是 0..=255 的定点数，四舍五入后落在 u8 范围内"
)]
fn mix(from: [u8; 3], to: [u8; 3], t: f32) -> [u8; 3] {
    let t = t.clamp(0.0, 1.0);
    let lerp = |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * t).round() as u8;
    [
        lerp(from[0], to[0]),
        lerp(from[1], to[1]),
        lerp(from[2], to[2]),
    ]
}

/// 把颜色亮度钳进 `[lo, hi]`：暗了往白色混，亮了按比例压暗。
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "颜色通道是 0..=255 的定点数，四舍五入后落在 u8 范围内"
)]
fn clamp_luminance(rgb_in: [u8; 3], lo: f32, hi: f32) -> [u8; 3] {
    let lum = luminance(rgb(rgb_in));
    if lum < lo {
        let t = (lo - lum) / (1.0 - lum).max(f32::EPSILON);
        mix(rgb_in, [255, 255, 255], t)
    } else if lum > hi {
        let scale = hi / lum.max(f32::EPSILON);
        [
            (f32::from(rgb_in[0]) * scale).round() as u8,
            (f32::from(rgb_in[1]) * scale).round() as u8,
            (f32::from(rgb_in[2]) * scale).round() as u8,
        ]
    } else {
        rgb_in
    }
}

/// 按 `style.visuals.dark_mode` 返回深色或浅色令牌。
#[must_use]
pub fn palette(style: &egui::Style) -> Palette {
    let dark = style.visuals.dark_mode;
    let set = accent_set(dark);
    let accent = rgb(set.accent);
    let on_accent = if luminance(accent) > 0.55 {
        egui::Color32::from_rgb(0x0A, 0x0A, 0x0A)
    } else {
        egui::Color32::WHITE
    };
    // 选中底 / 图标砖：浅色 12%、深色 18%（01 §2.2）。跟着 accent 走，不另写定值。
    let accent_dim = with_alpha(accent, if dark { 46 } else { 31 });
    if dark {
        let teal = rgb(TEAL_DARK);
        Palette {
            bg: rgb([0x0E, 0x13, 0x1A]),
            surface: rgb([0x16, 0x1D, 0x27]),
            surface_raised: rgb([0x1C, 0x25, 0x32]),
            surface_alt: rgb([0x23, 0x2E, 0x3D]),
            stroke: rgb([0x2A, 0x35, 0x43]),
            stroke_strong: egui::Color32::from_rgba_unmultiplied(255, 255, 255, 41),
            divider: egui::Color32::from_rgba_unmultiplied(255, 255, 255, 18),
            accent,
            accent_hover: rgb(set.hover),
            accent_dim,
            on_accent,
            text: rgb([0xEA, 0xF0, 0xF8]),
            text_weak: rgb([0xA6, 0xB4, 0xC6]),
            text_disabled: rgb([0x66, 0x76, 0x8A]),
            ok: rgb([0x4E, 0xD0, 0x8A]),
            warn: rgb([0xF0, 0xB4, 0x40]),
            err: rgb([0xFF, 0x8A, 0x8A]),
            shadow: egui::Color32::from_rgba_unmultiplied(0, 0, 0, 158),
            dark,
            input_bg: rgb([0x11, 0x18, 0x23]),
            nav_bg: rgb([0x12, 0x19, 0x24]),
            accent_pressed: rgb(set.pressed),
            brand_from: accent,
            brand_to: rgb(BRAND_TO_DARK),
            teal,
            teal_dim: with_alpha(teal, 46),
            focus_ring: with_alpha(accent, 140),
            scrim: egui::Color32::from_rgba_unmultiplied(0, 0, 0, 140),
            glass_fill: egui::Color32::from_rgba_unmultiplied(0x16, 0x1D, 0x27, 230),
            glass_stroke: egui::Color32::from_rgba_unmultiplied(255, 255, 255, 36),
            glass_highlight: egui::Color32::from_rgba_unmultiplied(255, 255, 255, 46),
            toggle_off: rgb([0x46, 0x56, 0x6B]),
            toggle_off_hover: rgb([0x55, 0x67, 0x7F]),
        }
    } else {
        let teal = rgb(TEAL_LIGHT);
        Palette {
            bg: rgb([0xF3, 0xF6, 0xFA]),
            surface: egui::Color32::WHITE,
            surface_raised: rgb([0xF8, 0xFA, 0xFD]),
            surface_alt: rgb([0xEA, 0xEF, 0xF6]),
            stroke: rgb([0xE3, 0xE9, 0xF1]),
            stroke_strong: egui::Color32::from_rgba_unmultiplied(15, 23, 42, 46),
            divider: egui::Color32::from_rgba_unmultiplied(15, 23, 42, 18),
            accent,
            accent_hover: rgb(set.hover),
            accent_dim,
            on_accent,
            text: rgb([0x10, 0x18, 0x28]),
            text_weak: rgb([0x5A, 0x6A, 0x80]),
            text_disabled: rgb([0x96, 0xA3, 0xB6]),
            ok: rgb([0x0E, 0x8A, 0x4F]),
            warn: rgb([0xB2, 0x5E, 0x00]),
            err: rgb([0xD9, 0x2D, 0x20]),
            shadow: egui::Color32::from_rgba_unmultiplied(16, 24, 40, 26),
            dark,
            input_bg: egui::Color32::WHITE,
            nav_bg: egui::Color32::WHITE,
            accent_pressed: rgb(set.pressed),
            brand_from: accent,
            brand_to: rgb(BRAND_TO_LIGHT),
            teal,
            teal_dim: with_alpha(teal, 36),
            focus_ring: with_alpha(accent, 115),
            scrim: egui::Color32::from_rgba_unmultiplied(10, 16, 26, 115),
            glass_fill: egui::Color32::from_rgba_unmultiplied(255, 255, 255, 235),
            glass_stroke: egui::Color32::from_rgba_unmultiplied(15, 23, 42, 26),
            glass_highlight: egui::Color32::from_rgba_unmultiplied(255, 255, 255, 230),
            toggle_off: rgb([0xC4, 0xCE, 0xDB]),
            toggle_off_hover: rgb([0xAE, 0xBA, 0xCB]),
        }
    }
}

/// 在 `base` 之上生成本次会话视口使用的 `Style`（会话窗口与主窗口同一套令牌）。
#[must_use]
pub fn session_style(base: &egui::Style) -> egui::Style {
    fluent_style(base)
}

/// 主窗口的全局 `Style`：Fluent 的控件形状、字号与间距。
#[must_use]
pub fn fluent_style(base: &egui::Style) -> egui::Style {
    let mut style = base.clone();
    let p = palette(&style);

    let visual = &mut style.visuals;
    visual.panel_fill = p.bg;
    visual.window_fill = p.surface;
    visual.window_stroke = egui::Stroke::new(1.0_f32, p.stroke);
    // 输入框底色走令牌：原先这里硬编码 0x1B/WHITE，与色板脱节（改色板时漏改一处就花）。
    visual.extreme_bg_color = p.input_bg;
    visual.faint_bg_color = p.surface_alt;
    visual.code_bg_color = p.surface_raised;
    visual.selection.bg_fill = p.accent_dim;
    visual.selection.stroke = egui::Stroke::new(1.0_f32, p.accent);
    visual.hyperlink_color = p.accent;
    visual.warn_fg_color = p.warn;
    visual.error_fg_color = p.err;
    visual.window_corner_radius = egui::CornerRadius::same(14);
    visual.menu_corner_radius = egui::CornerRadius::same(14);
    // 弹层（ComboBox / Modal）用 shadow-4（01 §3.3）。
    visual.window_shadow = shadow_with(&p, 1200, [0, 12], 32);
    visual.popup_shadow = shadow_with(&p, 1000, [0, 8], 24);

    // 自定义控件不吃 `widgets.*`（它们自己画），这里主要影响 ComboBox / Slider / TextEdit 边框。
    let radius = egui::CornerRadius::same(10);
    let widgets = &mut visual.widgets;
    widgets.noninteractive = egui::style::WidgetVisuals {
        bg_fill: p.surface,
        weak_bg_fill: egui::Color32::TRANSPARENT,
        bg_stroke: egui::Stroke::new(1.0_f32, p.stroke),
        corner_radius: radius,
        fg_stroke: egui::Stroke::new(1.0_f32, p.text),
        expansion: 0.0,
    };
    widgets.inactive = egui::style::WidgetVisuals {
        bg_fill: p.surface_raised,
        weak_bg_fill: p.surface_raised,
        bg_stroke: egui::Stroke::new(1.0_f32, p.stroke),
        corner_radius: radius,
        fg_stroke: egui::Stroke::new(1.0_f32, p.text),
        expansion: 0.0,
    };
    widgets.hovered = egui::style::WidgetVisuals {
        bg_fill: p.surface_alt,
        weak_bg_fill: p.surface_alt,
        bg_stroke: egui::Stroke::new(1.0_f32, p.stroke_strong),
        corner_radius: radius,
        fg_stroke: egui::Stroke::new(1.0_f32, p.text),
        expansion: 0.0,
    };
    widgets.active = egui::style::WidgetVisuals {
        bg_fill: p.accent_dim,
        // 选中项（`SelectableLabel`）画的是 `weak_bg_fill`：用低透明度强调色 + 强调描边。
        weak_bg_fill: p.accent_dim,
        bg_stroke: egui::Stroke::new(1.0_f32, p.accent),
        corner_radius: radius,
        fg_stroke: egui::Stroke::new(1.0_f32, p.text),
        expansion: 0.0,
    };

    let spacing = &mut style.spacing;
    spacing.item_spacing = egui::vec2(8.0, 8.0);
    spacing.button_padding = egui::vec2(14.0, 8.0);
    spacing.interact_size = egui::vec2(32.0, 32.0);
    spacing.window_margin = egui::Margin::symmetric(14, 12);
    spacing.combo_width = 168.0;
    spacing.indent = 16.0;
    spacing.scroll.bar_width = 8.0;
    spacing.scroll.bar_inner_margin = 4.0;
    spacing.scroll.bar_outer_margin = 2.0;

    let proportional = egui::FontFamily::Proportional;
    let heading = crate::fonts::heading_family();
    style
        .text_styles
        .insert(egui::TextStyle::Heading, egui::FontId::new(20.0, heading));
    style.text_styles.insert(
        egui::TextStyle::Body,
        egui::FontId::new(14.0, proportional.clone()),
    );
    style.text_styles.insert(
        egui::TextStyle::Button,
        egui::FontId::new(14.0, proportional.clone()),
    );
    style.text_styles.insert(
        egui::TextStyle::Small,
        egui::FontId::new(11.5, proportional),
    );
    style.text_styles.insert(
        egui::TextStyle::Monospace,
        egui::FontId::new(12.5, egui::FontFamily::Monospace),
    );
    style.animation_time = 0.10;

    style
}

/// 把 Fluent 样式写到所有主题（浅色/深色各一份）上；启动与切换主题时调用。
pub fn apply_global_style(ctx: &egui::Context) {
    ctx.all_styles_mut(|style| {
        *style = fluent_style(style);
    });
}

/// 会话视口样式的作用域守卫：析构时把保存的 `Style` 原样写回。
///
/// eframe 的视口回调是**串行**执行的（同一时刻只有一个视口在跑），所以在会话视口的回调里
/// 开头调用 [`scoped_session_style`]、让守卫活到回调结束，就不会污染主窗口或其它视口。
pub struct StyleGuard {
    /// 共享的 `egui::Context`（恢复样式用）。
    ctx: egui::Context,
    /// 进入会话视口前的样式。
    prev: Arc<egui::Style>,
}

impl Drop for StyleGuard {
    fn drop(&mut self) {
        self.ctx.set_style(self.prev.clone());
    }
}

/// 保存当前样式、切换到 [`session_style`]，返回在作用域结束时恢复原样式的守卫。
#[must_use]
pub fn scoped_session_style(ctx: &egui::Context) -> StyleGuard {
    let prev = ctx.style();
    ctx.set_style(session_style(&prev));
    StyleGuard {
        ctx: ctx.clone(),
        prev,
    }
}

/// 投影四档（01 §3.3）：`(alpha 千分比, offset, blur)`。
///
/// 卡片只配 shadow-1（`shadow × 0.8`），hero / hover 抬起的卡配 shadow-2，浮层配 shadow-3，
/// Modal 配 shadow-4。**不给每张卡片都加投影**——投影一多，层次就退化成「到处都糊」。
fn shadow_with(p: &Palette, permille: u32, offset: [i8; 2], blur: u8) -> egui::Shadow {
    egui::Shadow {
        offset,
        blur,
        spread: 0,
        color: with_alpha(p.shadow, scaled_alpha(p.shadow.a(), permille)),
    }
}

/// 把 alpha 按千分比缩放（`1000` = 不变）。用整数算，避免浮点截断 lint。
fn scaled_alpha(alpha: u8, permille: u32) -> u8 {
    let scaled = u32::from(alpha) * permille / 1000;
    u8::try_from(scaled.min(255)).unwrap_or(255)
}

/// shadow-1：主卡、设置分组卡。
#[must_use]
pub fn shadow_1(p: &Palette) -> egui::Shadow {
    shadow_with(p, 800, [0, 1], 3)
}

/// shadow-2：hero 卡、hover 抬起的设备卡、延迟胶囊。
#[must_use]
pub fn shadow_2(p: &Palette) -> egui::Shadow {
    shadow_with(p, 1000, [0, 2], 8)
}

/// shadow-3：控制中心胶囊、下拉面板、ComboBox 弹层。
#[must_use]
pub fn shadow_3(p: &Palette) -> egui::Shadow {
    shadow_with(p, 1000, [0, 8], 24)
}

/// 卡片：表层底色 + 细描边 + 14 圆角 + shadow-1（01 §4.2.1）。
pub fn card_frame(style: &egui::Style) -> egui::Frame {
    let p = palette(style);
    egui::Frame::new()
        .fill(p.surface)
        .stroke(egui::Stroke::new(1.0_f32, p.stroke))
        .corner_radius(egui::CornerRadius::same(14))
        .inner_margin(egui::Margin::symmetric(16, 14))
        .shadow(shadow_1(&p))
}

/// 设置分组卡：与 [`card_frame`] 同底同边同圆角，但**内边距为 0**——标题行（44/52 高）与
/// 内容行各自带 16 的水平内边距，中间的满宽分隔线才能从卡片左缘一直画到右缘。
/// 内部分区由 [`crate::ui::widgets::settings_group_card`] 负责。
pub fn group_frame(style: &egui::Style) -> egui::Frame {
    let p = palette(style);
    egui::Frame::new()
        .fill(p.surface)
        .stroke(egui::Stroke::new(1.0_f32, p.stroke))
        .corner_radius(egui::CornerRadius::same(14))
        .inner_margin(egui::Margin::symmetric(0, 0))
        .shadow(shadow_1(&p))
}

/// 主视觉卡（状态页顶部的连接概览）：与普通卡片同底色，但用强调色细描边（22% 染色）、
/// 更宽松的留白（20/18）与 shadow-2 把它抬成「这一页的主卡」。
pub fn hero_frame(style: &egui::Style) -> egui::Frame {
    let p = palette(style);
    let edge = with_alpha(p.accent, if p.dark { 72 } else { 56 });
    egui::Frame::new()
        .fill(p.surface)
        .stroke(egui::Stroke::new(1.0_f32, edge))
        .corner_radius(egui::CornerRadius::same(16))
        .inner_margin(egui::Margin::symmetric(20, 18))
        .shadow(shadow_2(&p))
}

/// 左侧导航栏底板：白底（浅色）/ 深蓝灰（深色），**不描边**——与内容区的分界由
/// `main.rs::show_nav` 在面板右缘画的一条 1px `divider` 竖线表达（`Frame` 只能四边描边）。
pub fn nav_frame(style: &egui::Style) -> egui::Frame {
    let p = palette(style);
    egui::Frame::new()
        .fill(p.nav_bg)
        .inner_margin(egui::Margin::symmetric(12, 12))
}

/// 页面主体：背景色 + 统一内边距（24/20）。
pub fn page_frame(style: &egui::Style) -> egui::Frame {
    egui::Frame::new()
        .fill(palette(style).bg)
        .inner_margin(egui::Margin::symmetric(24, 20))
}

/// 工具栏：玻璃面（`glass_fill` 90–92% 不透明）+ 1px `glass_stroke` + 16 圆角 + shadow-3。
///
/// **为什么玻璃不做真模糊**：egui 0.31 没有背景采样模糊（`BackdropFilter` 不存在），
/// 高不透明度填充 + 描边 + 投影已经足够表达「浮在画面上」，糊成一片反而看不清读数。
pub fn toolbar_frame(style: &egui::Style) -> egui::Frame {
    let p = palette(style);
    egui::Frame::new()
        .fill(p.glass_fill)
        .stroke(egui::Stroke::new(1.0_f32, p.glass_stroke))
        .corner_radius(egui::CornerRadius::same(16))
        .inner_margin(egui::Margin::symmetric(8, 8))
        .shadow(shadow_3(&p))
}

/// 下拉面板（控制中心各栏目面板）：圆角 16、`surface`、`stroke`、shadow-3、内边距 14/12。
pub fn panel_frame(style: &egui::Style) -> egui::Frame {
    let p = palette(style);
    egui::Frame::new()
        .fill(p.surface)
        .stroke(egui::Stroke::new(1.0_f32, p.stroke))
        .corner_radius(egui::CornerRadius::same(16))
        .inner_margin(egui::Margin::symmetric(14, 12))
        .shadow(shadow_3(&p))
}

/// 内嵌卡（设备卡、设置小组、会话 chip）：圆角 12、`surface_raised`、`stroke`、**无投影**。
#[allow(
    dead_code,
    reason = "内嵌卡（圆角 12）暂无调用点：设备卡/分组卡各自画背景，留给后续页面"
)]
pub fn inset_frame(style: &egui::Style) -> egui::Frame {
    let p = palette(style);
    egui::Frame::new()
        .fill(p.surface_raised)
        .stroke(egui::Stroke::new(1.0_f32, p.stroke))
        .corner_radius(egui::CornerRadius::same(12))
        .inner_margin(egui::Margin::symmetric(12, 10))
}

/// 会话标签条底板：`glass_fill`、无圆角、贴满左右；底部 1px `divider` 由调用方画
/// （`Frame` 画不出「只有底边」的描边）。
pub fn tab_strip_frame(style: &egui::Style) -> egui::Frame {
    let p = palette(style);
    egui::Frame::new()
        .fill(p.glass_fill)
        .inner_margin(egui::Margin::symmetric(0, 0))
}

/// 画面容器：场景底色，无描边（不抢视频画面的注意力）。
pub fn scene_frame(style: &egui::Style) -> egui::Frame {
    egui::Frame::new().fill(palette(style).bg)
}

/// 统计角标：**半透明**浮层底板（角标盖在画面上，不能把它挡成一块实心板）。
///
/// 与 [`card_frame`] 的区别只有三处，且都是为了「不挡画面、不吃点击」：
/// - 底色 alpha 降到 170（深色）/ 190（浅色），能透出底下的视频画面；
/// - 细描边 + 圆角 10（**单测锁**，不要为了与 12 统一去改）、内边距 12×10；
/// - **没有投影**——投影会在画面边缘投出一圈灰雾，而角标只是读数，不需要浮起感。
///
/// 角标本身必须挂在 `egui::Area::interactable(false)` 上才真正点击穿透（见
/// [`crate::ui::session_window::stats_overlay`]）；这里的半透明只解决视觉遮挡。
pub fn stats_frame(style: &egui::Style) -> egui::Frame {
    let p = palette(style);
    let fill = with_alpha(p.surface, if p.dark { 170 } else { 190 });
    egui::Frame::new()
        .fill(fill)
        .stroke(egui::Stroke::new(1.0_f32, p.stroke))
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(12, 10))
}

/// 品牌渐变填充（横向 `from` → `to`，带圆角轮廓）。
///
/// epaint 0.31 的 `Brush` 只有纹理、没有线性渐变，所以这里用 `Mesh` 逐顶点着色自己画：
/// 把圆角矩形按 x 切成若干竖条，每条按圆角半径算上下边。渐变只允许用在 3 处（品牌标记 /
/// 导航选中竖条 / 会话标签激活顶边），且都允许退化成实色 `brand_from`——调用方按需选择。
#[expect(
    clippy::cast_precision_loss,
    reason = "渐变采样点与竖条下标都是小整数，转 f32 的精度损失不可感知"
)]
pub fn brand_fill(
    painter: &egui::Painter,
    rect: egui::Rect,
    radius: f32,
    from: egui::Color32,
    to: egui::Color32,
) {
    if rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }
    let r = radius
        .max(0.0)
        .min(rect.height() / 2.0)
        .min(rect.width() / 2.0);
    let steps = 16_usize;
    // 圆角轮廓：给定 x 求该列的上下边界（四角圆弧各占 r）。
    let edge = |x: f32| -> (f32, f32) {
        let dx = if x < rect.left() + r {
            rect.left() + r - x
        } else if x > rect.right() - r {
            x - (rect.right() - r)
        } else {
            0.0
        };
        let cut = if dx >= r {
            r
        } else {
            r - (r * r - dx * dx).max(0.0).sqrt()
        };
        (rect.top() + cut, rect.bottom() - cut)
    };
    let mut mesh = egui::epaint::Mesh::default();
    for i in 0..steps {
        let t0 = i as f32 / steps as f32;
        let t1 = (i + 1) as f32 / steps as f32;
        let x0 = rect.left() + rect.width() * t0;
        let x1 = rect.left() + rect.width() * t1;
        let (top0, bottom0) = edge(x0);
        let (top1, bottom1) = edge(x1);
        let c0 = lerp_color(from, to, t0);
        let c1 = lerp_color(from, to, t1);
        let Ok(base) = u32::try_from(mesh.vertices.len()) else {
            break;
        };
        for (pos, color) in [
            (egui::pos2(x0, top0), c0),
            (egui::pos2(x1, top1), c1),
            (egui::pos2(x1, bottom1), c1),
            (egui::pos2(x0, bottom0), c0),
        ] {
            mesh.vertices.push(egui::epaint::Vertex {
                pos,
                uv: egui::epaint::WHITE_UV,
                color,
            });
        }
        mesh.add_triangle(base, base + 1, base + 2);
        mesh.add_triangle(base, base + 2, base + 3);
    }
    painter.add(egui::Shape::mesh(mesh));
}

/// 两色之间线性插值（`t` 越界会被夹到 0..=1）。
fn lerp_color(from: egui::Color32, to: egui::Color32, t: f32) -> egui::Color32 {
    rgb(mix(
        [from.r(), from.g(), from.b()],
        [to.r(), to.g(), to.b()],
        t,
    ))
}

#[cfg(test)]
mod tests {
    //! 纯样式测试：不构造 `egui::Context`（`scoped_session_style` 需要在真实上下文里调用）。

    use super::{card_frame, fluent_style, luminance, palette, session_style, stats_frame};
    use crate::prefs::AccentSource;
    use egui::{FontFamily, Style, TextStyle};

    fn style(dark: bool) -> Style {
        let mut base = Style::default();
        base.visuals.dark_mode = dark;
        base
    }

    #[test]
    fn session_style_keeps_dark_mode() {
        for dark in [true, false] {
            assert_eq!(
                session_style(&style(dark)).visuals.dark_mode,
                dark,
                "会话样式不得翻转主题"
            );
        }
    }

    #[test]
    fn fluent_style_uses_rounded_corners() {
        let style = fluent_style(&Style::default());
        assert!(style.visuals.window_corner_radius.nw > 0);
        assert!(style.visuals.widgets.inactive.corner_radius.nw > 0);
        assert!(style.visuals.widgets.hovered.corner_radius.nw > 0);
    }

    #[test]
    fn dark_and_light_palettes_differ_with_contrast() {
        let dark = palette(&style(true));
        let light = palette(&style(false));
        assert_ne!(dark.bg, light.bg);
        assert_ne!(dark.text, light.text);
        assert_ne!(dark.accent, light.accent);

        // 正文与底色必须保持足够对比（深色亮字、浅色暗字）。
        assert!((luminance(dark.text) - luminance(dark.bg)).abs() > 0.4);
        assert!((luminance(light.text) - luminance(light.bg)).abs() > 0.4);
    }

    /// 强调色底上的文字必须真的读得出来（系统强调色可能是浅黄或深蓝）。
    #[test]
    fn accent_and_on_accent_keep_contrast() {
        for dark in [true, false] {
            let p = palette(&style(dark));
            assert!(
                (luminance(p.accent) - luminance(p.on_accent)).abs() > 0.35,
                "dark={dark} 时强调色与文字色对比不足"
            );
        }
    }

    /// 三层表面必须可区分（背景 / 卡片 / 抬升面），否则层次感会消失。
    #[test]
    fn surface_layers_are_distinct() {
        for dark in [true, false] {
            let p = palette(&style(dark));
            assert_ne!(p.bg, p.surface, "dark={dark}");
            assert_ne!(p.surface, p.surface_raised, "dark={dark}");
        }
    }

    #[test]
    fn session_text_styles_define_heading_and_body() {
        let style = fluent_style(&Style::default());
        let heading = style
            .text_styles
            .get(&TextStyle::Heading)
            .expect("缺少 Heading 字号");
        let body = style
            .text_styles
            .get(&TextStyle::Body)
            .expect("缺少 Body 字号");
        assert!(heading.size > body.size);
        assert_eq!(body.family, FontFamily::Proportional);
    }

    /// 统计角标底板必须**半透明、无投影**：它盖在画面上，实心底板或投影都会挡住视频。
    #[test]
    fn stats_frame_is_translucent_without_shadow() {
        for dark in [true, false] {
            let base = style(dark);
            let stats = stats_frame(&base);
            let card = card_frame(&base);
            let expected_alpha = if dark { 170 } else { 190 };
            assert_eq!(
                stats.fill.a(),
                expected_alpha,
                "角标底色 alpha 应可透出画面"
            );
            assert!(
                stats.fill.a() < card.fill.a(),
                "角标必须比实心卡片更透明（dark={dark}）"
            );
            assert_eq!(stats.shadow.blur, 0, "角标不得带投影");
            assert_eq!(stats.shadow.color.a(), 0, "角标投影必须完全透明");
            assert_eq!(stats.corner_radius, egui::CornerRadius::same(10));
        }
    }

    /// 品牌强调色是**设计定值**：不读系统、不走钳制，深浅两套各自固定，`on_accent` 恒为白。
    #[test]
    fn brand_accent_is_fixed_and_meets_contrast() {
        // `RUST_TUNNEL_ACCENT` 是截图评审用的显式覆盖：设了它就不该断言品牌常量。
        if crate::ui::accent::env_accent_rgb().is_some() {
            return;
        }
        assert_eq!(
            crate::ui::accent::source(),
            AccentSource::Brand,
            "默认强调色来源必须是品牌蓝青"
        );
        let light = palette(&style(false));
        let dark = palette(&style(true));
        assert_eq!(light.accent, egui::Color32::from_rgb(0x1B, 0x7F, 0xF2));
        assert_eq!(dark.accent, egui::Color32::from_rgb(0x3E, 0x8E, 0xF7));
        assert_eq!(light.on_accent, egui::Color32::WHITE);
        assert_eq!(dark.on_accent, egui::Color32::WHITE);
        // 渐变起点必须等于 accent：两者各写一份迟早漂移。
        assert_eq!(light.brand_from, light.accent);
        assert_eq!(dark.brand_from, dark.accent);
        // 悬停/按下必须来自同一底色（不能跳色）。
        assert_ne!(light.accent_hover, light.accent);
        assert_ne!(light.accent_pressed, light.accent_hover);
        assert_ne!(dark.accent_hover, dark.accent);
        assert_ne!(dark.accent_pressed, dark.accent_hover);
    }

    /// 新令牌的透明度与分层是设计约束，不是随手值：玻璃必须够不透明、遮罩必须够暗、
    /// 选中底必须是浅染，导航与输入框都必须与相邻层可分。
    #[test]
    fn new_tokens_are_opaque_or_semi_as_designed() {
        for dark in [true, false] {
            let p = palette(&style(dark));
            assert!(
                p.glass_fill.a() >= 225,
                "玻璃填充太透会读不清读数（dark={dark}）"
            );
            assert!(p.scrim.a() >= 110, "Modal 遮罩不够暗（dark={dark}）");
            assert!(
                p.accent_dim.a() < 90,
                "选中底只能是浅染，不能变成实色块（dark={dark}）"
            );
            assert!(p.focus_ring.a() >= 100, "焦点环要看得出来（dark={dark}）");
            assert_ne!(p.input_bg, p.surface_alt, "输入框底不能与悬停行同色");
            assert_ne!(p.nav_bg, p.bg, "导航底板必须与页面底色分层");
            assert_ne!(
                p.teal, p.accent,
                "teal 只表达直连/服务托管，不能与强调色撞色"
            );
            assert_ne!(p.toggle_off, p.accent, "开关关闭轨道不得用强调色");
            assert_ne!(p.toggle_off_hover, p.toggle_off, "悬停轨道要能看出变化");
        }
    }
}
