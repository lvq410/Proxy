//! PC 端图形界面。
//!
//! 与代理本体编译进**同一个可执行文件**，运行在不同进程：
//! - `proxy.exe`（无参数）→ 本模块，GUI；
//! - `proxy.exe --agent` → 代理本体。
//!
//! 为什么仍是两个进程：GUI 依赖 GPU，崩溃/死锁都可能发生，
//! 而代理是保命通道不能跟着死。单文件只是分发形态，不是运行形态。


pub(crate) mod admin_client;



use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;
use serde_json::Value;

/// 后台线程轮询间隔
const POLL: Duration = Duration::from_millis(1000);

/// 启动图形界面。由 crate 根按参数分发后调用。
pub fn run_gui() -> eframe::Result<()> {
    // 窗口图标用与托盘、Android 端相同的图形。
    // 不设的话 eframe 会用内置占位图标（看起来像个 "e"），
    // 和托盘图标对不上，容易让人以为是两个程序。
    let icon = egui::IconData {
        rgba: make_icon_rgba(),
        width: 32,
        height: 32,
    };

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Proxy")
            .with_inner_size([900.0, 640.0])
            .with_min_inner_size([720.0, 480.0])
            .with_icon(icon)
            .with_taskbar(true)
            // 只保留关闭按钮，禁用最小化与最大化。
            //
            // 理由：这个窗口要么开着、要么关掉（关掉即隐藏到托盘），
            // 没有"最小化成一个图标"这种中间状态需要。
            // 顺带绕开一个麻烦：egui 在窗口最小化后不再产生帧，
            // "检测到最小化就隐藏到托盘"的代码根本执行不到，
            // 想支持它就得在托盘线程里轮询原生窗口尺寸——不值得。
            .with_minimize_button(false)
            .with_maximize_button(false),
        ..Default::default()
    };

    eframe::run_native(
        "proxy",
        options,
        Box::new(|cc| Ok(Box::new(App::new(cc)))),
    )
}

// ==================================================================
// 数据模型
// ==================================================================

#[derive(Default, Clone)]
struct Listener {
    protocol: String,
    listener: String,
    total: u64,
    active: i64,
    bytes_in: u64,
    bytes_out: u64,
}

#[derive(Default, Clone)]
struct DnsEntry {
    host: String,
    ips: String,
    age: u64,
}

#[derive(Default, Clone)]
struct Snapshot {
    ok: bool,
    error: String,
    version: String,
    max_idle: u64,
    tcp_rules: Vec<String>,
    socks5: Vec<u16>,
    http: Vec<u16>,
    pws: Vec<u16>,
    intranet: usize,
    listeners: Vec<Listener>,
    dns: Vec<DnsEntry>,
    /// 拉取成功的时刻
    at: Option<Instant>,
}

/// 后台线程与 UI 线程之间共享的通道
struct Shared {
    snap: Mutex<Snapshot>,
    /// 后台线程回写的状态消息（如"DNS 缓存已清空"），UI 帧循环里取走显示
    message: Mutex<Option<String>>,
}

/// UI 线程投给后台线程的命令。
///
/// 为什么不在按钮回调里直接发请求：那样会阻塞 UI 线程（管道请求可能耗时）。
enum UiCommand {
    ClearDns,
}

impl Shared {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            snap: Mutex::new(Snapshot::default()),
            message: Mutex::new(None),
        })
    }
    fn set_snapshot(&self, s: Snapshot) {
        *self.snap.lock().unwrap_or_else(|e| e.into_inner()) = s;
    }
    fn set_message(&self, m: String) {
        *self.message.lock().unwrap_or_else(|e| e.into_inner()) = Some(m);
    }
    fn take_message(&self) -> Option<String> {
        self.message.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
    fn snapshot(&self) -> Snapshot {
        self.snap.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

// ==================================================================
// 应用
// ==================================================================

struct App {
    shared: Arc<Shared>,
    /// 当前选中的配置文件
    config_path: String,
    /// 投递命令给后台线程
    cmd_tx: std::sync::mpsc::Sender<UiCommand>,
    /// 用户从托盘菜单选了「退出」：此时放行关闭，并停掉代理
    quitting: bool,
    /// 窗口是否处于「用户可见」状态（最小化/隐藏后为 false）
    visible: bool,
    tray: Option<tray_icon::TrayIcon>,
    /// 托盘线程与帧循环之间的信号
    tray_signal: Arc<TraySignal>,
    /// 底部临时提示：文本 + 过期时刻。到期自动消失，避免一句提示永久挂在那里。
    status_msg: Option<(String, Instant)>,
    /// 启动阶段就因为配置问题失败时的原因。
    /// 有值时「未连接」的提示改用它，避免把"连不上"这种症状当原因展示。
    startup_error: Option<String>,
    /// 模态错误对话框：(标题, 详情)。
    ///
    /// 配置加载/校验失败这类问题必须让用户看见——底部提示 5 秒就消失，
    /// 很容易被忽略，而用户会误以为"点完就生效了"。
    error_dialog: Option<(String, String)>,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        install_chinese_font(&cc.egui_ctx);

        // 找配置文件：优先当前目录的 config/application.yml
        let initial = find_default_config();

        let shared = Shared::new();
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        start_poller(shared.clone(), cmd_rx);

        let tray = build_tray(&cc.egui_ctx);

        // 托盘事件必须由常驻线程消费：窗口最小化后 eframe 停止渲染，
        // update() 不再被调用，放在那里消费会导致点托盘毫无反应。
        let tray_signal = Arc::new(TraySignal::default());
        spawn_tray_listener(tray_signal.clone(), cc.egui_ctx.clone());

        let mut app = Self {
            shared,
            config_path: initial.display().to_string(),
            cmd_tx,
            quitting: false,
            visible: true,
            tray,
            tray_signal,
            status_msg: None,
            startup_error: None,
            error_dialog: None,
        };

        // 打开界面就确保代理在跑：没跑就拉起来。
        // 放在后台线程做（启动代理 + 等就绪可能要几秒），
        // 否则窗口会白屏卡住。
        if !proxy_running() {
            let cfg = PathBuf::from(&app.config_path);

            // 启动前先校验配置。
            //
            // 不校验的话，配置非法时代理进程会立刻退出，界面只能报
            // "连不上管理通道"——这是症状不是原因，用户根本看不出
            // 是配置文件写错了（实测踩过）。这里直接给出根因。
            if let Err(e) = app.validate_config(&cfg) {
                app.show_error(
                    "配置无法加载",
                    format!(
                        "配置文件：
{}

错误详情：
{}",
                        cfg.display(),
                        e
                    ),
                );
                app.startup_error = Some(e);
            } else {
                app.toast("正在启动代理…");
                // 结果必须回写到共享状态，UI 帧循环里取走显示。
                // 只 eprintln 是不够的：release 版是无控制台窗口的，那行输出根本看不到，
                // 状态栏就会永远停在"正在启动代理…"（已踩过）。
                let shared_for_msg = app.shared.clone();
                std::thread::spawn(move || {
                    let msg = match start_proxy_if_needed(&cfg) {
                        Ok(m) => m,
                        Err(e) => format!("自动启动代理失败: {e}"),
                    };
                    eprintln!("[ui] {msg}");
                    shared_for_msg.set_message(msg);
                });
            }
        }

        app
    }

    /// 显示一条临时提示（默认 5 秒后自动消失）。
    fn toast(&mut self, msg: impl Into<String>) {
        self.status_msg = Some((msg.into(), Instant::now() + Duration::from_secs(5)));
    }

    /// 应用新的配置文件：停掉旧代理进程，用新路径启动新的。
    ///
    /// 为什么必须重启：代理在启动时固定了配置路径，换文件它自己不知道。
    /// （同一路径下内容变化则不需要重启——代理会按 mtime 自动热重载。）
    fn apply_config(&mut self) {
        let path = PathBuf::from(&self.config_path);
        if !path.exists() {
            self.toast(format!("配置文件不存在: {}", self.config_path));
            return;
        }

        // 先校验配置，避免用一个坏配置把正在跑的服务停掉
        if let Err(e) = self.validate_config(&path) {
            self.show_error(
                "配置无法加载",
                format!(
                    "配置文件：
{}

错误详情：
{}",
                    path.display(),
                    e
                ),
            );
            return;
        }

        match restart_proxy(&path) {
            Ok(msg) => self.toast(msg),
            Err(e) => self.show_error(
                "重启代理失败",
                format!("配置文件：
{}

{}", path.display(), e),
            ),
        }
    }

    /// 绘制模态错误对话框。
    ///
    /// 用 `Modal` 而不是 `Window`：后者可以被拖到主窗口外面，
    /// 也可以被主界面盖住，用户在那种状态下很难理解"为什么操作没反应"。
    fn error_dialog_ui(&mut self, ctx: &egui::Context) {
        let Some((title, detail)) = self.error_dialog.clone() else {
            return;
        };

        egui::Modal::new(egui::Id::new("error_dialog")).show(ctx, |ui| {
            ui.set_width(520.0);
            ui.heading(
                egui::RichText::new(&title)
                    .color(egui::Color32::from_rgb(200, 70, 70)),
            );
            ui.add_space(8.0);

            // 详情用可滚动只读区域：配置解析错误可能很长（含行号、yaml 片段）
            egui::ScrollArea::vertical()
                .max_height(260.0)
                .show(ui, |ui| {
                    ui.add(
                        egui::TextEdit::multiline(&mut detail.as_str())
                            .desired_width(f32::INFINITY)
                            .font(egui::TextStyle::Monospace)
                            .interactive(false),
                    );
                });

            ui.add_space(10.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("知道了").clicked() {
                    self.error_dialog = None;
                }
            });
        });
    }

    /// 弹一个必须手动关闭的错误对话框。
    fn show_error(&mut self, title: impl Into<String>, detail: impl Into<String>) {
        self.error_dialog = Some((title.into(), detail.into()));
    }

    /// 用代理自带的 --check 做静态校验（不启动监听）
    fn validate_config(&self, path: &Path) -> Result<(), String> {
        let exe = proxy_exe_path().ok_or("找不到 proxy.exe")?;
        let out = std::process::Command::new(exe)
            .arg("--check")
            .arg(path)
            .output()
            .map_err(|e| format!("执行校验失败: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            let msg = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            Err(if !msg.is_empty() { msg } else { err })
        }
    }

    fn handle_tray(&mut self, ctx: &egui::Context) {
        // 托盘事件不在这里消费，而是由独立线程处理（见 spawn_tray_listener）。
        // 原因：窗口最小化后 eframe 会停止渲染，`update()` 不再被调用，
        // 放在这里消费会导致「点托盘完全没反应」。
        // 这里只做本帧需要的收尾：若后台线程置了“恢复”标志，就在本帧执行命令。
        let restore = self.tray_signal.take_restore();
        if restore {
            self.restore_window(ctx);
        }
        let quit = self.tray_signal.take_quit();
        if quit {
            self.quitting = true;
            // 彻底退出：连同代理一起关停。
            // 用户的预期是"只有从托盘菜单退出才真的结束"，所以这里要停代理，
            // 不能只关 UI 让代理变成孤儿进程。
            let stopped = stop_proxy();
            if !stopped {
                eprintln!("[ui] 停止代理失败，仍将退出界面");
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    /// 从托盘恢复窗口。
    ///
    /// 同时发 Minimized(false) 与 Visible(true)：状态可能来自「最小化」，
    /// 也可能来自「隐藏到托盘」，两个都发一遍才能覆盖两种入口。
    /// 隐藏到系统托盘。
    ///
    /// eframe 0.29 有个已知 bug：窗口不可见时 winit 事件循环空转，打满
    /// 一个核（egui issue #7776）。官方在 0.34 通过 PR #7905 修复
    /// （隐藏窗口的重绘节流 + 用 ControlFlow::WaitUntil 代替 Poll）。
    /// 本项目已升到 0.34，因此可以正常用 Visible(false)。
    fn hide_to_tray(&mut self, ctx: &egui::Context) {
        if std::env::var("PROXY_UI_DEBUG").is_ok() {
            eprintln!("[ui] hide_to_tray: 发 Visible(false)");
        }
        self.visible = false;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        if let Some(t) = &self.tray {
            let _ = t.set_tooltip(Some("Proxy（点击恢复）"));
        }
    }

    fn restore_window(&mut self, ctx: &egui::Context) {
        self.visible = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        if let Some(t) = &self.tray {
            let _ = t.set_tooltip(Some("Proxy（点击恢复）"));
        }
    }
}

/// 托盘事件与渲染线程之间的信号。
///
/// 为什么需要它：托盘事件必须由**常驻线程**消费，不能依赖 `update()`；
/// 而真正操作窗口又必须回到 egui 的帧循环里发 ViewportCommand。
/// 所以后台线程只置标志，帧循环里取走并执行。
#[derive(Default)]
struct TraySignal {
    restore: std::sync::atomic::AtomicBool,
    quit: std::sync::atomic::AtomicBool,
}

impl TraySignal {
    fn request_restore(&self) {
        self.restore.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    fn request_quit(&self) {
        self.quit.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    fn take_restore(&self) -> bool {
        self.restore.swap(false, std::sync::atomic::Ordering::SeqCst)
    }
    fn take_quit(&self) -> bool {
        self.quit.swap(false, std::sync::atomic::Ordering::SeqCst)
    }

}

/// 启动常驻线程消费托盘/菜单事件。
///
/// 该线程独立于 eframe 的渲染循环，因此窗口最小化甚至隐藏时依然工作，
/// 这是「点托盘能把窗口叫回来」的前提。
///
/// 关键：恢复窗口直接走 Win32 `ShowWindow`，**不经过 egui 的 ViewportCommand**。
/// 因为窗口最小化后 eframe 停止渲染，`update()` 不再被调用，
/// 我们发的命令没有被处理的机会（实测：托盘事件收到了、标志置了，
/// 但窗口依旧 iconic）。原生调用不受渲染循环影响。
fn spawn_tray_listener(signal: Arc<TraySignal>, ctx: egui::Context) {
    std::thread::spawn(move || {
        let debug = std::env::var("PROXY_UI_DEBUG").is_ok();
        loop {
            let mut acted = false;

            while let Ok(event) = tray_icon::TrayIconEvent::receiver().try_recv() {
                if debug {
                    eprintln!("[tray] {event:?}");
                }
                // 只有左键恢复窗口；双击会连投两次 Up，幂等无害。
                //
                // 右键**不能**恢复窗口：它同时会弹菜单，而恢复窗口会
                // SetForegroundWindow，抢走焦点导致菜单立刻关闭。
                // 表现为"右键后菜单闪一下消失、窗口却冒出来了"（已踩过）。
                // 右键的行为完全交给 tray-icon 的菜单机制，我们只处理
                // 菜单项点击（下面的 MenuEvent）。
                if let tray_icon::TrayIconEvent::Click {
                    button: tray_icon::MouseButton::Left,
                    button_state: tray_icon::MouseButtonState::Up,
                    ..
                } = event
                {
                    signal.request_restore();
                    acted = true;
                }
            }

            while let Ok(event) = tray_icon::menu::MenuEvent::receiver().try_recv() {
                if debug {
                    eprintln!("[menu] {event:?}");
                }
                use tray_icon::menu::MenuId;
                if event.id == MenuId::new("show") {
                    signal.request_restore();
                    acted = true;
                } else if event.id == MenuId::new("quit") {
                    signal.request_quit();
                    acted = true;
                }
            }

            if acted {
                // 原生恢复窗口（Windows）；其他平台退回 egui 命令
                restore_native();
                // 同时通知 egui：窗口回来后会需要重绘一次
                ctx.request_repaint();
            }

            std::thread::sleep(Duration::from_millis(60));
        }
    });
}

/// 用 Win32 直接把窗口从最小化/隐藏状态恢复并置前。
///
/// 为什么要自己找窗口句柄：eframe 没有把窗口句柄暴露给应用层，
/// 而托盘事件线程又拿不到 egui 的 Frame。这里按进程 ID 枚举顶层窗口。
///
/// 判断哪些窗口需要恢复：只看 `IsIconic`（是否最小化）。
/// **不能用 `GetWindowRect` 的宽高来筛选**——窗口最小化时该调用返回全 0，
/// 宽度判断会直接把目标漏掉（这是实测踩到的坑）。
#[cfg(windows)]
fn restore_native() {
    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, TRUE};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, IsIconic, IsWindowVisible, SetForegroundWindow,
        ShowWindow, SW_RESTORE, SW_SHOW,
    };

    struct Ctx {
        pid: u32,
        restored: usize,
    }

    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam as *mut Ctx);
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == ctx.pid {
            // 最小化窗口的 IsWindowVisible 仍为 true；隐藏窗口为 false，
            // 两种都恢复，所以不在这里过滤可见性
            if IsIconic(hwnd) != 0 || IsWindowVisible(hwnd) == 0 {
                ShowWindow(hwnd, SW_RESTORE);
                ShowWindow(hwnd, SW_SHOW);
                SetForegroundWindow(hwnd);
                ctx.restored += 1;
            }
        }
        TRUE // 继续枚举
    }

    unsafe {
        let mut ctx = Ctx { pid: std::process::id(), restored: 0 };
        EnumWindows(Some(cb), &mut ctx as *mut Ctx as LPARAM);
        if std::env::var("PROXY_UI_DEBUG").is_ok() {
            eprintln!("[tray] restore_native: restored {} window(s)", ctx.restored);
        }
    }
}

#[cfg(not(windows))]
fn restore_native() {
    // 其他平台没有等价的原生调用，依赖下面的 egui 路径
}

impl eframe::App for App {
    // eframe 0.34 起入口从 `update(ctx)` 改成 `ui(ui)`。
    // ctx 仍然可取：`ui.ctx()`，两者指向同一个 Context。
    fn ui(&mut self, root: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = root.ctx().clone();
        let ctx = &ctx;
        // 临时诊断：统计实际帧率
        {
            use std::sync::atomic::{AtomicU64, Ordering};
            use std::sync::OnceLock;
            static FRAMES: AtomicU64 = AtomicU64::new(0);
            static LAST: OnceLock<std::sync::Mutex<Instant>> = OnceLock::new();
            if std::env::var("PROXY_UI_DEBUG").is_ok() {
                let n = FRAMES.fetch_add(1, Ordering::Relaxed) + 1;
                let m = LAST.get_or_init(|| std::sync::Mutex::new(Instant::now()));
                let mut last = m.lock().unwrap_or_else(|e| e.into_inner());
                if last.elapsed() >= Duration::from_secs(2) {
                    eprintln!(
                        "[fps] {:.1} fps (visible={})",
                        n as f64 / last.elapsed().as_secs_f64(),
                        self.visible
                    );
                    *last = Instant::now();
                    FRAMES.store(0, Ordering::Relaxed);
                }
            }
        }

        self.handle_tray(ctx);

        // 取走后台上层回写的消息（如"DNS 缓存已清空"）
        if let Some(m) = self.shared.take_message() {
            self.toast(m);
        }

        // 提示到期就清掉，不要一直留在底栏
        if let Some((_, until)) = &self.status_msg {
            if Instant::now() >= *until {
                self.status_msg = None;
            }
        }

        // 拦截关闭请求：点窗口的 X 不退出程序，而是藏到托盘。
        //
        // 只有托盘右键菜单里的「退出」才真正结束——它会置 quitting 标志，
        // 这里放行。这样避免误点 X 就把代理一起关掉（代理一停网络就断）。
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.hide_to_tray(ctx);
        }

        // 只在窗口可见时请求周期性重绘；隐藏时没必要刷。
        if self.visible {
            ctx.request_repaint_after(POLL);
        }

        egui::Panel::top("top").show_inside(root, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.heading("Proxy");
                ui.separator();
                let s = self.shared.snapshot();
                if s.ok {
                    ui.colored_label(egui::Color32::from_rgb(60, 170, 90), "● 运行中");
                } else {
                    ui.colored_label(egui::Color32::from_rgb(200, 70, 70), "● 未连接");
                }
            });
            ui.add_space(4.0);
        });

        egui::CentralPanel::default().show_inside(root, |ui| {
            self.config_section(ui);
            ui.separator();
            egui::ScrollArea::vertical().show(ui, |ui| {
                let s = self.shared.snapshot();
                self.status_section(ui, &s);
                ui.add_space(6.0);
                self.listeners_section(ui, &s);
                ui.add_space(6.0);
                self.rules_section(ui, &s);
                ui.add_space(6.0);
                self.dns_section(ui, &s);
            });
        });

        egui::Panel::bottom("bottom").show_inside(root, |ui| {
            ui.horizontal(|ui| {
                if ui.button("刷新").clicked() {
                    ctx.request_repaint();
                }
                if ui.button("清空 DNS 缓存").clicked() {
                    // 交给后台线程执行，避免阻塞 UI（管道请求也可能耗时）
                    let _ = self.cmd_tx.send(UiCommand::ClearDns);
                }
                ui.separator();
                if let Some((msg, _)) = &self.status_msg {
                    ui.label(msg);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let s = self.shared.snapshot();
                    if let Some(at) = s.at {
                        ui.label(format!("{} 秒前更新", at.elapsed().as_secs()));
                    }
                });
            });
            ui.add_space(2.0);
        });

        // 错误对话框放最后绘制，保证浮在所有面板之上
        self.error_dialog_ui(ctx);
    }
}

impl App {
    fn config_section(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("配置文件：");

            // 只读展示当前路径，点击任意位置打开系统文件选择器。
            // 不给可编辑输入框：手敲路径既容易错，也没有实际收益
            // （选文件本来就是图形界面的活）。
            let shown = self.config_path.clone();
            let btn = egui::Button::new(
                egui::RichText::new(&shown).monospace(),
            )
            .min_size(egui::vec2(430.0, 0.0))
            .fill(ui.visuals().extreme_bg_color);

            if ui.add(btn).on_hover_text("点击选择配置文件（会重启代理）").clicked() {
                if let Some(picked) = pick_config_file(&self.config_path) {
                    // 先校验，通过了才改界面上的路径。
                    // 直接先赋值的话，配置有错时界面会显示成新路径，
                    // 但实际代理还在用旧配置——用户看到的和实际跑的不一致。
                    if let Err(e) = self.validate_config(&picked) {
                        self.show_error(
                            "配置无法加载",
                            format!(
                                "配置文件：
{}

错误详情：
{}",
                                picked.display(),
                                e
                            ),
                        );
                    } else {
                        self.config_path = picked.display().to_string();
                        self.startup_error = None;
                        // 选中即应用：代理启动时固定了配置路径，换文件必须重启它
                        self.apply_config();
                    }
                }
            }
        });
        ui.small("点击路径可更换配置文件，更换后会重启代理进程。同一次运行内代理会自动热重载配置内容的变化。");
    }

    fn status_section(&mut self, ui: &mut egui::Ui, s: &Snapshot) {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            if !s.ok {
                // 启动阶段就因配置失败时，优先显示真正的原因。
                // 否则这里只会显示"连不上管理通道"，那是症状不是病因，
                // 用户看不出是配置文件的问题。
                if let Some(root_cause) = &self.startup_error {
                    ui.colored_label(
                        egui::Color32::from_rgb(200, 70, 70),
                        "配置无法加载，代理未启动",
                    );
                    ui.add_space(4.0);
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(root_cause)
                                .monospace()
                                .small()
                                .color(egui::Color32::from_rgb(150, 60, 60)),
                        )
                        .wrap(),
                    );
                    ui.add_space(6.0);
                    ui.small("修正配置文件后，点击上方路径重新选择即可生效。");
                    return;
                }

                ui.colored_label(
                    egui::Color32::from_rgb(200, 70, 70),
                    if s.error.is_empty() {
                        "未连接到代理管理接口".to_string()
                    } else {
                        format!("未连接：{}", s.error)
                    },
                );
                ui.small("请确认代理已启动");
                return;
            }
            ui.horizontal_wrapped(|ui| {
                ui.label(format!("版本 {}", s.version));
                ui.separator();
                ui.label(format!("最大空闲 {}", human_duration(s.max_idle)));
                ui.separator();
                ui.label(format!("转发规则 {}", s.tcp_rules.len()));
                ui.separator();
                ui.label(format!("socks5 {}", s.socks5.len()));
                ui.separator();
                ui.label(format!("http {}", s.http.len()));
                ui.separator();
                ui.label(format!("pws {}", s.pws.len()));
                ui.separator();
                ui.label(format!("内网穿透 {}", s.intranet));
            });
        });
    }

    fn listeners_section(&self, ui: &mut egui::Ui, s: &Snapshot) {
        ui.label(egui::RichText::new("监听与连接").strong());
        if s.listeners.is_empty() {
            ui.small("（无监听项）");
            return;
        }
        egui::Grid::new("listeners")
            .striped(true)
            .num_columns(6)
            .spacing([18.0, 4.0])
            .show(ui, |ui| {
                ui.label(egui::RichText::new("协议").strong());
                ui.label(egui::RichText::new("监听").strong());
                ui.label(egui::RichText::new("活动").strong());
                ui.label(egui::RichText::new("累计").strong());
                ui.label(egui::RichText::new("上行").strong());
                ui.label(egui::RichText::new("下行").strong());
                ui.end_row();

                for l in &s.listeners {
                    ui.label(&l.protocol);
                    ui.monospace(&l.listener);
                    let color = if l.active > 0 {
                        egui::Color32::from_rgb(60, 170, 90)
                    } else {
                        ui.visuals().weak_text_color()
                    };
                    ui.colored_label(color, l.active.to_string());
                    ui.label(l.total.to_string());
                    ui.label(human_bytes(l.bytes_in));
                    ui.label(human_bytes(l.bytes_out));
                    ui.end_row();
                }
            });
    }

    fn rules_section(&self, ui: &mut egui::Ui, s: &Snapshot) {
        if s.tcp_rules.is_empty() {
            return;
        }
        ui.label(egui::RichText::new("tcp 转发规则").strong());
        for r in &s.tcp_rules {
            ui.monospace(format!("  {r}"));
        }
    }

    fn dns_section(&self, ui: &mut egui::Ui, s: &Snapshot) {
        ui.label(egui::RichText::new("DNS 缓存").strong());
        if s.dns.is_empty() {
            ui.small("（暂无缓存，发生过域名连接后才会出现）");
            return;
        }
        egui::Grid::new("dns")
            .striped(true)
            .num_columns(3)
            .spacing([18.0, 4.0])
            .show(ui, |ui| {
                ui.label(egui::RichText::new("域名").strong());
                ui.label(egui::RichText::new("解析结果").strong());
                ui.label(egui::RichText::new("年龄").strong());
                ui.end_row();
                for e in &s.dns {
                    ui.monospace(&e.host);
                    ui.label(&e.ips);
                    // 超过 60 秒说明即将重新解析
                    let color = if e.age > 60 {
                        egui::Color32::from_rgb(200, 150, 60)
                    } else {
                        ui.visuals().weak_text_color()
                    };
                    ui.colored_label(color, format!("{}s", e.age));
                    ui.end_row();
                }
            });
    }
}

// ==================================================================
// 后台轮询
// ==================================================================

/// 后台线程：轮询状态，并顺带执行 UI 线程投过来的命令。
///
/// 用 tokio 的 current_thread 运行时承载异步客户端（命名管道/socket 都是
/// tokio 的 API）。这个 runtime 只属于轮询线程，不阻塞 UI。
/// 代理可执行文件路径 —— 就是这个文件自身。
///
/// GUI 与代理编译在同一个 exe 里，代理模式靠 `--agent` 参数进入，
/// 所以这里直接返回 `current_exe()`，不做同目录查找。
fn proxy_exe_path() -> Option<PathBuf> {
    std::env::current_exe().ok()
}

/// 代理当前是否在运行。
///
/// 判断依据是 pid 文件指向的进程仍然存活——比"管道能否连上"更可靠，
/// 因为代理刚起来时管道可能还没就绪，会被误判成没跑而重复启动。
fn proxy_running() -> bool {
    let Some(exe) = proxy_exe_path() else {
        return false;
    };
    let Some(dir) = exe.parent() else {
        return false;
    };
    let pid_file = dir.join("pid");
    let Ok(text) = std::fs::read_to_string(&pid_file) else {
        return false;
    };
    match text.trim().parse::<u32>() {
        Ok(pid) => process_alive(pid),
        Err(_) => false,
    }
}

/// 若代理未运行则启动它，并等到管理通道就绪。
fn start_proxy_if_needed(config: &Path) -> Result<String, String> {
    if !config.exists() {
        return Err(format!("配置文件不存在: {}", config.display()));
    }
    let exe = proxy_exe_path().ok_or("无法定位自身可执行文件")?;
    let work_dir = exe.parent().ok_or("无法确定工作目录")?.to_path_buf();

    let mut cmd = std::process::Command::new(&exe);
    cmd.arg("--agent").arg(config).current_dir(&work_dir);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // DETACHED_PROCESS：UI 退出后代理继续跑
        // CREATE_NO_WINDOW：不弹控制台
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
    }
    cmd.spawn().map_err(|e| format!("启动失败: {e}"))?;

    // 等管理通道就绪
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("创建运行时失败: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if rt.block_on(crate::gui::admin_client::get("/health")).is_ok() {
            return Ok("代理已启动".to_string());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err("代理启动后 10 秒内未就绪，请查看日志".into())
}

/// 停止代理进程。返回是否确认已停止。
///
/// 与 restart 共用同一套 pid 文件机制：读 `pid` → 终止 → 等它退出。
/// 找不到 pid 文件时视为「本来就没跑」，也算成功。
fn stop_proxy() -> bool {
    let Some(exe) = proxy_exe_path() else {
        return false;
    };
    let Some(dir) = exe.parent() else {
        return false;
    };
    let pid_file = dir.join("pid");

    let pid = match std::fs::read_to_string(&pid_file) {
        Ok(t) => match t.trim().parse::<u32>() {
            Ok(p) => p,
            Err(_) => {
                let _ = std::fs::remove_file(&pid_file);
                return true;
            }
        },
        // 没有 pid 文件：代理未运行
        Err(_) => return true,
    };

    terminate_pid(pid);
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if !process_alive(pid) {
            let _ = std::fs::remove_file(&pid_file);
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    eprintln!("[ui] 进程 {pid} 在 5 秒内未退出");
    false
}

/// 重启代理进程，让它改用 `config` 指向的配置文件。
///
/// 步骤：读 pid → 终止旧进程 → 等它真正退出 → 用新配置启动 → 等管理通道就绪。
/// 每一步都要确认，否则容易出现「两个代理同时跑、抢同一个端口」。
fn restart_proxy(config: &Path) -> Result<String, String> {
    let exe = proxy_exe_path().ok_or("找不到 proxy.exe（应与 proxy-ui 在同一目录）")?;
    let work_dir = exe.parent().ok_or("无法确定 proxy.exe 所在目录")?.to_path_buf();

    // 1. 停旧进程
    let pid_file = work_dir.join("pid");
    if let Ok(text) = std::fs::read_to_string(&pid_file) {
        if let Ok(pid) = text.trim().parse::<u32>() {
            terminate_pid(pid);
            // 等进程真的退出：最多 5 秒
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline && process_alive(pid) {
                std::thread::sleep(Duration::from_millis(100));
            }
            if process_alive(pid) {
                return Err(format!("旧进程 {pid} 无法终止"));
            }
        }
    }
    let _ = std::fs::remove_file(&pid_file);

    // 2. 用新配置启动
    let mut cmd = std::process::Command::new(&exe);
    // 同一个 exe：--agent 让它以代理模式运行
    cmd.arg("--agent").arg(config).current_dir(&work_dir);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // DETACHED_PROCESS：父进程（UI）退出后代理继续跑
        // CREATE_NO_WINDOW：不弹控制台窗口
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
    }
    cmd.spawn().map_err(|e| format!("启动失败: {e}"))?;

    // 3. 等管理通道就绪（最多 10 秒）。
    // 用连接能否建立来判断，比等 pid 文件更准：pid 文件在启动早期就写了，
    // 那时监听还没起来。
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("创建运行时失败: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if rt.block_on(crate::gui::admin_client::get("/health")).is_ok() {
            return Ok(format!(
                "已用新配置重启代理: {}",
                config.display()
            ));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err("代理启动后 10 秒内管理通道未就绪，请查看日志".into())
}

#[cfg(windows)]
fn terminate_pid(pid: u32) {
    use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};
    use windows_sys::Win32::Foundation::CloseHandle;
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if !h.is_null() {
            TerminateProcess(h, 0);
            CloseHandle(h);
        }
    }
}

#[cfg(not(windows))]
fn terminate_pid(pid: u32) {
    let _ = std::process::Command::new("kill")
        .arg(pid.to_string())
        .status();
}

fn process_alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        // /proc 不存在于 Windows，用任务列表之外的轻量方式：尝试 OpenProcess
        use windows_sys::Win32::System::Threading::{
            OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        use windows_sys::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
        const SYNCHRONIZE: u32 = 0x0010_0000;
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid);
            if h.is_null() {
                return false;
            }
            let alive = WaitForSingleObject(h, 0) == WAIT_TIMEOUT;
            CloseHandle(h);
            alive
        }
    }
    #[cfg(not(windows))]
    {
        std::path::Path::new(&format!("/proc/{pid}")).exists()
    }
}

fn start_poller(shared: Arc<Shared>, cmds: std::sync::mpsc::Receiver<UiCommand>) {
    std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("[poller] 创建运行时失败: {e}");
                return;
            }
        };

        loop {
            // 先处理命令（清空 DNS 等），避免它们被状态轮询挤到后面
            while let Ok(cmd) = cmds.try_recv() {
                match cmd {
                    UiCommand::ClearDns => {
                        let r = rt.block_on(crate::gui::admin_client::post("/dns/clear"));
                        shared.set_message(match r {
                            Ok(()) => "DNS 缓存已清空".to_string(),
                            Err(e) => format!("清空失败: {e}"),
                        });
                    }
                }
            }

            let snap = rt.block_on(poll_once());
            shared.set_snapshot(snap);
            std::thread::sleep(POLL);
        }
    });
}

async fn poll_once() -> Snapshot {
    let mut s = Snapshot::default();
    let body = match crate::gui::admin_client::get("/info").await {
        Ok(b) => b,
        Err(e) => {
            s.error = e.to_string();
            return s;
        }
    };
    let Ok(v) = serde_json::from_str::<Value>(&body) else {
        s.error = "响应不是合法 JSON".into();
        return s;
    };

    s.ok = true;
    s.at = Some(Instant::now());
    s.version = v["version"].as_str().unwrap_or("?").to_string();
    s.max_idle = v["maxIdleTime"].as_u64().unwrap_or(0);
    s.intranet = v["intranet"].as_u64().unwrap_or(0) as usize;
    s.tcp_rules = v["tcp"]
        .as_array()
        .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let nums = |key: &str| -> Vec<u16> {
        v[key]
            .as_array()
            .map(|a| a.iter().filter_map(|x| x.as_u64().map(|n| n as u16)).collect())
            .unwrap_or_default()
    };
    s.socks5 = nums("socks5");
    s.http = nums("http");
    s.pws = nums("pws");

    if let Some(arr) = v["listeners"].as_array() {
        for l in arr {
            s.listeners.push(Listener {
                protocol: l["protocol"].as_str().unwrap_or("").to_string(),
                listener: l["listener"].as_str().unwrap_or("").to_string(),
                total: l["total"].as_u64().unwrap_or(0),
                active: l["active"].as_i64().unwrap_or(0),
                bytes_in: l["bytesIn"].as_u64().unwrap_or(0),
                bytes_out: l["bytesOut"].as_u64().unwrap_or(0),
            });
        }
    }

    if let Some(arr) = v["dnsCache"].as_array() {
        for d in arr {
            let ips = d["ips"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            s.dns.push(DnsEntry {
                host: d["host"].as_str().unwrap_or("").to_string(),
                ips,
                age: d["ageSecs"].as_u64().unwrap_or(0),
            });
        }
    }
    s
}

// ==================================================================
// 托盘 / 字体 / 路径
// ==================================================================

fn build_tray(ctx: &egui::Context) -> Option<tray_icon::TrayIcon> {
    let icon = tray_icon::Icon::from_rgba(make_icon_rgba(), 32, 32).ok()?;

    // 右键菜单。「显示窗口 / 退出」。
    // 菜单项事件走 tray_icon::menu::MenuEvent，与 TrayIconEvent 是两个独立通道，
    // 两者都在常驻的托盘线程里消费（见 spawn_tray_listener）。
    use tray_icon::menu::{Menu, MenuItem};
    let show = MenuItem::with_id("show", "显示窗口", true, None);
    let quit = MenuItem::with_id("quit", "退出", true, None);
    let menu = Menu::new();
    if let Err(e) = menu.append_items(&[&show, &quit]) {
        eprintln!("托盘菜单构建失败: {e}");
    }

    match tray_icon::TrayIconBuilder::new()
        .with_tooltip("Proxy（左键显示，右键菜单）")
        .with_icon(icon)
        .with_menu(Box::new(menu))
        // 默认左键也会弹菜单，那样「单击恢复窗口」永远轮不到；
        // 关掉之后：左键=直接恢复，右键=弹菜单。
        .with_menu_on_left_click(false)
        .build()
    {
        Ok(t) => Some(t),
        Err(e) => {
            // 托盘建不起来不该让程序退出，窗口仍然可用
            eprintln!("托盘图标创建失败: {e}");
            let _ = ctx;
            None
        }
    }
}

/// 生成一个 32x32 的图标（蓝底 + 两条白色横杠，示意转发）
/// 生成托盘图标，图形与 Android 端 `res/drawable/ic_launcher.xml` 一致。
///
/// Android 那份是 108x108 视口的矢量：
///   - 背景 `#4A7DFF` 铺满
///   - 左向箭头（纯白）  M30,42 L44,30 L44,38 L64,38 L64,46 L44,46 L44,54 Z
///   - 右向箭头（浅蓝 `#B9CDFF`）M78,66 L64,54 L64,62 L44,62 L44,70 L64,70 L64,78 Z
///
/// 这里按 32x32 等比缩放，并用 3x3 超采样做抗锯齿；否则箭头尖端
/// 在小尺寸下会糊成一坨，又退化成「等号」。
///
/// 各端图标应保持一致：改这里时同步改 Android 的 ic_launcher.xml。
fn make_icon_rgba() -> Vec<u8> {
    const N: usize = 32;
    /// Android 图标用的是 108 视口，这里换算成 32x32 的比例
    const SCALE: f32 = 108.0 / N as f32;

    // 箭头多边形（原坐标系），按 (x, y) 顶点列出
    // 左向箭头：楔形 + 尾部横条
    const LEFT_ARROW: [(f32, f32); 7] = [
        (30.0, 42.0),
        (44.0, 30.0),
        (44.0, 38.0),
        (64.0, 38.0),
        (64.0, 46.0),
        (44.0, 46.0),
        (44.0, 54.0),
    ];
    // 右向箭头
    const RIGHT_ARROW: [(f32, f32); 7] = [
        (78.0, 66.0),
        (64.0, 54.0),
        (64.0, 62.0),
        (44.0, 62.0),
        (44.0, 70.0),
        (64.0, 70.0),
        (64.0, 78.0),
    ];

    const BG: (u8, u8, u8) = (0x4A, 0x7D, 0xFF);
    const FG_A: (u8, u8, u8) = (0xFF, 0xFF, 0xFF);
    const FG_B: (u8, u8, u8) = (0xB9, 0xCD, 0xFF);

    let mut buf = vec![0u8; N * N * 4];
    // 3x3 超采样：每像素取 9 个样本点，统计落在各区域的比例
    const SS: usize = 3;

    for py in 0..N {
        for px in 0..N {
            let mut acc_a = 0u32;
            let mut acc_b = 0u32;
            for sy in 0..SS {
                for sx in 0..SS {
                    // 样本点映射回 Android 的 108 坐标系
                    let x = (px as f32 + (sx as f32 + 0.5) / SS as f32) * SCALE;
                    let y = (py as f32 + (sy as f32 + 0.5) / SS as f32) * SCALE;
                    if point_in_poly(x, y, &LEFT_ARROW) {
                        acc_a += 1;
                    } else if point_in_poly(x, y, &RIGHT_ARROW) {
                        acc_b += 1;
                    }
                }
            }
            let total = (SS * SS) as u32;
            let (r, g, b) = if acc_a == total {
                FG_A
            } else if acc_b == total {
                FG_B
            } else if acc_a > 0 {
                // 边缘混合：按覆盖率在图元色与背景色之间插值
                blend(BG, FG_A, acc_a as f32 / total as f32)
            } else if acc_b > 0 {
                blend(BG, FG_B, acc_b as f32 / total as f32)
            } else {
                BG
            };
            let i = (py * N + px) * 4;
            buf[i] = r;
            buf[i + 1] = g;
            buf[i + 2] = b;
            buf[i + 3] = 255; // 背景铺满，不透明
        }
    }
    buf
}

/// 两个颜色按比例混合
fn blend(base: (u8, u8, u8), over: (u8, u8, u8), t: f32) -> (u8, u8, u8) {
    let f = |a: u8, b: u8| (a as f32 * (1.0 - t) + b as f32 * t).round() as u8;
    (f(base.0, over.0), f(base.1, over.1), f(base.2, over.2))
}

/// 射线法判断点是否在多边形内
fn point_in_poly(x: f32, y: f32, poly: &[(f32, f32)]) -> bool {
    let mut inside = false;
    let n = poly.len();
    let mut j = n - 1;
    for i in 0..n {
        let (xi, yi) = poly[i];
        let (xj, yj) = poly[j];
        if ((yi > y) != (yj > y)) && (x < (xj - xi) * (y - yi) / (yj - yi) + xi) {
            inside = !inside;
        }
        j = i;
    }
    inside
}

/// egui 自带字体不含中文，必须挂一个系统字体，否则界面全是方块。
/// 优先选纯 TTF（egui 对 TTC 字体集合支持不稳）。
/// 给 egui 挂一个含中文字形的系统字体。
///
/// egui 自带字体只有拉丁字符，不挂 CJK 字体的话界面上所有中文都是方块。
///
/// **不从写死的路径列表里找**：各系统字体位置差异太大，而且会变
/// （macOS 新版把 PingFang.ttc 从 /System/Library/Fonts 挪走了，
/// 导致界面上中文全变方块——踩过这个坑）。
///
/// 改用 font-kit 枚举系统字体：它在各平台分别走 CoreText / DirectWrite /
/// fontconfig，拿到的是系统真正注册过的字体家族，不依赖任何路径约定。
fn install_chinese_font(ctx: &egui::Context) {
    /// 按优先级排列的字体家族名（小写匹配）。
    ///
    /// 优先选「简体中文黑体」类：字形与 UI 风格最搭，且一定覆盖 GB2312。
    /// 后面的兜底项覆盖繁体/日文源（Hiragino 这类也含简体字形）。
    const PREFERRED: &[&str] = &[
        // 跨平台通用
        "noto sans cjk sc", "noto sans cjk", "source han sans sc",
        // Windows
        "microsoft yahei", "microsoft yahei ui", "simhei", "dengxian",
        // macOS
        "pingfang sc", "pingfang", "hiragino sans gb", "heiti sc",
        "stheiti", "songti sc",
        // Linux
        "wenquanyi micro hei", "wenquanyi zen hei", "droid sans fallback",
    ];

    let source = font_kit::source::SystemSource::new();
    let families = match source.all_families() {
        Ok(f) => f,
        Err(e) => {
            eprintln!("[ui] 无法枚举系统字体（{e}），界面中文可能显示为方块");
            return;
        }
    };

    // 先在系统字体里按优先级找；找不到再退化成模糊匹配
    let mut chosen: Option<String> = None;
    for want in PREFERRED {
        if let Some(f) = families.iter().find(|f| f.to_lowercase() == *want) {
            chosen = Some(f.clone());
            break;
        }
    }
    if chosen.is_none() {
        // 模糊匹配：名字里带这些关键词的都可能是中文字体
        chosen = families.iter().find(|f| {
            let l = f.to_lowercase();
            l.contains("cjk") || l.contains("hei") || l.contains("song")
                || l.contains("ming") || l.contains("gothic")
        }).cloned();
    }

    let Some(family) = chosen else {
        eprintln!(
            "[ui] 警告：系统里没找到中文字体（共 {} 个字体家族），界面中文将显示为方块",
            families.len()
        );
        return;
    };

    // 取该家族的第一个字体文件
    let data = (|| -> Option<Vec<u8>> {
        let handle = source.select_family_by_name(&family).ok()?.fonts().first()?.clone();
        let font = handle.load().ok()?;
        let bytes = font.copy_font_data()?;
        Some((*bytes).clone())
    })();

    let Some(bytes) = data else {
        eprintln!("[ui] 找到字体家族「{family}」但读取字体数据失败");
        return;
    };

    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "cjk".to_owned(),
        std::sync::Arc::new(egui::FontData::from_owned(bytes)),
    );
    // 放在最前面：CJK 字体通常也含拉丁字母，优先用它能保证中英混排风格统一
    for fam in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        fonts.families.entry(fam).or_default().insert(0, "cjk".to_owned());
    }
    ctx.set_fonts(fonts);
    eprintln!("[ui] 已加载中文字体: {family}");
}

fn find_default_config() -> PathBuf {
    // 与代理本体相同的查找顺序
    for p in [
        "config/application.yml",
        "config/application.yaml",
        "application.yml",
        "application.yaml",
    ] {
        let pb = PathBuf::from(p);
        if pb.exists() {
            // canonicalize 在 Windows 上会返回 `\\?\D:\...` 这种 verbatim 路径。
            // 它对文件访问没问题，但要显示给用户、还要作为参数传给代理进程，
            // 因此统一剥掉前缀，只留 `D:\...`。
            return strip_verbatim(std::fs::canonicalize(&pb).unwrap_or(pb));
        }
    }
    // 退到可执行文件同级
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let p = dir.join("config/application.yml");
            if p.exists() {
                return strip_verbatim(p);
            }
        }
    }
    PathBuf::from("config/application.yml")
}

/// 去掉 Windows 的 `\\?\` / `\\?\UNC\` 扩展长度路径前缀。
///
/// 其他平台原样返回。只做字符串层面处理：
/// 这里不涉及超长路径，剥掉前缀不会影响打开文件。
pub fn strip_verbatim(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        // UNC 路径：\\?\UNC\server\share -> \\server\share
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        return PathBuf::from(rest.to_string());
    }
    p
}

/// 弹出系统文件选择器，只允许选 yml/yaml。
///
/// `current` 用于把对话框定位到当前配置所在目录，省得每次都从根目录翻。
/// 用 rfd（系统原生对话框）：Windows 上是标准打开对话框，符合直觉。
fn pick_config_file(current: &str) -> Option<PathBuf> {
    let mut dialog = rfd::FileDialog::new()
        .set_title("选择代理配置文件")
        .add_filter("YAML 配置", &["yml", "yaml"]);

    if let Some(dir) = Path::new(current).parent() {
        if dir.exists() {
            dialog = dialog.set_directory(dir);
        }
    }

    let picked = dialog.pick_file()?;

    // 文件对话框的过滤器只是建议，用户仍可切到"所有文件"选别的东西，
    // 这里再校验一次扩展名，避免把无关文件当配置用。
    let name = picked
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if !(name.ends_with(".yml") || name.ends_with(".yaml")) {
        return None;
    }
    Some(picked)
}

fn human_bytes(n: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let f = n as f64;
    if f >= GB {
        format!("{:.1} GB", f / GB)
    } else if f >= MB {
        format!("{:.1} MB", f / MB)
    } else if f >= KB {
        format!("{:.1} KB", f / KB)
    } else {
        format!("{n} B")
    }
}

fn human_duration(ms: u64) -> String {
    if ms == 0 {
        return "不回收".into();
    }
    let secs = ms / 1000;
    if secs >= 3600 {
        format!("{}h", secs / 3600)
    } else if secs >= 60 {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

#[cfg(test)]
mod icon_tests {
    use super::*;

    /// 图标必须是 32x32 不透明 RGBA
    #[test]
    fn icon_buffer_is_well_formed() {
        let buf = make_icon_rgba();
        assert_eq!(buf.len(), 32 * 32 * 4);
        // 全部不透明（背景铺满）
        assert!(buf.chunks(4).all(|px| px[3] == 255));
    }

    /// 背景应为品牌蓝 #4A7DFF（取左上角像素）
    #[test]
    fn icon_background_is_brand_blue() {
        let buf = make_icon_rgba();
        assert_eq!((buf[0], buf[1], buf[2]), (0x4A, 0x7D, 0xFF));
    }

    /// 必须同时存在白色与浅蓝两种箭头色。
    /// 只画了横条（旧版"等号"）时这里会失败——那是这次要修的问题。
    #[test]
    fn icon_contains_both_arrow_colors() {
        let buf = make_icon_rgba();
        let mut has_white = false;
        let mut has_light_blue = false;
        for px in buf.chunks(4) {
            let c = (px[0], px[1], px[2]);
            if c == (255, 255, 255) {
                has_white = true;
            }
            if c == (0xB9, 0xCD, 0xFF) {
                has_light_blue = true;
            }
        }
        assert!(has_white, "缺少白色箭头");
        assert!(has_light_blue, "缺少浅蓝箭头");
    }

    /// 箭头应指向左右两侧：左侧与右侧都要有非背景像素
    #[test]
    fn arrows_reach_both_sides() {
        let buf = make_icon_rgba();
        let px = |x: usize, y: usize| {
            let i = (y * 32 + x) * 4;
            (buf[i], buf[i + 1], buf[i + 2])
        };
        let not_bg = |c: (u8, u8, u8)| c != (0x4A, 0x7D, 0xFF);

        // 左半区（x 8..12）任意一行存在箭头像素
        let left_hit = (0..32).any(|y| (8..12).any(|x| not_bg(px(x, y))));
        // 右半区（x 20..24）
        let right_hit = (0..32).any(|y| (20..24).any(|x| not_bg(px(x, y))));
        assert!(left_hit, "左侧没有箭头像素");
        assert!(right_hit, "右侧没有箭头像素");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Windows 的 verbatim 前缀必须被剥掉，否则会显示成 \\?\D:\...
    #[test]
    fn strips_verbatim_drive_path() {
        let p = PathBuf::from(r"\\?\D:\proxy\config\application.yml");
        assert_eq!(
            strip_verbatim(p).display().to_string(),
            r"D:\proxy\config\application.yml"
        );
    }

    /// UNC 形式的 verbatim 路径要还原成 \\server\share
    #[test]
    fn strips_verbatim_unc_path() {
        let p = PathBuf::from(r"\\?\UNC\server\share\config\application.yml");
        assert_eq!(
            strip_verbatim(p).display().to_string(),
            r"\\server\share\config\application.yml"
        );
    }

    /// 没有前缀的路径原样返回
    #[test]
    fn leaves_plain_path_untouched() {
        let p = PathBuf::from(r"D:\proxy\config\application.yml");
        assert_eq!(
            strip_verbatim(p).display().to_string(),
            r"D:\proxy\config\application.yml"
        );
    }
}
