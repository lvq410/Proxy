package com.lv.proxy

import org.json.JSONObject
import java.net.HttpURLConnection
import java.net.URL

/**
 * 读取 Rust 代理的管理接口。
 *
 * 与 PC 端 `src/gui/admin_client.rs` 读的是同一份数据，但走 TCP 而不是
 * 命名管道——Java/Kotlin 访问不了 Unix socket，所以安卓版在配置里
 * 显式指定 `admin.port`，绑定 127.0.0.1（仅本机可达）。
 *
 * 所有调用都是阻塞的，必须在后台线程使用。
 */
object ProxyStats {

    /** 与 assets/config/application.yml 里的 admin.port 保持一致 */
    const val ADMIN_PORT = 18085

    private const val TIMEOUT_MS = 1500

    /**
     * 拉取 `/api/status`。
     *
     * 注意：这个端点需要登录（Cookie 或 Basic）。而安卓端通常不配
     * 认证器，此时后端会返回 401。所以这里统一改用 `/info`——
     * 它是公开的（无认证器时也开放），字段足够展示监听与连接情况。
     */
    fun fetch(): Snapshot {
        val body = httpGet("/info") ?: return Snapshot(error = "未连接")
        return parse(body)
    }

    /**
     * 代理是否在运行。
     *
     * 判据是管理端口能否连上，而**不是**读 `/proc/<pid>`：
     * Android 10+ 的 `/proc` 做了隔离，app 即使拿到正确 pid 也未必能
     * 访问那个目录（实测 pid 文件存在且进程活着，`/proc/<pid>` 仍不可见）。
     * 端口探测同时顺带验证了管理接口可用，一次搞定两件事。
     */
    fun isRunning(): Boolean = try {
        java.net.Socket().use { s ->
            s.connect(java.net.InetSocketAddress("127.0.0.1", ADMIN_PORT), 500)
            true
        }
    } catch (e: Exception) {
        false
    }

    private fun httpGet(path: String): String? = try {
        val conn = (URL("http://127.0.0.1:$ADMIN_PORT$path").openConnection() as HttpURLConnection).apply {
            connectTimeout = TIMEOUT_MS
            readTimeout = TIMEOUT_MS
            requestMethod = "GET"
        }
        try {
            val code = conn.responseCode
            if (code != 200) {
                android.util.Log.w("ProxyStats", "GET $path -> HTTP $code")
                null
            } else conn.inputStream.bufferedReader().use { it.readText() }
        } finally {
            conn.disconnect()
        }
    } catch (e: Exception) {
        // 打日志方便排查（adb logcat | grep ProxyStats）
        android.util.Log.w("ProxyStats", "GET $path 失败: ${e.javaClass.simpleName}: ${e.message}")
        null
    }

    private fun parse(body: String): Snapshot = try {
        val o = JSONObject(body)
        val listeners = mutableListOf<Listener>()
        o.optJSONArray("listeners")?.let { arr ->
            for (i in 0 until arr.length()) {
                val l = arr.getJSONObject(i)
                listeners.add(
                    Listener(
                        protocol = l.optString("protocol"),
                        listener = l.optString("listener"),
                        active = l.optInt("active"),
                        total = l.optLong("total"),
                        bytesIn = l.optLong("bytesIn"),
                        bytesOut = l.optLong("bytesOut"),
                    )
                )
            }
        }
        val tcp = mutableListOf<String>()
        o.optJSONArray("tcp")?.let { arr ->
            for (i in 0 until arr.length()) tcp.add(arr.getString(i))
        }
        val dns = mutableListOf<DnsEntry>()
        o.optJSONArray("dnsCache")?.let { arr ->
            for (i in 0 until arr.length()) {
                val d = arr.getJSONObject(i)
                val ips = mutableListOf<String>()
                d.optJSONArray("ips")?.let { a -> for (j in 0 until a.length()) ips.add(a.getString(j)) }
                dns.add(DnsEntry(d.optString("host"), ips.joinToString(", "), d.optLong("ageSecs")))
            }
        }
        Snapshot(
            ok = true,
            version = o.optString("version"),
            listeners = listeners,
            tcpRules = tcp,
            dns = dns,
        )
    } catch (e: Exception) {
        Snapshot(error = "解析失败: ${e.message}")
    }

    // ---------------------------------------------------------------- 数据结构

    data class Snapshot(
        val ok: Boolean = false,
        val error: String = "",
        val version: String = "",
        val listeners: List<Listener> = emptyList(),
        val tcpRules: List<String> = emptyList(),
        val dns: List<DnsEntry> = emptyList(),
    )

    data class Listener(
        val protocol: String,
        val listener: String,
        val active: Int,
        val total: Long,
        val bytesIn: Long,
        val bytesOut: Long,
    )

    data class DnsEntry(val host: String, val ips: String, val age: Long)

    /** 字节数转可读字符串 */
    fun humanBytes(n: Long): String = when {
        n < 1024 -> "$n B"
        n < 1024 * 1024 -> String.format("%.1f KB", n / 1024.0)
        n < 1024L * 1024 * 1024 -> String.format("%.1f MB", n / 1024.0 / 1024)
        else -> String.format("%.2f GB", n / 1024.0 / 1024 / 1024)
    }
}
