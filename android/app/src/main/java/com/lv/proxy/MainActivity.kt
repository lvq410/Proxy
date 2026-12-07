package com.lv.proxy

import android.Manifest
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.text.method.ScrollingMovementMethod
import android.widget.Button
import android.widget.EditText
import android.widget.ScrollView
import android.widget.Switch
import android.widget.TextView
import android.widget.Toast
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AppCompatActivity
import androidx.core.content.ContextCompat
import java.io.File

/**
 * 主界面：配置路径 + 启停 + 日志。
 *
 * 刻意做成极简单页：这个 App 只是给 Rust 二进制套个可安装的壳，
 * 不需要复杂导航。配置本身仍然是那个 yaml，路径可在这里改。
 */
class MainActivity : AppCompatActivity() {

    private lateinit var settings: Settings
    private lateinit var etConfigPath: EditText
    private lateinit var tvStatus: TextView
    private lateinit var tvLog: TextView
    private lateinit var btnToggle: Button
    private lateinit var swKeepAlive: Switch
    private lateinit var swAutoStart: Switch
    private lateinit var llListeners: android.widget.LinearLayout
    private lateinit var tvListenersEmpty: TextView
    private lateinit var tvVersion: TextView

    /** 状态轮询线程：只在界面可见时运行，避免后台耗电 */
    private var statsThread: Thread? = null
    @Volatile private var statsRunning = false

    private val pickConfig =
        registerForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
            uri ?: return@registerForActivityResult
            // 拿到的是 content:// URI，Rust 侧只认普通路径，
            // 因此复制一份到 app 私有目录再用
            val src = contentResolver.openInputStream(uri) ?: return@registerForActivityResult
            val dst = File(filesDir, "config/imported-application.yml")
            dst.parentFile?.mkdirs()
            src.use { input -> dst.outputStream().use { input.copyTo(it) } }
            etConfigPath.setText(dst.absolutePath)
            toast("已导入到 ${dst.absolutePath}")
        }

    private val askNotification =
        registerForActivityResult(ActivityResultContracts.RequestPermission()) { /* 拒绝也能跑，只是没通知 */ }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_main)

        settings = Settings(this)
        etConfigPath = findViewById(R.id.etConfigPath)
        tvStatus = findViewById(R.id.tvStatus)
        tvLog = findViewById(R.id.tvLog)
        btnToggle = findViewById(R.id.btnToggle)
        swKeepAlive = findViewById(R.id.swKeepAlive)
        swAutoStart = findViewById(R.id.swAutoStart)
        llListeners = findViewById(R.id.llListeners)
        tvListenersEmpty = findViewById(R.id.tvListenersEmpty)
        tvVersion = findViewById(R.id.tvVersion)

        tvLog.movementMethod = ScrollingMovementMethod()
        etConfigPath.setText(settings.configPath)
        swKeepAlive.isChecked = settings.keepAlive
        swAutoStart.isChecked = settings.autoStart

        findViewById<Button>(R.id.btnPick).setOnClickListener {
            runCatching { pickConfig.launch(arrayOf("*/*")) }
                .onFailure { toast("无法打开文件选择器: ${it.message}") }
        }

        findViewById<Button>(R.id.btnCheck).setOnClickListener { checkConfig() }

        findViewById<Button>(R.id.btnSave).setOnClickListener {
            settings.configPath = etConfigPath.text.toString().trim()
            toast("已保存")
            refresh()
        }

        findViewById<Button>(R.id.btnClearLog).setOnClickListener {
            ProxyCore.clearLog(this)
            refresh()
        }

        swKeepAlive.setOnCheckedChangeListener { _, v -> settings.keepAlive = v }
        swAutoStart.setOnCheckedChangeListener { _, v -> settings.autoStart = v }

        btnToggle.setOnClickListener {
            if (isProxyRunning()) stopService() else startService()
        }

        // 首次进入申请通知权限，否则前台服务通知不可见
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            ContextCompat.checkSelfPermission(this, Manifest.permission.POST_NOTIFICATIONS)
            != PackageManager.PERMISSION_GRANTED
        ) {
            askNotification.launch(Manifest.permission.POST_NOTIFICATIONS)
        }

        // 打开 App 时按需自动启动。
        // 只在 onCreate 触发（不放在 onResume）：用户手动点了停止后切后台再回来，
        // 不该又被拉起来；只有真正重新打开 App 才按设置自动启动。
        // 判断是否已在运行同时看内存标志与 pid 文件——Service 可能被系统
        // 以 START_STICKY 拉起过，此时 Activity 是新进程，静态标志还是 false。
        if (settings.autoStart && !isProxyRunning()) startService()
    }

    /**
     * 代理是否在运行。
     *
     * 三个判据任一成立即可：
     * - Service 内存标志（同进程内最直接）
     * - 管理端口能连上（跨进程最可靠，Android 的 /proc 有隔离）
     * - pid 文件的进程存在（兜底，旧版本依赖）
     */
    private fun isProxyRunning(): Boolean =
        ProxyService.running ||
            ProxyStats.isRunning() ||
            ProxyCore.isRunning(ProxyCore.readPid(this))

    private fun startService() {
        settings.configPath = etConfigPath.text.toString().trim()
        val intent = Intent(this, ProxyService::class.java).setAction(ProxyService.ACTION_START)
        ContextCompat.startForegroundService(this, intent)
        tvStatus.postDelayed({ refresh() }, 800)
    }

    private fun stopService() {
        startService(Intent(this, ProxyService::class.java).setAction(ProxyService.ACTION_STOP))
        tvStatus.postDelayed({ refresh() }, 800)
    }

    private fun checkConfig() {
        val path = etConfigPath.text.toString().trim()
        if (path.isEmpty()) {
            toast("请先填写配置路径")
            return
        }
        Thread {
            val (resolved, builtin) = ProxyCore.resolveConfig(this, path)
            val result = ProxyCore.checkConfig(this, resolved)
            runOnUiThread {
                val prefix = if (builtin) "（路径不可用，已回退内置模板）\n" else ""
                if (result.ok) {
                    tvStatus.text = "${prefix}配置可用\n${result.message}"
                } else {
                    tvStatus.text = "${prefix}配置不可用\n${result.message}"
                }
            }
        }.apply { isDaemon = true }.start()
    }

    private fun refresh() {
        val pid = ProxyCore.readPid(this)
        val alive = isProxyRunning()
        btnToggle.text = if (alive) "停止" else "启动"
        tvStatus.text = buildString {
            append(if (alive) "运行中" else "未运行")
            pid?.let { append("  pid=$it") }
            ProxyService.activeConfigPath?.let { append("\n配置: $it") }
            if (ProxyService.usedBuiltinConfig) append("\n（使用内置模板）")
            ProxyService.lastExitCode?.let { append("\n上次退出码: $it") }
        }
        Thread {
            val log = ProxyCore.tailLog(this)
            runOnUiThread { tvLog.text = log }
        }.apply { isDaemon = true }.start()

        // 拉一次当前状态（轮询在 onResume 里启动）
        Thread {
            val snap = ProxyStats.fetch()
            runOnUiThread { renderStats(snap) }
        }.apply { isDaemon = true }.start()
    }

    /**
     * 把状态渲染成表格。
     *
     * 每个数据行都是动态创建的 Horizontal LinearLayout，单元格结构与
     * 布局里的表头完全一致（同样的 style + weight），因此天然对齐。
     * 不用空格拼字符串——中文在各字体下宽度不一致，凑不齐。
     */
    private fun renderStats(snap: ProxyStats.Snapshot) {
        if (!snap.ok) {
            llListeners.removeAllViews()
            tvListenersEmpty.text = "（${snap.error}）"
            tvListenersEmpty.visibility = android.view.View.VISIBLE
            tvVersion.text = ""
            return
        }
        tvVersion.text = "v${snap.version}"

        llListeners.removeAllViews()
        if (snap.listeners.isEmpty()) {
            tvListenersEmpty.text = "（无监听项）"
            tvListenersEmpty.visibility = android.view.View.VISIBLE
            return
        }
        tvListenersEmpty.visibility = android.view.View.GONE

        // 与表头完全一致的权重
        val weights = floatArrayOf(1.1f, 1.1f, 0.7f, 0.7f, 1.2f, 1.2f)
        for (l in snap.listeners) {
            val row = android.widget.LinearLayout(this).apply {
                orientation = android.widget.LinearLayout.HORIZONTAL
                layoutParams = android.widget.LinearLayout.LayoutParams(
                    android.widget.LinearLayout.LayoutParams.MATCH_PARENT,
                    android.widget.LinearLayout.LayoutParams.WRAP_CONTENT,
                )
            }
            val cells = listOf(
                l.protocol,
                l.listener,
                l.active.toString(),
                l.total.toString(),
                ProxyStats.humanBytes(l.bytesIn),
                ProxyStats.humanBytes(l.bytesOut),
            )
            cells.forEachIndexed { i, text ->
                val tv = TextView(this).apply {
                    setTextAppearance(com.lv.proxy.R.style.CellData)
                    this.text = text
                    layoutParams = android.widget.LinearLayout.LayoutParams(0,
                        android.widget.LinearLayout.LayoutParams.WRAP_CONTENT, weights[i])
                }
                row.addView(tv)
            }
            llListeners.addView(row)
        }
    }

    /** 启动状态轮询（2 秒一次） */
    private fun startStatsPolling() {
        if (statsRunning) return
        statsRunning = true
        statsThread = Thread {
            while (statsRunning) {
                try {
                    if (isProxyRunning()) {
                        val snap = ProxyStats.fetch()
                        runOnUiThread { renderStats(snap) }
                    }
                    Thread.sleep(2000)
                } catch (e: InterruptedException) {
                    break
                } catch (e: Exception) {
                    // 单次失败不影响下一轮
                }
            }
        }.apply { isDaemon = true; start() }
    }

    /** 停止轮询，界面不可见时不必耗电 */
    private fun stopStatsPolling() {
        statsRunning = false
        statsThread?.interrupt()
        statsThread = null
    }


    override fun onResume() {
        super.onResume()
        refresh()
        startStatsPolling()
    }

    override fun onPause() {
        stopStatsPolling()
        super.onPause()
    }

    private fun toast(msg: String) = Toast.makeText(this, msg, Toast.LENGTH_SHORT).show()
}
