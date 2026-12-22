//! 托盘 / 菜单栏图标的程序化生成（01 §4.5.2 Windows 彩色四态、§4.5.3 macOS 模板图）。
//!
//! **为什么不用图片资源**：四态 × 待确认 × 深浅任务栏 × 16/32px 是十几张图，塞进仓库后改一个
//! 色值就要重新导出全部；而程序化生成只要一份几何规格，还能在单测里断言「四态互不相同」。
//! 这里也不依赖 `image` crate——只写像素，不需要解码器。
//!
//! 绘制模型：**4×4 超采样 + 有向距离（SDF）覆盖率**，逐采样点做「over」合成（预乘 alpha）。
//! 圆角方、圆点、圆环、三角因此都有抗锯齿边缘，且同一套几何能按任意 `size` 缩放。
//!
//! 平台差异：
//! - Windows：彩色圆角方底 + 白色 ⇄ glyph，状态靠底色 + 角标形状，`dark_taskbar` 只影响离线态底色；
//! - macOS：模板图（纯黑 + alpha、**无底板**），系统按菜单栏深浅自动反相，状态只能靠 alpha 与角标。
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
/// 品牌渐变（与 `theme::Palette::brand_from / brand_to` 的浅色定值一致）。
const BRAND_FROM: [f32; 3] = rgb(0x1B_7F_F2);
const BRAND_TO: [f32; 3] = rgb(0x1F_C8_D6);
/// 重连中底色（`Palette::warn` 的深色定值：亮琥珀，在深浅任务栏上都读得出来）。
const WARN: [f32; 3] = rgb(0xF0_B4_40);
/// 服务接管底色（`Palette::teal` 的浅色定值）。
const TEAL: [f32; 3] = rgb(0x0F_B3_B8);
/// 离线底色：浅色任务栏 / 深色任务栏（01 §4.5.2 表格给定值）。
const OFFLINE_LIGHT: [f32; 3] = rgb(0x8A_97_A8);
const OFFLINE_DARK: [f32; 3] = rgb(0x4A_58_6B);
/// 待确认角标的固定红（不随主题）。
const PENDING_RED: [f32; 3] = rgb(0xF0_44_38);

/// 生成 Windows 托盘图标（`size × size × 4` RGBA，未预乘）。
///
/// `state` 四态决定底色与角标形状，`pending` 是最高优先级的红点（与状态角标同位置互斥），
/// `dark_taskbar` 只影响离线态底色（浅色任务栏用 `#8A97A8`，深色用 `#4A586B`）。
#[must_use]
pub fn rgba_for(state: TrayState, pending: bool, size: u32, dark_taskbar: bool) -> Vec<u8> {
    rasterize(size, |x, y| {
        windows_sample(state, pending, size, dark_taskbar, x, y)
    })
}

/// 生成 macOS 菜单栏模板图（`size × size × 4` RGBA，纯黑 + alpha，**无底板**）。
///
/// 与 [`rgba_for`] 同为纯函数（不读平台），这样能在 Windows 上单测模板图。
/// 四态靠 alpha 与角标形状区分：已连接 1.0 / 重连中 0.55 + 右下实心点 / 离线 0.35 /
/// 服务接管 1.0 + 右上空心环 / 待确认右上实心点（与状态角标互斥）。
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

    /// 擦除：把已有内容按 `alpha` 挖掉。模板图没有「白色描边」可用，角标只能靠擦出缺口
    /// 与 glyph 分开（黑叠黑会糊成一团）。
    #[cfg(any(target_os = "macos", test))]
    fn erase(&mut self, alpha: f32) {
        let keep = 1.0 - alpha.clamp(0.0, 1.0);
        self.r *= keep;
        self.g *= keep;
        self.b *= keep;
        self.a *= keep;
    }

    /// 取出预乘 RGBA。
    fn premul(self) -> [f32; 4] {
        [self.r, self.g, self.b, self.a]
    }
}

/// 4×4 超采样栅格化：`shade` 返回采样点的**预乘** RGBA（各分量 0..=1）。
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

/// glyph 的坐标映射：把图标像素坐标映到 16 单位设计网格（01 §4.5.2 的几何规格）。
struct Glyph {
    /// glyph 框边长（px）。
    extent: f32,
    /// 框左上角在图标里的偏移（px）。
    offset: f32,
    /// 是否用简化版（只有上杆 + 右向三角）。
    simplified: bool,
}

impl Glyph {
    /// 在 `size` 见方的图标里居中放一个 `extent` 见方的 glyph 框。
    fn centered(size: f32, extent: f32, simplified: bool) -> Self {
        Self {
            extent,
            offset: (size - extent) / 2.0,
            simplified,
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
    fn sd(&self, x: f32, y: f32) -> f32 {
        let (u, v) = self.units(x, y);
        glyph_sd_units(u, v, self.simplified) * self.extent / 16.0
    }

    /// 单位长度（1 设计单位 = 多少 px）。
    #[cfg(any(target_os = "macos", test))]
    fn unit(&self) -> f32 {
        self.extent / 16.0
    }
}

/// 16 单位网格上的 ⇄ glyph 有向距离（内部为负）。
///
/// 完整版：上杆 `x[3.2,10.6] y[4.0,6.2]` + 上三角 `(10.6,2.6)(14.2,5.1)(10.6,7.6)`、
/// 下杆 `x[5.4,12.8] y[9.8,12.0]` + 下三角 `(5.4,8.4)(1.8,10.9)(5.4,13.4)`。
/// 简化版（16px）：只留上杆 + 右向三角，且更粗——16px 下两个箭头会糊成一团，宁可少一笔。
fn glyph_sd_units(u: f32, v: f32, simplified: bool) -> f32 {
    if simplified {
        let bar = sd_round_rect(u - 5.9, v - 8.0, 3.7, 1.3, 1.3);
        let head = sd_convex((u, v), &[(9.6, 4.6), (14.2, 8.0), (9.6, 11.4)]);
        return bar.min(head);
    }
    let bar_top = sd_round_rect(u - 6.9, v - 5.1, 3.7, 1.1, 1.1);
    let head_top = sd_convex((u, v), &[(10.6, 2.6), (14.2, 5.1), (10.6, 7.6)]);
    let bar_bottom = sd_round_rect(u - 9.1, v - 10.9, 3.7, 1.1, 1.1);
    // 下三角按「叉积为正」的顺序写（与上三角同向），否则外侧法线会翻。
    let head_bottom = sd_convex((u, v), &[(5.4, 8.4), (5.4, 13.4), (1.8, 10.9)]);
    bar_top.min(head_top).min(bar_bottom).min(head_bottom)
}

/// 圆的有向距离（内部为负）。
fn sd_circle(x: f32, y: f32, cx: f32, cy: f32, radius: f32) -> f32 {
    (x - cx).hypot(y - cy) - radius
}

/// 品牌渐变的横向插值（`t` = 0 在左、1 在右）。
fn gradient(t: f32) -> [f32; 3] {
    let k = t.clamp(0.0, 1.0);
    [
        BRAND_FROM[0] + (BRAND_TO[0] - BRAND_FROM[0]) * k,
        BRAND_FROM[1] + (BRAND_TO[1] - BRAND_FROM[1]) * k,
        BRAND_FROM[2] + (BRAND_TO[2] - BRAND_FROM[2]) * k,
    ]
}

/// glyph 的不透明度（01 §4.5.2 四态表）。
fn glyph_opacity(state: TrayState) -> f32 {
    match state {
        TrayState::Connected => 1.0,
        TrayState::Reconnecting => 0.85,
        TrayState::Offline => 0.75,
        TrayState::ServiceOwned => 0.95,
    }
}

/// Windows 图标的一个采样点（预乘 RGBA）。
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

    // ① 底板：圆角 0.26·size 的圆角方（Windows 自己留白，不额外留透明边）。
    let base_cov = coverage(sd_round_rect(x - half, y - half, half, half, 0.26 * extent));
    let base_color = match state {
        TrayState::Connected => gradient(x / extent),
        TrayState::Reconnecting => WARN,
        TrayState::Offline => {
            if dark_taskbar {
                OFFLINE_DARK
            } else {
                OFFLINE_LIGHT
            }
        }
        TrayState::ServiceOwned => TEAL,
    };
    canvas.over(base_color, base_cov);

    // ② glyph：居中、边长 0.70·size；size < 20 用简化版。
    let glyph = Glyph::centered(extent, 0.70 * extent, size < 20);
    let glyph_cov = coverage(glyph.sd(x, y)) * glyph_opacity(state) * base_cov;
    canvas.over(WHITE, glyph_cov);

    // ③ 角标：待确认与状态角标同位置互斥（pending 优先），且都裁在底板内。
    if pending {
        // 右上：直径 0.34·size 红点 + 0.08·size 白环（白环把它与底/字分开）。
        let (cx, cy) = (0.78 * extent, 0.22 * extent);
        canvas.over(
            WHITE,
            coverage(sd_circle(x, y, cx, cy, 0.25 * extent)) * base_cov,
        );
        canvas.over(
            PENDING_RED,
            coverage(sd_circle(x, y, cx, cy, 0.17 * extent)) * base_cov,
        );
    } else {
        match state {
            TrayState::Reconnecting => {
                // 右下：直径 0.34·size 白点 + 0.08·size warn 环（环把白点与白色 glyph 分开，
                // 读作「缺口」）。
                let (cx, cy) = (0.78 * extent, 0.78 * extent);
                canvas.over(
                    WARN,
                    coverage(sd_circle(x, y, cx, cy, 0.25 * extent)) * base_cov,
                );
                canvas.over(
                    WHITE,
                    coverage(sd_circle(x, y, cx, cy, 0.17 * extent)) * base_cov,
                );
            }
            TrayState::ServiceOwned => {
                // 右上：外径 0.30·size、环宽 0.09·size 的空心环 → 中线 0.105、半宽 0.045。
                let (cx, cy) = (0.78 * extent, 0.22 * extent);
                let ring = (sd_circle(x, y, cx, cy, 0.105 * extent)).abs() - 0.045 * extent;
                canvas.over(WHITE, coverage(ring) * base_cov);
            }
            TrayState::Connected | TrayState::Offline => {}
        }
    }
    canvas.premul()
}

/// macOS 模板图的一个采样点（预乘 RGBA，颜色恒为纯黑）。
#[cfg(any(target_os = "macos", test))]
fn template_sample(state: TrayState, pending: bool, size: u32, x: f32, y: f32) -> [f32; 4] {
    let extent = size as f32;
    // 18pt 菜单栏图标（@2x 36px）：glyph 内容 16pt 居中，左右各留 1pt 透明边。
    let glyph = Glyph::centered(extent, extent * (32.0 / 36.0), size < 20);
    let unit = glyph.unit();
    let mut canvas = Sample::default();

    let opacity = match state {
        TrayState::Connected | TrayState::ServiceOwned => 1.0,
        TrayState::Reconnecting => 0.55,
        TrayState::Offline => 0.35,
    };
    canvas.over(BLACK, coverage(glyph.sd(x, y)) * opacity);

    // 角标（16 单位网格上量）：直径 5（待确认）/ 4.5（重连中实心点）/ 4 环宽 1.2（服务接管）。
    if pending {
        let (cx, cy) = glyph.point(12.0, 4.0);
        // 先擦出缺口：模板图只有 alpha，黑叠黑分不出「这是角标」。
        canvas.erase(coverage(sd_circle(x, y, cx, cy, 3.3 * unit)));
        canvas.over(BLACK, coverage(sd_circle(x, y, cx, cy, 2.5 * unit)));
    } else {
        match state {
            TrayState::Reconnecting => {
                let (cx, cy) = glyph.point(12.0, 12.0);
                canvas.erase(coverage(sd_circle(x, y, cx, cy, 3.0 * unit)));
                canvas.over(BLACK, coverage(sd_circle(x, y, cx, cy, 2.25 * unit)));
            }
            TrayState::ServiceOwned => {
                let (cx, cy) = glyph.point(12.0, 4.0);
                canvas.erase(coverage(sd_circle(x, y, cx, cy, 2.6 * unit)));
                let ring = sd_circle(x, y, cx, cy, 1.4 * unit).abs() - 0.6 * unit;
                canvas.over(BLACK, coverage(ring));
            }
            TrayState::Connected | TrayState::Offline => {}
        }
    }
    canvas.premul()
}

#[cfg(test)]
mod tests {
    //! 纯像素单测：不建托盘、不碰平台 API，故任意平台可跑。

    use super::{rgba_for, template_rgba_for};
    use crate::tray::TrayState;

    const STATES: [TrayState; 4] = [
        TrayState::Connected,
        TrayState::Reconnecting,
        TrayState::Offline,
        TrayState::ServiceOwned,
    ];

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

        // 深浅任务栏只影响离线态底色：两套底色必须不同（否则「深色任务栏」形同虚设）。
        assert_ne!(
            rgba_for(TrayState::Offline, false, 16, false),
            rgba_for(TrayState::Offline, false, 16, true),
            "离线态应随任务栏深浅换底色"
        );
    }
}
