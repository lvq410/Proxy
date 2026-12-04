// Release 下不弹控制台窗口（GUI 是主入口）。
//
// 代价：--agent / --check 这些命令行模式的输出也会看不到。
// 因此代理模式写日志文件，需要看输出时用 debug 构建，或看 logs/proxy.log。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! 程序入口。
//!
//! 启动顺序与原 Spring Boot 版一致：读配置 -> 校验 -> 起日志 -> 起各代理
//! -> 起管理界面 -> 监听配置变更。配置非法时直接退出，避免“配置写错但
//! 启动成功”的静默失效。

mod admin;
mod app;
mod auth;
mod config;
// GUI 只在桌面平台且启用 gui feature 时编译。
// Android 走 Kotlin 壳，不需要这套。
#[cfg(all(feature = "gui", not(target_os = "android")))]
mod gui;
mod dns;
mod logging;
mod metrics;
mod net;
mod protocol;
mod services;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tracing_subscriber::filter::EnvFilter;
use tracing_subscriber::fmt;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use crate::app::Shared;
use crate::config::Config;
use crate::logging::LogControl;
use crate::services::http::HttpService;
use crate::services::intranet::IntranetService;
use crate::services::pws::PwsService;
use crate::services::socks5::Socks5Service;
use crate::services::tcp::TcpService;

/// 各协议服务的集合，配置热更新时整组重新应用。
struct Services {
    tcp: TcpService,
    socks5: Socks5Service,
    http: HttpService,
    pws: PwsService,
    intranet: IntranetService,
}

impl Services {
    fn new() -> Self {
        Self {
            tcp: TcpService::new(),
            socks5: Socks5Service::new(),
            http: HttpService::new(),
            pws: PwsService::new(),
            intranet: IntranetService::new(),
        }
    }

    fn apply(&mut self, cfg: &Config, shared: Arc<Shared>) {
        self.tcp.apply(cfg, shared.clone());
        self.socks5.apply(cfg, shared.clone());
        self.http.apply(cfg, shared.clone());
        self.pws.apply(cfg, shared.clone());
        self.intranet.apply(cfg, shared);
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();

    // 单一可执行文件的双模式分发。
    //
    // 不带参数（或只有配置文件路径）→ 启动 GUI；带 `--agent` → 跑代理本体。
    // 这样只有一个 exe：
    //   proxy.exe              打开界面（默认，双击即用）
    //   proxy.exe --agent [cfg] 作为代理进程被 GUI 拉起
    //
    // 兼容性：`proxy.exe <cfg>` 这种"只给配置文件"的老用法仍然有效——
    // 它会进 GUI 并用该配置。而 `--check` / `-h` / `-V` 等仍是本体的命令行模式，
    // 因为它们本来就是给终端/脚本用的，不需要 GUI。
    let is_agent = args.iter().skip(1).any(|a| a == "--agent");
    let is_cli = args.iter().skip(1).any(|a| {
        matches!(a.as_str(), "-h" | "--help" | "-V" | "--version" | "--check" | "--check-config")
    });

    if !is_agent && !is_cli {
        // 默认进 GUI
        match run_gui() {
            Ok(()) => return,
            Err(e) => {
                eprintln!("[ERROR] 图形界面启动失败: {e}");
                eprintln!("提示：无图形环境时可用 `proxy --agent <配置>` 直接跑代理");
                std::process::exit(1);
            }
        }
    }

    // 去掉 --agent，剩下的按原来的参数语义处理
    let rest: Vec<String> = args
        .iter()
        .skip(1)
        // 去掉所有开关（--agent / --check 等），只留位置参数（配置文件路径）
        .filter(|a| !a.starts_with('-'))
        .cloned()
        .collect();

    // 模式判断要用原始参数（含开关），不能用 rest——rest 已经把开关过滤掉了，
    // 拿它 match 永远匹配不到 --check。
    let mode = args.iter().skip(1).find(|a| a.starts_with('-')).cloned();
    if let Some(arg) = mode.as_deref() {
        match arg {
            "-h" | "--help" => {
                println!(
                    "proxy {}\n\n用法: proxy [配置文件]\n\n未指定时依次尝试 config/application.yml、application.yml",
                    env!("CARGO_PKG_VERSION")
                );
                return;
            }
            "-V" | "--version" => {
                println!("proxy {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            // 只解析并校验配置，不启动任何监听。上线前/改配置后自查用
            "--check" | "--check-config" => {
                // 必须用 `rest`（已过滤掉 --agent/--check 等开关），
                // 否则传进来的路径会被忽略、永远校验默认配置。
                // GUI 的"校验"按钮调的就是这个命令，漏了会导致校验错的文件。
                let path = resolve_config_path(rest.first().map(|s| s.as_str()));
                match load_config(&path).and_then(|c| {
                    c.validate()?;
                    Ok(c)
                }) {
                    Ok(cfg) => {
                        println!("配置可用: {}", path.display());
                        println!("  管理端口: {}:{}", cfg.admin_host(), cfg.admin_port());
                        println!(
                            "  tcp: {}  socks5: {}  http: {}  pws: {}  intranet: {}",
                            cfg.tcp.len(),
                            cfg.socks5.len(),
                            cfg.http.len(),
                            cfg.pws.len(),
                            cfg.intranet.len()
                        );
                        for t in &cfg.tcp {
                            println!(
                                "  tcp {}:{} -> {}{}",
                                t.host.as_deref().unwrap_or("*"),
                                t.port,
                                t.target,
                                match &t.proxy {
                                    Some(p) => format!(" via {p}"),
                                    None => String::new(),
                                }
                            );
                        }
                        return;
                    }
                    Err(e) => {
                        eprintln!("配置不可用 {}: {e}", path.display());
                        std::process::exit(2);
                    }
                }
            }
            _ => {}
        }
    }

    let config_path = resolve_config_path(rest.first().map(|s| s.as_str()));
    let cfg = match load_config(&config_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[ERROR] 配置加载失败 {}: {e}", config_path.display());
            std::process::exit(1);
        }
    };
    if let Err(e) = cfg.validate() {
        eprintln!("[ERROR] 配置校验失败: {e}");
        std::process::exit(1);
    }

    let logs = init_logging(&cfg);
    write_pid_file();

    tracing::info!(
        "proxy {} 启动中，配置文件 {}",
        env!("CARGO_PKG_VERSION"),
        config_path.display()
    );

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("[ERROR] tokio runtime 创建失败: {e}");
            remove_pid_file();
            std::process::exit(1);
        }
    };

    rt.block_on(run(cfg, config_path, logs));

    remove_pid_file();
    tracing::info!("proxy 已退出");
}

async fn run(cfg: Config, config_path: PathBuf, logs: Arc<LogControl>) {
    let shared = Shared::new(cfg.clone());
    shared.auth.reload(&cfg.auth);

    let mut services = Services::new();
    services.apply(&cfg, shared.clone());

    if cfg.admin.enabled {
        let s = shared.clone();
        let l = logs.clone();
        // 命里管道不占端口；只有配了本地 token 认证器才额外开 TCP，
        // 因为 /author/ 用户管理页是给浏览器用的，浏览器连不了命名管道。
        let legacy_port = if cfg.needs_tcp_admin() {
            Some(cfg.admin_port())
        } else {
            None
        };
        // 原项目用 server.address 把管理端口限制在本机，这里沿用
        let host = cfg.admin_host();
        tokio::spawn(async move { admin::serve(s, l, &host, legacy_port).await });
    } else {
        tracing::info!("管理通道已关闭 (admin.enabled=false)");
    }

    let mut last_mtime = mtime(&config_path);
    let mut shutdown = Box::pin(shutdown_signal());

    loop {
        tokio::select! {
            _ = &mut shutdown => {
                tracing::info!("收到退出信号，正在停止");
                break;
            }
            _ = tokio::time::sleep(Duration::from_secs(1)) => {
                let now = mtime(&config_path);
                if now == last_mtime {
                    continue;
                }
                // 配置写入可能不是原子的，稍等再读，避免读到半个文件
                tokio::time::sleep(Duration::from_millis(200)).await;
                last_mtime = mtime(&config_path);

                match load_config(&config_path) {
                    Ok(new_cfg) => match new_cfg.validate() {
                        Ok(()) => {
                            tracing::info!("配置变更，重新加载");
                            shared.replace_config(new_cfg.clone());
                            shared.auth.reload(&new_cfg.auth);
                            services.apply(&new_cfg, shared.clone());
                        }
                        Err(e) => tracing::error!("配置校验失败，保留原配置: {e}"),
                    },
                    Err(e) => tracing::error!("配置解析失败，保留原配置: {e}"),
                }
            }
        }
    }
}

// ---------------------------------------------------------------- 配置

fn resolve_config_path(explicit: Option<&str>) -> PathBuf {
    // 显式传入的路径优先（来自命令行，已去掉 --agent 等开关）
    if let Some(arg) = explicit {
        return PathBuf::from(arg);
    }
    for candidate in [
        "config/application.yml",
        "config/application.yaml",
        "application.yml",
        "application.yaml",
    ] {
        let p = Path::new(candidate);
        if p.exists() {
            return p.to_path_buf();
        }
    }
    PathBuf::from("config/application.yml")
}

fn load_config(path: &Path) -> Result<Config, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("读取失败: {e}"))?;
    // 走带占位符展开的解析，兼容原 Spring 配置里的 `${proxy_server}` 写法
    config::parse_str(&text)
}

fn mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

// ---------------------------------------------------------------- 日志

fn init_logging(cfg: &Config) -> Arc<LogControl> {
    let level = cfg.log_level();
    let (filter_layer, handle) = tracing_subscriber::reload::Layer::new(EnvFilter::new(&level));
    let base = tracing_subscriber::registry().with(filter_layer);

    // 控制台与文件双写，与原 logback 的 CONSOLE + FILE 双 appender 一致
    let console = fmt::layer().with_writer(std::io::stdout);
    let mut guard = None;

    match cfg.log_file() {
        Some(path) => {
            let roll = cfg.log_roll_config();
            match logging::RollingWriter::new(path, roll.clone()) {
                Ok(writer) => {
                    // 用后台线程落盘，避免慢磁盘阻塞代理主路径
                    let (non_blocking, g) = tracing_appender::non_blocking(writer);
                    guard = Some(g);
                    base.with(console)
                        .with(fmt::layer().with_ansi(false).with_writer(non_blocking))
                        .init();
                    eprintln!(
                        "[INFO] 日志文件: {}（按天 + 每 {} 滚动，保留最近 {} 个历史文件，超出的删除最老）",
                        path,
                        logging::human_size(roll.max_size),
                        if roll.max_history == 0 {
                            "不限".to_string()
                        } else {
                            roll.max_history.to_string()
                        }
                    );
                }
                Err(e) => {
                    base.with(console).init();
                    eprintln!("[WARN] 日志文件 {path} 初始化失败（{e}），本次仅输出到控制台");
                }
            }
        }
        None => {
            base.with(console).init();
            eprintln!("[WARN] 未配置日志文件，日志仅输出到控制台");
        }
    }

    Arc::new(LogControl::new(handle, level, guard))
}

// ---------------------------------------------------------------- pid 文件

/// 与 Java 版一致，写 `pid` 文件供 stop.sh 使用。
fn write_pid_file() {
    if let Err(e) = std::fs::write("pid", std::process::id().to_string()) {
        eprintln!("[WARN] pid 文件写入失败: {e}");
    }
}

fn remove_pid_file() {
    let _ = std::fs::remove_file("pid");
}

// ---------------------------------------------------------------- 退出信号

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

/// 启动 GUI。未编译 GUI 时返回错误，由 main 打印提示。
#[cfg(all(feature = "gui", not(target_os = "android")))]
fn run_gui() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    gui::run_gui().map_err(|e| format!("eframe: {e}").into())
}

#[cfg(not(all(feature = "gui", not(target_os = "android"))))]
fn run_gui() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    Err("本构建未包含图形界面，请用 `--agent <配置>` 启动代理".into())
}
