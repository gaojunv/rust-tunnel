//! 控制端音频播放目标：把引擎收到的 Opus 包转交 Kotlin 播放器。
//!
//! 解码（MediaCodec `audio/opus`）与输出（AudioTrack）都在 Kotlin 侧
//! （`RemoteAudioPlayer`）：Android 平台自带 Opus 软解，不需要为各 ABI 交叉编译 libopus。
//! 本模块只做两件事：
//!
//! - [`AudioSink::on_packet`] → `NativeEvents.onAudioPacket(seq, data)`（非阻塞投递）；
//! - [`AudioSink::on_status`] → `NativeEvents.onAudioStatus(available, enabled, reason)`。
//!
//! 引擎要求 `on_packet` 非阻塞：JNI 调用只分配一个 `byte[]` 并调静态方法入队，不做任何等待。

use std::sync::Arc;

use rust_tunnel_remote::{AudioSink, AudioState, ReceivedAudio};

use crate::bridge::JniBridge;

/// 把音频包转发给 Kotlin 播放器的 [`AudioSink`] 实现。
pub(crate) struct AndroidAudioSink {
    bridge: Arc<JniBridge>,
}

impl AndroidAudioSink {
    /// 由 JNI 回调桥构造（`nativeStart` 内，与画面回调共用同一个全局类引用）。
    pub(crate) fn new(bridge: Arc<JniBridge>) -> Self {
        Self { bridge }
    }
}

impl AudioSink for AndroidAudioSink {
    fn on_packet(&self, packet: ReceivedAudio) {
        self.bridge.audio_packet(packet.seq, &packet.data);
    }

    fn on_status(&self, state: &AudioState) {
        self.bridge
            .audio_status(state.available, state.enabled, state.reason.as_deref());
    }
}
