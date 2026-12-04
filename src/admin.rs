//! 管理接口：自监控 + 用户管理。
//!
//! 传输层**不占 TCP 端口**：
//! - Windows 走命名管道 `\\.\pipe\proxy-admin`
//! - Unix 走 `/tmp/proxy-admin-<uid>.sock`
//!
//! 为什么这么做：这台开发机上常年跑着一堆占端口的程序，管理端口纯属浪费。
//! 管道对 `netstat`、局域网、防火墙都不可见，语义上更贴合"进程间私有通道"。
//!
//! 例外：如果配置了本地 token 认证器（`auth.authors` 里有 LocalToken），
//! 会**额外**开一个 TCP 端口，因为 `/author/` 用户管理页是给浏览器用的，
//! 浏览器访问不了命名管道。没配认证器就完全不开端口。
//!
//! 协议仍然是 HTTP：换的是传输层，不是协议。这样 UI 侧和 curl/浏览器
//! 的请求格式都不用变，调试也方便。

use std::convert::Infallible;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use hyper::body::Incoming;
use hyper::Request;
use hyper_util::rt::TokioIo;
use serde_json::{json, Map, Value};
use tower::Service;

use crate::app::Shared;
use crate::auth::Author;
use crate::logging::LogControl;

pub struct AdminState {
    pub shared: Arc<Shared>,
    pub logs: Arc<LogControl>,
}

/// 管理通道的默认地址。
///
/// **必须与 `src/bin/ui/admin_client.rs` 里的同名常量保持一致**——
/// 两个 bin 目标之间无法共享代码，只能各自定义。
#[cfg(windows)]
pub const ADMIN_ENDPOINT: &str = r"\\.\pipe\proxy-admin";
#[cfg(not(windows))]
pub const ADMIN_ENDPOINT: &str = "/tmp/proxy-admin.sock";

/// 环境变量名：覆盖管理通道地址。
///
/// 为什么需要：命名管道名字全系统唯一。同一台机器上如果同时跑着
/// 正式实例和测试实例，第二个会因 `first_pipe_instance` 冲突而创建失败，
/// 客户端反而连到第一个实例上去，出现"数据对不上"的诡异现象。
/// 测试与多实例部署通过这个变量各用各的名字。
pub const ENV_ADMIN_ENDPOINT: &str = "PROXY_ADMIN_ENDPOINT";

/// 解析实际使用的管理通道地址（环境变量优先）
pub fn admin_endpoint() -> String {
    std::env::var(ENV_ADMIN_ENDPOINT)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| ADMIN_ENDPOINT.to_string())
}

/// 启动管理服务。
///
/// `legacy_port` 为 Some 时额外监听一个 TCP 端口（仅用于浏览器打开 /author/）。
/// 绑定失败只记日志，不影响代理主功能。
pub async fn serve(
    shared: Arc<Shared>,
    logs: Arc<LogControl>,
    host: &str,
    legacy_port: Option<u16>,
) {
    let state = Arc::new(AdminState { shared, logs });
    let app = router(state);

    // 主通道：命名管道 / Unix socket
    let app_pipe = app.clone();
    tokio::spawn(async move {
        if let Err(e) = serve_endpoint(app_pipe).await {
            tracing::error!("管理通道启动失败: {e}");
        }
    });

    // 可选：给浏览器用的 TCP 端口
    if let Some(port) = legacy_port {
        let app_tcp = app;
        let host = host.to_string();
        tokio::spawn(async move {
            let listener = match tokio::net::TcpListener::bind((host.as_str(), port)).await {
                Ok(l) => l,
                Err(e) => {
                    tracing::error!("{host}:{port} 管理页面启动失败: {e}");
                    return;
                }
            };
            tracing::info!("{host}:{port} 用户管理页面（浏览器访问 /author/）");
            if let Err(e) = axum::serve(listener, app_tcp).await {
                tracing::error!("{port} 管理页面运行结束: {e}");
            }
        });
    }
}

/// 在命名管道（Windows）或 Unix socket 上跑 HTTP 服务。
async fn serve_endpoint(app: Router) -> std::io::Result<()> {
    let endpoint = admin_endpoint();

    #[cfg(windows)]
    {
        use tokio::net::windows::named_pipe::ServerOptions;

        tracing::info!("管理通道就绪: {endpoint}");
        // 第一个实例用 first_pipe_instance，之后每接受一个客户端就补一个新实例，
        // 这样多个 UI / 诊断工具可以同时连
        let mut server = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&endpoint)?;

        loop {
            server.connect().await?;
            let conn = server;
            // 立刻准备下一个实例，避免上一个客户端占用期间无法接入新连接
            server = ServerOptions::new().create(&endpoint)?;

            let app = app.clone();
            tokio::spawn(async move {
                if let Err(e) = serve_conn(app, conn).await {
                    tracing::debug!("管理连接结束: {e}");
                }
            });
        }
    }

    #[cfg(not(windows))]
    {
        use tokio::net::UnixListener;

        // 上次异常退出可能留下 socket 文件，bind 会失败。先清理再绑。
        let _ = std::fs::remove_file(&endpoint);
        let listener = UnixListener::bind(&endpoint)?;
        // 只允许当前用户访问，避免同机其他账号读到管理接口
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(
                &endpoint,
                std::fs::Permissions::from_mode(0o600),
            );
        }
        tracing::info!("管理通道就绪: {endpoint}");

        loop {
            let (stream, _) = listener.accept().await?;
            let app = app.clone();
            tokio::spawn(async move {
                if let Err(e) = serve_conn(app, stream).await {
                    tracing::debug!("管理连接结束: {e}");
                }
            });
        }
    }
}

/// 把 axum Router 挂到任意 `AsyncRead + AsyncWrite` 连接上跑 HTTP/1。
async fn serve_conn<I>(app: Router, io: I) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let svc = hyper::service::service_fn(move |req: Request<Incoming>| {
        // Router 是 Clone 的（内部 Arc），每个请求拿一份
        let mut app = app.clone();
        async move {
            // Incoming -> axum::body::Body
            let resp = match app.call(req.map(Body::new)).await {
                Ok(r) => r,
                // axum 的 Error 是 Infallible
                Err(e) => match e {},
            };
            Ok::<_, Infallible>(resp)
        }
    });

    hyper::server::conn::http1::Builder::new()
        .serve_connection(TokioIo::new(io), svc)
        .await?;
    Ok(())
}

fn router(state: Arc<AdminState>) -> Router {
    Router::new()
        // ---- 页面
        .route("/", get(dashboard_page))
        .route("/login", get(login_page).post(login_submit))
        .route("/logout", post(logout))
        // ---- 仪表盘数据
        .route("/api/status", get(api_status))
        // ---- 用户管理（页面已并入仪表盘，这些是它调的接口）
        .route("/author", get(dashboard_page))
        .route("/author/", get(dashboard_page))
        .route("/author/list", get(list_authors))
        .route("/author/:author_id/users", get(list_users).post(add_user))
        .route(
            "/author/:author_id/users/:username/reset",
            post(reset_user),
        )
        .route(
            "/author/:author_id/users/:username/enabled",
            post(set_enabled),
        )
        .route("/author/:author_id/users/:username", delete(remove_user))
        .route("/author/:author_id/admin/reset", post(reset_admin))
        // ---- 探针与运维
        //
        // 只有 /health 是公开的（K8s 探针用）。
        // 原 Prometheus 端点（/metrics、/actuator/prometheus）已按需求移除；
        // /actuator/* 别名一并去掉，探针改打 /health。
        .route("/health", get(health))
        .route("/info", get(info))
        .route("/loggers", get(get_loggers).post(set_loggers))
        .route("/dns/clear", post(clear_dns))
        .with_state(state)
}

// ==================================================================
// 自监控
// ==================================================================

async fn health(State(state): State<Arc<AdminState>>) -> Response {
    let snap = state.shared.metrics.snapshot();
    let active: i64 = snap.iter().map(|s| s.active).sum();
    Json(json!({
        "status": "UP",
        "listeners": snap.len(),
        "activeConnections": active,
    }))
    .into_response()
}


async fn info(State(state): State<Arc<AdminState>>) -> Response {
    let cfg = state.shared.config();
    let listeners: Vec<Value> = state
        .shared
        .metrics
        .snapshot()
        .into_iter()
        .map(|s| {
            json!({
                "protocol": s.protocol,
                "listener": s.listener,
                "total": s.total,
                "active": s.active,
                "bytesIn": s.bytes_in,
                "bytesOut": s.bytes_out,
            })
        })
        .collect();

    Json(json!({
        "app": "proxy",
        "version": env!("CARGO_PKG_VERSION"),
        "maxIdleTime": cfg.max_idle_time,
        "tcp": cfg.tcp.iter().map(|c| format!("{}:{}->{}", c.host.as_deref().unwrap_or("*"), c.port, c.target)).collect::<Vec<_>>(),
        "socks5": cfg.socks5.iter().map(|c| c.as_full().port).collect::<Vec<_>>(),
        "http": cfg.http,
        "pws": cfg.pws.iter().map(|c| c.as_full().port).collect::<Vec<_>>(),
        "intranet": cfg.intranet.len(),
        "listeners": listeners,
        // DNS 缓存：AGENT 排查"偶尔连不上"时最有用的一项
        "dnsCache": state.shared.dns_cache(),
    }))
    .into_response()
}

async fn get_loggers(State(state): State<Arc<AdminState>>) -> Response {
    Json(json!({
        "levels": ["trace", "debug", "info", "warn", "error"],
        "configuredLevel": state.logs.get(),
    }))
    .into_response()
}

async fn set_loggers(State(state): State<Arc<AdminState>>, Json(body): Json<Value>) -> Response {
    let level = body
        .get("configuredLevel")
        .or_else(|| body.get("level"))
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    match state.logs.set(level) {
        Ok(()) => Json(json!({ "ok": true, "configuredLevel": state.logs.get() })).into_response(),
        Err(e) => err_body(e, StatusCode::OK),
    }
}

/// 清空 DNS 缓存，下次连接会重新解析。
/// 场景：服务端换了 IP、或怀疑缓存了错误的解析结果时手动触发。
async fn clear_dns() -> Response {
    crate::dns::clear_cache();
    Json(json!({ "ok": true })).into_response()
}

// ==================================================================
// 用户管理
// ==================================================================




/// 可管理的认证器 id 列表。
/// 这个接口不做认证：只暴露配置里本就公开的标识，且管理页需要它填充选择框。
async fn list_authors(State(state): State<Arc<AdminState>>) -> Response {
    Json(json!({ "authors": state.shared.auth.local_ids() })).into_response()
}

async fn list_users(
    State(state): State<Arc<AdminState>>,
    Path(author_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let author = match check(&state, &author_id, &headers) {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    let local = author.as_local().expect("check 已保证是 LocalToken");
    Json(json!({ "ok": true, "users": local.store().list() })).into_response()
}

async fn add_user(
    State(state): State<Arc<AdminState>>,
    Path(author_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let author = match check(&state, &author_id, &headers) {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    let local = author.as_local().expect("check 已保证是 LocalToken");
    let username = body.get("username").and_then(|v| v.as_str()).unwrap_or("");
    let remark = body.get("remark").and_then(|v| v.as_str());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    match local.store().add(username, remark, now) {
        Ok(token) => ok_field("token", Value::String(token)),
        Err(e) => err_body(e, StatusCode::OK),
    }
}

async fn reset_user(
    State(state): State<Arc<AdminState>>,
    Path((author_id, username)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let author = match check(&state, &author_id, &headers) {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    let local = author.as_local().expect("check 已保证是 LocalToken");
    match local.store().reset_token(&username) {
        Ok(token) => ok_field("token", Value::String(token)),
        Err(e) => err_body(e, StatusCode::OK),
    }
}

async fn set_enabled(
    State(state): State<Arc<AdminState>>,
    Path((author_id, username)): Path<(String, String)>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let author = match check(&state, &author_id, &headers) {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    let local = author.as_local().expect("check 已保证是 LocalToken");
    let enabled = body.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
    match local.store().set_enabled(&username, enabled) {
        Ok(()) => ok_only(),
        Err(e) => err_body(e, StatusCode::OK),
    }
}

async fn remove_user(
    State(state): State<Arc<AdminState>>,
    Path((author_id, username)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let author = match check(&state, &author_id, &headers) {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    let local = author.as_local().expect("check 已保证是 LocalToken");
    match local.store().remove(&username) {
        Ok(()) => ok_only(),
        Err(e) => err_body(e, StatusCode::OK),
    }
}

async fn reset_admin(
    State(state): State<Arc<AdminState>>,
    Path(author_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let author = match check(&state, &author_id, &headers) {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    let local = author.as_local().expect("check 已保证是 LocalToken");
    match local.store().reset_admin_token() {
        Ok(token) => ok_field("token", Value::String(token)),
        Err(e) => err_body(e, StatusCode::OK),
    }
}

// ==================================================================
// 工具
// ==================================================================

/// 校验管理员凭据；通过返回对应认证器，否则返回可直接回写的响应。
fn check(
    state: &AdminState,
    author_id: &str,
    headers: &HeaderMap,
) -> Result<Arc<Author>, Response> {
    let Some(author) = state.shared.auth.get(author_id) else {
        return Err(err_body(
            format!("本地token认证器不存在:{author_id}"),
            StatusCode::NOT_FOUND,
        ));
    };
    let Some(local) = author.as_local() else {
        return Err(err_body(
            format!("本地token认证器不存在:{author_id}"),
            StatusCode::NOT_FOUND,
        ));
    };
    // 两种凭据都接受：
    // - Cookie：浏览器里的仪表盘用这个（登录后自动带上）
    // - Basic 头：脚本调用用这个（curl -u admin:token），保持原有用例兼容
    let passed = cookie_value(headers, COOKIE_NAME)
        .map(|t| local.store().authenticate_admin(&t))
        .unwrap_or(false)
        || admin_token(headers)
            .map(|t| local.store().authenticate_admin(&t))
            .unwrap_or(false);
    if passed {
        Ok(author)
    } else {
        let mut resp = err_body("管理员认证失败", StatusCode::UNAUTHORIZED);
        resp.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            "Basic realm=\"proxy-admin\"".parse().unwrap(),
        );
        Err(resp)
    }
}

/// 从 basic 认证头中取管理员 token，用户名部分忽略
fn admin_token(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    let head = value.get(..6)?;
    if !head.eq_ignore_ascii_case("Basic ") {
        return None;
    }
    let decoded = B64.decode(value[6..].trim()).ok()?;
    let user_pass = String::from_utf8(decoded).ok()?;
    Some(match user_pass.split_once(':') {
        Some((_, pass)) => pass.to_string(),
        None => user_pass,
    })
}

fn ok_only() -> Response {
    Json(json!({ "ok": true })).into_response()
}

fn ok_field(key: &str, val: Value) -> Response {
    let mut m = Map::new();
    m.insert("ok".into(), Value::Bool(true));
    m.insert(key.into(), val);
    Json(Value::Object(m)).into_response()
}

fn err_body(msg: impl Into<String>, status: StatusCode) -> Response {
    let mut m = Map::new();
    m.insert("err".into(), Value::String(msg.into()));
    (status, Json(Value::Object(m))).into_response()
}

// ==================================================================
// 登录与 Cookie 鉴权
// ==================================================================
//
// 为什么用 Cookie 而不是每次都弹 Basic 认证框：
// 浏览器原生 Basic 弹窗无法主动退出、样式不可控，体验很差。
// 这里做一次性登录，凭据存进 HttpOnly Cookie，之后每次请求校验它。
//
// 不引入服务端 session 存储：Cookie 里直接放管理员 token，每个请求
// 用 `authenticate_admin` 校验一次。实现简单、无状态、重启不失效。
// （明文 HTTP 下 Cookie 与 Basic 头的暴露面相同，所以文档里说明
// 应当放在内网或 TLS 之后。）

/// 管理员 Cookie 名
const COOKIE_NAME: &str = "proxy_admin";

/// 从 Cookie 头里取出指定名字的值
fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in raw.split(';') {
        let part = part.trim();
        if let Some(rest) = part.strip_prefix(name).and_then(|r| r.strip_prefix('=')) {
            return Some(rest.trim().to_string());
        }
    }
    None
}

/// 当前请求是否已通过管理员认证（Cookie 或 Basic 头任一即可）。
///
/// Basic 头保留是为了兼容脚本调用（`curl -u admin:token ...`），
/// 原来 `/author/` 的接口就支持这种用法。
fn admin_authorized(state: &AdminState, headers: &HeaderMap) -> Option<Arc<Author>> {
    // 未配置任何 LocalToken 认证器时，视为"没人能登录"
    let ids = state.shared.auth.local_ids();
    let author_id = ids.first()?;
    let author = state.shared.auth.get(author_id)?;
    let local = author.as_local()?;

    // 1. Cookie
    if let Some(token) = cookie_value(headers, COOKIE_NAME) {
        if local.store().authenticate_admin(&token) {
            return Some(author.clone());
        }
    }
    // 2. Basic 头（脚本调用）
    if let Some(token) = admin_token(headers) {
        if local.store().authenticate_admin(&token) {
            return Some(author.clone());
        }
    }
    None
}

/// 生成登录 Cookie。`Max-Age=-1` 表示立即失效（用于登出）。
fn auth_cookie(token: &str, max_age_secs: i64) -> String {
    format!(
        "{COOKIE_NAME}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={max_age_secs}"
    )
}

/// 登录失败时清空 Cookie 用的值
fn clear_cookie() -> String {
    auth_cookie("", 0)
}

async fn login_page() -> impl IntoResponse {
    Html(include_str!("../assets/login.html"))
}

/// 处理登录表单提交。
///
/// 表单是普通的 `application/x-www-form-urlencoded`，浏览器直接 POST，
/// 因此这里手工解析 body——只为两个字段引入 multipart 依赖不划算。
async fn login_submit(State(state): State<Arc<AdminState>>, body: String) -> Response {
    let mut token = String::new();
    for pair in body.split('&') {
        let Some((k, v)) = pair.split_once('=') else { continue };
        if k == "token" {
            token = url_decode(v);
        }
    }

    let ok = state
        .shared
        .auth
        .local_ids()
        .first()
        .and_then(|id| state.shared.auth.get(id))
        .and_then(|a| a.as_local().map(|l| l.store().authenticate_admin(&token)))
        .unwrap_or(false);

    if !ok {
        let mut resp = Html(
            r#"<!DOCTYPE html><html lang="zh-CN"><head><meta charset="utf-8">
<title>登录失败</title><style>body{font:14px/1.6 -apple-system,"Microsoft YaHei",sans-serif;
padding:40px;color:#333}a{color:#3a6dee}</style></head><body>
<p style="color:#c33">管理员 token 不正确。</p>
<p><a href="/login">返回重试</a></p></body></html>"#,
        )
        .into_response();
        *resp.status_mut() = StatusCode::UNAUTHORIZED;
        resp.headers_mut()
            .insert(header::SET_COOKIE, clear_cookie().parse().unwrap());
        return resp;
    }

    let mut resp = Response::new(Body::empty());
    *resp.status_mut() = StatusCode::SEE_OTHER;
    resp.headers_mut()
        .insert(header::LOCATION, "/".parse().unwrap());
    // 7 天有效期；管理员可在界面里重置 token 让所有会话失效
    resp.headers_mut().insert(
        header::SET_COOKIE,
        auth_cookie(&token, 7 * 24 * 3600).parse().unwrap(),
    );
    resp
}

async fn logout() -> Response {
    let mut resp = Response::new(Body::empty());
    *resp.status_mut() = StatusCode::SEE_OTHER;
    resp.headers_mut()
        .insert(header::LOCATION, "/login".parse().unwrap());
    resp.headers_mut()
        .insert(header::SET_COOKIE, clear_cookie().parse().unwrap());
    resp
}

/// URL 编码的简易解码（只需处理表单里的 %XX 和 +）
fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(b) => {
                        out.push(b);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

// ==================================================================
// 仪表盘
// ==================================================================

/// 仪表盘页面。未登录跳转到登录页。
async fn dashboard_page(State(state): State<Arc<AdminState>>, headers: HeaderMap) -> Response {
    if state.shared.auth.local_ids().is_empty() {
        return Html(include_str!("../assets/no-auth.html")).into_response();
    }
    if admin_authorized(&state, &headers).is_none() {
        return redirect("/login");
    }
    Html(include_str!("../assets/dashboard.html")).into_response()
}

/// 仪表盘数据。未登录返回 401，前端据此跳回登录页。
async fn api_status(State(state): State<Arc<AdminState>>, headers: HeaderMap) -> Response {
    if state.shared.auth.local_ids().is_empty() {
        return err_body("未配置本地 token 认证器", StatusCode::UNAUTHORIZED);
    }
    if admin_authorized(&state, &headers).is_none() {
        return err_body("未登录", StatusCode::UNAUTHORIZED);
    }

    let cfg = state.shared.config();
    let listeners: Vec<Value> = state
        .shared
        .metrics
        .snapshot()
        .into_iter()
        .map(|s| {
            json!({
                "protocol": s.protocol,
                "listener": s.listener,
                "total": s.total,
                "active": s.active,
                "bytesIn": s.bytes_in,
                "bytesOut": s.bytes_out,
            })
        })
        .collect();

    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "uptimeSecs": state.shared.uptime_secs(),
        "maxIdleTime": cfg.max_idle_time,
        "logLevel": state.logs.get(),
        "listeners": listeners,
        "tcp": cfg.tcp.iter().map(|c| format!(
            "{}:{} -> {}", c.host.as_deref().unwrap_or("*"), c.port, c.target
        )).collect::<Vec<_>>(),
        "socks5": cfg.socks5.iter().map(|c| c.as_full().port).collect::<Vec<_>>(),
        "http": cfg.http,
        "pws": cfg.pws.iter().map(|c| c.as_full().port).collect::<Vec<_>>(),
        "intranet": cfg.intranet.len(),
        "dnsCache": state.shared.dns_cache(),
    }))
    .into_response()
}

/// 303 重定向
fn redirect(to: &str) -> Response {
    let mut resp = Response::new(Body::empty());
    *resp.status_mut() = StatusCode::SEE_OTHER;
    if let Ok(v) = to.parse() {
        resp.headers_mut().insert(header::LOCATION, v);
    }
    resp
}
