//! 传输与统计泵：控制器命令下发、文件传输 hub、出站积压泵、传输/统计事件写入 UI 状态。

use super::RemoteManager;
use crate::audio::AudioPlaybackStats;
use crate::controller::ControllerCommand;
use crate::file::FileService;
use crate::screen::{InputEvent, QualityPreset};
use crate::stats::SessionStats;
use crate::transfer::{TransferCommand, TransferEvent, TransferHub};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::CancellationToken;
use tracing::debug;

impl RemoteManager {
    /// 投递一条输入事件到**焦点**控制器会话（无焦点会话时静默丢弃）。
    ///
    /// 走 [`InputBuffer`] 而不是命令通道：鼠标移动会合并（last-wins）、队列满时只挤掉最旧的
    /// 移动，**按键/鼠标键的按下与抬起永不丢弃**——抬起丢了会让远端永久卡键。
    pub fn send_input(&self, event: InputEvent) {
        if let Some(sid) = self.focused_session() {
            self.send_input_for(&sid, event);
        }
    }

    /// 投递一条输入事件到**指定**控制器会话（每会话独立 `InputBuffer`）。
    ///
    /// 会话不存在或不是控制端（没有输入缓冲）时静默丢弃。槽位在 `start_controller` 创建时
    /// 就已带输入缓冲，`Connecting` 期间的输入也会被缓冲，与旧行为一致。
    pub fn send_input_for(&self, session_id: &str, event: InputEvent) {
        let inner = self.lock_inner();
        if let Some(input) = inner
            .session(session_id)
            .and_then(|slot| slot.input.as_ref())
        {
            input.push(event);
        }
    }

    /// 请求被控端切换到某台显示器（作用于焦点会话）。
    pub fn select_display(&self, display: u32) {
        match self.focused_session() {
            Some(sid) => self.select_display_for(&sid, display),
            // 无焦点会话：保留旧行为——UI 上的选择先记下，下个会话仍能看到。
            None => self.update_ui(|s| s.selected_display = display),
        }
    }

    /// 请求**指定**会话的对端切换到某台显示器（更新该会话的 `selected_display` 读数并发命令）。
    pub fn select_display_for(&self, session_id: &str, display: u32) {
        self.apply_readings(session_id, |r| r.selected_display = display);
        self.send_command_for(session_id, ControllerCommand::SelectDisplay(display));
    }

    /// 下发画质档位（作用于焦点会话；由被控端生效）。`quality` 是全局偏好，始终更新。
    pub fn set_quality(&self, preset: QualityPreset) {
        self.update_ui(|s| s.quality = preset);
        if let Some(sid) = self.focused_session() {
            self.send_command_for(&sid, ControllerCommand::SetQuality(preset));
        }
    }

    /// 向**指定**会话下发画质档位（全局偏好 `quality` 仍更新，仅命令定向到该会话）。
    pub fn set_quality_for(&self, session_id: &str, preset: QualityPreset) {
        self.update_ui(|s| s.quality = preset);
        self.send_command_for(session_id, ControllerCommand::SetQuality(preset));
    }

    /// 下发帧率上限（30 / 60；作用于焦点会话，由被控端生效）。
    ///
    /// 无焦点会话时只更新 UI 偏好，不报错——与 [`Self::set_quality`] 一致：命令静默丢弃，
    /// 界面上的选择仍应保留到下一次会话。
    pub fn set_frame_rate(&self, fps: u8) {
        self.update_ui(|s| s.frame_rate = fps);
        if let Some(sid) = self.focused_session() {
            self.send_command_for(&sid, ControllerCommand::SetFrameRate(fps));
        }
    }

    /// 向**指定**会话下发帧率上限（全局偏好 `frame_rate` 仍更新）。
    pub fn set_frame_rate_for(&self, session_id: &str, fps: u8) {
        self.update_ui(|s| s.frame_rate = fps);
        self.send_command_for(session_id, ControllerCommand::SetFrameRate(fps));
    }

    /// 立即尝试一次会话内路径迁移（中继 → P2P 打洞；作用于焦点会话）。
    ///
    /// 供 UI 的「立即尝试 P2P」按钮使用。只在**焦点是控制器会话、会话仍在中继上、且本会话
    /// 构造了迁移运行时**时生效；其余情况静默无操作（见 [`ControllerCommand::MigrateNow`]）。
    pub fn trigger_migration(&self) {
        self.send_command(ControllerCommand::MigrateNow);
    }

    /// 向**指定**会话发送「立即尝试路径迁移」。
    pub fn trigger_migration_for(&self, session_id: &str) {
        self.send_command_for(session_id, ControllerCommand::MigrateNow);
    }

    /// 向**指定**会话发送「暂停/恢复视频解码」（纯进程内命令，不上线）。
    ///
    /// 控制端会话窗口关闭/隐藏时 UI 置 `paused = true`：该会话不再解码/合成画面；
    /// 重新打开窗口时置 `false`，控制器请求一张关键帧重建画面。不改全局偏好。
    pub fn set_video_paused_for(&self, session_id: &str, paused: bool) {
        self.send_command_for(session_id, ControllerCommand::SetVideoPaused(paused));
    }

    /// 把本机剪贴板文本发给被控端（焦点会话）。
    pub fn send_clipboard(&self, text: String) {
        self.send_command(ControllerCommand::Clipboard(text));
    }

    /// 把本机剪贴板文本发给**指定**会话的对端。
    pub fn send_clipboard_for(&self, session_id: &str, text: String) {
        self.send_command_for(session_id, ControllerCommand::Clipboard(text));
    }

    /// 请求被控端把它的剪贴板发过来（焦点会话；结果经 [`FrameSink::on_clipboard`] 回给 UI）。
    pub fn request_clipboard(&self) {
        self.send_command(ControllerCommand::ClipboardRequest);
    }

    /// 请求**指定**会话的对端把它的剪贴板发过来。
    pub fn request_clipboard_for(&self, session_id: &str) {
        self.send_command_for(session_id, ControllerCommand::ClipboardRequest);
    }

    /// 立刻探测一次延迟（作用于焦点会话；结果异步进该会话的 `latency_ms`，非阻塞）。
    ///
    /// 供 UI 的「测延迟」按钮与切到会话窗口时刷新读数用。会话循环**仅在当前无在途心跳样本时**
    /// 才真的发一次心跳；周期读数仍由 1s 的心跳给出（见 [`crate::session::HEARTBEAT_INTERVAL`]）。
    pub fn ping(&self) {
        self.send_command(ControllerCommand::Ping);
    }

    /// 立刻对**指定**会话探测一次延迟。
    pub fn ping_for(&self, session_id: &str) {
        self.send_command_for(session_id, ControllerCommand::Ping);
    }

    /// 列出被控端共享目录下的内容（焦点会话；结果进该会话的 `remote_entries` 读数）。
    pub fn list_remote_dir(&self, path: &str) {
        match self.focused_session() {
            Some(sid) => self.list_remote_dir_for(&sid, path),
            None => self.update_ui(|s| {
                path.clone_into(&mut s.remote_dir);
                s.remote_entries.clear();
            }),
        }
    }

    /// 列出**指定**会话对端的共享目录（更新该会话读数并发命令）。
    pub fn list_remote_dir_for(&self, session_id: &str, path: &str) {
        self.apply_readings(session_id, |r| {
            path.clone_into(&mut r.remote_dir);
            r.remote_entries.clear();
        });
        self.send_command_for(
            session_id,
            ControllerCommand::File(TransferCommand::List {
                path: path.to_owned(),
            }),
        );
    }

    /// 下载被控端的某个文件到本机 `download_dir`（焦点会话）。
    pub fn download_remote_file(&self, path: &str) {
        self.send_command(ControllerCommand::File(TransferCommand::Download {
            path: path.to_owned(),
        }));
    }

    /// 下载**指定**会话对端的某个文件到本机 `download_dir`。
    pub fn download_remote_file_for(&self, session_id: &str, path: &str) {
        self.send_command_for(
            session_id,
            ControllerCommand::File(TransferCommand::Download {
                path: path.to_owned(),
            }),
        );
    }

    /// 上传本机文件到被控端的共享目录（焦点会话）。
    pub fn upload_local_file(&self, local: PathBuf, remote: &str) {
        self.send_command(ControllerCommand::File(TransferCommand::Upload {
            local,
            remote: remote.to_owned(),
        }));
    }

    /// 上传本机文件到**指定**会话对端的共享目录。
    pub fn upload_local_file_for(&self, session_id: &str, local: PathBuf, remote: &str) {
        self.send_command_for(
            session_id,
            ControllerCommand::File(TransferCommand::Upload {
                local,
                remote: remote.to_owned(),
            }),
        );
    }

    /// 取消一次在途传输（焦点会话）。
    pub fn cancel_transfer(&self, id: u64) {
        self.send_command(ControllerCommand::File(TransferCommand::Cancel { id }));
    }

    /// 取消**指定**会话里的一次在途传输。
    pub fn cancel_transfer_for(&self, session_id: &str, id: u64) {
        self.send_command_for(
            session_id,
            ControllerCommand::File(TransferCommand::Cancel { id }),
        );
    }

    /// 请求被控端锁定屏幕（焦点会话；被控端只在完全控制模式下执行）。
    pub fn lock_screen(&self) {
        self.send_command(ControllerCommand::LockScreen);
    }

    /// 请求**指定**会话的被控端锁定屏幕。
    pub fn lock_screen_for(&self, session_id: &str) {
        self.send_command_for(session_id, ControllerCommand::LockScreen);
    }

    /// 请求被控端启停音频采集（焦点会话；控制器动作）。
    ///
    /// `false` 同时是控制端的「静音」：停止采集能省下 ~100 kbps，也少一份隐私暴露。
    /// 该开关**同时**写偏好原子位——本次会话立即生效，下一次会话也沿用。
    pub fn set_audio_enabled(&self, enabled: bool) {
        self.audio_enabled_pref.store(enabled, Ordering::Relaxed);
        self.send_command(ControllerCommand::SetAudioEnabled { enabled });
    }

    /// 只向**指定**会话发 `SetAudioEnabled`；全局偏好原子位 `audio_enabled_pref` 仍更新
    /// （新会话开始时沿用该偏好）。
    pub fn set_audio_enabled_for(&self, session_id: &str, enabled: bool) {
        self.audio_enabled_pref.store(enabled, Ordering::Relaxed);
        self.send_command_for(session_id, ControllerCommand::SetAudioEnabled { enabled });
    }

    /// 设置被控端「允许转发声音」的**本会话**开关（不落盘）。
    ///
    /// 置 false 后音频任务会在 20 ms 内停下并上报「本机已停止转发声音」；用户重新允许后
    /// 需要控制端再发一次 `SetAudioEnabled{true}`。
    pub fn set_audio_allowed(&self, allowed: bool) {
        self.cfg.audio_allowed.store(allowed, Ordering::Relaxed);
    }

    /// 设置控制端**本地播放音量**（百分比，0–200）。不上线。
    pub fn set_audio_volume(&self, percent: u32) {
        if let Some(sink) = self.cfg.audio_sink.as_ref() {
            sink.set_volume(percent);
        }
    }

    /// 取控制端播放读数（无播放能力时为 `None`）。
    #[must_use]
    pub fn audio_playback_stats(&self) -> Option<AudioPlaybackStats> {
        self.cfg.audio_sink.as_ref().map(|sink| sink.snapshot())
    }

    /// 造一个传输状态机并把事件泵到 UI 状态（事件按 `session_id` 落入对应会话槽位）。
    pub(super) fn build_transfer_hub(
        self: &Arc<Self>,
        service: Option<Arc<FileService>>,
        local_root: PathBuf,
        cancel: CancellationToken,
        session_id: &str,
    ) -> TransferHub {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let hub = TransferHub::new(service, local_root, event_tx);
        if let Some(me) = self.self_weak.upgrade() {
            let sid = session_id.to_owned();
            tokio::spawn(async move {
                pump_transfer_events(me, event_rx, cancel, sid).await;
            });
        }
        hub
    }
}

/// 常驻出站泵：把 [`RemoteManager::out_backlog`] 里的积压消息**保序**转发到**当前**控制通道发送端。
///
/// # 性质
///
/// - **不丢（拥塞时）**：通道满时在 `Sender::send().await` 上等待，直到下游（客户端的控制通道
///   写循环）腾出位置。只有「未 attach / 已断开」（取不到发送端）或「发送端已关闭」才丢弃，
///   与旧 `try_send` 语义一致。这就是关键生命周期消息（`accepted:true`、`RemoteSessionEnd`…）
///   不再因瞬时拥塞消失的原因。
/// - **保序**：入队与「取件 + 置 `out_inflight`」在同一把积压锁内完成，泵单任务串行转发；
///   排空期间 `out_inflight` 恒为 `true`，[`RemoteManager::send`] 因而不会插入同步快路径。
/// - **不空转**：无积压时挂在 `notify.notified()` 上；被唤醒才排空。控制通道断开时同理（不忙等），
///   等下一次 `attach` 换上新的发送端后继续转发。这里选择「断开不退出」，好处是不必在
///   attach/disconnect 之间反复重建任务；代价是断开期间的消息会被丢弃（那时也确实发不出去）。
/// - **不拖住管理器**：每轮只在锁内取件，转发时 `drop(mgr)` 后才 `await`，不跨 await 持有 `Arc`。
pub(super) async fn pump_outbound(mgr: Weak<RemoteManager>, notify: Arc<Notify>) {
    loop {
        // 无积压时在此挂起（不空转）；管理器释放后弱指针升级失败即退出。
        notify.notified().await;
        loop {
            let Some(mgr) = mgr.upgrade() else {
                return;
            };
            // 锁内「取件 + 标记在途」：与 `send` 的快路径判断互斥，保证任何两条消息不乱序。
            let next = {
                let mut backlog = mgr.lock_backlog();
                let item = backlog.pop_front();
                if item.is_some() {
                    mgr.out_inflight.store(true, Ordering::Release);
                }
                item
            };
            let Some(msg) = next else {
                // 排空：清除在途标记后再退出内层循环。因取件与本判断同锁，不会有消息被漏掉。
                mgr.out_inflight.store(false, Ordering::Release);
                break;
            };
            // 取当前发送端的克隆后释放 `Arc`，别跨 await 持有它（否则会拖住管理器的释放）。
            let tx = mgr.lock_upstream().clone();
            drop(mgr);
            if let Some(tx) = tx {
                // 阻塞点：通道满时在此等待；绝不因拥塞丢。
                if tx.send(msg).await.is_err() {
                    debug!("控制通道已关闭，丢弃远程消息");
                }
            } else {
                debug!("控制通道尚未就绪或已断开，丢弃远程消息");
            }
        }
    }
}

/// 把传输事件泵进对应会话槽位，直到会话结束（hub 被 drop，通道关闭）或管理器释放。
///
/// 绑定 `session_id`：旧会话的迟到事件只会落到旧会话的槽位（已不存在则丢弃），不会写进新会话。
async fn pump_transfer_events(
    mgr: Arc<RemoteManager>,
    mut rx: mpsc::UnboundedReceiver<TransferEvent>,
    cancel: CancellationToken,
    session_id: String,
) {
    loop {
        let event = tokio::select! {
            () = cancel.cancelled() => break,
            event = rx.recv() => match event {
                Some(event) => event,
                // hub 已随会话结束被 drop。
                None => break,
            },
        };
        apply_transfer_event(&mgr, &session_id, event);
    }
}

/// 把一条传输事件写进**指定会话**的读数（焦点会话会同步投影到 `ui_tx`）。
fn apply_transfer_event(mgr: &RemoteManager, session_id: &str, event: TransferEvent) {
    mgr.apply_readings(session_id, move |r| match event {
        TransferEvent::Listed { path, entries } => {
            r.remote_dir = path;
            r.remote_entries = entries;
        }
        TransferEvent::Started(progress) => {
            r.transfers.retain(|t| t.id != progress.id);
            r.transfers.push(progress);
            r.transfer_note = None;
        }
        TransferEvent::Progress { id, done, total } => {
            if let Some(t) = r.transfers.iter_mut().find(|t| t.id == id) {
                t.done = done;
                t.total = total;
            }
        }
        TransferEvent::Finished { id, path } => {
            r.transfers.retain(|t| t.id != id);
            r.transfer_note = Some(format!("已完成：{path}"));
        }
        TransferEvent::Failed { id, reason } => {
            r.transfers.retain(|t| t.id != id);
            r.transfer_note = Some(format!("失败：{reason}"));
        }
    });
}

/// 把会话统计事件泵进对应会话槽位，直到会话结束（reporter 被 drop，通道关闭）或管理器释放。
///
/// 绑定 `session_id`：旧会话的迟到事件只会落到旧会话的槽位（已不存在则丢弃），不会写进新会话。
pub(super) async fn pump_session_stats(
    mgr: Arc<RemoteManager>,
    mut rx: mpsc::UnboundedReceiver<SessionStats>,
    cancel: CancellationToken,
    session_id: String,
) {
    loop {
        let event = tokio::select! {
            () = cancel.cancelled() => break,
            event = rx.recv() => match event {
                Some(event) => event,
                // reporter 已随会话结束被 drop。
                None => break,
            },
        };
        apply_session_stats(&mgr, &session_id, event);
    }
}

/// 把一条统计事件写进**指定会话**的读数（焦点会话会同步投影到 `ui_tx`，非焦点只更新摘要）。
#[expect(
    clippy::too_many_lines,
    reason = "一条事件一个分支的扁平 match；拆开只会让新增字段时漏改"
)]
pub(super) fn apply_session_stats(mgr: &RemoteManager, session_id: &str, event: SessionStats) {
    match event {
        SessionStats::Rtt(rtt) => {
            // 毫秒足够 UI 展示；超长 RTT（> ~49 天）不可信，钳到 u32 上限即可，不 panic。
            let sample = u32::try_from(rtt.as_millis()).unwrap_or(u32::MAX);
            mgr.apply_readings(session_id, move |r| {
                // EMA 平滑：`new = (old * 3 + sample) / 4`，无旧值时直接用样本。用 u64 中间量
                // 避免 `old * 3` 溢出 u32；结果恒 <= 二者最大值，`try_from` 必成功。
                r.latency_ms = Some(match r.latency_ms {
                    Some(old) => u32::try_from((u64::from(old) * 3 + u64::from(sample)) / 4)
                        .unwrap_or(u32::MAX),
                    None => sample,
                });
            });
        }
        SessionStats::Encode {
            encode_ms,
            capture_us,
            fps,
            bitrate_kbps,
            skipped,
            keyframes,
            idr_kbps,
            idr_bytes,
            p_kbps,
            changed_permille,
        } => {
            // 被控端编码侧读数：直接写入，不做平滑（数值本身已是 1s 窗口的平均）。
            mgr.apply_readings(session_id, move |r| {
                r.encode_ms = Some(encode_ms);
                r.encode_capture_us = Some(capture_us);
                r.encode_skipped = Some(skipped);
                r.encode_fps = Some(fps);
                r.encode_kbps = Some(bitrate_kbps);
                r.encode_keyframes = Some(keyframes);
                r.encode_idr_kbps = Some(idr_kbps);
                r.encode_idr_bytes = Some(idr_bytes);
                r.encode_p_kbps = Some(p_kbps);
                r.encode_changed_permille = Some(changed_permille);
            });
        }
        SessionStats::KeyframeRequest { reason } => {
            // 按原因累计。UI 跨轮询求差得到每秒速率（见 `RemoteView::poll_keyframe_rate`）。
            let index = reason.index();
            mgr.apply_readings(session_id, move |r| {
                if let Some(slot) = r.keyframe_requests.get_mut(index) {
                    *slot = slot.saturating_add(1);
                }
            });
        }
        SessionStats::Decode {
            decode_ms,
            recv_kbps,
            frames,
            packets,
            dropped,
            patches,
            e2e_ms,
            backlog,
            jitter_ms,
            clock_offset_us,
        } => {
            mgr.apply_readings(session_id, move |r| {
                r.decode_ms = Some(decode_ms);
                r.recv_kbps = Some(recv_kbps);
                r.decode_frames = Some(frames);
                r.decode_packets = Some(packets);
                r.decode_dropped = Some(dropped);
                r.decode_patches = Some(patches);
                r.e2e_ms = Some(e2e_ms);
                r.decode_backlog = Some(backlog);
                r.jitter_ms = Some(jitter_ms);
                // `UNKNOWN_OFFSET` 是「尚未估计」的哨兵：UI 要显示「—」，不能拿去算延迟。
                r.clock_offset_us =
                    (clock_offset_us != crate::clock::UNKNOWN_OFFSET).then_some(clock_offset_us);
            });
        }
        SessionStats::Codec { codec } => {
            mgr.apply_readings(session_id, move |r| r.codec = Some(codec));
        }
        SessionStats::EncodeDims { width, height } => {
            mgr.apply_readings(session_id, move |r| r.encode_dims = Some((width, height)));
        }
        SessionStats::DecoderInfo {
            backend,
            adapter,
            hardware,
        } => {
            mgr.apply_readings(session_id, move |r| {
                r.decode_backend = Some(backend);
                r.decode_adapter = if adapter.is_empty() {
                    None
                } else {
                    Some(adapter)
                };
                r.decode_hardware = Some(hardware);
            });
        }
        SessionStats::Host(host) => {
            // 整机遥测：直接覆盖（字段本身是 1s 窗口读数）。`Box` 在这里解引用。
            mgr.apply_readings(session_id, move |r| r.host = Some(*host));
        }
        SessionStats::Transport(stats) => {
            mgr.apply_readings(session_id, move |r| r.transport_stats = Some(stats));
        }
        SessionStats::Audio(state) => {
            mgr.apply_readings(session_id, move |r| {
                r.audio_available = state.available;
                r.audio_enabled = state.enabled;
                r.audio_reason.clone_from(&state.reason);
            });
        }
        SessionStats::AudioPlayback(stats) => {
            mgr.apply_readings(session_id, move |r| {
                r.audio_received = stats.received;
                r.audio_dropped = stats.dropped;
                r.audio_underruns = stats.underruns;
                r.audio_buffer_ms = stats.buffer_ms;
            });
        }
        SessionStats::TransportPath {
            session_id: event_sid,
            path,
        } => {
            // **按会话守卫**：事件自带的 sid 必须与泵绑定的 sid 一致（迟到的旧事件不得把路径
            // 写进别的会话）；再按槽位落库（槽位不存在即丢弃）。
            if event_sid == session_id {
                mgr.apply_readings(session_id, move |r| r.transport = Some(path));
            }
        }
    }
}
