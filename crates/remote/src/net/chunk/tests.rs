use super::*;

/// 生成可区分的确定性测试帧（不同 seed 内容不同）。
fn test_frame(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| {
            let a = u8::try_from(i % 251).unwrap();
            let s = seed.wrapping_mul(31);
            a.wrapping_mul(7).wrapping_add(s)
        })
        .collect()
}

fn t0() -> Instant {
    Instant::now()
}

fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

fn plain_header(frame_id: u32, idx: u16, count: u16, frame_len: u32) -> ChunkHeader {
    ChunkHeader::new(frame_id, idx, count, frame_len, ChunkLane::Video, 0)
}

// ---------------- 头布局冻结 ----------------

#[test]
fn header_layout_is_frozen_16_bytes_big_endian() {
    let header = ChunkHeader {
        frame_id: 0x0102_0304,
        chunk_idx: 0x0506,
        chunk_count: 0x0708,
        frame_len: 0x090A_0B0C,
        lane: ChunkLane::VideoKey,
        flags: FLAG_PARITY,
        reserved: 0x0D0E,
    };
    let bytes = header.encode();
    assert_eq!(bytes.len(), 16);
    assert_eq!(
        bytes,
        [
            0x01, 0x02, 0x03, 0x04, // frame_id
            0x05, 0x06, // chunk_idx
            0x07, 0x08, // chunk_count
            0x09, 0x0A, 0x0B, 0x0C, // frame_len
            0x02, // lane = VideoKey
            0x01, // flags = parity
            0x0D, 0x0E, // reserved
        ]
    );
    // 往返一致（reserved 原样保留在结构体里；线上发送方恒写 0）。
    assert_eq!(ChunkHeader::parse(&bytes).unwrap(), header);
    // 字段偏移逐一核对（防止相邻字段写错位置）。
    let mut probe = ChunkHeader::new(0, 0, 1, 1, ChunkLane::Control, 0);
    probe.frame_id = 0x1122_3344;
    assert_eq!(probe.encode()[0..4], [0x11, 0x22, 0x33, 0x44]);
    probe.chunk_idx = 0x5566;
    assert_eq!(probe.encode()[4..6], [0x55, 0x66]);
    probe.chunk_count = 0x7788;
    assert_eq!(probe.encode()[6..8], [0x77, 0x88]);
    probe.frame_len = 0x99AA_BBCC;
    assert_eq!(probe.encode()[8..12], [0x99, 0xAA, 0xBB, 0xCC]);
}

#[test]
fn lane_wire_values_are_frozen_and_ordered_by_priority() {
    let expected = [
        (ChunkLane::Control, 0u8),
        (ChunkLane::Audio, 1),
        (ChunkLane::VideoKey, 2),
        (ChunkLane::Video, 3),
        (ChunkLane::File, 4),
    ];
    for (lane, byte) in expected {
        assert_eq!(lane.as_u8(), byte);
        assert_eq!(lane.priority(), byte);
        assert_eq!(ChunkLane::from_u8(byte), Some(lane));
        assert_eq!(ChunkHeader::new(1, 0, 1, 1, lane, 0).encode()[12], byte);
    }
    assert_eq!(ChunkLane::from_u8(5), None);
    assert_eq!(ChunkLane::from_u8(255), None);
    assert_eq!(ChunkLane::ALL.len(), ChunkLane::COUNT);
    assert!(ChunkLane::Control < ChunkLane::Audio);
    assert!(ChunkLane::Audio < ChunkLane::VideoKey);
    assert!(ChunkLane::VideoKey < ChunkLane::Video);
    assert!(ChunkLane::Video < ChunkLane::File);
    assert!(ChunkLane::Control.is_realtime());
    assert!(ChunkLane::Audio.is_realtime());
    assert!(!ChunkLane::Video.is_realtime());
}

#[test]
fn header_parse_rejects_malformed_input() {
    let valid = plain_header(7, 0, 1, 10).encode();
    for len in 0..16usize {
        assert_eq!(
            ChunkHeader::parse(&valid[..len]),
            Err(ChunkError::HeaderTooShort(len))
        );
    }
    let mut bad_lane = valid;
    bad_lane[12] = 9;
    assert_eq!(
        ChunkHeader::parse(&bad_lane),
        Err(ChunkError::UnknownLane(9))
    );
    let mut bad_flags = valid;
    bad_flags[13] = 0x80;
    assert_eq!(
        ChunkHeader::parse(&bad_flags),
        Err(ChunkError::UnknownFlags(0x80))
    );
    // 多余尾随字节被忽略（只解析头）。
    let mut padded = valid.to_vec();
    padded.extend_from_slice(&[0xEE; 8]);
    assert_eq!(
        ChunkHeader::parse(&padded).unwrap(),
        ChunkHeader::parse(&valid).unwrap()
    );
}

#[test]
fn constants_align_with_segment_payload_budget() {
    assert_eq!(CHUNK_HEADER_LEN, 16);
    assert_eq!(MAX_DATAGRAM_BYTES, 1200);
    assert_eq!(MAX_DATAGRAM_BYTES, crate::reliable::MAX_PAYLOAD);
    assert_eq!(MAX_CHUNK_PAYLOAD, 1184);
    assert_eq!(MAX_CHUNKED_FRAME_BYTES, crate::session::MAX_SESSION_FRAME);
    assert_eq!(data_chunk_count(0), 0);
    assert_eq!(data_chunk_count(1), 1);
    assert_eq!(data_chunk_count(MAX_CHUNK_PAYLOAD), 1);
    assert_eq!(data_chunk_count(MAX_CHUNK_PAYLOAD + 1), 2);
}

#[test]
fn chunk_datagram_encode_decode_roundtrip_and_limits() {
    let header = ChunkHeader::new(42, 1, 3, 2500, ChunkLane::Audio, 0);
    let chunk = Chunk {
        header,
        payload: vec![0xAB; MAX_CHUNK_PAYLOAD],
    };
    let datagram = chunk.encode();
    assert_eq!(datagram.len(), MAX_DATAGRAM_BYTES);
    assert_eq!(chunk.encoded_len(), MAX_DATAGRAM_BYTES);
    assert_eq!(Chunk::decode(&datagram).unwrap(), chunk);

    // 载荷为空 → EmptyPayload；过短 → HeaderTooShort。
    let empty = Chunk {
        header,
        payload: Vec::new(),
    };
    assert_eq!(
        Chunk::decode(&empty.encode()),
        Err(ChunkError::EmptyPayload)
    );
    assert_eq!(
        Chunk::decode(&datagram[..15]),
        Err(ChunkError::HeaderTooShort(15))
    );
    // 超长（1201 字节 datagram）→ PayloadTooLong。
    let mut oversized = datagram.clone();
    oversized.push(0x00);
    assert_eq!(
        Chunk::decode(&oversized),
        Err(ChunkError::PayloadTooLong {
            len: MAX_CHUNK_PAYLOAD + 1,
            max: MAX_CHUNK_PAYLOAD
        })
    );
}

// ---------------- split_frame ----------------

#[test]
fn split_without_fec_slices_frame() {
    let bytes = test_frame(3000, 1);
    let chunks = split_frame(9, ChunkLane::Video, &bytes, None).unwrap();
    assert_eq!(chunks.len(), 3);
    let lens: Vec<usize> = chunks.iter().map(|c| c.payload.len()).collect();
    assert_eq!(lens, vec![1184, 1184, 632]);
    for (idx, chunk) in chunks.iter().enumerate() {
        assert_eq!(chunk.header.frame_id, 9);
        assert_eq!(chunk.header.lane, ChunkLane::Video);
        assert_eq!(chunk.header.chunk_idx, u16::try_from(idx).unwrap());
        assert_eq!(chunk.header.chunk_count, 3);
        assert_eq!(chunk.header.frame_len, 3000);
        assert_eq!(chunk.header.flags, 0);
        assert!(!chunk.header.is_parity());
        assert!(chunk.encoded_len() <= MAX_DATAGRAM_BYTES);
    }
    let joined: Vec<u8> = chunks.iter().flat_map(|c| c.payload.clone()).collect();
    assert_eq!(joined, bytes);
}

#[test]
fn split_without_fec_edge_lengths() {
    // 单字节帧。
    let one = split_frame(1, ChunkLane::Control, &[0x5A], None).unwrap();
    assert_eq!(one.len(), 1);
    assert_eq!(one[0].payload, vec![0x5A]);
    assert_eq!(one[0].header.chunk_count, 1);
    assert_eq!(one[0].header.frame_len, 1);
    // 恰好整片。
    let exact = test_frame(2 * MAX_CHUNK_PAYLOAD, 2);
    let chunks = split_frame(2, ChunkLane::File, &exact, None).unwrap();
    assert_eq!(chunks.len(), 2);
    assert!(chunks.iter().all(|c| c.payload.len() == MAX_CHUNK_PAYLOAD));
    // 多 1 字节 → 多一片 1 字节末片。
    let plus_one = test_frame(2 * MAX_CHUNK_PAYLOAD + 1, 2);
    let chunks = split_frame(3, ChunkLane::File, &plus_one, None).unwrap();
    assert_eq!(chunks.len(), 3);
    assert_eq!(chunks[2].payload.len(), 1);
}

#[test]
fn split_rejects_empty_and_oversized_frames() {
    assert_eq!(
        split_frame(1, ChunkLane::Video, &[], None),
        Err(ChunkError::EmptyFrame)
    );
    let huge = vec![0u8; MAX_CHUNKED_FRAME_BYTES + 1];
    assert_eq!(
        split_frame(1, ChunkLane::Video, &huge, None),
        Err(ChunkError::FrameTooLarge {
            len: MAX_CHUNKED_FRAME_BYTES + 1,
            max: MAX_CHUNKED_FRAME_BYTES
        })
    );
}

#[test]
fn split_with_fec_pads_last_data_chunk_and_appends_parity() {
    let scheme = FecScheme::new(3, 2).unwrap();
    let bytes = test_frame(2500, 3); // 3 片：1184 + 1184 + 132
    let chunks = split_frame(11, ChunkLane::VideoKey, &bytes, Some(scheme)).unwrap();
    assert_eq!(chunks.len(), 5);
    for (idx, chunk) in chunks.iter().enumerate() {
        assert_eq!(chunk.header.chunk_count, 5);
        assert_eq!(chunk.header.frame_len, 2500);
        assert_eq!(chunk.header.lane, ChunkLane::VideoKey);
        assert_eq!(usize::from(chunk.header.chunk_idx), idx);
        // FEC 模式：所有片等长 1184（末片零填充）。
        assert_eq!(chunk.payload.len(), MAX_CHUNK_PAYLOAD);
        assert_eq!(chunk.header.is_parity(), idx >= 3);
        assert_eq!(chunk.header.flags, if idx >= 3 { FLAG_PARITY } else { 0 });
    }
    // 数据片 = 原始数据 + 零填充。
    let mut expected_data = bytes.clone();
    expected_data.resize(3 * MAX_CHUNK_PAYLOAD, 0);
    let actual_data: Vec<u8> = chunks[..3].iter().flat_map(|c| c.payload.clone()).collect();
    assert_eq!(actual_data, expected_data);
    assert!(chunks[2].payload[132..].iter().all(|&b| b == 0));
    // 校验片与直接调 FEC encode 一致。
    let refs: Vec<&[u8]> = chunks[..3].iter().map(|c| c.payload.as_slice()).collect();
    let parity = scheme.encode(&refs).unwrap();
    assert_eq!(chunks[3].payload, parity[0]);
    assert_eq!(chunks[4].payload, parity[1]);
}

#[test]
fn split_with_fec_single_data_shard_uses_frame_len_as_shard_len() {
    // k=1, m=2：单数据片帧，shard_len = frame_len（不放大到 1184）。
    let scheme = FecScheme::new(1, 2).unwrap();
    let bytes = test_frame(100, 4);
    let chunks = split_frame(12, ChunkLane::Audio, &bytes, Some(scheme)).unwrap();
    assert_eq!(chunks.len(), 3);
    assert!(chunks.iter().all(|c| c.payload.len() == 100));
    assert_eq!(chunks[0].payload, bytes);
    assert!(chunks[1].header.is_parity());
    assert!(chunks[2].header.is_parity());
}

#[test]
fn split_with_fec_rejects_mismatched_data_shards() {
    let bytes = test_frame(2500, 5); // 需要 3 个数据片
    let err = split_frame(
        13,
        ChunkLane::Video,
        &bytes,
        Some(FecScheme::new(2, 1).unwrap()),
    )
    .unwrap_err();
    assert_eq!(
        err,
        ChunkError::FecShardMismatch {
            frame_len: 2500,
            data_chunks: 3,
            scheme_data: 2,
            scheme_parity: 1
        }
    );
    let bytes = test_frame(100, 5); // 只需要 1 个数据片
    assert!(matches!(
        split_frame(
            13,
            ChunkLane::Video,
            &bytes,
            Some(FecScheme::new(2, 1).unwrap())
        ),
        Err(ChunkError::FecShardMismatch { data_chunks: 1, .. })
    ));
}

// ---------------- Reassembler（无 FEC） ----------------

#[test]
fn reassemble_out_of_order_and_release_budget() {
    let mut reasm = Reassembler::new(ReassemblerConfig::default()).unwrap();
    let bytes = test_frame(3000, 6);
    let chunks = split_frame(21, ChunkLane::Video, &bytes, None).unwrap();
    let now = t0();
    assert_eq!(
        reasm
            .insert(&chunks[2].header, &chunks[2].payload, now)
            .unwrap(),
        InsertOutcome::Stored
    );
    assert_eq!(
        reasm
            .insert(&chunks[0].header, &chunks[0].payload, now)
            .unwrap(),
        InsertOutcome::Stored
    );
    assert_eq!(reasm.pending_frames(), 1);
    assert_eq!(reasm.missing_chunks(21), vec![1]);
    assert_eq!(reasm.reserved_bytes(), 3000 + 3 * ENTRY_OVERHEAD_BYTES);
    assert_eq!(reasm.stored_bytes(), 632 + 1184);
    assert!(reasm.contains(21));

    let outcome = reasm
        .insert(&chunks[1].header, &chunks[1].payload, now)
        .unwrap();
    assert_eq!(
        outcome,
        InsertOutcome::Complete(ReassembledFrame {
            frame_id: 21,
            lane: ChunkLane::Video,
            bytes: bytes.clone()
        })
    );
    assert!(!reasm.contains(21));
    assert_eq!(reasm.pending_frames(), 0);
    assert_eq!(reasm.reserved_bytes(), 0);
    assert_eq!(reasm.stored_bytes(), 0);
    assert_eq!(reasm.missing_chunks(21), Vec::<u16>::new());
}

#[test]
fn reassemble_via_datagram_roundtrip() {
    let mut reasm = Reassembler::new(ReassemblerConfig::default()).unwrap();
    let bytes = test_frame(5000, 7);
    let chunks = split_frame(22, ChunkLane::File, &bytes, None).unwrap();
    let now = t0();
    let mut done = None;
    for chunk in chunks.iter().rev() {
        let outcome = reasm.insert_datagram(&chunk.encode(), now).unwrap();
        if let InsertOutcome::Complete(frame) = outcome {
            done = Some(frame);
        }
    }
    let frame = done.expect("应完成重组");
    assert_eq!(frame.frame_id, 22);
    assert_eq!(frame.lane, ChunkLane::File);
    assert_eq!(frame.bytes, bytes);
    assert_eq!(reasm.pending_frames(), 0);
}

#[test]
fn duplicate_chunk_while_inflight_is_ignored() {
    let mut reasm = Reassembler::new(ReassemblerConfig::default()).unwrap();
    let bytes = test_frame(2500, 8);
    let chunks = split_frame(23, ChunkLane::Video, &bytes, None).unwrap();
    let now = t0();
    assert_eq!(
        reasm
            .insert(&chunks[0].header, &chunks[0].payload, now)
            .unwrap(),
        InsertOutcome::Stored
    );
    // 同一片再来一次（即便载荷被改）→ Duplicate，不影响已存内容。
    assert_eq!(
        reasm
            .insert(&chunks[0].header, &vec![0xFF; MAX_CHUNK_PAYLOAD], now)
            .unwrap(),
        InsertOutcome::Duplicate
    );
    assert_eq!(reasm.missing_chunks(23), vec![1, 2]);
    assert_eq!(
        reasm
            .insert(&chunks[1].header, &chunks[1].payload, now)
            .unwrap(),
        InsertOutcome::Stored
    );
    assert_eq!(
        reasm
            .insert(&chunks[2].header, &chunks[2].payload, now)
            .unwrap(),
        InsertOutcome::Complete(ReassembledFrame {
            frame_id: 23,
            lane: ChunkLane::Video,
            bytes
        })
    );
    // 已完成后同一片迟到 → Stale（不再重建幽灵条目）。
    assert_eq!(
        reasm
            .insert(&chunks[0].header, &chunks[0].payload, now)
            .unwrap(),
        InsertOutcome::Stale
    );
    assert_eq!(reasm.pending_frames(), 0);
    assert_eq!(reasm.reserved_bytes(), 0);
}

#[test]
fn missing_chunks_only_reports_data_shards() {
    let mut reasm = Reassembler::new(ReassemblerConfig::default()).unwrap();
    let bytes = test_frame(4000, 9); // 4 片
    let chunks = split_frame(24, ChunkLane::Video, &bytes, None).unwrap();
    let now = t0();
    // 未知帧 → 空。
    assert_eq!(reasm.missing_chunks(999), Vec::<u16>::new());
    reasm
        .insert(&chunks[0].header, &chunks[0].payload, now)
        .unwrap();
    reasm
        .insert(&chunks[3].header, &chunks[3].payload, now)
        .unwrap();
    assert_eq!(reasm.missing_chunks(24), vec![1, 2]);
    reasm
        .insert(&chunks[2].header, &chunks[2].payload, now)
        .unwrap();
    assert_eq!(reasm.missing_chunks(24), vec![1]);
}

#[test]
fn evict_expired_removes_stale_frames_only() {
    let config = ReassemblerConfig {
        frame_timeout: ms(100),
        ..ReassemblerConfig::default()
    };
    let mut reasm = Reassembler::new(config).unwrap();
    let a = test_frame(1500, 10);
    let b = test_frame(1500, 11);
    let ca = split_frame(31, ChunkLane::Video, &a, None).unwrap();
    let cb = split_frame(32, ChunkLane::VideoKey, &b, None).unwrap();
    let base = t0();
    reasm.insert(&ca[0].header, &ca[0].payload, base).unwrap();
    let later = base + ms(50);
    reasm.insert(&cb[0].header, &cb[0].payload, later).unwrap();

    // A 还差 1ms 到期：都不淘汰。
    assert_eq!(
        reasm.evict_expired(base + ms(99)),
        Vec::<EvictedFrame>::new()
    );
    assert_eq!(reasm.pending_frames(), 2);
    // A 到期（自首片到达满 100ms），B 未到期。
    let evicted = reasm.evict_expired(base + ms(100));
    assert_eq!(
        evicted,
        vec![EvictedFrame {
            frame_id: 31,
            lane: ChunkLane::Video,
            reason: EvictReason::Timeout
        }]
    );
    assert!(reasm.contains(32));
    assert_eq!(reasm.pending_frames(), 1);
    // 被淘汰帧的迟到分片 → Stale，不重建条目。
    assert_eq!(
        reasm
            .insert(&ca[1].header, &ca[1].payload, base + ms(101))
            .unwrap(),
        InsertOutcome::Stale
    );
    assert!(!reasm.contains(31));
    // B 在 150ms 时也已到期。
    let evicted_b = reasm.evict_expired(later + ms(100));
    assert_eq!(
        evicted_b,
        vec![EvictedFrame {
            frame_id: 32,
            lane: ChunkLane::VideoKey,
            reason: EvictReason::Timeout
        }]
    );
    assert_eq!(reasm.reserved_bytes(), 0);
}

#[test]
fn frame_limit_evicts_oldest_and_reports_it() {
    let config = ReassemblerConfig {
        max_inflight_frames: 2,
        ..ReassemblerConfig::default()
    };
    let mut reasm = Reassembler::new(config).unwrap();
    let now = t0();
    // 三个单片的 100 字节帧（各 1 片，收第一片即完成——要保留在途得用 2 片帧）。
    let mut frames = Vec::new();
    for id in 1..=3u32 {
        let data = test_frame(1500, u8::try_from(id).unwrap());
        let chunks = split_frame(100 + id, ChunkLane::Video, &data, None).unwrap();
        frames.push(chunks);
    }
    reasm
        .insert(&frames[0][0].header, &frames[0][0].payload, now)
        .unwrap();
    reasm
        .insert(&frames[1][0].header, &frames[1][0].payload, now + ms(1))
        .unwrap();
    assert_eq!(reasm.take_evicted(), Vec::<EvictedFrame>::new());
    reasm
        .insert(&frames[2][0].header, &frames[2][0].payload, now + ms(2))
        .unwrap();
    let evicted = reasm.take_evicted();
    assert_eq!(
        evicted,
        vec![EvictedFrame {
            frame_id: 101,
            lane: ChunkLane::Video,
            reason: EvictReason::FrameLimit
        }]
    );
    assert_eq!(
        reasm.take_evicted(),
        Vec::<EvictedFrame>::new(),
        "取走后应清空"
    );
    assert_eq!(reasm.pending_frame_ids(), vec![102, 103]);
    // 被淘汰的 101 的迟到片被忽略。
    assert_eq!(
        reasm
            .insert(&frames[0][1].header, &frames[0][1].payload, now + ms(3))
            .unwrap(),
        InsertOutcome::Stale
    );
    assert_eq!(reasm.pending_frames(), 2);
}

#[test]
fn byte_limit_evicts_oldest_until_fit() {
    // 每帧：frame_len=1500（2 片），reserved = 1500 + 2 * 32 = 1564。
    let config = ReassemblerConfig {
        max_inflight_bytes: 3 * 1564 - 1,
        ..ReassemblerConfig::default()
    };
    let mut reasm = Reassembler::new(config).unwrap();
    let now = t0();
    for id in 1..=2u32 {
        let data = test_frame(1500, u8::try_from(id).unwrap());
        let frames = split_frame(id, ChunkLane::Audio, &data, None).unwrap();
        // 只投首片，帧保持在途。
        reasm
            .insert(&frames[0].header, &frames[0].payload, now)
            .unwrap();
        assert_eq!(reasm.take_evicted(), Vec::<EvictedFrame>::new());
    }
    assert_eq!(reasm.reserved_bytes(), 2 * 1564);
    // 前两帧占 3128；第三帧需 1564 → 4692 > 4691，淘汰最旧的帧 1。
    let data = test_frame(1500, 3);
    let third = split_frame(3, ChunkLane::Audio, &data, None).unwrap();
    reasm
        .insert(&third[0].header, &third[0].payload, now)
        .unwrap();
    assert_eq!(
        reasm.take_evicted(),
        vec![EvictedFrame {
            frame_id: 1,
            lane: ChunkLane::Audio,
            reason: EvictReason::ByteLimit
        }]
    );
    assert_eq!(reasm.pending_frame_ids(), vec![2, 3]);
    assert_eq!(reasm.reserved_bytes(), 2 * 1564);
}

#[test]
fn single_chunk_frame_completes_immediately() {
    // 100 字节单片的帧：插入即完成，帧同时从在途表移除。
    let mut reasm = Reassembler::new(ReassemblerConfig::default()).unwrap();
    let data = test_frame(100, 12);
    let chunks = split_frame(41, ChunkLane::Control, &data, None).unwrap();
    assert_eq!(chunks.len(), 1);
    let outcome = reasm
        .insert(&chunks[0].header, &chunks[0].payload, t0())
        .unwrap();
    assert_eq!(
        outcome,
        InsertOutcome::Complete(ReassembledFrame {
            frame_id: 41,
            lane: ChunkLane::Control,
            bytes: data
        })
    );
    assert_eq!(reasm.pending_frames(), 0);
}

#[test]
fn single_frame_over_budget_is_rejected_without_side_effects() {
    let config = ReassemblerConfig {
        max_inflight_bytes: 50,
        ..ReassemblerConfig::default()
    };
    let mut reasm = Reassembler::new(config).unwrap();
    let data = test_frame(100, 13);
    let chunks = split_frame(42, ChunkLane::Video, &data, None).unwrap();
    assert_eq!(
        reasm.insert(&chunks[0].header, &chunks[0].payload, t0()),
        Err(ChunkError::InflightBudgetTooSmall {
            needed: 100 + ENTRY_OVERHEAD_BYTES,
            limit: 50
        })
    );
    assert_eq!(reasm.pending_frames(), 0);
    assert_eq!(reasm.reserved_bytes(), 0);
    assert_eq!(reasm.take_evicted(), Vec::<EvictedFrame>::new());
}

#[test]
fn invalid_config_is_rejected() {
    let config = ReassemblerConfig {
        max_inflight_frames: 0,
        ..ReassemblerConfig::default()
    };
    assert!(matches!(
        Reassembler::new(config),
        Err(ChunkError::InvalidConfig(_))
    ));
    let config = ReassemblerConfig {
        max_inflight_bytes: 0,
        ..ReassemblerConfig::default()
    };
    assert!(matches!(
        Reassembler::new(config),
        Err(ChunkError::InvalidConfig(_))
    ));
}

// ---------------- 畸形输入不 panic、不分配 ----------------

#[test]
fn malformed_chunks_are_rejected_structurally() {
    let mut reasm = Reassembler::new(ReassemblerConfig::default()).unwrap();
    let now = t0();

    // chunk_count = 0
    let hdr = plain_header(50, 0, 0, 100);
    assert_eq!(
        reasm.insert(&hdr, &[0u8; 100], now),
        Err(ChunkError::ZeroChunkCount)
    );
    // idx >= count
    let hdr = plain_header(50, 3, 3, 100);
    assert_eq!(
        reasm.insert(&hdr, &[0u8; 100], now),
        Err(ChunkError::IndexOutOfRange { idx: 3, count: 3 })
    );
    // frame_len = 0
    let hdr = plain_header(50, 0, 1, 0);
    assert_eq!(
        reasm.insert(&hdr, &[1u8], now),
        Err(ChunkError::ZeroFrameLen)
    );
    // frame_len 超上限（u32::MAX）
    let hdr = plain_header(50, 0, 1, u32::MAX);
    assert_eq!(
        reasm.insert(&hdr, &[1u8], now),
        Err(ChunkError::FrameTooLarge {
            len: usize::try_from(u32::MAX).unwrap(),
            max: MAX_CHUNKED_FRAME_BYTES
        })
    );
    // 载荷为空
    let hdr = plain_header(50, 0, 1, 10);
    assert_eq!(reasm.insert(&hdr, &[], now), Err(ChunkError::EmptyPayload));
    // 载荷超长（1185 字节）
    let hdr = plain_header(50, 0, 1, 10);
    assert_eq!(
        reasm.insert(&hdr, &vec![0u8; MAX_CHUNK_PAYLOAD + 1], now),
        Err(ChunkError::PayloadTooLong {
            len: MAX_CHUNK_PAYLOAD + 1,
            max: MAX_CHUNK_PAYLOAD
        })
    );
    // 截断的末片（期望 10 字节，实际 9 字节）
    let hdr = plain_header(50, 0, 1, 10);
    assert_eq!(
        reasm.insert(&hdr, &[0u8; 9], now),
        Err(ChunkError::PayloadLengthMismatch {
            chunk_idx: 0,
            expected: 10,
            actual: 9
        })
    );
    // chunk_count 与 frame_len 不相容：3000 字节至少 3 片
    let hdr = plain_header(50, 0, 1, 3000);
    assert_eq!(
        reasm.insert(&hdr, &vec![0u8; MAX_CHUNK_PAYLOAD], now),
        Err(ChunkError::ChunkCountMismatch {
            chunk_count: 1,
            frame_len: 3000
        })
    );
    // chunk_count 与 frame_len 不相容：10 字节帧最多 10 个数据片（不能 5000 片）
    let hdr = plain_header(50, 0, 5000, 10);
    assert_eq!(
        reasm.insert(&hdr, &[0u8; 10], now),
        Err(ChunkError::ChunkCountMismatch {
            chunk_count: 5000,
            frame_len: 10
        })
    );
    // 无 FEC 配置却收到 parity 标记
    let hdr = ChunkHeader::new(50, 0, 2, 20, ChunkLane::Video, FLAG_PARITY);
    assert_eq!(
        reasm.insert(&hdr, &[0u8; 20], now),
        Err(ChunkError::UnexpectedParity { chunk_idx: 0 })
    );
    // 这些非法输入都不应留下在途条目。
    assert_eq!(reasm.pending_frames(), 0);
    assert_eq!(reasm.reserved_bytes(), 0);

    // 乱码 datagram（各种长度都只返回错误）。
    for len in 0..40usize {
        let junk = vec![0xA5u8; len];
        assert!(reasm.insert_datagram(&junk, now).is_err());
    }
    let mut valid_datagram = Chunk {
        header: plain_header(51, 0, 1, 10),
        payload: vec![7u8; 10],
    }
    .encode();
    assert_eq!(
        reasm.insert_datagram(&valid_datagram[..15], now),
        Err(ChunkError::HeaderTooShort(15))
    );
    valid_datagram[12] = 0xEE; // 非法 lane
    assert_eq!(
        reasm.insert_datagram(&valid_datagram, now),
        Err(ChunkError::UnknownLane(0xEE))
    );
}

#[test]
fn inconsistent_frame_metadata_is_rejected() {
    let mut reasm = Reassembler::new(ReassemblerConfig::default()).unwrap();
    let now = t0();
    let data = test_frame(3000, 14);
    let chunks = split_frame(60, ChunkLane::Video, &data, None).unwrap();
    reasm
        .insert(&chunks[0].header, &chunks[0].payload, now)
        .unwrap();

    // 同 frame_id、不同 frame_len。
    let mut altered = chunks[1].header;
    altered.frame_len = 2500;
    assert_eq!(
        reasm.insert(&altered, &chunks[1].payload, now),
        Err(ChunkError::InconsistentFrame { frame_id: 60 })
    );
    // 同 frame_id、不同 lane。
    let mut altered = chunks[1].header;
    altered.lane = ChunkLane::Audio;
    assert_eq!(
        reasm.insert(&altered, &chunks[1].payload, now),
        Err(ChunkError::InconsistentFrame { frame_id: 60 })
    );
    // 同 frame_id、不同 chunk_count（数据片仍按原布局，故先撞元数据校验）。
    let mut altered = chunks[1].header;
    altered.chunk_count = 4;
    assert_eq!(
        reasm.insert(&altered, &chunks[1].payload, now),
        Err(ChunkError::InconsistentFrame { frame_id: 60 })
    );
    // 原条目未受影响。
    assert_eq!(reasm.missing_chunks(60), vec![1, 2]);
}

#[test]
fn fec_config_mismatch_and_parity_flag_mismatch_are_rejected() {
    // 重组器启用 FEC，收到不带 FEC 的帧。
    let config = ReassemblerConfig {
        fec: Some(FecScheme::new(3, 2).unwrap()),
        ..ReassemblerConfig::default()
    };
    let mut reasm = Reassembler::new(config).unwrap();
    let now = t0();
    let plain = split_frame(70, ChunkLane::Video, &test_frame(2500, 15), None).unwrap();
    assert_eq!(
        reasm.insert(&plain[0].header, &plain[0].payload, now),
        Err(ChunkError::FecPlanMismatch {
            chunk_count: 3,
            expected: 5
        })
    );

    // FEC 帧里：数据区又不带标记 / 校验区却带标记。
    let fec_chunks = split_frame(
        71,
        ChunkLane::Video,
        &test_frame(2500, 16),
        Some(FecScheme::new(3, 2).unwrap()),
    )
    .unwrap();
    let mut unflagged_parity = fec_chunks[4].header;
    unflagged_parity.flags = 0;
    assert_eq!(
        reasm.insert(&unflagged_parity, &fec_chunks[4].payload, now),
        Err(ChunkError::ParityFlagMismatch { chunk_idx: 4 })
    );
    let mut flagged_data = fec_chunks[1].header;
    flagged_data.flags = FLAG_PARITY;
    assert_eq!(
        reasm.insert(&flagged_data, &fec_chunks[1].payload, now),
        Err(ChunkError::ParityFlagMismatch { chunk_idx: 1 })
    );
    // FEC 模式下所有片必须等长：把末片尾部去掉一半 → 长度不符。
    let short = &fec_chunks[2].payload[..100];
    assert_eq!(
        reasm.insert(&fec_chunks[2].header, short, now),
        Err(ChunkError::PayloadLengthMismatch {
            chunk_idx: 2,
            expected: MAX_CHUNK_PAYLOAD,
            actual: 100
        })
    );
    assert_eq!(reasm.pending_frames(), 0);
}

// ---------------- Reassembler（FEC） ----------------

#[test]
fn fec_recovers_single_missing_data_chunk_without_retransmit() {
    let scheme = FecScheme::new(3, 2).unwrap();
    let config = ReassemblerConfig {
        fec: Some(scheme),
        ..ReassemblerConfig::default()
    };
    let mut reasm = Reassembler::new(config).unwrap();
    let bytes = test_frame(2500, 20);
    let chunks = split_frame(80, ChunkLane::Video, &bytes, Some(scheme)).unwrap();
    let now = t0();
    // 丢失数据片 1 与校验片 4；按乱序到达 [0, 3, 2] → 第 3 个到达时已收 3 片 = k，触发本地恢复。
    assert_eq!(
        reasm
            .insert(&chunks[0].header, &chunks[0].payload, now)
            .unwrap(),
        InsertOutcome::Stored
    );
    assert_eq!(
        reasm
            .insert(&chunks[3].header, &chunks[3].payload, now)
            .unwrap(),
        InsertOutcome::Stored
    );
    assert_eq!(reasm.missing_chunks(80), vec![1, 2]);
    let outcome = reasm
        .insert(&chunks[2].header, &chunks[2].payload, now)
        .unwrap();
    assert_eq!(
        outcome,
        InsertOutcome::Recovered(ReassembledFrame {
            frame_id: 80,
            lane: ChunkLane::Video,
            bytes: bytes.clone()
        })
    );
    assert_eq!(reasm.pending_frames(), 0);
    assert_eq!(reasm.reserved_bytes(), 0);
    // 迟到的原数据片 1 → Stale。
    assert_eq!(
        reasm
            .insert(&chunks[1].header, &chunks[1].payload, now)
            .unwrap(),
        InsertOutcome::Stale
    );
}

#[test]
fn fec_recovers_two_missing_data_chunks_from_parity() {
    let scheme = FecScheme::new(3, 2).unwrap();
    let config = ReassemblerConfig {
        fec: Some(scheme),
        ..ReassemblerConfig::default()
    };
    let mut reasm = Reassembler::new(config).unwrap();
    let bytes = test_frame(3000, 21); // 3 片：1184+1184+632（填充到 1184）
    let chunks = split_frame(81, ChunkLane::VideoKey, &bytes, Some(scheme)).unwrap();
    let now = t0();
    // 只收到数据片 1 与两片校验：缺数据片 0、2。
    assert_eq!(
        reasm
            .insert(&chunks[1].header, &chunks[1].payload, now)
            .unwrap(),
        InsertOutcome::Stored
    );
    assert_eq!(reasm.missing_chunks(81), vec![0, 2]);
    assert_eq!(
        reasm
            .insert(&chunks[3].header, &chunks[3].payload, now)
            .unwrap(),
        InsertOutcome::Stored
    );
    let outcome = reasm
        .insert(&chunks[4].header, &chunks[4].payload, now)
        .unwrap();
    assert_eq!(
        outcome,
        InsertOutcome::Recovered(ReassembledFrame {
            frame_id: 81,
            lane: ChunkLane::VideoKey,
            bytes
        })
    );
    assert_eq!(reasm.pending_frames(), 0);
}

#[test]
fn fec_complete_without_loss_ignores_late_parity_chunks() {
    let scheme = FecScheme::new(3, 2).unwrap();
    let config = ReassemblerConfig {
        fec: Some(scheme),
        ..ReassemblerConfig::default()
    };
    let mut reasm = Reassembler::new(config).unwrap();
    let bytes = test_frame(2500, 22);
    let chunks = split_frame(82, ChunkLane::Video, &bytes, Some(scheme)).unwrap();
    let now = t0();
    reasm
        .insert(&chunks[0].header, &chunks[0].payload, now)
        .unwrap();
    reasm
        .insert(&chunks[1].header, &chunks[1].payload, now)
        .unwrap();
    // 数据片收齐即完成（不等校验片）。
    assert_eq!(
        reasm
            .insert(&chunks[2].header, &chunks[2].payload, now)
            .unwrap(),
        InsertOutcome::Complete(ReassembledFrame {
            frame_id: 82,
            lane: ChunkLane::Video,
            bytes
        })
    );
    // 随后到达的校验片与重传片都是 Stale，不会留下幽灵帧。
    for idx in [3usize, 4] {
        assert_eq!(
            reasm
                .insert(&chunks[idx].header, &chunks[idx].payload, now)
                .unwrap(),
            InsertOutcome::Stale
        );
    }
    assert_eq!(reasm.pending_frames(), 0);
    assert_eq!(reasm.reserved_bytes(), 0);
}

#[test]
fn fec_single_shard_frame_parity_tail_is_truncated_away() {
    // k=1, m=1：单数据片 7 字节 + 1 校验片；丢数据片，用校验片恢复（系数为 1，校验片即数据）。
    let scheme = FecScheme::new(1, 1).unwrap();
    let config = ReassemblerConfig {
        fec: Some(scheme),
        ..ReassemblerConfig::default()
    };
    let mut reasm = Reassembler::new(config).unwrap();
    let bytes = b"payload".to_vec();
    let chunks = split_frame(83, ChunkLane::Audio, &bytes, Some(scheme)).unwrap();
    assert_eq!(chunks.len(), 2);
    let now = t0();
    let outcome = reasm
        .insert(&chunks[1].header, &chunks[1].payload, now)
        .unwrap();
    assert_eq!(
        outcome,
        InsertOutcome::Recovered(ReassembledFrame {
            frame_id: 83,
            lane: ChunkLane::Audio,
            bytes
        })
    );
}

#[test]
fn fec_frame_with_only_parity_is_still_incomplete() {
    let scheme = FecScheme::new(3, 2).unwrap();
    let config = ReassemblerConfig {
        fec: Some(scheme),
        ..ReassemblerConfig::default()
    };
    let mut reasm = Reassembler::new(config).unwrap();
    let bytes = test_frame(2500, 23);
    let chunks = split_frame(84, ChunkLane::Video, &bytes, Some(scheme)).unwrap();
    let now = t0();
    // 仅 2 片校验（< k=3）不能恢复。
    assert_eq!(
        reasm
            .insert(&chunks[3].header, &chunks[3].payload, now)
            .unwrap(),
        InsertOutcome::Stored
    );
    assert_eq!(
        reasm
            .insert(&chunks[4].header, &chunks[4].payload, now)
            .unwrap(),
        InsertOutcome::Stored
    );
    assert_eq!(reasm.missing_chunks(84), vec![0, 1, 2]);
    assert!(reasm.contains(84));
}

// ---------------- 优先级抢占调度 ----------------

fn frame_chunks(id: u32, lane: ChunkLane, len: usize) -> Vec<Chunk> {
    let data = test_frame(len, u8::try_from(id % 200).unwrap());
    split_frame(id, lane, &data, None).unwrap()
}

#[test]
fn scheduler_drains_control_then_audio_then_videokey_then_video_then_file() {
    let mut sched = ChunkScheduler::unbounded();
    // 入队顺序故意反着来：File, Video, VideoKey, Audio, Control（每帧 2 片）。
    let lanes = [
        ChunkLane::File,
        ChunkLane::Video,
        ChunkLane::VideoKey,
        ChunkLane::Audio,
        ChunkLane::Control,
    ];
    for (i, lane) in lanes.into_iter().enumerate() {
        let id = u32::try_from(i + 1).unwrap();
        sched.enqueue_frame(frame_chunks(id, lane, 1500)).unwrap();
    }
    assert_eq!(sched.pending_frames(), 5);
    assert!(!sched.is_empty());
    let mut order = Vec::new();
    while let Some(chunk) = sched.next_chunk() {
        order.push((chunk.header.lane, chunk.header.chunk_idx));
    }
    assert_eq!(
        order,
        vec![
            (ChunkLane::Control, 0),
            (ChunkLane::Control, 1),
            (ChunkLane::Audio, 0),
            (ChunkLane::Audio, 1),
            (ChunkLane::VideoKey, 0),
            (ChunkLane::VideoKey, 1),
            (ChunkLane::Video, 0),
            (ChunkLane::Video, 1),
            (ChunkLane::File, 0),
            (ChunkLane::File, 1),
        ]
    );
    assert!(sched.is_empty());
    assert_eq!(sched.pending_bytes(), 0);
    assert_eq!(sched.pending_chunks(), 0);
    assert_eq!(sched.pending_frames(), 0);
}

#[test]
fn scheduler_preempts_large_video_frame_at_chunk_granularity() {
    let mut sched = ChunkScheduler::unbounded();
    // 大视频帧：5 片（5000 字节）。
    sched
        .enqueue_frame(frame_chunks(1, ChunkLane::Video, 5000))
        .unwrap();
    assert_eq!(sched.pending_frames(), 1);
    // 先发 2 片。
    assert_eq!(sched.next_chunk().unwrap().header.chunk_idx, 0);
    assert_eq!(sched.next_chunk().unwrap().header.chunk_idx, 1);
    // 音频帧（2 片）插入 → 下一次 next_chunk 立即抢占。
    sched
        .enqueue_frame(frame_chunks(2, ChunkLane::Audio, 1500))
        .unwrap();
    let c = sched.next_chunk().unwrap();
    assert_eq!(
        (c.header.lane, c.header.frame_id, c.header.chunk_idx),
        (ChunkLane::Audio, 2, 0)
    );
    let c = sched.next_chunk().unwrap();
    assert_eq!((c.header.lane, c.header.chunk_idx), (ChunkLane::Audio, 1));
    // 音频发完自动移除，回到被打断的视频帧第 2 片。
    let c = sched.next_chunk().unwrap();
    assert_eq!(
        (c.header.lane, c.header.frame_id, c.header.chunk_idx),
        (ChunkLane::Video, 1, 2)
    );
    // 视频帧发到一半，控制帧（1 片）插入 → 抢占。
    sched
        .enqueue_frame(frame_chunks(3, ChunkLane::Control, 50))
        .unwrap();
    let c = sched.next_chunk().unwrap();
    assert_eq!(
        (c.header.lane, c.header.frame_id, c.header.chunk_idx),
        (ChunkLane::Control, 3, 0)
    );
    // 继续发完视频帧 3、4。
    let c = sched.next_chunk().unwrap();
    assert_eq!((c.header.lane, c.header.chunk_idx), (ChunkLane::Video, 3));
    let c = sched.next_chunk().unwrap();
    assert_eq!((c.header.lane, c.header.chunk_idx), (ChunkLane::Video, 4));
    assert!(sched.next_chunk().is_none());
    assert_eq!(sched.pending_frames(), 0);
    assert_eq!(sched.pending_bytes(), 0);
}

#[test]
fn scheduler_is_fifo_within_same_lane_and_sorted_within_frame() {
    let mut sched = ChunkScheduler::unbounded();
    sched
        .enqueue_frame(frame_chunks(10, ChunkLane::Video, 2500))
        .unwrap();
    sched
        .enqueue_frame(frame_chunks(11, ChunkLane::Video, 1500))
        .unwrap();
    // 同 lane 的走廊视频帧不能插到前一个视频帧中间。
    let mut ids = Vec::new();
    while let Some(chunk) = sched.next_chunk() {
        ids.push((chunk.header.frame_id, chunk.header.chunk_idx));
    }
    assert_eq!(ids, vec![(10, 0), (10, 1), (10, 2), (11, 0), (11, 1)]);

    // 入队时乱序的 chunk 会被按 chunk_idx 排序。
    let mut shuffled = frame_chunks(12, ChunkLane::VideoKey, 2500);
    shuffled.reverse();
    sched.enqueue_frame(shuffled).unwrap();
    let mut order = Vec::new();
    while let Some(chunk) = sched.next_chunk() {
        order.push(chunk.header.chunk_idx);
    }
    assert_eq!(order, vec![0, 1, 2]);
}

#[test]
fn scheduler_pending_bytes_tracks_emission() {
    let mut sched = ChunkScheduler::unbounded();
    // 3000 字节帧：1184 + 1184 + 632。
    sched
        .enqueue_frame(frame_chunks(20, ChunkLane::Video, 3000))
        .unwrap();
    assert_eq!(sched.pending_bytes(), 3000);
    assert_eq!(sched.pending_chunks(), 3);
    assert_eq!(sched.lane_pending_bytes(ChunkLane::Video), 3000);
    assert_eq!(sched.lane_pending_bytes(ChunkLane::Control), 0);
    sched.next_chunk().unwrap();
    assert_eq!(sched.pending_bytes(), 3000 - 1184);
    assert_eq!(sched.pending_chunks(), 2);
    assert_eq!(sched.pending_frames(), 1);
    sched.next_chunk().unwrap();
    assert_eq!(sched.pending_bytes(), 632);
    let last = sched.next_chunk().unwrap();
    assert_eq!(last.payload.len(), 632);
    assert_eq!(sched.pending_bytes(), 0);
    // 最后一片已取出后，帧计数立即归零（即便内部队列条目延迟弹出）。
    assert_eq!(sched.pending_frames(), 0);
    assert!(sched.is_empty());
    assert!(sched.next_chunk().is_none());
}

#[test]
fn scheduler_limits_reject_with_backpressure_per_lane() {
    // 每 lane 上限：4000 字节、1 帧。
    let mut sched = ChunkScheduler::with_limits(SchedulerLimits {
        max_queued_bytes: 4000,
        max_queued_frames: 1,
    });
    sched
        .enqueue_frame(frame_chunks(30, ChunkLane::Video, 2500))
        .unwrap();
    // 同 lane 第二帧：帧数超限（即使字节数够）。
    assert_eq!(
        sched.enqueue_frame(frame_chunks(31, ChunkLane::Video, 100)),
        Err(SchedulerError::FrameLimit { limit: 1 })
    );
    // 其它 lane 不受影响（上限按 lane 独立计）。
    sched
        .enqueue_frame(frame_chunks(32, ChunkLane::Control, 100))
        .unwrap();
    assert_eq!(sched.lane_pending_bytes(ChunkLane::Control), 100);
    // 再进视频帧：该 lane 已排 2500，加上 1600 共 4100 > 4000 → 字节超限被拒（整帧）。
    assert_eq!(
        sched.enqueue_frame(frame_chunks(33, ChunkLane::Video, 1600)),
        Err(SchedulerError::ByteLimit {
            needed: 4100,
            limit: 4000
        })
    );
    // 上面被拒的帧没有污染队列。
    assert_eq!(sched.pending_frames(), 2);
    assert_eq!(sched.lane_pending_bytes(ChunkLane::Video), 2500);
    // 控制帧先出（优先级），视频帧仍在。
    assert_eq!(sched.next_chunk().unwrap().header.lane, ChunkLane::Control);
    let mut emitted_video = 0usize;
    while let Some(chunk) = sched.next_chunk() {
        assert_eq!(chunk.header.lane, ChunkLane::Video);
        emitted_video += 1;
    }
    assert_eq!(emitted_video, 3);
    // 现在视频 lane 空了，可以入队。
    sched
        .enqueue_frame(frame_chunks(34, ChunkLane::Video, 3500))
        .unwrap();
    assert_eq!(sched.lane_pending_bytes(ChunkLane::Video), 3500);
}

#[test]
fn scheduler_rejects_malformed_frame_enqueues() {
    let mut sched = ChunkScheduler::unbounded();
    assert_eq!(
        sched.enqueue_frame(Vec::new()),
        Err(SchedulerError::EmptyFrame)
    );

    // frame_id 不一致。
    let mut mixed = frame_chunks(40, ChunkLane::Video, 2500);
    mixed[1].header.frame_id = 41;
    assert_eq!(
        sched.enqueue_frame(mixed),
        Err(SchedulerError::InconsistentFrame)
    );

    // lane 不一致。
    let mut mixed = frame_chunks(40, ChunkLane::Video, 2500);
    mixed[2].header.lane = ChunkLane::Audio;
    assert_eq!(
        sched.enqueue_frame(mixed),
        Err(SchedulerError::InconsistentFrame)
    );

    // 重复 chunk_idx。
    let mut dup = frame_chunks(40, ChunkLane::Video, 2500);
    dup[2].header.chunk_idx = 1;
    assert_eq!(
        sched.enqueue_frame(dup),
        Err(SchedulerError::DuplicateChunkIndex(1))
    );

    // 空载荷 / 超长载荷。
    let mut empty_payload = frame_chunks(40, ChunkLane::Video, 100);
    empty_payload[0].payload.clear();
    assert_eq!(
        sched.enqueue_frame(empty_payload),
        Err(SchedulerError::InvalidChunk(ChunkError::EmptyPayload))
    );
    let mut huge = frame_chunks(40, ChunkLane::Video, 100);
    huge[0].payload = vec![0u8; MAX_CHUNK_PAYLOAD + 1];
    assert!(matches!(
        sched.enqueue_frame(huge),
        Err(SchedulerError::InvalidChunk(
            ChunkError::PayloadTooLong { .. }
        ))
    ));

    // 全部被拒后调度器为空。
    assert!(sched.is_empty());
    assert_eq!(sched.pending_frames(), 0);
    assert_eq!(sched.pending_bytes(), 0);
}

#[test]
fn scheduler_default_is_unbounded() {
    let mut sched = ChunkScheduler::default();
    for id in 0..100u32 {
        sched
            .enqueue_frame(frame_chunks(id + 1, ChunkLane::File, 100))
            .unwrap();
    }
    assert_eq!(sched.pending_frames(), 100);
    assert_eq!(sched.pending_bytes(), 10_000);
    let mut count = 0;
    while sched.next_chunk().is_some() {
        count += 1;
    }
    assert_eq!(count, 100);
}

// ---------------- TokenBucket ----------------

#[test]
fn token_bucket_burst_then_paced_by_rate() {
    // 800 kbps = 100_000 B/s；桶深 1200 字节（一片）。
    let mut bucket = TokenBucket::new(800, 1200);
    assert_eq!(bucket.rate_kbps(), 800);
    assert_eq!(bucket.burst_bytes(), 1200);
    assert_eq!(bucket.rate_bytes_per_sec(), 100_000);
    let start = t0();
    // 满桶：首片立即通过。
    assert_eq!(bucket.try_consume(1200, start), None);
    // 桶空：需等 1200 / 100_000 s = 12ms；不扣减。
    assert_eq!(bucket.try_consume(1200, start), Some(ms(12)));
    // 同一时刻再问还是 12ms（未扣减、未推进）。
    assert_eq!(bucket.try_consume(1200, start), Some(ms(12)));
    // 过了 5ms：已攒 500 字节，还差 700 → 7ms。
    assert_eq!(bucket.try_consume(1200, start + ms(5)), Some(ms(7)));
    // 到了 12ms：攒满 1200，放行。
    assert_eq!(bucket.try_consume(1200, start + ms(12)), None);
    // 紧接着下一片又要等 12ms。
    assert_eq!(bucket.try_consume(1200, start + ms(12)), Some(ms(12)));
}

#[test]
fn token_bucket_handles_partial_burst_and_oversized_requests() {
    // 800 kbps = 100_000 B/s；桶深 2400。
    let mut bucket = TokenBucket::new(800, 2400);
    let start = t0();
    assert_eq!(bucket.try_consume(1000, start), None);
    assert_eq!(bucket.try_consume(1000, start), None);
    // 剩 400，要 1000 → 缺 600 → 6ms。
    assert_eq!(bucket.try_consume(1000, start), Some(ms(6)));
    assert_eq!(bucket.try_consume(1000, start + ms(6)), None);

    // 单次请求大于桶深：先攒满也只能放一部分额度，但 try_consume 只需攒够 need（不受桶深限制）。
    let mut bucket = TokenBucket::new(800, 1200);
    let start = t0();
    // 满桶 1200，要 2400 → 缺 1200 → 12ms；12ms 后攒到 2400（超过桶深？桶深 1200 封顶）。
    // 注：令牌上限即桶深 1200，所以 2400 的请求永远攒不够——这里刻意验证封顶行为：
    // 12ms 后 tokens = 1200，仍缺 1200 → 还是 12ms。
    assert_eq!(bucket.try_consume(2400, start), Some(ms(12)));
    assert_eq!(bucket.try_consume(2400, start + ms(12)), Some(ms(12)));
    // 合理用法：按片消费（≤ 桶深）即可正常推进。
    assert_eq!(bucket.try_consume(1200, start + ms(12)), None);
}

#[test]
fn token_bucket_rate_changes_and_zero_rate() {
    let mut bucket = TokenBucket::new(800, 1200);
    let start = t0();
    assert_eq!(bucket.try_consume(1200, start), None);
    assert_eq!(bucket.try_consume(1200, start), Some(ms(12)));
    // 提速到 1600 kbps（200_000 B/s）：6ms 就够一片。
    bucket.set_rate_kbps(1600);
    assert_eq!(bucket.rate_kbps(), 1600);
    assert_eq!(bucket.try_consume(1200, start + ms(6)), None);
    // 降到 0：暂停，额度不足时返回 Duration::MAX。
    bucket.set_rate_kbps(0);
    let wait = bucket.try_consume(1200, start + ms(7));
    assert_eq!(wait, Some(Duration::MAX));
    // 过了很久也不会攒出额度。
    let paused_until = start + Duration::from_secs(3600);
    assert_eq!(bucket.try_consume(1200, paused_until), Some(Duration::MAX));
    // 恢复速率：从暂停期间最后一次尝试起按新速率累计，1ms 攒 100 字节。
    bucket.set_rate_kbps(800);
    let resume = paused_until + ms(1);
    assert_eq!(bucket.try_consume(100, resume), None);
    assert_eq!(bucket.try_consume(100, resume + ms(1)), None);
}

#[test]
fn token_bucket_tolerates_clock_rewind_and_zero_byte_requests() {
    let mut bucket = TokenBucket::new(800, 1200);
    let start = t0();
    assert_eq!(bucket.try_consume(1200, start), None);
    // 时钟回退：不补令牌、不倒扣、不 panic。
    assert_eq!(
        bucket.try_consume(1200, start.checked_sub(ms(50)).unwrap()),
        Some(ms(12))
    );
    // 仍然从 start 时刻起按 12ms 计。
    assert_eq!(bucket.try_consume(1200, start + ms(12)), None);
    // 0 字节请求恒放行。
    assert_eq!(bucket.try_consume(0, start + ms(12)), None);
    // 桶深 0：任何正字节请求都要等（按 1/rate 向上取整）。
    let mut zero_burst = TokenBucket::new(800, 0);
    assert_eq!(
        zero_burst.try_consume(1, start),
        Some(Duration::from_nanos(10_000))
    );
}

// ---------------- NackTracker ----------------

fn nack_config() -> NackConfig {
    NackConfig {
        interval: ms(20),
        min_nack_gap: ms(10),
        max_indices_per_nack: 64,
        max_frames: 64,
    }
}

#[test]
fn nack_tracker_batches_missing_indices_in_order() {
    let mut tracker = NackTracker::new(nack_config());
    let start = t0();
    assert!(tracker.poll_nack(start).is_none());
    tracker.note_missing(7, 5);
    tracker.note_missing(7, 1);
    tracker.note_missing(7, 3);
    // 重复记录幂等。
    tracker.note_missing(7, 3);
    tracker.note_missing(7, 1);
    assert_eq!(tracker.missing_count(7), 3);
    let nack = tracker.poll_nack(start).unwrap();
    assert_eq!(
        nack,
        NackFrame {
            frame_id: 7,
            chunk_indices: vec![1, 3, 5]
        }
    );
}

#[test]
fn nack_tracker_enforces_min_gap_between_nacks() {
    let mut tracker = NackTracker::new(nack_config());
    let start = t0();
    tracker.note_missing(1, 0);
    tracker.note_missing(2, 0);
    assert_eq!(tracker.poll_nack(start).unwrap().frame_id, 1);
    // 10ms 内另一个帧有缺失也不产出（总速率限制）。
    assert!(tracker.poll_nack(start + ms(5)).is_none());
    assert!(tracker.poll_nack(start + ms(9)).is_none());
    // 满 10ms → 产出帧 2。
    let nack = tracker.poll_nack(start + ms(10)).unwrap();
    assert_eq!(nack.frame_id, 2);
    assert_eq!(nack.chunk_indices, vec![0]);
}

#[test]
fn nack_tracker_does_not_repeat_same_missing_within_interval() {
    let mut tracker = NackTracker::new(nack_config());
    let start = t0();
    tracker.note_missing(9, 2);
    tracker.note_missing(9, 4);
    let first = tracker.poll_nack(start).unwrap();
    assert_eq!(first.chunk_indices, vec![2, 4]);
    // 过了总间隔（10ms）但未过单缺失间隔（20ms）：同一缺失不重报。
    assert!(tracker.poll_nack(start + ms(10)).is_none());
    assert!(tracker.poll_nack(start + ms(19)).is_none());
    // 满 20ms → 重新上报同一批。
    let second = tracker.poll_nack(start + ms(20)).unwrap();
    assert_eq!(second.chunk_indices, vec![2, 4]);
    // 中途新增的缺失：下一个可用 poll 就带上，不必等旧缺失的 interval。
    tracker.note_missing(9, 7);
    assert!(tracker.poll_nack(start + ms(25)).is_none(), "总间隔未到");
    let third = tracker.poll_nack(start + ms(30)).unwrap();
    assert_eq!(third.chunk_indices, vec![7]);
}

#[test]
fn nack_tracker_respects_batch_size_and_spreads_batches() {
    let mut config = nack_config();
    config.max_indices_per_nack = 2;
    let mut tracker = NackTracker::new(config);
    let start = t0();
    for idx in [8u16, 1, 5, 3, 2] {
        tracker.note_missing(5, idx);
    }
    // 第 1 拍：从未报过的里挑最小的两个。
    assert_eq!(tracker.poll_nack(start).unwrap().chunk_indices, vec![1, 2]);
    // 第 2 拍（+10ms）：1、2 还在 20ms 重报窗口内，报下一批 3、5。
    assert_eq!(
        tracker.poll_nack(start + ms(10)).unwrap().chunk_indices,
        vec![3, 5]
    );
    // 第 3 拍（+20ms）：8 从未报过最优先，剩下一个名额给最早报过的 1（恰满 20ms）→ 升序 [1, 8]。
    assert_eq!(
        tracker.poll_nack(start + ms(20)).unwrap().chunk_indices,
        vec![1, 8]
    );
    // 第 4 拍（+30ms）：可报候选按上次上报时刻排序为 2（0ms）、3/5（10ms）→ 取 [2, 3]。
    assert_eq!(
        tracker.poll_nack(start + ms(30)).unwrap().chunk_indices,
        vec![2, 3]
    );
    // 第 5 拍（+40ms）：候选 5（10ms）、1/8（20ms）→ 取 [5, 1] → 升序 [1, 5]。
    assert_eq!(
        tracker.poll_nack(start + ms(40)).unwrap().chunk_indices,
        vec![1, 5]
    );
}

#[test]
fn nack_tracker_clears_on_received_and_on_complete() {
    let mut tracker = NackTracker::new(nack_config());
    let start = t0();
    tracker.note_missing_chunks(3, &[0, 1, 2, 3]);
    assert_eq!(tracker.missing_count(3), 4);
    // 重传到达：移除该下标。
    tracker.note_received(3, 1);
    tracker.note_received(3, 3);
    assert_eq!(tracker.missing_count(3), 2);
    let nack = tracker.poll_nack(start).unwrap();
    assert_eq!(nack.chunk_indices, vec![0, 2]);
    // 帧完成：整帧清除，之后不再上报。
    tracker.on_frame_complete(3);
    assert_eq!(tracker.missing_count(3), 0);
    assert_eq!(tracker.tracked_frames(), 0);
    assert!(tracker.poll_nack(start + ms(50)).is_none());
    // 收到未知帧/已清除帧的 note_received 是安全的 no-op。
    tracker.note_received(3, 0);
    tracker.note_received(999, 0);
    assert_eq!(tracker.tracked_frames(), 0);
    // 全部缺失都收到后帧记录自动清掉。
    tracker.note_missing(4, 0);
    assert_eq!(tracker.tracked_frames(), 1);
    tracker.note_received(4, 0);
    assert_eq!(tracker.tracked_frames(), 0);
}

#[test]
fn nack_tracker_evicts_oldest_frame_beyond_max_frames() {
    let mut config = nack_config();
    config.max_frames = 2;
    let mut tracker = NackTracker::new(config);
    let start = t0();
    tracker.note_missing(10, 0);
    tracker.note_missing(11, 0);
    tracker.note_missing(12, 0); // 淘汰最旧的 10
    assert_eq!(tracker.tracked_frames(), 2);
    assert_eq!(tracker.missing_count(10), 0);
    assert_eq!(tracker.missing_count(11), 1);
    assert_eq!(tracker.missing_count(12), 1);
    let nack = tracker.poll_nack(start).unwrap();
    assert_eq!(nack.frame_id, 11);
}

#[test]
fn nack_tracker_zero_config_is_clamped_and_clear_resets_gap() {
    let tracker_cfg = NackConfig {
        interval: ms(20),
        min_nack_gap: ms(10),
        max_indices_per_nack: 0,
        max_frames: 0,
    };
    let mut tracker = NackTracker::new(tracker_cfg);
    assert_eq!(tracker.config().max_indices_per_nack, 1);
    assert_eq!(tracker.config().max_frames, 1);
    let start = t0();
    tracker.note_missing(1, 0);
    tracker.note_missing(1, 1);
    tracker.note_missing(2, 0); // max_frames=1 淘汰帧 1
    assert_eq!(tracker.missing_count(1), 0);
    let nack = tracker.poll_nack(start).unwrap();
    assert_eq!(nack.frame_id, 2);
    // clear 重置总间隔，可立即再报。
    tracker.note_missing(2, 5);
    assert!(tracker.poll_nack(start + ms(1)).is_none());
    tracker.clear();
    assert_eq!(tracker.tracked_frames(), 0);
    tracker.note_missing(3, 0);
    assert_eq!(tracker.poll_nack(start + ms(1)).unwrap().frame_id, 3);
}

#[test]
fn nack_tracker_selects_lowest_frame_id_first() {
    let mut tracker = NackTracker::new(nack_config());
    let start = t0();
    tracker.note_missing(20, 0);
    tracker.note_missing(5, 1);
    let nack = tracker.poll_nack(start).unwrap();
    assert_eq!(nack.frame_id, 5);
    assert_eq!(nack.chunk_indices, vec![1]);
}

// ---------------- RetransmitSet ----------------

#[test]
fn retransmit_set_dedups_filters_and_rate_limits() {
    // 4000 字节 → 4 片（下标 0..=3）。
    let chunks = split_frame(50, ChunkLane::Video, &test_frame(4000, 30), None).unwrap();
    // 构造一个含重复、越界、未知帧的 NACK。
    let nack = NackFrame {
        frame_id: 50,
        chunk_indices: vec![3, 1, 3, 9, 1, 0],
    };
    let mut set = RetransmitSet::new(ms(30));
    assert_eq!(set.min_interval(), ms(30));
    let start = t0();
    let first = set.select_indices(&nack, &chunks, start);
    assert_eq!(first, vec![0, 1, 3], "去重、升序、跳过不存在的 9");
    // 限频窗口内同一 NACK 不再重发。
    assert_eq!(
        set.select_indices(&nack, &chunks, start + ms(10)),
        Vec::<u16>::new()
    );
    assert_eq!(
        set.select_indices(&nack, &chunks, start + ms(29)),
        Vec::<u16>::new()
    );
    // 满窗口后可重发（只重发未超窗的；这里全部同时到期）。
    assert_eq!(
        set.select_indices(&nack, &chunks, start + ms(30)),
        vec![0, 1, 3]
    );
    // 不同帧的 NACK 各自独立限频；该帧的 chunk 不存在时全部跳过。
    let other = NackFrame {
        frame_id: 51,
        chunk_indices: vec![0, 1],
    };
    assert_eq!(
        set.select_indices(&other, &chunks, start + ms(30)),
        Vec::<u16>::new()
    );
    // 部分到期的混合情况：40ms 时 0/1/3 在 30ms 时刻重发过（只过 10ms），下标 2 从未重发。
    let mixed = NackFrame {
        frame_id: 50,
        chunk_indices: vec![0, 2],
    };
    assert_eq!(set.select_indices(&mixed, &chunks, start + ms(40)), vec![2]);
    // 60ms 时下标 0 距上次重发（30ms）满 30ms，放行。
    assert_eq!(set.select_indices(&mixed, &chunks, start + ms(60)), vec![0]);
}

#[test]
fn retransmit_set_returns_cloned_chunks_ready_to_enqueue() {
    let chunks = split_frame(60, ChunkLane::Video, &test_frame(3000, 31), None).unwrap();
    let nack = NackFrame {
        frame_id: 60,
        chunk_indices: vec![2, 0, 2],
    };
    let mut set = RetransmitSet::new(ms(20));
    let start = t0();
    let selected = set.select_chunks(&nack, &chunks, start);
    assert_eq!(selected.len(), 2);
    assert_eq!(selected[0].header.chunk_idx, 0);
    assert_eq!(selected[1].header.chunk_idx, 2);
    assert_eq!(selected[0].payload, chunks[0].payload);
    assert_eq!(selected[1].payload, chunks[2].payload);
    // 可以原样喂回调度器。
    let mut sched = ChunkScheduler::unbounded();
    sched.enqueue_frame(selected).unwrap();
    assert_eq!(sched.pending_chunks(), 2);
    // 窗口内再次请求为空。
    assert_eq!(
        set.select_chunks(&nack, &chunks, start + ms(5)),
        Vec::<Chunk>::new()
    );
}

#[test]
fn nack_and_retransmit_end_to_end_flow() {
    // 简化闭环：接收端缺片 → poll_nack → 发送端重发 → 接收端补齐并完成。
    let bytes = test_frame(2000, 32);
    let chunks = split_frame(77, ChunkLane::Video, &bytes, None).unwrap();
    assert_eq!(chunks.len(), 2); // data 0,1

    let mut reasm = Reassembler::new(ReassemblerConfig::default()).unwrap();
    let mut tracker = NackTracker::new(nack_config());
    let mut sender = RetransmitSet::new(ms(20));
    let start = t0();
    // 只收到数据片 0，数据片 1 丢失。
    reasm
        .insert(&chunks[0].header, &chunks[0].payload, start)
        .unwrap();
    for idx in reasm.missing_chunks(77) {
        tracker.note_missing(77, idx);
    }
    assert_eq!(tracker.missing_count(77), 1);
    let nack = tracker.poll_nack(start).unwrap();
    assert_eq!(
        nack,
        NackFrame {
            frame_id: 77,
            chunk_indices: vec![1]
        }
    );
    let resend = sender.select_chunks(&nack, &chunks, start);
    assert_eq!(resend.len(), 1);
    let outcome = reasm
        .insert(&resend[0].header, &resend[0].payload, start + ms(20))
        .unwrap();
    tracker.on_frame_complete(77);
    assert_eq!(
        outcome,
        InsertOutcome::Complete(ReassembledFrame {
            frame_id: 77,
            lane: ChunkLane::Video,
            bytes
        })
    );
    assert_eq!(tracker.tracked_frames(), 0);
}
