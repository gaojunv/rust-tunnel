//! 紧包 NV12 矩形 → 紧包 RGBA8（BT.709 limited）的 CPU 侧转换（纯逻辑，主机可单测）。
//!
//! # 为什么需要它
//!
//! 安卓硬解 Surface 模式下，整帧只存在于 `SurfaceTexture` 的 OES 纹理里、不可寻址写；
//! 补丁模式要把当前帧落成一张可被矩形覆写的持久 `GL_RGBA8` 合成纹理（GL 侧见
//! `render::gl`）。补丁矩形是紧包 NV12，CPU 先在侧转成 RGBA8 再用
//! `glTexSubImage2D` 写入合成纹理对应子区域——省掉 scratch Y/UV 纹理与一整套 FBO 着色器。
//!
//! # 与着色器同源
//!
//! 公式与 `render::gl` 的 `NV12_FRAGMENT_SHADER` **逐项一致**（BT.709 limited：
//! `y=(Y-16)/219`、`u=(U-128)/224`、`v=(V-128)/224`，`r=y+1.5748v`、
//! `g=y-0.1873u-0.4681v`、`b=y+1.8556u`，clamp 到 `[0,1]` 后 ×255 四舍五入，A=255）。
//! 两处必须同步修改：任何一项不一致都会让补丁矩形与 OES 快照基底出现色差接缝。
//!
//! # 数据布局
//!
//! 紧包 NV12：`Y(w*h) ‖ UV(w*h/2)`，UV 交织（每 2×2 个 luma 像素共享一对 `(U,V)`，
//! UV 每行 `w` 字节、共 `h/2` 行）；输出紧包 RGBA8：`w*h*4` 字节，自顶向下。

/// 把紧包 NV12 矩形转换为紧包 RGBA8（`w*h*4` 字节）。
///
/// `width`/`height` 必须为正偶数且 `nv12.len() == width*height*3/2`，否则返回 `None`
/// （调用方据此丢弃整批补丁，一字节都不写）。色彩按 BT.709 limited 换算，与
/// `NV12_FRAGMENT_SHADER` 逐项一致，alpha 恒为 255。溢出用 `checked_*` 判定，不 panic。
#[must_use]
pub(crate) fn nv12_rect_to_rgba(nv12: &[u8], width: usize, height: usize) -> Option<Vec<u8>> {
    if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return None;
    }
    let pixels = width.checked_mul(height)?;
    let uv_len = pixels / 2;
    if nv12.len() != pixels.checked_add(uv_len)? {
        return None;
    }
    let (y_plane, uv_plane) = nv12.split_at(pixels);
    let mut rgba = Vec::with_capacity(pixels.checked_mul(4)?);
    for row in 0..height {
        let y_row = &y_plane[row * width..(row + 1) * width];
        // 每两行 luma 共享一行 UV；UV 行宽与 luma 相同（`width/2` 对 × 2 字节）。
        let uv_row = &uv_plane[(row / 2) * width..(row / 2 + 1) * width];
        for (col, &luma) in y_row.iter().enumerate() {
            let uv_col = col & !1;
            let u_raw = uv_row[uv_col];
            let v_raw = uv_row[uv_col + 1];
            let y_norm = (f32::from(luma) - 16.0) / 219.0;
            let u_norm = (f32::from(u_raw) - 128.0) / 224.0;
            let v_norm = (f32::from(v_raw) - 128.0) / 224.0;
            let red = y_norm + 1.5748 * v_norm;
            let green = y_norm - 0.1873 * u_norm - 0.4681 * v_norm;
            let blue = y_norm + 1.8556 * u_norm;
            rgba.extend_from_slice(&[
                channel_to_u8(red),
                channel_to_u8(green),
                channel_to_u8(blue),
                255,
            ]);
        }
    }
    Some(rgba)
}

/// `[0,1]` 的浮点通道 → `[0,255]` 的 8 位值（先 clamp 再 ×255 四舍五入）。
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "入参已 clamp 到 [0,1]，乘以 255 后必在 [0,255] 内，四舍五入不越界"
)]
fn channel_to_u8(value: f32) -> u8 {
    (value.clamp(0.0, 1.0) * 255.0).round() as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一个 `width × height` 的紧包 NV12：所有像素同色 `(y, u, v)`。
    fn solid_nv12(width: usize, height: usize, y: u8, u: u8, v: u8) -> Vec<u8> {
        let pixels = width * height;
        let mut data = vec![y; pixels];
        // UV 平面共 `pixels/2` 字节 = `pixels/4` 对交织的 `(U,V)`。
        data.extend(std::iter::repeat_n([u, v], pixels / 4).flatten());
        data
    }

    /// 取第 `index` 个像素的 RGBA。
    fn pixel(rgba: &[u8], index: usize) -> (u8, u8, u8, u8) {
        let base = index * 4;
        (rgba[base], rgba[base + 1], rgba[base + 2], rgba[base + 3])
    }

    #[test]
    fn rejects_invalid_dimensions_and_lengths() {
        // 长度不足 / 超出。
        assert_eq!(nv12_rect_to_rgba(&[0; 5], 2, 2), None);
        assert_eq!(nv12_rect_to_rgba(&[0; 7], 2, 2), None);
        assert_eq!(nv12_rect_to_rgba(&[], 2, 2), None);
        // 零宽/零高。
        assert_eq!(nv12_rect_to_rgba(&[], 0, 0), None);
        assert_eq!(nv12_rect_to_rgba(&[], 0, 2), None);
        assert_eq!(nv12_rect_to_rgba(&[], 2, 0), None);
        // 奇数宽/高（即使长度刚好）。
        assert_eq!(nv12_rect_to_rgba(&[0; 6], 3, 2), None);
        assert_eq!(nv12_rect_to_rgba(&[0; 4], 2, 1), None);
        // 乘法溢出不得 panic。
        assert_eq!(nv12_rect_to_rgba(&[0; 6], usize::MAX, 2), None);
        // 合法 2×2 必须通过。
        assert!(nv12_rect_to_rgba(&[16; 6], 2, 2).is_some());
    }

    #[test]
    fn maps_black_white_and_grey_anchors() {
        // Y=16, UV=128 → 黑；A 恒 255。
        let black = nv12_rect_to_rgba(&solid_nv12(4, 2, 16, 128, 128), 4, 2).expect("合法 4×2");
        assert!(black
            .as_chunks::<4>()
            .0
            .iter()
            .all(|px| *px == [0, 0, 0, 255]));
        // Y=235, UV=128 → 白。
        let white = nv12_rect_to_rgba(&solid_nv12(2, 2, 235, 128, 128), 2, 2).expect("合法 2×2");
        assert!(white
            .as_chunks::<4>()
            .0
            .iter()
            .all(|px| *px == [255, 255, 255, 255]));
        // 中性灰 Y=126, UV=128：三通道相等且为 y*255=(110/219)*255≈128。
        let grey = nv12_rect_to_rgba(&solid_nv12(2, 2, 126, 128, 128), 2, 2).expect("合法 2×2");
        let (r, g, b, a) = pixel(&grey, 0);
        assert_eq!((r, g, b, a), (128, 128, 128, 255));
    }

    #[test]
    fn matches_hand_computed_bt709_vector() {
        // Y=100, U=200, V=180：
        // y=84/219, u=72/224, v=52/224
        // r=y+1.5748v≈0.74914 → 191
        // g=y-0.1873u-0.4681v≈0.21469 → 55
        // b=y+1.8556u≈0.98000 → 250
        let data = solid_nv12(2, 2, 100, 200, 180);
        let rgba = nv12_rect_to_rgba(&data, 2, 2).expect("合法 2×2");
        assert_eq!(rgba.len(), 2 * 2 * 4);
        for index in 0..4 {
            let (r, g, b, a) = pixel(&rgba, index);
            assert!((i16::from(r) - 191).abs() <= 1, "R={r}");
            assert!((i16::from(g) - 55).abs() <= 1, "G={g}");
            assert!((i16::from(b) - 250).abs() <= 1, "B={b}");
            assert_eq!(a, 255);
        }
    }

    /// 4×4 里每个 2×2 色度块取不同的 `(U,V)`，验证交织索引（`uv_idx = (y/2)*w + (x & !1)`）
    /// 与「同一色度块内 4 个像素共享一对 UV」：块内像素同色、块间颜色可区分。
    #[test]
    fn deinterleaves_uv_per_two_by_two_block() {
        let (width, height) = (4_usize, 4_usize);
        let mut data = vec![16_u8; width * height]; // 全部 Y=16（y=0），只留色度贡献
                                                    // UV 平面：2 行 × 每行 4 字节，即每行 2 对 (U,V)。
                                                    // 第 0 行：块 (0,0) 中性 (128,128)；块 (2,0) 仅 U=200。
                                                    // 第 1 行：块 (0,2) 仅 V=200；块 (2,2) U=200, V=200。
        data.extend([128, 128, 200, 128]);
        data.extend([128, 200, 200, 200]);
        let rgba = nv12_rect_to_rgba(&data, width, height).expect("合法 4×4");
        assert_eq!(rgba.len(), width * height * 4);

        // 各色度块的期望 RGB（Y=16 → y=0；U=200 → b≈152，V=200 → r≈129，负 G 截为 0）。
        let neutral = (0, 0, 0, 255);
        let blueish = (0, 0, 152, 255);
        let reddish = (129, 0, 0, 255);
        let purple = (129, 0, 152, 255);

        for row in 0..height {
            for col in 0..width {
                let expected = match (col / 2, row / 2) {
                    (0, 0) => neutral,
                    (1, 0) => blueish,
                    (0, 1) => reddish,
                    (1, 1) => purple,
                    _ => unreachable!("4×4 只有 2×2 个色度块"),
                };
                let actual = pixel(&rgba, row * width + col);
                assert_eq!(actual, expected, "像素 ({col}, {row})");
            }
        }
    }

    #[test]
    fn output_length_is_always_width_times_height_times_four() {
        for (w, h) in [
            (2, 2),
            (4, 2),
            (2, 6),
            (6, 4),
            (16, 8),
            (3840 / 8, 2160 / 8),
        ] {
            let data = solid_nv12(w, h, 100, 150, 170);
            let rgba = nv12_rect_to_rgba(&data, w, h).expect("合法尺寸");
            assert_eq!(rgba.len(), w * h * 4, "{w}×{h}");
        }
    }
}
