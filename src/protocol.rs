//! 协议常量与**客户端侧**握手实现。
//!
//! 对应 Java 的 `Protocol` + `ProtocolService` 中的 `*_client_connect` 部分：
//! 当 tcp 反向代理配置了 `proxy:` 时，需要由本进程扮演客户端，
//! 通过 socks5 / http / pws 协议把流量送到上游代理。

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use url::Url;

use crate::metrics::Counter;
use crate::net::{HostPort, Touch};

// ---------------------------------------------------------------- 常量

pub mod socks5 {
    pub const NO_AUTH: u8 = 0x00;
    /// 无可接受的方法：{VER=5, METHOD=0xFF}
    pub const NO_ACCEPTABLE: [u8; 2] = [5, 0xFF];
    /// 选择无认证：{VER=5, METHOD=0x00}
    pub const ACCEPTED: [u8; 2] = [5, 0x00];
    /// 失败响应（与 Java 版完全一致，BND 全零）
    pub const FAIL: [u8; 10] = [5, 1, 0, 1, 0, 0, 0, 0, 0, 0];
    /// 成功响应（与 Java 版完全一致，BND 全零而非实际绑定地址）
    pub const SUCCESS: [u8; 10] = [5, 0, 0, 1, 0, 0, 0, 0, 0, 0];
}

pub mod http {
    /// `CONNECT` 隧道建立后的响应，与 Java 版逐字节一致
    pub const ESTABLISHED: &[u8] =
        b"HTTP/1.0 200 Connection established\r\nProxy-Agent: lvt4j-SocketProxy/1.0\r\n\r\n";
}

pub mod pws {
    /// 请求头中携带目标服务地址
    pub const HEADER_TARGET: &str = "Pws-Target";
    /// 请求头中携带认证凭据，格式为 `Basic base64(user:pass)`
    pub const HEADER_AUTHORIZATION: &str = "Authorization";
    pub const BASIC_PREFIX: &str = "Basic ";
    /// WebSocket 文本帧命令：关闭
    pub const COMMAND_CLOSE: &str = "Close";
}

// ---------------------------------------------------------------- 协议枚举

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    Socks5,
    Http,
    Pws,
    Pwss,
}

impl Protocol {
    pub fn parse(scheme: &str) -> Option<Self> {
        match scheme.to_ascii_lowercase().as_str() {
            "socks5" => Some(Protocol::Socks5),
            "http" => Some(Protocol::Http),
            "pws" => Some(Protocol::Pws),
            "pwss" => Some(Protocol::Pwss),
            _ => None,
        }
    }
}

/// 解析 socks5/http 代理 URL 的 `host:port` 部分。
pub fn proxy_host_port(url: &Url) -> Result<HostPort, String> {
    let host = url.host_str().ok_or_else(|| format!("代理地址缺少 host: {url}"))?;
    let port = url.port().ok_or_else(|| format!("代理地址缺少端口: {url}"))?;
    Ok(HostPort::new(host, port))
}

// ---------------------------------------------------------------- socks5 客户端

/// 通过 socks5 代理连接目标服务，返回已建立隧道的连接。
///
/// 严格对齐 Java 的 `socks5_client_connect`：只支持版本 5、只支持无认证。
pub async fn socks5_client_connect(proxy: &HostPort, target: &HostPort) -> std::io::Result<TcpStream> {
    let mut s = proxy.connect().await?;

    s.write_all(&[5, 1, socks5::NO_AUTH]).await?;

    let mut ver = [0u8; 1];
    s.read_exact(&mut ver).await?;
    if ver[0] != 5 {
        return Err(bad(format!("server no acceptable socks5 ver : {}", ver[0])));
    }
    let mut method = [0u8; 1];
    s.read_exact(&mut method).await?;
    if method[0] != socks5::NO_AUTH {
        return Err(bad(format!("we only accept no auth but : {}", method[0])));
    }

    // 目标地址
    let mut req = vec![5u8, 1, 0];
    match target.literal_ip() {
        Some(ip) => {
            match ip {
                std::net::IpAddr::V4(v4) => {
                    req.push(1);
                    req.extend_from_slice(&v4.octets());
                }
                std::net::IpAddr::V6(v6) => {
                    req.push(4);
                    req.extend_from_slice(&v6.octets());
                }
            }
        }
        None => {
            let host = target.host.as_bytes();
            if host.len() > u8::MAX as usize {
                return Err(bad("目标域名过长"));
            }
            req.push(3);
            req.push(host.len() as u8);
            req.extend_from_slice(host);
        }
    }
    req.extend_from_slice(&target.port.to_be_bytes());
    s.write_all(&req).await?;

    // 响应：VER REP RSV ATYP ADDR PORT
    let mut head = [0u8; 4];
    s.read_exact(&mut head).await?;
    if head[0] != 5 {
        return Err(bad(format!("server no acceptable socks5 ver : {}", head[0])));
    }
    if head[1] != 0 {
        return Err(bad(format!("server response not success : {}", head[1])));
    }
    match head[3] {
        1 => {
            let mut addr = [0u8; 6]; // ipv4(4) + port(2)
            s.read_exact(&mut addr).await?;
        }
        3 => {
            let mut len = [0u8; 1];
            s.read_exact(&mut len).await?;
            let mut addr = vec![0u8; len[0] as usize + 2];
            s.read_exact(&mut addr).await?;
        }
        4 => {
            let mut addr = [0u8; 18]; // ipv6(16) + port(2)
            s.read_exact(&mut addr).await?;
        }
        other => return Err(bad(format!("no acceptable server addr type : {other}"))),
    }

    Ok(s)
}

// ---------------------------------------------------------------- http 客户端

/// 通过 http 代理（CONNECT 方法）连接目标服务。
pub async fn http_client_connect(proxy: &HostPort, target: &HostPort) -> std::io::Result<TcpStream> {
    let mut s = proxy.connect().await?;

    let handshake = format!("CONNECT {target} HTTP/1.0\r\nHost: {proxy}\r\n\r\n");
    s.write_all(handshake.as_bytes()).await?;

    let status_line = read_line(&mut s).await?;
    let line = String::from_utf8_lossy(&status_line);
    let parts: Vec<&str> = line.splitn(3, ' ').collect();
    if parts.len() != 3 {
        return Err(bad(format!("非法的http响应状态行 : {line}")));
    }
    if parts[1] != "200" {
        return Err(bad(format!("http响应状态码不是200 : {line}")));
    }

    // 消费剩余响应头，直到空行
    loop {
        let mut line = read_line(&mut s).await?;
        line.retain(|b| *b != b'\r');
        if line.len() == 1 {
            break;
        }
    }

    Ok(s)
}

/// 读取到 `\n` 为止（含 `\n`）。
async fn read_line(s: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(64);
    let mut b = [0u8; 1];
    loop {
        let n = s.read(&mut b).await?;
        if n == 0 {
            return Err(bad("读取过程中连接关闭"));
        }
        out.push(b[0]);
        if b[0] == b'\n' {
            return Ok(out);
        }
        if out.len() > 64 * 1024 {
            return Err(bad("头过长"));
        }
    }
}

// ---------------------------------------------------------------- pws 客户端

/// 把 `pws://` / `pwss://` 转成 WebSocket 的 `ws://` / `wss://`。
pub fn pws_to_ws(url: &Url) -> String {
    let scheme = match url.scheme() {
        "pwss" => "wss",
        _ => "ws",
    };
    let mut out = format!("{scheme}://{}", url.host_str().unwrap_or_default());
    if let Some(p) = url.port() {
        out.push_str(&format!(":{p}"));
    }
    out.push_str(url.path());
    if let Some(q) = url.query() {
        out.push('?');
        out.push_str(q);
    }
    out
}

/// 建立到 pws 服务端的 WebSocket 连接。
///
/// 不直接用 `connect_async(url)`：那个函数内部会自己解析域名，
/// DNS 抖动时直接失败（表现为代理"时不时断一下"）。
/// 这里先用缓存解析出 IP、自己建 TCP，再把已连接的 stream 交给
/// tungstenite 完成握手；URI 仍保留域名，因此 Host 头与 TLS SNI 都正确。
pub async fn pws_connect(
    url: &Url,
    target: &HostPort,
) -> std::io::Result<WebSocketStream<MaybeTlsStream<TcpStream>>> {
    let ws_url = pws_to_ws(url);
    let mut req = ws_url
        .as_str()
        .into_client_request()
        .map_err(|e| bad(format!("构造 websocket 请求失败: {e}")))?;

    req.headers_mut().insert(
        pws::HEADER_TARGET,
        target
            .to_string()
            .parse()
            .map_err(|e| bad(format!("非法的 Pws-Target: {e}")))?,
    );

    // URL 中的用户名密码作为 basic 认证凭据（对应 Java 的 uri.getUserInfo()）
    let userinfo = match (url.username(), url.password()) {
        (u, Some(p)) => format!("{u}:{p}"),
        ("", _) => String::new(),
        (u, None) => u.to_string(),
    };
    if !userinfo.is_empty() {
        use base64::engine::general_purpose::STANDARD as B64;
        use base64::Engine;
        let value = format!("{}{}", pws::BASIC_PREFIX, B64.encode(userinfo.as_bytes()));
        req.headers_mut().insert(
            pws::HEADER_AUTHORIZATION,
            value.parse().map_err(|e| bad(format!("非法的认证头: {e}")))?,
        );
    }

    // 缓存解析后自行建连
    let host = url
        .host_str()
        .ok_or_else(|| bad("websocket 地址缺少 host"))?
        .to_string();
    let port = url
        .port_or_known_default()
        .ok_or_else(|| bad("websocket 地址缺少端口"))?;
    let tcp = crate::dns::connect_cached(&host, port).await?;

    // 在已连接的 stream 上做 WebSocket 握手。
    // scheme 为 wss 时由 tungstenite 负责 TLS，SNI 取自请求 URI 里的域名。
    // 注意两个 API 都返回 (WebSocketStream, Response) 元组。
    if url.scheme() == "pwss" {
        let (ws, _resp) =
            tokio_tungstenite::client_async_tls_with_config(req, tcp, None, None)
                .await
                .map_err(|e| bad(format!("pws 连接失败: {e}")))?;
        Ok(ws)
    } else {
        // 非 TLS：把裸 TcpStream 包成 MaybeTlsStream，保持返回类型一致
        let (ws, _resp) = tokio_tungstenite::client_async(req, MaybeTlsStream::Plain(tcp))
            .await
            .map_err(|e| bad(format!("pws 连接失败: {e}")))?;
        Ok(ws)
    }
}

/// 以 pws 协议把本地连接与目标服务打通。
///
/// 数据走**二进制帧**，关闭命令走**文本帧 `Close`**——与原协议一致。
pub async fn pws_client_tunnel(
    src: TcpStream,
    url: &Url,
    target: &HostPort,
    touch: Touch,
    max_idle: u64,
    counter: Arc<Counter>,
) -> std::io::Result<()> {
    let ws = pws_connect(url, target).await?;
    let (mut sink, mut stream) = ws.split();
    let (mut src_r, mut src_w) = src.into_split();

    let mut buf = vec![0u8; 16 * 1024];
    let tick = Duration::from_millis(max_idle.clamp(100, 1000).max(100));
    let mut idle = tokio::time::interval(tick);
    idle.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            r = src_r.read(&mut buf) => {
                match r? {
                    0 => {
                        // 本地端关闭：先告诉对端，再走正常关闭握手
                        let _ = sink.send(Message::text(pws::COMMAND_CLOSE)).await;
                        let _ = sink.close().await;
                        return Ok(());
                    }
                    n => {
                        sink.send(Message::binary(buf[..n].to_vec()))
                            .await
                            .map_err(|e| bad(format!("pws 发送失败: {e}")))?;
                        counter.bytes_in.fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
                        touch.hit();
                    }
                }
            }
            msg = stream.next() => {
                match msg {
                    None => return Ok(()),
                    Some(Err(e)) => return Err(bad(format!("pws 接收失败: {e}"))),
                    Some(Ok(Message::Binary(data))) => {
                        src_w.write_all(&data).await?;
                        counter.bytes_out.fetch_add(data.len() as u64, std::sync::atomic::Ordering::Relaxed);
                        touch.hit();
                    }
                    Some(Ok(Message::Text(t))) => {
                        if t.as_str() == pws::COMMAND_CLOSE {
                            return Ok(());
                        }
                        tracing::error!("pws client 收到未知命令: {t}");
                    }
                    Some(Ok(Message::Ping(p))) => { let _ = sink.send(Message::Pong(p)).await; }
                    Some(Ok(Message::Close(_))) => return Ok(()),
                    _ => {}
                }
            }
            _ = idle.tick() => {
                if max_idle > 0 && touch.idle_ms() >= max_idle as i64 {
                    return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "idle timeout"));
                }
            }
        }
    }
}

// ---------------------------------------------------------------- 工具

fn bad(msg: impl Into<String>) -> std::io::Error {
    std::io::Error::other(msg.into())
}
