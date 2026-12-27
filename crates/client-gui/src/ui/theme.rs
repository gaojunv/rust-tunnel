//! 主题令牌 v2（视觉方向 v2 §2 色板 / §3 字阶 / §4 形状与层次 / §9.1 差异清单）。
//!
//! # 三条不可破的约束
//!
//! 1. **深色不靠阴影做层次**：四档中性面（bg / nav / card / surface_2）之间靠底色差与发丝线；
//!    `shadow_1` 在深色返回**全透明**投影（单测锁死），只有 L2/L3 浮层才用 shadow_2/3。
//! 2. **一个强调色**：强调色是靛蓝 `#3355E8`（浅）/ `#6180FF`（深），且深色把「文字/图标色」
//!    与「实底填充」拆成 `accent` 与 `accent_fill` 两个令牌——同一个蓝不可能既在深底上读得清、
//!    又当白字的底还够暗（v2 §2.1 #3）。
//! 3. **不用颜色单独表达状态**：所有状态色都成套给出 `tone`（图标/圆点）+ `tone_soft`（填充）
//!    + `tone_text`（soft 底上的字）；调用方按「落点」选，不自己调透明度。

use std::sync::{Arc, OnceLock};

use crate::prefs::AccentSource;

// ── 圆角阶梯（v2 §4.1）：同一屏最多 3 种 ──────────────────────────────────────────
/// 会话窗口 v5 玻璃面板 / 浮层大圆角（r24）：控制面板、锁屏确认、命令面板一族。
pub const R_2XL: u8 = 24;
/// hero 卡 / Modal / 命令面板。
pub const R_XL: u8 = 20;
/// 普通卡 / 浮层面板 / 下拉弹层 / Toast。
pub const R_LG: u8 = 16;
/// 34px 控件（按钮/输入/下拉/段控）、预设卡、统计角标。
pub const R_MD: u8 = 10;
/// 28px 按钮、图标按钮、列表项、会话 tab、徽标块。
pub const R_SM: u8 = 8;
/// 复选/单选、徽标、kbd。
pub const R_XS: u8 = 6;

// ── 字号阶梯（v2 §3）：只有 40 / 26 / 18 / 14 / 13.5 / 13 / 12 七档，最小 12 ──────────
/// 页面标题（主窗口 5 页与设置页共用）。
pub const FONT_DISPLAY: f32 = 26.0;
/// 状态页 RTT 大数字（全应用只出现一次）。
pub const FONT_HERO: f32 = 40.0;
/// 区块标题。
pub const FONT_H2: f32 = 18.0;
/// 卡片标题 / 列表主文本 / 设置行标题 / 按钮文字。
pub const FONT_H3: f32 = 14.0;
/// 长文本、空状态说明。
pub const FONT_BODY: f32 = 14.0;
/// 副标题、设置行说明、列表副文本。
pub const FONT_BODY_S: f32 = 13.0;
/// 时间戳、分组标签、角标、kbd、徽标（**下限：不得再小**）。
pub const FONT_CAPTION: f32 = 12.0;
/// 所有控件标签（按钮、下拉、字段 label）。
pub const FONT_LABEL: f32 = 13.5;
/// 表格数字、延迟、地址（等宽）。
pub const FONT_NUM: f32 = 13.0;
/// 预设卡副行（等宽）。
pub const FONT_NUM_S: f32 = 12.0;

/// 标题栏高度（v6 F3：两平台一致；透明玻璃胶囊顶栏，54 = 上 8 + 胶囊 38 + 下 8）。
pub const TITLE_BAR_H: f32 = 54.0;
/// 标题栏玻璃胶囊高度（38）。
pub const TITLE_CAPSULE_H: f32 = 38.0;
/// 标题栏胶囊距顶（8）。
pub const TITLE_CAPSULE_TOP: f32 = 8.0;
/// 标题栏胶囊圆角（r14）。
pub const TITLE_CAPSULE_R: u8 = 14;
/// 标题栏胶囊距窗口左右缘（16）。
pub const TITLE_CAPSULE_MARGIN: f32 = 16.0;
/// 胶囊内小按钮边长（30×30、r10）。
pub const TITLE_CAPSULE_BTN: f32 = 30.0;

/// 悬浮玻璃活动栏：距左 16、距顶 62（标题栏 54 + 8）、宽 208、距底 16、圆角 r24。
pub const RAIL_LEFT: f32 = 16.0;
/// 活动栏距顶（标题栏底 + 8）。
pub const RAIL_TOP: f32 = 62.0;
/// 活动栏宽。
pub const RAIL_W: f32 = 208.0;
/// 活动栏距底。
pub const RAIL_BOTTOM: f32 = 16.0;
/// 活动栏圆角。
pub const RAIL_R: u8 = 24;
/// 导航项高度（40）与图标砖边长（28）。
pub const NAV_ITEM_H: f32 = 40.0;
/// 导航项图标砖边长。
pub const NAV_TILE: f32 = 28.0;

/// 内容区左缘（= 活动栏 16 + 208 + 16）、距右 / 距底 / 距顶（标题栏底 + 8）。
pub const CONTENT_LEFT: f32 = 240.0;
/// 内容区距右。
pub const CONTENT_RIGHT: f32 = 16.0;
/// 内容区距底。
pub const CONTENT_BOTTOM: f32 = 16.0;
/// 内容区距顶（相对标题栏下缘）。
pub const CONTENT_TOP_GAP: f32 = 8.0;
/// macOS 红绿灯让位宽度（v2 §5.3：比原生按钮组 68 多 10 的余量）。
pub const MACOS_TRAFFIC_LIGHTS_W: f32 = 78.0;

/// 悬浮滚动条宽：静止 8px、hover / 拖动 12px（6/8 太细，拖不稳）。
pub const SCROLL_BAR_W: f32 = 8.0;
/// 悬浮滚动条离容器右缘的内缩：4px 让开卡片 1px border 与 r16 圆角。
pub const SCROLL_BAR_INSET: f32 = 4.0;
/// 卡片内滚动时给滚动条让出的内容空隙（条 8 + 离边 4 + 2px 余量；hover 12px 时贴到内缘）。
pub const SCROLL_CONTENT_GUTTER: f32 = 14.0;

/// 颜色令牌（v2 §2.2 深色 / §2.3 浅色）。字段名即规范里的令牌名，不要缩写。
#[derive(Debug, Clone, Copy)]
pub struct Palette {
    /// 内容区纸面（canvas）。
    pub bg: egui::Color32,
    /// 标题栏 + 侧栏（chrome）；v6 F3 顶栏/活动栏已改玻璃令牌，字段保留给单测与回退。
    #[cfg_attr(not(test), expect(dead_code, reason = "主窗口 chrome 改玻璃后不再读取，单测仍可能比对"))]
    pub nav: egui::Color32,
    /// 卡片。
    pub card: egui::Color32,
    /// 二级面：段控槽、次级按钮、hover 行、chip。
    pub surface_2: egui::Color32,
    /// 凹槽：输入框、日志、代码块、进度槽。
    pub sunken: egui::Color32,
    /// 1px 发丝边（卡片、卡内控件）。
    pub border: egui::Color32,
    /// 输入框边、次按钮边、hover 边。
    pub border_strong: egui::Color32,
    /// 列表行 / 设置行分隔。
    pub divider: egui::Color32,
    /// 通用悬停叠加。
    pub hover: egui::Color32,
    /// 按下叠加。
    pub pressed: egui::Color32,
    /// 选中行叠加（= accent_soft 同值）。
    pub selected: egui::Color32,
    /// 图标 / 文字 / 描边 / 焦点。
    pub accent: egui::Color32,
    /// 实底按钮 / 开关开态 / 选中滑块。
    pub accent_fill: egui::Color32,
    /// 实底按钮悬停。
    pub accent_fill_hover: egui::Color32,
    /// 实底按钮按下。
    pub accent_fill_pressed: egui::Color32,
    /// 染底：选中、预设卡、图标砖。
    pub accent_soft: egui::Color32,
    /// 强调底上的字（恒白）。
    pub on_accent: egui::Color32,
    /// 正文/标题。
    pub text_1: egui::Color32,
    /// 次要正文/说明。
    pub text_2: egui::Color32,
    /// 辅助/占位/时间戳（浅色只允许落在 card 上，见 02 v2 §9）。
    pub text_3: egui::Color32,
    /// 禁用文字。
    pub disabled: egui::Color32,
    /// 成功/已连接。
    pub ok: egui::Color32,
    /// `ok` 的染底。
    pub ok_soft: egui::Color32,
    /// `ok_soft` 底上的字。
    pub ok_text: egui::Color32,
    /// 警告/重连。
    pub warn: egui::Color32,
    /// `warn` 的染底。
    pub warn_soft: egui::Color32,
    /// `warn_soft` 底上的字。
    pub warn_text: egui::Color32,
    /// 错误/危险。
    pub err: egui::Color32,
    /// `err` 的染底。
    pub err_soft: egui::Color32,
    /// `err_soft` 底上的字。
    pub err_text: egui::Color32,
    /// 提示条主色（= accent）。
    pub info: egui::Color32,
    /// 提示条染底。
    pub info_soft: egui::Color32,
    /// 提示条文字。
    pub info_text: egui::Color32,
    /// 辅助色：只表达 P2P 直连与服务接管。
    pub teal: egui::Color32,
    /// `teal` 的染底。
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "teal 染底留给 3B/3C 的服务接管 / 直连标识")
    )]
    pub teal_soft: egui::Color32,
    /// 2px 焦点外圈（已带透明度）。
    pub focus_ring: egui::Color32,
    /// 投影的原始颜色（三级阴影按它派生透明度）。
    pub shadow_base: egui::Color32,
    /// Modal 遮罩。
    pub scrim: egui::Color32,
    /// 玻璃/浮层底板（α 235 / 240）。
    pub glass_fill: egui::Color32,
    /// 玻璃 1px 边。
    pub glass_stroke: egui::Color32,
    /// 玻璃顶部 1px 高光。
    pub glass_highlight: egui::Color32,
    /// 会话窗口 v5 · 顶栏胶囊填充（半透明，透出系统模糊背景：DWM Acrylic / NSVisualEffect）。
    pub glass_chrome: egui::Color32,
    /// 会话窗口 v5 · 控制面板填充（高不透明度玻璃底，透一点画面又不脏字）。
    pub glass_panel: egui::Color32,
    /// 会话窗口 v5 · 面板内默认块（未选中预设票券 / 段控槽）：**定值不透明色**。
    ///
    /// 刻意不用「白色低 alpha」叠加：egui 0.31 的 `from_rgba_unmultiplied` 在线性空间做预乘，
    /// 低 alpha 的浅色在画面上会明显偏亮（α14 的白 ≈ α66 的效果），定值色才能稳稳匹配设计稿。
    pub glass_plate: egui::Color32,
    /// 会话窗口 v5 · 面板内默认块悬停。
    pub glass_plate_hover: egui::Color32,
    /// 会话窗口 v5 · 面板内默认块 1px 描边 / 胶囊内分隔线。
    pub glass_plate_line: egui::Color32,
    /// 会话窗口 v5 · 胶囊内激活标签 / 胶囊内选中块（定值色，压在半透明胶囊上）。
    pub glass_chip: egui::Color32,
    /// 强调渐变终点（靛 → 紫：选中票券 / 激活菜单钮 / 勾选徽标）。
    pub accent_to: egui::Color32,
    /// 强调光晕（激活菜单钮 / 选中票券的外发光投影色，已带透明度）。
    pub accent_glow: egui::Color32,
    /// 自绘 Tooltip 底。
    pub tooltip_bg: egui::Color32,
    /// 自绘 Tooltip 文字。
    pub tooltip_text: egui::Color32,
    /// 开关关闭轨。
    pub toggle_off: egui::Color32,
    /// 开关关闭轨 · 悬停。
    pub toggle_off_hover: egui::Color32,
    /// 自绘滚动条手柄。
    pub scroll_thumb: egui::Color32,
    /// 自绘滚动条手柄 · 悬停/拖动。
    pub scroll_thumb_hover: egui::Color32,
    /// 关闭按钮悬停底（**只有它用红**）。
    pub win_close: egui::Color32,
    /// 品牌渐变起点（= accent_fill，只给 app mark 与托盘）。
    pub brand_from: egui::Color32,
    /// 品牌渐变终点（#5B9BFF）。
    pub brand_to: egui::Color32,
    /// 当前是否深色。
    pub dark: bool,
}

/// 「跟随系统」读不到系统色时的回退：浅色 `#3355E8`、深色 `#6180FF`（= 品牌色）。
const FALLBACK_ACCENT_LIGHT: [u8; 3] = [0x33, 0x55, 0xE8];
const FALLBACK_ACCENT_DARK: [u8; 3] = [0x61, 0x80, 0xFF];

/// 品牌强调色定值（v2 §2.2/§2.3）。
const BRAND_ACCENT_LIGHT: [u8; 3] = [0x33, 0x55, 0xE8];
const BRAND_ACCENT_DARK: [u8; 3] = [0x61, 0x80, 0xFF];
const BRAND_FILL_LIGHT: [u8; 3] = [0x33, 0x55, 0xE8];
const BRAND_FILL_DARK: [u8; 3] = [0x3D, 0x5C, 0xE6];
const BRAND_FILL_HOVER_LIGHT: [u8; 3] = [0x2A, 0x48, 0xCC];
const BRAND_FILL_HOVER_DARK: [u8; 3] = [0x4A, 0x69, 0xF0];
const BRAND_FILL_PRESSED_LIGHT: [u8; 3] = [0x22, 0x3B, 0xA8];
const BRAND_FILL_PRESSED_DARK: [u8; 3] = [0x33, 0x50, 0xCC];
/// 品牌渐变终点（v2 §8.6：`#3D5CE6 → #5B9BFF`；app mark 同）。
const BRAND_TO: [u8; 3] = [0x5B, 0x9B, 0xFF];
/// 辅助色（只表达 P2P 直连与服务接管）。
const TEAL_LIGHT: [u8; 3] = [0x0F, 0xB3, 0xB8];
const TEAL_DARK: [u8; 3] = [0x2E, 0xD0, 0xD4];

/// 系统强调色只解析一次（`palette` 每帧都会调用）。仅在「跟随系统」来源下被读取。
fn accent_hint() -> Option<[u8; 3]> {
    static HINT: OnceLock<Option<[u8; 3]>> = OnceLock::new();
    *HINT.get_or_init(crate::ui::accent::system_accent_rgb)
}

/// 一组强调色（文字色 / 实底 / 实底 hover / 实底 pressed）。
#[derive(Debug, Clone, Copy)]
struct AccentSet {
    /// 图标、文字、描边、焦点环。
    accent: [u8; 3],
    /// 实底填充。
    fill: [u8; 3],
    /// 实底悬停。
    fill_hover: [u8; 3],
    /// 实底按下。
    fill_pressed: [u8; 3],
}

/// 由一枚底色派生整套强调色：浅色 `accent_fill == accent`，深色实底压暗 22%（v2 §2.1 #4）。
fn derive_accent(accent: [u8; 3], dark: bool) -> AccentSet {
    let fill = if dark {
        mix(accent, [0, 0, 0], 0.22)
    } else {
        accent
    };
    AccentSet {
        accent,
        fill,
        fill_hover: if dark {
            mix(fill, [255, 255, 255], 0.10)
        } else {
            mix(fill, [0, 0, 0], 0.18)
        },
        fill_pressed: if dark {
            mix(fill, [0, 0, 0], 0.14)
        } else {
            mix(fill, [0, 0, 0], 0.33)
        },
    }
}

/// 解析当前模式的强调色组。
///
/// 优先级：`RUST_TUNNEL_ACCENT` 环境变量（截图评审用，两种来源下都生效、不钳制）→
/// 品牌定值（默认，不读系统）→ 系统色 + 亮度钳制（`AccentSource::System`）。
fn accent_set(dark: bool) -> AccentSet {
    if let Some(raw) = crate::ui::accent::env_accent_rgb() {
        return derive_accent(raw, dark);
    }
    if crate::ui::accent::source() == AccentSource::System {
        let base = match (accent_hint(), dark) {
            (Some(raw), true) => clamp_luminance(raw, 0.55, 0.82),
            (Some(raw), false) => clamp_luminance(raw, 0.22, 0.58),
            (None, true) => FALLBACK_ACCENT_DARK,
            (None, false) => FALLBACK_ACCENT_LIGHT,
        };
        return derive_accent(base, dark);
    }
    // 品牌蓝：accent / accent_fill / 两个实底态都是设计定值（v2 §2.2/§2.3），不读系统、不钳制。
    if dark {
        AccentSet {
            accent: BRAND_ACCENT_DARK,
            fill: BRAND_FILL_DARK,
            fill_hover: BRAND_FILL_HOVER_DARK,
            fill_pressed: BRAND_FILL_PRESSED_DARK,
        }
    } else {
        AccentSet {
            accent: BRAND_ACCENT_LIGHT,
            fill: BRAND_FILL_LIGHT,
            fill_hover: BRAND_FILL_HOVER_LIGHT,
            fill_pressed: BRAND_FILL_PRESSED_LIGHT,
        }
    }
}

/// 粗略感知亮度（0.0–1.0，ITU-R BT.601 系数）。用于 `on_accent` 的选黑/白判据。
#[must_use]
pub fn luminance(color: egui::Color32) -> f32 {
    (0.299 * f32::from(color.r()) + 0.587 * f32::from(color.g()) + 0.114 * f32::from(color.b()))
        / 255.0
}

/// WCAG 2.x 相对亮度（0.0–1.0）。对比度断言用的就是它（v2 §9.4 / 02 v2 §8.3）。
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "WCAG 对比度断言只在单测里用（v2 §9.4）")
)]
#[must_use]
pub fn relative_luminance(color: egui::Color32) -> f32 {
    let channel = |c: u8| -> f32 {
        let c = f32::from(c) / 255.0;
        if c <= 0.039_28 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(color.r()) + 0.7152 * channel(color.g()) + 0.0722 * channel(color.b())
}

/// WCAG 对比度（1.0–21.0）。`a` 与 `b` 顺序无关。
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "WCAG 对比度断言只在单测里用（v2 §9.4）")
)]
#[must_use]
pub fn contrast_ratio(a: egui::Color32, b: egui::Color32) -> f32 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

fn rgb([r, g, b]: [u8; 3]) -> egui::Color32 {
    egui::Color32::from_rgb(r, g, b)
}

/// 带透明度的同色（令牌表里大量「同色不同 alpha」的写法靠它少写一遍 r/g/b）。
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

/// 把颜色亮度钳进 `[lo, hi]`：暗了往白色混，亮了按比例压暗（仅「跟随系统」用）。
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
#[expect(
    clippy::too_many_lines,
    reason = "色板是一张平铺的令牌表：深浅两套字段一一对应，拆开会让「一处加了另一处漏了」更难发现"
)]
#[must_use]
pub fn palette(style: &egui::Style) -> Palette {
    let dark = style.visuals.dark_mode;
    let set = accent_set(dark);
    let accent = rgb(set.accent);
    let accent_fill = rgb(set.fill);
    // 强调底上的字：品牌色两种模式都落白字分支（深色 accent 感知亮度 0.522 < 0.55）。
    let on_accent = if luminance(accent) > 0.55 {
        egui::Color32::from_rgb(0x0A, 0x0A, 0x0A)
    } else {
        egui::Color32::WHITE
    };
    // 派生：accent_soft = accent @ α41(深)/α26(浅)；focus_ring = accent @ α140/α115。
    let accent_soft = with_alpha(accent, if dark { 41 } else { 26 });
    let focus_ring = with_alpha(accent, if dark { 140 } else { 115 });
    // v5 玻璃：强调渐变终点由当前强调色向紫偏 55–60%（换系统强调色 / RUST_TUNNEL_ACCENT 时
    // 渐变仍然成套）；光晕 = 实底强调色带透明度。
    let accent_to = rgb(mix(
        set.accent,
        if dark {
            [0xA7, 0x8B, 0xFA]
        } else {
            [0x7B, 0x6A, 0xF0]
        },
        if dark { 0.6 } else { 0.55 },
    ));
    let accent_glow = with_alpha(accent_fill, if dark { 110 } else { 70 });
    let soft_alpha: u8 = if dark { 36 } else { 26 };
    if dark {
        let teal = rgb(TEAL_DARK);
        let ok = rgb([0x3D, 0xD6, 0x8C]);
        let warn = rgb([0xF5, 0xB5, 0x44]);
        let err = rgb([0xF7, 0x69, 0x5E]);
        Palette {
            bg: rgb([0x0C, 0x0D, 0x10]),
            nav: rgb([0x10, 0x11, 0x14]),
            card: egui::Color32::from_rgba_unmultiplied(15, 18, 31, 205),
            surface_2: rgb([0x1D, 0x1F, 0x26]),
            sunken: rgb([0x0F, 0x10, 0x14]),
            border: rgb([0x24, 0x26, 0x2E]),
            border_strong: rgb([0x33, 0x36, 0x3F]),
            divider: egui::Color32::from_rgba_unmultiplied(255, 255, 255, 15),
            hover: egui::Color32::from_rgba_unmultiplied(255, 255, 255, 13),
            pressed: egui::Color32::from_rgba_unmultiplied(255, 255, 255, 23),
            selected: accent_soft,
            accent,
            accent_fill,
            accent_fill_hover: rgb(set.fill_hover),
            accent_fill_pressed: rgb(set.fill_pressed),
            accent_soft,
            on_accent,
            text_1: rgb([0xEC, 0xEE, 0xF3]),
            text_2: rgb([0x9A, 0xA0, 0xAE]),
            text_3: rgb([0x7C, 0x84, 0x94]),
            disabled: rgb([0x5A, 0x62, 0x70]),
            ok,
            ok_soft: with_alpha(ok, soft_alpha),
            ok_text: ok,
            warn,
            warn_soft: with_alpha(warn, soft_alpha),
            warn_text: warn,
            err,
            err_soft: with_alpha(err, soft_alpha),
            err_text: err,
            info: accent,
            info_soft: with_alpha(accent, soft_alpha),
            info_text: accent,
            teal,
            teal_soft: with_alpha(teal, soft_alpha),
            focus_ring,
            shadow_base: egui::Color32::from_rgb(0, 0, 0),
            scrim: egui::Color32::from_rgba_unmultiplied(4, 6, 10, 158),
            glass_fill: egui::Color32::from_rgba_unmultiplied(21, 22, 26, 235),
            glass_stroke: egui::Color32::from_rgba_unmultiplied(255, 255, 255, 26),
            glass_highlight: egui::Color32::from_rgba_unmultiplied(255, 255, 255, 36),
            glass_chrome: egui::Color32::from_rgba_unmultiplied(18, 21, 34, 150),
            glass_panel: egui::Color32::from_rgba_unmultiplied(15, 18, 31, 236),
            glass_plate: rgb([0x1B, 0x1F, 0x2C]),
            glass_plate_hover: rgb([0x26, 0x2A, 0x39]),
            glass_plate_line: rgb([0x2F, 0x33, 0x44]),
            glass_chip: rgb([0x2A, 0x2E, 0x44]),
            accent_to,
            accent_glow,
            tooltip_bg: rgb([0x2A, 0x2D, 0x36]),
            tooltip_text: rgb([0xF2, 0xF4, 0xF8]),
            toggle_off: rgb([0x3A, 0x3F, 0x4A]),
            toggle_off_hover: rgb([0x47, 0x4D, 0x5A]),
            scroll_thumb: egui::Color32::from_rgba_unmultiplied(255, 255, 255, 46),
            scroll_thumb_hover: egui::Color32::from_rgba_unmultiplied(255, 255, 255, 82),
            win_close: rgb([0xE5, 0x48, 0x4D]),
            brand_from: accent_fill,
            brand_to: rgb(BRAND_TO),
            dark,
        }
    } else {
        let teal = rgb(TEAL_LIGHT);
        let ok = rgb([0x0B, 0x7A, 0x46]);
        let warn = rgb([0x96, 0x61, 0x0A]);
        let err = rgb([0xC2, 0x33, 0x1F]);
        Palette {
            bg: rgb([0xF4, 0xF5, 0xF7]),
            nav: rgb([0xFB, 0xFB, 0xFC]),
            card: egui::Color32::WHITE,
            surface_2: rgb([0xF1, 0xF2, 0xF5]),
            sunken: rgb([0xF7, 0xF8, 0xFA]),
            border: rgb([0xE4, 0xE6, 0xEB]),
            border_strong: rgb([0xCF, 0xD3, 0xDA]),
            divider: egui::Color32::from_rgba_unmultiplied(15, 23, 42, 18),
            hover: egui::Color32::from_rgba_unmultiplied(15, 23, 42, 11),
            pressed: egui::Color32::from_rgba_unmultiplied(15, 23, 42, 20),
            selected: accent_soft,
            accent,
            accent_fill,
            accent_fill_hover: rgb(set.fill_hover),
            accent_fill_pressed: rgb(set.fill_pressed),
            accent_soft,
            on_accent,
            text_1: rgb([0x0F, 0x11, 0x15]),
            text_2: rgb([0x5B, 0x64, 0x72]),
            text_3: rgb([0x6E, 0x76, 0x84]),
            disabled: rgb([0xA7, 0xAE, 0xBA]),
            ok,
            ok_soft: with_alpha(ok, soft_alpha),
            ok_text: ok,
            warn,
            warn_soft: with_alpha(warn, soft_alpha),
            warn_text: warn,
            err,
            err_soft: with_alpha(err, soft_alpha),
            err_text: err,
            info: accent,
            info_soft: with_alpha(accent, soft_alpha),
            info_text: accent,
            teal,
            teal_soft: with_alpha(teal, soft_alpha),
            focus_ring,
            shadow_base: egui::Color32::from_rgb(0x10, 0x14, 0x20),
            scrim: egui::Color32::from_rgba_unmultiplied(10, 13, 20, 107),
            glass_fill: egui::Color32::from_rgba_unmultiplied(255, 255, 255, 240),
            glass_stroke: egui::Color32::from_rgba_unmultiplied(15, 23, 42, 26),
            glass_highlight: egui::Color32::from_rgba_unmultiplied(255, 255, 255, 230),
            glass_chrome: egui::Color32::from_rgba_unmultiplied(255, 255, 255, 205),
            glass_panel: egui::Color32::from_rgba_unmultiplied(255, 255, 255, 238),
            glass_plate: rgb([0xEE, 0xF0, 0xF7]),
            glass_plate_hover: rgb([0xE5, 0xE8, 0xF3]),
            glass_plate_line: rgb([0xDC, 0xE0, 0xEE]),
            glass_chip: rgb([0xE7, 0xEA, 0xF4]),
            accent_to,
            accent_glow,
            tooltip_bg: rgb([0x1B, 0x1E, 0x26]),
            tooltip_text: egui::Color32::WHITE,
            toggle_off: rgb([0xD5, 0xD9, 0xE0]),
            toggle_off_hover: rgb([0xC4, 0xC9, 0xD2]),
            scroll_thumb: egui::Color32::from_rgba_unmultiplied(15, 23, 42, 46),
            scroll_thumb_hover: egui::Color32::from_rgba_unmultiplied(15, 23, 42, 82),
            win_close: rgb([0xD9, 0x3A, 0x2B]),
            brand_from: accent_fill,
            brand_to: rgb(BRAND_TO),
            dark,
        }
    }
}

// ── 字体辅助（v2 §9.6：把字号魔数收口到这一处） ──────────────────────────────────

/// 页面标题（26 Semibold）。
#[must_use]
pub fn font_display() -> egui::FontId {
    super::icons::heading_font(FONT_DISPLAY)
}

/// Hero 数字（40 Semibold）。
#[must_use]
#[cfg_attr(not(test), expect(dead_code, reason = "v6 F3 状态页不再用 body 字体的大号数字（延迟卡走 heading_font 40）"))]
pub fn font_hero() -> egui::FontId {
    super::icons::heading_font(FONT_HERO)
}

/// 区块标题（18 Semibold）。
#[must_use]
pub fn font_h2() -> egui::FontId {
    super::icons::heading_font(FONT_H2)
}

/// 卡片标题 / 按钮 / 设置行标题（14 Semibold）。
#[must_use]
pub fn font_h3() -> egui::FontId {
    super::icons::heading_font(FONT_H3)
}

/// 正文（14 Regular）。
#[must_use]
pub fn font_body() -> egui::FontId {
    egui::FontId::new(FONT_BODY, egui::FontFamily::Proportional)
}

/// 副标题 / 说明（13 Regular）。
#[must_use]
pub fn font_body_s() -> egui::FontId {
    egui::FontId::new(FONT_BODY_S, egui::FontFamily::Proportional)
}

/// 角标 / 时间戳 / 分组标签（12 Regular）。
#[must_use]
pub fn font_caption() -> egui::FontId {
    egui::FontId::new(FONT_CAPTION, egui::FontFamily::Proportional)
}

/// 控件标签（13.5 Regular）。
#[must_use]
pub fn font_label() -> egui::FontId {
    egui::FontId::new(FONT_LABEL, egui::FontFamily::Proportional)
}

/// 控件标签 · 强调（13.5 Semibold）。
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "强调字重标签留给 3B/3C 的页头动作；本批由控件库预留 API 冒烟单测触达"
    )
)]
#[must_use]
pub fn font_label_strong() -> egui::FontId {
    super::icons::heading_font(FONT_LABEL)
}

/// 数字（13 Monospace）。
#[must_use]
pub fn font_num() -> egui::FontId {
    egui::FontId::new(FONT_NUM, egui::FontFamily::Monospace)
}

/// 小号数字（12 Monospace）。
#[must_use]
pub fn font_num_s() -> egui::FontId {
    egui::FontId::new(FONT_NUM_S, egui::FontFamily::Monospace)
}

// ── 投影三级（v2 §4.4） ─────────────────────────────────────────────────────────

/// 按投影基色造一枚投影：`offset/blur` 固定，透明度由调用方给。
fn shadow_with(p: &Palette, alpha: u8, offset: [i8; 2], blur: u8) -> egui::Shadow {
    egui::Shadow {
        offset,
        blur,
        spread: 0,
        color: with_alpha(p.shadow_base, alpha),
    }
}

/// shadow-1：L1 普通卡（**深色返回全透明**——深色靠底色差，投影只会糊成一圈）。
#[must_use]
pub fn shadow_1(p: &Palette) -> egui::Shadow {
    shadow_with(p, if p.dark { 0 } else { 15 }, [0, 1], 3)
}

/// shadow-2：L2 浮层（胶囊、下拉弹层、面板、Toast、Tooltip）。
#[must_use]
pub fn shadow_2(p: &Palette) -> egui::Shadow {
    shadow_with(p, if p.dark { 87 } else { 26 }, [0, 4], 12)
}

/// shadow-3：L3 对话框（Modal、命令面板、控制中心面板）。
#[must_use]
pub fn shadow_3(p: &Palette) -> egui::Shadow {
    shadow_with(p, if p.dark { 117 } else { 41 }, [0, 12], 28)
}

/// 会话窗口样式：与主窗口同一套令牌（历史入口名保留，语义 = [`fluent_style`]）。
#[must_use]
pub fn session_style(base: &egui::Style) -> egui::Style {
    fluent_style(base)
}

/// 主窗口的全局 `Style`：把 egui 默认皮肤**全量**覆盖成 v2 外观。
///
/// 自绘控件不吃 `visuals.widgets.*`（它们自己用 Painter 画），但 **egui 自己的控件**（TextEdit
/// 光标/选区、ScrollArea 滚动条、CollapsingHeader、以及还没迁移完的页面里的 ComboBox/Slider）
/// 都读这些字段——漏一个就会漏出 egui 默认的灰蓝皮肤（v2 §0 结论 #10）。
#[must_use]
pub fn fluent_style(base: &egui::Style) -> egui::Style {
    let mut style = base.clone();
    let p = palette(&style);
    let visual = &mut style.visuals;

    // —— 面板 / 窗口 / 弹层 ——
    visual.dark_mode = p.dark;
    visual.panel_fill = p.bg;
    visual.faint_bg_color = p.surface_2;
    visual.extreme_bg_color = p.sunken;
    visual.code_bg_color = p.sunken;
    visual.window_fill = p.card;
    visual.window_stroke = egui::Stroke::new(1.0_f32, p.border);
    visual.window_corner_radius = egui::CornerRadius::same(R_LG);
    visual.menu_corner_radius = egui::CornerRadius::same(R_XS);
    visual.window_shadow = shadow_3(&p);
    visual.popup_shadow = shadow_2(&p);
    visual.hyperlink_color = p.accent;
    visual.warn_fg_color = p.warn;
    visual.error_fg_color = p.err;
    visual.window_highlight_topmost = false;
    visual.striped = false;
    // 选区与光标：输入框里的文字选中是「染底 + 强调色光标」（v2 §6.3）。
    visual.selection.bg_fill = p.accent_soft;
    visual.selection.stroke = egui::Stroke::new(1.0_f32, p.accent);
    visual.text_cursor.stroke = egui::Stroke::new(2.0_f32, p.accent);
    visual.text_cursor.preview = false;

    // —— 5 个交互态（noninteractive / inactive / hovered / active / open）——
    // 自绘控件不读它们；这些值是给 egui 自带控件与还没迁移完的页面兜底的：全部用 v2 的
    // 中性面与发丝边，不出现 egui 默认的蓝灰。
    let radius = egui::CornerRadius::same(R_SM);
    let widgets = &mut visual.widgets;
    widgets.noninteractive = egui::style::WidgetVisuals {
        bg_fill: p.card,
        weak_bg_fill: p.card,
        bg_stroke: egui::Stroke::new(1.0_f32, p.border),
        corner_radius: radius,
        fg_stroke: egui::Stroke::new(1.0_f32, p.text_1),
        expansion: 0.0,
    };
    widgets.inactive = egui::style::WidgetVisuals {
        // 滚动条手柄（floating、`foreground_color=false`）读的正是 `widgets.inactive.bg_fill`：
        // 用 scroll_thumb 而不是 surface_2，才能做出 v2 §6.16 的 6px 圆角悬浮条。
        bg_fill: p.scroll_thumb,
        weak_bg_fill: p.surface_2,
        bg_stroke: egui::Stroke::new(1.0_f32, p.border_strong),
        corner_radius: radius,
        fg_stroke: egui::Stroke::new(1.0_f32, p.text_1),
        expansion: 0.0,
    };
    widgets.hovered = egui::style::WidgetVisuals {
        bg_fill: p.scroll_thumb_hover,
        weak_bg_fill: p.surface_2,
        bg_stroke: egui::Stroke::new(1.0_f32, p.border_strong),
        corner_radius: radius,
        fg_stroke: egui::Stroke::new(1.0_f32, p.text_1),
        expansion: 0.0,
    };
    widgets.active = egui::style::WidgetVisuals {
        bg_fill: p.scroll_thumb_hover,
        weak_bg_fill: p.selected,
        bg_stroke: egui::Stroke::new(1.0_f32, p.accent),
        corner_radius: radius,
        fg_stroke: egui::Stroke::new(1.0_f32, p.text_1),
        expansion: 0.0,
    };
    widgets.open = egui::style::WidgetVisuals {
        bg_fill: p.surface_2,
        weak_bg_fill: p.surface_2,
        bg_stroke: egui::Stroke::new(1.0_f32, p.border_strong),
        corner_radius: radius,
        fg_stroke: egui::Stroke::new(1.0_f32, p.text_1),
        expansion: 0.0,
    };

    // —— 间距与滚动条（v2 §4.2 / §6.16） ——
    let spacing = &mut style.spacing;
    spacing.item_spacing = egui::vec2(8.0, 8.0);
    spacing.button_padding = egui::vec2(14.0, 8.0);
    spacing.interact_size = egui::vec2(32.0, 34.0);
    spacing.window_margin = egui::Margin::symmetric(16, 16);
    spacing.menu_margin = egui::Margin::symmetric(6, 6);
    spacing.combo_width = 200.0;
    spacing.tooltip_width = 280.0;
    spacing.indent = 16.0;
    spacing.scroll = scroll_style();

    // —— 交互（Tooltip 延迟 400ms，v2 §6.14） ——
    style.interaction.tooltip_delay = 0.4;

    // —— 字阶：egui 自带文本（Label/Button/TextEdit）落到 v2 的 14/13.5/12 ——
    let proportional = egui::FontFamily::Proportional;
    style
        .text_styles
        .insert(egui::TextStyle::Heading, font_h2());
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
        egui::FontId::new(12.0, proportional),
    );
    style.text_styles.insert(
        egui::TextStyle::Monospace,
        egui::FontId::new(FONT_NUM, egui::FontFamily::Monospace),
    );
    style.animation_time = 0.12;

    style
}

/// 自绘滚动条（v2 §6.16）：6px 圆角（hover/拖动 8）、悬浮覆盖、恒显（不做「滚动才显示」）、
/// 不画轨道、离容器内缘 4px（不压卡片 1px border 与 r8–r16 圆角）。
///
/// egui 的悬浮分支用 `floating_width..=bar_width` 做 hover 插值，并且**在悬浮模式下也会
/// 使用 `bar_outer_margin`**（`cross.max = outer_rect.max - outer_margin`）：因此把它设为
/// [`SCROLL_BAR_INSET`] 就能让条离开容器边 4px，同时不占内容宽（`floating_allocated_width=0`）。
/// 页级滚动想借道容器右侧留白时，[`super::widgets::scroll_area`] 会在局部把该值改为负值。
#[must_use]
pub fn scroll_style() -> egui::style::ScrollStyle {
    let mut scroll = egui::style::ScrollStyle::floating();
    scroll.floating_width = SCROLL_BAR_W;
    scroll.bar_width = 12.0;
    scroll.floating_allocated_width = 0.0;
    scroll.bar_inner_margin = 0.0;
    scroll.bar_outer_margin = SCROLL_BAR_INSET;
    scroll.handle_min_length = 32.0;
    // 轨道从不绘制（三个 opacity 全 0）；手柄恒显（三个 opacity 全 1）。
    scroll.dormant_background_opacity = 0.0;
    scroll.active_background_opacity = 0.0;
    scroll.interact_background_opacity = 0.0;
    scroll.dormant_handle_opacity = 1.0;
    scroll.active_handle_opacity = 1.0;
    scroll.interact_handle_opacity = 1.0;
    // 手柄颜色取 `widgets.*.bg_fill`（scroll_thumb / scroll_thumb_hover，见 `fluent_style`）。
    scroll.foreground_color = false;
    scroll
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

// ── 卡片三级（v2 §4.3） ────────────────────────────────────────────────────────

/// L1 普通卡：`card` + 1px `border` + r16 + padding 20 +（浅色 shadow_1 / 深色无）。
pub fn card_frame(style: &egui::Style) -> egui::Frame {
    let p = palette(style);
    // v6 F3 卡片工作台：r26 玻璃面板（glass_panel + 1px glass_stroke + shadow_2）。
    egui::Frame::new()
        .fill(p.glass_panel)
        .stroke(egui::Stroke::new(1.0_f32, p.glass_stroke))
        .corner_radius(egui::CornerRadius::same(26))
        .inner_margin(egui::Margin::symmetric(20, 20))
        .shadow(shadow_2(&p))
}

/// 设置分组卡 / 列表容器卡：与 [`card_frame`] 同底同边同圆角，但**内边距为 0**——行自带 20 的
/// 左右内边距，行间分隔线才能从卡片左缘画到右缘（v2 §4.5 的例外条款）。
pub fn group_frame(style: &egui::Style) -> egui::Frame {
    let p = palette(style);
    egui::Frame::new()
        .fill(p.glass_panel)
        .stroke(egui::Stroke::new(1.0_f32, p.glass_stroke))
        .corner_radius(egui::CornerRadius::same(26))
        .inner_margin(egui::Margin::symmetric(0, 0))
        .shadow(shadow_2(&p))
}

/// 页面主体：纸面底色 + v2 统一内边距（左右 32 / 上 28 / 下 32）。
///
/// 四角直角：纸面与标题栏/侧栏之间只用 1px 发丝线分开，不做左上切角——浅色下那一道
/// r16 圆弧会在菜单右上像「缺了一块」，和发丝线的直角 L 形也对不上。
pub fn page_frame(_style: &egui::Style) -> egui::Frame {
    // v6 F3：主窗口纸面让位给极光背景（update 里整窗绘制 `paint_main_backdrop`），
    // CentralPanel 自身不再填色，内容区偏移由 `main.rs` 的 `new_child` 按
    // CONTENT_LEFT / CONTENT_TOP_GAP 等常量算（i8 的 Margin 装不下 240）。
    egui::Frame::new()
}

/// L2 浮层 · 页面工具条 / 会话重连浮条：`glass_fill` + `glass_stroke` + shadow_2。
pub fn toolbar_frame(style: &egui::Style) -> egui::Frame {
    let p = palette(style);
    egui::Frame::new()
        .fill(p.glass_fill)
        .stroke(egui::Stroke::new(1.0_f32, p.glass_stroke))
        .corner_radius(egui::CornerRadius::same(24))
        .inner_margin(egui::Margin::symmetric(10, 10))
        .shadow(shadow_2(&p))
}

/// L2 浮层 · 会话窗口 v5 玻璃面板：r24 / padding 18 / `glass_panel`（α236 深、238 浅）/
/// 1px `glass_stroke` / shadow_3。面板下压着远端画面或等待场景，所以用高不透明度玻璃底
/// （egui 无法对「本窗口内已画的内容」做背景模糊，只有窗口背后的桌面由系统模糊）。
pub fn panel_frame(style: &egui::Style) -> egui::Frame {
    let p = palette(style);
    egui::Frame::new()
        .fill(p.glass_panel)
        .stroke(egui::Stroke::new(1.0_f32, p.glass_stroke))
        .corner_radius(egui::CornerRadius::same(R_2XL))
        .inner_margin(egui::Margin::symmetric(18, 18))
        .shadow(shadow_3(&p))
}

/// 会话窗口 v5 顶栏底板：**全透明**、零内边距。
///
/// 顶条本身不画像素（α=0）——透明交换链下透出系统模糊背景（Windows DWM Acrylic /
/// macOS NSVisualEffectView，见 `crate::backdrop`）；左右两枚玻璃胶囊由
/// `session_window::top_bar` 自己用 [`paint_glass_capsule`] 画。
pub fn tab_strip_frame(_style: &egui::Style) -> egui::Frame {
    egui::Frame::new()
}

/// 会话窗口 v5 玻璃胶囊的统一画法（顶栏左右胶囊 / 统计角标共用）。
///
/// 顺序：shadow_3 投影 → 半透明填充 `fill` → 1px `glass_stroke` 内描边 → 顶缘内缩
/// `radius + 6` 的 1px `glass_highlight` 高光（玻璃反光）。`fill` 传 `glass_chrome` 时
/// 透出系统模糊背景；撑在远端画面上时传 `glass_panel` 这类高不透明度填充。
pub fn paint_glass_capsule(
    painter: &egui::Painter,
    rect: egui::Rect,
    radius: u8,
    fill: egui::Color32,
    p: &Palette,
) {
    let r = egui::CornerRadius::same(radius);
    painter.add(egui::Shape::Rect(shadow_3(p).as_shape(rect, r)));
    painter.rect_filled(rect, r, fill);
    painter.rect_stroke(
        rect,
        r,
        egui::Stroke::new(1.0_f32, p.glass_stroke),
        egui::StrokeKind::Inside,
    );
    let inset = f32::from(radius) + 6.0;
    if rect.width() > inset * 2.0 {
        painter.hline(
            egui::Rangef::new(rect.left() + inset, rect.right() - inset),
            rect.top() + 1.5,
            egui::Stroke::new(1.0_f32, glass_rim(p)),
        );
    }
}

/// 会话窗口 v5 顶栏的「极光」玻璃底（`backdrop::real_alpha() == false` 时由 `top_bar` 画）。
///
/// 透明交换链不可用时（Glow 渲染器，或显式选了非 DX12 后端的 wgpu，见 `crate::backdrop`），
/// 顶栏用深蓝→靛紫→青的横向五段渐变模拟「透出模糊桌面」的观感，与方案 A 的效果图一致；
/// 可用时（macOS 的 NSVisualEffectView、Windows wgpu DX12 的 DWM Acrylic）顶条保持全透明、
/// **不画**它，让系统模糊直接透出来。
pub fn paint_glass_backdrop(painter: &egui::Painter, rect: egui::Rect, p: &Palette) {
    let stops: [(f32, egui::Color32); 5] = if p.dark {
        [
            (0.00, rgb([0x0A, 0x10, 0x2A])),
            (0.26, rgb([0x1A, 0x1E, 0x50])),
            (0.55, rgb([0x25, 0x1D, 0x4E])),
            (0.80, rgb([0x12, 0x36, 0x52])),
            (1.00, rgb([0x0B, 0x12, 0x22])),
        ]
    } else {
        [
            (0.00, rgb([0xDD, 0xE4, 0xFF])),
            (0.30, rgb([0xE6, 0xE0, 0xFF])),
            (0.62, rgb([0xDC, 0xEE, 0xFA])),
            (0.84, rgb([0xE4, 0xEF, 0xF2])),
            (1.00, rgb([0xEA, 0xEC, 0xF8])),
        ]
    };
    paint_horizontal_stops(painter, rect, &stops);
}

/// 横向多段线性渐变（整矩形铺满）：按 `stops`（位置 0..1 升序 + 颜色）抽样成 48 条竖条，
/// 每条用 `Mesh` 逐顶点着色（epaint 0.31 没有线性渐变填充）。
#[expect(
    clippy::cast_precision_loss,
    reason = "竖条下标是最多 48 的小整数，转 f32 采样渐变精度足够"
)]
fn paint_horizontal_stops(
    painter: &egui::Painter,
    rect: egui::Rect,
    stops: &[(f32, egui::Color32)],
) {
    if rect.width() <= 0.0 || rect.height() <= 0.0 || stops.is_empty() {
        return;
    }
    let sample = |t: f32| -> egui::Color32 {
        let t = t.clamp(0.0, 1.0);
        let mut prev = stops[0];
        for &(pos, color) in stops {
            if t <= pos {
                let span = (pos - prev.0).max(f32::EPSILON);
                return lerp_color(prev.1, color, (t - prev.0) / span);
            }
            prev = (pos, color);
        }
        stops[stops.len() - 1].1
    };
    let steps = 48_usize;
    let mut mesh = egui::epaint::Mesh::default();
    for i in 0..steps {
        let t0 = i as f32 / steps as f32;
        let t1 = (i + 1) as f32 / steps as f32;
        let x0 = rect.left() + rect.width() * t0;
        let x1 = rect.left() + rect.width() * t1;
        let c0 = sample(t0);
        let c1 = sample(t1);
        let Ok(base) = u32::try_from(mesh.vertices.len()) else {
            break;
        };
        for (pos, color) in [
            (egui::pos2(x0, rect.top()), c0),
            (egui::pos2(x1, rect.top()), c1),
            (egui::pos2(x1, rect.bottom()), c1),
            (egui::pos2(x0, rect.bottom()), c0),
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
    if !mesh.vertices.is_empty() {
        painter.add(egui::Shape::mesh(mesh));
    }
}

/// 玻璃顶缘内高光（r16 胶囊 / 选中票券描边 / 激活标签顶线）：**定值色**（深色冷灰蓝、
/// 浅色纯白）。不用半透明白：egui 0.31 的线性预乘会把低 alpha 白放大成耀眼的亮线。
pub fn glass_rim(p: &Palette) -> egui::Color32 {
    if p.dark {
        egui::Color32::from_rgb(0x45, 0x4A, 0x62)
    } else {
        egui::Color32::WHITE
    }
}

/// 主窗口 v6（F3 卡片工作台）的极光背景：铺满整窗的网格渐变 + 三团光晕。
///
/// 深色：深蓝底 `#0A0D18 → #070A14` + 左上靛蓝、右上紫、下中青三团柔光；
/// 浅色：淡蓝紫底 `#EEF1FA → #E8ECF6` + 蓝/紫/青三团柔光（与方案稿一致）。
/// 用 28×18 网格 mesh 逐顶点着色（epaint 无径向渐变，网格插值最平滑）。
#[expect(
    clippy::type_complexity,
    reason = "(基色起止 + 三团光晕(u,v)/颜色/强度) 的元组表就地可读，抽 type 反而要多跳一次"
)]
#[expect(
    clippy::many_single_char_names,
    reason = "网格采样的 u/v 坐标与 i/j 下标是数学惯例，改成 col/row 反而读不出公式"
)]
#[expect(
    clippy::cast_precision_loss,
    reason = "网格下标最多 29×19，转 f32 采样精度足够"
)]
#[expect(
    clippy::cast_possible_truncation,
    reason = "网格边长固定 28×18，转 u32 不会截断"
)]
pub fn paint_main_backdrop(painter: &egui::Painter, rect: egui::Rect, p: &Palette) {
    const COLS: usize = 28;
    const ROWS: usize = 18;
    if rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }
    let (base0, base1, blobs): ([u8; 3], [u8; 3], [([f32; 2], [u8; 3], f32); 3]) = if p.dark {
        (
            [0x0A, 0x0D, 0x18],
            [0x07, 0x0A, 0x14],
            [
                ([0.10, 0.02], [0x3D, 0x5C, 0xE6], 0.52),
                ([0.90, 0.08], [0x8B, 0x5C, 0xF6], 0.40),
                ([0.62, 1.02], [0x0E, 0x74, 0x90], 0.36),
            ],
        )
    } else {
        (
            [0xEE, 0xF1, 0xFA],
            [0xE8, 0xEC, 0xF6],
            [
                ([0.10, -0.02], [0xB9, 0xC6, 0xFF], 0.75),
                ([0.90, 0.06], [0xE6, 0xD5, 0xFF], 0.75),
                ([0.58, 1.02], [0xC9, 0xF0, 0xF5], 0.70),
            ],
        )
    };
    let sample = |u: f32, v: f32| -> egui::Color32 {
        let mut c = mix(base0, base1, (u * 0.35 + v * 0.65).clamp(0.0, 1.0));
        for ([cu, cv], color, strength) in blobs {
            let dx = (u - cu) * 1.25;
            let dy = (v - cv) * 0.9;
            let w = (-(dx * dx + dy * dy) / 0.16).exp() * strength;
            c = mix(c, color, w.min(0.92));
        }
        rgb(c)
    };
    let mut mesh = egui::epaint::Mesh::default();
    for j in 0..=ROWS {
        for i in 0..=COLS {
            let u = i as f32 / COLS as f32;
            let v = j as f32 / ROWS as f32;
            mesh.vertices.push(egui::epaint::Vertex {
                pos: egui::pos2(rect.left() + rect.width() * u, rect.top() + rect.height() * v),
                uv: egui::epaint::WHITE_UV,
                color: sample(u, v),
            });
        }
    }
    let stride = (COLS + 1) as u32;
    for j in 0..ROWS as u32 {
        for i in 0..COLS as u32 {
            let a = j * stride + i;
            let b = a + 1;
            let c = a + stride;
            let d = c + 1;
            mesh.add_triangle(a, b, c);
            mesh.add_triangle(b, d, c);
        }
    }
    painter.add(egui::Shape::mesh(mesh));
}

/// 渐变图标砖（活动栏选中项 / 快捷入口）：`accent_shadow` 光晕 + 靛→紫 `brand_fill` +
/// 1px 玻璃高光描边（不画图标，调用方自己居中画）。
pub fn paint_accent_tile(painter: &egui::Painter, rect: egui::Rect, radius: u8, p: &Palette) {
    let corner = egui::CornerRadius::same(radius);
    painter.add(egui::Shape::Rect(accent_shadow(p).as_shape(rect, corner)));
    brand_fill(painter, rect, f32::from(radius), p.accent_fill, p.accent_to, None);
    painter.rect_stroke(
        rect,
        corner,
        egui::Stroke::new(1.0_f32, glass_rim(p)),
        egui::StrokeKind::Inside,
    );
}

/// 强调光晕投影（激活菜单钮 / 选中票券）：`accent_glow` 色、向下 4、模糊 14。
pub fn accent_shadow(p: &Palette) -> egui::Shadow {
    if p.dark {
        // 深色：紧贴四周的霓虹光晕（选中即发光）。
        egui::Shadow {
            offset: [0, 4],
            blur: 14,
            spread: 0,
            color: p.accent_glow,
        }
    } else {
        // 浅色：白底上饱和蓝「四周光晕」读起来像一圈脏蓝晕染（尤其卡片下方渗到下一张卡），
        // 按方案 A 稿的浅色口径（`0 10px 24px rgba(90,107,242,.32)`）改成**向下投影**：
        // 下移 8、扩散更大、颜色更淡。
        egui::Shadow {
            offset: [0, 8],
            blur: 22,
            spread: 0,
            color: with_alpha(p.accent_fill, 44),
        }
    }
}

/// 统计 · 详细档容器（会话窗口 v5 玻璃卡）：`glass_panel` + 1px `glass_stroke` + r16 +
/// padding 12/10 + shadow_2。简洁档（单行胶囊）不走 Frame，由 `session_window` 用
/// [`paint_glass_capsule`] 自绘（含延迟迷你折线）。
pub fn stats_frame(style: &egui::Style) -> egui::Frame {
    let p = palette(style);
    egui::Frame::new()
        .fill(p.glass_panel)
        .stroke(egui::Stroke::new(1.0_f32, p.glass_stroke))
        .corner_radius(egui::CornerRadius::same(R_LG))
        .inner_margin(egui::Margin::symmetric(12, 10))
        .shadow(shadow_2(&p))
}

/// 画面容器：纸面底色，无描边（不抢视频画面的注意力）。
pub fn scene_frame(style: &egui::Style) -> egui::Frame {
    egui::Frame::new().fill(palette(style).bg)
}

/// 品牌渐变填充（横向 `from` → `to`，带圆角轮廓）。
///
/// **只允许两处**：app mark（标题栏/托盘）与空状态插画底（v2 §2.5）。epaint 0.31 没有线性渐变，
/// 这里用 `Mesh` 逐顶点着色：把圆角矩形按 x 切成 24 条竖条，每条按圆角半径算上下边。
/// `clip` 给定时只画落在裁剪矩形内的部分（避免渐变溢出小方块）。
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
    clip: Option<egui::Rect>,
) {
    if rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }
    let r = radius
        .max(0.0)
        .min(rect.height() / 2.0)
        .min(rect.width() / 2.0);
    let steps = 24_usize;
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
        if let Some(clip) = clip {
            if x1 < clip.left() || x0 > clip.right() {
                continue;
            }
        }
        let (top0, bottom0) = edge(x0);
        let (top1, bottom1) = edge(x1);
        let c0 = lerp_rgba(from, to, t0);
        let c1 = lerp_rgba(from, to, t1);
        let Ok(base) = u32::try_from(mesh.vertices.len()) else {
            break;
        };
        let clamp_y = |y: f32| match clip {
            Some(clip) => y.clamp(clip.top(), clip.bottom()),
            None => y,
        };
        for (pos, color) in [
            (egui::pos2(x0, clamp_y(top0)), c0),
            (egui::pos2(x1, clamp_y(top1)), c1),
            (egui::pos2(x1, clamp_y(bottom1)), c1),
            (egui::pos2(x0, clamp_y(bottom0)), c0),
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
    if !mesh.vertices.is_empty() {
        painter.add(egui::Shape::mesh(mesh));
    }
}

/// 两色之间线性插值（`t` 越界会被夹到 0..=1）。
/// 不透明两色线性混合：`from` 占 `1 - t`、`to` 占 `t`（RGB 通道，alpha 恒 255）。
///
/// 透明叠加在 egui 0.31 的线性预乘下会被放大（α0.4 的亮蓝几乎渲染成实心），需要
/// 「叠在深色面板上」的观感时，直接用本函数把底色调进去得到预混不透明色。
#[must_use]
pub fn mix_color(from: egui::Color32, to: egui::Color32, t: f32) -> egui::Color32 {
    rgb(mix(
        [from.r(), from.g(), from.b()],
        [to.r(), to.g(), to.b()],
        t,
    ))
}

/// 把颜色朝白色提亮 `t`（0..1，保持原 alpha）：选中票券的勾选圆底用（比卡片渐变亮一档，
/// 白勾才读得清）。
#[must_use]
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "颜色通道是 0..=255 的定点数，四舍五入后落在 u8 范围内"
)]
pub fn lerp_toward_white(color: egui::Color32, t: f32) -> egui::Color32 {
    let c = color.to_srgba_unmultiplied();
    let t = t.clamp(0.0, 1.0);
    let ch = |x: u8| -> u8 { (f32::from(x) + (255.0 - f32::from(x)) * t).round() as u8 };
    egui::Color32::from_rgba_unmultiplied(ch(c[0]), ch(c[1]), ch(c[2]), c[3])
}

/// 带透明度的两端插值（`brand_fill` 渐变用）：按**非预乘** sRGBA 插值后再重新预乘。
///
/// 不能复用 [`lerp_color`]（它只插 RGB、丢掉 alpha）也不好在预乘色上直接插值（中段会偏暗）；
/// 深色选中票券的半透明品牌渐变靠它保住两头各自的 alpha。
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "颜色通道是 0..=255 的定点数，四舍五入后落在 u8 范围内"
)]
fn lerp_rgba(from: egui::Color32, to: egui::Color32, t: f32) -> egui::Color32 {
    let a = from.to_srgba_unmultiplied();
    let b = to.to_srgba_unmultiplied();
    let t = t.clamp(0.0, 1.0);
    let ch = |x: u8, y: u8| -> u8 {
        (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8
    };
    egui::Color32::from_rgba_unmultiplied(
        ch(a[0], b[0]),
        ch(a[1], b[1]),
        ch(a[2], b[2]),
        ch(a[3], b[3]),
    )
}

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
    //! 对比度一律走 WCAG 相对亮度（v2 §9.4 / 02 v2 §8.3 的数值口径）。

    use super::{
        contrast_ratio, fluent_style, palette, relative_luminance, session_style, shadow_1,
        stats_frame, FONT_BODY, FONT_BODY_S, FONT_CAPTION, FONT_DISPLAY, FONT_H2, FONT_H3,
        FONT_HERO, FONT_LABEL, FONT_NUM, FONT_NUM_S,
    };
    use crate::prefs::AccentSource;
    use egui::Style;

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

    /// 正文 / 次要 / 辅助三档字色都要在卡片上读得清（v2 §8.3 的数值断言）。
    ///
    /// 浅色 `text_3` 只允许落在 `card` 上（bg 上 4.20 < 4.5）——这条断言就是「浅色侧栏分组
    /// 标签改用 text_2」的依据。
    #[test]
    fn dark_and_light_palettes_differ_with_contrast() {
        let dark = palette(&style(true));
        let light = palette(&style(false));
        assert_ne!(dark.bg, light.bg);
        assert_ne!(dark.text_1, light.text_1);
        assert_ne!(dark.accent, light.accent);

        // 正文与底色必须保持足够对比（深色亮字、浅色暗字）。
        assert!(contrast_ratio(dark.text_1, dark.bg) >= 7.0);
        assert!(contrast_ratio(light.text_1, light.bg) >= 7.0);
        // 次要正文在卡片上。
        assert!(
            contrast_ratio(dark.text_2, dark.card) >= 4.5,
            "深色 text_2 on card"
        );
        assert!(
            contrast_ratio(light.text_2, light.card) >= 4.5,
            "浅色 text_2 on card"
        );
        // 辅助色（12px 允许用）在卡片上达标。
        assert!(
            contrast_ratio(dark.text_3, dark.card) >= 4.5,
            "深色 text_3 on card"
        );
        assert!(
            contrast_ratio(light.text_3, light.card) >= 4.5,
            "浅色 text_3 on card"
        );
        // 浅色 text_3 不能落在 bg 上（4.2:1）——这条锁死「浅色侧栏分组标签用 text_2」。
        assert!(
            contrast_ratio(light.text_3, light.bg) < 4.5,
            "浅色 text_3 上 bg 本就不达标；若达标了应同步放宽无障碍规则"
        );
    }

    /// 强调色成套关系：`on_accent` 落在 `accent_fill` 上、`accent` 落在卡片与 `surface_2` 上都要达标。
    #[test]
    fn accent_and_on_accent_keep_contrast() {
        for dark in [true, false] {
            let p = palette(&style(dark));
            assert!(
                contrast_ratio(p.on_accent, p.accent_fill) >= 4.5,
                "dark={dark} on_accent on accent_fill"
            );
            assert!(
                contrast_ratio(p.accent, p.card) >= 4.5,
                "dark={dark} accent on card"
            );
            // 侧栏选中项的图标是 accent 落在 surface_2 上。
            assert!(
                contrast_ratio(p.accent, p.surface_2) >= 4.5,
                "dark={dark} accent on surface_2"
            );
        }
    }

    /// 中性面必须成单调阶梯：深色 `bg < card < surface_2`；浅色 `bg < card` 且各面互不相同。
    #[test]
    fn elevation_ramp_is_monotonic() {
        let dark = palette(&style(true));
        assert!(
            relative_luminance(dark.bg) < relative_luminance(dark.card),
            "深色：纸面必须比卡片暗"
        );
        assert!(
            relative_luminance(dark.card) < relative_luminance(dark.surface_2),
            "深色：卡片必须比二级面暗"
        );
        let light = palette(&style(false));
        assert!(
            relative_luminance(light.bg) < relative_luminance(light.card),
            "浅色：纸面必须比卡片暗"
        );
        assert_ne!(light.card, light.surface_2);
        assert_ne!(light.sunken, light.card, "凹槽不能与卡片同色");
        // 深色卡片零阴影：L1 投影在深色是全透明的（只靠底色差 + 发丝线做层次）。
        assert_eq!(shadow_1(&dark).color.a(), 0, "深色 L1 卡片不得有投影");
        assert!(shadow_1(&light).color.a() > 0, "浅色 L1 卡片用 shadow-1");
    }

    #[test]
    fn session_text_styles_define_heading_and_body() {
        let style = fluent_style(&Style::default());
        let heading = style
            .text_styles
            .get(&egui::TextStyle::Heading)
            .expect("缺少 Heading 字号");
        let body = style
            .text_styles
            .get(&egui::TextStyle::Body)
            .expect("缺少 Body 字号");
        assert!(heading.size > body.size);
        assert_eq!(body.family, egui::FontFamily::Proportional);
    }

    /// 统计详细档容器（v5）：玻璃卡 = 高不透明 `glass_panel` + 1px 玻璃边 + r16 + 轻投影。
    #[test]
    fn stats_frame_is_glass_card_with_soft_shadow() {
        for dark in [true, false] {
            let base = style(dark);
            let stats = stats_frame(&base);
            assert_eq!(
                stats.fill.a(),
                if dark { 236 } else { 238 },
                "详细统计卡底色 alpha 由 glass_panel 给定（dark={dark}）"
            );
            assert!(stats.fill.a() >= 230, "详细统计要读得清，不能太透（dark={dark}）");
            assert_eq!(stats.corner_radius, egui::CornerRadius::same(16));
            assert!(stats.shadow.color.a() > 0, "玻璃卡带轻投影（dark={dark}）");
        }
    }

    /// 会话窗口 v5 玻璃令牌：胶囊比面板更透（要透出系统模糊背景），选中块 / 描边都是浅叠加。
    #[test]
    fn glass_chrome_is_more_translucent_than_panel() {
        for dark in [true, false] {
            let p = palette(&style(dark));
            assert!(
                p.glass_chrome.a() < p.glass_panel.a(),
                "顶栏胶囊必须比面板更透（dark={dark}）"
            );
            assert!(
                p.glass_chrome.a() >= 130,
                "胶囊太透会读不清字（dark={dark}）"
            );
            assert_eq!(p.glass_plate.a(), 255, "面板内默认块必须是定值不透明色");
            assert_ne!(p.glass_plate_hover, p.glass_plate);
            assert_eq!(p.glass_chip.a(), 255, "胶囊内激活标签必须是定值不透明色");
            assert_ne!(p.glass_plate_line, p.glass_plate);
            assert_ne!(p.accent_to, p.accent, "强调渐变终点必须与强调色有区分");
            assert!(p.accent_glow.a() >= 60, "光晕要看得出来");
        }
    }

    /// 品牌强调色是**设计定值**：浅 `#3355E8` / 深 `#6180FF`，实底深 `#3D5CE6`、浅 = 强调色。
    #[test]
    fn brand_accent_is_fixed_and_meets_contrast() {
        // `RUST_TUNNEL_ACCENT` 是截图评审用的显式覆盖：设了它就不该断言品牌常量。
        if crate::ui::accent::env_accent_rgb().is_some() {
            return;
        }
        assert_eq!(
            crate::ui::accent::source(),
            AccentSource::Brand,
            "默认强调色来源必须是品牌蓝"
        );
        let light = palette(&style(false));
        let dark = palette(&style(true));
        assert_eq!(light.accent, egui::Color32::from_rgb(0x33, 0x55, 0xE8));
        assert_eq!(dark.accent, egui::Color32::from_rgb(0x61, 0x80, 0xFF));
        assert_eq!(dark.accent_fill, egui::Color32::from_rgb(0x3D, 0x5C, 0xE6));
        assert_eq!(light.accent_fill, light.accent, "浅色实底 = 强调色");
        assert_eq!(light.on_accent, egui::Color32::WHITE);
        assert_eq!(dark.on_accent, egui::Color32::WHITE);
        // 渐变起点必须等于 accent_fill：两者各写一份迟早漂移。
        assert_eq!(light.brand_from, light.accent_fill);
        assert_eq!(dark.brand_from, dark.accent_fill);
        assert_eq!(light.brand_to, egui::Color32::from_rgb(0x5B, 0x9B, 0xFF));
        // 实底两个态必须来自同一色系（不能跳色）。
        assert_ne!(light.accent_fill_hover, light.accent_fill);
        assert_ne!(light.accent_fill_pressed, light.accent_fill_hover);
        assert_ne!(dark.accent_fill_hover, dark.accent_fill);
        assert_ne!(dark.accent_fill_pressed, dark.accent_fill_hover);
    }

    /// 新令牌的透明度与分层是设计约束，不是随手值。
    #[test]
    fn new_tokens_are_opaque_or_semi_as_designed() {
        for dark in [true, false] {
            let p = palette(&style(dark));
            assert!(
                p.accent_soft.a() <= 45,
                "选中/染底必须是浅染（dark={dark}）"
            );
            assert!(p.hover.a() <= 20, "hover 叠加不得过重（dark={dark}）");
            assert!(p.pressed.a() > p.hover.a(), "按下必须比悬停重");
            assert!(
                p.glass_fill.a() >= 230,
                "玻璃填充太透会读不清（dark={dark}）"
            );
            assert!(p.scrim.a() >= 100, "Modal 遮罩不够暗（dark={dark}）");
            assert!(p.focus_ring.a() >= 100, "焦点环要看得出来（dark={dark}）");
            assert_ne!(p.sunken, p.card, "凹槽必须与卡片分层");
            assert_ne!(p.nav, p.bg, "chrome 必须与纸面分层");
            assert_ne!(
                p.teal, p.accent,
                "teal 只表达直连/服务接管，不能与强调色撞色"
            );
            assert_ne!(p.toggle_off, p.accent, "开关关闭轨不得用强调色");
            assert_ne!(p.toggle_off_hover, p.toggle_off, "悬停轨道要能看出变化");
            assert_ne!(
                p.win_close, p.err,
                "关闭按钮的红与错误色分开（只有它能用红底）"
            );
            assert!(p.teal_soft.a() <= 45, "teal 染底必须是浅染（dark={dark}）");
        }
        assert_eq!(shadow_1(&palette(&style(true))).color.a(), 0);
        assert!(shadow_1(&palette(&style(false))).color.a() > 0);
    }

    /// 字阶必须有序，且**最小字号 ≥ 12**（v2 §3 的硬规则）。
    #[test]
    fn typography_scale_is_ordered() {
        // `black_box`：这些是常量，直接断言常量会被 `assertions_on_constants` 判为恒真。
        let bb = std::hint::black_box;
        let (hero, display, h2, h3, body, body_s, caption, label, num, num_s) = (
            bb(FONT_HERO),
            bb(FONT_DISPLAY),
            bb(FONT_H2),
            bb(FONT_H3),
            bb(FONT_BODY),
            bb(FONT_BODY_S),
            bb(FONT_CAPTION),
            bb(FONT_LABEL),
            bb(FONT_NUM),
            bb(FONT_NUM_S),
        );
        assert!(display > h2);
        assert!(h2 > h3);
        assert!(h3 >= body);
        assert!(body >= body_s);
        assert!(body_s > caption);
        // 只有 7 个字号档：40 / 26 / 18 / 14 / 13.5 / 13 / 12。
        for size in [hero, display, h2, h3, label, num, num_s, caption] {
            assert!(size >= 12.0, "字号不得小于 12：{size}");
        }
        assert_eq!(hero, 40.0);
        assert_eq!(display, 26.0);
        assert_eq!(h2, 18.0);
        assert_eq!(caption, 12.0);
    }

    /// 滚动条：8px 悬浮手柄（hover/拖动放大到 12px，命中更稳）、透明轨道、恒显、离容器边 4px。
    #[test]
    fn scroll_style_is_eight_px_overlay_with_transparent_track() {
        let s = super::scroll_style();
        assert!(s.floating, "必须是悬浮滚动条（不占内容宽）");
        assert_eq!(s.floating_width, 8.0);
        assert_eq!(s.bar_width, 12.0, "hover / 拖动放大到 12");
        assert_eq!(s.bar_outer_margin, 4.0, "离容器边 4，不压卡片边线");
        assert_eq!(s.bar_inner_margin, 0.0);
        assert_eq!(s.floating_allocated_width, 0.0);
        assert_eq!(s.handle_min_length, 32.0);
        assert_eq!(s.dormant_background_opacity, 0.0);
        assert_eq!(s.active_background_opacity, 0.0);
        assert_eq!(s.interact_background_opacity, 0.0, "轨道透明");
        assert_eq!(s.dormant_handle_opacity, 1.0);
        assert_eq!(s.active_handle_opacity, 1.0);
        assert_eq!(s.interact_handle_opacity, 1.0, "可滚时手柄恒显");
        assert!(!s.foreground_color, "颜色取 scroll_thumb");
        assert_eq!(super::SCROLL_BAR_W, 8.0);
        assert_eq!(super::SCROLL_CONTENT_GUTTER, 14.0);
    }

    /// 标题栏让位：macOS 必须给红绿灯留 ≥ 76 的位置（v2 §5.3）。
    #[test]
    fn caption_buttons_are_painted_only_on_windows() {
        let (height, inset_left) = super::super::widgets::caption_metrics();
        assert_eq!(height, 54.0, "两平台标题栏高度一致（v6 F3：54）");
        if cfg!(target_os = "macos") {
            assert!(
                inset_left >= 76.0,
                "macOS 必须给红绿灯让位 ≥ 76，实际 {inset_left}"
            );
        } else {
            assert_eq!(inset_left, 0.0, "Windows 没有红绿灯，左让位为 0");
        }
    }
}
