//! 托盘 / 菜单栏图标（v3：`03-tray-visual.md`；取代 01 §8.6 的旧配色与 α 值）。
//!
//! **为什么不用图片资源**：四态 × 待确认 × 深浅任务栏 × 多 DPI 尺寸是几十张图，塞进仓库后改一个
//! 色值就要重新导出全部；而程序化生成只要一份几何规格，还能在单测里断言「四态互不相同」。
//! 这里也不依赖 `image` crate 解码——只写像素，不需要解码器。
//!
//! 绘制模型：**4×4 超采样 + 有向距离（SDF）覆盖率**，逐采样点做「over」合成（预乘 alpha）。
//!
//! # v3 的三条核心规则（03 §2）
//!
//! 1. **有底板 = 在跑**：Windows 只有离线态没有底板（其余三态实心圆角方）；离线丢了底板就还它
//!    更大的字形框（0.92·size vs 0.86·size），剪影重量与其它态打平。
//! 2. **形状先于颜色**：角标位置互斥（右上 = 待确认、右下 = 重连、左上 = 服务接管、对角斜杠 /
//!    无底 = 离线），灰度下也分得出。
//! 3. **16px 是主规格**：只有一套几何（无「单箭头简化版」），先把 16px 的墨铺满再等比放大。
//!
//! # 平台差异
//!
//! - Windows：彩色圆角方底 + 白色 ⇄ glyph，角标用「白色环 / 白色点 / 红色心」；`dark_taskbar`
//!   只影响离线态线稿的颜色（`#5B6472` / `#9AA0AE`）。
//! - macOS：模板图（纯黑 + alpha、**无底板**），系统按菜单栏深浅自动反相；**α 恒 1.0**（旧的
//!   0.55/0.35 渐隐就是「离线看不见」的根因），四态完全靠形状（右下实心点 / 对角斜杠胶囊 /
//!   左上空心环 / 右上待确认点）。
//!
//! 模板图那一套只在 macOS 与测试构建里编译（`cfg(any(target_os = "macos", test))`）：Windows
//! 生产构建里没有任何调用点，编进去只是死代码；而 `cfg(test)` 让它在 Windows 上也能被单测覆盖。

#![expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "像素栅格化：坐标、尺寸与颜色通道都落在 0..=size / 0..=255 的定点范围内"
)]

use crate::tray::TrayState;

/// 十六进制 → 归一化 RGB（0..=1）。
const fn rgb(hex: u32) -> [f32; 3] {
    [
        ((hex >> 16) & 0xFF) as f32 / 255.0,
        ((hex >> 8) & 0xFF) as f32 / 255.0,
        (hex & 0xFF) as f32 / 255.0,
    ]
}

/// 白（glyph 与角标环）。
const WHITE: [f32; 3] = [1.0, 1.0, 1.0];
/// 模板图的黑（模板图只有 alpha 有意义，颜色必须纯黑）。
#[cfg(any(target_os = "macos", test))]
const BLACK: [f32; 3] = [0.0, 0.0, 0.0];

// ── 色板（03 §3.2：全部来自 v2 令牌，不另造色相） ────────────────────────────

/// 品牌渐变起点（= `accent` 浅色 `#3355E8`）；白字 5.82:1。
const BRAND_FROM: [f32; 3] = rgb(0x33_55_E8);
/// 品牌渐变终点（= `accent` 深色 `#6180FF`；**不用** `brand_to #5B9BFF`——白字只有 2.77:1）。
const BRAND_TO: [f32; 3] = rgb(0x61_80_FF);
/// 重连中底板（= `mix(warn #F5B544, #000, 0.30)`）：亮琥珀上白字只有 1.9:1，压暗后才读得出。
const WARN_PLATE: [f32; 3] = rgb(0xAC_7F_30);
/// 服务接管底板（= `mix(teal #0FB3B8, #000, 0.22)`）。
const TEAL_PLATE: [f32; 3] = rgb(0x0C_8C_90);
/// 离线线稿：浅色任务栏 / 深色任务栏（= `text_2` 浅 / 深；不要手写新灰）。
const OFFLINE_LIGHT: [f32; 3] = rgb(0x5B_64_72);
const OFFLINE_DARK: [f32; 3] = rgb(0x9A_A0_AE);
/// 待确认红心（= `win_close` 深 `#E5484D`；外圈白环把它与底板/白字隔开）。
const PENDING_RED: [f32; 3] = rgb(0xE5_48_4D);

// ── Windows 几何（03 §3.3–§3.7） ─────────────────────────────────────────────

/// 底板圆角（= 0.26·size，与 `app_mark` 同形）；full-bleed 铺满画布，不额外留透明边。
const PLATE_RADIUS: f32 = 0.26;
/// 有底板时的字形框（0.86·size）。
const GLYPH_ON_PLATE: f32 = 0.86;
/// 离线（无底板）时的字形框（0.92·size）：丢了底板就还它 6% 的框，剪影重量打平。
const GLYPH_OFFLINE: f32 = 0.92;

/// 角标中心离最近两条边的距离（0.79·size；左上/右下/右上都落在镜像位置）。
const BADGE_AT: f32 = 0.79;
/// 角标核心实心点半径（0.150·size）。
const DOT_CORE: f32 = 0.150;
/// 右下重连点的让位半径（0.250·size），兼角标半径。
const DOT_HALO: f32 = 0.250;
/// 左上服务接管环：外半径 0.196、环宽 0.070（中线 0.161）。
const RING_OUTER: f32 = 0.196;
const RING_STROKE: f32 = 0.070;
/// 服务接管环的让位半径（0.281·size = 外半径 + 0.085 的缝）。
const RING_HALO: f32 = 0.281;
/// 待确认：白环外半径 0.225（红心 0.150 与底板/白字之间的分离带）。
const PEND_RIM: f32 = 0.225;
/// 待确认的让位半径（0.270·size）。
const PEND_HALO: f32 = 0.270;

// ── macOS 模板几何（03 §4.2 / §5.1；单位 = 16 网格） ─────────────────────────

/// 模板画布：框 34/36（17pt 内容 + 每边 0.5pt 空白；旧 32/36 又小一圈）。
#[cfg(any(target_os = "macos", test))]
const T_FRAME: f32 = 34.0 / 36.0;
/// 右下重连点 / 右上待确认点的核心半径（单位）。
#[cfg(any(target_os = "macos", test))]
const T_DOT_CORE: f32 = 2.3;
/// 实心点的让位半径（单位）。
#[cfg(any(target_os = "macos", test))]
const T_DOT_HALO: f32 = 3.4;
/// 左上服务接管空心环：外半径 2.6、环宽 1.05（中线 2.075）。
#[cfg(any(target_os = "macos", test))]
const T_RING_OUTER: f32 = 2.6;
#[cfg(any(target_os = "macos", test))]
const T_RING_STROKE: f32 = 1.05;
/// 服务接管环的让位半径（外半径 + 1.0 的缝）。
#[cfg(any(target_os = "macos", test))]
const T_RING_HALO: f32 = 3.6;
/// 离线斜杠胶囊的墨半径（单位）与挖除半径（字形先被斜杠带挖断）。
#[cfg(any(target_os = "macos", test))]
const T_SLASH_R: f32 = 1.0;
#[cfg(any(target_os = "macos", test))]
const T_SLASH_CUT: f32 = 2.0;
/// 角标中心（单位）：右上待确认 / 右下重连 / 左上服务接管 = (12.7, 3.3) / (12.7, 12.7) / (3.3, 3.3)。
#[cfg(any(target_os = "macos", test))]
const T_AT: f32 = 12.7;
/// 斜杠胶囊的两端（单位，对角贯通）。
#[cfg(any(target_os = "macos", test))]
const T_SLASH_A: (f32, f32) = (2.4, 13.6);
#[cfg(any(target_os = "macos", test))]
const T_SLASH_B: (f32, f32) = (13.6, 2.4);

/// 生成 Windows 托盘图标（`size × size × 4` RGBA，未预乘）。
///
/// `state` 四态决定底板 / 字形颜色 / 角标形状，`pending` 是最高优先级的红点（覆盖状态角标），
/// `dark_taskbar` 只影响离线态线稿的灰度。
#[must_use]
pub fn rgba_for(state: TrayState, pending: bool, size: u32, dark_taskbar: bool) -> Vec<u8> {
    rasterize(size, |x, y| {
        windows_sample(state, pending, size, dark_taskbar, x, y)
    })
}

/// Windows 托盘图标的像素边长：按系统 DPI 缩放取 16 的整数倍（100%→16、125%→20、150%→24、
/// 175%→28、200%→32；上限 48）。
///
/// 为什么不用 16/32 二档：125% 屏上系统槽位是 20px，直接塞 16px 会被系统再放大一次（糊），
/// 而 32px 被缩到 20px 又浪费了细节；按档给「正好对上槽位」的整数尺寸，字形在 4×4 超采样下
/// 仍然锐利（03 §5.2）。
#[cfg_attr(
    all(target_os = "macos", not(test)),
    expect(
        dead_code,
        reason = "macOS 恒用 36px 模板图（不按 DPI 选尺寸），本函数只服务 Windows 托盘"
    )
)]
#[must_use]
pub fn tray_px_for(pixels_per_point: f32) -> u32 {
    if !pixels_per_point.is_finite() {
        return 16;
    }
    (16.0 * pixels_per_point).round().clamp(16.0, 48.0) as u32
}

/// 生成 macOS 菜单栏模板图（`size × size × 4` RGBA，纯黑 + alpha，**无底板**）。
///
/// 与 [`rgba_for`] 同为纯函数（不读平台），这样能在 Windows 上单测模板图。
/// 四态与角标全靠形状区分（α 恒 1.0）：右下实心点（重连）/ 对角斜杠（离线）/
/// 左上空心环（服务接管）/ 右上实心点（待确认，覆盖状态角标）。
#[cfg(any(target_os = "macos", test))]
#[must_use]
pub fn template_rgba_for(state: TrayState, pending: bool, size: u32) -> Vec<u8> {
    rasterize(size, |x, y| template_sample(state, pending, size, x, y))
}

/// 预乘 alpha 的合成累加器。
#[derive(Clone, Copy, Default)]
struct Sample {
    /// 红（预乘）。
    r: f32,
    /// 绿（预乘）。
    g: f32,
    /// 蓝（预乘）。
    b: f32,
    /// alpha。
    a: f32,
}

impl Sample {
    /// 「over」合成：把 `color` 以覆盖率 `alpha` 盖到当前结果上。
    fn over(&mut self, color: [f32; 3], alpha: f32) {
        let a = alpha.clamp(0.0, 1.0);
        let keep = 1.0 - a;
        self.r = color[0] * a + self.r * keep;
        self.g = color[1] * a + self.g * keep;
        self.b = color[2] * a + self.b * keep;
        self.a = a + self.a * keep;
    }

    /// 取出预乘 RGBA。
    fn premul(self) -> [f32; 4] {
        [self.r, self.g, self.b, self.a]
    }
}

/// 4×4 超采样栅格化：`shade` 返回采样点的**预乘** RGBA（各分量 0..=1）。
///
/// 为什么是 4×4：16px 档杆粗只有 2.58px，3×3 超采样会留下明显台阶（03 §7 #1）；
/// 再高只是徒增 CPU（托盘图标只在状态变化时重画）。
fn rasterize(size: u32, shade: impl Fn(f32, f32) -> [f32; 4]) -> Vec<u8> {
    /// 每像素每轴的采样数。
    const SUB: u32 = 4;
    let extent = size as usize;
    let mut out = vec![0u8; extent * extent * 4];
    let total = (SUB * SUB) as f32;
    for py in 0..size {
        for px in 0..size {
            let mut acc = [0.0_f32; 4];
            for sy in 0..SUB {
                for sx in 0..SUB {
                    // 采样点取子像素中心：4×4 网格上的 16 个点均匀铺满像素。
                    let x = px as f32 + (sx as f32 + 0.5) / SUB as f32;
                    let y = py as f32 + (sy as f32 + 0.5) / SUB as f32;
                    for (slot, value) in acc.iter_mut().zip(shade(x, y)) {
                        *slot += value;
                    }
                }
            }
            // 预乘累加 → 平均 → 反预乘回「直通 alpha」。
            let alpha = acc[3] / total;
            let (red, green, blue) = if alpha > 0.0 {
                (
                    acc[0] / total / alpha,
                    acc[1] / total / alpha,
                    acc[2] / total / alpha,
                )
            } else {
                (0.0, 0.0, 0.0)
            };
            let idx = (py as usize * extent + px as usize) * 4;
            out[idx] = to_u8(red);
            out[idx + 1] = to_u8(green);
            out[idx + 2] = to_u8(blue);
            out[idx + 3] = to_u8(alpha);
        }
    }
    out
}

/// 0..=1 的分量 → 0..=255 字节。
fn to_u8(value: f32) -> u8 {
    (value.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// 有向距离 → 像素覆盖率（距离单位是像素，边缘 1px 内线性过渡）。
fn coverage(distance: f32) -> f32 {
    (0.5 - distance).clamp(0.0, 1.0)
}

/// 圆角矩形的有向距离（`px/py` 相对中心，内部为负）。
fn sd_round_rect(px: f32, py: f32, half_w: f32, half_h: f32, radius: f32) -> f32 {
    let qx = px.abs() - (half_w - radius);
    let qy = py.abs() - (half_h - radius);
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    outside + qx.max(qy).min(0.0) - radius
}

/// 凸多边形的有向距离（顶点须按「屏幕坐标系下叉积为正」的顺序给出，内部为负）。
///
/// 对凸多边形取各边外侧半平面距离的最大值：内部全负、越过某条边即转正，足够做抗锯齿。
fn sd_convex(point: (f32, f32), verts: &[(f32, f32)]) -> f32 {
    let mut distance = f32::NEG_INFINITY;
    for i in 0..verts.len() {
        let a = verts[i];
        let b = verts[(i + 1) % verts.len()];
        let (ex, ey) = (b.0 - a.0, b.1 - a.1);
        let len = (ex * ex + ey * ey).sqrt().max(f32::EPSILON);
        // 外侧法线：顺时针顶点序下为 (ey, -ex)。
        let nx = ey / len;
        let ny = -ex / len;
        let d = (point.0 - a.0) * nx + (point.1 - a.1) * ny;
        distance = distance.max(d);
    }
    distance
}

/// 圆的有向距离（内部为负）。
fn sd_circle(x: f32, y: f32, cx: f32, cy: f32, radius: f32) -> f32 {
    (x - cx).hypot(y - cy) - radius
}

/// 线段 `(a → b)` 的胶囊（圆头）有向距离（内部为负）。
///
/// 为什么需要它：macOS 离线态的对角斜杠必须**限定为一段胶囊**——写成无限带
/// `|u + v - 16|` 会顶到画布边缘，看起来像被裁掉（03 §4.2）。
#[cfg(any(target_os = "macos", test))]
fn sd_capsule(x: f32, y: f32, (ax, ay): (f32, f32), (bx, by): (f32, f32), radius: f32) -> f32 {
    let (pax, pay) = (x - ax, y - ay);
    let (bax, bay) = (bx - ax, by - ay);
    let denom = bax * bax + bay * bay;
    let t = if denom > 0.0 {
        ((pax * bax + pay * bay) / denom).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (pax - bax * t).hypot(pay - bay * t) - radius
}

/// glyph 的坐标映射：把图标像素坐标映到 16 单位设计网格（03 §3.4 的几何规格）。
struct Glyph {
    /// glyph 框边长（px）。
    extent: f32,
    /// 框左上角在图标里的偏移（px）。
    offset: f32,
}

impl Glyph {
    /// 在 `size` 见方的图标里居中放一个 `extent` 见方的 glyph 框。
    fn centered(size: f32, extent: f32) -> Self {
        Self {
            extent,
            offset: (size - extent) / 2.0,
        }
    }

    /// 像素坐标 → 16 单位设计坐标。
    fn units(&self, x: f32, y: f32) -> (f32, f32) {
        let scale = 16.0 / self.extent;
        ((x - self.offset) * scale, (y - self.offset) * scale)
    }

    /// 设计坐标 → 像素坐标（模板图的角标按单位量，需要落回像素）。
    #[cfg(any(target_os = "macos", test))]
    fn point(&self, u: f32, v: f32) -> (f32, f32) {
        let scale = self.extent / 16.0;
        (self.offset + u * scale, self.offset + v * scale)
    }

    /// 到 glyph 轮廓的有向距离（px，内部为负）。
    ///
    /// `short_bottom`：重连态把下杆截到 x ≤ 9.2，给右下角标让位（03 §3.4）。
    fn sd(&self, x: f32, y: f32, short_bottom: bool) -> f32 {
        let (u, v) = self.units(x, y);
        glyph_sd_units(u, v, short_bottom) * self.extent / 16.0
    }

    /// 单位长度（1 设计单位 = 多少 px）。
    #[cfg(any(target_os = "macos", test))]
    fn unit(&self) -> f32 {
        self.extent / 16.0
    }
}

/// 16 单位网格上的 ⇄ glyph 有向距离（内部为负；03 §3.4）。
///
/// 上杆 `x∈[2.8,10.8] y∈[3.0,6.0]` + 上三角 `(10.8,1.5)(14.4,4.5)(10.8,7.5)`；
/// 下杆 `x∈[5.2,13.2] y∈[10.0,13.0]`（`short_bottom` 时 `x∈[5.2,9.2]`）+ 下三角
/// `(5.2,8.5)(5.2,14.5)(1.6,11.5)`。杆粗 3.0、两杆间距 4.0——16px 下是 2.58px / 3.44px，
/// 双箭头不再糊成一条线。
fn glyph_sd_units(u: f32, v: f32, short_bottom: bool) -> f32 {
    let bar_top = sd_round_rect(u - 6.8, v - 4.5, 4.0, 1.5, 1.5);
    let head_top = sd_convex((u, v), &[(10.8, 1.5), (14.4, 4.5), (10.8, 7.5)]);
    let bar_bottom = if short_bottom {
        sd_round_rect(u - 7.2, v - 11.5, 2.0, 1.5, 1.5)
    } else {
        sd_round_rect(u - 9.2, v - 11.5, 4.0, 1.5, 1.5)
    };
    // 下三角按「叉积为正」的顺序写（与上三角同向），否则外侧法线会翻。
    let head_bottom = sd_convex((u, v), &[(5.2, 8.5), (5.2, 14.5), (1.6, 11.5)]);
    bar_top.min(head_top).min(bar_bottom).min(head_bottom)
}

/// 品牌渐变的 **135° 对角**插值：`t = (x + y) / (2·size)`（左上 `BRAND_FROM` → 右下 `BRAND_TO`）。
///
/// 旧实现是横向渐变；对角让一枚小圆角方看起来像「同一块面的光」，而不是左右拼色。
fn gradient(t: f32) -> [f32; 3] {
    let k = t.clamp(0.0, 1.0);
    [
        BRAND_FROM[0] + (BRAND_TO[0] - BRAND_FROM[0]) * k,
        BRAND_FROM[1] + (BRAND_TO[1] - BRAND_FROM[1]) * k,
        BRAND_FROM[2] + (BRAND_TO[2] - BRAND_FROM[2]) * k,
    ]
}

/// 角标的种类（一态一标记、位置互斥；pending 覆盖状态角标）。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Badge {
    /// 无角标（已连接；离线的角标由「无底板」承担）。
    None,
    /// 右上：白环 + 红心（待确认接入）。
    Pending,
    /// 右下：白色实心点（重连中）。
    ReconnectDot,
    /// 左上：白色空心环（服务接管）。
    ServiceRing,
}

/// Windows 图标的一个采样点（预乘 RGBA；03 §3.1 / §3.3–§3.5）。
fn windows_sample(
    state: TrayState,
    pending: bool,
    size: u32,
    dark_taskbar: bool,
    x: f32,
    y: f32,
) -> [f32; 4] {
    let extent = size as f32;
    let half = extent / 2.0;
    let mut canvas = Sample::default();

    // ① 底板：只有离线没有（「有底板 = 在跑」——形状先于颜色）。
    let has_plate = !matches!(state, TrayState::Offline);
    let plate_cov = if has_plate {
        coverage(sd_round_rect(
            x - half,
            y - half,
            half,
            half,
            PLATE_RADIUS * extent,
        ))
    } else {
        0.0
    };
    if has_plate {
        // `Offline` 已由 `has_plate` 排除，与 `Reconnecting` 合并只为匹配穷尽。
        let plate = match state {
            TrayState::Connected => gradient((x + y) / (2.0 * extent)),
            TrayState::Reconnecting | TrayState::Offline => WARN_PLATE,
            TrayState::ServiceOwned => TEAL_PLATE,
        };
        canvas.over(plate, plate_cov);
    }

    // ② glyph：有底板 0.86·size、无底板 0.92·size；重连态下杆缩短给角标让位。
    let glyph_extent = if has_plate {
        GLYPH_ON_PLATE
    } else {
        GLYPH_OFFLINE
    };
    let glyph = Glyph::centered(extent, glyph_extent * extent);
    let short_bottom = matches!(state, TrayState::Reconnecting);
    let glyph_cov = coverage(glyph.sd(x, y, short_bottom));

    // ③ 角标与让位缺口：**先算 footprint 再挖字形**（画完再盖会把角标糊进字里，03 §3.5）。
    let badge = if pending {
        Badge::Pending
    } else {
        match state {
            TrayState::Reconnecting => Badge::ReconnectDot,
            TrayState::ServiceOwned => Badge::ServiceRing,
            TrayState::Connected | TrayState::Offline => Badge::None,
        }
    };
    let (mark_x, mark_y, mark_halo) = match badge {
        Badge::Pending => (
            BADGE_AT * extent,
            (1.0 - BADGE_AT) * extent,
            PEND_HALO * extent,
        ),
        Badge::ReconnectDot => (BADGE_AT * extent, BADGE_AT * extent, DOT_HALO * extent),
        Badge::ServiceRing => (
            (1.0 - BADGE_AT) * extent,
            (1.0 - BADGE_AT) * extent,
            RING_HALO * extent,
        ),
        Badge::None => (0.0, 0.0, 0.0),
    };
    let footprint = if badge == Badge::None {
        0.0
    } else {
        coverage(sd_circle(x, y, mark_x, mark_y, mark_halo))
    };
    let ink = if has_plate {
        WHITE
    } else if dark_taskbar {
        OFFLINE_DARK
    } else {
        OFFLINE_LIGHT
    };
    // 有底板时字形还要乘 Plate 覆盖率（角标 / 字都不出底板外）；无底板时就是纯线稿。
    let ink_cov = glyph_cov * (1.0 - footprint) * if has_plate { plate_cov } else { 1.0 };
    canvas.over(ink, ink_cov);

    match badge {
        Badge::Pending => {
            // 先白环后红心：红心在灰度下与琥珀/靛蓝底亮度几乎相同，白环是唯一分离手段。
            canvas.over(
                WHITE,
                coverage(sd_circle(x, y, mark_x, mark_y, PEND_RIM * extent)),
            );
            canvas.over(
                PENDING_RED,
                coverage(sd_circle(x, y, mark_x, mark_y, DOT_CORE * extent)),
            );
        }
        Badge::ReconnectDot => {
            canvas.over(
                WHITE,
                coverage(sd_circle(x, y, mark_x, mark_y, DOT_CORE * extent)),
            );
        }
        Badge::ServiceRing => {
            let mid = RING_OUTER - RING_STROKE / 2.0;
            let ring =
                sd_circle(x, y, mark_x, mark_y, mid * extent).abs() - RING_STROKE / 2.0 * extent;
            canvas.over(WHITE, coverage(ring));
        }
        Badge::None => {}
    }
    canvas.premul()
}

/// macOS 模板图的一个采样点（预乘 RGBA，颜色恒为纯黑；03 §4）。
///
/// α 恒 1.0：旧值的 `0.55 / 0.35` 渐隐在菜单栏上等于「同一个剪影」，离线更是没有任何像素
/// 过阈值；新方案全部靠形状（点 / 环 / 斜杠）与位置（右下 / 左上 / 右上 / 对角）区分。
#[cfg(any(target_os = "macos", test))]
fn template_sample(state: TrayState, pending: bool, size: u32, x: f32, y: f32) -> [f32; 4] {
    let extent = size as f32;
    let glyph = Glyph::centered(extent, extent * T_FRAME);
    let unit = glyph.unit();
    let short_bottom = matches!(state, TrayState::Reconnecting);
    let glyph_cov = coverage(glyph.sd(x, y, short_bottom));

    // 离线：对角斜杠（先按 T_SLASH_CUT 挖断字形，再画 T_SLASH_R 的胶囊墨迹）。
    let (slash_cut, slash_ink) = if matches!(state, TrayState::Offline) {
        let (u, v) = glyph.units(x, y);
        (
            coverage(sd_capsule(u, v, T_SLASH_A, T_SLASH_B, T_SLASH_CUT) * unit),
            coverage(sd_capsule(u, v, T_SLASH_A, T_SLASH_B, T_SLASH_R) * unit),
        )
    } else {
        (0.0, 0.0)
    };

    // 角标（pending 覆盖状态角标；与 Windows 同一张互斥表）。
    let badge = if pending {
        Badge::Pending
    } else {
        match state {
            TrayState::Reconnecting => Badge::ReconnectDot,
            TrayState::ServiceOwned => Badge::ServiceRing,
            TrayState::Connected | TrayState::Offline => Badge::None,
        }
    };
    let (bx, by) = match badge {
        Badge::Pending => glyph.point(T_AT, 16.0 - T_AT),
        Badge::ReconnectDot => glyph.point(T_AT, T_AT),
        Badge::ServiceRing => glyph.point(16.0 - T_AT, 16.0 - T_AT),
        Badge::None => (0.0, 0.0),
    };
    let halo = match badge {
        Badge::Pending | Badge::ReconnectDot => T_DOT_HALO,
        Badge::ServiceRing => T_RING_HALO,
        Badge::None => 0.0,
    };
    let footprint = if badge == Badge::None {
        0.0
    } else {
        coverage(sd_circle(x, y, bx, by, halo * unit))
    };

    let mut canvas = Sample::default();
    // 不新增 erase：字形覆盖率直接乘 (1 - footprint)(1 - slash_cut) 挖出缺口。
    let glyph_alpha = glyph_cov * (1.0 - footprint) * (1.0 - slash_cut);
    canvas.over(BLACK, glyph_alpha);
    if matches!(state, TrayState::Offline) {
        canvas.over(BLACK, slash_ink);
    }
    match badge {
        Badge::Pending | Badge::ReconnectDot => {
            canvas.over(BLACK, coverage(sd_circle(x, y, bx, by, T_DOT_CORE * unit)));
        }
        Badge::ServiceRing => {
            let mid = T_RING_OUTER - T_RING_STROKE / 2.0;
            let ring = sd_circle(x, y, bx, by, mid * unit).abs() - T_RING_STROKE / 2.0 * unit;
            canvas.over(BLACK, coverage(ring));
        }
        Badge::None => {}
    }
    canvas.premul()
}

#[cfg(test)]
mod tests {
    //! 纯像素单测：不建托盘、不碰平台 API，故任意平台可跑。

    use super::{rgba_for, template_rgba_for, tray_px_for};
    use crate::tray::TrayState;

    const STATES: [TrayState; 4] = [
        TrayState::Connected,
        TrayState::Reconnecting,
        TrayState::Offline,
        TrayState::ServiceOwned,
    ];

    /// α ≥ `threshold` 的像素占比。
    fn lit_fraction(rgba: &[u8], threshold: u8) -> f32 {
        let pixels = rgba.as_chunks::<4>().0;
        let lit = pixels.iter().filter(|px| px[3] >= threshold).count();
        #[expect(clippy::cast_precision_loss, reason = "像素数 ≤ 48×48，转 f32 精确")]
        {
            lit as f32 / pixels.len() as f32
        }
    }

    /// 两份同尺寸 RGBA 的「有差异像素」占比（按直通 RGBA 逐字节比较）。
    fn diff_fraction(a: &[u8], b: &[u8]) -> f32 {
        let pa = a.as_chunks::<4>().0;
        let pb = b.as_chunks::<4>().0;
        let diff = pa.iter().zip(pb).filter(|(x, y)| x != y).count();
        #[expect(clippy::cast_precision_loss, reason = "像素数 ≤ 48×48，转 f32 精确")]
        {
            diff as f32 / pa.len() as f32
        }
    }

    /// 某像素的 alpha。
    fn alpha_at(rgba: &[u8], size: u32, x: usize, y: usize) -> u8 {
        let idx = (y * size as usize + x) * 4;
        rgba[idx + 3]
    }

    /// 四态必须**两两不同**（防「四态画成一样」），输出尺寸正确、非全透明；
    /// 模板图必须纯黑（系统按 alpha 反相着色）；待确认必须真的改像素。
    #[test]
    fn tray_icon_states_are_pixel_distinct() {
        let mut colored: Vec<Vec<u8>> = Vec::new();
        let mut templates: Vec<Vec<u8>> = Vec::new();
        for state in STATES {
            let rgba = rgba_for(state, false, 16, false);
            assert_eq!(rgba.len(), 16 * 16 * 4, "输出必须是 size×size×4");
            assert!(
                rgba.as_chunks::<4>().0.iter().any(|px| px[3] > 0),
                "{state:?} 的图标全透明"
            );
            for other in &colored {
                assert_ne!(other, &rgba, "{state:?} 的图标与其它状态相同");
            }
            colored.push(rgba);

            let template = template_rgba_for(state, false, 36);
            assert_eq!(template.len(), 36 * 36 * 4, "输出必须是 size×size×4");
            assert!(
                template.as_chunks::<4>().0.iter().any(|px| px[3] > 0),
                "{state:?} 的模板图全透明"
            );
            assert!(
                template
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|px| px[0] == 0 && px[1] == 0 && px[2] == 0),
                "{state:?} 的模板图必须纯黑（颜色由系统反相决定）"
            );
            for other in &templates {
                assert_ne!(other, &template, "{state:?} 的模板图与其它状态相同");
            }
            templates.push(template);
        }

        // 待确认红点必须在每一态都改像素（它是最高优先级的提示）。
        for state in STATES {
            assert_ne!(
                rgba_for(state, false, 16, false),
                rgba_for(state, true, 16, false),
                "{state:?} 的待确认角标没有画出来"
            );
            assert_ne!(
                template_rgba_for(state, false, 36),
                template_rgba_for(state, true, 36),
                "{state:?} 的待确认角标没有画出来"
            );
        }

        // 深浅任务栏只影响离线态线稿的颜色：两套必须不同（否则「深色任务栏」形同虚设）。
        assert_ne!(
            rgba_for(TrayState::Offline, false, 16, false),
            rgba_for(TrayState::Offline, false, 16, true),
            "离线态应随任务栏深浅换线稿灰度"
        );
    }

    /// 原则 P1「有底板 = 在跑」：Windows 只有离线态没有底板，其余三态是实心圆角方。
    /// 16px 下不透明（α≥200）像素占比：已连接 ≥ 0.85、离线 ≤ 0.25 且 > 0.05（真画了字而不是空图）；
    /// 32px 同理 ≥ 0.88 / ≤ 0.28。
    #[test]
    fn connected_is_a_filled_badge_offline_is_glyph_only() {
        let connected16 = lit_fraction(&rgba_for(TrayState::Connected, false, 16, false), 200);
        let offline16 = lit_fraction(&rgba_for(TrayState::Offline, false, 16, false), 200);
        assert!(
            connected16 >= 0.85,
            "16px 已连接应是实心底板：{connected16}"
        );
        assert!(
            offline16 <= 0.25,
            "16px 离线不应有底板（只有线稿）：{offline16}"
        );
        assert!(offline16 > 0.05, "16px 离线不能是空图：{offline16}");

        let connected32 = lit_fraction(&rgba_for(TrayState::Connected, false, 32, false), 200);
        let offline32 = lit_fraction(&rgba_for(TrayState::Offline, false, 32, false), 200);
        assert!(
            connected32 >= 0.88,
            "32px 已连接应是实心底板：{connected32}"
        );
        assert!(
            offline32 <= 0.28,
            "32px 离线不应有底板（只有线稿）：{offline32}"
        );
        assert!(offline32 > 0.05, "32px 离线不能是空图：{offline32}");
        assert!(
            connected16 > offline16 && connected32 > offline32,
            "有任何底板的状态都应比纯线稿厚实"
        );
    }

    /// 16px 的 ⇄ 必须真的够白够粗：`α>128 且 RGB>230` 的像素数 ≥ 20（旧实现只有 2 px，读作淡灰线）。
    #[test]
    fn sixteen_px_glyph_reaches_solid_white() {
        let rgba = rgba_for(TrayState::Connected, false, 16, false);
        let solid = rgba
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[3] > 128 && px[0] > 230 && px[1] > 230 && px[2] > 230)
            .count();
        assert!(
            solid >= 20,
            "16px 已连接的白色字形太小/太淡（纯白像素 {solid}，旧实现 2）"
        );
    }

    /// 离线是灰色线稿，不能出现白墨；且它与已连接的差异必须是**结构差**（≥ 50% 像素不同，
    /// 不是同一形状换色调）。
    #[test]
    fn offline_has_no_white_ink() {
        for size in [16u32, 32] {
            let offline = rgba_for(TrayState::Offline, false, size, false);
            let white = offline
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|px| px[3] >= 200 && px[0] >= 0xF0 && px[1] >= 0xF0 && px[2] >= 0xF0)
                .count();
            assert_eq!(white, 0, "{size}px 离线不应有白色墨迹");
            let connected = rgba_for(TrayState::Connected, false, size, false);
            let diff = diff_fraction(&offline, &connected);
            assert!(
                diff >= 0.5,
                "{size}px 离线与已连接必须形状不同（diff={diff}）"
            );
        }
    }

    /// 深色任务栏上的离线线稿必须更亮（`#9AA0AE` > `#5B6472`），否则「换底色」没有意义。
    #[test]
    fn dark_taskbar_gray_is_lighter() {
        let mean_luma = |rgba: &[u8]| -> f64 {
            let pixels = rgba.as_chunks::<4>().0;
            let (mut sum, mut count) = (0.0_f64, 0_u64);
            for px in pixels {
                if px[3] == 0 {
                    continue;
                }
                sum += f64::from(px[0]) + f64::from(px[1]) + f64::from(px[2]);
                count += 3;
            }
            if count == 0 {
                0.0
            } else {
                sum / count as f64
            }
        };
        let light_taskbar = mean_luma(&rgba_for(TrayState::Offline, false, 16, false));
        let dark_taskbar = mean_luma(&rgba_for(TrayState::Offline, false, 16, true));
        assert!(
            dark_taskbar > light_taskbar + 10.0,
            "深色任务栏的离线线稿应明显更亮：{light_taskbar} → {dark_taskbar}"
        );
    }

    /// macOS 模板：pending 是**覆盖态**——它把状态角标挪走，而不是叠加（右下点中心 α 归零）；
    /// 且四态（含 pending）与已连接的像素差异都必须 ≥ 8%（形状可分，不是微调）。
    #[test]
    fn pending_replaces_state_badge() {
        let connected = template_rgba_for(TrayState::Connected, false, 36);
        for (state, pending) in [
            (TrayState::Reconnecting, false),
            (TrayState::Offline, false),
            (TrayState::ServiceOwned, false),
            (TrayState::Connected, true),
        ] {
            let other = template_rgba_for(state, pending, 36);
            let diff = diff_fraction(&connected, &other);
            assert!(
                diff >= 0.08,
                "{state:?} pending={pending} 与已连接的模板差异太小（{diff}）"
            );
        }

        // 右下重连点中心：u = v = 12.7 → 像素 (27, 27)（36px、框 34、单位 2.125）。
        let dot = template_rgba_for(TrayState::Reconnecting, false, 36);
        let covered = template_rgba_for(TrayState::Reconnecting, true, 36);
        assert_eq!(
            alpha_at(&dot, 36, 27, 27),
            255,
            "重连态应在右下 (12.7, 12.7) 画实心点"
        );
        assert_eq!(
            alpha_at(&covered, 36, 27, 27),
            0,
            "pending 覆盖后右下状态角标必须消失（一态一标记）"
        );
    }

    /// DPI → 像素边长：16 的整数倍（100%→16、125%→20、150%→24、175%→28、200%→32），
    /// 非有限输入回退 16，极端 DPI 夹在 16..=48。
    #[test]
    fn tray_px_follows_dpi_scale() {
        assert_eq!(tray_px_for(1.0), 16);
        assert_eq!(tray_px_for(1.25), 20);
        assert_eq!(tray_px_for(1.5), 24);
        assert_eq!(tray_px_for(1.75), 28);
        assert_eq!(tray_px_for(2.0), 32);
        assert_eq!(tray_px_for(0.5), 16, "低于 100% 不回退到更小");
        assert_eq!(tray_px_for(4.0), 48, "上限 48");
        assert_eq!(tray_px_for(f32::NAN), 16, "非法 DPI 回退 16px");
    }
}
