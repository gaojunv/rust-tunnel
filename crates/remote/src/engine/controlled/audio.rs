use super::*;

/// 音频采集监督任务：把「控制端请求启停」翻译成阻塞采集线程的启停。
///
/// 采集是阻塞的（WASAPI 20 ms 一帧），只能跑在 `spawn_blocking` 里；监督任务自己只做
/// 状态机，不碰设备。返回的 `watch::Sender` 由主循环在收到
/// [`SessionMessage::SetAudioEnabled`] 时写入。
pub(super) fn spawn_audio_supervisor(
    source: Arc<dyn AudioSource>,
    ctrl: mpsc::Sender<SessionFrame>,
    audio: mpsc::Sender<SessionFrame>,
    allowed: Arc<AtomicBool>,
    stats: SessionStatsReporter,
    cancel: CancellationToken,
) -> watch::Sender<bool> {
    let (enabled_tx, enabled_rx) = watch::channel(false);
    tokio::spawn(audio_supervisor(
        source, ctrl, audio, allowed, stats, enabled_rx, cancel,
    ));
    enabled_tx
}

/// 监督循环：一次只允许一个阻塞采集任务；禁用时置停止位并等它退出。
pub(super) async fn audio_supervisor(
    source: Arc<dyn AudioSource>,
    ctrl: mpsc::Sender<SessionFrame>,
    audio: mpsc::Sender<SessionFrame>,
    allowed: Arc<AtomicBool>,
    stats: SessionStatsReporter,
    mut enabled: watch::Receiver<bool>,
    cancel: CancellationToken,
) {
    /// 已完成任务的回收间隔：采集任务自行退出（设备错误）时不阻塞下一次 enable。
    const REAP_INTERVAL: Duration = Duration::from_millis(200);

    let mut running: Option<(tokio::task::JoinHandle<()>, Arc<AtomicBool>)> = None;
    let mut reap = interval_at(Instant::now() + REAP_INTERVAL, REAP_INTERVAL);
    reap.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                if let Some((_, stop)) = running.take() {
                    stop.store(true, Ordering::Relaxed);
                }
                return;
            }
            changed = enabled.changed() => {
                if changed.is_err() {
                    if let Some((_, stop)) = running.take() {
                        stop.store(true, Ordering::Relaxed);
                    }
                    return;
                }
                if *enabled.borrow() {
                    if running.is_none() {
                        let stop = Arc::new(AtomicBool::new(false));
                        let task = {
                            let source = Arc::clone(&source);
                            let ctrl = ctrl.clone();
                            let audio = audio.clone();
                            let allowed = Arc::clone(&allowed);
                            let stats = stats.clone();
                            let stop = Arc::clone(&stop);
                            tokio::task::spawn_blocking(move || {
                                run_audio_capture(
                                    &*source, &ctrl, &audio, &allowed, &stats, &stop,
                                );
                            })
                        };
                        running = Some((task, stop));
                    }
                } else if let Some((task, stop)) = running.take() {
                    stop.store(true, Ordering::Relaxed);
                    // 采集任务每 20 ms 检查一次停止位；这里等它把设备关干净再允许下一次启动。
                    let _ = task.await;
                }
            }
            _ = reap.tick() => {
                if running.as_ref().is_some_and(|(task, _)| task.is_finished()) {
                    if let Some((task, _)) = running.take() {
                        let _ = task.await;
                    }
                }
            }
        }
    }
}

/// 阻塞采集循环（`spawn_blocking` 内运行）。
///
/// 所有状态变化都直接投进控制队列（`blocking_send` 在这个阻塞线程上可接受：控制队列深
/// 32，而状态消息每个会话只有几次）。
#[expect(
    clippy::too_many_lines,
    reason = "启动重试 + 采集循环 + 收尾状态是一段不可拆的状态机，拆开反而看不到停止路径"
)]
pub(super) fn run_audio_capture(
    source: &dyn AudioSource,
    ctrl: &mpsc::Sender<SessionFrame>,
    audio: &mpsc::Sender<SessionFrame>,
    allowed: &AtomicBool,
    reporter: &SessionStatsReporter,
    stop: &AtomicBool,
) {
    let capability = source.capability();
    if !allowed.load(Ordering::Relaxed) {
        let mut status = capability;
        status.enabled = false;
        status.reason = Some("本机已停止转发声音".to_owned());
        send_audio_status(ctrl, reporter, &status);
        return;
    }
    // 启动失败按 2 秒退避重试，**不永久放弃**：无人值守实例经常在音频服务就绪之前
    // 启动（服务先于 LogonUI），一次探测失败就退出会让整场会话永远没有声音。
    // 只用分片睡眠，保持对 stop / 本地否决的响应。
    let mut reported_failure = false;
    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        if !allowed.load(Ordering::Relaxed) {
            let mut status = capability.clone();
            status.enabled = false;
            status.reason = Some("本机已停止转发声音".to_owned());
            send_audio_status(ctrl, reporter, &status);
            return;
        }
        match source.start() {
            Ok(()) => break,
            Err(err) => {
                if !reported_failure {
                    warn!(error = %err, "启动音频采集失败，2 秒后重试");
                    let mut status = capability.clone();
                    status.enabled = false;
                    status.available = false;
                    status.reason = Some(format!("启动音频采集失败（将重试）: {err}"));
                    send_audio_status(ctrl, reporter, &status);
                    reported_failure = true;
                }
                let mut waited = 0_u32;
                while waited < 2_000
                    && !stop.load(Ordering::Relaxed)
                    && allowed.load(Ordering::Relaxed)
                {
                    std::thread::sleep(Duration::from_millis(100));
                    waited += 100;
                }
            }
        }
    }

    let mut status = capability;
    status.available = true;
    status.enabled = true;
    status.reason = None;
    send_audio_status(ctrl, reporter, &status);
    info!(
        sample_rate = status.sample_rate,
        channels = status.channels,
        "音频采集已启动"
    );

    let mut seq = 0_u64;
    let mut failure: Option<String> = None;
    let mut vetoed = false;
    // 诊断：设备已启动但长时间没有任何数据（无人值守实例的 loopback 可能拿不到音频端点）。
    let mut last_packet_at = std::time::Instant::now();
    let mut warned_silent = false;
    while !stop.load(Ordering::Relaxed) {
        // 用户在本会话里点了「停止转发声音」：立刻停，并把原因带回控制端。
        if !allowed.load(Ordering::Relaxed) {
            vetoed = true;
            break;
        }
        match source.read_packet(stop) {
            Ok(Some(packet)) => {
                seq = seq.wrapping_add(1);
                last_packet_at = std::time::Instant::now();
                warned_silent = false;
                let frame = SessionFrame::audio(SessionMessage::AudioPacket {
                    seq,
                    capture_ts_us: packet.capture_ts_us,
                    data: packet.data,
                });
                match audio.try_send(frame) {
                    // 队列满：丢**最新**包（不让延迟累积），播放侧 PLC 抹平。
                    Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                    Err(mpsc::error::TrySendError::Closed(_)) => break,
                }
            }
            // 实现内部的等待窗口到期，或 stop 已置位。
            Ok(None) => {
                if !warned_silent && last_packet_at.elapsed() >= Duration::from_secs(3) {
                    warn!(
                        "音频采集设备已启动但 3 秒内没有任何数据（无人值守实例可能拿不到音频端点）"
                    );
                    warned_silent = true;
                }
            }
            Err(err) => {
                failure = Some(err.to_string());
                break;
            }
        }
    }
    source.stop();

    status.enabled = false;
    if let Some(err) = failure {
        status.available = false;
        status.reason = Some(format!("音频采集中断: {err}"));
    } else if vetoed {
        status.reason = Some("本机已停止转发声音".to_owned());
    } else {
        status.reason = None;
    }
    send_audio_status(ctrl, reporter, &status);
    if let Some(reason) = &status.reason {
        info!(reason = %reason, "音频采集已停止");
    } else {
        info!("音频采集已停止");
    }
}

/// 把一条 [`AudioState`] 作为 `AudioStatus` 投进控制队列（绝不丢、可阻塞发送），
/// 同时喂本机 UI（被控端状态页的「正在转发声音」）。
pub(super) fn send_audio_status(
    ctrl: &mpsc::Sender<SessionFrame>,
    reporter: &SessionStatsReporter,
    status: &AudioState,
) {
    let _ = ctrl.blocking_send(SessionFrame::control(status.to_message()));
    reporter.report(SessionStats::Audio(status.clone()));
}
