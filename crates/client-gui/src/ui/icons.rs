//! 内置矢量图标：24×24 网格的描边线性图标（顶栏菜单用 1.75 圆头圆角，方案 A，v6 改版）。
//! 顶栏菜单 / 全屏 / caption 那几枚直接用 [Lucide](https://lucide.dev)（ISC 许可）的原始
//! SVG path 数据，其余图标仍是手绘坐标；两种都由同一套 [`paint`] 描边。
//!
//! **为什么不用图标字体**：本 crate 只需要二十来个图标，引入字体库会多一个依赖、把二进制
//! 再撑大几 MB，而且字形风格未必贴合 Win11。这里用 `Painter` 在 24×24 的设计网格上手绘，
//! 线条粗细随尺寸等比缩放，深/浅色主题都由调用方给颜色，不存在缺字或彩色 emoji 的问题。
//!
//! 所有图标共用 [`paint`]，[`icon`] 只是「分配方形区域并画上去」的便捷封装。

#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "图标坐标是 24 网格上的常量，圆角像素值也被 0..=255 的网格天然约束"
)]

use egui::{Color32, FontId, Painter, Pos2, Rect, Response, Sense, Stroke, Ui, Vec2};

/// 图标种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    /// 状态：心跳折线。
    Pulse,
    /// 映射：一个入口分叉到两个后端。
    Route,
    /// 远程：显示器。
    Monitor,
    /// 设置：齿轮。
    Settings,
    /// 日志：带项目符号的列表。
    List,
    /// 搜索。
    Search,
    /// 浅色主题：太阳。
    Sun,
    /// 深色主题：半明半暗的圆。
    Moon,
    /// 下拉/展开。
    ChevronDown,
    /// 右向展开。
    ChevronRight,
    /// 收起（工具条）。
    ChevronUp,
    /// 警告三角。
    Warning,
    /// 对勾。
    Check,
    /// 关闭。
    Close,
    /// 开始/连接（保留：通用图标表的一部分）。
    #[cfg_attr(not(test), allow(dead_code))]
    Play,
    /// 停止（保留：通用图标表的一部分）。
    #[cfg_attr(not(test), allow(dead_code))]
    Stop,
    /// 刷新/更新。
    Refresh,
    /// 安全盾牌。
    Shield,
    /// 时钟。
    Clock,
    /// 下载。
    Download,
    /// 删除。
    Trash,
    /// 复制。
    Copy,
    /// 锁。
    Lock,
    /// 信息。
    Info,
    /// 服务器。
    Server,
    /// 仪表盘/延迟。
    Gauge,
    /// 声音开启。
    Speaker,
    /// 声音关闭/静音。
    SpeakerMuted,
    /// 收藏（星标）。
    Star,
    /// 会话切换：上下两支反向箭头（⇆）（3C 会话标签条 / 重连条再用到）。
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "v1 远程页内联标题已换成 v2 区块头；标签条/重连条 3C 接入"
        )
    )]
    Switch,
    /// 控制中心「显示屏」：Lucide `monitor`（v6 起直接用 Lucide path 数据）。
    ///
    /// 下列图标属于 v2 §9.5 的既定清单（`every_icon_is_listed` 已锁 55 项）。3A 只用得到
    /// 外壳/控件库需要的那些；其余暂无调用点，按项用 `cfg_attr(not(test), expect(dead_code))`
    /// 豁免——测试构建里 `every_icon_is_listed` 会构造全部变体，那时 `expect` 会变成未触发。
    Displays,
    /// 控制中心「画质」：Lucide `sparkle`（单颗曲边四角星）。
    Sparkle,
    /// 控制中心「窗口」：Lucide `app-window-mac`（窗口 + 三枚标题点）。
    Window,
    /// 控制中心「交互」：Lucide `mouse`（竖药丸 + 滚轮短线）。
    Mouse,
    /// 控制中心「工具」：Lucide `wrench`（开口扳手）。
    Wrench,
    /// 全屏。
    Fullscreen,
    /// 退出远控：门框 + 右向箭头。
    Logout,
    /// 溢出「更多」：三个点。
    ///
    /// v2 已删除「更多」面板（`ControlPanelKind` 只剩 6 栏），图标本身按 01 §9.5 / 02 §8.1
    /// 的 55 项清单保留（`every_icon_is_listed` 仍覆盖它）。
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "v2 收口删掉「更多」面板；图标按清单保留")
    )]
    More,
    /// 置顶（窗口）。
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "暂无调用点：窗口置顶功能尚未实现")
    )]
    Pin,
    /// 剪贴板。
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "暂无调用点：「剪贴板自动同步」是 switch_row（无图标）"
        )
    )]
    Clipboard,
    /// 独占键盘。
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "暂无调用点：「独占键盘」是 switch_row（无图标）")
    )]
    Keyboard,
    /// 文件上传（`Download` 的镜像）。
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "暂无调用点：文件侧栏的上传入口仍是文字按钮")
    )]
    Upload,
    /// 文件夹（文件与剪贴板侧栏 / 设备行「仅传文件」）。
    Folder,
    /// 标题栏「最小化」。
    Minimize,
    /// 标题栏「最大化」。
    Maximize,
    /// 标题栏「还原」（最大化后画它）。
    Restore,
    /// 仅观看（远程页设备行）。
    Eye,
    /// 直连 / 重试 P2P。
    Link,
    /// 日志级别过滤。
    #[cfg_attr(not(test), expect(dead_code, reason = "日志页过滤在 3B 接入"))]
    Filter,
    /// 命令面板（P1，本轮不落地）。
    #[cfg_attr(not(test), expect(dead_code, reason = "命令面板是 P1，本轮不实现"))]
    Command,
    /// 命令面板「执行」。
    #[cfg_attr(not(test), expect(dead_code, reason = "命令面板是 P1，本轮不实现"))]
    Enter,
    /// 返回（镜像 `ChevronRight`）。
    #[cfg_attr(not(test), expect(dead_code, reason = "窄屏设置子导航返回在 3B 接入"))]
    ChevronLeft,
    /// 待确认接入提醒。
    #[cfg_attr(not(test), expect(dead_code, reason = "待确认角标在 3B 接入"))]
    Bell,
    /// 面板 / 侧栏拖拽把手。
    #[cfg_attr(not(test), expect(dead_code, reason = "侧栏拖拽把手在 3C 接入"))]
    Grip,
    /// 仅文件模式 / 等待首帧。
    #[cfg_attr(not(test), expect(dead_code, reason = "会话窗口等待画面在 3C 接入"))]
    ScreenOff,
}

/// 分配一枚 `size`×`size` 的图标并返回悬停响应。
pub fn icon(ui: &mut Ui, icon: Icon, size: f32, color: Color32) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    paint(ui.painter(), rect, icon, color, 1.6);
    resp
}

// ── Lucide 图标原始 path 数据（v6：顶栏图标直接采用 Lucide，不再手工近似） ──────────────
//
// 存官方 `d` 串而不是手写坐标：形状以 lucide.dev 为准，视觉才能和设计稿一致；换图标时只改
// 下面几行字符串。SVG 里的 `<rect rx>` / `<line>` 元素已按等价改写成 `d`（圆角矩形 → 弧，
// 直线 → `h`/`v`）。Lucide 采用 ISC 许可（https://lucide.dev/license）。

/// Lucide `monitor`：`<rect x=2 y=3 w=20 h=14 rx=2>` + 两条 `<line>`（支架）。
const LUCIDE_MONITOR: &[&str] = &[
    "M4 3h16a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2z",
    "M8 21h8",
    "M12 17v4",
];

/// Lucide `sparkle`：单颗曲边四角星。
const LUCIDE_SPARKLE: &[&str] = &["M11.017 2.814a1 1 0 0 1 1.966 0l1.051 5.558a2 2 0 0 0 1.594 1.594l5.558 1.051a1 1 0 0 1 0 1.966l-5.558 1.051a2 2 0 0 0-1.594 1.594l-1.051 5.558a1 1 0 0 1-1.966 0l-1.051-5.558a2 2 0 0 0-1.594-1.594l-5.558-1.051a1 1 0 0 1 0-1.966l5.558-1.051a2 2 0 0 0 1.594-1.594z"];

/// Lucide `app-window-mac`：`<rect x=2 y=4 w=20 h=16 rx=2>` + 三枚标题点（`h.01` 圆点）。
const LUCIDE_APP_WINDOW_MAC: &[&str] = &[
    "M4 4h16a2 2 0 0 1 2 2v12a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2z",
    "M6 8h.01",
    "M10 8h.01",
    "M14 8h.01",
];

/// Lucide `volume-2`：喇叭 + 两道声波。
const LUCIDE_VOLUME_2: &[&str] = &[
    "M11 4.702a.705.705 0 0 0-1.203-.498L6.413 7.587A1.4 1.4 0 0 1 5.416 8H3a1 1 0 0 0-1 1v6a1 1 0 0 0 1 1h2.416a1.4 1.4 0 0 1 .997.413l3.383 3.384A.705.705 0 0 0 11 19.298z",
    "M16 9a5 5 0 0 1 0 6",
    "M19.364 18.364a9 9 0 0 0 0-12.728",
];

/// Lucide `volume-x`：喇叭 + 叉号（静音）。
const LUCIDE_VOLUME_X: &[&str] = &[
    "M11 4.702a.7.7 0 0 0-1.203-.498L6.413 7.587A1.4 1.4 0 0 1 5.416 8H3a1 1 0 0 0-1 1v6a1 1 0 0 0 1 1h2.416a1.4 1.4 0 0 1 .997.413l3.383 3.384A.7.7 0 0 0 11 19.298z",
    "m16.5 14.5 5-5",
    "m16.5 9.5 5 5",
];

/// Lucide `mouse`：`<rect x=5 y=2 w=14 h=20 rx=7>` + 滚轮短线。
const LUCIDE_MOUSE: &[&str] = &[
    "M12 2a7 7 0 0 0-7 7v6a7 7 0 0 0 14 0V9a7 7 0 0 0-7-7z",
    "M12 6v4",
];

/// Lucide `maximize`：四角圆角括号（全屏）。
const LUCIDE_MAXIMIZE: &[&str] = &[
    "M8 3H5a2 2 0 0 0-2 2v3",
    "M21 8V5a2 2 0 0 0-2-2h-3",
    "M3 16v3a2 2 0 0 0 2 2h3",
    "M16 21h3a2 2 0 0 0 2-2v-3",
];

/// Lucide `minus`：最小化短杠。
const LUCIDE_MINUS: &[&str] = &["M5 12h14"];

/// Lucide `square`：最大化方框（`<rect x=3 y=3 w=18 h=18 rx=2>`）。
const LUCIDE_SQUARE: &[&str] = &["M5 3h14a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2z"];

/// Lucide `copy`：还原（前框 + 后框露出的上/左边）。
const LUCIDE_COPY: &[&str] = &[
    "M10 8h10a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H10a2 2 0 0 1-2-2V10a2 2 0 0 1 2-2z",
    "M4 16c-1.1 0-2-.9-2-2V4c0-1.1.9-2 2-2h10c1.1 0 2 .9 2 2",
];

/// Lucide `x`：关闭斜叉。
const LUCIDE_X: &[&str] = &["M18 6 6 18", "m6 6 12 12"];

/// Lucide `wrench`：开口扳手。
const LUCIDE_WRENCH: &[&str] = &["M14.7 6.3a1 1 0 0 0 0 1.4l1.6 1.6a1 1 0 0 0 1.4 0l3.106-3.105c.32-.322.863-.22.983.218a6 6 0 0 1-8.259 7.057l-7.91 7.91a1 1 0 0 1-2.999-3l7.91-7.91a6 6 0 0 1 7.057-8.259c.438.12.54.662.219.984z"];

/// 用 `pen` 描边一枚 Lucide 图标（`paths` 是各 SVG 元素对应的 `d` 串）。
fn stroke_lucide(pen: &Pen<'_>, paths: &[&str]) {
    for d in paths {
        stroke_d(pen, d);
    }
}

/// 描一条 SVG `d`：支持 `M/m L/l H/h V/v C/c A/a Z/z` 与隐式重复（`M18 6 6 18` 的第二组坐标
/// 按 `L` 处理）、`-.5` / `.705.705` / `5-5` 这类紧排数字。
///
/// 曲线固定 10 段、圆弧按 0.08 网格单位的步长采样成折线；每个子路径一次描边（分段画会在
/// 接缝露楔口）。开放子路径两端补圆点当圆头端帽，对齐 Lucide 的 `stroke-linecap="round"`。
fn stroke_d(pen: &Pen<'_>, d: &str) {
    let mut it = SvgPath {
        src: d.as_bytes(),
        pos: 0,
    };
    let mut cur = (0.0_f32, 0.0_f32);
    let mut start = cur;
    let mut pts: Vec<(f32, f32)> = Vec::new();
    let mut cmd = 0_u8;
    loop {
        if let Some(c) = it.next_cmd() {
            cmd = c;
        } else if cmd == 0 || !it.has_number() {
            break;
        }
        let rel = cmd.is_ascii_lowercase();
        match cmd.to_ascii_uppercase() {
            b'M' => {
                let Some(pair) = it.pair() else { break };
                let to = add(rel, cur, pair);
                flush_subpath(pen, &mut pts, false);
                cur = to;
                start = to;
                pts.push(to);
                // 后续坐标对按 lineto（相对 m 用相对 l）。
                cmd = if rel { b'l' } else { b'L' };
            }
            b'L' => {
                let Some(pair) = it.pair() else { break };
                cur = add(rel, cur, pair);
                pts.push(cur);
            }
            b'H' => {
                let Some(x) = it.number() else { break };
                cur.0 = if rel { cur.0 + x } else { x };
                pts.push(cur);
            }
            b'V' => {
                let Some(y) = it.number() else { break };
                cur.1 = if rel { cur.1 + y } else { y };
                pts.push(cur);
            }
            b'C' => {
                let (Some(b1), Some(b2), Some(end)) = (it.pair(), it.pair(), it.pair()) else {
                    break;
                };
                let end = add(rel, cur, end);
                cubic_push(&mut pts, cur, add(rel, cur, b1), add(rel, cur, b2), end, 10);
                cur = end;
            }
            b'A' => {
                let (Some(rx), Some(ry), Some(rot), Some(large), Some(sweep)) =
                    (it.number(), it.number(), it.number(), it.flag(), it.flag())
                else {
                    break;
                };
                let Some(pair) = it.pair() else { break };
                let end = add(rel, cur, pair);
                arc_push(&mut pts, cur, end, (rx, ry), rot, (large, sweep));
                cur = end;
            }
            b'Z' => {
                flush_subpath(pen, &mut pts, true);
                cur = start;
            }
            _ => break,
        }
    }
    flush_subpath(pen, &mut pts, false);
}

/// 相对坐标累加：`rel` 为真时把 `off` 加到 `base` 上。
fn add(rel: bool, base: (f32, f32), off: (f32, f32)) -> (f32, f32) {
    if rel {
        (base.0 + off.0, base.1 + off.1)
    } else {
        off
    }
}

/// 三次贝塞尔采样：把 `t ∈ (0, 1]` 的采样点追加进 `pts`（首点调用方已有）。
fn cubic_push(
    pts: &mut Vec<(f32, f32)>,
    p0: (f32, f32),
    p1: (f32, f32),
    p2: (f32, f32),
    p3: (f32, f32),
    segments: u8,
) {
    for i in 1..=segments {
        let t = f32::from(i) / f32::from(segments);
        let u = 1.0 - t;
        let w = [u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t];
        pts.push((
            w[0] * p0.0 + w[1] * p1.0 + w[2] * p2.0 + w[3] * p3.0,
            w[0] * p0.1 + w[1] * p1.1 + w[2] * p2.1 + w[3] * p3.1,
        ));
    }
}

/// 椭圆弧采样（SVG 端点参数 → 圆心参数，规范 F.6.5）：`radii` 为 `(rx, ry)`，`rot_deg` 是 x 轴
/// 旋转角，`flags` 为 `(large_arc, sweep)`；采样点（末点除外）追加进 `pts`。
fn arc_push(
    pts: &mut Vec<(f32, f32)>,
    from: (f32, f32),
    to: (f32, f32),
    radii: (f32, f32),
    rot_deg: f32,
    flags: (bool, bool),
) {
    let (mut rx, mut ry) = (radii.0.abs(), radii.1.abs());
    let (large, sweep) = flags;
    if (to.0 - from.0).abs() < 1e-4 && (to.1 - from.1).abs() < 1e-4 {
        return;
    }
    if rx < 1e-4 || ry < 1e-4 {
        pts.push(to);
        return;
    }
    let (sin_p, cos_p) = rot_deg.to_radians().sin_cos();
    let dx = (from.0 - to.0) / 2.0;
    let dy = (from.1 - to.1) / 2.0;
    let x1 = cos_p * dx + sin_p * dy;
    let y1 = -sin_p * dx + cos_p * dy;
    let lam = x1 * x1 / (rx * rx) + y1 * y1 / (ry * ry);
    if lam > 1.0 {
        let scale = lam.sqrt();
        rx *= scale;
        ry *= scale;
    }
    let (rx2, ry2) = (rx * rx, ry * ry);
    let num = (rx2 * ry2 - rx2 * y1 * y1 - ry2 * x1 * x1).max(0.0);
    let den = rx2 * y1 * y1 + ry2 * x1 * x1;
    let mut coef = if den > 0.0 { (num / den).sqrt() } else { 0.0 };
    if large == sweep {
        coef = -coef;
    }
    let cxp = coef * rx * y1 / ry;
    let cyp = -coef * ry * x1 / rx;
    let cx = cos_p * cxp - sin_p * cyp + from.0.midpoint(to.0);
    let cy = sin_p * cxp + cos_p * cyp + from.1.midpoint(to.1);
    let a0 = ((y1 - cyp) / ry).atan2((x1 - cxp) / rx);
    let ux = (x1 - cxp) / rx;
    let uy = (y1 - cyp) / ry;
    let vx = (-x1 - cxp) / rx;
    let vy = (-y1 - cyp) / ry;
    let mut da = (ux * vy - uy * vx).atan2(ux * vx + uy * vy);
    if sweep && da < 0.0 {
        da += std::f32::consts::TAU;
    } else if !sweep && da > 0.0 {
        da -= std::f32::consts::TAU;
    }
    // 步数按最大半径的弧长估（每步 ≈ 0.08 网格单位），2..=24。
    let steps = ((da.abs() * rx.max(ry) / 0.08).ceil() as usize).clamp(2, 24);
    for i in 1..=steps {
        let a = a0 + da * (i as f32) / (steps as f32);
        let (sin_a, cos_a) = a.sin_cos();
        let ex = rx * cos_a;
        let ey = ry * sin_a;
        pts.push((cx + cos_p * ex - sin_p * ey, cy + sin_p * ex + cos_p * ey));
    }
}

/// 描边一条已采样的子路径：所有点几乎重合 = Lucide 的「点」（如 `M6 8h.01`，圆头端帽把它画成
/// 直径 = 线宽的圆点）；否则描折线，开放子路径两端补圆点（等价 round linecap）。
fn flush_subpath(pen: &Pen<'_>, pts: &mut Vec<(f32, f32)>, closed: bool) {
    let Some(&first) = pts.first() else { return };
    if pts.len() < 2 {
        pts.clear();
        return;
    }
    let scattered = pts
        .iter()
        .any(|p| (p.0 - first.0).abs() > 0.05 || (p.1 - first.1).abs() > 0.05);
    if scattered {
        if closed {
            pen.closed_line(pts);
        } else {
            pen.line(pts);
            let last = pts.last().copied().unwrap_or(first);
            pen.dot(first.0, first.1, pen.width * 0.5);
            pen.dot(last.0, last.1, pen.width * 0.5);
        }
    } else {
        pen.dot(first.0, first.1, pen.width * 0.5);
    }
    pts.clear();
}

/// SVG `d` 串的字节级扫描游标（Lucide 路径全是 ASCII）。
struct SvgPath<'a> {
    src: &'a [u8],
    pos: usize,
}

impl SvgPath<'_> {
    /// 跳过空白与逗号分隔符。
    fn skip_sep(&mut self) {
        while let Some(&c) = self.src.get(self.pos) {
            if matches!(c, b' ' | b',' | b'\n' | b'\r' | b'\t') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    /// 读下一个指令字母（跳过分隔符；不是字母就保持游标不动返回 `None`）。
    fn next_cmd(&mut self) -> Option<u8> {
        self.skip_sep();
        match self.src.get(self.pos) {
            Some(&c) if c.is_ascii_alphabetic() => {
                self.pos += 1;
                Some(c)
            }
            _ => None,
        }
    }

    /// 下一个非分隔字符是否还能组成数字（决定隐式重复是否继续）。
    fn has_number(&mut self) -> bool {
        self.skip_sep();
        matches!(
            self.src.get(self.pos),
            Some(b'0'..=b'9' | b'-' | b'+' | b'.')
        )
    }

    /// 读一个数字（容忍 `-.5`、`.705.705`、`5-5` 这种紧排写法）。
    fn number(&mut self) -> Option<f32> {
        self.skip_sep();
        let start = self.pos;
        let (mut dot, mut digit, mut exp) = (false, false, false);
        while let Some(&c) = self.src.get(self.pos) {
            match c {
                b'0'..=b'9' => {
                    digit = true;
                    self.pos += 1;
                }
                b'.' if !dot && !exp => {
                    dot = true;
                    self.pos += 1;
                }
                b'-' | b'+' if self.pos == start || exp => self.pos += 1,
                b'e' | b'E' if digit && !exp => {
                    exp = true;
                    self.pos += 1;
                }
                _ => break,
            }
        }
        if !digit {
            self.pos = start;
            return None;
        }
        let text = std::str::from_utf8(self.src.get(start..self.pos)?).ok()?;
        text.parse::<f32>().ok()
    }

    /// 读一对坐标（`x y`）。
    fn pair(&mut self) -> Option<(f32, f32)> {
        Some((self.number()?, self.number()?))
    }

    /// 读一个圆弧标志位（`0` / `1`，允许和相邻数字紧排）。
    fn flag(&mut self) -> Option<bool> {
        self.skip_sep();
        match self.src.get(self.pos) {
            Some(b'0') => {
                self.pos += 1;
                Some(false)
            }
            Some(b'1') => {
                self.pos += 1;
                Some(true)
            }
            _ => None,
        }
    }
}

/// 在 `rect` 内绘制图标（按短边等比缩放，居中）。
#[expect(
    clippy::too_many_lines,
    reason = "一张图标查找表：每个分支只画一个图标，拆开反而让「新增图标」要改多处"
)]
pub fn paint(painter: &Painter, rect: Rect, icon: Icon, color: Color32, width: f32) {
    let side = rect.width().min(rect.height());
    let k = side / 24.0;
    let origin = rect.center() - Vec2::splat(12.0 * k);
    let pen = Pen {
        painter,
        origin,
        k,
        color,
        width,
    };
    match icon {
        Icon::Pulse => pen.line(&[
            (2.0, 12.0),
            (6.5, 12.0),
            (9.0, 5.5),
            (13.0, 18.5),
            (16.0, 9.0),
            (18.5, 12.0),
            (22.0, 12.0),
        ]),
        Icon::Route => {
            pen.circle(4.5, 12.0, 2.3);
            pen.circle(19.5, 5.5, 2.3);
            pen.circle(19.5, 18.5, 2.3);
            pen.line(&[(6.8, 12.0), (10.5, 12.0)]);
            pen.cubic((10.5, 12.0), (14.0, 12.0), (13.0, 5.5), (17.2, 5.5));
            pen.cubic((10.5, 12.0), (14.0, 12.0), (13.0, 18.5), (17.2, 18.5));
        }
        Icon::Monitor | Icon::Displays => stroke_lucide(&pen, LUCIDE_MONITOR),
        Icon::Settings => {
            pen.circle(12.0, 12.0, 3.1);
            for i in 0..8 {
                let angle = std::f32::consts::TAU * (i as f32) / 8.0 + std::f32::consts::FRAC_PI_8;
                let inner = 5.3;
                let outer = 7.4;
                pen.line(&[
                    (12.0 + angle.cos() * inner, 12.0 + angle.sin() * inner),
                    (12.0 + angle.cos() * outer, 12.0 + angle.sin() * outer),
                ]);
            }
        }
        Icon::List => {
            for y in [6.0_f32, 12.0, 18.0] {
                pen.dot(4.5, y, 1.0);
                pen.line(&[(7.5, y), (20.5, y)]);
            }
        }
        Icon::Search => {
            pen.circle(10.5, 10.5, 6.2);
            pen.line(&[(15.2, 15.2), (21.0, 21.0)]);
        }
        Icon::Sun => {
            pen.circle(12.0, 12.0, 3.8);
            for i in 0..8 {
                let angle = std::f32::consts::TAU * (i as f32) / 8.0;
                pen.line(&[
                    (12.0 + angle.cos() * 6.2, 12.0 + angle.sin() * 6.2),
                    (12.0 + angle.cos() * 8.8, 12.0 + angle.sin() * 8.8),
                ]);
            }
        }
        Icon::Moon => {
            pen.circle(12.0, 12.0, 7.5);
            // 右半边填实：用半圆多边形表达「明暗对比」。
            let mut points = Vec::with_capacity(20);
            for i in 0..=16 {
                let angle = -std::f32::consts::FRAC_PI_2 + std::f32::consts::PI * (i as f32) / 16.0;
                points.push(pen.p(12.0 + angle.cos() * 7.5, 12.0 + angle.sin() * 7.5));
            }
            pen.painter
                .add(egui::Shape::convex_polygon(points, color, Stroke::NONE));
        }
        Icon::ChevronDown => pen.line(&[(6.5, 9.5), (12.0, 15.0), (17.5, 9.5)]),
        Icon::ChevronRight => pen.line(&[(9.5, 6.5), (15.0, 12.0), (9.5, 17.5)]),
        Icon::ChevronUp => pen.line(&[(6.5, 14.5), (12.0, 9.0), (17.5, 14.5)]),
        Icon::Warning => {
            pen.closed_line(&[(12.0, 3.2), (21.5, 20.0), (2.5, 20.0)]);
            pen.line(&[(12.0, 9.0), (12.0, 14.0)]);
            pen.dot(12.0, 17.0, 1.1);
        }
        Icon::Check => pen.line(&[(4.8, 12.6), (9.8, 17.4), (19.2, 6.8)]),
        Icon::Close => stroke_lucide(&pen, LUCIDE_X),
        Icon::Play => {
            pen.painter.add(egui::Shape::convex_polygon(
                vec![pen.p(8.0, 4.8), pen.p(19.5, 12.0), pen.p(8.0, 19.2)],
                color,
                Stroke::NONE,
            ));
        }
        Icon::Stop => {
            pen.painter.rect_filled(
                Rect::from_min_max(pen.p(6.0, 6.0), pen.p(18.0, 18.0)),
                egui::CornerRadius::same(2),
                color,
            );
        }
        Icon::Refresh => {
            pen.arc(12.0, 12.0, 7.2, -0.9, 4.2);
            let tip = (12.0 + 7.2 * 4.2_f32.cos(), 12.0 + 7.2 * 4.2_f32.sin());
            pen.line(&[tip, (tip.0 + 0.2, tip.1 - 4.0)]);
            pen.line(&[tip, (tip.0 - 4.0, tip.1 - 0.4)]);
        }
        Icon::Shield => {
            pen.closed_line(&[(12.0, 2.8), (20.0, 5.6), (20.0, 11.8)]);
            pen.line(&[(20.0, 11.8), (12.0, 21.2)]);
            pen.line(&[(12.0, 21.2), (4.0, 11.8), (4.0, 5.6), (12.0, 2.8)]);
            pen.line(&[(8.5, 11.6), (11.0, 14.2), (15.6, 8.8)]);
        }
        Icon::Clock => {
            pen.circle(12.0, 12.0, 8.2);
            pen.line(&[(12.0, 6.6), (12.0, 12.2), (16.2, 14.4)]);
        }
        Icon::Download => {
            pen.line(&[(12.0, 3.0), (12.0, 15.0)]);
            pen.line(&[(7.2, 10.4), (12.0, 15.2), (16.8, 10.4)]);
            pen.line(&[(4.0, 19.5), (20.0, 19.5)]);
        }
        Icon::Trash => {
            pen.line(&[(4.0, 6.8), (20.0, 6.8)]);
            pen.line(&[(9.0, 3.6), (15.0, 3.6)]);
            pen.line(&[(6.2, 6.8), (7.2, 21.0), (16.8, 21.0), (17.8, 6.8)]);
            pen.line(&[(10.0, 10.2), (10.4, 17.6)]);
            pen.line(&[(14.0, 10.2), (13.6, 17.6)]);
        }
        Icon::Copy => {
            pen.rounded_rect(8.0, 8.0, 20.0, 20.0, 2.0);
            pen.line(&[(4.0, 16.0), (4.0, 4.0), (16.0, 4.0)]);
        }
        Icon::Lock => {
            pen.rounded_rect(5.0, 10.8, 19.0, 21.0, 2.0);
            pen.arc(12.0, 10.8, 4.8, std::f32::consts::PI, std::f32::consts::TAU);
            pen.dot(12.0, 15.8, 1.1);
        }
        Icon::Info => {
            pen.circle(12.0, 12.0, 8.2);
            pen.line(&[(12.0, 10.6), (12.0, 16.4)]);
            pen.dot(12.0, 7.6, 1.1);
        }
        Icon::Server => {
            pen.rounded_rect(3.0, 3.6, 21.0, 9.6, 1.8);
            pen.rounded_rect(3.0, 12.4, 21.0, 18.4, 1.8);
            pen.dot(6.4, 6.6, 0.9);
            pen.dot(6.4, 15.4, 0.9);
            pen.line(&[(10.0, 6.6), (17.6, 6.6)]);
            pen.line(&[(10.0, 15.4), (17.6, 15.4)]);
        }
        Icon::Gauge => {
            pen.arc(12.0, 15.0, 8.0, std::f32::consts::PI, std::f32::consts::TAU);
            pen.line(&[(12.0, 15.0), (16.8, 8.8)]);
            pen.dot(12.0, 15.0, 1.2);
        }
        Icon::Speaker => stroke_lucide(&pen, LUCIDE_VOLUME_2),
        Icon::SpeakerMuted => stroke_lucide(&pen, LUCIDE_VOLUME_X),
        Icon::Star => {
            // 五角星：外顶点半径 8.6、内凹点半径 3.8，从正上方开始交替。
            let mut points = Vec::with_capacity(10);
            for i in 0..10 {
                let radius = if i % 2 == 0 { 8.6 } else { 3.8 };
                let angle = -std::f32::consts::FRAC_PI_2 + std::f32::consts::PI * (i as f32) / 5.0;
                points.push((12.0 + angle.cos() * radius, 12.0 + angle.sin() * radius));
            }
            pen.closed_line(&points);
        }
        Icon::Switch => {
            // 上排向右（→），下排向左（←）：表达「在多个会话之间来回切」。
            pen.line(&[(4.0, 8.6), (20.0, 8.6)]);
            pen.line(&[(16.4, 5.0), (20.0, 8.6), (16.4, 12.2)]);
            pen.line(&[(20.0, 15.4), (4.0, 15.4)]);
            pen.line(&[(7.6, 11.8), (4.0, 15.4), (7.6, 19.0)]);
        }
        Icon::Sparkle => stroke_lucide(&pen, LUCIDE_SPARKLE),
        Icon::Window => stroke_lucide(&pen, LUCIDE_APP_WINDOW_MAC),
        Icon::Mouse => stroke_lucide(&pen, LUCIDE_MOUSE),
        Icon::Wrench => stroke_lucide(&pen, LUCIDE_WRENCH),
        Icon::Fullscreen => stroke_lucide(&pen, LUCIDE_MAXIMIZE),
        Icon::Logout => {
            // 门框（左侧开口）+ 右向箭头：退出远控是「离开这扇门」。
            pen.line(&[(11.0, 4.0), (4.0, 4.0), (4.0, 20.0), (11.0, 20.0)]);
            pen.line(&[(10.5, 12.0), (20.0, 12.0)]);
            pen.line(&[(16.4, 8.4), (20.0, 12.0), (16.4, 15.6)]);
        }
        Icon::More => {
            for x in [6.0_f32, 12.0, 18.0] {
                pen.dot(x, 12.0, 1.4);
            }
        }
        Icon::Pin => {
            // 钉头（上宽下窄的梯形）+ 针身。
            pen.closed_line(&[(7.6, 3.6), (16.4, 3.6), (14.2, 9.4), (9.8, 9.4)]);
            pen.line(&[(12.0, 9.4), (12.0, 20.4)]);
        }
        Icon::Clipboard => {
            // 剪贴板：板面 + 顶部夹子 + 两行内容线。
            pen.rounded_rect(5.0, 5.5, 19.0, 21.0, 2.0);
            pen.rounded_rect(9.0, 3.0, 15.0, 7.5, 1.4);
            pen.line(&[(8.5, 11.8), (15.5, 11.8)]);
            pen.line(&[(8.5, 15.6), (15.5, 15.6)]);
        }
        Icon::Keyboard => {
            // 键盘：外框 + 两行三列按键 + 空格线。
            pen.rounded_rect(2.5, 6.5, 21.5, 18.5, 2.0);
            for y in [10.4_f32, 13.6] {
                for x in [6.8_f32, 12.0, 17.2] {
                    pen.dot(x, y, 0.85);
                }
            }
            pen.line(&[(8.6, 16.4), (15.4, 16.4)]);
        }
        Icon::Upload => {
            // 与 `Download` 同构、箭头朝上。
            pen.line(&[(12.0, 15.0), (12.0, 3.0)]);
            pen.line(&[(7.2, 7.6), (12.0, 2.8), (16.8, 7.6)]);
            pen.line(&[(4.0, 19.5), (20.0, 19.5)]);
        }
        Icon::Folder => {
            // 文件夹：外轮廓 + 左上标签（3,6 → 9,6 → 11,8.5）。
            pen.line(&[
                (3.0, 19.0),
                (3.0, 6.0),
                (9.0, 6.0),
                (11.0, 8.6),
                (21.0, 8.6),
                (21.0, 19.0),
                (3.0, 19.0),
            ]);
        }
        Icon::Minimize => stroke_lucide(&pen, LUCIDE_MINUS),
        Icon::Maximize => stroke_lucide(&pen, LUCIDE_SQUARE),
        Icon::Restore => stroke_lucide(&pen, LUCIDE_COPY),
        Icon::Eye => {
            // 上弧 (4,12)–(12,~7)–(20,12) + 下弧对称 + 瞳孔。
            pen.cubic((4.0, 12.0), (7.0, 5.5), (17.0, 5.5), (20.0, 12.0));
            pen.cubic((20.0, 12.0), (17.0, 18.5), (7.0, 18.5), (4.0, 12.0));
            pen.circle(12.0, 12.0, 2.4);
        }
        Icon::Link => {
            // 两节链环：两个环 + 中间一段斜连线。
            pen.circle(8.6, 15.4, 3.0);
            pen.circle(15.4, 8.6, 3.0);
            pen.line(&[(10.7, 13.3), (13.3, 10.7)]);
        }
        Icon::Filter => {
            // 漏斗：上横 → 两条斜边 → 收窄的柄。
            pen.line(&[(5.0, 6.0), (19.0, 6.0)]);
            pen.line(&[(19.0, 6.0), (13.6, 12.4)]);
            pen.line(&[(13.6, 12.4), (13.6, 18.2)]);
            pen.line(&[(13.6, 18.2), (10.4, 18.2)]);
            pen.line(&[(10.4, 18.2), (10.4, 12.4)]);
            pen.line(&[(10.4, 12.4), (5.0, 6.0)]);
        }
        Icon::Command => {
            // ⌘：中心方 + 四角 3/4 圆弧。
            pen.rounded_rect(9.0, 9.0, 15.0, 15.0, 1.2);
            let tau = std::f32::consts::TAU;
            pen.arc(6.8, 6.8, 2.2, 0.0, tau * 0.75);
            pen.arc(
                17.2,
                6.8,
                2.2,
                std::f32::consts::FRAC_PI_2,
                std::f32::consts::FRAC_PI_2 + tau * 0.75,
            );
            pen.arc(
                17.2,
                17.2,
                2.2,
                std::f32::consts::PI,
                std::f32::consts::PI + tau * 0.75,
            );
            pen.arc(
                6.8,
                17.2,
                2.2,
                std::f32::consts::PI * 1.5,
                std::f32::consts::PI * 1.5 + tau * 0.75,
            );
        }
        Icon::Enter => {
            // 回车折线：上 → 下 → 左 + 左向箭头。
            pen.line(&[(18.0, 6.0), (18.0, 13.0), (7.0, 13.0)]);
            pen.line(&[(10.5, 9.5), (7.0, 13.0), (10.5, 16.5)]);
        }
        Icon::ChevronLeft => pen.line(&[(14.5, 6.5), (9.0, 12.0), (14.5, 17.5)]),
        Icon::Bell => {
            // 铃体：顶钮 + 上弧 + 下摆 + 铃舌。
            pen.dot(12.0, 4.8, 1.1);
            pen.cubic((7.0, 16.0), (8.2, 8.6), (15.8, 8.6), (17.0, 16.0));
            pen.line(&[(6.2, 16.0), (17.8, 16.0)]);
            pen.cubic((10.4, 18.6), (11.2, 19.2), (12.8, 19.2), (13.6, 18.6));
        }
        Icon::Grip => {
            for y in [7.0_f32, 12.0, 17.0] {
                pen.dot(9.5, y, 1.35);
                pen.dot(14.5, y, 1.35);
            }
        }
        Icon::ScreenOff => {
            // 显示器框 + 支架 + 斜杠（斜杠断两段，避免与框线糊在一起）。
            pen.rounded_rect(4.5, 4.5, 19.5, 15.5, 2.0);
            pen.line(&[(12.0, 15.5), (12.0, 19.5)]);
            pen.line(&[(8.5, 19.5), (15.5, 19.5)]);
            pen.line(&[(5.2, 18.8), (10.6, 13.4)]);
            pen.line(&[(13.4, 10.6), (18.8, 5.2)]);
        }
    }
}

/// 应用品牌标记：圆角方底（品牌渐变 `brand_from → brand_to`）+ 双向箭头（隧道）。
pub fn app_mark(ui: &mut Ui, size: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    let p = crate::ui::theme::palette(ui.style());
    let painter = ui.painter();
    // 圆角 0.26·size（v2 §9.5：24 → 6、28 → 7）；渐变只允许出现在 app mark 与空状态插画底。
    crate::ui::theme::brand_fill(painter, rect, size * 0.26, p.brand_from, p.brand_to, None);
    let k = size / 24.0;
    let origin = rect.min + (rect.size() - Vec2::splat(size)) / 2.0;
    let pen = Pen {
        painter,
        origin,
        k,
        color: p.on_accent,
        width: 1.8,
    };
    // ⇄：上箭头向右、下箭头向左。
    pen.line(&[(5.5, 9.0), (17.0, 9.0)]);
    pen.line(&[(14.0, 6.2), (17.0, 9.0), (14.0, 11.8)]);
    pen.line(&[(18.5, 15.0), (7.0, 15.0)]);
    pen.line(&[(10.0, 12.2), (7.0, 15.0), (10.0, 17.8)]);
}

/// 标题字体（有 semibold 字体时用它，否则回退正文字体）。
pub fn heading_font(size: f32) -> FontId {
    FontId::new(size, crate::fonts::heading_family())
}

/// 内部画笔：把 24×24 设计坐标映射到目标矩形。
struct Pen<'a> {
    painter: &'a Painter,
    origin: Pos2,
    k: f32,
    color: Color32,
    width: f32,
}

impl Pen<'_> {
    fn p(&self, x: f32, y: f32) -> Pos2 {
        self.origin + Vec2::new(x, y) * self.k
    }

    fn stroke(&self) -> Stroke {
        Stroke::new(self.width * self.k, self.color)
    }

    fn line(&self, points: &[(f32, f32)]) {
        let points: Vec<Pos2> = points.iter().map(|&(x, y)| self.p(x, y)).collect();
        self.painter
            .add(egui::epaint::PathShape::line(points, self.stroke()));
    }

    fn closed_line(&self, points: &[(f32, f32)]) {
        let points: Vec<Pos2> = points.iter().map(|&(x, y)| self.p(x, y)).collect();
        self.painter
            .add(egui::epaint::PathShape::closed_line(points, self.stroke()));
    }

    fn circle(&self, x: f32, y: f32, r: f32) {
        self.painter
            .circle_stroke(self.p(x, y), r * self.k, self.stroke());
    }

    fn dot(&self, x: f32, y: f32, r: f32) {
        self.painter
            .circle_filled(self.p(x, y), r * self.k, self.color);
    }

    fn rounded_rect(&self, x0: f32, y0: f32, x1: f32, y1: f32, r: f32) {
        let rect = Rect::from_min_max(self.p(x0, y0), self.p(x1, y1));
        self.painter.rect_stroke(
            rect,
            egui::CornerRadius::same((r * self.k).round() as u8),
            self.stroke(),
            egui::StrokeKind::Inside,
        );
    }

    fn cubic(&self, a: (f32, f32), b: (f32, f32), c: (f32, f32), d: (f32, f32)) {
        self.painter
            .add(egui::epaint::CubicBezierShape::from_points_stroke(
                [
                    self.p(a.0, a.1),
                    self.p(b.0, b.1),
                    self.p(c.0, c.1),
                    self.p(d.0, d.1),
                ],
                false,
                Color32::TRANSPARENT,
                self.stroke(),
            ));
    }

    fn arc(&self, cx: f32, cy: f32, r: f32, start: f32, end: f32) {
        let segments = 24;
        let points: Vec<Pos2> = (0..=segments)
            .map(|i| {
                let t = start + (end - start) * (i as f32) / (segments as f32);
                self.p(cx + r * t.cos(), cy + r * t.sin())
            })
            .collect();
        self.painter
            .add(egui::epaint::PathShape::line(points, self.stroke()));
    }
}

#[cfg(test)]
mod tests {
    //! 图标是纯绘制，没有可断言的几何结果；这里只钉住「枚举覆盖了全部分支」——
    //! 以后新增变体却忘记在 `paint` 里处理会直接编译失败（match 穷尽性），这条测试
    //! 负责提醒作者同步补测试清单。

    use super::Icon;

    #[test]
    fn every_icon_is_listed() {
        // 与 `Icon` 枚举一一对应；新增/删除图标时在这里同步。
        let icons = [
            Icon::Pulse,
            Icon::Route,
            Icon::Monitor,
            Icon::Settings,
            Icon::List,
            Icon::Search,
            Icon::Sun,
            Icon::Moon,
            Icon::ChevronDown,
            Icon::ChevronRight,
            Icon::ChevronUp,
            Icon::Warning,
            Icon::Check,
            Icon::Close,
            Icon::Play,
            Icon::Stop,
            Icon::Refresh,
            Icon::Shield,
            Icon::Clock,
            Icon::Download,
            Icon::Trash,
            Icon::Copy,
            Icon::Lock,
            Icon::Info,
            Icon::Server,
            Icon::Gauge,
            Icon::Speaker,
            Icon::SpeakerMuted,
            Icon::Star,
            Icon::Switch,
            Icon::Displays,
            Icon::Sparkle,
            Icon::Window,
            Icon::Mouse,
            Icon::Wrench,
            Icon::Fullscreen,
            Icon::Logout,
            Icon::More,
            Icon::Pin,
            Icon::Clipboard,
            Icon::Keyboard,
            Icon::Upload,
            Icon::Folder,
            Icon::Minimize,
            Icon::Maximize,
            Icon::Restore,
            Icon::Eye,
            Icon::Link,
            Icon::Filter,
            Icon::Command,
            Icon::Enter,
            Icon::ChevronLeft,
            Icon::Bell,
            Icon::Grip,
            Icon::ScreenOff,
        ];
        assert_eq!(icons.len(), 55);
    }
}
