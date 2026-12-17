package com.rusttunnel.controller.audio

import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioTrack
import android.media.MediaCodec
import android.media.MediaFormat
import android.os.SystemClock
import android.util.Log
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.ArrayDeque
import kotlin.math.log10
import kotlin.math.max
import kotlin.math.sqrt

/**
 * 远端声音播放器：Opus 编码包 → MediaCodec 解码 → AudioTrack 播放。
 *
 * - **投递**：[onPacket] 由 Rust 引擎线程经 JNI 调用，只入队并唤醒播放线程（非阻塞）；
 * - **解码/播放**：单线程同步驱动 `MediaCodec("audio/opus")` 与 `AudioTrack`；
 *   `AudioTrack.write(WRITE_BLOCKING)` 自然按 20 ms/帧的播放节拍反压，队列负责吸收网络抖动；
 * - **抖动缓冲**：起播前等 [PREBUFFER_PACKETS] 包（约 60 ms，最多等 [PREBUFFER_MAX_WAIT_MS]），
 *   停顿超过 [REBUFFER_AFTER_GAP_MS] 后重新预缓冲；队列上限 [MAX_QUEUE_PACKETS]（1.6 s），
 *   超出丢最旧包，避免延迟持续累积；
 * - **空闲释放**：超过 [IDLE_RELEASE_MS] 没有新包（被控端停发/静音/会话结束）自动释放
 *   MediaCodec 与 AudioTrack 并退出线程，下一个包到来时重新启动。Android 上没有 libopus 的
 *   PLC 接口，丢包造成的短暂停顿由 AudioTrack 缓冲自然抹平（不做额外填补）。
 *
 * 日志标签 `rt_audio`：每 [LOG_INTERVAL_MS] 汇总一次收包/解码/丢包/欠载/输出字节与 PCM RMS
 * （`RMS` 明显大于 0 说明确实有可听内容，而不是静音流）。
 */
object RemoteAudioPlayer {
    private const val TAG = "rt_audio"
    private const val SAMPLE_RATE = 48_000
    private const val CHANNELS = 2
    private const val FRAME_US = 20_000L
    private const val MAX_QUEUE_PACKETS = 80
    private const val PREBUFFER_PACKETS = 3
    private const val PREBUFFER_MAX_WAIT_MS = 60L
    private const val IDLE_RELEASE_MS = 1_500L
    private const val REBUFFER_AFTER_GAP_MS = 250L
    private const val TRACK_BUFFER_MS = 80
    private const val LOG_INTERVAL_MS = 2_000L

    private val lock = Object()
    private val queue = ArrayDeque<ByteArray>()
    private var worker: Thread? = null
    private var generation = 0

    /** 播放音量（0..100，默认 100）；新建 AudioTrack 时也沿用当前值。 */
    @Volatile
    private var volumePercent: Int = 100

    /** 当前播放线程持有的 AudioTrack（仅用于即时应用音量；生命周期仍由播放线程管理）。 */
    private var activeTrack: AudioTrack? = null

    // 统计（onPacket 与播放线程都在 lock 内读写）
    private var received = 0L
    private var dropped = 0L
    private var lastPacketAt = 0L

    /** 投递一个 Opus 包（由 JNI 引擎线程调用；必须非阻塞）。 */
    fun onPacket(seq: Long, data: ByteArray) {
        synchronized(lock) {
            received++
            // 积压超过上限（播放线程被阻塞/设备异常）：丢最旧包，优先保住低延迟。
            while (queue.size >= MAX_QUEUE_PACKETS) {
                queue.removeFirst()
                dropped++
            }
            queue.addLast(data)
            lastPacketAt = SystemClock.elapsedRealtime()
            if (worker == null) {
                val gen = ++generation
                val t = Thread({ runPlayer(gen) }, "rt-audio-play")
                t.isDaemon = true
                worker = t
                t.start()
            }
            lock.notifyAll()
        }
    }

    /**
     * 设置播放音量（0..100，线性增益 0.0..1.0）。
     *
     * 对当前正在播放的 AudioTrack 立即生效（`AudioTrack.setVolume`）；播放线程之后重建
     * AudioTrack（格式变化 / 空闲释放后重启）时也会应用同一音量。
     */
    fun setVolume(percent: Int) {
        val clamped = percent.coerceIn(0, 100)
        volumePercent = clamped
        synchronized(lock) {
            val track = activeTrack ?: return
            try {
                track.setVolume(clamped / 100f)
            } catch (_: Throwable) {
                // 轨道正在释放/已失效：忽略，重建时会再次应用。
            }
        }
    }

    /** 立即停止播放并丢弃已缓冲的包（静音 / 断开会话）。 */
    fun stop() {
        synchronized(lock) {
            generation++
            queue.clear()
            worker = null
            lock.notifyAll()
        }
    }

    private fun runPlayer(gen: Int) {
        var decoder: MediaCodec? = null
        var track: AudioTrack? = null
        var trackRate = SAMPLE_RATE
        var trackChannels = CHANNELS
        var outputEncoding = AudioFormat.ENCODING_PCM_16BIT
        val info = MediaCodec.BufferInfo()
        var ptsUs = 0L
        var primed = false
        var firstPacketWaitStart = 0L
        var emptySince = 0L
        var decoded = 0L
        var writtenBytes = 0L
        var underruns = 0L
        var rmsAcc = 0.0
        var rmsSamples = 0L
        var lastLogAt = SystemClock.elapsedRealtime()
        var logDecoded = 0L
        var logBytes = 0L
        var logUnderruns = 0L

        try {
            val format = MediaFormat.createAudioFormat(
                MediaFormat.MIMETYPE_AUDIO_OPUS,
                SAMPLE_RATE,
                CHANNELS,
            )
            format.setInteger(MediaFormat.KEY_BIT_RATE, 96_000)
            // MediaCodec 的 Opus 解码器按 RFC 7845 解析 OpusHead（19 字节最小头）。
            format.setByteBuffer("csd-0", opusHead(CHANNELS, SAMPLE_RATE))
            format.setByteBuffer("csd-1", ByteBuffer.allocate(8))
            format.setByteBuffer("csd-2", ByteBuffer.allocate(8))
            val codec = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_AUDIO_OPUS)
            decoder = codec
            codec.configure(format, null, null, 0)
            codec.start()
            Log.i(TAG, "Opus 解码器已启动（${codec.name}）")

            var running = true
            while (running) {
                var packet: ByteArray? = null
                synchronized(lock) {
                    if (generation != gen) {
                        running = false
                    } else {
                        val now = SystemClock.elapsedRealtime()
                        if (!primed) {
                            if (queue.isEmpty()) {
                                if (now - lastPacketAt >= IDLE_RELEASE_MS) running = false
                                else lock.wait(10)
                            } else {
                                if (firstPacketWaitStart == 0L) firstPacketWaitStart = now
                                if (queue.size >= PREBUFFER_PACKETS ||
                                    now - firstPacketWaitStart >= PREBUFFER_MAX_WAIT_MS
                                ) {
                                    packet = queue.removeFirst()
                                    primed = true
                                    firstPacketWaitStart = 0L
                                    emptySince = 0L
                                } else {
                                    lock.wait(5)
                                }
                            }
                        } else if (queue.isEmpty()) {
                            if (now - lastPacketAt >= IDLE_RELEASE_MS) {
                                running = false
                            } else {
                                if (emptySince == 0L) emptySince = now
                                if (now - emptySince >= REBUFFER_AFTER_GAP_MS) {
                                    primed = false
                                    firstPacketWaitStart = 0L
                                    underruns++
                                }
                                lock.wait(5)
                            }
                        } else {
                            emptySince = 0L
                            packet = queue.removeFirst()
                        }
                    }
                }
                if (!running) break

                var fed = false
                val p = packet
                if (p != null) {
                    val inIndex = codec.dequeueInputBuffer(0)
                    if (inIndex >= 0) {
                        val inBuf = codec.getInputBuffer(inIndex)
                        if (inBuf != null) {
                            inBuf.clear()
                            val n = minOf(inBuf.capacity(), p.size)
                            if (n < p.size) {
                                Log.w(TAG, "Opus 包 ${p.size}B 超过输入缓冲 ${inBuf.capacity()}B，已截断")
                            }
                            inBuf.put(p, 0, n)
                            codec.queueInputBuffer(inIndex, 0, n, ptsUs, 0)
                            ptsUs += FRAME_US
                            fed = true
                        } else {
                            codec.queueInputBuffer(inIndex, 0, 0, ptsUs, 0)
                        }
                    } else {
                        // 输入缓冲暂不可用（解码器尚未排空）：放回队首，下一轮重试（保持顺序）。
                        synchronized(lock) {
                            if (generation == gen) queue.addFirst(p)
                        }
                    }
                }

                // 排空解码输出（喂过包时最多等 5 ms 拿第一块，其余零等待）。
                var first = true
                while (true) {
                    val outIndex = codec.dequeueOutputBuffer(info, if (first && fed) 5_000L else 0L)
                    first = false
                    if (outIndex == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) {
                        val outFmt = codec.outputFormat
                        trackRate = outFmt.getInteger(MediaFormat.KEY_SAMPLE_RATE)
                        trackChannels = outFmt.getInteger(MediaFormat.KEY_CHANNEL_COUNT)
                        outputEncoding = if (outFmt.containsKey(MediaFormat.KEY_PCM_ENCODING)) {
                            outFmt.getInteger(MediaFormat.KEY_PCM_ENCODING)
                        } else {
                            AudioFormat.ENCODING_PCM_16BIT
                        }
                        releaseTrack(track)
                        track = createTrack(trackRate, trackChannels)
                        Log.i(
                            TAG,
                            "音频输出格式：${trackRate}Hz/${trackChannels}ch/encoding=$outputEncoding" +
                                " track=${track != null}",
                        )
                        continue
                    }
                    if (outIndex < 0) break
                    val outBuf = codec.getOutputBuffer(outIndex)
                    if (outBuf != null && info.size > 0) {
                        if (track == null) track = createTrack(trackRate, trackChannels)
                        val sink = track
                        if (sink != null) {
                            outBuf.position(info.offset)
                            outBuf.limit(info.offset + info.size)
                            val stats = writePcm(sink, outBuf, info.size, outputEncoding)
                            rmsAcc += stats.sumSquares
                            rmsSamples += stats.samples
                            writtenBytes += info.size
                            decoded++
                        }
                    }
                    codec.releaseOutputBuffer(outIndex, false)
                }

                val now = SystemClock.elapsedRealtime()
                if (now - lastLogAt >= LOG_INTERVAL_MS) {
                    val rms = if (rmsSamples > 0) sqrt(rmsAcc / rmsSamples) else 0.0
                    val dbfs = if (rms > 0.5) 20.0 * log10(rms / 32768.0) else -120.0
                    val queueDepth: Int
                    val totalReceived: Long
                    val totalDropped: Long
                    synchronized(lock) {
                        queueDepth = queue.size
                        totalReceived = received
                        totalDropped = dropped
                    }
                    Log.i(
                        TAG,
                        "播放中：解码+${decoded - logDecoded} 输出+${(writtenBytes - logBytes) / 1024}KB" +
                            " 队列=$queueDepth 欠载+${underruns - logUnderruns}" +
                            " 累计收包=$totalReceived 丢包=$totalDropped" +
                            " RMS=${rms.toInt()}(${String.format("%.1f", dbfs)}dBFS)" +
                            " state=${track?.playState}",
                    )
                    logDecoded = decoded
                    logBytes = writtenBytes
                    logUnderruns = underruns
                    rmsAcc = 0.0
                    rmsSamples = 0L
                    lastLogAt = now
                }
            }
        } catch (t: Throwable) {
            Log.w(TAG, "音频播放线程异常：${t.javaClass.simpleName}: ${t.message}")
        } finally {
            try {
                decoder?.stop()
            } catch (_: Throwable) {
                // 已停止时 stop 会抛，忽略。
            }
            try {
                decoder?.release()
            } catch (_: Throwable) {
                // 同上。
            }
            releaseTrack(track)
            synchronized(lock) {
                if (worker === Thread.currentThread()) worker = null
            }
            Log.i(
                TAG,
                "音频播放线程退出（解码=$decoded 丢包=$dropped 欠载=$underruns）",
            )
        }
    }

    /** 最小 OpusHead（RFC 7845 §5.1，19 字节：立体声、pre-skip 0、输入采样率 48 kHz）。 */
    private fun opusHead(channels: Int, sampleRate: Int): ByteBuffer {
        val head = ByteArray(19)
        "OpusHead".toByteArray(Charsets.US_ASCII).copyInto(head, 0)
        head[8] = 1
        head[9] = channels.toByte()
        head[12] = (sampleRate and 0xFF).toByte()
        head[13] = ((sampleRate shr 8) and 0xFF).toByte()
        head[14] = ((sampleRate shr 16) and 0xFF).toByte()
        head[15] = ((sampleRate shr 24) and 0xFF).toByte()
        return ByteBuffer.wrap(head)
    }

    /** 释放播放线程持有的 AudioTrack，并清掉 [activeTrack] 引用（避免音量设置碰到已释放轨道）。 */
    private fun releaseTrack(track: AudioTrack?) {
        if (track == null) return
        synchronized(lock) {
            if (activeTrack === track) activeTrack = null
        }
        try {
            track.pause()
            track.flush()
            track.release()
        } catch (_: Throwable) {
            // 释放失败不影响后续重建。
        }
    }

    private fun createTrack(sampleRate: Int, channels: Int): AudioTrack? {
        val channelMask = if (channels == 1) {
            AudioFormat.CHANNEL_OUT_MONO
        } else {
            AudioFormat.CHANNEL_OUT_STEREO
        }
        return try {
            val minBuffer = AudioTrack.getMinBufferSize(
                sampleRate,
                channelMask,
                AudioFormat.ENCODING_PCM_16BIT,
            )
            if (minBuffer <= 0) {
                Log.w(TAG, "AudioTrack.getMinBufferSize 失败：$minBuffer")
                null
            } else {
                // 80 ms 缓冲：吸收解码调度与网络抖动，同时把声音延迟控制在可接受范围。
                val target = max(minBuffer, sampleRate * channels * 2 * TRACK_BUFFER_MS / 1000)
                val created = AudioTrack.Builder()
                    .setAudioAttributes(
                        AudioAttributes.Builder()
                            .setUsage(AudioAttributes.USAGE_MEDIA)
                            .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC)
                            .build(),
                    )
                    .setAudioFormat(
                        AudioFormat.Builder()
                            .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                            .setSampleRate(sampleRate)
                            .setChannelMask(channelMask)
                            .build(),
                    )
                    .setBufferSizeInBytes(target)
                    .setTransferMode(AudioTrack.MODE_STREAM)
                    .build()
                created.setVolume(volumePercent / 100f)
                created.play()
                synchronized(lock) {
                    activeTrack = created
                }
                created
            }
        } catch (t: Throwable) {
            Log.w(TAG, "创建 AudioTrack 失败：${t.message}")
            null
        }
    }

    private class PcmStats(val sumSquares: Double, val samples: Long)

    /** 把解码出的 PCM 写入 AudioTrack（阻塞写，由播放消耗节拍自然限速）；顺带统计 RMS。 */
    private fun writePcm(
        track: AudioTrack,
        buf: ByteBuffer,
        size: Int,
        encoding: Int,
    ): PcmStats {
        if (encoding == AudioFormat.ENCODING_PCM_FLOAT) {
            val fb = buf.order(ByteOrder.LITTLE_ENDIAN).asFloatBuffer()
            val count = size / 4
            val shorts = ShortArray(count)
            var sum = 0.0
            for (i in 0 until count) {
                val sample = fb.get(i).coerceIn(-1f, 1f)
                val s = (sample * 32767f).toInt().toShort()
                shorts[i] = s
                sum += s.toDouble() * s
            }
            val bytes = ByteBuffer.allocate(count * 2).order(ByteOrder.LITTLE_ENDIAN)
            bytes.asShortBuffer().put(shorts)
            track.write(bytes, count * 2, AudioTrack.WRITE_BLOCKING)
            return PcmStats(sum, count.toLong())
        }
        // 默认 PCM 16-bit 小端（KEY_PCM_ENCODING/默认输出）。
        val shorts = buf.duplicate().order(ByteOrder.LITTLE_ENDIAN).asShortBuffer()
        val count = size / 2
        var sum = 0.0
        for (i in 0 until count) {
            val s = shorts.get(i)
            sum += s.toDouble() * s
        }
        track.write(buf, size, AudioTrack.WRITE_BLOCKING)
        return PcmStats(sum, count.toLong())
    }
}
