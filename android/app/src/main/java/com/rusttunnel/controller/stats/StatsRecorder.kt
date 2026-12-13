package com.rusttunnel.controller.stats

import android.content.Context
import android.util.Log
import com.rusttunnel.controller.model.ControllerState
import java.io.BufferedWriter
import java.io.File
import java.io.FileOutputStream
import java.io.OutputStreamWriter
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import java.util.TimeZone
import java.util.concurrent.atomic.AtomicBoolean

/**
 * 会话性能 CSV 记录器（契约 §6）。
 *
 * 每秒采样一次 [ControllerState] 与当前输入模式，写入
 * `Android/data/<包名>/files/stats/session-YYYYMMDD-HHmmss.csv`：
 *
 * ```text
 * timestamp_iso,fps,kbps,latency_ms,path,codec,display,input_mode
 * ```
 *
 * 采样在独立 daemon 线程进行；写文件失败只停止记录并打一条 `Log.w`，
 * 绝不影响会话本身。取文件：`adb pull /sdcard/Android/data/com.rusttunnel.controller/files/stats/`。
 */
class StatsRecorder {
    private val running = AtomicBoolean(false)

    @Volatile
    private var thread: Thread? = null

    /** 当前（或最近一次）记录文件；停止后保留，便于 UI 展示。 */
    @Volatile
    var currentFile: File? = null
        private set

    val isRecording: Boolean
        get() = running.get()

    /**
     * 开始记录。已在记录时直接返回当前文件。
     *
     * @return 新建的 CSV 文件；目录创建失败/外部存储不可用时返回 `null`。
     */
    @Synchronized
    fun start(
        context: Context,
        stateProvider: () -> ControllerState,
        modeProvider: () -> String,
    ): File? {
        if (running.get()) {
            currentFile?.let { return it }
            return null
        }
        val dir = statsDir(context)
        if (!dir.exists() && !dir.mkdirs()) {
            Log.w(TAG, "无法创建统计目录：${dir.absolutePath}")
            return null
        }
        val name = "session-${fileNameFormat.format(Date())}.csv"
        val file = File(dir, name)
        currentFile = file
        running.set(true)
        val worker = Thread({ writeLoop(file, stateProvider, modeProvider) }, "rust-tunnel-stats")
            .apply { isDaemon = true }
        thread = worker
        worker.start()
        return file
    }

    /** 停止记录并等待写线程收尾（最多 500ms，可重复调用）。 */
    fun stop() {
        if (!running.getAndSet(false)) return
        val worker = thread
        thread = null
        if (worker == null || worker === Thread.currentThread()) return
        worker.interrupt()
        try {
            worker.join(STOP_JOIN_TIMEOUT_MS)
        } catch (_: InterruptedException) {
            Thread.currentThread().interrupt()
        }
    }

    private fun writeLoop(
        file: File,
        stateProvider: () -> ControllerState,
        modeProvider: () -> String,
    ) {
        var writer: BufferedWriter? = null
        try {
            writer = BufferedWriter(OutputStreamWriter(FileOutputStream(file), Charsets.UTF_8))
            writer.write(HEADER)
            writer.newLine()
            writer.flush()
            while (running.get()) {
                writeSample(writer, stateProvider(), modeProvider())
                Thread.sleep(SAMPLE_INTERVAL_MS)
            }
        } catch (_: InterruptedException) {
            // stop() 主动打断：正常退出。
        } catch (e: Exception) {
            Log.w(TAG, "性能记录写入失败，已停止：${e.message}")
        } finally {
            running.set(false)
            try {
                writer?.flush()
            } catch (_: Exception) {
                // 收尾阶段忽略。
            }
            try {
                writer?.close()
            } catch (_: Exception) {
                // 收尾阶段忽略。
            }
        }
    }

    private fun writeSample(
        writer: BufferedWriter,
        state: ControllerState,
        mode: String,
    ) {
        val line = buildString {
            append(isoFormat.format(Date())).append(',')
            append(state.fps).append(',')
            append(state.kbps).append(',')
            append(state.latencyMs ?: "").append(',')
            append(csvField(state.path)).append(',')
            append(csvField(state.codec)).append(',')
            append(state.display).append(',')
            append(csvField(mode))
        }
        writer.write(line)
        writer.newLine()
        writer.flush()
    }

    private fun statsDir(context: Context): File {
        // 外部私有目录可被 adb pull 读取；没有外部存储时退回内部目录（仍能记录）。
        val base = context.getExternalFilesDir(null) ?: context.filesDir
        return File(base, "stats")
    }

    /** 简单 CSV 转义：只处理逗号/引号/换行。 */
    private fun csvField(value: String?): String {
        if (value.isNullOrEmpty()) return ""
        return if (value.any { it == ',' || it == '"' || it == '\n' || it == '\r' }) {
            "\"" + value.replace("\"", "\"\"") + "\""
        } else {
            value
        }
    }

    companion object {
        private const val TAG = "StatsRecorder"
        private const val SAMPLE_INTERVAL_MS = 1000L
        private const val STOP_JOIN_TIMEOUT_MS = 500L
        private const val HEADER = "timestamp_iso,fps,kbps,latency_ms,path,codec,display,input_mode"

        private val fileNameFormat = SimpleDateFormat("yyyyMMdd-HHmmss", Locale.US)
        private val isoFormat = SimpleDateFormat("yyyy-MM-dd'T'HH:mm:ss.SSS'Z'", Locale.US).apply {
            timeZone = TimeZone.getTimeZone("UTC")
        }
    }
}
