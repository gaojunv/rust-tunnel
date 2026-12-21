//! 迁移直连前导帧握手：HMAC-SHA256 鉴权与全双工交换。

use crate::error::{RemoteError, RemoteResult};
use crate::transport::{MigrateRequest, Role};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

/// 迁移直连前导帧的魔数（`RTMG`）。
const MIGRATION_HELLO_MAGIC: [u8; 4] = *b"RTMG";

/// 迁移直连前导帧的协议版本。
const MIGRATION_HELLO_VERSION: u8 = 1;

/// 迁移直连前导帧长度：魔数(4) + 版本(1) + 角色(1) + attempt(4) + MAC(32)。
pub(super) const MIGRATION_HELLO_LEN: usize = 4 + 1 + 1 + 4 + 32;

/// 迁移直连前导交换的超时（写入与读取共享一个窗口）。
///
/// 本端先写、再读对端的前导，两端**都先写**，所以不会互相等（全双工）。
const MIGRATION_HELLO_TIMEOUT: Duration = Duration::from_secs(2);

/// HMAC-SHA256 类型别名。
type HmacSha256 = Hmac<Sha256>;

// ───────────────────────── 迁移直连前导（v12 阶段 B） ─────────────────────────

/// 前导帧里的角色字节（0=控制器，1=被控端）。**线上契约，别改既有取值。**
const fn role_byte(role: Role) -> u8 {
    match role {
        Role::Controller => 0,
        Role::Controlled => 1,
    }
}

/// 本端角色的对端角色。
const fn peer_role(role: Role) -> Role {
    match role {
        Role::Controller => Role::Controlled,
        Role::Controlled => Role::Controller,
    }
}

/// `mac = HMAC-SHA256(hello_key, MAGIC ‖ version ‖ role ‖ attempt_be)`。
///
/// 覆盖魔数与版本是必须的：否则同一把密钥下，把帧头改成另一个版本/魔数的重放也能通过（MAC
/// 只看 attempt 与 role 时）。这里不引入 nonce——attempt 每次尝试唯一、且密钥本就不上数据面，
/// 重放一条**同 attempt** 的旧连接没有额外收益（它对应的正是同一轮迁移）。
fn migration_hello_mac(key: &[u8; 32], role: Role, attempt: u32) -> [u8; 32] {
    let Ok(mut mac) = HmacSha256::new_from_slice(key) else {
        // HMAC 接受任意长度密钥，构造失败实际不可能；返回全零必然通不过校验（fail-closed）。
        return [0u8; 32];
    };
    mac.update(&MIGRATION_HELLO_MAGIC);
    mac.update(&[MIGRATION_HELLO_VERSION]);
    mac.update(&[role_byte(role)]);
    mac.update(&attempt.to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// 组装一条前导帧：
/// `"RTMG"(4) | version=1(1) | role(1) | attempt BE(4) | mac(32)`。
pub(super) fn migration_hello_frame(key: &[u8; 32], role: Role, attempt: u32) -> [u8; MIGRATION_HELLO_LEN] {
    let mut frame = [0u8; MIGRATION_HELLO_LEN];
    frame[..4].copy_from_slice(&MIGRATION_HELLO_MAGIC);
    frame[4] = MIGRATION_HELLO_VERSION;
    frame[5] = role_byte(role);
    frame[6..10].copy_from_slice(&attempt.to_be_bytes());
    frame[10..].copy_from_slice(&migration_hello_mac(key, role, attempt));
    frame
}

/// 校验一条对端前导帧：魔数、版本、**对端角色**、**期望的 attempt**、MAC（常数时间）。
///
/// 任何一项不符都返回 `false`：被控端据此丢弃这条 TCP 连接并继续等下一条，而不是把无关连接
/// 当成迁移流装进会话（那会让会话在提交点之前就因首帧 AEAD 失败而断掉）。
pub(super) fn verify_migration_hello(
    bytes: &[u8],
    key: &[u8; 32],
    expect_attempt: u32,
    expect_peer_role: Role,
) -> bool {
    if bytes.len() != MIGRATION_HELLO_LEN || bytes[..4] != MIGRATION_HELLO_MAGIC {
        return false;
    }
    if bytes[4] != MIGRATION_HELLO_VERSION {
        return false;
    }
    let role = match bytes[5] {
        0 => Role::Controller,
        1 => Role::Controlled,
        _ => return false,
    };
    if role != expect_peer_role {
        return false;
    }
    let Ok(attempt) = <[u8; 4]>::try_from(&bytes[6..10]) else {
        return false;
    };
    if u32::from_be_bytes(attempt) != expect_attempt {
        return false;
    }
    let Ok(mut mac) = HmacSha256::new_from_slice(key) else {
        return false;
    };
    // MAC 的输入恰是帧头 10 字节（魔数 ‖ 版本 ‖ 角色 ‖ attempt）。
    mac.update(&bytes[..10]);
    // `verify_slice` 是常数时间比对且自带长度校验（与 `crate::auth` 一致）。
    mac.verify_slice(&bytes[10..]).is_ok()
}

/// 在一条裸 TCP 上交换迁移前导：先写本端帧，再读并校验对端帧。
///
/// # 为什么直连需要它
///
/// 直连监听端口对任何能到达它的机器都是敞开的（同内网、甚至被端口转发到公网）。若不先证明
/// 「这条连接确实来自持有会话 token 的对端」，任何一条无关连接都会被 `install_pending` 当成
/// 迁移流，随后会话在首帧 AEAD 上失败——而**这个问题在提交点之前就会把会话搞死**，与
/// 「迁移失败可安全放弃」的不变量直接冲突。前导把流绑定到 `token` + `attempt`，让被控端能在
/// 装流之前拒掉不匹配的连接。
///
/// 写与读共享 [`MIGRATION_HELLO_TIMEOUT`] 一个窗口；两端都先写，所以全双工下不会互相等。
pub(super) async fn exchange_migration_hello(
    stream: &mut TcpStream,
    req: &MigrateRequest,
    role: Role,
) -> RemoteResult<()> {
    let frame = migration_hello_frame(&req.hello_key, role, req.attempt);
    let exchange = async {
        stream.write_all(&frame).await?;
        stream.flush().await?;
        let mut peer = [0u8; MIGRATION_HELLO_LEN];
        stream.read_exact(&mut peer).await?;
        if !verify_migration_hello(&peer, &req.hello_key, req.attempt, peer_role(role)) {
            return Err(RemoteError::Signaling("迁移直连前导校验失败".to_owned()));
        }
        Ok(())
    };
    match timeout(MIGRATION_HELLO_TIMEOUT, exchange).await {
        Ok(res) => res,
        Err(_) => Err(RemoteError::Signaling("迁移直连前导交换超时".to_owned())),
    }
}
