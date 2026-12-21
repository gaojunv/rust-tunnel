use super::*;
use crate::video::MAX_FRAME_DIM;

/// 造一帧带纹理的 RGBA（纯色会让编码器退化）。
fn textured(width: u32, height: u32) -> Vec<u8> {
    let mut rgba = Vec::with_capacity((width * height) as usize * 4);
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

#[test]
fn vp9_factories_report_their_codec() {
    assert_eq!(Vp9EncoderFactory.codec(), CodecId::Vp9);
    assert_eq!(Vp9DecoderFactory.codec(), CodecId::Vp9);
    assert_eq!(vp9_encoder_factory().codec(), CodecId::Vp9);
    assert_eq!(vp9_decoder_factory().codec(), CodecId::Vp9);
}

#[test]
fn trait_objects_roundtrip_a_frame() {
    let (w, h) = (64u32, 48u32);
    let mut enc = Vp9EncoderFactory.create(w, h, 800, 12).expect("创建编码器");
    assert_eq!(enc.dimensions(), (w, h));
    assert_eq!(enc.bitrate_kbps(), 800);
    assert_eq!(enc.fps(), 12);
    let out = enc.encode(&textured(w, h), w, h, true).expect("编码应成功");
    assert!(out.keyframe, "首帧应为关键帧");
    assert!(!out.is_empty());

    let mut dec = Vp9DecoderFactory.create().expect("创建解码器");
    let frame = dec
        .decode(&out.data)
        .expect("解码应成功")
        .expect("应有输出帧");
    assert_eq!((frame.width, frame.height), (w, h));
    assert_eq!(frame.rgba.len(), (w * h) as usize * 4);
}

#[test]
fn trait_object_supports_online_reconfiguration() {
    let mut enc = Vp9EncoderFactory
        .create(64, 48, 800, 12)
        .expect("创建编码器");
    enc.set_bitrate(400).expect("在线改码率");
    enc.set_fps(8).expect("在线改帧率");
    assert_eq!(enc.bitrate_kbps(), 400);
    assert_eq!(enc.fps(), 8);
}

#[test]
fn factory_rejects_invalid_dimensions() {
    assert!(Vp9EncoderFactory.create(0, 48, 800, 12).is_err());
    assert!(Vp9EncoderFactory
        .create(MAX_FRAME_DIM + 1, 48, 800, 12)
        .is_err());
}
