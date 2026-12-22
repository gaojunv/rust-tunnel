use super::*;
use crate::screen::{CursorShape, FileEntry, KeyEvent, MouseButton, QualityPreset};

/// 篡改密文用例：`(名称, 篡改函数)`。
type TamperCase = (&'static str, fn(&mut BytesMut));

/// `Hello` / `HelloAck` 的固定线上字节（机械锁；见 `hello_and_helloack_wire_bytes_are_frozen`）。
const FROZEN_HELLO_BYTES: &[u8] = &[
    // 判别式 Hello = 0
    0, 0, 0, 0, // session_id "sess-1"
    6, 0, 0, 0, 0, 0, 0, 0, b's', b'e', b's', b's', b'-', b'1', // proto_version = 3
    3, 0, // controller_name "111111111"
    9, 0, 0, 0, 0, 0, 0, 0, b'1', b'1', b'1', b'1', b'1', b'1', b'1', b'1', b'1',
    // nonce [1, 2, 3, 4]
    4, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3, 4, // hmac [7; 32]
    32, 0, 0, 0, 0, 0, 0, 0, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7,
    7, 7, 7, 7, 7, 7, 7, 7, 7, // x25519_pub [9; 32]
    32, 0, 0, 0, 0, 0, 0, 0, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9,
    9, 9, 9, 9, 9, 9, 9, 9, 9,
];
const FROZEN_HELLO_ACK_BYTES: &[u8] = &[
    // 判别式 HelloAck = 1
    1, 0, 0, 0, // accepted = true
    1, // reason = None
    0,
    // displays = [DisplayInfo { id: 0, width: 1920, height: 1080, name: "main", primary: true }]
    1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 128, 7, 0, 0, 56, 4, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0, b'm',
    b'a', b'i', b'n', 1, // x25519_pub [8; 32]
    32, 0, 0, 0, 0, 0, 0, 0, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8,
    8, 8, 8, 8, 8, 8, 8, 8, 8, // hmac_ack [6; 32]
    32, 0, 0, 0, 0, 0, 0, 0, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6,
    6, 6, 6, 6, 6, 6, 6, 6, 6,
];

fn codec_roundtrip(message: SessionMessage, lane: Lane) -> SessionFrame {
    let mut enc = SessionCodec::new();
    let mut wire = BytesMut::new();
    enc.encode(SessionFrame { lane, message }, &mut wire)
        .unwrap();

    let mut dec = SessionCodec::new();
    dec.decode(&mut wire).unwrap().expect("应解出一帧")
}

#[test]
fn heartbeat_interval_is_below_relay_idle_timeout() {
    // relay_server 的 idle_timeout 是 30s（relay.rs::RelayConfig::default）。
    assert!(
        HEARTBEAT_INTERVAL < Duration::from_secs(30),
        "心跳间隔必须严格小于中继空闲超时，否则静止会话会被断开"
    );
}

#[test]
fn trusted_rtt_keeps_fast_samples_and_drops_slow_ones() {
    let base = Instant::now();
    // 正常往返：远小于上限，应采信。
    assert_eq!(
        trusted_rtt(base, base + Duration::from_millis(5)),
        Some(Duration::from_millis(5))
    );
    // 1.5s 仍必须采信：高 RTT 链路（卫星/跨洲中继）完全可能在这个量级，它不是错配信号。
    assert_eq!(
        trusted_rtt(base, base + Duration::from_millis(1500)),
        Some(Duration::from_millis(1500))
    );
    // 恰好等于上限、以及超过上限：样本不可信，丢弃（只可能是迟到 ack 配错对）。
    assert_eq!(trusted_rtt(base, base + TRUSTED_RTT_MAX), None);
    assert_eq!(
        trusted_rtt(base, base + TRUSTED_RTT_MAX + Duration::from_millis(1)),
        None
    );
    // 时钟回拨/负差不应 panic，按 0 处理（仍是可信样本）。
    assert_eq!(trusted_rtt(base, base), Some(Duration::ZERO));
}

#[test]
fn heartbeat_probes_every_second_and_trusts_up_to_ten() {
    // 探测间隔与可信上限是两件事：1s 探测、10s 上限。把它们绑在一起会让所有高 RTT 链路
    // 的读数被永久丢弃。
    assert_eq!(HEARTBEAT_INTERVAL, Duration::from_secs(1));
    assert_eq!(TRUSTED_RTT_MAX, Duration::from_secs(10));
    assert!(HEARTBEAT_INTERVAL < TRUSTED_RTT_MAX);
}

#[test]
fn messages_roundtrip() {
    let cases = vec![
        (
            SessionMessage::Hello {
                session_id: "s1".into(),
                proto_version: SESSION_PROTO_VERSION,
                controller_name: "123456789".into(),
                nonce: vec![1, 2, 3],
                hmac: vec![9; 32],
                x25519_pub: vec![7; 32],
            },
            Lane::Control,
        ),
        (
            SessionMessage::HelloAck {
                accepted: true,
                reason: None,
                displays: vec![DisplayInfo {
                    id: 0,
                    width: 1920,
                    height: 1080,
                    name: "main".into(),
                    primary: true,
                }],
                x25519_pub: vec![8; 32],
                hmac_ack: vec![9; 32],
            },
            Lane::Control,
        ),
        (
            SessionMessage::VideoPacket {
                display: 0,
                seq: 42,
                codec: CodecId::Vp9,
                flags: VIDEO_FLAG_KEYFRAME,
                width: 640,
                height: 480,
                data: vec![0x10, 0x20, 0x30],
                capture_ts_us: 1_234_567,
            },
            Lane::Screen,
        ),
        (
            SessionMessage::Input(InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            }),
            Lane::Control,
        ),
        (SessionMessage::Heartbeat { t1_us: 42 }, Lane::Control),
        (
            SessionMessage::HeartbeatAck {
                t2_us: 43,
                t3_us: 44,
            },
            Lane::Control,
        ),
        (
            SessionMessage::Bye {
                reason: "done".into(),
            },
            Lane::Control,
        ),
    ];
    for (message, lane) in cases {
        let got = codec_roundtrip(message.clone(), lane);
        assert_eq!(got.lane, lane, "lane 应保持");
        assert_eq!(got.message, message, "消息应往返一致");
    }
}

/// 协商消息的编解码往返（`CodecOffer` / `CodecSelect` 走 `Control` lane）。
#[test]
fn codec_offer_and_select_roundtrip() {
    for message in [
        SessionMessage::CodecOffer {
            h264: true,
            vp9: true,
            h265: true,
            h265_444: false,
            want_444: true,
        },
        SessionMessage::CodecOffer {
            h264: true,
            vp9: true,
            h265: false,
            h265_444: false,
            want_444: false,
        },
        SessionMessage::CodecOffer {
            h264: false,
            vp9: true,
            h265: false,
            h265_444: true,
            want_444: true,
        },
    ] {
        let got = codec_roundtrip(message.clone(), Lane::Control);
        assert_eq!(got.message, message);
        assert_eq!(got.lane, Lane::Control);
    }
    for codec in [CodecId::Vp9, CodecId::H264, CodecId::H265] {
        let message = SessionMessage::CodecSelect { codec };
        let got = codec_roundtrip(message.clone(), Lane::Control);
        assert_eq!(got.message, message);
        assert_eq!(got.lane, Lane::Control);
    }
}

/// **会话中重协商走 `Screen` 车道**：`CodecSelect` 必须能在 `Screen` 车道往返。
///
/// 运行时回退换 codec 时，这条消息要和画面帧共享同一条 FIFO，才能排在旧 codec 的最后
/// 一帧之后。锁住「它不是一个只认 Control 车道的消息」。
#[test]
fn codec_select_roundtrips_on_screen_lane() {
    let message = SessionMessage::CodecSelect {
        codec: CodecId::H265,
    };
    let got = codec_roundtrip(message.clone(), Lane::Screen);
    assert_eq!(got.lane, Lane::Screen);
    assert_eq!(got.message, message);
}

/// 造一个显示器的元信息。
fn display(id: u32) -> DisplayInfo {
    DisplayInfo {
        id,
        width: 1280,
        height: 720,
        name: format!("d{id}"),
        primary: id == 0,
    }
}

/// 造一个目录项。
fn entry(name: &str) -> FileEntry {
    FileEntry {
        name: name.to_owned(),
        path: format!("/{name}"),
        is_dir: false,
        size: 4096,
        modified_ms: 1_700_000_000_000,
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "枚举全部变体平铺成一张表，拆开反而看不出覆盖面"
)]
fn all_session_variants_roundtrip() {
    // 锁的不变量：**每一个** `SessionMessage` 变体都能 bincode 编解码往返，且 lane 保持。
    //
    // 这是数据面的线上契约：`messages_roundtrip` 只覆盖了约 6 个变体，全部 `File*`、
    // `VideoPacket`、`SetQuality`、`SelectDisplay`、`Clipboard`、`ClipboardRequest`、
    // `DisplayList`、`HeartbeatAck` 从未被序列化过。某个变体的字段一旦漂移（改类型、
    // 调字段序），只有真机联调才会炸——这条用例把契约钉死在单测里。
    // 每个变体都带上非空与边界内容（空 entries、空 data、空字符串路径）。
    let cases: Vec<(SessionMessage, Lane)> = vec![
        (
            SessionMessage::Hello {
                session_id: "s1".into(),
                proto_version: SESSION_PROTO_VERSION,
                controller_name: "123456789".into(),
                nonce: vec![1, 2, 3],
                hmac: vec![9; 32],
                x25519_pub: vec![7; 32],
            },
            Lane::Control,
        ),
        (
            SessionMessage::HelloAck {
                accepted: false,
                reason: Some("拒绝".into()),
                displays: vec![],
                x25519_pub: vec![],
                hmac_ack: vec![],
            },
            Lane::Control,
        ),
        (
            SessionMessage::VideoPacket {
                display: 0,
                seq: 42,
                codec: CodecId::Vp9,
                flags: VIDEO_FLAG_KEYFRAME | VIDEO_FLAG_CONFIG,
                width: 640,
                height: 480,
                data: vec![0x10, 0x20, 0x30],
                capture_ts_us: 9_999,
            },
            Lane::Screen,
        ),
        // 边界：空 VP9 数据（编码器本轮无输出）+ 未知采集时刻。
        (
            SessionMessage::VideoPacket {
                display: 1,
                seq: 0,
                codec: CodecId::Vp9,
                flags: 0,
                width: 0,
                height: 0,
                data: vec![],
                capture_ts_us: 0,
            },
            Lane::Screen,
        ),
        (SessionMessage::RequestKeyframe { display: 2 }, Lane::Screen),
        (
            SessionMessage::ScreenConfig {
                display: 0,
                codec: CodecId::Vp9,
                width: 1920,
                height: 1080,
            },
            Lane::Screen,
        ),
        // 边界：全零 QoS 观测（含 v14 的「估计器无样本」语义：bw_kbps=0 / Normal）。
        (
            SessionMessage::QosFeedback {
                rtt_ms: 0,
                recv_kbps: 0,
                decode_ms: 0,
                backlog: 0,
                bw_kbps: 0,
                trend_permille: 0,
                trend_state: QOS_TREND_NORMAL,
                loss_permille: 0,
            },
            Lane::Screen,
        ),
        (
            SessionMessage::QosFeedback {
                rtt_ms: 250,
                recv_kbps: 4000,
                decode_ms: 17,
                backlog: 3,
                bw_kbps: 8000,
                trend_permille: 125,
                trend_state: QOS_TREND_OVERUSE,
                loss_permille: 12,
            },
            Lane::Screen,
        ),
        (
            SessionMessage::Input(InputEvent::MouseMove {
                x: -5,
                y: 100,
                display: 2,
            }),
            Lane::Control,
        ),
        (
            SessionMessage::Input(InputEvent::MouseButton {
                button: MouseButton::Middle,
                pressed: false,
            }),
            Lane::Control,
        ),
        (
            SessionMessage::Input(InputEvent::Wheel { dx: -3, dy: 9 }),
            Lane::Control,
        ),
        (
            SessionMessage::Input(InputEvent::Key(KeyEvent {
                code: 27,
                pressed: true,
                text: None,
                modifiers: 0b1010,
            })),
            Lane::Control,
        ),
        (SessionMessage::SelectDisplay { display: 1 }, Lane::Control),
        (
            SessionMessage::SetQuality {
                preset: QualityPreset::Hd,
            },
            Lane::Control,
        ),
        (
            SessionMessage::Clipboard {
                text: "剪贴板文本".into(),
            },
            Lane::Control,
        ),
        // 边界：空剪贴板文本。
        (
            SessionMessage::Clipboard {
                text: String::new(),
            },
            Lane::Control,
        ),
        (SessionMessage::ClipboardRequest, Lane::Control),
        (
            SessionMessage::DisplayList(vec![display(0), display(1)]),
            Lane::Control,
        ),
        // 边界：显示器列表为空（无显示器）。
        (SessionMessage::DisplayList(vec![]), Lane::Control),
        (SessionMessage::Heartbeat { t1_us: 0 }, Lane::Control),
        (
            SessionMessage::HeartbeatAck {
                t2_us: u64::MAX,
                t3_us: 1,
            },
            Lane::Control,
        ),
        // 边界：空结束原因。
        (
            SessionMessage::Bye {
                reason: String::new(),
            },
            Lane::Control,
        ),
        // 边界：根路径（`""` = 共享根）。
        (
            SessionMessage::FileListRequest {
                id: 1,
                path: String::new(),
            },
            Lane::File,
        ),
        (
            SessionMessage::FileList {
                id: 1,
                path: "/docs".into(),
                entries: vec![entry("a.txt"), entry("b.bin")],
            },
            Lane::File,
        ),
        // 边界：空目录。
        (
            SessionMessage::FileList {
                id: 2,
                path: "/empty".into(),
                entries: vec![],
            },
            Lane::File,
        ),
        (
            SessionMessage::FileDownloadRequest {
                id: 3,
                path: "/a.bin".into(),
            },
            Lane::File,
        ),
        // 边界：声明字节数为 u64 上限。
        (
            SessionMessage::FileUploadRequest {
                id: 4,
                path: "/big.bin".into(),
                size: u64::MAX,
            },
            Lane::File,
        ),
        (
            SessionMessage::FileAccept {
                id: 5,
                accepted: true,
                reason: None,
                size: 200 * 1024,
            },
            Lane::File,
        ),
        (
            SessionMessage::FileAccept {
                id: 6,
                accepted: false,
                reason: Some("被控端未开启文件共享".into()),
                size: 0,
            },
            Lane::File,
        ),
        (
            SessionMessage::FileChunk {
                id: 7,
                data: vec![0xCD; 4096],
            },
            Lane::File,
        ),
        // 边界：空数据块。
        (
            SessionMessage::FileChunk {
                id: 8,
                data: vec![],
            },
            Lane::File,
        ),
        (SessionMessage::FileDone { id: 9 }, Lane::File),
        (
            SessionMessage::FileError {
                id: 10,
                reason: "用户取消".into(),
            },
            Lane::File,
        ),
        // 编解码协商：三种能力组合都覆盖（全支持 / H.264+VP9 / 只有 VP9）。
        (
            SessionMessage::CodecOffer {
                h264: true,
                vp9: true,
                h265: true,
                h265_444: false,
                want_444: false,
            },
            Lane::Control,
        ),
        (
            SessionMessage::CodecOffer {
                h264: true,
                vp9: true,
                h265: false,
                h265_444: false,
                want_444: false,
            },
            Lane::Control,
        ),
        (
            SessionMessage::CodecOffer {
                h264: false,
                vp9: true,
                h265: false,
                h265_444: false,
                want_444: false,
            },
            Lane::Control,
        ),
        (
            SessionMessage::CodecSelect {
                codec: CodecId::Vp9,
            },
            Lane::Control,
        ),
        (
            SessionMessage::CodecSelect {
                codec: CodecId::H264,
            },
            Lane::Control,
        ),
        // 中途重协商走 Screen 车道（见 `CodecSelect` 文档）。
        (
            SessionMessage::CodecSelect {
                codec: CodecId::H265,
            },
            Lane::Screen,
        ),
        (SessionMessage::SetFrameRate { fps: 30 }, Lane::Control),
        (SessionMessage::SetFrameRate { fps: 60 }, Lane::Control),
        // 边界：被控端会把它钳到 [min_fps, 120]。
        (SessionMessage::SetFrameRate { fps: 0 }, Lane::Control),
        // 补丁：带一个 zstd 矩形与一个原始矩形（两种 flags 都覆盖）。
        (
            SessionMessage::RegionUpdate {
                display: 0,
                width: 1920,
                height: 1080,
                rects: vec![
                    RegionRect {
                        x: 2,
                        y: 4,
                        width: 64,
                        height: 32,
                        flags: REGION_FLAG_ZSTD,
                        data: vec![0x11; 96],
                    },
                    RegionRect {
                        x: 100,
                        y: 200,
                        width: 16,
                        height: 16,
                        flags: 0,
                        data: vec![0x22; 384],
                    },
                ],
                capture_ts_us: 4_242,
            },
            Lane::Screen,
        ),
        // 边界：空补丁 = 保活。
        (
            SessionMessage::RegionUpdate {
                display: 1,
                width: 2,
                height: 2,
                rects: vec![],
                capture_ts_us: 0,
            },
            Lane::Screen,
        ),
        (SessionMessage::LockScreen, Lane::Control),
        // 被控端遥测：满字段与全默认（空）各一条。
        (
            SessionMessage::HostStats(HostStats {
                platform: "windows".into(),
                encoder_backend: "NVENC".into(),
                encoder_name: "NVIDIA NVENC H.264".into(),
                encoder_adapter: "NVIDIA GeForce RTX 5070 Ti".into(),
                capture_backend: "WGC".into(),
                capture_adapter: "NVIDIA GeForce RTX 5070 Ti".into(),
                gpu_capture: true,
                gpu_encode: true,
                gpu_disabled: false,
                gpu_disabled_reason: String::new(),
                native_resolution: true,
                encode_width: 3840,
                encode_height: 2160,
                display_width: 3840,
                display_height: 2160,
                capture_us: 31_000,
                encode_ms: 3,
                fps: 60,
                bitrate_kbps: 12_000,
                sent_kbps: 8_500,
                skipped: 12,
                keyframes: 1,
                idr_kbps: 900,
                idr_bytes: 112_500,
                p_kbps: 7_600,
                changed_permille: 421,
                scale_permille: 1000,
                activity: HostActivity::Active,
                patch_mode: false,
                out_queue_depth: 2,
                out_queue_skips: 0,
                encoder_rebuilds: 0,
                forced_idrs: 1,
                capture_failures: 0,
                capture_fallbacks: 1,
                capture_open_fallbacks: 0,
                no_new_frame: 3,
            }),
            Lane::Control,
        ),
        (
            SessionMessage::HostStats(HostStats::default()),
            Lane::Control,
        ),
        // 远端光标形状（v9）。
        (
            SessionMessage::CursorShape {
                shape: CursorShape::IBeam,
            },
            Lane::Control,
        ),
        // 边界：远端隐藏光标（控制端保持默认箭头）。
        (
            SessionMessage::CursorShape {
                shape: CursorShape::Hidden,
            },
            Lane::Control,
        ),
        // 会话内路径迁移（v12）。
        (
            SessionMessage::PathMigratePrepare { attempt: 1 },
            Lane::Control,
        ),
        (
            SessionMessage::PathMigrateReady { attempt: 1 },
            Lane::Control,
        ),
        (SessionMessage::PathFreeze { attempt: 1 }, Lane::Control),
        (SessionMessage::PathFrozen { attempt: 1 }, Lane::Control),
        (SessionMessage::PathCommit { attempt: 1 }, Lane::Control),
        (
            SessionMessage::PathAbort {
                attempt: 1,
                reason: "打洞失败".into(),
            },
            Lane::Control,
        ),
    ];
    for (message, lane) in cases {
        let got = codec_roundtrip(message.clone(), lane);
        assert_eq!(got.lane, lane, "lane 应保持：{message:?}");
        assert_eq!(got.message, message, "消息应往返一致");
    }
}

#[test]
fn unknown_session_variant_is_rejected() {
    // 锁的不变量：数据面收到**未知的 `SessionMessage` 判别式**（lane 合法、长度合法、
    // 但枚举序号越界）必须报错，既不能静默接受也不能 panic。
    //
    // 这是数据面的「版本门控等价物」：控制通道有 `client_supports_remote` 挡住老客户端，
    // 数据面没有——版本漂移最可能的表现就是发来一个本端不认识的新变体，必须干净地拒绝。
    // bincode 1.3 默认 fixint 编码：枚举判别式是 u32 小端（见 `bincode::serialize` 的
    // `DefaultOptions::new().with_fixint_encoding()`），故越界值用 u32 构造。
    let mut dec = SessionCodec::new();
    let mut buf = BytesMut::new();
    let payload = u32::MAX.to_le_bytes();
    // 长度 = 1 字节 lane + 载荷长度。
    buf.put_u32(u32::try_from(1 + payload.len()).unwrap());
    buf.put_u8(Lane::Control.as_u8());
    buf.put_slice(&payload);
    assert!(dec.decode(&mut buf).is_err(), "越界的枚举判别式必须被拒绝");
}

/// 固定的 `Hello`（判别式/字节恒等机械锁用；字段值覆盖二进制与字符串两类）。
///
/// `proto_version` 刻意写成**字面量 3**、而不是 [`SESSION_PROTO_VERSION`]：这条测试锁的是
/// `Hello` 的**字节形状**（字段顺序、长度前缀位置），不是当前协议版本。每次抬版本都去改
/// `FROZEN_HELLO_BYTES` 会让「形状没变」这一断言失去意义。
fn frozen_hello() -> SessionMessage {
    SessionMessage::Hello {
        session_id: "sess-1".into(),
        proto_version: 3,
        controller_name: "111111111".into(),
        nonce: vec![1, 2, 3, 4],
        hmac: vec![7u8; 32],
        x25519_pub: vec![9u8; 32],
    }
}

/// 固定的 `HelloAck`（同上）。
fn frozen_hello_ack() -> SessionMessage {
    SessionMessage::HelloAck {
        accepted: true,
        reason: None,
        displays: vec![DisplayInfo {
            id: 0,
            width: 1920,
            height: 1080,
            name: "main".into(),
            primary: true,
        }],
        x25519_pub: vec![8u8; 32],
        hmac_ack: vec![6u8; 32],
    }
}

/// **判别式黄金测试**：逐个断言 `SessionMessage` 每个变体的序号。
///
/// 锁的不变量（见 [`SessionMessage`] 的判别式布局说明与计划「硬约束 2」）：
/// `Hello` = 0、`HelloAck` = 1，新变体一律**追加在末尾**。两端靠「先解出 `Hello`、读到
/// `proto_version`、再明文干净拒绝」实现混合版本不断链；任何**插入式**改动（把新变体插到
/// 中间）都会让判别式错位，使 `Hello`/`HelloAck` 不再是 0/1，整个方案立刻退化成 bincode
/// 解码失败导致的硬断链。bincode 1.3 默认 fixint：判别式是 u32 小端，故直接读前 4 字节。
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "逐个变体平铺成一张判别式表，拆开反而看不出「只追加、不插入」的契约"
)]
fn discriminant_golden() {
    let cases: Vec<(&str, SessionMessage, u32)> = vec![
        ("Hello", frozen_hello(), 0),
        ("HelloAck", frozen_hello_ack(), 1),
        (
            "Input",
            SessionMessage::Input(InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            }),
            2,
        ),
        (
            "SelectDisplay",
            SessionMessage::SelectDisplay { display: 0 },
            3,
        ),
        (
            "SetQuality",
            SessionMessage::SetQuality {
                preset: QualityPreset::Hd,
            },
            4,
        ),
        (
            "Clipboard",
            SessionMessage::Clipboard { text: "x".into() },
            5,
        ),
        ("ClipboardRequest", SessionMessage::ClipboardRequest, 6),
        ("DisplayList", SessionMessage::DisplayList(vec![]), 7),
        ("Heartbeat", SessionMessage::Heartbeat { t1_us: 0 }, 8),
        (
            "HeartbeatAck",
            SessionMessage::HeartbeatAck { t2_us: 0, t3_us: 0 },
            9,
        ),
        (
            "Bye",
            SessionMessage::Bye {
                reason: String::new(),
            },
            10,
        ),
        (
            "FileListRequest",
            SessionMessage::FileListRequest {
                id: 1,
                path: String::new(),
            },
            11,
        ),
        (
            "FileList",
            SessionMessage::FileList {
                id: 1,
                path: "/".into(),
                entries: vec![],
            },
            12,
        ),
        (
            "FileDownloadRequest",
            SessionMessage::FileDownloadRequest {
                id: 1,
                path: "/a".into(),
            },
            13,
        ),
        (
            "FileUploadRequest",
            SessionMessage::FileUploadRequest {
                id: 1,
                path: "/a".into(),
                size: 0,
            },
            14,
        ),
        (
            "FileAccept",
            SessionMessage::FileAccept {
                id: 1,
                accepted: true,
                reason: None,
                size: 0,
            },
            15,
        ),
        (
            "FileChunk",
            SessionMessage::FileChunk {
                id: 1,
                data: vec![],
            },
            16,
        ),
        ("FileDone", SessionMessage::FileDone { id: 1 }, 17),
        (
            "FileError",
            SessionMessage::FileError {
                id: 1,
                reason: String::new(),
            },
            18,
        ),
        (
            "VideoPacket",
            SessionMessage::VideoPacket {
                display: 0,
                seq: 0,
                codec: CodecId::Vp9,
                flags: 0,
                width: 0,
                height: 0,
                data: vec![],
                capture_ts_us: 0,
            },
            19,
        ),
        (
            "RequestKeyframe",
            SessionMessage::RequestKeyframe { display: 0 },
            20,
        ),
        (
            "ScreenConfig",
            SessionMessage::ScreenConfig {
                display: 0,
                codec: CodecId::Vp9,
                width: 0,
                height: 0,
            },
            21,
        ),
        (
            "QosFeedback",
            SessionMessage::QosFeedback {
                rtt_ms: 0,
                recv_kbps: 0,
                decode_ms: 0,
                backlog: 0,
                bw_kbps: 0,
                trend_permille: 0,
                trend_state: QOS_TREND_NORMAL,
                loss_permille: 0,
            },
            22,
        ),
        (
            "CodecOffer",
            SessionMessage::CodecOffer {
                h264: true,
                vp9: true,
                h265: true,
                h265_444: false,
                want_444: false,
            },
            23,
        ),
        (
            "CodecSelect",
            SessionMessage::CodecSelect {
                codec: CodecId::H264,
            },
            24,
        ),
        ("SetFrameRate", SessionMessage::SetFrameRate { fps: 60 }, 25),
        (
            "RegionUpdate",
            SessionMessage::RegionUpdate {
                display: 0,
                width: 0,
                height: 0,
                rects: vec![],
                capture_ts_us: 0,
            },
            26,
        ),
        ("LockScreen", SessionMessage::LockScreen, 27),
        (
            "HostStats",
            SessionMessage::HostStats(HostStats::default()),
            28,
        ),
        (
            "CursorShape",
            SessionMessage::CursorShape {
                shape: CursorShape::IBeam,
            },
            29,
        ),
        (
            "AudioStatus",
            SessionMessage::AudioStatus {
                enabled: true,
                available: true,
                reason: None,
                codec: AudioCodec::Opus,
                sample_rate: 48_000,
                channels: 2,
                bitrate_kbps: 96,
            },
            30,
        ),
        (
            "AudioPacket",
            SessionMessage::AudioPacket {
                seq: 1,
                capture_ts_us: 0,
                data: vec![],
            },
            31,
        ),
        (
            "SetAudioEnabled",
            SessionMessage::SetAudioEnabled { enabled: true },
            32,
        ),
        (
            "PathMigratePrepare",
            SessionMessage::PathMigratePrepare { attempt: 1 },
            33,
        ),
        (
            "PathMigrateReady",
            SessionMessage::PathMigrateReady { attempt: 1 },
            34,
        ),
        ("PathFreeze", SessionMessage::PathFreeze { attempt: 1 }, 35),
        ("PathFrozen", SessionMessage::PathFrozen { attempt: 1 }, 36),
        ("PathCommit", SessionMessage::PathCommit { attempt: 1 }, 37),
        (
            "PathAbort",
            SessionMessage::PathAbort {
                attempt: 1,
                reason: String::new(),
            },
            38,
        ),
    ];
    for (name, msg, want) in &cases {
        let bytes = bincode::serialize(msg).unwrap();
        let got = u32::from_le_bytes(bytes[..4].try_into().unwrap());
        assert_eq!(got, *want, "变体 `{name}` 的判别式错位（应为 {want}）");
    }
    // 序号必须连续无洞：任何「删一个变体」的改动都会让这张表与实现脱节。
    for (i, (_, _, want)) in cases.iter().enumerate() {
        assert_eq!(usize::try_from(*want).unwrap(), i, "判别式必须从 0 起连续");
    }
}

/// **v14：`QosFeedback` 追加的四个带宽估计字段 bincode 往返保真**。
///
/// 锁三件事：① 新字段位于既有四个字段**之后**（线上字节长度固定为
/// `4（判别式）+ 5×4（u32）+ 2（i16）+ 1（u8）+ 2（u16）= 29`，顺序/类型漂移会立刻改长度）；
/// ② `trend_permille` 的负值（`i16`）与边界值往返不变号、不截断；③ 全零快照（无样本）与
/// 满边界快照都能编解码。
#[test]
fn qos_feedback_v14_bandwidth_fields_roundtrip() {
    let cases = [
        SessionMessage::QosFeedback {
            rtt_ms: 42,
            recv_kbps: 9_000,
            decode_ms: 11,
            backlog: 2,
            bw_kbps: 8_000,
            trend_permille: -450,
            trend_state: QOS_TREND_UNDERUSE,
            loss_permille: 37,
        },
        SessionMessage::QosFeedback {
            rtt_ms: 0,
            recv_kbps: 0,
            decode_ms: 0,
            backlog: 0,
            bw_kbps: 0,
            trend_permille: 0,
            trend_state: QOS_TREND_NORMAL,
            loss_permille: 0,
        },
        SessionMessage::QosFeedback {
            rtt_ms: u32::MAX,
            recv_kbps: u32::MAX,
            decode_ms: u32::MAX,
            backlog: u32::MAX,
            bw_kbps: u32::MAX,
            trend_permille: i16::MIN,
            trend_state: QOS_TREND_OVERUSE,
            loss_permille: u16::MAX,
        },
    ];
    for msg in cases {
        let bytes = bincode::serialize(&msg).expect("QosFeedback 应能 bincode 编码");
        assert_eq!(
            bytes.len(),
            29,
            "v14 QosFeedback 线上长度应为 29 字节（字段顺序/类型漂移）"
        );
        let back: SessionMessage =
            bincode::deserialize(&bytes).expect("QosFeedback 应能 bincode 解码");
        assert_eq!(back, msg, "QosFeedback 往返后逐字段必须相等");
    }
}

/// **`HostStats` bincode 往返**：满字段与全默认各走一遍编解码。
///
/// 它是 v8 新增的**唯一**大结构（36 个字段），字段顺序/类型漂移只会到真机联调才暴露；
/// 这里把「编解码后逐字段相等」钉死在单测里。`HostActivity` 的判别式也一并锁住。
#[test]
fn host_stats_roundtrip() {
    let full = HostStats {
        platform: "windows".into(),
        encoder_backend: "Intel QSV".into(),
        encoder_name: "H.264 MFT".into(),
        encoder_adapter: "Intel UHD Graphics 770".into(),
        capture_backend: "DXGI".into(),
        capture_adapter: "Intel UHD Graphics 770".into(),
        gpu_capture: true,
        gpu_encode: true,
        gpu_disabled: true,
        gpu_disabled_reason: "设备丢失".into(),
        native_resolution: false,
        encode_width: 1920,
        encode_height: 1080,
        display_width: 2560,
        display_height: 1440,
        capture_us: 8_250,
        encode_ms: 13,
        fps: 30,
        bitrate_kbps: 6_000,
        sent_kbps: 4_321,
        skipped: 7,
        keyframes: 2,
        idr_kbps: 512,
        idr_bytes: 64_000,
        p_kbps: 3_809,
        changed_permille: 37,
        scale_permille: 750,
        activity: HostActivity::Ui,
        patch_mode: true,
        out_queue_depth: 1,
        out_queue_skips: 4,
        encoder_rebuilds: 1,
        forced_idrs: 2,
        capture_failures: 3,
        capture_fallbacks: 5,
        capture_open_fallbacks: 1,
        no_new_frame: 6,
    };
    for stats in [full, HostStats::default()] {
        let bytes = bincode::serialize(&stats).unwrap();
        let back: HostStats = bincode::deserialize(&bytes).unwrap();
        assert_eq!(back, stats);
    }
    // `HostActivity` 的判别式是 u32 小端、按声明顺序：Ui = 0 / Mixed = 1 / Active = 2。
    for (activity, want) in [
        (HostActivity::Ui, 0u32),
        (HostActivity::Mixed, 1),
        (HostActivity::Active, 2),
    ] {
        let bytes = bincode::serialize(&activity).unwrap();
        assert_eq!(u32::from_le_bytes(bytes[..4].try_into().unwrap()), want);
        assert_ne!(activity.label(), "");
    }
}

/// **`CodecId` 判别式黄金测试**：`Vp9 = 0`、`H264 = 1`、`H265 = 2`，新值只能追加在末尾。
///
/// `CodecId` 是 `VideoPacket` / `ScreenConfig` / `CodecSelect` 的字段，同一个 bincode 枚举
/// 编码规则（u32 小端判别式）。把 `H264` 插到 `Vp9` 前面会让老端的 `Vp9` 解码成 `H264`，
/// 画面直接花屏且没有任何版本错误可查——故单独锁一条。
#[test]
fn codec_id_discriminants_are_stable() {
    for (codec, want) in [(CodecId::Vp9, 0u32), (CodecId::H264, 1), (CodecId::H265, 2)] {
        let bytes = bincode::serialize(&codec).unwrap();
        let got = u32::from_le_bytes(bytes[..4].try_into().unwrap());
        assert_eq!(got, want, "CodecId::{codec:?} 的判别式错位");
    }
}

/// **`AudioCodec` 判别式锁**：线上枚举只能追加，不能插入/重排。
#[test]
fn audio_codec_discriminants_are_stable() {
    let bytes = bincode::serialize(&AudioCodec::Opus).unwrap();
    let got = u32::from_le_bytes(bytes[..4].try_into().unwrap());
    assert_eq!(got, 0, "AudioCodec::Opus 的判别式错位");
}

/// **音频消息编解码 + lane 契约**：`AudioPacket` 走 `Audio` lane；状态与启停走 `Control`
/// （它们绝不能丢，且与视频/音频数据面无关）。
#[test]
fn audio_messages_roundtrip() {
    let cases = vec![
        (
            SessionMessage::AudioStatus {
                enabled: true,
                available: true,
                reason: Some("设备切换中".into()),
                codec: AudioCodec::Opus,
                sample_rate: 48_000,
                channels: 2,
                bitrate_kbps: 96,
            },
            Lane::Control,
        ),
        (
            SessionMessage::AudioPacket {
                seq: 7,
                capture_ts_us: 1_234_567,
                data: vec![1, 2, 3, 4],
            },
            Lane::Audio,
        ),
        (
            SessionMessage::SetAudioEnabled { enabled: false },
            Lane::Control,
        ),
    ];
    for (message, lane) in cases {
        let got = codec_roundtrip(message.clone(), lane);
        assert_eq!(got.lane, lane, "{message:?}");
        assert_eq!(got.message, message);
    }
    assert_eq!(Lane::from_u8(3), Some(Lane::Audio));
    assert_eq!(Lane::Audio.as_u8(), 3);
    assert_eq!(Lane::from_u8(4), None);
}

/// **`Hello` / `HelloAck` 字节恒等测试**：固定输入编码后比对精确字节向量。
///
/// 锁的不变量（计划「硬约束 1」）：这两个结构**一个字都不能加、不能改**，`DisplayInfo`
/// （内嵌在 `HelloAck.displays`）也一样。它们承载「混合版本先解出 `Hello`、读到
/// `proto_version`、再明文干净拒绝」这条路径；改坏它，混合版本就会退化成 bincode 解码失败
/// 导致的硬断链。
#[test]
fn hello_and_helloack_wire_bytes_are_frozen() {
    assert_eq!(
        bincode::serialize(&frozen_hello()).unwrap(),
        FROZEN_HELLO_BYTES,
        "Hello 的线上字节变了——混合版本的干净拒绝方案会塌掉"
    );
    assert_eq!(
        bincode::serialize(&frozen_hello_ack()).unwrap(),
        FROZEN_HELLO_ACK_BYTES,
        "HelloAck 的线上字节变了（含内嵌的 DisplayInfo）——同上"
    );
}

#[test]
fn short_length_prefix_awaits_more_data() {
    // 锁的不变量：长度前缀不足 4 字节时必须返回 `Ok(None)`（半包，等待更多数据），
    // 而不是报错或 panic——读循环据此保留缓冲、下次读齐了再解。
    for n in 0..LENGTH_PREFIX {
        let mut dec = SessionCodec::new();
        let mut buf = BytesMut::from(&vec![0u8; n][..]);
        assert!(
            dec.decode(&mut buf).unwrap().is_none(),
            "长度前缀只有 {n} 字节时应为半包（Ok(None)）"
        );
    }
}

#[test]
fn key_event_roundtrips_through_input() {
    let ev = InputEvent::Key(KeyEvent {
        code: 65,
        pressed: false,
        text: Some("A".into()),
        modifiers: 0b001,
    });
    let got = codec_roundtrip(SessionMessage::Input(ev.clone()), Lane::Control);
    assert_eq!(got.message, SessionMessage::Input(ev));
}

#[test]
fn oversize_frame_is_rejected_on_encode_and_decode() {
    // 编码侧：载荷超过上限。
    let mut enc = SessionCodec::new();
    enc.set_max_frame(8);
    let mut wire = BytesMut::new();
    let big = SessionMessage::VideoPacket {
        display: 0,
        seq: 0,
        codec: CodecId::Vp9,
        flags: 0,
        width: 1,
        height: 1,
        data: vec![0u8; 64],
        capture_ts_us: 0,
    };
    assert!(enc.encode(SessionFrame::screen(big), &mut wire).is_err());

    // 解码侧：伪造一个声明超大长度的头。
    let mut dec = SessionCodec::new();
    let mut buf = BytesMut::new();
    buf.put_u32(u32::try_from(MAX_SESSION_FRAME + 1).unwrap());
    buf.put_u8(0);
    assert!(dec.decode(&mut buf).is_err(), "超限长度应被拒绝");
}

#[test]
fn zero_length_frame_is_rejected() {
    let mut dec = SessionCodec::new();
    let mut buf = BytesMut::new();
    buf.put_u32(0);
    assert!(dec.decode(&mut buf).is_err(), "长度为 0 缺少 lane，应拒绝");
}

#[test]
fn invalid_lane_is_rejected() {
    let mut dec = SessionCodec::new();
    let mut buf = BytesMut::new();
    // 长度 2：1 字节 lane + 1 字节垃圾载荷。
    buf.put_u32(2);
    buf.put_u8(0xFF);
    buf.put_u8(0x00);
    assert!(dec.decode(&mut buf).is_err(), "未知 lane 应拒绝");
}

#[test]
fn malformed_payload_is_rejected() {
    let mut dec = SessionCodec::new();
    let mut buf = BytesMut::new();
    // 合法 lane、非法 bincode 载荷。
    buf.put_u32(4);
    buf.put_u8(0);
    buf.put_slice(&[0xFF, 0xFF, 0xFF]);
    assert!(dec.decode(&mut buf).is_err(), "非法 bincode 应拒绝");
}

#[test]
fn split_delivery_reassembles() {
    let mut enc = SessionCodec::new();
    let mut wire = BytesMut::new();
    enc.encode(
        SessionFrame::control(SessionMessage::Heartbeat { t1_us: 7 }),
        &mut wire,
    )
    .unwrap();
    let tail = wire.split_off(2);

    let mut dec = SessionCodec::new();
    assert!(dec.decode(&mut wire).unwrap().is_none(), "半包应返回 None");
    wire.extend_from_slice(&tail);
    assert_eq!(
        dec.decode(&mut wire).unwrap().unwrap().message,
        SessionMessage::Heartbeat { t1_us: 7 }
    );
}

#[test]
fn encrypted_frames_roundtrip_and_differ_from_plaintext() {
    let key = [5u8; 32];
    let mut enc = SessionCodec::new();
    enc.set_cipher(Cipher::new(key).unwrap());
    assert!(enc.is_encrypted());
    let mut wire = BytesMut::new();
    enc.encode(
        SessionFrame::control(SessionMessage::Bye { reason: "x".into() }),
        &mut wire,
    )
    .unwrap();

    // 明文编解码器读密文应失败（证明真的加密了）。
    let mut plain = SessionCodec::new();
    let mut copy = wire.clone();
    assert!(plain.decode(&mut copy).is_err());

    // 正确密钥可解。
    let mut dec = SessionCodec::new();
    dec.set_cipher(Cipher::new(key).unwrap());
    let got = dec.decode(&mut wire).unwrap().unwrap();
    assert_eq!(got.message, SessionMessage::Bye { reason: "x".into() });
}

#[test]
fn plan_controller_handshake_encodes_a_hello_frame() {
    let plan = plan_controller_handshake("sess-1", "tok", "123456789").unwrap();
    let mut dec = SessionCodec::new();
    let mut buf = BytesMut::from(&plan.hello_frame[..]);
    let frame = dec.decode(&mut buf).unwrap().unwrap();
    assert_eq!(frame.lane, Lane::Control);
    match frame.message {
        SessionMessage::Hello {
            session_id,
            proto_version,
            controller_name,
            x25519_pub,
            ..
        } => {
            assert_eq!(session_id, "sess-1");
            assert_eq!(proto_version, SESSION_PROTO_VERSION);
            assert_eq!(controller_name, "123456789");
            assert_eq!(x25519_pub.len(), 32);
        }
        other => panic!("应为 Hello，实得 {other:?}"),
    }
}

/// **明文线上字节冻结**：编码结果必须仍等于「u32 大端长度 ‖ lane ‖ bincode 载荷」，
/// 三条编码入口（`encode` / `encode_frame_bytes` / `encode_frame_owned`）输出逐字节一致。
#[test]
fn plaintext_wire_layout_is_unchanged() {
    let msg = SessionMessage::Heartbeat {
        t1_us: 0x0102_0304_0506_0708,
    };
    let payload = bincode::serialize(&msg).unwrap();
    let mut want = Vec::new();
    want.extend_from_slice(&u32::try_from(1 + payload.len()).unwrap().to_be_bytes());
    want.push(Lane::Control.as_u8());
    want.extend_from_slice(&payload);

    let frame = SessionFrame::control(msg);
    let mut enc = SessionCodec::new();
    assert_eq!(enc.encode_frame_bytes(&frame).unwrap(), want);
    assert_eq!(enc.encode_frame_owned(frame.clone()).unwrap(), want);

    let mut wire = BytesMut::new();
    enc.encode(frame.clone(), &mut wire).unwrap();
    assert_eq!(&wire[..], &want[..]);

    // Hello 帧（握手预编码路径）同样必须等于「帧头 + 冻结的 Hello 载荷」。
    let hello_frame = SessionFrame::control(frozen_hello());
    let mut hello_want = Vec::new();
    hello_want.extend_from_slice(
        &u32::try_from(1 + FROZEN_HELLO_BYTES.len())
            .unwrap()
            .to_be_bytes(),
    );
    hello_want.push(Lane::Control.as_u8());
    hello_want.extend_from_slice(FROZEN_HELLO_BYTES);
    assert_eq!(
        SessionCodec::new()
            .encode_frame_bytes(&hello_frame)
            .unwrap(),
        hello_want,
        "Hello 帧线上字节不能变"
    );

    let mut dec = SessionCodec::new();
    let got = dec.decode(&mut wire).unwrap().unwrap();
    assert_eq!(got, frame);
    assert!(wire.is_empty(), "解出一帧后缓冲应恰好消费完");
}

/// **密文线上字节等价旧实现**：与「`bincode::serialize` + `Cipher::seal` + 手写帧头」
/// 逐字节一致；长度关系恒为 明文 N → 载荷 N+16（密文 ‖ tag）→ 整帧 5+N+16。
#[test]
fn encrypted_wire_layout_matches_legacy_seal_path() {
    let key = [0x42u8; 32];
    let messages = [
        SessionMessage::Heartbeat { t1_us: 99 },
        SessionMessage::Clipboard {
            text: "剪贴板".into(),
        },
        SessionMessage::VideoPacket {
            display: 1,
            seq: 7,
            codec: CodecId::H264,
            flags: VIDEO_FLAG_KEYFRAME,
            width: 1280,
            height: 720,
            data: vec![0xA5; 3000],
            capture_ts_us: 123,
        },
        SessionMessage::Bye {
            reason: "done".into(),
        },
    ];
    let lane_of = |msg: &SessionMessage| {
        if matches!(msg, SessionMessage::VideoPacket { .. }) {
            Lane::Screen
        } else {
            Lane::Control
        }
    };
    // 旧实现（参考路径）：bincode::serialize → Cipher::seal → 手写帧头。
    let legacy_frame = |sealer: &mut Cipher, msg: &SessionMessage, lane: Lane| -> Vec<u8> {
        let payload = bincode::serialize(msg).unwrap();
        let ct = sealer.seal(&payload).unwrap();
        assert_eq!(
            ct.len(),
            payload.len() + 16,
            "密文长度应为明文 + 16 字节 tag"
        );
        let mut want = Vec::new();
        want.extend_from_slice(&u32::try_from(1 + ct.len()).unwrap().to_be_bytes());
        want.push(lane.as_u8());
        want.extend_from_slice(&ct);
        assert_eq!(
            want.len(),
            5 + payload.len() + 16,
            "整帧长度应为 5 + N + 16"
        );
        want
    };
    let fresh_codec = || {
        let mut codec = SessionCodec::new();
        codec.set_cipher(Cipher::new(key).unwrap());
        codec
    };

    // 三条编码入口各自从 nonce 0 出发，逐帧与旧实现逐字节比对。
    for (i, msg) in messages.iter().enumerate() {
        let lane = lane_of(msg);
        let frame = SessionFrame {
            lane,
            message: msg.clone(),
        };
        let mut legacy_a = Cipher::new(key).unwrap();
        assert_eq!(
            fresh_codec().encode_frame_bytes(&frame).unwrap(),
            legacy_frame(&mut legacy_a, msg, lane),
            "第 {i} 帧 encode_frame_bytes 与旧实现不一致"
        );
        let mut legacy_b = Cipher::new(key).unwrap();
        assert_eq!(
            fresh_codec().encode_frame_owned(frame.clone()).unwrap(),
            legacy_frame(&mut legacy_b, msg, lane),
            "第 {i} 帧 encode_frame_owned 与旧实现不一致"
        );
        let mut legacy_c = Cipher::new(key).unwrap();
        let mut codec = fresh_codec();
        let mut wire = BytesMut::new();
        codec.encode(frame, &mut wire).unwrap();
        assert_eq!(
            &wire[..],
            &legacy_frame(&mut legacy_c, msg, lane)[..],
            "第 {i} 帧 Encoder::encode 与旧实现不一致"
        );
        assert_eq!(codec.cipher.as_ref().unwrap().counter(), 1);
    }

    // 连续多帧：单一编码器的 nonce 推进与旧路径逐帧 `seal` 完全同步。
    let mut codec = fresh_codec();
    let mut legacy = Cipher::new(key).unwrap();
    let mut wire = BytesMut::new();
    let mut want = Vec::new();
    for msg in &messages {
        let lane = lane_of(msg);
        codec
            .encode(
                SessionFrame {
                    lane,
                    message: msg.clone(),
                },
                &mut wire,
            )
            .unwrap();
        want.extend_from_slice(&legacy_frame(&mut legacy, msg, lane));
    }
    assert_eq!(&wire[..], &want[..], "连续多帧密文流应与旧实现一致");
    assert_eq!(codec.cipher.as_ref().unwrap().counter(), 4);
    assert_eq!(legacy.counter(), 4);
}

/// 密文多帧连续解码：每帧原地解密不破坏 `src` 中的后续帧；
/// 篡改密文/tag、密文短于 tag 都必须是 `InvalidData`（中文文案，不 panic、不静默接受）。
#[test]
fn encrypted_stream_and_tamper_paths() {
    let key = [0x24u8; 32];
    let mut enc = SessionCodec::new();
    enc.set_cipher(Cipher::new(key).unwrap());
    let mut dec = SessionCodec::new();
    dec.set_cipher(Cipher::new(key).unwrap());

    let msgs = [
        SessionMessage::Heartbeat { t1_us: 1 },
        SessionMessage::Clipboard {
            text: "abc".repeat(50),
        },
        SessionMessage::HeartbeatAck { t2_us: 2, t3_us: 3 },
    ];
    let mut wire = BytesMut::new();
    for msg in &msgs {
        enc.encode(SessionFrame::control(msg.clone()), &mut wire)
            .unwrap();
    }
    for msg in &msgs {
        let got = dec.decode(&mut wire).unwrap().expect("应解出一帧");
        assert_eq!(got.message, *msg);
    }
    assert!(wire.is_empty());

    // 篡改密文区 / tag 末字节：必须 InvalidData。
    let tamper_cases: [TamperCase; 2] = [
        ("密文首字节", |b: &mut BytesMut| {
            b[LENGTH_PREFIX + 1] ^= 0xFF;
        }),
        ("tag 末字节", |b: &mut BytesMut| {
            let n = b.len();
            b[n - 1] ^= 0x01;
        }),
    ];
    for (name, tamper) in tamper_cases {
        let mut enc = SessionCodec::new();
        enc.set_cipher(Cipher::new(key).unwrap());
        let mut bad = BytesMut::new();
        enc.encode(
            SessionFrame::control(SessionMessage::Bye {
                reason: "tamper".into(),
            }),
            &mut bad,
        )
        .unwrap();
        tamper(&mut bad);
        let mut dec = SessionCodec::new();
        dec.set_cipher(Cipher::new(key).unwrap());
        let err = dec.decode(&mut bad).unwrap_err();
        assert_eq!(
            err.kind(),
            io::ErrorKind::InvalidData,
            "{name} 应报 InvalidData"
        );
        assert_ne!(err.to_string(), "");
    }

    // 密文区短于 tag（载荷仅 5 字节）：同样 InvalidData。
    let mut short = BytesMut::new();
    short.put_u32(1 + 5);
    short.put_u8(Lane::Control.as_u8());
    short.put_slice(&[0u8; 5]);
    let mut dec = SessionCodec::new();
    dec.set_cipher(Cipher::new(key).unwrap());
    let err = dec.decode(&mut short).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(
        err.to_string().contains("AEAD"),
        "解密失败文案应保留 AEAD 说明：{err}"
    );
}

/// 编码出错（超限）后暂存缓冲必须能被下一帧正确复用，且失败帧不向 `dst` 写任何字节。
#[test]
fn scratch_reuse_survives_encode_errors() {
    let mut enc = SessionCodec::new();
    enc.set_max_frame(16);
    let mut wire = BytesMut::new();
    let big = SessionMessage::Clipboard {
        text: "x".repeat(100),
    };
    assert!(enc.encode(SessionFrame::control(big), &mut wire).is_err());
    assert!(wire.is_empty(), "超限帧不应写入 dst");

    let ok = SessionMessage::Heartbeat { t1_us: 5 };
    enc.encode(SessionFrame::control(ok.clone()), &mut wire)
        .unwrap();
    let mut dec = SessionCodec::new();
    assert_eq!(
        dec.decode(&mut wire).unwrap().unwrap().message,
        ok,
        "出错后复用的暂存缓冲不应残留上一帧内容"
    );
}
