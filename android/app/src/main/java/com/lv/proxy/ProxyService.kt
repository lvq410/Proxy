package com.lv.proxy

import android.app.NotificationManager
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import androidx.core.app.NotificationCompat
import android.app.Notification
import android.app.NotificationChannel
import android.app.PendingIntent
import android.app.Service

/**
 * 承载代理进程的前台服务。
 *
 * 为什么用前台服务：Android 会回收后台进程，而代理必须常驻。
 * 前台服务带常驻通知，系统不会轻易杀掉，用户也能看到当前状态。
 *
 * 进程与 Service 的关系：Service 不跑代理逻辑，只负责拉起/守护
 * Rust 子进程；子进程异常退出时按设置决定是否重启
 * （对应原 keepalive.sh 的探活逻辑，但不再依赖 shell 与 curl）。
 */
class ProxyService : Service() {

    companion object {
        const val ACTION_START = "com.lv.proxy.START"
        const val ACTION_STOP = "com.lv.proxy.STOP"
        const val CHANNEL_ID = "proxy_service"

        /** 用户主动停止时置位，避免退出回调里又把进程拉起来 */
        @Volatile
        private var stopping = false

        @Volatile
        var running: Boolean = false
            private set

        @Volatile
        var lastExitCode: Int? = null
            private set

        /** 实际生效的配置路径，UI 可以显示给用户确认 */
        @Volatile
        var activeConfigPath: String? = null
            private set

        /** 是否因为配置路径不可用而回退到内置模板 */
        @Volatile
        var usedBuiltinConfig: Boolean = false
            private set
    }

    private var process: Process? = null
    private lateinit var settings: Settings

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        settings = Settings(this)
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_STOP) {
            stopping = true
            stopProxy()
            stopSelf()
            return START_NOT_STICKY
        }

        stopping = false
        startForegroundCompat()
        startProxy()
        // START_STICKY：被系统杀掉后自动重建
        return START_STICKY
    }

    override fun onDestroy() {
        stopProxy()
        running = false
        super.onDestroy()
    }

    private fun startProxy() {
        if (process?.isAlive == true) {
            running = true
            return
        }

        val (configPath, builtin) = ProxyCore.resolveConfig(this, settings.configPath)
        activeConfigPath = configPath
        usedBuiltinConfig = builtin

        try {
            process = ProxyCore.start(this, configPath) { code ->
                lastExitCode = code
                running = false
                if (!stopping && settings.keepAlive) {
                    // 稍等再拉起，避免配置错误导致紧密重启循环
                    Thread {
                        Thread.sleep(3_000)
                        if (!stopping && process?.isAlive != true) {
                            startProxy()
                        }
                    }.apply { isDaemon = true }.start()
                }
            }
            running = true
            updateNotification(
                if (builtin) "运行中（内置配置）" else "运行中"
            )
        } catch (e: Exception) {
            running = false
            updateNotification("启动失败: ${e.message}")
        }
    }

    private fun stopProxy() {
        // 优先按 pid 文件 SIGTERM，让程序走正常退出流程（与 stop.sh 语义一致）；
        // 没有 sh 的机型上 Runtime.exec 会失败，靠 destroy() 兜底
        ProxyCore.readPid(this)?.let { pid ->
            runCatching { Runtime.getRuntime().exec(arrayOf("kill", pid.toString())).waitFor() }
        }
        process?.let {
            if (it.isAlive) {
                it.destroy()
                if (!it.waitFor(3, java.util.concurrent.TimeUnit.SECONDS)) {
                    it.destroyForcibly()
                }
            }
        }
        process = null
        running = false
    }

    private fun startForegroundCompat() {
        createChannel()
        val notification = buildNotification("代理运行中")
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            // Android 14+ 必须显式声明前台服务类型
            startForeground(
                ProxyCore.NOTIFY_ID,
                notification,
                ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE
            )
        } else {
            startForeground(ProxyCore.NOTIFY_ID, notification)
        }
    }

    private fun createChannel() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            val mgr = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
            if (mgr.getNotificationChannel(CHANNEL_ID) == null) {
                val channel = NotificationChannel(
                    CHANNEL_ID,
                    getString(R.string.channel_name),
                    NotificationManager.IMPORTANCE_LOW
                ).apply { description = "代理服务常驻通知" }
                mgr.createNotificationChannel(channel)
            }
        }
    }

    private fun buildNotification(text: String): Notification {
        val open = PendingIntent.getActivity(
            this, 0,
            Intent(this, MainActivity::class.java),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        )
        val stop = PendingIntent.getService(
            this, 1,
            Intent(this, ProxyService::class.java).setAction(ACTION_STOP),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        )
        return NotificationCompat.Builder(this, CHANNEL_ID)
            .setContentTitle(getString(R.string.app_name))
            .setContentText(text)
            .setSmallIcon(android.R.drawable.stat_sys_download_done)
            .setOngoing(true)
            .setContentIntent(open)
            .addAction(android.R.drawable.ic_menu_close_clear_cancel, "停止", stop)
            .build()
    }

    private fun updateNotification(text: String) {
        runCatching {
            val mgr = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
            mgr.notify(ProxyCore.NOTIFY_ID, buildNotification(text))
        }
    }
}
