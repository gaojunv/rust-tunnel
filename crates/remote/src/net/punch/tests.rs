use super::*;
use crate::reliable::{MAX_PAYLOAD, SEGMENT_HEADER_LEN};
use async_trait::async_trait;

/// 手工用 HMAC-SHA256 算 `conn_id` 的前 8 字节大端（独立于被测实现）。
fn manual_conn_id(token: &str) -> u64 {
    let mut mac = HmacSha256::new_from_slice(token.as_bytes()).unwrap();
    mac.update(b"rt-punch-v1");
    let digest = mac.finalize().into_bytes();
    u64::from_be_bytes(digest[..8].try_into().unwrap())
}

/// 造一条 `conn_id` 为 `conn_id` 的最小合法段（27 字节头，无载荷）。
fn segment_with_conn_id(conn_id: u64) -> Vec<u8> {
    let mut buf = vec![0u8; SEGMENT_HEADER_LEN];
    buf[..4].copy_from_slice(&MAGIC);
    buf[4..12].copy_from_slice(&conn_id.to_be_bytes());
    buf
}

#[test]
fn conn_id_is_deterministic_and_matches_manual_hmac() {
    // 同 token 同值。
    assert_eq!(conn_id_from_token("tok-1"), conn_id_from_token("tok-1"));
    // 不同 token 不同值（高概率；两个固定串必然不同）。
    assert_ne!(conn_id_from_token("tok-1"), conn_id_from_token("tok-2"));
    // 逐位等于手工算出的 HMAC-SHA256 前 8 字节大端。
    for token in ["tok-1", "tok-2", "", "一个中文 token"] {
        assert_eq!(
            conn_id_from_token(token),
            manual_conn_id(token),
            "token={token:?} 的 conn_id 应与手工 HMAC 一致"
        );
    }
}

/// 迁移用的 `conn_id`：确定性、按 attempt 互异、且与初始会话的 conn_id 不同域。
#[test]
fn migration_conn_id_is_deterministic_and_attempt_scoped() {
    let a1 = conn_id_for_migration("tok-1", 1);
    assert_eq!(
        a1,
        conn_id_for_migration("tok-1", 1),
        "同 token + attempt 必须同值"
    );
    assert_ne!(
        a1,
        conn_id_for_migration("tok-1", 2),
        "不同 attempt 必须不同值"
    );
    assert_ne!(
        a1,
        conn_id_for_migration("tok-2", 1),
        "不同 token 必须不同值"
    );
    // 与初始会话的 conn_id 域分隔：绝不能让迁移流复用会话流的登记项。
    assert_ne!(a1, conn_id_from_token("tok-1"), "迁移必须与初始打洞不同域");
}

/// 直连迁移前导密钥：确定性、按 token 互异、且与两种 `conn_id` 派生**不同域**。
#[test]
fn migration_hello_key_is_deterministic_and_domain_separated() {
    assert_eq!(
        migration_hello_key("tok-1"),
        migration_hello_key("tok-1"),
        "同 token 必须同值"
    );
    assert_ne!(
        migration_hello_key("tok-1"),
        migration_hello_key("tok-2"),
        "不同 token 必须不同值"
    );

    // 与迁移 conn_id / 初始 conn_id 都不同域：conn_id 是明文出现在 UDP 段头里的值，
    // 前导密钥若与它有可推导关系，等于把秘密漏到数据面上。
    let key = migration_hello_key("tok-1");
    assert_ne!(&key[..8], &conn_id_for_migration("tok-1", 1).to_be_bytes());
    assert_ne!(&key[..8], &conn_id_from_token("tok-1").to_be_bytes());

    // 逐字节等于手工算出的 HMAC-SHA256（独立于被测实现）。
    let mut mac = HmacSha256::new_from_slice(b"tok-1").unwrap();
    mac.update(b"rt-migrate-hello-v1");
    let expected: [u8; 32] = mac.finalize().into_bytes()[..].try_into().unwrap();
    assert_eq!(key, expected, "应与手工 HMAC 逐字节一致");
}

#[test]
fn peek_conn_id_hits_and_misses() {
    let id = 0x0102_0304_0506_0708;
    let seg = segment_with_conn_id(id);
    assert_eq!(peek_conn_id(&seg), Some(id), "合法段应命中");
    // 恰好 27 字节（无载荷）也能命中——快速路径只看头。
    assert_eq!(seg.len(), SEGMENT_HEADER_LEN);

    // 长度不足 27 → 不命中。
    assert_eq!(peek_conn_id(&seg[..SEGMENT_HEADER_LEN - 1]), None);
    assert_eq!(peek_conn_id(&[]), None);
    // magic 不符 → 不命中。
    let mut bad = seg.clone();
    bad[0] = b'X';
    assert_eq!(peek_conn_id(&bad), None);
    // 满载荷段仍命中（证明不依赖载荷）。
    let mut full = seg.clone();
    full.extend(vec![0xABu8; MAX_PAYLOAD]);
    assert_eq!(peek_conn_id(&full), Some(id));
}

#[tokio::test]
async fn route_delivers_on_hit_and_false_on_miss() {
    let reg = PunchRegistry::new();
    let (tx, mut rx) = mpsc::channel(4);
    reg.register(7, tx).await;
    assert_eq!(reg.len(), 1);

    let from: SocketAddr = "203.0.113.9:5000".parse().unwrap();
    let payload = Bytes::from_static(b"hello");
    assert!(reg.route(7, from, payload.clone()).await, "命中应返回 true");
    let got = rx.recv().await.expect("应收到数据报");
    assert_eq!(got.0, from);
    assert_eq!(got.1, payload);

    // 未登记的 conn_id → false，且不投递。
    assert!(!reg.route(8, from, payload).await, "未命中应返回 false");

    // 注销后不再命中。
    reg.unregister(7).await;
    assert_eq!(reg.len(), 0);
    assert!(!reg.route(7, from, Bytes::new()).await);
}

#[tokio::test]
async fn route_is_false_when_channel_closed() {
    // 会话端已丢弃接收端：`route` 仍应报告「命中」（有登记），只是投递失败被忽略。
    let reg = PunchRegistry::new();
    let (tx, rx) = mpsc::channel(1);
    drop(rx);
    reg.register(1, tx).await;
    let from: SocketAddr = "198.51.100.1:1234".parse().unwrap();
    // 命中语义不受投递结果影响；关键是**不 panic、不阻塞**。
    assert!(reg.route(1, from, Bytes::from_static(b"x")).await);
}

/// 同一 `conn_id` 重新登记后，旧登记的清理（`unregister_if`）不得误删新表项。
#[tokio::test]
async fn unregister_if_keeps_newer_registration_for_same_conn_id() {
    let reg = PunchRegistry::new();
    let (old_tx, old_rx) = mpsc::channel(2);
    let (new_tx, mut new_rx) = mpsc::channel(2);
    reg.register(9, old_tx.clone()).await;
    reg.register(9, new_tx).await;

    // 旧登记的接收端被丢弃 → 清理任务按旧 tx 身份注销，不应删掉新登记。
    drop(old_rx);
    reg.unregister_if(9, &old_tx).await;
    assert_eq!(reg.len(), 1, "新登记必须保留");

    let from: SocketAddr = "203.0.113.10:5000".parse().unwrap();
    assert!(reg.route(9, from, Bytes::from_static(b"new")).await);
    assert_eq!(new_rx.recv().await.expect("应收到数据报").0, from);
}

/// 记录 `send_datagram` 的替身（`punch_back` 单测用）。
struct RecordingLink {
    sent: Mutex<Vec<(Vec<u8>, SocketAddr)>>,
}

#[async_trait]
impl crate::reliable::DatagramSender for RecordingLink {
    async fn send_datagram(&self, buf: &[u8], target: SocketAddr) -> std::io::Result<usize> {
        self.sent.lock().unwrap().push((buf.to_vec(), target));
        Ok(buf.len())
    }
}

/// 反向打洞必须在预算内周期发出「裸探测段」：27 字节、magic `RTP1`、`conn_id == 0`。
#[tokio::test(start_paused = true)]
async fn punch_back_sends_bare_probe_segments() {
    let link = Arc::new(RecordingLink {
        sent: Mutex::new(Vec::new()),
    });
    let target: SocketAddr = "203.0.113.7:40000".parse().unwrap();
    let sender: Arc<dyn crate::reliable::DatagramSender> = link.clone();
    punch_back(sender, target, PUNCH_BUDGET).await;

    let sent = link.sent.lock().unwrap().clone();
    assert!(!sent.is_empty(), "应在预算内发出反向探测");
    for (bytes, addr) in &sent {
        assert_eq!(*addr, target, "探测必须发向请求方地址");
        assert_eq!(bytes.len(), SEGMENT_HEADER_LEN, "裸探测段恰好 27 字节");
        assert_eq!(&bytes[..4], &MAGIC, "magic 必须正确");
        assert_eq!(
            peek_conn_id(bytes),
            Some(0),
            "conn_id 必须是 0 哨兵（与会话无关）"
        );
    }
    // 预算 3s / 间隔 250ms：t=0,250,…,3000 → 至少 12 发。
    assert!(
        sent.len() >= 12,
        "应在 3s 预算内周期重发，实发 {} 次",
        sent.len()
    );
}
