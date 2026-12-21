//! 会话视图的纯换算辅助：帧数据校验与 RGBA 转换（含各平台 NV12 CPU 回退）、坐标缩放与
//! 光标图标映射、独占键盘退出组合键判定。

use rust_tunnel_remote::screen::CursorShape;
use rust_tunnel_remote::{DecodedFrame, DecodedNv12};

/// 校验整帧像素数据是否自洽，返回 `(宽像素, 高像素)`；不合法时 `None`。
///
/// 两种合法形状：RGBA（`rgba.len() == w*h*4`）或紧包 NV12（`y == w*h` 且 `uv == w*h/2`）。
pub(super) fn valid_frame_dims(frame: &DecodedFrame) -> Option<(usize, usize)> {
    let (pixel_w, pixel_h) = (
        usize::try_from(frame.width).ok()?,
        usize::try_from(frame.height).ok()?,
    );
    if pixel_w == 0 || pixel_h == 0 {
        return None;
    }
    if let Some(nv12) = &frame.nv12 {
        let pixels = pixel_w.checked_mul(pixel_h)?;
        return (nv12.y.len() == pixels && nv12.uv.len() == pixels / 2)
            .then_some((pixel_w, pixel_h));
    }
    let expected = pixel_w.checked_mul(pixel_h)?.checked_mul(4)?;
    (frame.rgba.len() == expected).then_some((pixel_w, pixel_h))
}

/// 把一帧解码结果转成 egui 可直接上传的 RGBA 图像；转换失败时返回 `None`。
pub(super) fn frame_to_image(
    frame: &DecodedFrame,
    pixel_w: usize,
    pixel_h: usize,
) -> Option<egui::ColorImage> {
    if let Some(nv12) = &frame.nv12 {
        return nv12_to_color_image(nv12, frame.width, frame.height, pixel_w, pixel_h);
    }
    Some(egui::ColorImage::from_rgba_unmultiplied(
        [pixel_w, pixel_h],
        &frame.rgba,
    ))
}

/// Windows：用 `win-video` 的 CPU 回退把 NV12 转成 RGBA（过渡路径，阶段 1b 换 GPU 着色器）。
#[cfg(target_os = "windows")]
pub(super) fn nv12_to_color_image(
    nv12: &DecodedNv12,
    width: u32,
    height: u32,
    pixel_w: usize,
    pixel_h: usize,
) -> Option<egui::ColorImage> {
    match rust_tunnel_win_video::decode::nv12_to_rgba(&nv12.y, &nv12.uv, width, height) {
        Ok(rgba) => Some(egui::ColorImage::from_rgba_unmultiplied(
            [pixel_w, pixel_h],
            &rgba,
        )),
        Err(err) => {
            tracing::warn!(error = %err, "NV12→RGBA 转换失败，丢弃该帧");
            None
        }
    }
}

/// macOS：VideoToolbox 的 H.264/H.265 解码输出是 NV12；Glow 回退时用
/// `mac-video` 的 BT.709 limited CPU 转换，避免整帧被丢弃。
#[cfg(target_os = "macos")]
pub(super) fn nv12_to_color_image(
    nv12: &DecodedNv12,
    width: u32,
    height: u32,
    pixel_w: usize,
    pixel_h: usize,
) -> Option<egui::ColorImage> {
    match rust_tunnel_mac_video::color::nv12_limited_to_rgba(&nv12.y, &nv12.uv, width, height) {
        Ok(rgba) => Some(egui::ColorImage::from_rgba_unmultiplied(
            [pixel_w, pixel_h],
            &rgba,
        )),
        Err(err) => {
            tracing::warn!(error = %err, "NV12→RGBA 转换失败，丢弃该帧");
            None
        }
    }
}

/// 其余平台不会收到 NV12（VP9 恒为 RGBA），保留一个安全分支让编译通过。
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
pub(super) fn nv12_to_color_image(
    _nv12: &DecodedNv12,
    _width: u32,
    _height: u32,
    _pixel_w: usize,
    _pixel_h: usize,
) -> Option<egui::ColorImage> {
    tracing::warn!("收到 NV12 帧，但当前平台没有 CPU 回退转换；丢弃该帧");
    None
}

/// 把窗口内偏移按比例映射到远程像素坐标（有界，非负）。
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "屏幕像素坐标有界且非负，远小于 u32/i32 上限"
)]
pub(super) fn scale_axis(offset: f32, extent: f32, max: u32) -> i32 {
    if extent <= 0.0 {
        return 0;
    }
    let fraction = (offset / extent).clamp(0.0, 1.0);
    (fraction * max as f32).round() as i32
}

/// 远端光标形状 → egui 光标图标（纯函数，单测覆盖全部变体）。
///
/// 语义由用户拍板：
/// - `None`（对端平台不支持/还没收到）、[`CursorShape::Unknown`]（自定义光标）、
///   [`CursorShape::UpArrow`] 与 [`CursorShape::Hidden`]（远端隐藏光标）**一律显示默认箭头**；
/// - 其余形状按语义一一对应。
pub(super) fn cursor_icon(shape: Option<CursorShape>) -> egui::CursorIcon {
    use egui::CursorIcon as Icon;
    match shape {
        None
        | Some(
            CursorShape::Arrow | CursorShape::Unknown | CursorShape::UpArrow | CursorShape::Hidden,
        ) => Icon::Default,
        Some(CursorShape::IBeam) => Icon::Text,
        Some(CursorShape::Hand) => Icon::PointingHand,
        Some(CursorShape::Crosshair) => Icon::Crosshair,
        Some(CursorShape::Wait) => Icon::Wait,
        Some(CursorShape::AppStarting) => Icon::Progress,
        Some(CursorShape::Help) => Icon::Help,
        Some(CursorShape::SizeNS) => Icon::ResizeVertical,
        Some(CursorShape::SizeWE) => Icon::ResizeHorizontal,
        Some(CursorShape::SizeNWSE) => Icon::ResizeNwSe,
        Some(CursorShape::SizeNESW) => Icon::ResizeNeSw,
        Some(CursorShape::SizeAll) => Icon::Move,
        Some(CursorShape::No) => Icon::NotAllowed,
    }
}

/// 独占键盘的退出组合键是否本帧按下：`Ctrl/Cmd + Alt + Shift + K`。
///
/// 之所以要一个**专门**的退出组合键：独占键盘会把除它之外的所有键盘事件（含本端快捷键）都发给
/// 远端，用户若没有一条本端通道就再也退不出来了。用四键组合是为了几乎不可能与远端应用冲突。
pub(super) fn exit_combo_pressed(ctx: &egui::Context) -> bool {
    ctx.input(|i| {
        (i.modifiers.ctrl || i.modifiers.command)
            && i.modifiers.alt
            && i.modifiers.shift
            && i.key_pressed(egui::Key::K)
    })
}
