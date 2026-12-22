//! 控制通道消息处理：`RemoteBridge` 实现、能力通告、授权/应答/结束路由与拒绝响应构造。

use super::RemoteManager;
use rust_tunnel_common::protocol::{ControlMessage, RemoteParams};
use rust_tunnel_common::remote_bridge::RemoteBridge;
use tokio::sync::mpsc;

impl RemoteManager {
    /// 处理 `RemoteCapability`。
    fn on_capability(&self, params: Option<RemoteParams>) {
        let filled = params.map(|mut p| {
            if p.rendezvous_host.is_empty() {
                p.rendezvous_host.clone_from(&self.cfg.server_host);
            }
            p
        });
        let capability = filled.is_some();
        {
            let mut inner = self.lock_inner();
            inner.params = filled;
        }
        self.update_ui(move |s| {
            s.capability = capability;
        });
        if capability {
            self.announce();
            // 提前登记到会合服务器。**这一步不能省**：控制器的中继请求若早于被控端登记到达
            // signal_server，会被静默丢弃（见 `TransportEstablisher::prepare` 的说明）。
            self.prewarm();
        }
    }

    /// 处理 `RemoteSessionResponse`（控制器侧）。
    ///
    /// - `accepted:true` 命中该 `session_id` 的待确认授权 → 启动该会话的数据面；若授权尚未
    ///   到达（乱序）则按 sid 暂存，等 [`Self::start_controller`] 到达时立即建立。
    /// - 拒绝：`session_id` 非空时只收尾该 sid；**为空**时按「最早一个待决请求被拒」处理，
    ///   只清占位协商（见 [`Self::deny_unissued_request`]）。
    ///
    /// **拒绝路径的 `session_id` 可能是空串**（服务端在会话签发之前就拒绝了：目标离线/未开启
    /// 被控，见 `crates/server/src/control_plane/remote.rs::deny_connect`），因此不能拿它
    /// 去对号。多开后更不能假设「某个会话就是被拒的那一个」：已建立的会话一律保留，只清最早
    /// 一个未建立的占位。
    pub(super) fn on_session_response(&self, session_id: &str, accepted: bool, reason: Option<String>) {
        if accepted {
            let matches_grant = self
                .lock_inner()
                .pending_grants
                .iter()
                .any(|g| g.session_id == session_id);
            if matches_grant {
                self.begin_controller_session(session_id);
            } else if !session_id.is_empty() {
                // 乱序防御：确认先于授权到达，按 sid 暂存，等授权到达时立即建立。按集合去重，
                // 服务端重发同一条确认不应堆积多条。
                let mut inner = self.lock_inner();
                if !inner.early_accepts.iter().any(|sid| sid == session_id) {
                    inner.early_accepts.push(session_id.to_owned());
                }
            }
            return;
        }

        let reason = reason.unwrap_or_else(|| "对端拒绝".to_owned());
        if session_id.is_empty() {
            // 未签发会话即可拒绝：响应里没有 id 可对号，只能按「当前待决请求被拒」处理。
            //
            // **关键**：必须连同 `active` 里的**占位会话**一起清——早退分支若只清授权就直接
            // return，兜底的 `on_wait_timeout` 会因 `pending_grant` 已空而失效，`active` 就永久
            // 停在 `Negotiating`。但**已建立**的会话不能清（它与这条拒绝无关），故走
            // [`Self::deny_unissued_request`] 而不是 `conclude_session(None, _)`。
            self.deny_unissued_request(reason);
            return;
        }
        // 非空 sid：按 id 对号清理；不属于当前会话（迟到的拒绝）则原样忽略。
        self.conclude_session(Some(session_id), Some(reason));
    }

    /// 处理 `RemoteSessionEnd`：中断匹配的会话且**不再回发**结束（避免回声）。
    pub(super) fn on_remote_session_end(&self, session_id: &str, reason: &str) {
        // 会话已被服务端判死：挂起记录留着也不会再被消费。
        self.lock_inner().pending.remove(session_id);
        self.conclude_session(Some(session_id), Some(reason.to_owned()));
    }
}

/// 造一条拒绝响应。
pub(super) fn rejection(session_id: String, reason: &str) -> ControlMessage {
    ControlMessage::RemoteSessionResponse {
        session_id,
        accepted: false,
        reason: Some(reason.to_owned()),
    }
}

impl RemoteBridge for RemoteManager {
    fn attach(&self, sender: mpsc::Sender<ControlMessage>) {
        *self.lock_upstream() = Some(sender);
        self.update_ui(|s| s.connected = true);
        // 重连后若已具备能力，重新上报开关与显示器数。
        if self.ui_tx.borrow().capability {
            self.announce();
        }
    }

    fn handle_control_message(&self, msg: ControlMessage) -> bool {
        match msg {
            ControlMessage::RemoteCapability { params } => {
                self.on_capability(params);
                true
            }
            // 这三个变体是「客户端 → 服务端」方向的，正常不会下发；认领并忽略。
            ControlMessage::RemoteAnnounce { .. }
            | ControlMessage::RemotePeerListRequest
            | ControlMessage::RemoteConnectRequest { .. } => true,
            ControlMessage::RemotePeerList { peers } => {
                self.update_ui(move |s| s.peers = peers);
                true
            }
            ControlMessage::RemoteConnectGrant {
                session_id,
                token,
                target_client,
                target_platform,
                params,
            } => {
                self.start_controller(&session_id, token, target_client, &target_platform, params);
                true
            }
            ControlMessage::RemoteSessionIncoming {
                session_id,
                token,
                from_name,
                mode,
            } => {
                self.handle_incoming(session_id, token, from_name, mode);
                true
            }
            ControlMessage::RemoteSessionResponse {
                session_id,
                accepted,
                reason,
            } => {
                self.on_session_response(&session_id, accepted, reason);
                true
            }
            ControlMessage::RemoteSessionEnd { session_id, reason } => {
                self.on_remote_session_end(&session_id, &reason);
                true
            }
            _ => false,
        }
    }

    fn on_disconnected(&self) {
        *self.lock_upstream() = None;
        // 控制通道已断，服务端会把这侧的会话判死：任何挂起请求/授权/连接请求都不可能再走通。
        // 待确认的接入请求**只本地清掉、不发拒绝**（没有通道可发；即便发出去，服务端也已
        // 回收该会话，只会记一条「未知 session」），否则用户点「接受」会给一个永远起不来的
        // 会话登记 token 并回 accepted:true。
        {
            let mut inner = self.lock_inner();
            // 取消并清空**全部**会话（多开后每一条都要收掉），同时清掉各会话的残留输入。
            for slot in inner.sessions.drain(..) {
                slot.handle.cancel.cancel();
                if let Some(input) = slot.input.as_ref() {
                    input.clear();
                }
            }
            inner.focus = None;
            inner.pending_request = None;
            inner.pending_grants.clear();
            inner.early_accepts.clear();
            inner.pending_connects.clear();
        }
        self.update_ui(|s| {
            s.connected = false;
            s.active = None;
            s.sessions.clear();
            s.pending_approval = None;
            // 控制通道已断：会话级读数不再可信，清掉。
            s.clear_session_readings();
        });
    }
}
