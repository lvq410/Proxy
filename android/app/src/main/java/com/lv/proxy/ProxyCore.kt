package com.lv.proxy

import android.content.Context
import java.io.File
import java.util.concurrent.TimeUnit

/**
 * 代理进程的生命周期管理。
 *
 * 设计要点：
 * 1. 二进制放在 assets 里，首次启动时复制到 `filesDir/bin/proxy` 并 chmod 755。
 *    不能直接放 /storage/emulated/0 —— 那是 noexec 挂载，执行会 Permission denied；
 *    而 /data 没有 noexec，app 私有目录可以正常 exec。
 * 2. 配置文件路径由 UI 配置（Settings），默认指向原 Termux 部署那份，
 *    也可以是任意可由 app 读到的路径；路径不可用时回退到内置模板。
 * 3. 工作目录设为 `filesDir`，pid / logs 都落在 app 私有目录，
 *    不污染共享存储（Android 11+ 对 sdcard 写入有限制）。
 */
object ProxyCore {

    const val BIN_NAME = "proxy"
    /**
     * 打进 jniLibs 的二进制文件名。
     *
     * 为什么要伪装成 .so：Android 10+ 禁止从 app 私有目录执行原生代码
     * （/data/user/0/<pkg>/files 属于 W^X 受限区域，exec 会 EACCES）。
     * 唯一允许执行的位置是安装时由 PackageManager 解出的 nativeLibraryDir，
     * 而那里的文件必须匹配 lib*.so。它其实是个可执行 ELF，不是共享库，
     * 但系统只关心路径与命名，不会去 dlopen 它。
     */
    const val LIB_NAME = "libproxy_bin.so"
    const val NOTIFY_ID = 1001

    /**
     * 可执行文件路径：优先用 nativeLibraryDir 里那份。
     *
     * assets 方案在这里行不通，保留为兜底只是为了在没有 native lib 的
     * 极老系统上还能提示用户（那种情况下会直接看到 Permission denied 日志）。
     */
    fun binFile(ctx: Context): File {
        val native = File(ctx.applicationInfo.nativeLibraryDir, LIB_NAME)
        return if (native.exists()) native else File(File(ctx.filesDir, "bin"), BIN_NAME)
    }

    /** 工作目录：pid、logs 都落在这里 */
    fun workDir(ctx: Context): File = ctx.filesDir

    /**
     * 日志文件。
     *
     * 放在外部可读目录（Android/data/<pkg>/files/logs），
     * 这样即使 release 包不可调试、`run-as` 用不了，也能用 adb 或文件管理器
     * 直接看到日志——排查启动失败时这一步很关键。
     *
     * 注意：Android/data 挂在 f2fs 而非 FUSE 的 noexec 路径下，
     * 但这里只写文件不执行，不受影响。
     */
    fun logFile(ctx: Context): File {
        val ext = ctx.getExternalFilesDir(null)
        val base = ext ?: ctx.filesDir
        return File(File(base, "logs"), "proxy.log")
    }

    /** 内置模板配置的落地路径 */
    fun builtinConfig(ctx: Context): File =
        File(File(ctx.filesDir, "config"), "application.yml")

    /**
     * 确认二进制可用。
     *
     * 正常情况下它就在 nativeLibraryDir 里（由安装过程解出并带可执行位），
     * 无需复制。只有拿不到时才回退到 assets 释放——那条路在新系统上
     * 会因 W^X 被拒绝执行，因此日志里要给出明确提示。
     */
    fun ensureBinary(ctx: Context): File {
        val native = File(ctx.applicationInfo.nativeLibraryDir, LIB_NAME)
        if (native.exists()) {
            native.setExecutable(true, false)
            return native
        }

        val target = File(File(ctx.filesDir, "bin"), BIN_NAME)
        target.parentFile?.mkdirs()
        val assetLen = runCatching {
            ctx.assets.open("bin/arm64-v8a/$BIN_NAME").use { it.available().toLong() }
        }.getOrDefault(0L)
        if (!target.exists() || target.length() != assetLen) {
            runCatching {
                ctx.assets.open("bin/arm64-v8a/$BIN_NAME").use { input ->
                    target.outputStream().use { output -> input.copyTo(output) }
                }
            }
        }
        target.setExecutable(true, false)
        target.setReadable(true, false)
        return target
    }

    /**
     * 确定最终使用的配置路径。
     *
     * 顺序：
     * 1. UI 里配置的路径（Settings.configPath），前提是存在且可读；
     * 2. 内置模板（首次从 assets 复制到 filesDir）。
     *
     * 返回 Pair(路径, 是否用了内置回退)，UI 可以据此提示用户。
     */
    fun resolveConfig(ctx: Context, configuredPath: String?): Pair<String, Boolean> {
        val custom = configuredPath?.trim().orEmpty()
        if (custom.isNotEmpty()) {
            val f = File(custom)
            if (f.exists() && f.canRead()) {
                return f.absolutePath to false
            }
        }

        val local = builtinConfig(ctx)
        if (!local.exists()) {
            local.parentFile?.mkdirs()
            ctx.assets.open("config/application.yml").use { input ->
                local.outputStream().use { output -> input.copyTo(output) }
            }
        }
        return local.absolutePath to true
    }

    /**
     * 启动进程。
     *
     * @param configPath 已经解析好的配置绝对路径
     * @param onExit 进程退出回调（退出码）
     */
    fun start(ctx: Context, configPath: String, onExit: (Int) -> Unit): Process {
        val bin = ensureBinary(ctx)
        val work = workDir(ctx)
        work.mkdirs()

        val log = logFile(ctx).also { it.parentFile?.mkdirs() }

        // **必须带 --agent**：不带参数会进 GUI 模式，而安卓版是无头运行，
        // 会直接报"本构建未包含图形界面"并退出（exit code 1）。
        val pb = ProcessBuilder(bin.absolutePath, "--agent", configPath)
            .directory(work)
            .redirectErrorStream(true)
            .redirectOutput(ProcessBuilder.Redirect.appendTo(log))

        // 启动前先记一行，便于区分「二进制根本没跑起来」与「跑起来后自己退出」
        runCatching {
            log.appendText(
                "\n=== ${java.text.SimpleDateFormat("yyyy-MM-dd HH:mm:ss", java.util.Locale.US).format(java.util.Date())}" +
                    " 启动: ${bin.absolutePath} $configPath\n"
            )
        }

        return try {
            val process = pb.start()
            Thread {
                val code = runCatching { process.waitFor() }.getOrDefault(-1)
                runCatching {
                    log.appendText("=== 进程退出，code=$code\n")
                }
                onExit(code)
            }.apply { isDaemon = true }.start()
            process
        } catch (e: Exception) {
            runCatching {
                log.appendText("=== 启动失败: ${e.javaClass.simpleName}: ${e.message}\n")
            }
            throw e
        }
    }

    /** 读取 pid 文件（与原有 stop.sh 机制保持一致） */
    fun readPid(ctx: Context): Int? {
        val f = File(workDir(ctx), "pid")
        if (!f.exists()) return null
        return runCatching { f.readText().trim().toInt() }.getOrNull()
    }

    /**
     * pid 对应的进程是否存活。
     *
     * 直接读 /proc 而不是 `sh -c kill -0`：部分系统镜像（尤其国产 ROM）
     * 没有 /system/bin/sh，调 shell 会失败；/proc 是内核提供的，恒在。
     */
    fun isRunning(pid: Int?): Boolean {
        if (pid == null) return false
        return File("/proc/$pid").exists()
    }

    /**
     * 校验一份配置能否被本程序接受。
     *
     * 直接跑 `proxy --check <path>`：不启动任何监听，只解析与校验，
     * 退出码 0 表示可用。这样 UI 能在保存前给出确定的结论，
     * 而不是等启动失败才发现配置写错。
     */
    fun checkConfig(ctx: Context, path: String): CheckResult {
        val bin = ensureBinary(ctx)
        return runCatching {
            val p = ProcessBuilder(bin.absolutePath, "--check", path)
                .directory(workDir(ctx))
                .redirectErrorStream(true)
                .start()
            val output = p.inputStream.bufferedReader().use { it.readText() }
            val finished = p.waitFor(15, TimeUnit.SECONDS)
            if (!finished) {
                p.destroyForcibly()
                return@runCatching CheckResult(false, "校验超时（15s）")
            }
            // 退出码 0 表示可用；2 表示配置不可用；其余为其它失败
            if (p.exitValue() == 0) CheckResult(true, output.trim())
            else CheckResult(false, output.trim().ifEmpty { "退出码 ${p.exitValue()}" })
        }.getOrElse { CheckResult(false, "执行校验失败: ${it.message}") }
    }

    data class CheckResult(val ok: Boolean, val message: String)

    /** 读取日志尾部若干行，供 UI 展示 */
    fun tailLog(ctx: Context, maxLines: Int = 200): String {
        val f = logFile(ctx)
        if (!f.exists()) return "（暂无日志）"
        return runCatching {
            val lines = f.readLines()
            val from = (lines.size - maxLines).coerceAtLeast(0)
            lines.subList(from, lines.size).joinToString("\n")
        }.getOrDefault("（读取日志失败）")
    }

    fun clearLog(ctx: Context) {
        runCatching { logFile(ctx).writeText("") }
    }
}
