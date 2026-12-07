package com.lv.proxy

import android.content.Context
import androidx.appcompat.app.AppCompatDelegate

/**
 * App 的持久化设置。
 *
 * 用最朴素的 SharedPreferences，不引入 DataStore：
 * 这里只有寥寥几个字段，引入协程/Flow 反而增加壳子的复杂度。
 */
class Settings(ctx: Context) {

    private val sp = ctx.getSharedPreferences("proxy_settings", Context.MODE_PRIVATE)

    /**
     * 配置文件路径。
     *
     * 默认指向原 Termux 部署那份，方便从旧方案平滑切换；
     * 用户可以在 UI 里改成任意路径（例如从文件选择器挑一个）。
     */
    var configPath: String
        get() = sp.getString(KEY_CONFIG_PATH, DEFAULT_CONFIG_PATH) ?: DEFAULT_CONFIG_PATH
        set(value) = sp.edit().putString(KEY_CONFIG_PATH, value).apply()

    /** 是否在打开 App 时自动启动代理 */
    var autoStart: Boolean
        get() = sp.getBoolean(KEY_AUTO_START, false)
        set(value) = sp.edit().putBoolean(KEY_AUTO_START, value).apply()

    /** 进程异常退出后自动拉起（等价原 keepalive.sh） */
    var keepAlive: Boolean
        get() = sp.getBoolean(KEY_KEEP_ALIVE, true)
        set(value) = sp.edit().putBoolean(KEY_KEEP_ALIVE, value).apply()

    companion object {
        private const val KEY_CONFIG_PATH = "config_path"
        private const val KEY_AUTO_START = "auto_start"
        private const val KEY_KEEP_ALIVE = "keep_alive"

        /** 原 Termux 部署的配置位置 */
        const val DEFAULT_CONFIG_PATH = "/storage/emulated/0/lv/proxy/config/application.yml"
    }
}
