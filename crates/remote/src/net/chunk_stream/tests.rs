use super::*;
use crate::chunk::split_frame;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// 构造一条会话帧线上字节：`[u32 BE len][lane][payload]`，`len = 1 + payload.len()`。
fn session_frame(lane: Lane, payload: &[u8]) -> Vec<u8> {
    let len = u32::try_from(1 + payload.len()).expect("长度应可转 u32");
    let mut out = Vec::with_capacity(4 + 1 + payload.len());
    out.extend_from_slice(&len.to_be_bytes());
    out.push(lane.as_u8());
    out.extend_from_slice(payload);
    out
}

fn plain_config() -> ChunkStreamConfig {
    ChunkStreamConfig::plain()
}

/// 一帧（`[lane][payload]` 帧体）会被切成的 chunk 数。
fn frame_chunks(payload_len: usize) -> usize {
    (1 + payload_len).div_ceil(MAX_CHUNK_PAYLOAD)
}

/// 从底层读出一个完整 chunk（16B 头 + 规范长度的载荷），返回头与原始整段字节。
async fn read_raw_chunk<R: AsyncRead + Unpin>(reader: &mut R) -> (ChunkHeader, Vec<u8>) {
    let mut header = [0_u8; CHUNK_HEADER_LEN];
    reader.read_exact(&mut header).await.expect("读 chunk 头");
    let hdr = ChunkHeader::parse(&header).expect("chunk 头合法");
    let frame_len = usize::try_from(hdr.frame_len).expect("frame_len");
    let offset = usize::from(hdr.chunk_idx) * MAX_CHUNK_PAYLOAD;
    let len = frame_len.saturating_sub(offset).min(MAX_CHUNK_PAYLOAD);
    let mut payload = vec![0_u8; len];
    reader
        .read_exact(&mut payload)
        .await
        .expect("读 chunk 载荷");
    let mut raw = header.to_vec();
    raw.extend_from_slice(&payload);
    (hdr, raw)
}

/// ① 大帧写入后中途插入的 Audio / Control 帧必须在大视频帧剩余分片之前被发出，
/// 且接收侧按 `frame_id` 重排后字节流逐字节还原。
#[tokio::test]
async fn priority_preempts_big_frame_and_restores_bytes_exactly() {
    // 发送端 → 容量极小的底层（2048B）：发送任务写 1~2 个 chunk 就阻塞，调度器积压。
    let (up_a, mut wire_out) = tokio::io::duplex(2048);
    // 转发端 → 接收端底层（足够大）：把 chunk 按线上顺序喂给接收端 ChunkStream。
    let (mut wire_in, recv_under) = tokio::io::duplex(512 * 1024);
    let sender = ChunkStream::new(Box::new(up_a), plain_config()).expect("sender");
    let receiver = ChunkStream::new(Box::new(recv_under), plain_config()).expect("receiver");
    let (sender_rd, mut sender_wr) = tokio::io::split(Box::new(sender) as BoxDuplex);
    let (mut receiver_rd, receiver_wr) = tokio::io::split(Box::new(receiver) as BoxDuplex);

    let video_payload: Vec<u8> = (0..150_000_usize)
        .map(|i| u8::try_from(i % 251).expect("模 251"))
        .collect();
    let audio_payload: Vec<u8> = (0..200_u32)
        .map(|i| u8::try_from(i % 251).unwrap_or(0))
        .collect();
    let control_payload = b"ctrl".to_vec();
    let frame_video = session_frame(Lane::Screen, &video_payload);
    let frame_audio = session_frame(Lane::Audio, &audio_payload);
    let frame_control = session_frame(Lane::Control, &control_payload);

    sender_wr.write_all(&frame_video).await.expect("写大视频帧");
    sender_wr.flush().await.expect("flush 视频帧");
    sender_wr.write_all(&frame_audio).await.expect("写音频帧");
    sender_wr.flush().await.expect("flush 音频帧");
    sender_wr.write_all(&frame_control).await.expect("写控制帧");
    sender_wr.flush().await.expect("flush 控制帧");

    let video_chunks = frame_chunks(video_payload.len());
    let total_chunks = video_chunks + 2;
    let mut order: Vec<(u32, u16, ChunkLane)> = Vec::with_capacity(total_chunks);
    for _ in 0..total_chunks {
        let (hdr, raw) = read_raw_chunk(&mut wire_out).await;
        order.push((hdr.frame_id, hdr.chunk_idx, hdr.lane));
        wire_in.write_all(&raw).await.expect("转发 chunk");
        wire_in.flush().await.expect("flush 转发");
    }

    // 抢占断言：Control（frame_id=3）与 Audio（frame_id=2）的 chunk 都在视频帧剩余分片之前。
    let pos_of = |frame_id: u32, chunk_idx: u16| -> usize {
        order
            .iter()
            .position(|&(fid, idx, _)| fid == frame_id && idx == chunk_idx)
            .unwrap_or(usize::MAX)
    };
    let control_pos = pos_of(3, 0);
    let audio_pos = pos_of(2, 0);
    let video_rest_pos = pos_of(1, 2);
    let video_last_pos = pos_of(1, u16::try_from(video_chunks - 1).expect("u16"));
    assert!(
        control_pos < video_rest_pos,
        "Control 必须在视频剩余分片前抢占: {order:?}"
    );
    assert!(
        audio_pos < video_rest_pos,
        "Audio 必须在视频剩余分片前抢占: {order:?}"
    );
    assert!(
        control_pos < audio_pos,
        "Control 优先级应高于 Audio: {order:?}"
    );
    assert!(
        audio_pos < video_last_pos,
        "Audio 必须早于视频末片: {order:?}"
    );
    assert_eq!(
        order.iter().filter(|&&(fid, _, _)| fid == 1).count(),
        video_chunks
    );

    // 接收侧重排后逐字节还原（顺序 video → audio → control）。
    let mut expected = Vec::new();
    expected.extend_from_slice(&frame_video);
    expected.extend_from_slice(&frame_audio);
    expected.extend_from_slice(&frame_control);
    let mut got = vec![0_u8; expected.len()];
    receiver_rd.read_exact(&mut got).await.expect("读还原帧");
    assert_eq!(got, expected, "接收侧字节流必须逐字节还原");

    // 收尾：关掉两端底层，读侧应见 EOF。
    drop(sender_wr);
    drop(sender_rd);
    drop(receiver_wr);
    drop(wire_in);
    let mut eof = [0_u8; 1];
    let n = receiver_rd.read(&mut eof).await.expect("读 EOF");
    assert_eq!(n, 0, "无更多数据后应返回 EOF");
}

/// ② `frame_id` 单调递增（1,2,3…）、`poll_shutdown` 排空全部数据、对端随后读到 EOF。
#[tokio::test]
async fn frame_ids_increase_and_shutdown_drains_then_eof() {
    let (up, mut raw_peer) = tokio::io::duplex(64 * 1024);
    let sender = ChunkStream::new(Box::new(up), plain_config()).expect("sender");
    let (_sender_rd, mut sender_wr) = tokio::io::split(Box::new(sender) as BoxDuplex);

    let frames: Vec<Vec<u8>> = vec![
        session_frame(Lane::Control, b"first"),
        session_frame(Lane::Audio, &[7_u8; 300]),
        session_frame(Lane::Screen, &[9_u8; 500]),
    ];
    for frame in &frames {
        sender_wr.write_all(frame).await.expect("写帧");
    }
    sender_wr.shutdown().await.expect("优雅关闭应成功");

    for (index, frame) in frames.iter().enumerate() {
        let (hdr, raw) = read_raw_chunk(&mut raw_peer).await;
        let expected_id = u32::try_from(index + 1).expect("u32");
        assert_eq!(hdr.frame_id, expected_id, "frame_id 应从 1 递增");
        assert_eq!(hdr.chunk_idx, 0);
        assert_eq!(hdr.chunk_count, 1);
        // raw = 16B 头 + 帧体（[lane][payload]）；与原始帧去掉 4B 前缀后一致。
        assert_eq!(&raw[CHUNK_HEADER_LEN..], &frame[4..]);
    }
    let mut eof = [0_u8; 1];
    let n = raw_peer.read(&mut eof).await.expect("读 EOF");
    assert_eq!(n, 0, "poll_shutdown 后对端应读到 EOF");
}

/// ③ 大帧多分片时 frame_id 一致、chunk_idx 升序、重组后逐字节还原（单帧）。
#[tokio::test]
async fn large_frame_roundtrip_single_frame() {
    let (up_a, mut wire_out) = tokio::io::duplex(4096);
    let (mut wire_in, recv_under) = tokio::io::duplex(512 * 1024);
    let sender = ChunkStream::new(Box::new(up_a), plain_config()).expect("sender");
    let receiver = ChunkStream::new(Box::new(recv_under), plain_config()).expect("receiver");
    let (sender_rd, mut sender_wr) = tokio::io::split(Box::new(sender) as BoxDuplex);
    let (mut receiver_rd, receiver_wr) = tokio::io::split(Box::new(receiver) as BoxDuplex);

    let payload: Vec<u8> = (0..20_000_usize)
        .map(|i| u8::try_from(i % 253).expect("模 253"))
        .collect();
    let frame = session_frame(Lane::File, &payload);
    let frame_len = frame.len();
    let chunks = frame_chunks(payload.len());

    sender_wr.write_all(&frame).await.expect("写大帧");
    sender_wr.flush().await.expect("flush");

    let mut body = Vec::new();
    for index in 0..chunks {
        let (hdr, raw) = read_raw_chunk(&mut wire_out).await;
        assert_eq!(hdr.frame_id, 1);
        assert_eq!(usize::from(hdr.chunk_idx), index);
        assert_eq!(usize::from(hdr.chunk_count), chunks);
        body.extend_from_slice(&raw[CHUNK_HEADER_LEN..]);
        wire_in.write_all(&raw).await.expect("转发");
        wire_in.flush().await.expect("flush 转发");
    }
    let mut expected_body = vec![Lane::File.as_u8()];
    expected_body.extend_from_slice(&payload);
    assert_eq!(body, expected_body);

    // 接收端逐字节还原原始会话帧。
    let mut got = vec![0_u8; frame_len];
    receiver_rd.read_exact(&mut got).await.expect("读还原");
    assert_eq!(got, frame);
    drop((sender_wr, sender_rd, receiver_wr, wire_in));
}

/// ④ `poll_flush` 只到「已入队」：底层对端完全不读（发送任务被小容量 duplex 阻塞）时，
/// flush 仍能迅速返回。
#[tokio::test]
async fn flush_returns_before_underlying_drain() {
    let (up, mut raw_peer) = tokio::io::duplex(1024);
    let sender = ChunkStream::new(Box::new(up), plain_config()).expect("sender");
    let (_sender_rd, mut sender_wr) = tokio::io::split(Box::new(sender) as BoxDuplex);

    let payload = vec![5_u8; 50_000];
    let frame = session_frame(Lane::Screen, &payload);
    sender_wr.write_all(&frame).await.expect("写大帧");
    // 对端不读：底层写已经阻塞，但 flush 只等入队，必须很快返回。
    tokio::time::timeout(Duration::from_millis(200), sender_wr.flush())
        .await
        .expect("flush 不应等待底层排空")
        .expect("flush 应成功");

    // 再把线上数据读出来，验证不丢失。
    let total_chunks = frame_chunks(payload.len());
    let mut body = Vec::new();
    for _ in 0..total_chunks {
        let (_hdr, raw) = read_raw_chunk(&mut raw_peer).await;
        body.extend_from_slice(&raw[CHUNK_HEADER_LEN..]);
    }
    let mut expected_body = vec![Lane::Screen.as_u8()];
    expected_body.extend_from_slice(&payload);
    assert_eq!(body, expected_body);
}

/// ⑤ 视频 lane 已有帧未发完时，下一帧的 `write_all` 背压（Pending）；发送任务排空后恢复并
/// 完整送达两帧（这是 bufferbloat 上界的守门用例：lane 上限 1 帧）。
#[tokio::test]
async fn backpressure_blocks_writer_until_space_frees() {
    let (up, mut raw_peer) = tokio::io::duplex(1024);
    let mut cfg = plain_config();
    cfg.lane_limits[ChunkLane::Video as usize] = LaneLimit {
        max_bytes: 256 * 1024,
        max_frames: 1,
    };
    let sender = ChunkStream::new(Box::new(up), cfg).expect("sender");
    let (_sender_rd, mut sender_wr) = tokio::io::split(Box::new(sender) as BoxDuplex);

    let payload_a = vec![0xAB_u8; 20_000];
    let payload_b = vec![0xCD_u8; 8_000];
    let frame_a = session_frame(Lane::Screen, &payload_a);
    let frame_b = session_frame(Lane::Screen, &payload_b);
    // 第一帧（lane 为空）立即被接收进调度器。
    sender_wr.write_all(&frame_a).await.expect("写第一帧");
    sender_wr.flush().await.expect("flush 第一帧");

    // 对端暂不读：第一帧还在发送任务手里，Video lane 已满 → 第二帧写侧 Pending。
    let writer = tokio::spawn(async move {
        sender_wr.write_all(&frame_b).await.expect("写第二帧");
        sender_wr.flush().await.expect("flush 第二帧");
        sender_wr
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !writer.is_finished(),
        "lane 已有帧未发完时下一帧应被背压阻塞"
    );

    let chunks_a = frame_chunks(payload_a.len());
    let chunks_b = frame_chunks(payload_b.len());
    let mut body = Vec::new();
    for _ in 0..(chunks_a + chunks_b) {
        let (_hdr, raw) = read_raw_chunk(&mut raw_peer).await;
        body.extend_from_slice(&raw[CHUNK_HEADER_LEN..]);
    }
    let writer = tokio::time::timeout(Duration::from_secs(2), writer)
        .await
        .expect("腾出空间后写应恢复")
        .expect("写任务不应 panic");
    drop(writer);
    let mut expected = vec![Lane::Screen.as_u8()];
    expected.extend_from_slice(&payload_a);
    expected.push(Lane::Screen.as_u8());
    expected.extend_from_slice(&payload_b);
    assert_eq!(body, expected);
}

/// ⑥ 握手首帧原始透传 + 其后 chunk 分片：写首帧 raw、读首帧 raw 的形态与两端约定一致。
#[tokio::test]
async fn raw_handshake_prelude_then_chunk_framing() {
    // 写首帧 raw（被控端 HelloAck）：用裸对端直接验证线上字节。
    let (up, mut raw_peer) = tokio::io::duplex(64 * 1024);
    let mut cfg = plain_config();
    cfg.raw_handshake_write = true;
    let mut sender = ChunkStream::new(Box::new(up), cfg).expect("sender");
    let hello_ack = session_frame(Lane::Control, b"hello-ack-body");
    let first_encrypted = session_frame(Lane::Control, b"codec-offer-ciphertext");

    sender.write_all(&hello_ack).await.expect("写 HelloAck");
    sender.flush().await.expect("flush HelloAck");
    // 第一帧：裸对端读到的就是原始会话帧字节。
    let mut raw_first = vec![0_u8; hello_ack.len()];
    raw_peer
        .read_exact(&mut raw_first)
        .await
        .expect("读原始首帧");
    assert_eq!(raw_first, hello_ack, "写首帧必须是原始会话帧字节");
    // 第二帧：chunk 分片。
    sender.write_all(&first_encrypted).await.expect("写后续帧");
    sender.flush().await.expect("flush 后续帧");
    let (hdr, raw) = read_raw_chunk(&mut raw_peer).await;
    assert_eq!(hdr.frame_id, 1, "首帧 chunk 的 frame_id 从 1 开始");
    assert_eq!(hdr.lane, ChunkLane::Control);
    assert_eq!(&raw[CHUNK_HEADER_LEN..], &first_encrypted[4..]);

    // 读首帧 raw + 其后 chunk（控制器侧）：用 raw_read=true 的 ChunkStream 接收。
    let (up2, peer2) = tokio::io::duplex(64 * 1024);
    let mut recv_cfg = plain_config();
    recv_cfg.raw_handshake_read = true;
    let mut receiver = ChunkStream::new(Box::new(peer2), recv_cfg).expect("receiver");
    // 对端先写一帧原始 Hello，再写 chunk 分片的后续帧（直接手工构造线上字节）。
    let hello = session_frame(Lane::Control, b"hello-plaintext");
    let later = session_frame(Lane::Audio, b"audio-after-handshake");
    let chunks = split_frame(1, ChunkLane::Audio, &later[4..], None).expect("split");
    let mut wire = hello.clone();
    for chunk in &chunks {
        wire.extend_from_slice(&chunk.encode());
    }
    let (_peer_rd, mut peer_wr) = tokio::io::split(Box::new(up2) as BoxDuplex);
    peer_wr.write_all(&wire).await.expect("写线上字节");
    peer_wr.flush().await.expect("flush 线上字节");

    let mut got_hello = vec![0_u8; hello.len()];
    receiver
        .read_exact(&mut got_hello)
        .await
        .expect("读原始首帧");
    assert_eq!(got_hello, hello);
    let mut got_later = vec![0_u8; later.len()];
    receiver
        .read_exact(&mut got_later)
        .await
        .expect("读后续 chunk 帧");
    assert_eq!(got_later, later);
}

/// 用 `split_frame` 把单条会话帧编码成线上 chunk 字节流（`frame_id` 由调用方指定）。
fn encoded_chunks(frame_id: u32, frame: &[u8]) -> Vec<u8> {
    let lane_byte = frame.get(4).copied().unwrap_or(0);
    let lane = Lane::from_u8(lane_byte).expect("lane 合法");
    let chunks = split_frame(frame_id, chunk_lane_for(lane), &frame[4..], None).expect("split");
    let mut out = Vec::new();
    for chunk in &chunks {
        out.extend_from_slice(&chunk.encode());
    }
    out
}

/// ⑦ 多段就绪队列：4 字节长度前缀内联在段上、帧体 move 入队；逐字节读跨越
/// 前缀→帧体、段→段边界；大 buffer 可一次跨多帧填满。
#[test]
fn ready_queue_delivers_inline_prefix_and_moved_body_across_segments() {
    let mut q = ReadyQueue::new();
    assert!(q.is_empty());
    let body_a = b"hello".to_vec();
    q.push_frame([0, 0, 0, 5], body_a);
    let raw = vec![0_u8, 0, 0, 2, 0xAA, 0xBB];
    q.push_raw(raw.clone());
    let body_c: Vec<u8> = (0..10_u8).collect();
    let len_c = u32::try_from(body_c.len()).expect("u32").to_be_bytes();
    q.push_frame(len_c, body_c.clone());

    let mut expected = Vec::new();
    expected.extend_from_slice(&[0, 0, 0, 5]);
    expected.extend_from_slice(b"hello");
    expected.extend_from_slice(&raw);
    expected.extend_from_slice(&len_c);
    expected.extend_from_slice(&body_c);
    assert_eq!(q.pending_bytes(), expected.len());

    // 逐字节读：每一步只交出 1 字节，覆盖前缀内 / 前缀→帧体 / 段→段边界。
    let mut got = Vec::new();
    for i in 0..expected.len() {
        let mut one = [0_u8; 1];
        let mut rb = ReadBuf::new(&mut one);
        let n = q.read_into(&mut rb);
        assert_eq!(n, 1, "第 {i} 字节应恰好交付 1 字节");
        got.extend_from_slice(rb.filled());
        assert_eq!(q.pending_bytes(), expected.len() - (i + 1));
        // 第一帧（4 字节前缀 + 5 字节帧体）读完只剩后两段；原始段读完只剩最后一段。
        if i == 8 {
            assert_eq!(q.segs.len(), 2);
        }
        if i == 14 {
            assert_eq!(q.segs.len(), 1);
        }
    }
    assert_eq!(got, expected, "跨段逐字节读必须逐字节一致");
    assert!(q.is_empty());

    // 大 buffer 一次跨多帧填满。
    let mut q2 = ReadyQueue::new();
    let mut expected2 = Vec::new();
    for i in 0..5_u8 {
        let body = vec![i; 7];
        let len = u32::try_from(body.len()).expect("u32").to_be_bytes();
        expected2.extend_from_slice(&len);
        expected2.extend_from_slice(&body);
        q2.push_frame(len, body);
    }
    let mut out = vec![0_u8; expected2.len() + 8];
    let mut rb = ReadBuf::new(&mut out);
    let n = q2.read_into(&mut rb);
    assert_eq!(n, expected2.len(), "应一次交付所有帧的全部字节");
    assert_eq!(rb.filled(), expected2.as_slice());
    assert!(q2.is_empty());
    let mut empty = [0_u8; 4];
    let mut rb = ReadBuf::new(&mut empty);
    assert_eq!(q2.read_into(&mut rb), 0, "空队列应交付 0 字节");
}

/// ⑧ 接收侧多帧（含大帧）喂入后用 1 字节 buffer 逐字节读：跨前缀 / 跨段 / 跨多帧
/// 正确推进，就绪段 body 为 move 进来的帧体（不含长度前缀）。
#[tokio::test]
async fn receiver_serves_frames_across_tiny_reads_with_owned_segments() {
    let (under, _peer) = tokio::io::duplex(1024);
    let mut stream = ChunkStream::new(Box::new(under), plain_config()).expect("receiver");
    let frames = [
        session_frame(Lane::Control, b"hi"),
        session_frame(
            Lane::Audio,
            &(0..3_000_usize)
                .map(|i| u8::try_from(i % 251).expect("模 251"))
                .collect::<Vec<u8>>(),
        ),
        session_frame(
            Lane::Screen,
            &(0..7_000_usize)
                .map(|i| u8::try_from(i % 247).expect("模 247"))
                .collect::<Vec<u8>>(),
        ),
    ];
    let mut wire = Vec::new();
    for (i, frame) in frames.iter().enumerate() {
        let id = u32::try_from(i + 1).expect("u32");
        wire.extend_from_slice(&encoded_chunks(id, frame));
    }
    // 线上字节按 23 字节小片喂给读侧状态机（跨 chunk 头/载荷边界）。
    for part in wire.chunks(23) {
        stream.feed_bytes(part);
    }
    assert!(stream.read_failure.is_none(), "合法 chunk 流不应置读错误");
    // 就绪队列应为每帧一段：前缀内联 4 字节大端长度、body 是 move 进来的帧体。
    assert_eq!(stream.ready.segs.len(), frames.len());
    for (seg, frame) in stream.ready.segs.iter().zip(frames.iter()) {
        let body_len = u32::try_from(frame.len() - 4).expect("u32");
        assert_eq!(seg.prefix, body_len.to_be_bytes(), "前缀应为帧体大端长度");
        assert_eq!(seg.prefix_len, 4);
        assert_eq!(seg.body.as_slice(), &frame[4..], "段体应为不含前缀的帧体");
    }
    let expected: Vec<u8> = frames.concat();
    assert_eq!(stream.ready.pending_bytes(), expected.len());

    // 逐字节读回：跨越 4 字节前缀→帧体、段→段、帧→帧边界。
    let mut got = Vec::with_capacity(expected.len());
    let mut one = [0_u8; 1];
    while got.len() < expected.len() {
        let n = stream.read(&mut one).await.expect("逐字节读");
        assert_eq!(n, 1, "就绪数据未排空前每次应交付 1 字节");
        got.push(one[0]);
    }
    assert_eq!(got, expected, "逐字节读必须逐字节还原");
    assert!(stream.ready.is_empty());
}

/// ⑨ 乱序完成的帧先按 owned 帧体存进 `reorder`（不再包长度前缀），补齐更早帧后按
/// `frame_id` 顺序 move 进就绪段，读回字节逐字节一致。
#[tokio::test]
async fn reorder_keeps_owned_bodies_and_drains_in_order_without_copy() {
    let (under, _peer) = tokio::io::duplex(1024);
    let mut stream = ChunkStream::new(Box::new(under), plain_config()).expect("receiver");
    let frame1 = session_frame(
        Lane::Screen,
        &(0..3_000_usize)
            .map(|i| u8::try_from(i % 233).expect("模 233"))
            .collect::<Vec<u8>>(),
    );
    let frame2 = session_frame(Lane::Control, b"second");
    let frame3 = session_frame(Lane::Audio, &[0x3C_u8; 200]);

    // 先喂 frame_id=2、3（乱序完成），此时它们只能进重排缓冲。
    stream.feed_bytes(&encoded_chunks(2, &frame2));
    stream.feed_bytes(&encoded_chunks(3, &frame3));
    assert!(stream.ready.is_empty(), "缺少 frame_id=1，就绪队列应为空");
    assert_eq!(stream.reorder.len(), 2);
    assert_eq!(
        stream.reorder_bytes,
        frame2.len() + frame3.len(),
        "重排字节数按「4 字节前缀 + 帧体」计"
    );
    assert_eq!(
        stream.reorder.get(&2).map(Vec::as_slice),
        Some(&frame2[4..]),
        "重排条目应直接保存 owned 帧体（不含长度前缀）"
    );
    assert_eq!(
        stream.reorder.get(&3).map(Vec::as_slice),
        Some(&frame3[4..])
    );
    assert!(stream.read_failure.is_none());

    // 补上 frame_id=1：三帧按 1→2→3 顺序 move 进就绪队列，重排缓冲清空。
    stream.feed_bytes(&encoded_chunks(1, &frame1));
    assert!(stream.reorder.is_empty());
    assert_eq!(stream.reorder_bytes, 0);
    assert!(stream.read_failure.is_none());
    let ordered = [&frame1, &frame2, &frame3];
    assert_eq!(stream.ready.segs.len(), 3);
    for (seg, frame) in stream.ready.segs.iter().zip(ordered.iter()) {
        let body_len = u32::try_from(frame.len() - 4).expect("u32");
        assert_eq!(seg.prefix, body_len.to_be_bytes());
        assert_eq!(seg.body.as_slice(), &frame[4..]);
    }
    let expected: Vec<u8> = ordered.iter().flat_map(|f| f.iter().copied()).collect();
    let mut got = vec![0_u8; expected.len()];
    stream.read_exact(&mut got).await.expect("读出重排后的帧");
    assert_eq!(got, expected, "重排后字节流必须逐字节还原");
    assert!(stream.ready.is_empty());
}

/// ⑩ 大帧经 send→receive 字节级 round-trip 一致：写入侧按不规则碎片切分（前缀跨 write、
/// 帧体跨 write、一次 write 跨帧边界），接收侧按 1 字节小缓冲逐字节读回。
#[tokio::test]
async fn large_frames_roundtrip_byte_exact_across_fragmented_writes_and_tiny_reads() {
    let (up_a, recv_under) = tokio::io::duplex(16 * 1024);
    let sender = ChunkStream::new(Box::new(up_a), plain_config()).expect("sender");
    let receiver = ChunkStream::new(Box::new(recv_under), plain_config()).expect("receiver");
    let (_sender_rd, mut sender_wr) = tokio::io::split(Box::new(sender) as BoxDuplex);
    let (mut receiver_rd, receiver_wr) = tokio::io::split(Box::new(receiver) as BoxDuplex);

    let frames = [
        session_frame(
            Lane::Screen,
            &(0..200_000_usize)
                .map(|i| u8::try_from(i % 251).expect("模 251"))
                .collect::<Vec<u8>>(),
        ),
        session_frame(Lane::Audio, &[0x5A_u8]),
        session_frame(
            Lane::File,
            &(0..20_000_usize)
                .map(|i| u8::try_from(i % 241).expect("模 241"))
                .collect::<Vec<u8>>(),
        ),
        session_frame(Lane::Control, &[0xC3_u8; 1_500]),
    ];
    let mut wire = Vec::new();
    for frame in &frames {
        wire.extend_from_slice(frame);
    }

    // 写入侧以不规则碎片尺寸切分，覆盖前缀跨 write / 帧体跨 write / 一次 write 跨帧边界。
    let pieces = [
        1_usize, 1, 1, 1, 7, 63, 1_184, 1_185, 4_096, 17, 2, 33_000, 3, 5_000,
    ];
    let writer_wire = wire.clone();
    let writer = tokio::spawn(async move {
        let mut off = 0_usize;
        let mut idx = 0_usize;
        while off < writer_wire.len() {
            let size = pieces.get(idx % pieces.len()).copied().unwrap_or(1);
            idx += 1;
            let end = off.saturating_add(size).min(writer_wire.len());
            if let Some(part) = writer_wire.get(off..end) {
                sender_wr.write_all(part).await.expect("写帧片段");
            }
            off = end;
        }
        sender_wr.flush().await.expect("flush 写侧");
        sender_wr
    });

    // 接收侧用 1 字节 buffer 逐字节读回（跨前缀 / 跨段 / 跨帧 / 跨底层多次读取）。
    let mut got = Vec::with_capacity(wire.len());
    let mut one = [0_u8; 1];
    let read_all = async {
        while got.len() < wire.len() {
            let n = receiver_rd.read(&mut one).await.expect("逐字节读");
            assert_eq!(n, 1, "wire 未读完前每次读应交付 1 字节");
            got.push(one[0]);
        }
    };
    tokio::time::timeout(Duration::from_secs(10), read_all)
        .await
        .expect("大帧 round-trip 读侧不应超时");
    assert_eq!(got, wire, "send→receive 字节级 round-trip 必须逐字节一致");

    let writer = tokio::time::timeout(Duration::from_secs(10), writer)
        .await
        .expect("写任务不应挂起")
        .expect("写任务不应 panic");
    drop(writer);
    drop(receiver_wr);
}

/// ⑪ 写入侧边收边切的分片与 `split_frame` 结果逐字节一致（前缀 1+2+1 跨 3 次 write、
/// 帧体跨多次 write 跨分片边界），且帧完成后状态复位、下一帧 `frame_id` 正常推进。
#[tokio::test]
async fn fragmented_writes_match_split_frame_chunks_exactly() {
    let (up, mut raw_peer) = tokio::io::duplex(64 * 1024);
    let mut sender = ChunkStream::new(Box::new(up), plain_config()).expect("sender");
    let payload: Vec<u8> = (0..5_000_usize)
        .map(|i| u8::try_from(i % 239).expect("模 239"))
        .collect();
    let frame = session_frame(Lane::Audio, &payload);
    let expected = split_frame(1, ChunkLane::Audio, &frame[4..], None).expect("split_frame");
    assert!(expected.len() > 4, "测试帧应切成多片");

    // 前缀按 1+2+1 字节写入（跨 3 次 write_all），帧体按不规则片段写入（跨分片边界）。
    let mut off = 0_usize;
    for size in [1_usize, 2, 1, 1, 1_183, 2, 700, 1, 5_000] {
        let end = off.saturating_add(size).min(frame.len());
        if let Some(part) = frame.get(off..end) {
            sender.write_all(part).await.expect("写帧片段");
        }
        off = end;
    }
    assert_eq!(off, frame.len(), "测试应覆盖整帧");
    sender.flush().await.expect("flush 第一帧");

    for (idx, chunk) in expected.iter().enumerate() {
        let (hdr, raw) = read_raw_chunk(&mut raw_peer).await;
        assert_eq!(hdr, chunk.header, "第 {idx} 片头应与 split_frame 一致");
        assert_eq!(
            raw,
            chunk.encode(),
            "第 {idx} 片线上字节应与 split_frame 一致"
        );
    }

    // 再写一帧：前缀/帧体状态应已复位，frame_id 推进到 2。
    let frame2 = session_frame(Lane::Control, b"next");
    sender.write_all(&frame2).await.expect("写第二帧");
    sender.flush().await.expect("flush 第二帧");
    let (hdr2, raw2) = read_raw_chunk(&mut raw_peer).await;
    assert_eq!(hdr2.frame_id, 2, "frame_id 应从 1 递增到 2");
    assert_eq!(hdr2.lane, ChunkLane::Control);
    assert_eq!(&raw2[CHUNK_HEADER_LEN..], &frame2[4..]);
}

/// ⑫ 写入侧错误路径：长度 0 / 未知 lane 报 `InvalidData`，且失败状态保持。
#[tokio::test]
async fn write_rejects_invalid_length_and_unknown_lane_stickily() {
    let (up, _peer) = tokio::io::duplex(1024);
    let mut sender = ChunkStream::new(Box::new(up), plain_config()).expect("sender");
    let err = sender
        .write_all(&[0, 0, 0, 0])
        .await
        .expect_err("长度 0 应报错");
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);

    let (up2, _peer2) = tokio::io::duplex(1024);
    let mut sender2 = ChunkStream::new(Box::new(up2), plain_config()).expect("sender");
    let err = sender2
        .write_all(&[0, 0, 0, 1, 9])
        .await
        .expect_err("未知 lane 应报错");
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    // 失败状态应保持：后续写入继续返回同一类错误。
    let again = sender2
        .write_all(&[0, 0, 0, 1, 0])
        .await
        .expect_err("失败状态应保持");
    assert_eq!(again.kind(), io::ErrorKind::InvalidData);
}

/// ⑬ 批量写出：多分片大帧应合并为少量底层写（上限 8 片/次），而不是每片一次写。
///
/// 同时读侧仍逐片还原——批量只改变「一次交给底层多少字节」，不改线上 chunk 格式与顺序。
#[tokio::test]
async fn sender_batches_multiple_chunks_per_underlying_write() {
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::task::{Context, Poll};

    struct CountingIo {
        inner: tokio::io::DuplexStream,
        writes: Arc<AtomicUsize>,
    }
    impl tokio::io::AsyncRead for CountingIo {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }
    impl tokio::io::AsyncWrite for CountingIo {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            let poll = Pin::new(&mut self.inner).poll_write(cx, buf);
            if let Poll::Ready(Ok(_)) = &poll {
                self.writes.fetch_add(1, Ordering::Relaxed);
            }
            poll
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_flush(cx)
        }
        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    let (up, mut raw_peer) = tokio::io::duplex(256 * 1024);
    let writes = Arc::new(AtomicUsize::new(0));
    let counting = CountingIo {
        inner: up,
        writes: Arc::clone(&writes),
    };
    let sender = ChunkStream::new(Box::new(counting), plain_config()).expect("sender");
    let (_sender_rd, mut sender_wr) = tokio::io::split(Box::new(sender) as BoxDuplex);

    let payload = vec![0x5A_u8; 60_000];
    let frame = session_frame(Lane::Screen, &payload);
    let chunks = frame_chunks(payload.len());
    assert!(chunks >= 40, "测试帧应至少切成 40 片（实得 {chunks}）");
    sender_wr.write_all(&frame).await.expect("写大帧");
    sender_wr.flush().await.expect("flush");

    let mut body = Vec::new();
    for _ in 0..chunks {
        let (_hdr, raw) = read_raw_chunk(&mut raw_peer).await;
        body.extend_from_slice(&raw[CHUNK_HEADER_LEN..]);
    }
    let mut expected_body = vec![Lane::Screen.as_u8()];
    expected_body.extend_from_slice(&payload);
    assert_eq!(body, expected_body, "线上字节必须逐片还原");

    let write_calls = writes.load(Ordering::Relaxed);
    let max_expected = chunks.div_ceil(MAX_BATCH_CHUNKS) + 2;
    assert!(
        write_calls <= max_expected,
        "{chunks} 片应合并为至多 {max_expected} 次底层写（实测 {write_calls} 次）"
    );
    assert!(
        write_calls * 4 < chunks,
        "批量写应至少把写次数降到分片数的 1/4（实测 {write_calls}/{chunks}）"
    );
}
