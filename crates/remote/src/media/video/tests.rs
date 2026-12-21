use super::*;
use crate::screen::QualityPreset;
use std::time::Instant;

/// 造一帧带纹理的 RGBA（纯色会让编码器退化，颜色往返也测不出东西）。
fn textured(width: u32, height: u32) -> Vec<u8> {
    let mut rgba = Vec::with_capacity((width * height) as usize * BYTES_PER_PIXEL);
    for y in 0..height {
        for x in 0..width {
            rgba.push(u8::try_from((x * 3) % 256).unwrap_or(0));
            rgba.push(u8::try_from((y * 5) % 256).unwrap_or(0));
            rgba.push(u8::try_from((x + y) % 256).unwrap_or(0));
            rgba.push(255);
        }
    }
    rgba
}

fn encode_frame(
    enc: &mut VideoEncoder,
    rgba: &[u8],
    w: u32,
    h: u32,
    force: bool,
) -> EncodedVideo {
    enc.encode(rgba, w, h, force).expect("编码应成功")
}

/// rc buffer 按「约两帧时长」计算，并受 50–300 ms 钳制。
#[test]
fn rc_buffer_is_about_two_frames() {
    assert_eq!(rc_buffer_ms(20), 100);
    assert_eq!(rc_buffer_ms(30), 66);
    // 60 fps 的两帧时长是 33 ms，触及 50 ms 下限（libvpx 对过小的 buffer 不友好）。
    assert_eq!(rc_buffer_ms(60), 50);
    // 极低帧率被 300 ms 上限截住（也就是旧固定值）。
    assert_eq!(rc_buffer_ms(1), 300);
    // 0 按 1 处理，不除零。
    assert_eq!(rc_buffer_ms(0), 300);
}

#[test]
fn color_conversion_roundtrips() {
    // 逐个采样 RGB 立方体，往返误差应远小于有损编码误差。
    for &(r, g, b) in &[
        (0u8, 0u8, 0u8),
        (255, 255, 255),
        (255, 0, 0),
        (0, 255, 0),
        (0, 0, 255),
        (128, 64, 200),
        (10, 200, 30),
        (200, 30, 10),
    ] {
        let (y, cb, cr) = rgb_to_yuv(r, g, b);
        let (r2, g2, b2) = yuv_to_rgb(y, cb, cr);
        assert!(
            (i32::from(r) - i32::from(r2)).abs() <= 2
                && (i32::from(g) - i32::from(g2)).abs() <= 2
                && (i32::from(b) - i32::from(b2)).abs() <= 2,
            "({r},{g},{b}) → ({r2},{g2},{b2}) 往返误差过大"
        );
    }
}

#[test]
fn gray_has_neutral_chroma() {
    // 灰色（R=G=B）的 Cb/Cr 应恰为 128——BT.709 full range 的判据。
    let (y, cb, cr) = rgb_to_yuv(128, 128, 128);
    assert_eq!((cb, cr), (128, 128), "灰色色度必须中性");
    assert_eq!(y, 128, "灰色亮度应等于原值（full range）");
}

#[test]
fn encode_dimensions_boundaries() {
    // 正好 4K → 封顶到 1920x1080。
    assert_eq!(
        encode_dimensions(3840, 2160, 1.0, MAX_ENCODE_WIDTH),
        (1920, 1080)
    );
    // 超限屏（5120x2880）→ 同样封顶，保持宽高比。
    assert_eq!(
        encode_dimensions(5120, 2880, 1.0, MAX_ENCODE_WIDTH),
        (1920, 1080)
    );
    // 1080p 原尺寸 → 不动。
    assert_eq!(
        encode_dimensions(1920, 1080, 1.0, MAX_ENCODE_WIDTH),
        (1920, 1080)
    );
    // 0.5 缩放 → 减半。
    assert_eq!(
        encode_dimensions(3840, 2160, 0.5, MAX_ENCODE_WIDTH),
        (1920, 1080)
    );
    assert_eq!(
        encode_dimensions(1280, 800, 0.5, MAX_ENCODE_WIDTH),
        (640, 400)
    );
    // 奇数尺寸 → 向下对齐到偶数。
    assert_eq!(encode_dimensions(101, 77, 1.0, MAX_ENCODE_WIDTH), (100, 76));
    // 极小尺寸 → 下限 2 像素（偶数）。
    assert_eq!(encode_dimensions(1, 1, 1.0, MAX_ENCODE_WIDTH), (2, 2));
    // 原生分辨率（硬件 H.264 的显式选项）：3840 封顶下 4K 源保持原尺寸。
    assert_eq!(
        encode_dimensions(3840, 2160, 1.0, NATIVE_MAX_ENCODE_WIDTH),
        (3840, 2160)
    );
    // 8K 源在原生上限下仍按宽高比缩到 3840 宽。
    assert_eq!(
        encode_dimensions(7680, 4320, 1.0, NATIVE_MAX_ENCODE_WIDTH),
        (3840, 2160)
    );
    // 超额缩放仍是先乘 scale 再封顶。
    assert_eq!(
        encode_dimensions(3840, 2160, 0.5, NATIVE_MAX_ENCODE_WIDTH),
        (1920, 1080)
    );
}

#[test]
fn encode_decode_roundtrip_dimensions_and_chroma() {
    // 小尺寸（远小于 256x192），保证秒级完成。
    let (w, h) = (64u32, 48u32);
    let mut enc = VideoEncoder::new(w, h, 800, 12).expect("编码器");
    assert_eq!(enc.dimensions(), (w, h));
    let rgba = textured(w, h);
    let out = encode_frame(&mut enc, &rgba, w, h, true);
    assert!(out.keyframe, "首帧应为关键帧");
    assert!(!out.is_empty());

    let mut dec = VideoDecoder::new().expect("解码器");
    let frame = dec
        .decode(&out.data)
        .expect("解码应成功")
        .expect("应有输出帧");
    assert_eq!(
        (frame.width, frame.height),
        (w, h),
        "解码尺寸应与编码尺寸一致"
    );
    assert_eq!(frame.rgba.len(), (w * h) as usize * BYTES_PER_PIXEL);
    // 4:4:4：颜色应大体还原（有损但无色度下采样带来的整体偏色）。
    let mid = ((h / 2) * w + (w / 2)) as usize * BYTES_PER_PIXEL;
    let src = ((h / 2) * w + (w / 2)) as usize * BYTES_PER_PIXEL;
    for c in 0..3 {
        assert!(
            (i32::from(frame.rgba[mid + c]) - i32::from(rgba[src + c])).abs() <= 24,
            "通道 {c} 还原偏差过大"
        );
    }
}

#[test]
fn forced_keyframe_produces_idr() {
    let (w, h) = (64u32, 48u32);
    let mut enc = VideoEncoder::new(w, h, 800, 12).expect("编码器");
    let rgba = textured(w, h);
    let first = encode_frame(&mut enc, &rgba, w, h, true);
    assert!(first.keyframe, "首帧关键帧");
    // 同一内容再编一次且不强制 → 应为 P 帧（非 IDR）。
    let second = encode_frame(&mut enc, &rgba, w, h, false);
    assert!(!second.keyframe, "非强制帧不应是 IDR");
    // 强制 → 必为 IDR。
    let forced = encode_frame(&mut enc, &rgba, w, h, true);
    assert!(forced.keyframe, "force_keyframe 应产出 IDR");
}

#[test]
fn keyframes_only_at_the_configured_interval() {
    // 机械锁：libvpx 在 realtime + CBR 下**不**按场景切换自动插 IDR。
    //
    // 桌面上的「场景切换」是家常便饭（滚一下窗口就是），自动插帧会把带宽尖峰引回来。
    // 实测（阶段 2）：250 帧逐帧整屏反色只在 `kf_max_dist` 的整数倍处出关键帧。这条用例
    // 把该前提钉住——若上游/libvpx 行为变化导致自动插帧，这里立刻红。
    let (w, h) = (64u32, 48u32);
    let mut enc = VideoEncoder::new(w, h, 800, 12).expect("编码器");
    let mut keyframe_at = Vec::new();
    for i in 0..40u32 {
        // 逐帧整屏反色：最大可能的「场景切换」。
        let mut rgba = textured(w, h);
        if i % 2 == 1 {
            for px in rgba.as_chunks_mut::<BYTES_PER_PIXEL>().0 {
                px[0] = 255 - px[0];
                px[1] = 255 - px[1];
                px[2] = 255 - px[2];
            }
        }
        let out = encode_frame(&mut enc, &rgba, w, h, i == 0);
        if out.keyframe {
            keyframe_at.push(i);
        }
    }
    assert_eq!(
        keyframe_at,
        vec![0],
        "关键帧只应出现在显式强制的那一帧；自动插帧会让带宽尖峰回归"
    );
}

#[test]
fn scaled_encode_downscales_and_decodes_at_encoded_size() {
    let (sw, sh) = (128u32, 96u32);
    let (dw, dh) = encode_dimensions(sw, sh, 0.5, MAX_ENCODE_WIDTH);
    assert_eq!((dw, dh), (64, 48));
    let mut enc = VideoEncoder::new(dw, dh, 800, 12).expect("编码器");
    let rgba = textured(sw, sh);
    let out = encode_frame(&mut enc, &rgba, sw, sh, true);
    let mut dec = VideoDecoder::new().expect("解码器");
    let frame = dec.decode(&out.data).expect("解码").expect("帧");
    assert_eq!(
        (frame.width, frame.height),
        (dw, dh),
        "解码尺寸应为编码尺寸而非源尺寸"
    );
}

#[test]
fn decoder_handles_resolution_change_on_keyframe() {
    // 控制器侧切显示器/切档位时编码器会以新尺寸重建并立刻发关键帧。解码器能否在同一个
    // 实例上跟随分辨率变化，决定了是否需要在 `ScreenConfig` 变化时重建解码器。
    let mut dec = VideoDecoder::new().expect("解码器");
    let mut enc_a = VideoEncoder::new(64, 48, 800, 12).expect("编码器 A");
    let a = encode_frame(&mut enc_a, &textured(64, 48), 64, 48, true);
    let fa = dec.decode(&a.data).expect("解码 A").expect("帧 A");
    assert_eq!((fa.width, fa.height), (64, 48));

    let mut enc_b = VideoEncoder::new(96, 64, 800, 12).expect("编码器 B");
    let b = encode_frame(&mut enc_b, &textured(96, 64), 96, 64, true);
    let fb = dec.decode(&b.data).expect("解码 B").expect("帧 B");
    assert_eq!(
        (fb.width, fb.height),
        (96, 64),
        "同一解码器应跟随分辨率变化"
    );
}

#[test]
fn garbage_packet_is_rejected() {
    let mut dec = VideoDecoder::new().expect("解码器");
    // 长度前缀声明 4 字节，但内容是垃圾。
    let mut data = Vec::new();
    data.extend_from_slice(&4u32.to_be_bytes());
    data.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF]);
    assert!(matches!(dec.decode(&data), Err(RemoteError::Encode(_))));
}

#[test]
fn truncated_length_prefix_is_rejected() {
    let mut dec = VideoDecoder::new().expect("解码器");
    assert!(matches!(
        dec.decode(&[0x00, 0x01]),
        Err(RemoteError::Encode(_))
    ));
}

#[test]
fn presets_map_to_encodable_options() {
    // 三档都应能构造出合法编码器（尺寸取小值）。
    for preset in QualityPreset::all() {
        let opts = preset.options();
        let (w, h) = encode_dimensions(320, 240, opts.scale, MAX_ENCODE_WIDTH);
        let enc = VideoEncoder::new(w, h, opts.target_bitrate_kbps, opts.max_fps);
        assert!(enc.is_ok(), "{preset:?} 应能构造编码器：{enc:?}");
    }
}

// =======================================================================
// 基准（`#[ignore]`）：解码并行化的 before/after 锚点
// =======================================================================

/// 生成一帧确定性渐变 + 逐帧轻微改动的 RGBA。
///
/// 纯色/静止内容会让编码器退化（帧内预测全命中、参考链不被走），基准耗时没有代表性。
/// 这里用渐变底 + 每帧移动的亮块，保证逐帧都有真实残差要编、参考链真的被走。
#[expect(
    clippy::many_single_char_names,
    reason = "r/g/b 与 x/y 是色彩/坐标领域的通用记法，改名反而难读"
)]
fn bench_frame(width: u32, height: u32, tick: u32) -> Vec<u8> {
    let w = usize::try_from(width).unwrap_or(0);
    let h = usize::try_from(height).unwrap_or(0);
    let mut rgba = Vec::with_capacity(w * h * BYTES_PER_PIXEL);
    let box_w = (width / 8).max(1);
    let box_h = (height / 8).max(1);
    let box_x = tick.wrapping_mul(7) % width.max(box_w);
    let box_y = tick.wrapping_mul(5) % height.max(box_h);
    for y in 0..height {
        for x in 0..width {
            let mut r = u8::try_from((x * 255 / width.max(1)) % 256).unwrap_or(0);
            let mut g = u8::try_from((y * 255 / height.max(1)) % 256).unwrap_or(0);
            let b = u8::try_from(((x + y) * 3) % 256).unwrap_or(0);
            // 每帧移动的亮块：给参考链制造真实残差。
            if x >= box_x && x < box_x + box_w && y >= box_y && y < box_y + box_h {
                r = 255 - r;
                g = 255 - g;
            }
            rgba.extend_from_slice(&[r, g, b, 255]);
        }
    }
    rgba
}

/// 去掉前 `warmup` 个样本后，返回 `(中位数, 均值)`（毫秒）。
#[expect(
    clippy::cast_precision_loss,
    reason = "样本数远小于 2^53，转 f64 求均值不损精度"
)]
fn bench_stats(samples: &[f64], warmup: usize) -> (f64, f64) {
    let mut kept: Vec<f64> = samples.iter().skip(warmup).copied().collect();
    kept.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let median = kept[kept.len() / 2];
    let mean = kept.iter().sum::<f64>() / kept.len() as f64;
    (median, mean)
}

/// 跑一组尺寸的编解码基准并打印。
///
/// 走**生产封装**（[`VideoEncoder`]/[`VideoDecoder`]）而非裸 shiguredo 类型，测的是真实
/// 管线。编码 1 个强制关键帧 + 30 个 P 帧，解码按同序喂回，逐帧记时；丢弃前 [`WARMUP`]
/// 帧预热后取中位数与均值。
fn run_video_bench(width: u32, height: u32, label: &str, bitrate_kbps: u32) {
    const PFRAMES: usize = 30;
    const WARMUP: usize = 5;

    let mut enc = VideoEncoder::new(width, height, bitrate_kbps, 30).expect("编码器");
    let mut packets: Vec<Vec<u8>> = Vec::with_capacity(PFRAMES + 1);
    let mut encode_ms: Vec<f64> = Vec::with_capacity(PFRAMES + 1);
    for i in 0..=PFRAMES {
        let frame = bench_frame(width, height, u32::try_from(i).unwrap_or(0));
        let start = Instant::now();
        let out = enc
            .encode(&frame, width, height, i == 0)
            .expect("编码应成功");
        encode_ms.push(start.elapsed().as_secs_f64() * 1000.0);
        packets.push(out.data);
    }

    let mut dec = VideoDecoder::new().expect("解码器");
    let mut decode_ms: Vec<f64> = Vec::with_capacity(packets.len());
    for packet in &packets {
        let start = Instant::now();
        let frame = dec.decode(packet).expect("解码应成功").expect("应有输出帧");
        decode_ms.push(start.elapsed().as_secs_f64() * 1000.0);
        std::hint::black_box(&frame.rgba);
    }

    let (enc_med, enc_mean) = bench_stats(&encode_ms, WARMUP);
    let (dec_med, dec_mean) = bench_stats(&decode_ms, WARMUP);
    println!(
        "[video_bench] {label} {width}x{height}: 编码 中位数 {enc_med:.2} ms / 均值 {enc_mean:.2} ms；\
         解码 中位数 {dec_med:.2} ms / 均值 {dec_mean:.2} ms（丢弃前 {WARMUP} 帧预热，共 {} 帧）",
        encode_ms.len()
    );
}

/// 编解码基准（`#[ignore]`，**必须 release 跑**）：
/// `cargo test -p rust-tunnel-remote --release --lib -- --ignored --nocapture video_bench`
///
/// debug 下 RGBA↔YUV 转换会主导耗时，数字没有代表性。覆盖 1080p 与 4K——后者是解码瓶颈
/// 所在。打印 `available_parallelism`（编码线程数与之同源）。
#[test]
#[ignore = "基准测试：需 release 且手动触发，常规 cargo test 不受影响"]
fn video_bench_encode_decode() {
    let threads = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
    println!("[video_bench] available_parallelism = {threads}");
    run_video_bench(1920, 1080, "1080p", 8_000);
    run_video_bench(3840, 2160, "4K", 16_000);
}
