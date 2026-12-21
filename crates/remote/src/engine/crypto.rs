//! 数据面加密：X25519 临时密钥交换 + ChaCha20-Poly1305 AEAD。
//!
//! # 为什么需要
//!
//! relay_server 中继**不理解**它转发的内容，屏幕帧在中继路径上是明文可见的（服务端进程也能看到）。
//! 两端都是自研实现，加一层端到端加密成本很低，因此阶段 1 就做掉。
//!
//! # 握手与密钥派生
//!
//! 1. 控制器在 `Hello` 里带一个 X25519 临时公钥，被控端在 `HelloAck` 里带回自己的临时公钥。
//! 2. 双方各做一次 ECDH 得到共享秘密，再用 [`derive_session_keys`] 派生出**两条方向独立的
//!    对称密钥**（`send` / `recv`），从而两个方向的 nonce 计数器互不干扰。
//! 3. 握手帧本身是明文的（此时还没有密钥）；`HelloAck` 之后双方各自装上 [`Cipher`]，
//!    后续所有帧载荷被 AEAD 加密。
//!
//! # 为什么 token 必须进 KDF（**别去掉**）
//!
//! 裸的 ECDH **不足以**抵挡本模块要防的那个对手——中继方。`Hello` / `HelloAck` 都是明文，
//! 中继方可以把两端的临时公钥各自换成自己的，分别与两端完成 ECDH，从而明文读取并**注入**
//! 全部屏幕帧与输入事件。注意 `Hello` 里的 HMAC 覆盖的是
//! `session_id ‖ controller_name ‖ nonce`，**不含**临时公钥；`HelloAck` 则完全没有 MAC。
//!
//! 所以密钥派生的输入必须含一个中继方不知道的秘密——即服务端经**加密控制通道**下发、
//! 且从不上数据面的一次性 `token`。中继方替换公钥后，两端算出的 `shared` 与公钥对都不同，
//! 而它不知道 token，因此既算不出控制器的密钥也算不出被控端的密钥；两端密钥不一致 →
//! 第一帧 AEAD 认证失败 → 会话失败关闭。不替换公钥则它只有密文。它唯一能做的就是丢包，
//! 而那是它本来就有的能力。
//!
//! 派生函数是一个以 SHA-256 为核心的简化 KDF
//! （`token ‖ shared ‖ 域分隔标签 ‖ session_id ‖ 公钥对`）。输入含高熵共享秘密与高熵 token，
//! 且标签把两个方向域分隔开，满足密钥分离需求；这里不引入完整 HKDF 是为了避免额外的
//! 可失败构造调用。

use crate::error::{RemoteError, RemoteResult};
use chacha20poly1305::aead::{Aead, AeadInPlace, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Nonce, Tag};
use rand::RngCore as _;
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey, StaticSecret};

/// X25519 公钥长度。
pub const X25519_PUBLIC_LEN: usize = 32;

/// ChaCha20-Poly1305 的 nonce 长度。
const NONCE_LEN: usize = 12;

/// 对称密钥长度。
const KEY_LEN: usize = 32;

/// AEAD 认证标签（Poly1305 tag）长度；密文载荷末尾恒为这 16 字节。
pub const AEAD_TAG_LEN: usize = 16;

/// 一对 X25519 临时密钥。
pub struct EphemeralKeyPair {
    /// 私钥（临时，仅本端持有）。
    secret: StaticSecret,
    /// 对应的公钥。
    public: PublicKey,
}

impl std::fmt::Debug for EphemeralKeyPair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 私钥不进日志。
        f.debug_struct("EphemeralKeyPair")
            .field("public", &self.public_bytes())
            .finish_non_exhaustive()
    }
}

impl EphemeralKeyPair {
    /// 生成一对新的临时密钥。
    #[must_use]
    pub fn generate() -> Self {
        // x25519-dalek 3.x 的随机源接口换到 rand_core 0.10；这里用其 getrandom
        // feature 提供的 `random()`（系统 CSPRNG），与本 crate 的 rand 0.8 解耦。
        let secret = StaticSecret::random();
        let public = PublicKey::from(&secret);
        Self { secret, public }
    }

    /// 本端公钥的字节表示（32 字节）。
    #[must_use]
    pub fn public_bytes(&self) -> [u8; X25519_PUBLIC_LEN] {
        self.public.to_bytes()
    }

    /// 与对端公钥做 ECDH，得到 32 字节共享秘密。
    ///
    /// 拒绝**低阶点**（`was_contributory() == false`）：那类公钥会把共享秘密压成全零之类的
    /// 已知值。混入 token 后攻击者仍拿不到密钥，但这是标准卫生，顺手做掉。
    ///
    /// # Errors
    /// 对端公钥不是 32 字节、或为低阶点时返回 [`RemoteError::Auth`]。
    pub fn diffie_hellman(&self, peer_public: &[u8]) -> RemoteResult<[u8; KEY_LEN]> {
        let arr: [u8; X25519_PUBLIC_LEN] = peer_public.try_into().map_err(|_| {
            RemoteError::Auth(format!(
                "对端 X25519 公钥应为 {X25519_PUBLIC_LEN} 字节，实得 {}",
                peer_public.len()
            ))
        })?;
        let shared = self.secret.diffie_hellman(&PublicKey::from(arr));
        if !shared.was_contributory() {
            return Err(RemoteError::Auth(
                "对端 X25519 公钥为低阶点，拒绝".to_owned(),
            ));
        }
        Ok(shared.to_bytes())
    }
}

/// 一次会话的两条方向密钥。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionKeys {
    /// 本端发送方向使用的密钥。
    pub send: [u8; KEY_LEN],
    /// 本端接收方向使用的密钥。
    pub recv: [u8; KEY_LEN],
}

/// 以 SHA-256 为核心的简化 KDF：
/// `SHA256(标签 ‖ 长度前缀(token) ‖ token ‖ 共享秘密 ‖ 长度前缀(session_id) ‖ session_id ‖ 公钥对)`。
///
/// `token` 是服务端经加密控制通道下发、且**从不上数据面**的一次性秘密。把它作为 KDF 输入
/// 是本次密钥交换的**认证**来源：中继方（攻击者）能替换两端的临时公钥，但它不知道 token，
/// 因此替换后算不出与任一端一致的密钥——两端密钥不一致，第一帧 AEAD 即认证失败，会话
/// 失败关闭。详见模块文档「为什么 token 必须进 KDF」。
fn kdf(
    token: &str,
    shared: &[u8; KEY_LEN],
    session_id: &str,
    initiator_pub: &[u8; 32],
    responder_pub: &[u8; 32],
    label: &[u8],
) -> [u8; KEY_LEN] {
    let mut hasher = Sha256::new();
    hasher.update(b"rt-remote-kdf-v1");
    hasher.update(label);
    hasher.update((token.len() as u64).to_be_bytes());
    hasher.update(token.as_bytes());
    hasher.update(shared);
    hasher.update((session_id.len() as u64).to_be_bytes());
    hasher.update(session_id.as_bytes());
    hasher.update(initiator_pub);
    hasher.update(responder_pub);
    hasher.finalize().into()
}

/// 从共享秘密派生方向密钥。
///
/// `token` 为服务端下发的一次性会话秘密，两端必须传同一个值；它同时承担**认证**职责，
/// 理由见 [`kdf`]。
///
/// `initiator` 表示本端是否为发起方（控制器）。发起方的 `send` 等于被控端的 `recv`，
/// 反之亦然，因此两个方向的 nonce 计数器天然独立、互不干扰。
#[must_use]
pub fn derive_session_keys(
    token: &str,
    shared: &[u8; KEY_LEN],
    session_id: &str,
    initiator_pub: &[u8; 32],
    responder_pub: &[u8; 32],
    initiator: bool,
) -> SessionKeys {
    let k_a = kdf(
        token,
        shared,
        session_id,
        initiator_pub,
        responder_pub,
        b"initiator->responder",
    );
    let k_b = kdf(
        token,
        shared,
        session_id,
        initiator_pub,
        responder_pub,
        b"responder->initiator",
    );
    if initiator {
        SessionKeys {
            send: k_a,
            recv: k_b,
        }
    } else {
        SessionKeys {
            send: k_b,
            recv: k_a,
        }
    }
}

/// 单向 AEAD 加密器：固定密钥 + 单调递增的 nonce 计数器。
///
/// 每个方向各持一个实例，计数器从 0 开始逐帧递增；TCP 保证帧不丢不乱序，因此两端计数器
/// 始终同步。计数器用 `u64` 回绕（实际会话不可能到达 2^64 帧）。
pub struct Cipher {
    /// AEAD 实例。
    aead: ChaCha20Poly1305,
    /// 下一个 nonce 计数器。
    counter: u64,
}

impl std::fmt::Debug for Cipher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 密钥不进日志。
        f.debug_struct("Cipher")
            .field("counter", &self.counter)
            .finish_non_exhaustive()
    }
}

impl Cipher {
    /// 用 32 字节对称密钥构造。
    ///
    /// # Errors
    /// 密钥长度不为 32 时返回 [`RemoteError::Auth`]（正常路径下不可能）。
    pub fn new(key: [u8; KEY_LEN]) -> RemoteResult<Self> {
        let aead = ChaCha20Poly1305::new_from_slice(&key)
            .map_err(|_| RemoteError::Auth("ChaCha20-Poly1305 密钥长度非法".to_owned()))?;
        Ok(Self { aead, counter: 0 })
    }

    /// 当前 nonce 计数器（已加密/解密的帧数）。
    #[must_use]
    pub fn counter(&self) -> u64 {
        self.counter
    }

    /// 生成下一个 nonce（4 字节零 + 8 字节大端计数器）并推进计数器。
    fn next_nonce(&mut self) -> [u8; NONCE_LEN] {
        let mut nonce = [0u8; NONCE_LEN];
        nonce[4..].copy_from_slice(&self.counter.to_be_bytes());
        self.counter = self.counter.wrapping_add(1);
        nonce
    }

    /// 加密一段明文，输出「密文 ‖ 16 字节 tag」。
    ///
    /// # Errors
    /// AEAD 加密失败时返回 [`RemoteError::Codec`]。
    pub fn seal(&mut self, plaintext: &[u8]) -> RemoteResult<Vec<u8>> {
        let nonce = self.next_nonce();
        self.aead
            .encrypt(Nonce::from_slice(&nonce), plaintext)
            .map_err(|err| RemoteError::Codec(format!("AEAD 加密失败: {err}")))
    }

    /// 解密一段「密文 ‖ tag」。
    ///
    /// # Errors
    /// 认证失败或密文被篡改时返回 [`RemoteError::Auth`]。
    pub fn open(&mut self, ciphertext: &[u8]) -> RemoteResult<Vec<u8>> {
        let nonce = self.next_nonce();
        self.aead
            .decrypt(Nonce::from_slice(&nonce), ciphertext)
            .map_err(|err| RemoteError::Auth(format!("AEAD 解密/认证失败: {err}")))
    }

    /// 原地加密一段明文：`buf` 原为明文，返回时变为「密文 ‖ 16 字节 tag」。
    ///
    /// nonce 语义与 [`Cipher::seal`] **完全一致**：共用同一个 `counter`，对同一密钥实例按相同
    /// 顺序调用产出逐字节相同的密文，并同样在加密前推进计数器（即使 AEAD 报错）。区别只在
    /// 于不分配新 `Vec`、不拷贝明文——密文直接覆写进 `buf`，仅当容量不足时追加 16 字节
    /// （跨帧复用的缓冲通常不再分配）。
    ///
    /// # Errors
    /// AEAD 加密失败时返回 [`RemoteError::Codec`]，并把 `buf` 截回原明文长度。
    pub fn seal_in_place(&mut self, buf: &mut Vec<u8>) -> RemoteResult<()> {
        // 与 `seal` 相同的计数规则：先取 nonce（推进计数器），再加密。
        let nonce = self.next_nonce();
        let plain_len = buf.len();
        buf.resize(plain_len + AEAD_TAG_LEN, 0);
        let result = {
            let (data, tag_slot) = buf.split_at_mut(plain_len);
            self.aead
                .encrypt_in_place_detached(Nonce::from_slice(&nonce), b"", data)
                .map_err(|err| RemoteError::Codec(format!("AEAD 加密失败: {err}")))
                .map(|tag| tag_slot.copy_from_slice(tag.as_slice()))
        };
        if result.is_err() {
            // 恢复明文长度（内容已被就地改写，但长度语义保持为原明文）。
            buf.truncate(plain_len);
        }
        result
    }

    /// 原地解密一段「密文 ‖ 16 字节 tag」：成功后 `buf` 变为明文并截掉末尾 16 字节 tag。
    ///
    /// nonce 语义与 [`Cipher::open`] 一致：共用同一个 `counter`，每次调用都推进计数器（包括
    /// 认证失败）。认证失败时**不截断** `buf`，且其内容可能已被改写成垃圾（ChaCha20 流在
    /// 验 tag 之前就已就地异或）——调用方应直接丢弃该缓冲。
    ///
    /// # Errors
    /// 认证失败（密文被篡改、总长不足 16 字节 tag、或密钥/方向不对）时返回 [`RemoteError::Auth`]。
    pub fn open_in_place(&mut self, buf: &mut Vec<u8>) -> RemoteResult<()> {
        let len = buf.len();
        if len < AEAD_TAG_LEN {
            // 与 `open` 一致：长度非法也算一次失败的 open，先推进计数器再报错。
            let _ = self.next_nonce();
            return Err(RemoteError::Auth(format!(
                "AEAD 解密/认证失败: 密文长度 {len} 不足 {AEAD_TAG_LEN} 字节 tag"
            )));
        }
        let plain_len = len - AEAD_TAG_LEN;
        let mut tag = [0u8; AEAD_TAG_LEN];
        tag.copy_from_slice(&buf[plain_len..]);
        self.open_in_place_slice(&mut buf[..plain_len], &tag)?;
        buf.truncate(plain_len);
        Ok(())
    }

    /// 原地解密分离给出的「密文 `data` + 认证标签 `tag`」：成功后 `data` 原地变为明文，长度不变。
    ///
    /// 这是零拷贝解码路径的底层入口：调用方（如 `session::SessionCodec`）直接从帧缓冲切出密文区
    /// 与末尾 16 字节 tag 传进来，省掉「先拷一份密文、`open` 再返回一个新 `Vec`」的两份拷贝。
    /// nonce 语义与 [`Cipher::open`] **完全一致**：共用同一 `counter`，每次调用都先推进计数器
    /// （包括 `tag` 长度非法与认证失败）。`tag.len()` 不为 [`AEAD_TAG_LEN`] 时直接判认证失败。
    ///
    /// # Errors
    /// 认证失败（`tag` 长度不为 16 字节、密文被篡改、或密钥/方向不对）时返回 [`RemoteError::Auth`]；
    /// 失败时 `data` 内容不可信（可能已被就地改写）。
    pub fn open_in_place_slice(&mut self, data: &mut [u8], tag: &[u8]) -> RemoteResult<()> {
        let nonce = self.next_nonce();
        if tag.len() != AEAD_TAG_LEN {
            return Err(RemoteError::Auth(format!(
                "AEAD 解密/认证失败: tag 长度应为 {AEAD_TAG_LEN} 字节，实得 {}",
                tag.len()
            )));
        }
        let tag = Tag::from_slice(tag);
        self.aead
            .decrypt_in_place_detached(Nonce::from_slice(&nonce), b"", data, tag)
            .map_err(|err| RemoteError::Auth(format!("AEAD 解密/认证失败: {err}")))
    }
}

/// 生成 32 字节随机 nonce（握手防重放用）。
#[must_use]
pub fn random_nonce() -> [u8; KEY_LEN] {
    let mut nonce = [0u8; KEY_LEN];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    nonce
}

#[cfg(test)]
mod tests;
