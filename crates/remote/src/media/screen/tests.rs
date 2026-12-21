use super::*;

/// 原生分辨率的码率规则：档位按像素数放大（4×），封顶 60 Mbps，帧率不动。
///
/// 钉住两条：① 默认三档放大后仍在封顶之下（2000→8000 / 6000→24000 / 10000→40000）；
/// ② 任何输入都不越过 [`NATIVE_MAX_BITRATE_KBPS`]（饱和乘法 + 封顶，不溢出）。
#[test]
fn native_bitrate_ceiling_scales_with_pixels_and_caps() {
    assert_eq!(native_bitrate_ceiling(2000), 8000);
    assert_eq!(native_bitrate_ceiling(6000), 24_000);
    assert_eq!(native_bitrate_ceiling(10_000), 40_000);
    assert_eq!(native_bitrate_ceiling(20_000), NATIVE_MAX_BITRATE_KBPS);
    assert_eq!(native_bitrate_ceiling(u32::MAX), NATIVE_MAX_BITRATE_KBPS);
    // 4K 是 1080p 的 4 倍像素：每像素比特与会话的档位标定一致。
    assert_eq!(NATIVE_BITRATE_FACTOR, 4);
    // 按显示器像素数算的倍数：1080p 不放大、2.5K 约 1.78×、4K 封顶 4×。
    assert_eq!(bitrate_permille_for_pixels(FULLHD_PIXELS), 1000);
    assert_eq!(bitrate_permille_for_pixels(2560 * 1440), 1777);
    assert_eq!(bitrate_permille_for_pixels(3840 * 2160), 4000);
    assert_eq!(bitrate_permille_for_pixels(5120 * 2880), 4000);
    assert_eq!(bitrate_permille_for_pixels(800 * 600), 1000);
    // `scale_bitrate(1000‰)` 是原样（非原生会话不受影响）。
    assert_eq!(scale_bitrate(6000, 1000), 6000);
    assert_eq!(scale_bitrate(6000, 1777), 10_662);
    assert_eq!(scale_bitrate(u32::MAX, 4000), NATIVE_MAX_BITRATE_KBPS);
    // 帧率与分辨率无关：档位原样给出（这里用现有档位钉住「只放大码率」；封顶 60 Mbps）。
    for preset in QualityPreset::all() {
        let scaled = native_bitrate_ceiling(preset.options().target_bitrate_kbps);
        assert_eq!(
            scaled,
            (preset.options().target_bitrate_kbps * NATIVE_BITRATE_FACTOR)
                .min(NATIVE_MAX_BITRATE_KBPS),
            "{} 档应按像素数放大后封顶",
            preset.label()
        );
    }
}

#[test]
fn scaled_dimension_has_floor_of_one_pixel() {
    assert_eq!(scaled_dimension(1920, 0.5), 960);
    assert_eq!(scaled_dimension(1920, 1.0), 1920);
    // 极小值不会塌到 0（0 尺寸会让后续网格/分配除零）。
    assert_eq!(scaled_dimension(1, 0.01), 1);
}

/// **`CursorShape` 判别式黄金测试**：变体按声明顺序从 0 连续递增，新值只能追加在末尾。
///
/// 它是 [`crate::session::SessionMessage::CursorShape`] 的字段，bincode 用 u32 小端判别式。
/// 把任何变体插到中间都会让老端把一种形状解成另一种（例如 I 形光标被画成手型），
/// 且没有任何版本错误可查——故单独锁一条。
#[test]
fn cursor_shape_discriminants_are_stable() {
    let all = [
        CursorShape::Arrow,
        CursorShape::IBeam,
        CursorShape::Hand,
        CursorShape::Crosshair,
        CursorShape::Wait,
        CursorShape::AppStarting,
        CursorShape::Help,
        CursorShape::SizeNS,
        CursorShape::SizeWE,
        CursorShape::SizeNWSE,
        CursorShape::SizeNESW,
        CursorShape::SizeAll,
        CursorShape::No,
        CursorShape::UpArrow,
        CursorShape::Unknown,
        CursorShape::Hidden,
    ];
    for (index, shape) in all.into_iter().enumerate() {
        let bytes = bincode::serialize(&shape).unwrap();
        let got = u32::from_le_bytes(bytes[..4].try_into().unwrap());
        assert_eq!(
            got,
            u32::try_from(index).unwrap(),
            "变体 `{shape:?}` 的判别式错位（应连续递增）"
        );
    }
}

#[test]
fn presets_are_ordered_by_fidelity_and_cost() {
    let smooth = QualityPreset::Smooth.options();
    let balanced = QualityPreset::Balanced.options();
    let hd = QualityPreset::Hd.options();
    let native = QualityPreset::Native.options();
    // 码率、帧率单调递增；流畅档降分辨率，原生档拿最高码率上限。
    assert!(
        smooth.target_bitrate_kbps < balanced.target_bitrate_kbps
            && balanced.target_bitrate_kbps < hd.target_bitrate_kbps
            && hd.target_bitrate_kbps < native.target_bitrate_kbps
    );
    assert!(
        smooth.max_fps < balanced.max_fps
            && balanced.max_fps < hd.max_fps
            && hd.max_fps <= native.max_fps
    );
    assert!(smooth.scale < 1.0, "流畅档应降分辨率以省带宽");
    assert!((balanced.scale - 1.0).abs() < f32::EPSILON);
    assert!((hd.scale - 1.0).abs() < f32::EPSILON);
    assert!((native.scale - 1.0).abs() < f32::EPSILON);
    assert_eq!(QualityPreset::Native.label(), "原生");
    // 默认档即均衡档（避免两处默认值漂移）。
    assert_eq!(EncodeOptions::default(), balanced);
    assert_eq!(QualityPreset::all().len(), 4);
}

/// 一个只用于测试的类型擦除载体。
struct DummyGpuFrame;

impl GpuFrame for DummyGpuFrame {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// GPU 帧只校验宽高非零（像素不在 CPU 上）；CPU 帧仍校验 RGBA 长度。
#[test]
fn gpu_frame_validate_only_checks_dimensions() {
    let gpu = RawFrame {
        display: 0,
        width: 1920,
        height: 1080,
        rgba: Vec::new(),
        gpu: Some(std::sync::Arc::new(DummyGpuFrame)),
        changed: true,
        changed_permille: 1000,
    };
    assert!(gpu.validate().is_ok(), "GPU 帧不应要求 CPU 像素数据");
    let zero = RawFrame { width: 0, ..gpu };
    assert!(zero.validate().is_err(), "GPU 帧仍要求宽高非零");

    let cpu = RawFrame {
        display: 0,
        width: 2,
        height: 2,
        // 2×2 应为 16 字节。
        rgba: vec![0; 4],
        gpu: None,
        changed: true,
        changed_permille: 1000,
    };
    assert!(cpu.validate().is_err(), "CPU 帧仍应校验 RGBA 长度");
}

#[test]
fn capture_interval_never_divides_by_zero() {
    let opts = EncodeOptions {
        max_fps: 0,
        ..EncodeOptions::default()
    };
    assert_eq!(opts.capture_interval(), std::time::Duration::from_secs(1));
    assert_eq!(
        QualityPreset::Hd.options().capture_interval(),
        std::time::Duration::from_micros(16_666)
    );
}

/// 补丁必须**只覆写矩形内的 Y/UV**，矩形外一个字节都不动。
#[test]
fn apply_patch_overwrites_only_the_rect() {
    // 8×6 的整帧：Y = 48 字节，UV = 8×3 = 24 字节。
    let mut frame = DecodedNv12 {
        y: vec![0xAA; 48],
        uv: vec![0xBB; 24],
    };
    let patch = ScreenPatch {
        x: 2,
        y: 2,
        width: 4,
        height: 2,
        // Y 8 字节（2 行 × 4），UV 4 字节（1 行 × 4）。
        nv12: vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12],
    };
    assert!(frame.apply_patch(8, &patch));

    // Y：第 2 行从 x=2 开始 4 字节，第 3 行同理。
    assert_eq!(&frame.y[2 * 8 + 2..2 * 8 + 6], &[1, 2, 3, 4]);
    assert_eq!(&frame.y[3 * 8 + 2..3 * 8 + 6], &[5, 6, 7, 8]);
    // UV：y=2 → UV 行 1，字节偏移 = x = 2。
    assert_eq!(&frame.uv[8 + 2..8 + 6], &[9, 10, 11, 12]);

    // 矩形外的字节保持原值（抽查四角与相邻行）。
    assert_eq!(frame.y[0], 0xAA);
    assert_eq!(frame.y[2 * 8], 0xAA, "矩形左侧不应被写");
    assert_eq!(frame.y[2 * 8 + 1], 0xAA, "矩形左侧不应被写");
    assert_eq!(frame.y[2 * 8 + 6], 0xAA, "矩形右侧不应被写");
    assert_eq!(frame.y[4 * 8 + 2], 0xAA, "矩形下方不应被写");
    assert_eq!(frame.uv[0], 0xBB);
    assert_eq!(frame.uv[8], 0xBB);
    assert_eq!(frame.uv[8 + 6], 0xBB);
}

/// 非法补丁必须被拒绝，且**不修改**帧缓冲（宁可少拼一帧，也不能拼错位）。
#[test]
fn apply_patch_rejects_invalid_rects_without_touching_the_frame() {
    let original = DecodedNv12 {
        y: vec![0xAA; 48],
        uv: vec![0xBB; 24],
    };
    let valid = ScreenPatch {
        x: 2,
        y: 2,
        width: 4,
        height: 2,
        nv12: vec![0; 12],
    };
    let cases = [
        // 奇数宽度。
        ScreenPatch {
            width: 3,
            ..valid.clone()
        },
        // 奇数坐标。
        ScreenPatch {
            x: 3,
            ..valid.clone()
        },
        // 越界（x + w > 8）。
        ScreenPatch {
            x: 6,
            ..valid.clone()
        },
        // 越界（y + h > 6）。
        ScreenPatch {
            y: 6,
            ..valid.clone()
        },
        // NV12 长度不符。
        ScreenPatch {
            nv12: vec![0; 11],
            ..valid.clone()
        },
        // 尺寸为零。
        ScreenPatch {
            width: 0,
            ..valid.clone()
        },
    ];
    for (index, patch) in cases.into_iter().enumerate() {
        let mut frame = original.clone();
        assert!(
            !frame.apply_patch(8, &patch),
            "第 {index} 个非法补丁应被拒绝"
        );
        assert_eq!(frame, original, "第 {index} 个非法补丁不应修改帧");
    }
    // 宽度为奇数/零的整帧同样拒绝。
    let mut frame = original.clone();
    assert!(!frame.apply_patch(0, &valid));
    assert!(!frame.apply_patch(7, &valid));
    assert_eq!(frame, original);
}

/// 一批补丁要么**全部应用**，要么一字节都不改。
///
/// [`DecodedNv12::apply_patch`] 只保证单个矩形原子：第二个矩形失败时第一个已经写进去了。
/// 这种半截应用会永久留在持久合成帧里（画面缺一块且无法回滚），故批次层用
/// [`DecodedNv12::apply_patches`] 先全验、再原地写——**不克隆整帧做回滚副本**。
#[test]
fn apply_patches_is_all_or_nothing() {
    // 8×6 整帧：Y 48 字节、UV 24 字节。
    let original = DecodedNv12 {
        y: vec![0xAA; 48],
        uv: vec![0xBB; 24],
    };
    let valid = ScreenPatch {
        x: 2,
        y: 2,
        width: 4,
        height: 2,
        nv12: vec![1; 12],
    };
    // 全部合法：两块都写进去。
    let mut composite = original.clone();
    let second = ScreenPatch {
        x: 0,
        y: 0,
        width: 2,
        height: 2,
        nv12: vec![2; 6],
    };
    assert!(composite.apply_patches(8, &[valid.clone(), second]));
    assert_eq!(composite.y[2 * 8 + 2], 1, "第一块应已应用");
    assert_eq!(composite.y[0], 2, "第二块应已应用");

    // 第二块越界：第一块也不能留下。
    let mut composite = original.clone();
    let bad = ScreenPatch {
        x: 6,
        y: 0,
        width: 4,
        height: 2,
        nv12: vec![3; 12],
    };
    assert!(!composite.apply_patches(8, &[valid, bad]));
    assert_eq!(composite, original, "整批失败时不得留下半截应用");

    // 空批次是合法空操作（补丁保活）。
    let mut composite = original.clone();
    assert!(composite.apply_patches(8, &[]));
    assert_eq!(composite, original);
}

/// `validate_patch` 与 `apply_patch` 的判据必须完全一致：批次层靠它实现「先全验、再全写」，
/// 若两者有分歧，就会出现「校验通过却应用失败」的半截写入。
#[test]
fn validate_patch_matches_apply_patch_preconditions() {
    let frame = DecodedNv12 {
        y: vec![0xAA; 48],
        uv: vec![0xBB; 24],
    };
    let valid = ScreenPatch {
        x: 2,
        y: 2,
        width: 4,
        height: 2,
        nv12: vec![0; 12],
    };
    assert!(frame.validate_patch(8, &valid));

    let cases = [
        ScreenPatch {
            width: 3,
            ..valid.clone()
        },
        ScreenPatch {
            height: 3,
            ..valid.clone()
        },
        ScreenPatch {
            x: 3,
            ..valid.clone()
        },
        ScreenPatch {
            y: 3,
            ..valid.clone()
        },
        ScreenPatch {
            x: 6,
            ..valid.clone()
        },
        ScreenPatch {
            y: 6,
            ..valid.clone()
        },
        ScreenPatch {
            nv12: vec![0; 11],
            ..valid.clone()
        },
        ScreenPatch {
            nv12: vec![0; 13],
            ..valid.clone()
        },
        ScreenPatch {
            width: 0,
            ..valid.clone()
        },
        ScreenPatch {
            height: 0,
            ..valid.clone()
        },
    ];
    for (index, patch) in cases.into_iter().enumerate() {
        assert!(
            !frame.validate_patch(8, &patch),
            "第 {index} 个非法补丁应被拒"
        );
        // 与真正应用的结果一致（且 `apply_patch` 不改动缓冲）。
        let mut copy = frame.clone();
        assert!(
            !copy.apply_patch(8, &patch),
            "第 {index} 个非法补丁应被 apply 拒绝"
        );
        assert_eq!(copy, frame);
    }
    // 整帧宽度非法（0 / 奇数）同样拒绝。
    assert!(!frame.validate_patch(0, &valid));
    assert!(!frame.validate_patch(7, &valid));
    // 平面长度与帧宽不自洽的缓冲：任何补丁都不该被接受。
    let ragged = DecodedNv12 {
        y: vec![0; 47],
        uv: vec![0; 24],
    };
    assert!(!ragged.validate_patch(8, &valid));
}
