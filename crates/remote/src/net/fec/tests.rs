use super::*;

/// 确定性 xorshift64，避免测试依赖外部随机源。
fn next_u64(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

fn random_bytes(state: &mut u64, len: usize) -> Vec<u8> {
    (0..len)
        .map(|_| u8::try_from(next_u64(state) & 0xFF).unwrap())
        .collect()
}

/// 编码整帧并按位图擦除 `mask`（bit i = 1 表示分片 i 丢失），恢复后校验全部分片。
fn check_erasure_mask(
    k: u8,
    m: u8,
    len: usize,
    mask: u32,
    seed: u64,
) -> Result<usize, FecError> {
    let scheme = FecScheme::new(k, m)?;
    let mut state = seed;
    let k_usize = usize::from(k);
    let m_usize = usize::from(m);
    let data: Vec<Vec<u8>> = (0..k_usize)
        .map(|_| random_bytes(&mut state, len))
        .collect();
    let parity = scheme.encode(&data.iter().map(Vec::as_slice).collect::<Vec<_>>())?;
    let mut shards: Vec<Option<Vec<u8>>> = data
        .iter()
        .chain(parity.iter())
        .enumerate()
        .map(|(i, s)| {
            if mask & (1u32 << i) == 0 {
                Some(s.clone())
            } else {
                None
            }
        })
        .collect();
    let restored = scheme.recover(&mut shards)?;
    for (i, original) in data.iter().chain(parity.iter()).enumerate() {
        assert_eq!(shards[i].as_ref(), Some(original), "分片 {i} 恢复不符");
    }
    let expected_restored = (0..k_usize + m_usize)
        .filter(|i| mask & (1u32 << i) != 0)
        .count();
    assert_eq!(restored, expected_restored);
    Ok(restored)
}

#[test]
fn gf_tables_satisfy_field_axioms() {
    let gf = tables();
    for a in 1..=255u8 {
        assert_eq!(gf.mul(a, gf.inv(a)), 1, "a={a} 的逆元错误");
        assert_eq!(gf.mul(a, 1), a);
        assert_eq!(gf.mul(1, a), a);
    }
    // 已知值：2 * 0x80 = 0x1D（0x100 ^ 0x11D），2 * 0x8E = 1（0x11C ^ 0x11D）。
    assert_eq!(gf.mul(2, 0x80), 0x1D);
    assert_eq!(gf.mul(2, 0x8E), 1);
    assert_eq!(gf.mul(0, 0xAB), 0);
    // 分配律抽查。
    for (a, b, c) in [(3u8, 7u8, 11u8), (0x53, 0xCA, 0x1F), (0xFF, 0x80, 0x2D)] {
        assert_eq!(gf.mul(a, b ^ c), gf.mul(a, b) ^ gf.mul(a, c));
    }
}

#[test]
fn scheme_validates_parameters() {
    assert!(FecScheme::new(1, 1).is_ok());
    assert!(FecScheme::new(3, 2).is_ok());
    assert!(FecScheme::new(254, 1).is_ok());
    assert!(FecScheme::new(247, 8).is_ok());
    for (k, m) in [
        (0, 1),
        (1, 0),
        (0, 0),
        (3, 9),
        (254, 2),
        (250, 6),
        (255, 1),
        (200, 56),
    ] {
        assert_eq!(
            FecScheme::new(k, m),
            Err(FecError::InvalidScheme {
                data_shards: k,
                parity_shards: m
            }),
            "({k},{m}) 应被拒绝"
        );
    }
    let scheme = FecScheme::new(3, 2).unwrap();
    assert_eq!(scheme.data_shards(), 3);
    assert_eq!(scheme.parity_shards(), 2);
    assert_eq!(scheme.total_shards(), 5);
}

#[test]
fn single_data_single_parity_is_identity() {
    // k=1, m=1：C[0][0] = 1/(0 ^ 1) = 1 ⇒ 校验分片 == 数据分片。
    let scheme = FecScheme::new(1, 1).unwrap();
    let data = b"hello fec";
    let parity = scheme.encode(&[&data[..]]).unwrap();
    assert_eq!(parity, vec![data.to_vec()]);
}

#[test]
fn encode_is_deterministic() {
    let scheme = FecScheme::new(4, 3).unwrap();
    let mut state = 0x1234_5678_9ABC_DEF0u64;
    let data: Vec<Vec<u8>> = (0..4).map(|_| random_bytes(&mut state, 64)).collect();
    let refs: Vec<&[u8]> = data.iter().map(Vec::as_slice).collect();
    let first = scheme.encode(&refs).unwrap();
    let second = scheme.encode(&refs).unwrap();
    assert_eq!(first, second);
    assert_eq!(first.len(), 3);
    assert!(first.iter().all(|p| p.len() == 64));
    // 换一个方案（同数据）校验分片应当不同，确认系数确实取决于 (k, m)。
    let other = FecScheme::new(4, 2).unwrap().encode(&refs).unwrap();
    assert_ne!(first[0], other[0]);
    // 输入未被修改。
    for (a, b) in data.iter().zip(&refs) {
        assert_eq!(a.as_slice(), *b);
    }
}

#[test]
fn encode_rejects_wrong_shard_count_and_lengths() {
    let scheme = FecScheme::new(3, 2).unwrap();
    let a = [1u8, 2, 3];
    let b = [4u8, 5];
    assert_eq!(
        scheme.encode(&[&a[..], &a[..]]),
        Err(FecError::DataShardCount {
            expected: 3,
            actual: 2
        })
    );
    assert_eq!(
        scheme.encode(&[&a[..], &b[..], &a[..]]),
        Err(FecError::UnequalShardLength {
            shard: 1,
            expected: 3,
            actual: 2
        })
    );
}

#[test]
fn exhaustive_small_erasures_k3_m2() {
    let scheme = FecScheme::new(3, 2).unwrap();
    for mask in 0u32..(1 << 5) {
        let erased = usize::try_from(mask.count_ones()).unwrap();
        let result = check_erasure_mask(3, 2, 19, mask, 0xA5A5_0000 + u64::from(mask));
        if erased <= 2 {
            assert_eq!(result, Ok(erased), "mask={mask:#b}");
        } else {
            assert_eq!(
                result,
                Err(FecError::TooManyMissing {
                    missing: erased,
                    parity: 2
                }),
                "mask={mask:#b}"
            );
        }
    }
    // 无缺失：不做事，原样返回 0。
    let mut shards: Vec<Option<Vec<u8>>> = (0..5u8).map(|i| Some(vec![i; 4])).collect();
    let before = shards.clone();
    assert_eq!(scheme.recover(&mut shards), Ok(0));
    assert_eq!(shards, before);
}

#[test]
fn exhaustive_small_erasures_k2_m4() {
    for mask in 0u32..(1 << 6) {
        let erased = usize::try_from(mask.count_ones()).unwrap();
        let result = check_erasure_mask(2, 4, 7, mask, 0xDEAD_BEEF + u64::from(mask));
        if erased <= 4 {
            assert_eq!(result, Ok(erased), "mask={mask:#b}");
        } else {
            assert!(matches!(result, Err(FecError::TooManyMissing { .. })));
        }
    }
}

#[test]
fn single_parity_recovers_any_one_erasure() {
    // k=4, m=1：任意丢 1 片都能恢复（逐片验证：数据与校验都覆盖）。
    for erased in 0..5u32 {
        assert_eq!(
            check_erasure_mask(4, 1, 33, 1 << erased, 0x0BAD_F00D + u64::from(erased)),
            Ok(1)
        );
    }
}

#[test]
fn too_many_missing_is_reported_and_leaves_shards_untouched() {
    let scheme = FecScheme::new(3, 2).unwrap();
    let mut shards: Vec<Option<Vec<u8>>> =
        vec![Some(vec![1, 2, 3]), None, None, None, Some(vec![9, 9, 9])];
    let before = shards.clone();
    assert_eq!(
        scheme.recover(&mut shards),
        Err(FecError::TooManyMissing {
            missing: 3,
            parity: 2
        })
    );
    assert_eq!(shards, before);
    // 全部缺失（5 > 2）同样报 TooManyMissing。
    let mut all_none: Vec<Option<Vec<u8>>> = vec![None; 5];
    assert_eq!(
        scheme.recover(&mut all_none),
        Err(FecError::TooManyMissing {
            missing: 5,
            parity: 2
        })
    );
    assert!(all_none.iter().all(Option::is_none));
}

#[test]
fn recover_rejects_wrong_plan_length() {
    let scheme = FecScheme::new(3, 2).unwrap();
    let mut too_short: Vec<Option<Vec<u8>>> = vec![None; 4];
    assert_eq!(
        scheme.recover(&mut too_short),
        Err(FecError::PlanMismatch {
            expected: 5,
            actual: 4
        })
    );
    let mut too_long: Vec<Option<Vec<u8>>> = vec![None; 6];
    assert_eq!(
        scheme.recover(&mut too_long),
        Err(FecError::PlanMismatch {
            expected: 5,
            actual: 6
        })
    );
    let mut empty: Vec<Option<Vec<u8>>> = Vec::new();
    assert_eq!(
        scheme.recover(&mut empty),
        Err(FecError::PlanMismatch {
            expected: 5,
            actual: 0
        })
    );
}

#[test]
fn recover_rejects_unequal_present_lengths() {
    let scheme = FecScheme::new(3, 2).unwrap();
    // 无缺失但长度不一致：仍然报错（长度一致性是结构性约束）。
    let mut no_loss = vec![
        Some(vec![0u8; 4]),
        Some(vec![0u8; 4]),
        Some(vec![0u8; 4]),
        Some(vec![0u8; 5]),
        Some(vec![0u8; 4]),
    ];
    assert_eq!(
        scheme.recover(&mut no_loss),
        Err(FecError::UnequalShardLength {
            shard: 3,
            expected: 4,
            actual: 5
        })
    );
    // 有缺失时同样检查在场分片。
    let mut lossy = vec![
        None,
        Some(vec![0u8; 4]),
        Some(vec![0u8; 6]),
        Some(vec![0u8; 4]),
        None,
    ];
    assert_eq!(
        scheme.recover(&mut lossy),
        Err(FecError::UnequalShardLength {
            shard: 2,
            expected: 4,
            actual: 6
        })
    );
}

#[test]
fn recover_is_idempotent_and_repeat_calls_report_zero() {
    // 「重复擦除」：擦除集合由 None 槽位表达，同一位置重复标记只会收缩成一个 None；
    // 恢复一次后再调用应无事可做。
    let scheme = FecScheme::new(4, 2).unwrap();
    let mut state = 0xFEED_FACE_CAFE_BEEFu64;
    let data: Vec<Vec<u8>> = (0..4).map(|_| random_bytes(&mut state, 23)).collect();
    let parity = scheme
        .encode(&data.iter().map(Vec::as_slice).collect::<Vec<_>>())
        .unwrap();
    let mut shards: Vec<Option<Vec<u8>>> = data
        .iter()
        .chain(parity.iter())
        .enumerate()
        .map(|(i, s)| {
            if i == 1 || i == 4 {
                None
            } else {
                Some(s.clone())
            }
        })
        .collect();
    let snapshot = shards.clone();
    // 同一组输入重复调用两次（各自独立副本）结果一致。
    let mut copy = snapshot.clone();
    assert_eq!(scheme.recover(&mut shards), Ok(2));
    assert_eq!(scheme.recover(&mut copy), Ok(2));
    assert_eq!(shards, copy);
    // 已经完整：再调返回 0 且不再变化。
    assert_eq!(scheme.recover(&mut shards), Ok(0));
    assert_eq!(shards, copy);
    for (i, original) in data.iter().chain(parity.iter()).enumerate() {
        assert_eq!(shards[i].as_ref(), Some(original));
    }
}

#[test]
fn missing_parity_only_is_regenerated() {
    let scheme = FecScheme::new(3, 3).unwrap();
    let mut state = 0x0123_4567_89AB_CDEFu64;
    let data: Vec<Vec<u8>> = (0..3).map(|_| random_bytes(&mut state, 31)).collect();
    let parity = scheme
        .encode(&data.iter().map(Vec::as_slice).collect::<Vec<_>>())
        .unwrap();
    let mut shards: Vec<Option<Vec<u8>>> = data
        .iter()
        .map(|d| Some(d.clone()))
        .chain([None, None, None])
        .collect();
    assert_eq!(scheme.recover(&mut shards), Ok(3));
    for (p, expect) in parity.iter().enumerate() {
        assert_eq!(shards[3 + p].as_ref(), Some(expect));
    }
}

#[test]
fn zero_length_shards_are_handled() {
    let scheme = FecScheme::new(2, 2).unwrap();
    let empty: &[u8] = &[];
    let parity = scheme.encode(&[empty, empty]).unwrap();
    assert_eq!(parity, vec![Vec::<u8>::new(), Vec::<u8>::new()]);
    let mut shards: Vec<Option<Vec<u8>>> = vec![None, Some(Vec::new()), None, Some(Vec::new())];
    assert_eq!(scheme.recover(&mut shards), Ok(2));
    assert!(shards.iter().all(|s| s.as_ref().is_some_and(Vec::is_empty)));
}

#[test]
fn large_k_random_data_recovers_two_erasures() {
    let scheme = FecScheme::new(64, 2).unwrap();
    let mut state = 0x5EED_5EED_5EED_5EEDu64;
    let data: Vec<Vec<u8>> = (0..64).map(|_| random_bytes(&mut state, 128)).collect();
    let parity = scheme
        .encode(&data.iter().map(Vec::as_slice).collect::<Vec<_>>())
        .unwrap();
    let full: Vec<Vec<u8>> = data.iter().chain(parity.iter()).cloned().collect();
    for (a, b) in [(0usize, 33usize), (10, 63), (64, 65), (0, 65), (31, 32)] {
        let mut shards: Vec<Option<Vec<u8>>> = full.iter().cloned().map(Some).collect();
        shards[a] = None;
        shards[b] = None;
        assert_eq!(scheme.recover(&mut shards), Ok(2), "擦除 ({a},{b})");
        for (i, expect) in full.iter().enumerate() {
            assert_eq!(shards[i].as_ref(), Some(expect), "擦除 ({a},{b}) 分片 {i}");
        }
    }
}

#[test]
fn max_field_geometry_k247_m8_recovers_full_parity_budget() {
    // 边界：k + m == 255（GF(256) 允许的最大分片总数）。
    let scheme = FecScheme::new(247, 8).unwrap();
    let mut state = 0x1357_9BDF_2468_ACE0u64;
    let data: Vec<Vec<u8>> = (0..247).map(|_| random_bytes(&mut state, 5)).collect();
    let parity = scheme
        .encode(&data.iter().map(Vec::as_slice).collect::<Vec<_>>())
        .unwrap();
    let full: Vec<Vec<u8>> = data.iter().chain(parity.iter()).cloned().collect();
    // 擦掉 8 片：3 个数据 + 5 个校验，覆盖 x^y 取到较大值的下标。
    let mut shards: Vec<Option<Vec<u8>>> = full.iter().cloned().map(Some).collect();
    for &idx in &[0usize, 123, 246, 247, 250, 252, 253, 254] {
        shards[idx] = None;
    }
    assert_eq!(scheme.recover(&mut shards), Ok(8));
    for (i, expect) in full.iter().enumerate() {
        assert_eq!(shards[i].as_ref(), Some(expect), "分片 {i}");
    }
}

#[test]
fn error_display_is_non_empty() {
    let errors = [
        FecError::InvalidScheme {
            data_shards: 0,
            parity_shards: 1,
        },
        FecError::DataShardCount {
            expected: 3,
            actual: 2,
        },
        FecError::PlanMismatch {
            expected: 5,
            actual: 4,
        },
        FecError::UnequalShardLength {
            shard: 1,
            expected: 4,
            actual: 5,
        },
        FecError::TooManyMissing {
            missing: 3,
            parity: 2,
        },
        FecError::SingularMatrix,
    ];
    for err in errors {
        assert_ne!(err.to_string(), "");
    }
}
