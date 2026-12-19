package com.rusttunnel.controller

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import android.os.PowerManager
import androidx.core.app.NotificationCompat
import androidx.core.app.NotificationManagerCompat
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat

/**
 * 后台保活前台服务：宿主运行期间常驻一条低优先级通知，远程会话进行中额外持 partial
 * wake lock。
 *
 * 为什么需要它：Android 12+ 会把退到后台的缓存进程冻结（Cached App Freezer），冻结期间
 * 进程里所有线程（包括 Tokio 运行时）停摆——控制通道 30s 心跳与数据面 1s 心跳同时断掉，
 * 服务端/被控端判定链路失效；用户回到前台时看到的往往是「IO error / 连接已断开」，还得
 * 重新走一轮重连与被控端确认。前台服务进程不会被冻结、也不受后台网络限制；短时最小化或
 * 锁屏时会话可以原样续上。
 *
 * 注意：Android 13+ 未授予通知权限时前台服务仍能运行，只是通知不显示（在系统任务管理器里
 * 可见）；所有通知更新都做了异常兜底，失败不影响宿主本身。
 */
class KeepAliveService : Service() {
    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        ensureChannel(this)
        try {
            ServiceCompat.startForeground(
                this,
                NOTIFICATION_ID,
                buildNotification(this),
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
                    ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE
                } else {
                    0
                },
            )
        } catch (t: Throwable) {
            // 前台服务启动被系统拒绝（如后台启动限制）：保活不可用，但不影响宿主本身。
            android.util.Log.w(TAG, "startForeground 失败：${t.message ?: t.javaClass.simpleName}")
            stopSelf()
        }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int = START_NOT_STICKY

    override fun onDestroy() {
        super.onDestroy()
        running = false
        releaseWakeLock(this)
        android.util.Log.i(TAG, "保活服务已停止")
    }

    companion object {
        private const val TAG = "rt_keepalive"
        private const val CHANNEL_ID = "rt_keepalive"
        private const val NOTIFICATION_ID = 0x5254
        private const val WAKELOCK_TAG = "rust-tunnel:remote-session"

        /** 服务是否已成功拉起（含 startForegroundService 在途）。 */
        @Volatile
        private var running = false

        /** 当前是否处于「会话进行中」（决定是否持 wake lock）。 */
        @Volatile
        private var sessionActive = false

        /** 通知副标题（连接/会话状态摘要）。 */
        @Volatile
        private var statusText = ""

        @Volatile
        private var wakeHeld = false

        private var wakeLock: PowerManager.WakeLock? = null

        /** 宿主启动成功后调用：拉起前台服务（应用在前台时调用才不会被系统拦截）。 */
        fun start(context: Context) {
            if (running) return
            val app = context.applicationContext
            ensureChannel(app)
            try {
                ContextCompat.startForegroundService(app, Intent(app, KeepAliveService::class.java))
                running = true
                // 服务是补拉的（例如冷启动瞬间被系统拦截、回到前台才起来）：会话若已在进行中，
                // 把对应的 wake lock 一并补上。
                if (sessionActive) acquireWakeLock(app)
            } catch (t: Throwable) {
                android.util.Log.w(TAG, "无法启动保活服务：${t.message ?: t.javaClass.simpleName}")
            }
        }

        /** 宿主停止后调用：停服务、释放 wake lock、撤掉通知。 */
        fun stop(context: Context) {
            val app = context.applicationContext
            running = false
            releaseWakeLock(app)
            try {
                app.stopService(Intent(app, KeepAliveService::class.java))
            } catch (_: Throwable) {
                // 服务本来就没起来：忽略。
            }
            try {
                NotificationManagerCompat.from(app).cancel(NOTIFICATION_ID)
            } catch (_: Throwable) {
                // 无通知权限：忽略。
            }
        }

        /**
         * 宿主状态（连接 / 会话）变化时调用（调用方已去重）：
         * - 会话进行中（含等待确认 / 建连中）持 partial wake lock：最小化、锁屏时 CPU 不休眠，
         *   1s 数据面心跳与 30s 控制通道心跳才能按时发出；
         * - 会话结束立即释放，避免只在设备页挂着时白耗电；
         * - 刷新常驻通知的状态摘要。
         */
        fun update(context: Context, sessionActive: Boolean, text: String) {
            val app = context.applicationContext
            val changed = sessionActive != this.sessionActive || text != statusText
            this.sessionActive = sessionActive
            statusText = text
            if (running) {
                if (sessionActive) acquireWakeLock(app) else releaseWakeLock(app)
                if (changed) {
                    try {
                        NotificationManagerCompat.from(app)
                            .notify(NOTIFICATION_ID, buildNotification(app))
                    } catch (_: Throwable) {
                        // Android 13+ 未授予通知权限 / 通知被禁用：前台服务照常运行。
                    }
                }
            } else if (wakeHeld) {
                releaseWakeLock(app)
            }
        }

        private fun ensureChannel(context: Context) {
            val manager =
                context.getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager ?: return
            if (manager.getNotificationChannel(CHANNEL_ID) != null) return
            val channel = NotificationChannel(
                CHANNEL_ID,
                context.getString(R.string.keepalive_channel_name),
                NotificationManager.IMPORTANCE_LOW,
            ).apply {
                description = context.getString(R.string.keepalive_channel_desc)
                setShowBadge(false)
            }
            manager.createNotificationChannel(channel)
        }

        private fun buildNotification(context: Context): Notification {
            val open = PendingIntent.getActivity(
                context,
                0,
                Intent(context, MainActivity::class.java).apply {
                    flags = Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP
                },
                PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
            )
            val text = statusText.ifBlank { context.getString(R.string.keepalive_text_idle) }
            return NotificationCompat.Builder(context, CHANNEL_ID)
                .setSmallIcon(R.drawable.ic_stat_rt)
                .setContentTitle(context.getString(R.string.keepalive_title))
                .setContentText(text)
                .setStyle(NotificationCompat.BigTextStyle().bigText(text))
                .setOngoing(true)
                .setOnlyAlertOnce(true)
                .setShowWhen(false)
                .setPriority(NotificationCompat.PRIORITY_LOW)
                .setCategory(NotificationCompat.CATEGORY_SERVICE)
                .setForegroundServiceBehavior(NotificationCompat.FOREGROUND_SERVICE_IMMEDIATE)
                .setContentIntent(open)
                .build()
        }

        @Synchronized
        private fun acquireWakeLock(context: Context) {
            if (wakeHeld) return
            val pm = context.getSystemService(Context.POWER_SERVICE) as? PowerManager ?: return
            val lock = wakeLock ?: pm.newWakeLock(
                PowerManager.PARTIAL_WAKE_LOCK,
                WAKELOCK_TAG,
            ).apply {
                setReferenceCounted(false)
            }.also { wakeLock = it }
            try {
                lock.acquire()
                wakeHeld = true
            } catch (t: Throwable) {
                android.util.Log.w(TAG, "获取 wake lock 失败：${t.message ?: t.javaClass.simpleName}")
            }
        }

        @Synchronized
        private fun releaseWakeLock(@Suppress("UNUSED_PARAMETER") context: Context) {
            if (!wakeHeld) return
            try {
                val lock = wakeLock
                if (lock != null && lock.isHeld) lock.release()
            } catch (_: Throwable) {
                // 已释放 / 进程退出时系统自动回收：忽略。
            }
            wakeHeld = false
        }
    }
}
