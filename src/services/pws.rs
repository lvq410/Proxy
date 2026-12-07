//! 私有 WebSocket 协议（pws）服务端。
//!
//! 本质是标准 WebSocket，靠自定义头 `Pws-Target` 指定目标服务，
//! 从而借助「仅允许 http/https」的网关完成纯 TCP 数据穿透。
//!
//! 数据走二进制帧，`Close` 命令走文本帧——与原 Java 版完全一致。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::task::{JoinHandle, JoinSet};
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::Message;

use crate::app::Shared;
use crate::auth::Author;
use crate::config::{Config, PwsConfig};
use crate::metrics::Counter;
use crate::net::{bind_any, fmt_addr, is_close_error, HostPort, Touch};
use crate::protocol::pws;

pub struct PwsService {
    tasks: HashMap<u16, (PwsConfig, JoinHandle<()>)>,
}

impl PwsService {
    pub fn new() -> Self {
        Self { tasks: HashMap::new() }
    }

    pub fn apply(&mut self, cfg: &Config, shared: Arc<Shared>) {
        let mut desired: HashMap<u16, PwsConfig> = HashMap::new();
        for e in &cfg.pws {
            let c = e.as_full();
            desired.insert(c.port, c);
        }

        self.tasks.retain(|port, (old, handle)| {
            let keep = desired.get(port).map(|new| new == old).unwrap_or(false);
            if !keep {
                handle.abort();
            }
            keep
        });

        for (port, c) in desired {
            if self.tasks.contains_key(&port) {
                continue;
            }
            // 认证器 id 写错时启动失败，而非静默地变成不认证
            let author: Option<Arc<Author>> = match c.author_id() {
                None => None,
                Some(id) => match shared.auth.require(id) {
                    Ok(a) => Some(a),
                    Err(e) => {
                        tracing::error!("{port} pws代理启动失败: {e}");
                        continue;
                    }
                },
            };
            let shared = shared.clone();
            let task_cfg = c.clone();
            let handle = tokio::spawn(async move { run_listener(shared, task_cfg, author).await });
            self.tasks.insert(port, (c, handle));
        }
    }
}

async fn run_listener(shared: Arc<Shared>, cfg: PwsConfig, author: Option<Arc<Author>>) {
    let port = cfg.port;
    let listener = match bind_any(None, port).await {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("{port} pws代理启动失败: {e}");
            return;
        }
    };
    tracing::info!(
        "{port} pws代理启动{}",
        match &author {
            Some(_) => "(认证已开启)",
            None => "",
        }
    );

    let counter = shared.metrics.counter("pws", &port.to_string());
    let mut conns = JoinSet::new();

    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                conns.spawn(handle_client(
                    shared.clone(),
                    port,
                    stream,
                    peer,
                    author.clone(),
                    counter.clone(),
                ));
            }
            Err(e) => {
                if !is_close_error(&e) {
                    tracing::warn!("{port} accept err: {e}");
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        while conns.try_join_next().is_some() {}
    }
}

async fn handle_client(
    shared: Arc<Shared>,
    port: u16,
    stream: TcpStream,
    peer: SocketAddr,
    author: Option<Arc<Author>>,
    counter: Arc<Counter>,
) {
    counter.on_open();
    let result = serve(&shared, port, stream, peer, author, counter.clone()).await;
    counter.on_close();

    match result {
        Ok(()) => tracing::info!("{port} disconnected {}", fmt_addr(&peer)),
        Err(e) if is_close_error(&e) => tracing::info!("{port} disconnected {}", fmt_addr(&peer)),
        Err(e) => tracing::error!("{port} connection {} err: {e}", fmt_addr(&peer)),
    }
}

type Headers = Arc<std::sync::Mutex<(Option<String>, Option<String>)>>;

async fn serve(
    shared: &Arc<Shared>,
    port: u16,
    stream: TcpStream,
    peer: SocketAddr,
    author: Option<Arc<Author>>,
    counter: Arc<Counter>,
) -> std::io::Result<()> {
    // 握手回调是同步的，而 LDAP 认证是异步的：这里只把头部抄出来，
    // 握手完成后再做认证，失败则以 1008 关闭。
    let headers: Headers = Arc::new(std::sync::Mutex::new((None, None)));
    let captured = headers.clone();
    let ws = tokio_tungstenite::accept_hdr_async(stream, move |req: &Request, resp: Response| {
        let target = req
            .headers()
            .get(pws::HEADER_TARGET)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let auth = req
            .headers()
            .get(pws::HEADER_AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        // 回调期间不会有其它地方持锁（认证在握手完成后才做）
        *captured.lock().unwrap_or_else(|e| e.into_inner()) = (target, auth);
        Ok::<Response, ErrorResponse>(resp)
    })
    .await
    .map_err(|e| bad(format!("websocket 握手失败: {e}")))?;

    let (target_header, auth_header) = {
        let guard = headers.lock().unwrap_or_else(|e| e.into_inner());
        guard.clone()
    };

    let target_str = target_header
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| bad(format!("websocket miss target header : {}", pws::HEADER_TARGET)))?;
    let target = HostPort::parse(target_str).map_err(|e| bad(format!("websocket illegal target header: {e}")))?;

    if let Some(author) = author {
        if !authenticate(&author, auth_header.as_deref()).await {
            tracing::warn!("{port} 认证失败，拒绝连接 {}", fmt_addr(&peer));
            let mut ws = ws;
            let _ = ws
                .send(Message::Close(Some(CloseFrame {
                    code: CloseCode::Policy,
                    reason: "Unauthorized".into(),
                })))
                .await;
            // 走完整的关闭握手：等待对端回 Close/关闭，避免直接断链产生 RST，
            // 导致客户端读不到关闭帧（也就拿不到 1008 这个明确原因）
            let _ = tokio::time::timeout(Duration::from_secs(1), async {
                while let Some(Ok(msg)) = ws.next().await {
                    if matches!(msg, Message::Close(_)) {
                        break;
                    }
                }
            })
            .await;
            return Ok(());
        }
    }

    let target_stream = target
        .connect()
        .await
        .map_err(|e| bad(format!("连接目标 {target} 失败: {e}")))?;
    tracing::info!("{port} connected {}->{port}->{target}", fmt_addr(&peer));

    let (mut sink, mut stream_rx) = ws.split();
    let (mut target_rx, mut target_tx) = target_stream.into_split();

    let touch = Touch::new();
    let max_idle = shared.max_idle();
    let tick = Duration::from_millis(max_idle.clamp(100, 1000).max(100));
    let mut idle = tokio::time::interval(tick);
    idle.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let mut buf = vec![0u8; 16 * 1024];
    loop {
        tokio::select! {
            msg = stream_rx.next() => {
                match msg {
                    None => return Ok(()),
                    Some(Err(e)) => return Err(bad(format!("websocket 接收失败: {e}"))),
                    Some(Ok(Message::Binary(data))) => {
                        target_tx.write_all(&data).await?;
                        counter.bytes_in.fetch_add(data.len() as u64, std::sync::atomic::Ordering::Relaxed);
                        touch.hit();
                    }
                    Some(Ok(Message::Text(t))) => {
                        if t.as_str() == pws::COMMAND_CLOSE {
                            return Ok(());
                        }
                        tracing::error!("pws server ({port}) 收到未知命令：{t}");
                    }
                    Some(Ok(Message::Ping(p))) => { let _ = sink.send(Message::Pong(p)).await; }
                    Some(Ok(Message::Close(_))) => return Ok(()),
                    _ => {}
                }
            }
            r = target_rx.read(&mut buf) => {
                let n = r?;
                if n == 0 {
                    // 目标端关闭：先通知客户端再断开（与原实现一致）
                    let _ = sink.send(Message::text(pws::COMMAND_CLOSE)).await;
                    return Ok(());
                }
                sink.send(Message::binary(buf[..n].to_vec()))
                    .await
                    .map_err(|e| bad(format!("websocket 发送失败: {e}")))?;
                counter.bytes_out.fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
                touch.hit();
            }
            _ = idle.tick() => {
                if max_idle > 0 && touch.idle_ms() >= max_idle as i64 {
                    return Ok(());
                }
            }
        }
    }
}

/// 校验握手头里的 `Authorization: Basic base64(user:pass)`。
/// 未引用认证器时恒为 true。
async fn authenticate(author: &Author, authorization: Option<&str>) -> bool {
    let Some(value) = authorization.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let prefix = pws::BASIC_PREFIX;
    let head = match value.get(..prefix.len()) {
        Some(h) => h,
        None => return false,
    };
    if !head.eq_ignore_ascii_case(prefix) {
        return false;
    }
    let decoded = match B64.decode(value[pws::BASIC_PREFIX.len()..].trim()) {
        Ok(d) => d,
        Err(_) => return false,
    };
    let user_pass = match String::from_utf8(decoded) {
        Ok(s) => s,
        Err(_) => return false,
    };
    // 凭据中可能含有冒号，只按第一个冒号切分
    let Some((user, pass)) = user_pass.split_once(':') else {
        return false;
    };
    author.authenticate(user, pass).await
}

fn bad(msg: impl Into<String>) -> std::io::Error {
    std::io::Error::other(msg.into())
}
