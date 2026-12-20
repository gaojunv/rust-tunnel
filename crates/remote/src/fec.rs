//! 帧内前向纠错（FEC）：GF(256) 上的系统码 Reed–Solomon（W1-2 传输层抗丢包基础模块）。
//!
//! # 定位
//!
//! 给「一帧切成 k 个数据分片 + m 个校验分片」的场景提供纯逻辑编解码：发送端
//! [`FecScheme::encode`] 产出 m 个校验分片，接收端在任意 `<= m` 个分片丢失时用
//! [`FecScheme::recover`] 原地补齐缺失分片。本模块**不碰**任何线上字节布局与传输状态，
//! 分片在报文里的位置由 [`crate::chunk`] 负责；也**未接线**到现有会话协议（[`crate::session`]），
//! 供 v13 协议直接复用。
//!
//! # 为什么是系统码 + Cauchy 矩阵
//!
//! - **系统码**：数据分片原样上线，只有校验分片带冗余。收齐数据分片时无需解码、零延迟，
//!   解码只在「有缺失」时发生——消元成本只付在恢复路径上。
//! - **Cauchy 矩阵**：校验分片 `P_i = Σ_j C[i][j] · D_j`，系数
//!   `C[i][j] = 1 / (x_i ⊕ y_j)`，取 `x_i = i`（`0..m`）、`y_j = m + j`（`m..m+k`），
//!   `x` 与 `y` 互不重叠。Cauchy 矩阵的**任意方子阵都非奇异**，所以这是 MDS 码：
//!   任意 `k` 个在场分片都能唯一还原全部 `k` 个数据分片（最少冗余）。这也让解码的
//!   选行逻辑极其简单——有 `a` 个数据分片缺失时，任取 `a` 个在场的校验方程就够。
//! - 字段上限：`k + m <= 255`（`x`/`y` 共占用 `k + m` 个互异元素；GF(256) 共 256 个元素，
//!   留 1 个余量）。校验分片数另设 [`MAX_PARITY_SHARDS`]（8）上限：帧内 FEC 的冗余比例
//!   通常 1~25%，再大不如走 NACK 重传。
//!
//! # 实现与性能
//!
//! - GF(256) 乘法/求逆走 `exp`/`log` 查表（[`GfTables`]，进程内一次 [`OnceLock`] 初始化；
//!   多项式 `0x11D`，生成元 `2`）。`exp` 表长度 512（后段复制前段），乘法免去模 255。
//! - 编码：对每个 `(校验分片, 数据分片)` 系数，先把「乘以该系数」的 256 字节查找表建好，
//!   再对载荷逐字节一次查表 + 异或。k=200+、m<=8 时编码是纯线性扫描。
//! - 解码：只在有缺失时构造 `a × a` 系数矩阵（`a` = 缺失的数据分片数，`<= m`），在
//!   GF(256) 上做高斯-若尔当消元；右端项是长度为分片长度的字节向量，同样用逐系数查表
//!   做整行异或。
//! - 缺失校验分片（数据齐全或数据已恢复后）用同一编码公式重算补回，调用方拿到的
//!   `shards` 在 `Ok` 后是**完整**的。
//!
//! # 错误语义
//!
//! [`FecError`] 全部是结构化枚举，**不 panic**：方案参数非法、输入分片数不符、在场分片
//! 不等长、缺失数超过校验分片数、以及（理论上不会发生的）奇异矩阵都各有变体。恢复失败时
//! `recover` 不修改 `shards`（结果先在临时缓冲区算完再提交）。

use std::sync::OnceLock;

/// GF(256) 的本原多项式 `x^8 + x^4 + x^3 + x^2 + 1`（位模式 `0x11D`）。
const PRIMITIVE_POLY: u16 = 0x11D;

/// 单个 FEC 方案允许的最大校验分片数。
pub const MAX_PARITY_SHARDS: u8 = 8;
/// 单个 FEC 方案允许的最大分片总数（data + parity），GF(256) 的 Cauchy 构造上限。
pub const MAX_TOTAL_SHARDS: u16 = 255;

/// GF(256) 的 `exp`/`log` 查找表。
struct GfTables {
    /// `exp[i] = 2^i`（对 `0..255` 周期）；`255..512` 是前段复制，下标最大到 509。
    exp: [u8; 512],
    /// `log[x]`：`2^log[x] == x`；`log[0]` 无意义（恒 0，不会在 `x == 0` 时被读）。
    log: [u8; 256],
}

impl GfTables {
    /// 以生成元 2 逐次乘 2（`xtime`）建表。
    fn new() -> Self {
        let mut exp = [0u8; 512];
        let mut log = [0u8; 256];
        let mut x: u8 = 1;
        for i in 0..255u8 {
            exp[usize::from(i)] = x;
            log[usize::from(x)] = i;
            // x = x * 2；若最高位溢出则约简回本原多项式。
            let doubled = (u16::from(x) << 1) ^ if x & 0x80 != 0 { PRIMITIVE_POLY } else { 0 };
            x = doubled.to_le_bytes()[0];
        }
        let mut i = 0usize;
        while i < 257 {
            exp[255 + i] = exp[i];
            i += 1;
        }
        Self { exp, log }
    }

    /// GF(256) 乘法。
    #[inline]
    fn mul(&self, a: u8, b: u8) -> u8 {
        if a == 0 || b == 0 {
            return 0;
        }
        let la = usize::from(self.log[usize::from(a)]);
        let lb = usize::from(self.log[usize::from(b)]);
        self.exp[la + lb]
    }

    /// GF(256) 求逆；调用方保证 `a != 0`。
    #[inline]
    fn inv(&self, a: u8) -> u8 {
        debug_assert!(a != 0);
        // log[a] ∈ 0..=254 → 255 - log[a] ∈ 1..=255；exp[255] == exp[0] == 1，正好覆盖 a == 1。
        self.exp[255 - usize::from(self.log[usize::from(a)])]
    }
}

/// 进程内唯一的 GF(256) 表。
fn tables() -> &'static GfTables {
    static TABLES: OnceLock<GfTables> = OnceLock::new();
    TABLES.get_or_init(GfTables::new)
}

/// 把 `usize` 的低 8 位取成 `u8`（调用方保证范围，避免 `as` 截断转换）。
#[inline]
fn low_u8(value: usize) -> u8 {
    value.to_le_bytes()[0]
}

/// `dst ^= coeff · src`（GF(256)），`dst.len() == src.len()`；长度不等时只处理公共前缀。
fn add_scaled(dst: &mut [u8], src: &[u8], coeff: u8, gf: &GfTables) {
    if coeff == 0 {
        return;
    }
    if coeff == 1 {
        for (d, &s) in dst.iter_mut().zip(src) {
            *d ^= s;
        }
        return;
    }
    let mut table = [0u8; 256];
    for (i, slot) in table.iter_mut().enumerate() {
        *slot = gf.mul(coeff, low_u8(i));
    }
    for (d, &s) in dst.iter_mut().zip(src) {
        *d ^= table[usize::from(s)];
    }
}

/// `row = factor · row`（GF(256) 逐字节缩放）。
fn scale_bytes(row: &mut [u8], factor: u8, gf: &GfTables) {
    if factor == 1 {
        return;
    }
    if factor == 0 {
        row.fill(0);
        return;
    }
    let mut table = [0u8; 256];
    for (i, slot) in table.iter_mut().enumerate() {
        *slot = gf.mul(factor, low_u8(i));
    }
    for b in row {
        *b = table[usize::from(*b)];
    }
}

/// Cauchy 系数 `C[p][d] = 1 / (p ⊕ (m + d))`（`p ∈ 0..m`、`d ∈ 0..k`，`m + d <= 254`）。
#[inline]
fn cauchy_coeff(gf: &GfTables, parity_idx: usize, data_idx: usize, parity_shards: usize) -> u8 {
    let x = low_u8(parity_idx);
    let y = low_u8(parity_shards + data_idx);
    gf.inv(x ^ y)
}

/// FEC 编解码错误（结构化，不携带明文载荷）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FecError {
    /// 方案参数非法：`data >= 1`、`parity >= 1`、`parity <= MAX_PARITY_SHARDS`、
    /// `data + parity <= MAX_TOTAL_SHARDS` 必须同时成立。
    #[error("FEC 方案参数非法：data={data_shards}, parity={parity_shards}")]
    InvalidScheme {
        /// 请求的数据分片数。
        data_shards: u8,
        /// 请求的校验分片数。
        parity_shards: u8,
    },
    /// `encode` 传入的数据分片个数与方案不符。
    #[error("数据分片个数不符：方案要求 {expected}，实际 {actual}")]
    DataShardCount {
        /// 方案声明的数据分片数。
        expected: usize,
        /// 调用方传入的数量。
        actual: usize,
    },
    /// `recover` 的 `shards` 长度与 `data + parity` 不符。
    #[error("分片表长度不符：方案要求 {expected}，实际 {actual}")]
    PlanMismatch {
        /// 方案要求的总分片数。
        expected: usize,
        /// 调用方传入的槽位数。
        actual: usize,
    },
    /// 在场分片长度不一致（分片 `shard` 为 `actual` 字节，期望 `expected` 字节）。
    #[error("分片长度不一致：分片 {shard} 为 {actual} 字节，期望 {expected} 字节")]
    UnequalShardLength {
        /// 长度不符的分片下标。
        shard: usize,
        /// 首个在场分片（或首个数据分片）的长度。
        expected: usize,
        /// 该分片的实际长度。
        actual: usize,
    },
    /// 缺失分片数超过校验分片数，无法恢复。
    #[error("缺失分片过多：缺失 {missing} 个，校验分片只有 {parity} 个")]
    TooManyMissing {
        /// 缺失分片总数（`None` 槽位数）。
        missing: usize,
        /// 方案的校验分片数。
        parity: usize,
    },
    /// 解码矩阵奇异（Cauchy 构造下不会发生，纯防御）。
    #[error("FEC 解码矩阵奇异，无法恢复")]
    SingularMatrix,
}

/// 系统码 Reed–Solomon 方案：`data_shards` 个数据分片 + `parity_shards` 个校验分片。
///
/// 构造即校验（[`FecScheme::new`]），字段私有，不变量由类型保证：
/// `data >= 1`、`1 <= parity <= MAX_PARITY_SHARDS`、`data + parity <= MAX_TOTAL_SHARDS`。
///
/// 典型用法：`data_shards` 取 `ceil(frame_bytes / MAX_CHUNK_PAYLOAD)`（见
/// [`crate::chunk::MAX_CHUNK_PAYLOAD`]），`parity_shards` 取 1~4。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FecScheme {
    data_shards: u8,
    parity_shards: u8,
}

impl FecScheme {
    /// 构造并校验方案。
    ///
    /// # Errors
    ///
    /// 任一不变量不满足（`data == 0`、`parity == 0`、`parity > 8`、`data + parity > 255`）时
    /// 返回 [`FecError::InvalidScheme`]。
    pub fn new(data_shards: u8, parity_shards: u8) -> Result<Self, FecError> {
        let total = u16::from(data_shards) + u16::from(parity_shards);
        if data_shards == 0
            || parity_shards == 0
            || parity_shards > MAX_PARITY_SHARDS
            || total > MAX_TOTAL_SHARDS
        {
            return Err(FecError::InvalidScheme {
                data_shards,
                parity_shards,
            });
        }
        Ok(Self {
            data_shards,
            parity_shards,
        })
    }

    /// 数据分片数 `k`。
    #[must_use]
    pub const fn data_shards(&self) -> u8 {
        self.data_shards
    }

    /// 校验分片数 `m`。
    #[must_use]
    pub const fn parity_shards(&self) -> u8 {
        self.parity_shards
    }

    /// 分片总数 `k + m`。
    #[must_use]
    pub fn total_shards(&self) -> usize {
        usize::from(self.data_shards) + usize::from(self.parity_shards)
    }

    /// 计算校验分片：`data` 必须恰好 `k` 片且**等长**；返回 `m` 个与数据等长的校验分片。
    ///
    /// 输出完全确定（同一输入恒得同一输出），不修改输入。
    ///
    /// # Errors
    ///
    /// - `data.len() != k` → [`FecError::DataShardCount`]
    /// - 任一数据分片长度与首片不同 → [`FecError::UnequalShardLength`]
    pub fn encode(&self, data: &[&[u8]]) -> Result<Vec<Vec<u8>>, FecError> {
        let k = usize::from(self.data_shards);
        let m = usize::from(self.parity_shards);
        if data.len() != k {
            return Err(FecError::DataShardCount {
                expected: k,
                actual: data.len(),
            });
        }
        let shard_len = data.first().map_or(0, |s| s.len());
        for (idx, shard) in data.iter().enumerate() {
            if shard.len() != shard_len {
                return Err(FecError::UnequalShardLength {
                    shard: idx,
                    expected: shard_len,
                    actual: shard.len(),
                });
            }
        }
        let gf = tables();
        let mut parity = Vec::with_capacity(m);
        for p in 0..m {
            let mut out = vec![0u8; shard_len];
            for (d, shard) in data.iter().enumerate() {
                let coeff = cauchy_coeff(gf, p, d, m);
                add_scaled(&mut out, shard, coeff, gf);
            }
            parity.push(out);
        }
        Ok(parity)
    }

    /// 原地恢复：`shards` 是长度为 `k + m` 的槽位表，`0..k` 为数据分片，`k..k+m` 为校验分片；
    /// `None` 表示该分片缺失（擦除）。
    ///
    /// 当场恢复所有缺失分片（缺失的数据分片由校验方程解出；缺失的校验分片随后按数据重算），
    /// 返回**被补回的分片总数**（数据 + 校验，等于传入时 `None` 的个数）。无缺失时直接返回
    /// `Ok(0)`。恢复失败返回 `Err` 且不修改 `shards`。
    ///
    /// # Errors
    ///
    /// - `shards.len() != k + m` → [`FecError::PlanMismatch`]
    /// - 在场分片长度不一致 → [`FecError::UnequalShardLength`]
    /// - 缺失总数 `> m` → [`FecError::TooManyMissing`]
    /// - 方程组奇异（Cauchy 构造下不会出现）→ [`FecError::SingularMatrix`]
    pub fn recover(&self, shards: &mut [Option<Vec<u8>>]) -> Result<usize, FecError> {
        let k = usize::from(self.data_shards);
        let m = usize::from(self.parity_shards);
        let total = k + m;
        if shards.len() != total {
            return Err(FecError::PlanMismatch {
                expected: total,
                actual: shards.len(),
            });
        }

        // 1. 统计缺失 + 校验在场分片等长。
        let mut shard_len: Option<usize> = None;
        let mut missing = 0usize;
        for (idx, slot) in shards.iter().enumerate() {
            match slot {
                Some(shard) => match shard_len {
                    Some(expected) if expected != shard.len() => {
                        return Err(FecError::UnequalShardLength {
                            shard: idx,
                            expected,
                            actual: shard.len(),
                        });
                    }
                    _ => shard_len = Some(shard.len()),
                },
                None => missing += 1,
            }
        }
        if missing == 0 {
            return Ok(0);
        }
        if missing > m {
            return Err(FecError::TooManyMissing { missing, parity: m });
        }
        // missing <= m < k + m，故至少有一个在场分片，长度必已确定。
        let len = shard_len.unwrap_or(0);

        // 2. 解出缺失的数据分片（结果先放临时区，全部成功后再提交）。
        let missing_data: Vec<usize> = (0..k).filter(|&j| shards[j].is_none()).collect();
        let mut recovered_data: Vec<(usize, Vec<u8>)> = Vec::with_capacity(missing_data.len());
        if !missing_data.is_empty() {
            let a = missing_data.len();
            let available_parity: Vec<usize> =
                (0..m).filter(|&p| shards[k + p].is_some()).collect();
            // 缺失总数 = a + (缺失校验数) <= m ⇒ 在场校验数 >= a；仍做防御性检查。
            if available_parity.len() < a {
                return Err(FecError::TooManyMissing { missing, parity: m });
            }
            let gf = tables();
            let mut mat: Vec<Vec<u8>> = Vec::with_capacity(a);
            let mut rhs: Vec<Vec<u8>> = Vec::with_capacity(a);
            for &p in available_parity.iter().take(a) {
                // 方程：Σ_{j ∈ missing_data} C[p][j] · D_j
                //       = P_p ⊕ Σ_{j ∈ 已知数据} C[p][j] · D_j
                let row: Vec<u8> = missing_data
                    .iter()
                    .map(|&j| cauchy_coeff(gf, p, j, m))
                    .collect();
                mat.push(row);
                let mut acc = vec![0u8; len];
                if let Some(parity) = shards[k + p].as_ref() {
                    for (dst, &src) in acc.iter_mut().zip(parity.iter()) {
                        *dst ^= src;
                    }
                }
                for (j, slot) in shards.iter().take(k).enumerate() {
                    if let Some(data_j) = slot {
                        add_scaled(&mut acc, data_j, cauchy_coeff(gf, p, j, m), gf);
                    }
                }
                rhs.push(acc);
            }
            let solution = solve_gf(gf, mat, rhs, a)?;
            for (&j, shard) in missing_data.iter().zip(solution) {
                recovered_data.push((j, shard));
            }
        }

        // 3. 提交恢复出的数据分片，并按完整数据重算缺失的校验分片。
        let mut restored = 0usize;
        for (j, shard) in recovered_data {
            shards[j] = Some(shard);
            restored += 1;
        }
        let missing_parity: Vec<usize> = (0..m).filter(|&p| shards[k + p].is_none()).collect();
        if !missing_parity.is_empty() {
            let regenerated = {
                let data_slices: Vec<&[u8]> = shards
                    .iter()
                    .take(k)
                    .map(|slot| slot.as_deref().unwrap_or(&[]))
                    .collect();
                self.encode(&data_slices)?
            };
            for p in missing_parity {
                if let Some(shard) = regenerated.get(p) {
                    shards[k + p] = Some(shard.clone());
                    restored += 1;
                }
            }
        }
        Ok(restored)
    }
}

/// 在 GF(256) 上解 `n × n` 线性方程组（高斯-若尔当消元，原地）。
///
/// `mat` 是 `n × n` 系数矩阵，`rhs` 是 `n` 个长度为 `len` 的字节向量；返回解向量
/// `x[i]`（`n` 个长度为 `len` 的字节向量），满足 `mat · x = rhs`。
fn solve_gf(
    gf: &GfTables,
    mut mat: Vec<Vec<u8>>,
    mut rhs: Vec<Vec<u8>>,
    n: usize,
) -> Result<Vec<Vec<u8>>, FecError> {
    for col in 0..n {
        // 选主元：Cauchy 子阵保证非奇异，找不到主元只可能是实现 bug，报结构化错误而非 panic。
        let pivot = (col..n)
            .find(|&r| {
                mat.get(r)
                    .and_then(|row| row.get(col))
                    .is_some_and(|&v| v != 0)
            })
            .ok_or(FecError::SingularMatrix)?;
        if pivot != col {
            mat.swap(col, pivot);
            rhs.swap(col, pivot);
        }
        // 归一化主元行。
        let pivot_value = mat
            .get(col)
            .and_then(|row| row.get(col))
            .copied()
            .ok_or(FecError::SingularMatrix)?;
        let inv = gf.inv(pivot_value);
        if inv != 1 {
            if let Some(row) = mat.get_mut(col) {
                for value in row.iter_mut().skip(col) {
                    *value = gf.mul(*value, inv);
                }
            }
            if let Some(row) = rhs.get_mut(col) {
                scale_bytes(row, inv, gf);
            }
        }
        let pivot_mat_row = mat.get(col).cloned().unwrap_or_default();
        let pivot_rhs_row = rhs.get(col).cloned().unwrap_or_default();
        // 消去其余行的第 col 列。
        for r in 0..n {
            if r == col {
                continue;
            }
            let factor = mat
                .get(r)
                .and_then(|row| row.get(col))
                .copied()
                .unwrap_or(0);
            if factor == 0 {
                continue;
            }
            if let Some(row) = mat.get_mut(r) {
                for (value, &pivot_value) in row.iter_mut().zip(&pivot_mat_row).skip(col) {
                    *value ^= gf.mul(factor, pivot_value);
                }
            }
            if let Some(row) = rhs.get_mut(r) {
                add_scaled(row, &pivot_rhs_row, factor, gf);
            }
        }
    }
    Ok(rhs)
}

#[cfg(test)]
mod tests {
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
}
