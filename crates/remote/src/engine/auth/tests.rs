use super::*;

/// 测试用控制器临时公钥。
const PUB: &[u8] = &[7u8; 32];

#[test]
fn correct_token_verifies() {
    let mac = handshake_mac("tok-123", "sess-1", "123456789", b"nonce-bytes", PUB);
    assert!(verify_handshake_mac(
        "tok-123",
        "sess-1",
        "123456789",
        b"nonce-bytes",
        PUB,
        &mac
    ));
}

#[test]
fn wrong_token_or_fields_fail() {
    let mac = handshake_mac("tok-123", "sess-1", "123456789", b"nonce-bytes", PUB);
    assert!(!verify_handshake_mac(
        "WRONG",
        "sess-1",
        "123456789",
        b"nonce-bytes",
        PUB,
        &mac
    ));
    assert!(!verify_handshake_mac(
        "tok-123",
        "sess-2",
        "123456789",
        b"nonce-bytes",
        PUB,
        &mac
    ));
    assert!(!verify_handshake_mac(
        "tok-123",
        "sess-1",
        "987654321",
        b"nonce-bytes",
        PUB,
        &mac
    ));
    assert!(!verify_handshake_mac(
        "tok-123",
        "sess-1",
        "123456789",
        b"other-nonce",
        PUB,
        &mac
    ));
}

#[test]
fn tampered_x25519_pub_breaks_handshake_mac() {
    // 关键：中间人替换控制器的临时公钥必须导致 MAC 校验失败。
    let mac = handshake_mac("tok", "sess-1", "111111111", b"n1", &[7u8; 32]);
    assert!(!verify_handshake_mac(
        "tok",
        "sess-1",
        "111111111",
        b"n1",
        &[9u8; 32],
        &mac
    ));
}

#[test]
fn ack_mac_binds_responder_pubkey() {
    let mac = ack_mac("tok", "sess-1", &[1u8; 32], &[2u8; 32]);
    assert!(verify_ack_mac(
        "tok", "sess-1", &[1u8; 32], &[2u8; 32], &mac
    ));
    // 替换被控端公钥 → 失败。
    assert!(!verify_ack_mac(
        "tok", "sess-1", &[3u8; 32], &[2u8; 32], &mac
    ));
    // 替换 token → 失败。
    assert!(!verify_ack_mac(
        "WRONG", "sess-1", &[1u8; 32], &[2u8; 32], &mac
    ));
}

#[test]
fn length_prefix_prevents_field_splice() {
    // ("ab","c") 与 ("a","bc") 必须产生不同 MAC（长度前缀保证无拼接歧义）。
    let m1 = handshake_mac("t", "ab", "c", b"n", PUB);
    let m2 = handshake_mac("t", "a", "bc", b"n", PUB);
    assert_ne!(m1, m2);
}

fn insert(store: &PendingSessions, session_id: &str, token: &str) {
    store.insert(PendingSession::new(
        session_id.to_owned(),
        token.to_owned(),
        "peer-a".to_owned(),
        RemoteMode::Control,
    ));
}

#[test]
fn authorize_accepts_correct_and_rejects_replay() {
    let store = PendingSessions::new();
    insert(&store, "sess-1", "tok");
    let mac = handshake_mac("tok", "sess-1", "111111111", b"n1", PUB);

    assert!(
        store
            .authorize("sess-1", "111111111", b"n1", PUB, &mac)
            .is_ok(),
        "正确 token 应通过"
    );

    // 重放：记录已被消费。
    let replay = store.authorize("sess-1", "111111111", b"n1", PUB, &mac);
    assert_eq!(replay.unwrap_err(), AuthError::UnknownSession, "重放应被拒");
    assert!(store.is_empty(), "消费后表应为空");
}

#[test]
fn authorize_rejects_bad_mac_and_keeps_entry() {
    let store = PendingSessions::new();
    insert(&store, "sess-1", "tok");
    let bad = handshake_mac("WRONG", "sess-1", "111111111", b"n1", PUB);
    assert_eq!(
        store
            .authorize("sess-1", "111111111", b"n1", PUB, &bad)
            .unwrap_err(),
        AuthError::BadMac
    );
    // MAC 失败不移除，允许用正确 token 重试。
    let good = handshake_mac("tok", "sess-1", "111111111", b"n1", PUB);
    assert!(store
        .authorize("sess-1", "111111111", b"n1", PUB, &good)
        .is_ok());
}

#[test]
fn authorize_rejects_expired() {
    let store = PendingSessions::new();
    let mut pending = PendingSession::new(
        "sess-1".to_owned(),
        "tok".to_owned(),
        "peer-a".to_owned(),
        RemoteMode::Control,
    );
    // 手工把登记时间推到 TTL 之前。
    pending.created = Instant::now()
        .checked_sub(HANDSHAKE_TOKEN_TTL + Duration::from_secs(1))
        .expect("测试机运行时间应足够长");
    store.insert(pending);

    let mac = handshake_mac("tok", "sess-1", "111111111", b"n1", PUB);
    assert_eq!(
        store
            .authorize("sess-1", "111111111", b"n1", PUB, &mac)
            .unwrap_err(),
        AuthError::Expired
    );
    assert!(store.is_empty(), "过期记录应被清理");
}

#[test]
fn insert_sweeps_expired_entries() {
    // 会话签发后控制器始终没拨进来 → 记录不能被无限期留着。
    let store = PendingSessions::new();
    let mut stale = PendingSession::new(
        "sess-old".to_owned(),
        "tok".to_owned(),
        "peer-a".to_owned(),
        RemoteMode::Control,
    );
    stale.created = Instant::now()
        .checked_sub(HANDSHAKE_TOKEN_TTL + Duration::from_secs(1))
        .expect("测试机运行时间应足够长");
    store.insert(stale);
    assert_eq!(store.len(), 1);

    // 新会话登记时，过期的那条被清扫掉。
    insert(&store, "sess-new", "tok2");
    assert_eq!(store.len(), 1, "过期记录应被 insert 清扫");
    assert!(store.remove("sess-old").is_none(), "过期记录不应还在");
    assert!(store.remove("sess-new").is_some(), "新记录应在");
}

#[test]
fn authorize_rejects_unknown_session() {
    let store = PendingSessions::new();
    let mac = handshake_mac("tok", "nope", "111111111", b"n1", PUB);
    assert_eq!(
        store
            .authorize("nope", "111111111", b"n1", PUB, &mac)
            .unwrap_err(),
        AuthError::UnknownSession
    );
}
