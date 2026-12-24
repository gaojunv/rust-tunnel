//! 多会话视图容器：每个控制端会话一份 [`RemoteView`]，并充当引擎的帧通道工厂。
//!
//! # 为什么需要这一层
//!
//! 远程控制多开后，引擎里可以同时存在多条会话（控制别人的 + 别人控制本机的），每条控制端
//! 会话都需要**自己的**画面槽、纹理、输入门控与独立窗口。旧实现只有一个全局 `RemoteView`，
//! 多条会话的帧会混进同一个槽里。这里按 `session_id` 维护 `session_id → 槽位（视图 + 会话句柄）`
//! 的映射：
//!
//! - **帧通道工厂**（[`Self::install_factory`]）：引擎在收到 `RemoteConnectGrant`、创建控制器
//!   会话槽位时按 `session_id` 调一次工厂，返回的 [`GuiFrameSink`] 固定给那条会话。工厂在
//!   **引擎线程**被调用，故这里只做短临界区的槽位创建与 `Arc` 克隆，绝不阻塞、也不在持锁时
//!   注册 viewport 或回调。
//! - **每帧同步**（[`Self::sync`]）：由 `GuiApp::update` 每帧调用一次，把 `RemoteUiState::sessions`
//!   与槽位表对齐——新会话建视图、消失的会话按「是否意外断线」决定进入自动重连还是回收、
//!   重连成功的新会话改绑回原槽位（复用同一个视图，窗口与重连目标都延续）。
//! - **切换入口**：工具条菜单、快捷键与主窗口会话条都经 [`Self::activate`] 把焦点与会话窗口
//!   一起切过去。
//!
//! 锁序约定：**持有某个视图的 `Mutex` 时绝不锁 [`SessionViews::inner`]**（反向只在创建槽位时
//! 短暂持有 inner、不同时持视图锁），避免两个入口交叉时自死锁。

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use rust_tunnel_common::protocol::RemoteMode;
use rust_tunnel_remote::{
    FrameSink, RemoteManager, RemoteUiState, SessionHandle, SessionRole, SessionSummary,
};

use crate::prefs::GuiPrefs;
use crate::ui::session_window::viewport_id_for;

use super::{GuiFrameSink, ReconnectStep, ReconnectTarget, RemoteView};

/// 未被任何会话认领的「连接意图」最多保留几条：服务端长期不授权时防止队列无限增长
/// （丢最旧的，它对应的请求早就该被拒或过期了）。
const MAX_PENDING_TARGETS: usize = 16;

/// 连接意图的保鲜期：服务端授权 TTL 与引擎建连超时都是几十秒量级，超过这个时长的意图
/// 早已失效（请求被拒 / 超时），不能再被之后恰好出现的新会话认领走。
const PENDING_TARGET_TTL: Duration = Duration::from_secs(90);

/// 多会话视图容器（放在 `Arc` 里共享给帧通道工厂、deferred viewport 回调与主窗口）。
pub struct SessionViews {
    /// 槽位表与偏好快照（临界区必须短：引擎线程的帧工厂也会短暂锁它）。
    inner: Mutex<SessionInner>,
}

/// [`SessionViews`] 的受保护状态。
struct SessionInner {
    /// 最新偏好快照：工厂在引擎线程为新会话建视图时只能从这里取（拿不到 `GuiApp::prefs`）。
    prefs: GuiPrefs,
    /// 本次运行的 wgpu 渲染目标格式（与 `RemoteView::from_prefs` 同一来源）。
    wgpu_target_format: Option<egui_wgpu::wgpu::TextureFormat>,
    /// 帧通道工厂是否已安装（幂等：每帧调用 `install_factory` 只生效一次）。
    factory_installed: bool,
    /// `session_id → 槽位`。
    slots: HashMap<String, SessionSlot>,
    /// 槽位登记顺序（`HashMap` 遍历无序，界面上的会话条/菜单要稳定顺序）。
    order: Vec<String>,
    /// 引擎当前焦点会话 ID（偏好同步时优先读它的视图镜像）。
    focused: Option<String>,
    /// 上一次做过「声音收敛」的焦点控制器会话 ID。
    ///
    /// 与 `focused` 分开：它只看**控制器**焦点（被控会话成为焦点时不静音控制端会话，避免
    /// 别人正在连本机时反而把本机控制他人的声音掐掉）。值变化的那一帧才重发音频开关。
    audio_focus: Option<String>,
    /// 用户已发起、但会话尚未出现的连接意图（FIFO，按目标客户端名认领；带登记时刻用于过期）。
    pending_targets: VecDeque<(ReconnectTarget, Instant)>,
}

/// 单个会话的槽位：视图 + 会话句柄 + 用于重连认领的元数据。
struct SessionSlot {
    /// 该会话的 GUI 侧视图（独立窗口持有它的 `Arc`）。
    view: Arc<Mutex<RemoteView>>,
    /// 绑定到该会话的句柄（重连改绑新会话时整体替换）。
    handle: SessionHandle,
    /// 控制端会话的目标客户端名：重连成功时新会话按它认领回旧槽位。
    peer_client: String,
    /// 是否处于断线自动重连等待中（此时该会话已不在引擎的 `sessions` 列表里）。
    reconnecting: bool,
    /// 该槽位是否已在 [`SessionViews::sync`] 里认领过来源（消费过连接意图 / 与重连槽位合并）。
    /// 帧工厂预建的槽位为 `false`，由紧随其后的第一次 sync 认领；认领只做一次。
    claimed: bool,
    /// 最近一次已下发给会话的「视频暂停」状态（与视图的 `window_open` 取反）。
    ///
    /// 只在它与当前 `!window_open` 不一致时才发 [`SessionHandle::set_video_paused`]：
    /// 窗口关闭/隐藏时暂停该会话的解码与合成，重开时恢复（控制器请求关键帧重建画面）。
    video_paused: bool,
}

/// 取互斥锁（中毒时取回内部值：单条视图/槽位表的锁中毒不该拖垮整个 UI）。
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl SessionInner {
    /// 按目标客户端名取走最早一条连接意图（FIFO，与引擎 `pending_connects` 的匹配口径一致）。
    ///
    /// 先丢弃过期意图：请求被拒 / 授权超时后残留的旧意图不能在之后某个新会话出现时被认领走。
    fn take_pending_target(&mut self, client_name: &str, now: Instant) -> Option<ReconnectTarget> {
        while self
            .pending_targets
            .front()
            .is_some_and(|(_, at)| now.saturating_duration_since(*at) > PENDING_TARGET_TTL)
        {
            self.pending_targets.pop_front();
        }
        let idx = self
            .pending_targets
            .iter()
            .position(|(target, _)| target.client_name == client_name)?;
        self.pending_targets.remove(idx).map(|(target, _)| target)
    }

    /// 移除槽位（同时清掉顺序表里的登记）。
    fn remove_slot(&mut self, session_id: &str) -> Option<SessionSlot> {
        self.order.retain(|id| id != session_id);
        self.slots.remove(session_id)
    }

    /// 插入槽位并登记顺序（已存在则覆盖，顺序不重复追加）。
    fn insert_slot(&mut self, session_id: &str, slot: SessionSlot) {
        self.slots.insert(session_id.to_owned(), slot);
        if !self.order.iter().any(|id| id == session_id) {
            self.order.push(session_id.to_owned());
        }
    }
}

/// 确保 `session_id` 有槽位并返回其视图（不存在则按当前偏好快照新建，默认开窗）。
///
/// 帧工厂与每帧同步共用这一处：工厂在引擎线程先见到新会话时会先建视图，随后的 UI 同步
/// 走同一逻辑只会命中已存在的槽位，不会重复建。
fn ensure_slot_locked(
    inner: &mut SessionInner,
    manager: &Arc<RemoteManager>,
    session_id: &str,
) -> Arc<Mutex<RemoteView>> {
    if let Some(slot) = inner.slots.get(session_id) {
        return Arc::clone(&slot.view);
    }
    let mut view = RemoteView::from_prefs(&inner.prefs, inner.wgpu_target_format);
    // 新会话默认开独立窗口；「隐藏窗口」只把它置 false，槽位与视图保留供召回。
    view.set_window_open(true);
    let view = Arc::new(Mutex::new(view));
    let handle = manager.session_handle(session_id);
    inner.insert_slot(
        session_id,
        SessionSlot {
            view: Arc::clone(&view),
            handle,
            peer_client: String::new(),
            reconnecting: false,
            claimed: false,
            video_paused: false,
        },
    );
    view
}

/// 会话帧通道要唤醒的 viewport：与 [`crate::ui::session_window::show`] 注册时完全一致的规则。
///
/// `embed_viewports()`（后端不能开原生多窗口）时画面嵌在根窗口，只能退回 `ROOT`。
fn viewport_for(ctx: &egui::Context, session_id: &str) -> egui::ViewportId {
    if ctx.embed_viewports() {
        egui::ViewportId::ROOT
    } else {
        viewport_id_for(session_id)
    }
}

/// 给某个会话的独立窗口发 viewport 命令；嵌入模式下不碰 `ROOT`（那是主窗口自己）。
fn send_session_cmd(ctx: &egui::Context, session_id: &str, cmd: egui::ViewportCommand) {
    let vp = viewport_for(ctx, session_id);
    if vp == egui::ViewportId::ROOT {
        return;
    }
    ctx.send_viewport_cmd_to(vp, cmd);
}

impl SessionViews {
    /// 构造容器；`wgpu_target_format` 来自 `eframe` 的渲染状态（`None` = Glow / CPU 回退）。
    #[must_use]
    pub fn new(
        prefs: GuiPrefs,
        wgpu_target_format: Option<egui_wgpu::wgpu::TextureFormat>,
    ) -> Self {
        Self {
            inner: Mutex::new(SessionInner {
                prefs,
                wgpu_target_format,
                factory_installed: false,
                slots: HashMap::new(),
                order: Vec::new(),
                focused: None,
                audio_focus: None,
                pending_targets: VecDeque::new(),
            }),
        }
    }

    /// 更新偏好快照（`GuiApp` 在偏好变化后调用，供之后新建的会话视图使用）。
    pub fn update_prefs(&self, prefs: &GuiPrefs) {
        lock(&self.inner).prefs = prefs.clone();
    }

    /// 记下一次用户主动发起的连接（目标 + 模式）。
    ///
    /// 会话要等服务端签发授权、引擎建好槽位后才出现；届时 [`Self::sync`] 按目标客户端名
    /// 认领这条意图，把重连目标写进新会话的视图，断线后才知道该重连谁。
    pub fn note_connect_intent(&self, client_name: &str, mode: RemoteMode) {
        let mut inner = lock(&self.inner);
        if inner.pending_targets.len() >= MAX_PENDING_TARGETS {
            inner.pending_targets.pop_front();
        }
        inner.pending_targets.push_back((
            ReconnectTarget {
                client_name: client_name.to_owned(),
                mode,
            },
            Instant::now(),
        ));
    }

    /// 取某个会话的视图（不存在时 `None`）。
    #[must_use]
    pub fn slot_view(&self, session_id: &str) -> Option<Arc<Mutex<RemoteView>>> {
        lock(&self.inner)
            .slots
            .get(session_id)
            .map(|slot| Arc::clone(&slot.view))
    }

    /// 取某个会话的视图与会话句柄（独立窗口渲染入口用）。
    #[must_use]
    pub fn slot(&self, session_id: &str) -> Option<(Arc<Mutex<RemoteView>>, SessionHandle)> {
        lock(&self.inner)
            .slots
            .get(session_id)
            .map(|slot| (Arc::clone(&slot.view), slot.handle.clone()))
    }

    /// 按「焦点会话优先」的顺序克隆全部槽位视图（`GuiApp::sync_display_prefs` 用）。
    #[must_use]
    pub fn ordered_views(&self) -> Vec<Arc<Mutex<RemoteView>>> {
        let inner = lock(&self.inner);
        let mut views = Vec::with_capacity(inner.slots.len());
        if let Some(focus) = inner.focused.as_deref() {
            if let Some(slot) = inner.slots.get(focus) {
                views.push(Arc::clone(&slot.view));
            }
        }
        for session_id in &inner.order {
            if inner.focused.as_deref() == Some(session_id.as_str()) {
                continue;
            }
            if let Some(slot) = inner.slots.get(session_id) {
                views.push(Arc::clone(&slot.view));
            }
        }
        views
    }

    /// 正在断线重连等待中的槽位视图（「远程」页的重连提示条用）。
    #[must_use]
    pub fn reconnecting_views(&self) -> Vec<Arc<Mutex<RemoteView>>> {
        let inner = lock(&self.inner);
        inner
            .order
            .iter()
            .filter_map(|session_id| inner.slots.get(session_id))
            .filter(|slot| slot.reconnecting)
            .map(|slot| Arc::clone(&slot.view))
            .collect()
    }

    /// 安装按会话生成帧通道的工厂（幂等；需 egui 上下文与已就绪的管理器）。
    ///
    /// 工厂闭包在**引擎线程**被调用（收到 `RemoteConnectGrant`、创建控制器槽位时），故：
    /// - 只做短临界区的槽位创建（缺视图时按最新偏好快照新建）与 `Arc` 克隆；
    /// - 不在持锁时构造/注册任何会回调 UI 的东西（`viewport` 只是按 `session_id` 哈希出的 ID）。
    pub fn install_factory(self: &Arc<Self>, ctx: &egui::Context, manager: &Arc<RemoteManager>) {
        {
            let mut inner = lock(&self.inner);
            if inner.factory_installed {
                return;
            }
            inner.factory_installed = true;
        }
        let sessions = Arc::clone(self);
        let ctx = ctx.clone();
        // 闭包被管理器持有到进程结束、管理器也被 AppState 持有到退出：强引用不会造成可观察的
        // 泄漏，比 Weak 升级失败时再兜底一个无主 sink 简单得多。
        let manager_ref = Arc::clone(manager);
        manager.install_frame_sink_factory(Arc::new(move |session_id: &str| {
            let view = {
                let mut inner = lock(&sessions.inner);
                ensure_slot_locked(&mut inner, &manager_ref, session_id)
            };
            // 锁内只克隆两个共享句柄；唤醒闸门与视图的 `window_open` 同源（关窗后不再唤醒已
            // 销毁的视口，见 `GuiFrameSink::wakeup`）。
            let (shared, wakeup) = {
                let guard = lock(&view);
                (guard.shared_frames(), guard.window_visible_flag())
            };
            Arc::new(GuiFrameSink {
                shared,
                ctx: ctx.clone(),
                viewport: viewport_for(&ctx, session_id),
                wakeup,
            }) as Arc<dyn FrameSink>
        }));
    }

    /// 每帧把槽位表与引擎会话列表对齐（由 `GuiApp::update` 调用一次）。
    ///
    /// 返回本轮「自动重连已放弃」的提示文案列表（调用方据此发系统通知；次数用尽只会出现
    /// 一次，因为状态机随后回到 `Idle`、槽位也在同帧回收）。
    #[expect(
        clippy::too_many_lines,
        reason = "四段（新会话认领 / 活动槽位收敛 / 重连推进 / 消失会话收尾）按时间顺序展开；拆成子函数只会把槽位表与视图锁反复传递"
    )]
    pub fn sync(
        &self,
        manager: &Arc<RemoteManager>,
        state: &RemoteUiState,
        auto_reconnect: bool,
        now: Instant,
    ) -> Vec<String> {
        let mut alerts: Vec<String> = Vec::new();

        // 记录焦点会话（偏好同步优先读它的视图镜像）。
        {
            let mut inner = lock(&self.inner);
            inner.focused = state
                .sessions
                .iter()
                .find(|summary| summary.focused)
                .map(|summary| summary.session_id.clone());
        }

        // 声音只跟焦点控制器会话走：所有控制端会话共用引擎里同一个 `AudioSink`，多开时若
        // 非焦点会话也请求转发，两路音频会在播放器里混成一团。焦点变化的那一帧把其它控制器
        // 会话静音，并按焦点视图自己的「声音」开关（工具条镜像）恢复/保持它——被控会话成为
        // 焦点时不动控制端会话（那是别人连本机，不该掐掉本机正在听的声音）。
        let controller_focus = state
            .active
            .as_ref()
            .filter(|active| active.role == SessionRole::Controller)
            .map(|active| active.session_id.clone());
        let focus_changed = {
            let mut inner = lock(&self.inner);
            let changed = inner.audio_focus != controller_focus;
            inner.audio_focus.clone_from(&controller_focus);
            changed
        };
        if focus_changed {
            if let Some(session_id) = controller_focus.as_deref() {
                // 先静音其它会话（`set_audio_enabled_for` 会顺带写全局偏好位），最后再按焦点
                // 会话的意图写回，保证全局偏好最终等于焦点会话的工具条开关。
                for summary in &state.sessions {
                    if summary.role == SessionRole::Controller && summary.session_id != session_id {
                        manager
                            .session_handle(&summary.session_id)
                            .set_audio_enabled(false);
                    }
                }
                let enabled = self
                    .slot_view(session_id)
                    .is_none_or(|view| lock(&view).audio_enabled);
                manager
                    .session_handle(session_id)
                    .set_audio_enabled(enabled);
            }
        }

        // ── A. 控制器会话：认领槽位（消费连接意图 / 与等待重连的旧槽位合并或改绑） ───────
        // 帧通道工厂可能在引擎线程先为新会话建好槽位（`claimed = false`）；演示 / 测试不经过
        // 工厂，槽位在这里现建。两种情况都要把「来源」认领清楚，且每个槽位只认领一次——
        // 否则一个连接意图会被已在运行的旧会话反复消费，覆盖它自己的重连目标。
        let controllers: Vec<SessionSummary> = state
            .sessions
            .iter()
            .filter(|summary| summary.role == SessionRole::Controller)
            .cloned()
            .collect();
        for summary in controllers {
            // 被回收的重连槽位视图（需要从它继承重连目标时在锁外读取）。
            let mut retired_reconnect_view: Option<Arc<Mutex<RemoteView>>> = None;
            let mut target_to_note: Option<ReconnectTarget> = None;
            let view_opt: Option<Arc<Mutex<RemoteView>>> = {
                let mut inner = lock(&self.inner);
                // 同目标客户端正在等待重连的旧槽位：新会话就是它等来的。
                let waiting_sid = inner.order.iter().find_map(|session_id| {
                    if session_id == &summary.session_id {
                        return None;
                    }
                    let slot = inner.slots.get(session_id)?;
                    (slot.reconnecting && slot.peer_client == summary.peer_client)
                        .then(|| session_id.clone())
                });
                if !inner.slots.contains_key(&summary.session_id) {
                    let mut rebound = false;
                    if let Some(old_sid) = &waiting_sid {
                        // 没有工厂预建槽位（演示 / 测试 / 未装工厂）：旧槽位直接改绑到新会话，
                        // 复用同一个视图（重连目标与窗口内设置都延续）。
                        if let Some(mut slot) = inner.remove_slot(old_sid) {
                            slot.handle = manager.session_handle(&summary.session_id);
                            slot.reconnecting = false;
                            slot.peer_client.clone_from(&summary.peer_client);
                            // 新会话重新认领一次：可能在重连期间用户又点了「连接」改模式。
                            slot.claimed = false;
                            inner.insert_slot(&summary.session_id, slot);
                            rebound = true;
                        }
                    }
                    if !rebound {
                        let _ = ensure_slot_locked(&mut inner, manager, &summary.session_id);
                    }
                } else if let Some(old_sid) = waiting_sid {
                    // 工厂已为新会话建好槽位：引擎的帧通道固定在**这个新视图**上，必须保留它
                    // （换用旧视图会收不到画面）。回收旧重连槽位，稍后把它的重连目标迁过来。
                    if let Some(old_slot) = inner.remove_slot(&old_sid) {
                        retired_reconnect_view = Some(old_slot.view);
                    }
                }
                let Some(slot) = inner.slots.get_mut(&summary.session_id) else {
                    continue;
                };
                slot.peer_client.clone_from(&summary.peer_client);
                let needs_claim = !slot.claimed;
                let intent = if needs_claim {
                    inner.take_pending_target(&summary.peer_client, Instant::now())
                } else {
                    None
                };
                if needs_claim {
                    // 引擎实际授权的模式（`summary.mode`）优先于意图里记的模式：例如对端最终
                    // 协商成仅观看，之后的自动重连也该按仅观看重试。
                    if intent.is_some() {
                        target_to_note = Some(ReconnectTarget {
                            client_name: summary.peer_client.clone(),
                            mode: summary.mode,
                        });
                    }
                    if let Some(slot) = inner.slots.get_mut(&summary.session_id) {
                        slot.claimed = true;
                    }
                }
                inner
                    .slots
                    .get(&summary.session_id)
                    .map(|slot| Arc::clone(&slot.view))
            };
            let Some(view) = view_opt else {
                continue;
            };
            // 锁外写重连目标：显式意图优先，其次继承被回收的旧重连槽位的目标（改绑路径的
            // 目标本就留在视图里，这里不必再写）。
            if target_to_note.is_none() {
                if let Some(old_view) = retired_reconnect_view {
                    let old = lock(&old_view);
                    target_to_note = old.reconnect.target();
                }
            }
            if let Some(target) = target_to_note {
                lock(&view).reconnect.note_connect(target);
            }
        }

        // ── B. 活动槽位：同步元数据，再逐槽位收敛（reconcile / 剪贴板 / 帧率） ──────────
        let live: Vec<(Arc<Mutex<RemoteView>>, SessionHandle)> = {
            let mut inner = lock(&self.inner);
            let mut live = Vec::new();
            for summary in &state.sessions {
                if summary.role != SessionRole::Controller {
                    continue;
                }
                if let Some(slot) = inner.slots.get_mut(&summary.session_id) {
                    slot.peer_client.clone_from(&summary.peer_client);
                    live.push((Arc::clone(&slot.view), slot.handle.clone()));
                }
            }
            live
        };
        for (view, handle) in live {
            // 每个槽位只看**自己那场**会话的快照（`snapshot_for`：会话已删时会回退全局快照，
            // 由 `reconcile` 的 `session_id` 过滤兜底，不会拿别人的会话推进本视图）。
            let snap = handle.snapshot();
            let mut guard = lock(&view);
            let active_controller = snap.active.as_ref().is_some_and(|active| {
                active.role == SessionRole::Controller && active.session_id == handle.id()
            });
            guard.reconcile(&handle, &snap);
            guard.poll_clipboard(&handle, active_controller, now);
            guard.poll_fps(now);
            // 窗口关闭/隐藏（`window_open == false`）时暂停该会话的视频解码与合成：
            // 关闭的窗口不再需要画面，继续解码/合成只是白耗 CPU/GPU。重开时恢复并由
            // 控制器请求关键帧整帧重建。只在状态变化的那一帧发一次命令。
            let want_paused = !guard.window_open;
            // 锁序约定：先放掉视图锁再锁槽位表（见模块文档）。
            drop(guard);
            let changed = {
                let mut inner = lock(&self.inner);
                inner.slots.get_mut(handle.id()).is_some_and(|slot| {
                    if slot.video_paused == want_paused {
                        false
                    } else {
                        slot.video_paused = want_paused;
                        true
                    }
                })
            };
            if changed {
                handle.set_video_paused(want_paused);
            }
        }

        // ── C. 重连中的槽位：推进退避状态机；放弃或用户点了「停止」后回收槽位 ──────────
        let reconnecting: Vec<(String, Arc<Mutex<RemoteView>>, SessionHandle)> = {
            let inner = lock(&self.inner);
            inner
                .order
                .iter()
                .filter_map(|session_id| {
                    let slot = inner.slots.get(session_id)?;
                    slot.reconnecting.then(|| {
                        (
                            session_id.clone(),
                            Arc::clone(&slot.view),
                            slot.handle.clone(),
                        )
                    })
                })
                .collect()
        };
        let mut finished: Vec<String> = Vec::new();
        for (session_id, view, handle) in reconnecting {
            let mut guard = lock(&view);
            let step = guard.poll_reconnect(&handle, now);
            if let ReconnectStep::Exhausted { .. } = &step {
                if let Some(note) = guard.reconnect_note.clone() {
                    alerts.push(note);
                }
            }
            // 次数用尽（Exhausted）或用户在重连提示条点了「停止」（`cancel`）后状态机不再
            // active：槽位已完成使命，回收。
            if !guard.reconnect.is_active() {
                finished.push(session_id);
            }
        }
        if !finished.is_empty() {
            let mut inner = lock(&self.inner);
            for session_id in finished {
                inner.remove_slot(&session_id);
            }
        }

        // ── D. 消失的会话：意外断线且会话由本端作为控制器跟踪 → 保留槽位进入重连；否则回收 ──
        let vanished: Vec<(String, Arc<Mutex<RemoteView>>, SessionHandle)> = {
            let inner = lock(&self.inner);
            inner
                .order
                .iter()
                .filter_map(|session_id| {
                    let slot = inner.slots.get(session_id)?;
                    if slot.reconnecting {
                        return None;
                    }
                    let still_alive = state.sessions.iter().any(|summary| {
                        summary.role == SessionRole::Controller
                            && summary.session_id == session_id.as_str()
                    });
                    if still_alive {
                        return None;
                    }
                    Some((
                        session_id.clone(),
                        Arc::clone(&slot.view),
                        slot.handle.clone(),
                    ))
                })
                .collect()
        };
        for (session_id, view, handle) in vanished {
            // `session_end` 是引擎的「最近一次会话结束」事件：只有结束的正是本槽位的会话、
            // 且不是主动结束（`deliberate == false`）才自动重连。多条会话同一帧结束时引擎
            // 只保留最后一条事件，这里如实只认它（另一个槽位按普通结束回收）。
            let engine_failed = auto_reconnect
                && state
                    .session_end
                    .as_ref()
                    .is_some_and(|(ended, end)| ended == &session_id && !end.deliberate);
            // `should_auto_reconnect` 还要求本视图确实跟踪过这场控制器会话（`last_session_id`）——
            // 必须在 `reconcile` 走进 `end_session` 清掉它之前判定。
            let start_reconnect = engine_failed
                && lock(&view).should_auto_reconnect(&session_id, false, auto_reconnect);
            let snap = handle.snapshot();
            let mut keep = false;
            {
                let mut guard = lock(&view);
                // 会话已从引擎消失：`reconcile` 认不出本会话 → `end_session`：补发输入抬起、
                // 复位画面状态并关窗（重连成功时新会话会再次 `begin_session` 重新开窗）。
                guard.reconcile(&handle, &snap);
                if start_reconnect && guard.reconnect.on_session_end(false, now) {
                    // 立刻推进一次，让本帧就有「正在重连…」文案可显示。
                    let _ = guard.poll_reconnect(&handle, now);
                    keep = true;
                }
            }
            if keep {
                if let Some(slot) = lock(&self.inner).slots.get_mut(&session_id) {
                    slot.reconnecting = true;
                }
            } else {
                lock(&self.inner).remove_slot(&session_id);
            }
        }

        alerts
    }

    /// 切到某个会话：设引擎焦点；控制器会话同时打开并前置它的独立窗口。
    ///
    /// 主窗口会话条、工具条切换菜单与快捷键共用这一入口，保证三处行为一致。被控会话没有
    /// 独立窗口，只切焦点（顶部的被控横幅随之可见）。
    pub fn activate(
        &self,
        ctx: &egui::Context,
        manager: &Arc<RemoteManager>,
        session_id: &str,
        role: SessionRole,
    ) {
        if !manager.focus_session(session_id) {
            return;
        }
        if role == SessionRole::Controller {
            if let Some(view) = self.slot_view(session_id) {
                lock(&view).set_window_open(true);
                send_session_cmd(ctx, session_id, egui::ViewportCommand::Visible(true));
                send_session_cmd(ctx, session_id, egui::ViewportCommand::Focus);
            }
        }
        ctx.request_repaint();
    }

    /// 「全部显示 / 全部隐藏」：遍历全部控制器会话的窗口（不发 abort，会话继续运行）。
    ///
    /// 隐藏前先让对应视图补发输入抬起（[`RemoteView::release_input`]）：父窗口随后停止注册
    /// 该 viewport，回调不再运行，没人替它收尾。嵌入模式下窗口不是原生窗口，只改
    /// `window_open`（`send_session_cmd` 对 `ROOT` 不发命令）。
    pub fn set_controller_windows_open(
        &self,
        ctx: &egui::Context,
        state: &RemoteUiState,
        open: bool,
    ) {
        for summary in &state.sessions {
            if summary.role != SessionRole::Controller {
                continue;
            }
            let Some((view, handle)) = self.slot(&summary.session_id) else {
                continue;
            };
            {
                let mut guard = lock(&view);
                if open {
                    guard.set_window_open(true);
                } else {
                    guard.release_input(&handle);
                    guard.set_window_open(false);
                }
            }
            if open {
                send_session_cmd(
                    ctx,
                    &summary.session_id,
                    egui::ViewportCommand::Visible(true),
                );
                send_session_cmd(ctx, &summary.session_id, egui::ViewportCommand::Focus);
            } else {
                send_session_cmd(
                    ctx,
                    &summary.session_id,
                    egui::ViewportCommand::Visible(false),
                );
            }
        }
        ctx.request_repaint();
    }
}

#[cfg(test)]
mod tests {
    //! 槽位生命周期单测：只覆盖纯状态机（建槽 / 认领连接意图 / 意外断线进重连 / 重连成功改绑 /
    //! 主动结束回收 / 次数用尽回收并告警）。不建真实连接——引擎不挂控制通道，状态用
    //! `preview_seed_ui` 合成；`SessionHandle::snapshot` 对合成会话会回退到这份全局快照。

    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    use rust_tunnel_remote::{
        ActiveSessionInfo, ApprovalPolicy, EncodeOptions, EstablishRequest, EstablishedStream,
        RemoteError, RemoteManagerConfig, RemoteResult, Role, SessionEnd, SessionState,
        TransportEstablisher, TransportPath,
    };

    use super::*;

    /// 演示用建立器：不发起任何网络连接。
    struct NeverEstablisher;

    #[async_trait::async_trait]
    impl TransportEstablisher for NeverEstablisher {
        async fn establish(
            &self,
            _request: EstablishRequest,
            _role: Role,
        ) -> RemoteResult<EstablishedStream> {
            Err(RemoteError::Unavailable("测试不建立传输".to_owned()))
        }
    }

    fn manager() -> Arc<RemoteManager> {
        let manager = RemoteManager::new(RemoteManagerConfig {
            server_host: "tunnel.example.com:3000".to_owned(),
            self_client_name: "home-pc".to_owned(),
            platform: "windows".to_owned(),
            displays: 1,
            enabled: true,
            establisher: Arc::new(NeverEstablisher),
            allow_native_resolution: false,
            encode: EncodeOptions::default(),
            share_dir: None,
            download_dir: std::env::temp_dir(),
            approval_policy: ApprovalPolicy::Confirm,
            h264_encoder_factory: None,
            h264_decoder_factory: None,
            h265_encoder_factory: None,
            h265_decoder_factory: None,
            controller_prefer_h265: false,
            controller_prefer_444: false,
            allow_444: false,
            audio_source: None,
            audio_sink: None,
            audio_enabled: false,
            audio_allowed: Arc::new(AtomicBool::new(false)),
            punch_migration: false,
        });
        manager.preview_seed_ui(|state| {
            state.connected = true;
            state.capability = true;
            state.enabled = true;
        });
        manager
    }

    fn summary(session_id: &str, peer_client: &str) -> SessionSummary {
        SessionSummary {
            session_id: session_id.to_owned(),
            role: SessionRole::Controller,
            peer_name: peer_client.to_uppercase(),
            peer_client: peer_client.to_owned(),
            peer_platform: "windows".to_owned(),
            mode: RemoteMode::Control,
            state: SessionState::Active,
            started_at_ms: 1,
            latency_ms: Some(12),
            transport: Some(TransportPath::Direct),
            focused: true,
        }
    }

    fn info(session_id: &str, peer_name: &str) -> ActiveSessionInfo {
        ActiveSessionInfo {
            session_id: session_id.to_owned(),
            role: SessionRole::Controller,
            peer_name: peer_name.to_owned(),
            peer_platform: "windows".to_owned(),
            mode: RemoteMode::Control,
            state: SessionState::Active,
            started_at_ms: 1,
        }
    }

    /// 写入一帧合成引擎状态：活动会话列表、焦点会话与（可选的）最近结束事件。
    fn seed(
        manager: &Arc<RemoteManager>,
        sessions: Vec<SessionSummary>,
        active: Option<ActiveSessionInfo>,
        end: Option<(&str, bool)>,
    ) {
        manager.preview_seed_ui(|state| {
            state.sessions = sessions;
            state.active = active;
            state.session_end = end.map(|(session_id, deliberate)| {
                (
                    session_id.to_owned(),
                    SessionEnd {
                        reason: "测试结束".to_owned(),
                        deliberate,
                    },
                )
            });
        });
    }

    #[test]
    fn slot_follows_controller_session_and_is_dropped_on_deliberate_end() {
        let manager = manager();
        let views = SessionViews::new(GuiPrefs::default(), None);
        let now = Instant::now();

        seed(
            &manager,
            vec![summary("s1", "home-nas")],
            Some(info("s1", "HOME-NAS")),
            None,
        );
        assert!(views
            .sync(&manager, &manager.snapshot(), true, now)
            .is_empty());
        let view = views.slot_view("s1").expect("新控制器会话应建槽位");
        {
            let guard = lock(&view);
            assert!(guard.window_open, "新会话应自动开窗");
            assert_eq!(guard.last_session_id.as_deref(), Some("s1"));
        }

        // 主动结束（deliberate = true）：不重连，槽位回收（窗口随之销毁）。
        seed(&manager, Vec::new(), None, Some(("s1", true)));
        assert!(views
            .sync(&manager, &manager.snapshot(), true, now)
            .is_empty());
        assert!(views.slot_view("s1").is_none(), "主动结束不应保留槽位");
        assert!(views.reconnecting_views().is_empty());
    }

    #[test]
    fn unexpected_end_without_connect_intent_is_not_reconnected() {
        let manager = manager();
        let views = SessionViews::new(GuiPrefs::default(), None);
        let now = Instant::now();
        // 没有经「连接」入口（没有记下重连目标）：即便断线也不该盲目重拨。
        seed(
            &manager,
            vec![summary("s1", "home-nas")],
            Some(info("s1", "HOME-NAS")),
            None,
        );
        views.sync(&manager, &manager.snapshot(), true, now);
        assert!(views.slot_view("s1").is_some());

        seed(&manager, Vec::new(), None, Some(("s1", false)));
        assert!(views
            .sync(&manager, &manager.snapshot(), true, now)
            .is_empty());
        assert!(
            views.slot_view("s1").is_none(),
            "没有重连目标的断线不应保留槽位"
        );
    }

    #[test]
    fn unexpected_end_reconnects_and_new_session_rebinds_same_view() {
        let manager = manager();
        let views = SessionViews::new(GuiPrefs::default(), None);
        let now = Instant::now();
        views.note_connect_intent("home-nas", RemoteMode::Control);
        seed(
            &manager,
            vec![summary("s1", "home-nas")],
            Some(info("s1", "HOME-NAS")),
            None,
        );
        views.sync(&manager, &manager.snapshot(), true, now);
        let original = views.slot_view("s1").expect("槽位");

        // 断线（deliberate = false）：保留槽位与同一个视图，进入重连并关窗。
        seed(&manager, Vec::new(), None, Some(("s1", false)));
        assert!(views
            .sync(&manager, &manager.snapshot(), true, now)
            .is_empty());
        let kept = views.slot_view("s1").expect("断线应保留重连槽位");
        assert!(Arc::ptr_eq(&original, &kept), "重连应复用同一视图");
        {
            let guard = lock(&kept);
            assert!(!guard.window_open, "会话结束应先收起窗口");
            assert!(guard.reconnect.is_active(), "应进入自动重连");
            assert!(
                guard
                    .reconnect_note
                    .as_deref()
                    .is_some_and(|note| note.contains("重连")),
                "应给出重连文案：{:?}",
                guard.reconnect_note
            );
        }
        assert_eq!(views.reconnecting_views().len(), 1);

        // 重连成功：同目标客户端的新会话（新 session_id）出现 → 改绑回原槽位、复用视图并重新开窗。
        seed(
            &manager,
            vec![summary("s2", "home-nas")],
            Some(info("s2", "HOME-NAS")),
            None,
        );
        let later = now + Duration::from_secs(30);
        assert!(views
            .sync(&manager, &manager.snapshot(), true, later)
            .is_empty());
        assert!(views.slot_view("s1").is_none(), "旧会话 ID 不应再占槽位");
        let rebound = views.slot_view("s2").expect("新会话应接管旧槽位");
        assert!(Arc::ptr_eq(&original, &rebound), "改绑必须复用同一视图");
        {
            let guard = lock(&rebound);
            assert!(guard.window_open, "重连成功应重新开窗");
            assert!(!guard.reconnect.is_active(), "会话恢复后重连应停止");
            assert_eq!(guard.last_session_id.as_deref(), Some("s2"));
        }
        assert!(views.reconnecting_views().is_empty());
    }

    #[test]
    fn factory_precreated_slot_merges_with_waiting_reconnect_and_claims_intent() {
        let manager = manager();
        let views = SessionViews::new(GuiPrefs::default(), None);
        let t0 = Instant::now();
        views.note_connect_intent("home-nas", RemoteMode::Control);
        seed(
            &manager,
            vec![summary("s1", "home-nas")],
            Some(info("s1", "HOME-NAS")),
            None,
        );
        views.sync(&manager, &manager.snapshot(), true, t0);
        assert!(views.slot_view("s1").is_some());

        // 断线进入重连（旧槽位保留，等待同目标的新会话）。
        seed(&manager, Vec::new(), None, Some(("s1", false)));
        views.sync(&manager, &manager.snapshot(), true, t0);
        assert_eq!(views.reconnecting_views().len(), 1);

        // 模拟引擎线程的帧工厂：重连成功的新会话 s2 先被工厂建好槽位（未认领），帧通道
        // 就绑在这个新视图的画面槽上。
        let factory_view = {
            let mut inner = lock(&views.inner);
            ensure_slot_locked(&mut inner, &manager, "s2")
        };
        // 重连期间用户又点了「连接」（仅观看）：认领时以实际授权模式（summary.mode）为准。
        views.note_connect_intent("home-nas", RemoteMode::ViewOnly);
        seed(
            &manager,
            vec![summary("s2", "home-nas")],
            Some(info("s2", "HOME-NAS")),
            None,
        );
        let later = t0 + Duration::from_secs(5);
        assert!(views
            .sync(&manager, &manager.snapshot(), true, later)
            .is_empty());
        assert!(
            views.slot_view("s1").is_none(),
            "旧重连槽位应被回收（不能残留无限重试）"
        );
        assert!(views.reconnecting_views().is_empty(), "重连状态应结束");
        let s2 = views.slot_view("s2").expect("新会话槽位");
        assert!(
            Arc::ptr_eq(&s2, &factory_view),
            "必须保留帧工厂绑定画面槽的那个视图"
        );
        {
            let guard = lock(&s2);
            assert!(guard.window_open, "重连成功应重新开窗");
            assert!(!guard.reconnect.is_active(), "会话恢复后重连应停止");
            assert_eq!(guard.last_session_id.as_deref(), Some("s2"));
            assert_eq!(
                guard.reconnect.target().map(|target| target.mode),
                Some(RemoteMode::Control),
                "重连目标模式应以实际授权为准"
            );
        }
        // 再断一次：目标已认领，应再次进入重连（不是一次性消费掉）。
        seed(&manager, Vec::new(), None, Some(("s2", false)));
        views.sync(
            &manager,
            &manager.snapshot(),
            true,
            later + Duration::from_secs(1),
        );
        assert_eq!(
            views.reconnecting_views().len(),
            1,
            "s2 断线后应凭已认领的目标再次重连"
        );
    }

    #[test]
    fn exhausted_reconnect_alerts_once_and_drops_slot() {
        let manager = manager();
        let views = SessionViews::new(GuiPrefs::default(), None);
        let t0 = Instant::now();
        views.note_connect_intent("home-nas", RemoteMode::Control);
        seed(
            &manager,
            vec![summary("s1", "home-nas")],
            Some(info("s1", "HOME-NAS")),
            None,
        );
        views.sync(&manager, &manager.snapshot(), true, t0);
        seed(&manager, Vec::new(), None, Some(("s1", false)));
        assert!(views
            .sync(&manager, &manager.snapshot(), true, t0)
            .is_empty());

        // 退避表 [2, 4, 8, 16, 30]：每次到点推进一次，共 5 次重试都无新会话。
        let mut alerts = Vec::new();
        let mut at = t0;
        for wait in [2_u64, 4, 8, 16, 30] {
            at += Duration::from_secs(wait);
            let new_alerts = views.sync(&manager, &manager.snapshot(), true, at);
            assert!(new_alerts.is_empty(), "重试途中不应告警：{new_alerts:?}");
            assert!(views.slot_view("s1").is_some(), "重试途中槽位应保留");
        }
        // 第 5 次重试之后再到点：次数用尽 → 告警一次并回收槽位。
        at += Duration::from_secs(1);
        alerts.extend(views.sync(&manager, &manager.snapshot(), true, at));
        assert_eq!(alerts.len(), 1, "放弃时应告警一次");
        assert!(
            alerts[0].contains("放弃"),
            "告警文案应说明已放弃：{}",
            alerts[0]
        );
        assert!(views.slot_view("s1").is_none(), "放弃后槽位应回收");
        // 下一帧不再重复告警。
        assert!(views
            .sync(
                &manager,
                &manager.snapshot(),
                true,
                at + Duration::from_secs(1)
            )
            .is_empty());
    }

    /// 窗口隐藏（`window_open = false`）暂停该会话视频；重开窗口恢复。只在状态变化时下发。
    #[test]
    fn hiding_window_pauses_video_and_reopening_resumes() {
        let manager = manager();
        let views = SessionViews::new(GuiPrefs::default(), None);
        let now = Instant::now();
        seed(
            &manager,
            vec![summary("s1", "home-nas")],
            Some(info("s1", "HOME-NAS")),
            None,
        );
        views.sync(&manager, &manager.snapshot(), true, now);
        let view = views.slot_view("s1").expect("槽位");
        {
            let inner = lock(&views.inner);
            assert!(
                !inner.slots["s1"].video_paused,
                "新会话默认开窗，不应处于视频暂停"
            );
        }

        // 用户关闭/隐藏会话窗口：同步后该会话进入视频暂停。
        lock(&view).set_window_open(false);
        views.sync(&manager, &manager.snapshot(), true, now);
        {
            let inner = lock(&views.inner);
            assert!(inner.slots["s1"].video_paused, "窗口隐藏后应暂停视频解码");
        }

        // 重新打开窗口：恢复视频（控制器会请求关键帧重建画面）。
        lock(&view).set_window_open(true);
        views.sync(&manager, &manager.snapshot(), true, now);
        {
            let inner = lock(&views.inner);
            assert!(!inner.slots["s1"].video_paused, "窗口重开后应恢复视频解码");
        }
    }
}
