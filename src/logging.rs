//! 日志初始化、按大小+时间滚动、动态级别调整。
//!
//! 对应 Java 侧的 `logback.xml` + actuator 的 `/loggers` 端点。
//!
//! 为什么不用 `tracing_appender::rolling`：它只支持纯时间滚动，做不了
//! logback `SizeAndTimeBasedRollingPolicy` 那样的「按天 + 按大小」双条件切分，
//! 更没有「保留 N 个历史文件、超了删最老的」这条。而代理服务是按连接打日志的，
//! 单日流量大时纯按天滚动会让单个文件无限增长，所以这里自己实现。

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use tracing_subscriber::filter::EnvFilter;
use tracing_subscriber::reload;
use tracing_subscriber::Registry;

pub type ReloadHandle = reload::Handle<EnvFilter, Registry>;

/// 运行期日志控制器
pub struct LogControl {
    handle: ReloadHandle,
    current: Mutex<String>,
    /// 非阻塞写入器的守卫：持有期间后台线程存活，Drop 时会把缓冲区刷盘。
    /// 必须保存引用，否则进程退出时最后一批日志会丢。
    _guard: Option<tracing_appender::non_blocking::WorkerGuard>,
}

impl LogControl {
    pub fn new(
        handle: ReloadHandle,
        initial: String,
        guard: Option<tracing_appender::non_blocking::WorkerGuard>,
    ) -> Self {
        Self { handle, current: Mutex::new(initial), _guard: guard }
    }

    pub fn get(&self) -> String {
        self.current.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// 设置过滤器，语法与 tracing 的 `EnvFilter` 一致，
    /// 如 `info`、`debug`、`proxy=debug,info`。
    pub fn set(&self, spec: &str) -> Result<(), String> {
        let spec = spec.trim();
        if spec.is_empty() {
            return Err("日志级别不能为空".into());
        }
        let filter = EnvFilter::try_new(spec).map_err(|e| format!("非法的日志级别 {spec}: {e}"))?;
        self.handle.reload(filter).map_err(|e| format!("日志级别切换失败: {e}"))?;
        *self.current.lock().unwrap_or_else(|e| e.into_inner()) = spec.to_string();
        Ok(())
    }
}

/// 把 `logs/proxy.log` 拆成 (目录, 文件名)。
pub fn split_log_path(path: &str) -> (PathBuf, String) {
    let p = Path::new(path);
    let dir = p
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let name = p
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "proxy.log".to_string());
    (dir, name)
}

// ==================================================================
// 按大小 + 时间的滚动写入器
// ==================================================================

/// 滚动策略参数，对齐 logback 的 `SizeAndTimeBasedRollingPolicy`。
#[derive(Debug, Clone)]
pub struct RollConfig {
    /// 单个文件上限（字节）
    pub max_size: u64,
    /// 保留的历史文件个数；0 表示不限（与 logback 的 maxHistory=0 一致）
    pub max_history: usize,
}

impl Default for RollConfig {
    fn default() -> Self {
        // 与 Java 版 jar 内置配置一致：logging.file.max-size 缺省 10MB，
        // logging.file.max-history: 30
        Self { max_size: 10 * 1024 * 1024, max_history: 30 }
    }
}

struct State {
    dir: PathBuf,
    name: String,
    cfg: RollConfig,
    file: Option<File>,
    /// 当前文件写入的字节数
    written: u64,
    /// 当前文件所属日期，形如 `2026-12-02`
    day: String,
    /// 当天已滚动到的序号，历史文件命名为 `<name>.<day>.<i>.log`
    index: u32,
}

impl State {
    fn current_day() -> String {
        // 不引 chrono，用运行时长 + 纪元换算本地日期过于复杂，
        // 这里直接用本地时间：通过 libc 风格的系统调用不可移植，
        // 因此改用 `SystemTime` 转 UTC 再按东八区偏移（与原 logback 的
        // 定时任务按本地时区滚动一致）。时区偏移取环境变量 TZ_OFFSET，
        // 缺省 +8（项目原部署时区 Asia/Shanghai）。
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let offset: i64 = std::env::var("TZ_OFFSET")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(8);
        let local = secs + offset * 3600;
        let days = local.div_euclid(86400);
        let (y, m, d) = civil_from_days(days);
        format!("{y:04}-{m:02}-{d:02}")
    }

    fn open_current(&mut self) -> io::Result<()> {
        if let Some(f) = self.file.as_mut() {
            f.flush().ok();
        }
        self.file = None;
        let path = self.dir.join(&self.name);
        let f = OpenOptions::new().create(true).append(true).open(&path)?;
        self.written = f.metadata().map(|m| m.len()).unwrap_or(0);
        self.file = Some(f);
        Ok(())
    }

    /// 触发滚动的条件：日期变了，或超过单文件上限
    fn need_rotate(&self) -> bool {
        if self.file.is_none() {
            return true;
        }
        if self.day != Self::current_day() {
            return true;
        }
        self.cfg.max_size > 0 && self.written >= self.cfg.max_size
    }

    /// 把当前文件改名为历史文件，并开启新文件，随后按保留数清理最老的。
    fn rotate(&mut self) -> io::Result<()> {
        // Windows 上不能重命名仍打开的文件，必须先关闭
        if let Some(mut f) = self.file.take() {
            let _ = f.flush();
            drop(f);
        }

        let today = Self::current_day();
        if self.day != today {
            self.day = today;
            self.index = 0;
        }

        let current = self.dir.join(&self.name);
        if current.exists() {
            // 找到当天未被占用的序号
            loop {
                let archived = self.dir.join(format!("{}.{}.{}.log", self.name, self.day, self.index));
                if archived.exists() {
                    self.index += 1;
                    continue;
                }
                // 先 flush 已关闭；rename 失败（被占用等）时放弃本次滚动，
                // 继续写当前文件，不能让日志问题把进程拖垮
                match std::fs::rename(&current, &archived) {
                    Ok(()) => self.index += 1,
                    Err(e) => {
                        eprintln!("[WARN] 日志滚动失败（rename）: {e}");
                        break;
                    }
                }
                break;
            }
        }

        self.open_current()?;
        self.prune();
        Ok(())
    }

    /// 保留最近 `max_history` 个历史文件，超出时删除最老的。
    ///
    /// 历史文件命名：`<name>.<yyyy-MM-dd>.<i>.log`。
    /// 排序键为 (日期, 序号)，与 logback 的清理顺序一致。
    fn prune(&self) {
        if self.cfg.max_history == 0 {
            return;
        }
        let prefix = format!("{}.", self.name);
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(e) => e,
            Err(_) => return,
        };

        let mut archives: Vec<(String, u32, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let fname = entry.file_name().to_string_lossy().to_string();
            if !fname.starts_with(&prefix) || !fname.ends_with(".log") {
                continue;
            }
            // 跳过正在写的当前文件本身
            if fname == self.name {
                continue;
            }
            let stem = fname[prefix.len()..].trim_end_matches(".log");
            // 期望形如 2026-12-02.3
            let Some((day, idx)) = stem.rsplit_once('.') else { continue };
            if day.len() != 10 {
                continue;
            }
            let Ok(idx) = idx.parse::<u32>() else { continue };
            archives.push((day.to_string(), idx, entry.path()));
        }

        if archives.len() <= self.cfg.max_history {
            return;
        }
        archives.sort();
        let remove_count = archives.len() - self.cfg.max_history;
        for (_, _, path) in archives.into_iter().take(remove_count) {
            if let Err(e) = std::fs::remove_file(&path) {
                eprintln!("[WARN] 删除历史日志失败 {}: {e}", path.display());
            }
        }
    }
}

/// 可交给 `tracing_subscriber` 的滚动写入器。
pub struct RollingWriter {
    state: Mutex<State>,
}

impl RollingWriter {
    pub fn new(path: &str, cfg: RollConfig) -> io::Result<Self> {
        let (dir, name) = split_log_path(path);
        std::fs::create_dir_all(&dir)?;
        let mut state = State {
            dir,
            name,
            cfg,
            file: None,
            written: 0,
            day: State::current_day(),
            index: 0,
        };
        // 启动时若当天已有历史文件，序号接着往后排，避免覆盖
        state.index = next_free_index(&state.dir, &state.name, &state.day);
        state.open_current()?;
        Ok(Self { state: Mutex::new(state) })
    }
}

fn next_free_index(dir: &Path, name: &str, day: &str) -> u32 {
    let mut idx = 0u32;
    loop {
        let p = dir.join(format!("{name}.{day}.{idx}.log"));
        if !p.exists() {
            return idx;
        }
        idx += 1;
    }
}

impl Write for RollingWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.need_rotate() {
            st.rotate()?;
        }
        let n = match st.file.as_mut() {
            Some(f) => f.write(buf)?,
            None => return Ok(buf.len()),
        };
        st.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(f) = st.file.as_mut() {
            f.flush()?;
        }
        Ok(())
    }
}

// ==================================================================
// 日期换算（避免为一行功能引入 chrono）
// ==================================================================

/// Howard Hinnant 的 civil_from_days 算法：把纪元天数转成 (年, 月, 日)。
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// 仅供测试：列出某目录下的历史日志文件（按时间正序）
#[cfg(test)]
pub fn list_archives(dir: &Path, name: &str) -> Vec<PathBuf> {
    let prefix = format!("{name}.");
    let mut out: Vec<(String, u32, PathBuf)> = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    for entry in entries.flatten() {
        let fname = entry.file_name().to_string_lossy().to_string();
        if !fname.starts_with(&prefix) || !fname.ends_with(".log") || fname == name {
            continue;
        }
        let stem = fname[prefix.len()..].trim_end_matches(".log");
        let Some((day, idx)) = stem.rsplit_once('.') else { continue };
        if day.len() != 10 {
            continue;
        }
        let Ok(idx) = idx.parse::<u32>() else { continue };
        out.push((day.to_string(), idx, entry.path()));
    }
    out.sort();
    out.into_iter().map(|(_, _, p)| p).collect()
}

/// 历史文件名（仅供测试构造）
#[cfg(test)]
pub fn archive_name(name: &str, day: &str, index: u32) -> String {
    format!("{name}.{day}.{index}.log")
}

/// 字节数转可读字符串，用于启动日志
pub fn human_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * 1024;
    const GB: u64 = 1024 * 1024 * 1024;
    if bytes >= GB {
        format!("{:.1}GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{}MB", bytes / MB)
    } else if bytes >= KB {
        format!("{}KB", bytes / KB)
    } else {
        format!("{bytes}B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn tmp(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!("proxy-log-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    /// 超过单文件上限应滚动出历史文件
    #[test]
    fn rotates_when_size_exceeded() {
        let dir = tmp("size");
        let path = dir.join("proxy.log");
        let mut w = RollingWriter::new(
            path.to_str().unwrap(),
            RollConfig { max_size: 100, max_history: 0 },
        )
        .unwrap();

        // 写 1KB，按 100 字节上限应产生多个历史文件
        for _ in 0..10 {
            w.write_all(&[b'x'; 100]).unwrap();
        }
        w.flush().unwrap();
        drop(w);

        let archives = list_archives(&dir, "proxy.log");
        assert!(archives.len() >= 5, "应产生多个历史文件，实际 {}", archives.len());
        // 当前文件依然存在且被重新打开
        assert!(path.exists(), "滚动后当前文件应存在");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 超过 max_history 时删除最老的
    #[test]
    fn prunes_oldest_beyond_max_history() {
        let dir = tmp("prune");
        let path = dir.join("proxy.log");
        let mut w = RollingWriter::new(
            path.to_str().unwrap(),
            RollConfig { max_size: 50, max_history: 3 },
        )
        .unwrap();

        for _ in 0..30 {
            w.write_all(&[b'y'; 50]).unwrap();
        }
        w.flush().unwrap();
        drop(w);

        let archives = list_archives(&dir, "proxy.log");
        assert_eq!(archives.len(), 3, "应只保留 3 个历史文件，实际 {}", archives.len());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 跨天时旧的日期文件先被删掉
    #[test]
    fn prune_prefers_oldest_day() {
        let dir = tmp("days");
        let name = "proxy.log";
        for day in ["2020-01-01", "2020-01-02", "2020-01-03"] {
            std::fs::write(dir.join(archive_name(name, day, 0)), b"old").unwrap();
        }
        let path = dir.join(name);
        let mut w = RollingWriter::new(
            path.to_str().unwrap(),
            RollConfig { max_size: 10, max_history: 2 },
        )
        .unwrap();
        // 滚动发生在「写入前发现已超限」，所以需要两次写入才能触发一次滚动
        w.write_all(&[b'z'; 20]).unwrap();
        w.write_all(&[b'z'; 20]).unwrap();
        w.flush().unwrap();
        drop(w);

        let archives = list_archives(&dir, name);
        let names: Vec<String> = archives
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert!(!names.iter().any(|n| n.contains("2020-01-01")), "最老的那天应被删除: {names:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 用真实部署配置验证 `logging.file` 字符串与 `logging.file.max-history` 可共存
    #[test]
    fn dotted_logging_file_keeps_path_and_history() {
        let yaml = r#"
logging:
  file: logs/proxy.log
  file.max-size: 10MB
  file.max-history: 30
  level:
    ROOT: info
"#;
        let cfg = crate::config::parse_str(yaml).unwrap();
        assert_eq!(cfg.log_file(), Some("logs/proxy.log"));
        assert_eq!(cfg.log_level(), "info");
        let roll = cfg.log_roll_config();
        assert_eq!(roll.max_history, 30);
        assert_eq!(roll.max_size, 10 * 1024 * 1024);
    }

    /// 大小单位解析
    #[test]
    fn parse_size_units() {
        assert_eq!(crate::config::parse_size("10MB"), Some(10 * 1024 * 1024));
        assert_eq!(crate::config::parse_size("512kb"), Some(512 * 1024));
        assert_eq!(crate::config::parse_size("1GB"), Some(1024 * 1024 * 1024));
        assert_eq!(crate::config::parse_size("2048"), Some(2048));
        assert_eq!(crate::config::parse_size(""), None);
    }

    /// 缺省值应与 Java 版 jar 内置配置一致
    #[test]
    fn defaults_match_java_builtin() {
        let cfg = crate::config::parse_str("maxIdleTime: 1000\n").unwrap();
        assert_eq!(cfg.log_file(), Some("logs/proxy.log"), "应默认写文件");
        let roll = cfg.log_roll_config();
        assert_eq!(roll.max_size, 10 * 1024 * 1024);
        assert_eq!(roll.max_history, 30);
    }

    /// 日期换算正确性（对齐系统日期）
    #[test]
    fn civil_date_is_sane() {
        let (y, m, d) = civil_from_days(20_789);
        assert_eq!((y, m, d), (2026, 12, 2));
    }
}

#[cfg(test)]
mod config_edge_tests {
    /// 只配了滚动参数、没配路径时，必须回退到默认路径，
    /// 否则日志会静默变成只输出控制台（真机上踩过）
    #[test]
    fn roll_only_config_falls_back_to_default_path() {
        let yaml = "logging.file.max-size: 20KB\nlogging.file.max-history: 3\n";
        let cfg = crate::config::parse_str(yaml).unwrap();
        assert_eq!(cfg.log_file(), Some("logs/proxy.log"));
        let roll = cfg.log_roll_config();
        assert_eq!(roll.max_history, 3);
        assert_eq!(roll.max_size, 20 * 1024);
    }

    /// 显式写空路径也回退默认
    #[test]
    fn empty_path_falls_back_to_default() {
        let cfg = crate::config::parse_str("logging:\n  file: ''\n").unwrap();
        assert_eq!(cfg.log_file(), Some("logs/proxy.log"));
    }
}
