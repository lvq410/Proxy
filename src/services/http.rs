//! HTTP 代理服务端。
//!
//! 支持两类请求：
//! - `CONNECT host:port` 隧道（https/ssh 等任意 TCP 协议的常规用法）；
//! - 绝对 URI 的普通请求（`GET http://host/path HTTP/1.1`）。
//!
//! 握手格式与 Java 版逐字节一致，包括 `Proxy-Agent` 头。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::task::{JoinHandle, JoinSet};
use url::Url;

use crate::app::Shared;
use crate::config::Config;
use crate::metrics::Counter;
use crate::net::{bind_any, fmt_addr, is_close_error, pipe_sockets, HostPort, Touch};
use crate::protocol::http;

pub struct HttpService {
    tasks: HashMap<u16, JoinHandle<()>>,
}

impl HttpService {
    pub fn new() -> Self {
        Self { tasks: HashMap::new() }
    }

    pub fn apply(&mut self, cfg: &Config, shared: Arc<Shared>) {
        let desired: std::collections::HashSet<u16> = cfg.http.iter().copied().collect();

        self.tasks.retain(|port, handle| {
            let keep = desired.contains(port);
            if !keep {
                handle.abort();
            }
            keep
        });

        for &port in &desired {
            if self.tasks.contains_key(&port) {
                continue;
            }
            let shared = shared.clone();
            let handle = tokio::spawn(async move { run_listener(shared, port).await });
            self.tasks.insert(port, handle);
        }
    }
}

async fn run_listener(shared: Arc<Shared>, port: u16) {
    let listener = match bind_any(None, port).await {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("{port} http代理启动失败: {e}");
            return;
        }
    };
    tracing::info!("{port} http代理启动");

    let counter = shared.metrics.counter("http", &port.to_string());
    let mut conns = JoinSet::new();

    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                conns.spawn(handle_client(
                    shared.clone(),
                    port,
                    stream,
                    peer,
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
    client: TcpStream,
    peer: SocketAddr,
    counter: Arc<Counter>,
) {
    counter.on_open();
    let touch = Touch::new();
    let direction = format!("{}->{}", fmt_addr(&peer), port);
    let max_idle = shared.max_idle();

    let result = serve(port, client, peer, touch.clone(), max_idle, counter.clone()).await;
    counter.on_close();

    match result {
        Ok(()) => tracing::info!("{port} disconnected {direction}"),
        Err(e) if is_close_error(&e) => tracing::info!("{port} disconnected {direction}"),
        Err(e) => tracing::error!("{port} connection {direction} err: {e}"),
    }
}

async fn serve(
    port: u16,
    mut client: TcpStream,
    peer: SocketAddr,
    touch: Touch,
    max_idle: u64,
    counter: Arc<Counter>,
) -> std::io::Result<()> {
    let raw = read_line(&mut client).await?;
    let line = String::from_utf8_lossy(&raw[..raw.len().saturating_sub(1)]).to_string();
    let parts: Vec<&str> = line.splitn(3, ' ').collect();
    if parts.len() != 3 {
        return Err(reject(format!("非法的http请求状态行：{line}")));
    }

    let (target_str, target) = if parts[0] == "CONNECT" {
        (parts[1].to_string(), HostPort::parse(parts[1]).map_err(reject)?)
    } else {
        let url = Url::parse(parts[1]).map_err(|_| reject(format!("请求头中的目标地址非url : {}", parts[1])))?;
        let host = url
            .host_str()
            .ok_or_else(|| reject(format!("请求头中的目标地址非法 : {}", parts[1])))?;
        let port = url
            .port_or_known_default()
            .ok_or_else(|| reject(format!("请求头中的目标地址缺少端口 : {}", parts[1])))?;
        (format!("{host}:{port}"), HostPort::new(host, port))
    };

    let mut target_stream = target
        .connect()
        .await
        .map_err(|e| reject(format!("连接目标 {target_str} 失败 : {e}")))?;

    if parts[0] == "CONNECT" {
        // 消费请求剩余的头，直到空行
        loop {
            let mut line = read_line(&mut client).await?;
            line.retain(|b| *b != b'\r');
            if line.len() == 1 {
                break;
            }
        }
        client.write_all(http::ESTABLISHED).await?;
    } else {
        // 非 CONNECT：把请求行原样写给目标，其余部分由管道转发
        target_stream.write_all(&raw).await?;
    }

    tracing::info!("{port} connected {}->{port}->{target_str}", fmt_addr(&peer));

    pipe_sockets(client, target_stream, touch, max_idle, counter).await
}

/// 读取到 `\n` 为止（含 `\n`）
async fn read_line(s: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(64);
    let mut b = [0u8; 1];
    loop {
        let n = s.read(&mut b).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "读取过程中连接关闭",
            ));
        }
        out.push(b[0]);
        if b[0] == b'\n' {
            return Ok(out);
        }
        if out.len() > 64 * 1024 {
            return Err(reject("请求头过长"));
        }
    }
}

fn reject(msg: impl Into<String>) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, msg.into())
}
