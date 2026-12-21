use super::*;

#[test]
fn ecdh_agrees_on_both_sides() {
    let a = EphemeralKeyPair::generate();
    let b = EphemeralKeyPair::generate();
    let sa = a.diffie_hellman(&b.public_bytes()).unwrap();
    let sb = b.diffie_hellman(&a.public_bytes()).unwrap();
    assert_eq!(sa, sb, "双方 ECDH 应得到同一共享秘密");
    assert_ne!(a.public_bytes(), b.public_bytes(), "两对临时密钥公钥应不同");
}

#[test]
fn bad_peer_key_is_rejected() {
    let a = EphemeralKeyPair::generate();
    assert!(matches!(
        a.diffie_hellman(&[0u8; 31]),
        Err(RemoteError::Auth(_))
    ));
}

/// 已知的低阶 X25519 公钥（u 坐标）全集。
///
/// 取自 libsodium `crypto_scalarmult_curve25519` 的黑名单，与 RFC 7748 §6.1 提到的
/// small-order 点一致——`x25519-dalek` 本身**不带**这些测试向量，故在此内置。
/// 这些点乘以任何「clamp 后」（8 的倍数）的标量都得到单位元，于是共享秘密恒为全零。
fn low_order_public_keys() -> [[u8; 32]; 7] {
    // p = 2^255 - 19；下面三个是 p-1 / p / p+1 的小端编码（分别对应 -1 / 0 / 1 的非规范编码）。
    let mut p_minus_1 = [0xFFu8; 32];
    p_minus_1[0] = 0xEC;
    p_minus_1[31] = 0x7F;
    let mut p = [0xFFu8; 32];
    p[0] = 0xED;
    p[31] = 0x7F;
    let mut p_plus_1 = [0xFFu8; 32];
    p_plus_1[0] = 0xEE;
    p_plus_1[31] = 0x7F;
    let mut one = [0u8; 32];
    one[0] = 1;
    [
        // 0（阶 4）
        [0u8; 32],
        // 1（阶 1）
        one,
        // 325606250916557431795983626356110631294008115727848805560023387167927233504（阶 8）
        [
            0xE0, 0xEB, 0x7A, 0x7C, 0x3B, 0x41, 0xB8, 0xAE, 0x16, 0x56, 0xE3, 0xFA, 0xF1, 0x9F,
            0xC4, 0x6A, 0xDA, 0x09, 0x8D, 0xEB, 0x9C, 0x32, 0xB1, 0xFD, 0x86, 0x62, 0x05, 0x16,
            0x5F, 0x49, 0xB8, 0x00,
        ],
        // 39382357235489614581723060781553021112529911719440698176882885853963445705823（阶 8）
        [
            0x5F, 0x9C, 0x95, 0xBC, 0xA3, 0x50, 0x8C, 0x24, 0xB1, 0xD0, 0xB1, 0x55, 0x9C, 0x83,
            0xEF, 0x5B, 0x04, 0x44, 0x5C, 0xC4, 0x58, 0x1C, 0x8E, 0x86, 0xD8, 0x22, 0x4E, 0xDD,
            0xD0, 0x9F, 0x11, 0x57,
        ],
        // p-1（阶 2）
        p_minus_1,
        // p（= 0，阶 4）
        p,
        // p+1（= 1，阶 1）
        p_plus_1,
    ]
}

#[test]
fn low_order_public_key_is_rejected() {
    // 锁的不变量：`diffie_hellman` 必须拒绝**低阶点**（`was_contributory() == false`），
    // 而不只是长度不对的入参。
    //
    // 为什么它此前从未被锁住：`bad_peer_key_is_rejected` 传的是 31 字节，命中的是**长度
    // 分支**，`was_contributory()` 那条路一次都没被执行过。低阶点会把共享秘密压成全零这个
    // **已知值**——攻击者无需知道私钥即可预测派生密钥的一部分，是标准卫生必须挡住的一类输入。
    let a = EphemeralKeyPair::generate();
    for (idx, pk) in low_order_public_keys().iter().enumerate() {
        assert_eq!(pk.len(), X25519_PUBLIC_LEN, "候选点必须是 32 字节");
        assert!(
            matches!(a.diffie_hellman(pk), Err(RemoteError::Auth(_))),
            "第 {idx} 个低阶点必须被拒绝：{pk:?}"
        );
    }
    // 对照组：正常随机公钥应被接受——否则上面的「拒绝」可能只是「一律拒绝」的假象。
    let b = EphemeralKeyPair::generate();
    assert!(
        a.diffie_hellman(&b.public_bytes()).is_ok(),
        "正常随机公钥应被接受"
    );
}

#[test]
fn derived_keys_are_directional() {
    let shared = [7u8; 32];
    let ip = [1u8; 32];
    let rp = [2u8; 32];
    let ctrl = derive_session_keys("tok", &shared, "sess-1", &ip, &rp, true);
    let controlled = derive_session_keys("tok", &shared, "sess-1", &ip, &rp, false);
    assert_eq!(ctrl.send, controlled.recv, "发起方 send = 被控方 recv");
    assert_eq!(ctrl.recv, controlled.send, "发起方 recv = 被控方 send");
    assert_ne!(ctrl.send, ctrl.recv, "两个方向密钥应不同");
}

#[test]
fn derived_keys_are_bound_to_session() {
    let shared = [7u8; 32];
    let ip = [1u8; 32];
    let rp = [2u8; 32];
    let a = derive_session_keys("tok", &shared, "sess-1", &ip, &rp, true);
    let b = derive_session_keys("tok", &shared, "sess-2", &ip, &rp, true);
    assert_ne!(a.send, b.send, "不同 session_id 应派生出不同密钥");
}

#[test]
fn derived_keys_are_bound_to_token() {
    // token 是密钥交换的认证来源：不同 token 必须派生出不同密钥，
    // 否则中继方不知道 token 也能算出密钥。
    let shared = [7u8; 32];
    let ip = [1u8; 32];
    let rp = [2u8; 32];
    let a = derive_session_keys("tok-A", &shared, "sess-1", &ip, &rp, true);
    let b = derive_session_keys("tok-B", &shared, "sess-1", &ip, &rp, true);
    assert_ne!(a.send, b.send, "不同 token 应派生出不同密钥");
    assert_ne!(a.recv, b.recv, "不同 token 应派生出不同密钥");
}

#[test]
fn substituted_public_key_yields_mismatched_keys() {
    // MITM 回归防线：中继方把两端的临时公钥各换成自己的，分别与两端 ECDH。
    // 两端用**不同**公钥对派生 → 密钥必然不一致 → 第一帧 AEAD 认证失败、会话失败关闭。
    // 这正是「token 进 KDF」要保证的性质：攻击者不知道 token，无法让两端算出一致的密钥。
    let ctrl_kp = EphemeralKeyPair::generate();
    let ctld_kp = EphemeralKeyPair::generate();
    let mitm_a = EphemeralKeyPair::generate(); // 冒充给被控端的「控制器公钥」
    let mitm_b = EphemeralKeyPair::generate(); // 冒充给控制器的「被控端公钥」

    // 控制器以为对端是 mitm_b；被控端以为对端是 mitm_a。
    let ctrl_shared = ctrl_kp.diffie_hellman(&mitm_b.public_bytes()).unwrap();
    let ctld_shared = ctld_kp.diffie_hellman(&mitm_a.public_bytes()).unwrap();

    let ctrl = derive_session_keys(
        "tok",
        &ctrl_shared,
        "sess-1",
        &ctrl_kp.public_bytes(),
        &mitm_b.public_bytes(),
        true,
    );
    let ctld = derive_session_keys(
        "tok",
        &ctld_shared,
        "sess-1",
        &mitm_a.public_bytes(),
        &ctld_kp.public_bytes(),
        false,
    );
    assert_ne!(
        ctrl.send, ctld.recv,
        "公钥被替换时两端密钥必须不一致（否则中继方可解密）"
    );

    // 对照组：不替换公钥时两端一致。
    let honest_shared_c = ctrl_kp.diffie_hellman(&ctld_kp.public_bytes()).unwrap();
    let honest_shared_s = ctld_kp.diffie_hellman(&ctrl_kp.public_bytes()).unwrap();
    let c2 = derive_session_keys(
        "tok",
        &honest_shared_c,
        "sess-1",
        &ctrl_kp.public_bytes(),
        &ctld_kp.public_bytes(),
        true,
    );
    let s2 = derive_session_keys(
        "tok",
        &honest_shared_s,
        "sess-1",
        &ctrl_kp.public_bytes(),
        &ctld_kp.public_bytes(),
        false,
    );
    assert_eq!(c2.send, s2.recv, "未受攻击时两端密钥应一致");
}

#[test]
fn cipher_roundtrips_and_detects_tampering() {
    let mut sealer = Cipher::new([9u8; 32]).unwrap();
    let mut opener = Cipher::new([9u8; 32]).unwrap();
    let ct = sealer.seal(b"hello screen").unwrap();
    assert_ne!(&ct[..9], b"hello scr", "密文不应等于明文");
    assert_eq!(opener.open(&ct).unwrap(), b"hello screen");

    // 篡改一个字节 → 认证失败。
    let mut bad = ct.clone();
    bad[0] ^= 0xFF;
    assert!(matches!(opener.open(&bad), Err(RemoteError::Auth(_))));
}

#[test]
fn cipher_counters_advance_and_stay_in_sync() {
    let mut sealer = Cipher::new([3u8; 32]).unwrap();
    let mut opener = Cipher::new([3u8; 32]).unwrap();
    for i in 0..8u8 {
        let ct = sealer.seal(&[i]).unwrap();
        assert_eq!(opener.open(&ct).unwrap(), vec![i]);
    }
    assert_eq!(sealer.counter(), 8);
    assert_eq!(opener.counter(), 8);
}

/// 原地加密 `seal_in_place` 必须与 `seal` **逐字节一致**，且 nonce 推进完全同步。
#[test]
fn seal_in_place_matches_seal_byte_for_byte() {
    let mut legacy = Cipher::new([0x5Au8; 32]).unwrap();
    let mut in_place = Cipher::new([0x5Au8; 32]).unwrap();
    let payloads: [&[u8]; 4] = [b"", b"hello screen", &[0u8; 4096], &[0xFFu8; 17]];
    for (i, payload) in payloads.iter().enumerate() {
        let want = legacy.seal(payload).unwrap();
        let mut buf = payload.to_vec();
        in_place.seal_in_place(&mut buf).unwrap();
        assert_eq!(buf, want, "第 {i} 帧：原地密文应与 seal 逐字节一致");
        assert_eq!(buf.len(), payload.len() + AEAD_TAG_LEN);
        assert_eq!(in_place.counter(), legacy.counter(), "计数器应同步推进");
    }
    // 交叉验证：原地加密的密文旧接口可解，旧接口的密文原地可解（从同一 nonce 0 出发）。
    let mut sealer_a = Cipher::new([0x11u8; 32]).unwrap();
    let mut sealer_b = Cipher::new([0x11u8; 32]).unwrap();
    let mut legacy_opener = Cipher::new([0x11u8; 32]).unwrap();
    let mut inplace_opener = Cipher::new([0x11u8; 32]).unwrap();
    let ct = sealer_a.seal(b"cross check").unwrap();
    let mut buf = ct.clone();
    inplace_opener.open_in_place(&mut buf).unwrap();
    assert_eq!(buf, b"cross check");
    let mut buf2 = b"cross check".to_vec();
    sealer_b.seal_in_place(&mut buf2).unwrap();
    assert_eq!(buf2, ct, "两种加密接口的密文应逐字节一致");
    assert_eq!(legacy_opener.open(&ct).unwrap(), b"cross check");
    assert_eq!(legacy_opener.counter(), inplace_opener.counter());
}

/// 原地解密 `open_in_place` 与 `open` 输出一致；篡改密文/tag 同样报 `Auth`，计数器推进语义一致。
#[test]
fn open_in_place_matches_open_and_detects_tampering() {
    let mut sealer = Cipher::new([7u8; 32]).unwrap();
    let ct1 = sealer.seal(b"frame one").unwrap();
    let ct2 = sealer.seal(b"frame two").unwrap();

    // 正常路径：密文 ‖ tag → 原地还原明文并截掉 16 字节 tag。
    let mut legacy_opener = Cipher::new([7u8; 32]).unwrap();
    let mut inplace_opener = Cipher::new([7u8; 32]).unwrap();
    let mut buf = ct1.clone();
    inplace_opener.open_in_place(&mut buf).unwrap();
    assert_eq!(buf, legacy_opener.open(&ct1).unwrap());
    assert_eq!(buf, b"frame one");
    assert_eq!(inplace_opener.counter(), legacy_opener.counter());

    // 篡改密文：两者都返回 Auth，且都同样推进了计数器（旧语义：先推进再验签）。
    let mut bad_ct = ct2.clone();
    bad_ct[0] ^= 0xFF;
    assert!(legacy_opener.open(&bad_ct).is_err());
    let mut buf = bad_ct;
    let err = inplace_opener.open_in_place(&mut buf).unwrap_err();
    assert!(matches!(err, RemoteError::Auth(_)));
    assert_eq!(
        inplace_opener.counter(),
        legacy_opener.counter(),
        "认证失败后的计数器语义应与旧版一致"
    );

    // 篡改 tag：同样 Auth。
    let mut bad_tag = sealer.seal(b"frame three").unwrap();
    let last = bad_tag.len() - 1;
    bad_tag[last] ^= 0x01;
    assert!(matches!(
        legacy_opener.open(&bad_tag),
        Err(RemoteError::Auth(_))
    ));
    let mut buf = bad_tag;
    assert!(matches!(
        inplace_opener.open_in_place(&mut buf),
        Err(RemoteError::Auth(_))
    ));
    assert_eq!(inplace_opener.counter(), legacy_opener.counter());

    // 短于 tag 长度：旧版 `open` 也是 Auth 失败并推进计数器，原地版保持一致。
    let mut short = vec![0u8; AEAD_TAG_LEN - 1];
    assert!(matches!(
        legacy_opener.open(&short),
        Err(RemoteError::Auth(_))
    ));
    assert!(matches!(
        inplace_opener.open_in_place(&mut short),
        Err(RemoteError::Auth(_))
    ));
    assert_eq!(inplace_opener.counter(), legacy_opener.counter());
}

/// `open_in_place_slice`（密文区 + 分离 tag，零拷贝解码路径）与 `open` 等价。
#[test]
fn open_in_place_slice_matches_open() {
    let mut sealer = Cipher::new([0x33u8; 32]).unwrap();
    let mut legacy_opener = Cipher::new([0x33u8; 32]).unwrap();
    let mut slice_opener = Cipher::new([0x33u8; 32]).unwrap();
    for i in 0..4u8 {
        let plain = vec![i; usize::from(i) * 100];
        let ct = sealer.seal(&plain).unwrap();
        let (data, tag) = ct.split_at(ct.len() - AEAD_TAG_LEN);
        let mut data = data.to_vec();
        slice_opener.open_in_place_slice(&mut data, tag).unwrap();
        assert_eq!(data, legacy_opener.open(&ct).unwrap());
        assert_eq!(data, plain);
        assert_eq!(slice_opener.counter(), legacy_opener.counter());
    }

    // 篡改 tag：Auth 失败，计数器仍同步推进。
    let ct = sealer.seal(b"payload").unwrap();
    let mut data = ct[..ct.len() - AEAD_TAG_LEN].to_vec();
    let mut bad_tag = ct[ct.len() - AEAD_TAG_LEN..].to_vec();
    bad_tag[0] ^= 0x80;
    assert!(matches!(
        slice_opener.open_in_place_slice(&mut data, &bad_tag),
        Err(RemoteError::Auth(_))
    ));
    assert_eq!(slice_opener.counter(), legacy_opener.counter() + 1);

    // tag 长度非法：Auth 失败且推进计数器（与 open 对短输入的行为一致）。
    let mut data = vec![1u8; 8];
    assert!(matches!(
        slice_opener.open_in_place_slice(&mut data, &[0u8; AEAD_TAG_LEN - 1]),
        Err(RemoteError::Auth(_))
    ));
    assert_eq!(slice_opener.counter(), legacy_opener.counter() + 2);
}

#[test]
fn random_nonce_varies() {
    assert_ne!(random_nonce(), random_nonce(), "随机 nonce 不应重复");
}
