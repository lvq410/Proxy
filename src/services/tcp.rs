//! tcp 反向代理：把监听端口收到的流量原样转发到固定目标。
//!
//! 对应 Java 的 `TcpService`。目标连接可选经由 socks5 / http / pws 上游代理。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpStream;
use tokio::task::{JoinHandle, JoinSet};

use crate::app::Shared;
use crate::config::{Config, TcpConfig};
use crate::metrics::Counter;
use crate::net::{bind_any, fmt_addr, is_close_error, pipe_sockets, Touch};
use crate::protocol::{
    http_client_connect, proxy_host_port, pws_client_tunnel, socks5_client_connect, Protocol,
};

pub struct TcpService {
    tasks: HashMap<String, (TcpConfig, JoinHandle<()>)>,
}

impl TcpService {
    pub fn new() -> Self {
        Self { tasks: HashMap::new() }
    }

    pub fn apply(&mut self, cfg: &Config, shared: Arc<Shared>) {
        let mut desired: HashMap<String, TcpConfig> = HashMap::new();
        for c in &cfg.tcp {
            desired.insert(key(c), c.clone());
        }

        // 移除已删除或配置变化的监听
        self.tasks.retain(|k, (old, handle)| {
            let keep = desired.get(k).map(|new| new == old).unwrap_or(false);
            if !keep {
                handle.abort();
            }
            keep
        });

        for (k, c) in desired {
            if self.tasks.contains_key(&k) {
                continue;
            }
            let shared = shared.clone();
            let task_cfg = c.clone();
            let handle = tokio::spawn(async move { run_listener(shared, task_cfg).await });
            self.tasks.insert(k, (c, handle));
        }
    }
}

fn key(c: &TcpConfig) -> String {
    format!("{}|{}", c.host.as_deref().unwrap_or("*"), c.port)
}

async fn run_listener(shared: Arc<Shared>, cfg: TcpConfig) {
    let listener = match bind_any(cfg.host.as_deref(), cfg.port).await {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("{} tcp代理启动失败: {e}", short(&cfg));
            return;
        }
    };
    tracing::info!("{} tcp代理启动,目标 {}", short(&cfg), cfg.target);

    let counter = shared.metrics.counter("tcp", &cfg.port.to_string());
    let mut conns = JoinSet::new();

    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                conns.spawn(handle_conn(
                    shared.clone(),
                    cfg.clone(),
                    stream,
                    peer,
                    counter.clone(),
                ));
            }
            Err(e) => {
                // accept 失败通常是对端在排队阶段断开，休眠一下避免空转
                if !is_close_error(&e) {
                    tracing::warn!("{} accept err: {e}", short(&cfg));
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        while conns.try_join_next().is_some() {}
    }
}

fn short(c: &TcpConfig) -> String {
    match c.host.as_deref() {
        Some(h) if !h.is_empty() => format!("{h}:{}", c.port),
        _ => c.port.to_string(),
    }
}

async fn handle_conn(
    shared: Arc<Shared>,
    cfg: TcpConfig,
    client: TcpStream,
    peer: SocketAddr,
    counter: Arc<Counter>,
) {
    counter.on_open();
    let touch = Touch::new();
    let max_idle = shared.max_idle();
    let direction = format!("{}->{}->{}", fmt_addr(&peer), cfg.port, cfg.target);

    tracing::info!("{} connected {}", short(&cfg), direction);

    let result = match &cfg.proxy {
        None => match cfg.target.connect().await {
            Ok(target) => pipe_sockets(client, target, touch, max_idle, counter.clone()).await,
            Err(e) => Err(e),
        },
        Some(proxy) => match Protocol::parse(proxy.scheme()) {
            Some(Protocol::Socks5) => match proxy_host_port(proxy) {
                Ok(p) => match socks5_client_connect(&p, &cfg.target).await {
                    Ok(target) => {
                        pipe_sockets(client, target, touch, max_idle, counter.clone()).await
                    }
                    Err(e) => Err(e),
                },
                Err(e) => Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, e)),
            },
            Some(Protocol::Http) => match proxy_host_port(proxy) {
                Ok(p) => match http_client_connect(&p, &cfg.target).await {
                    Ok(target) => {
                        pipe_sockets(client, target, touch, max_idle, counter.clone()).await
                    }
                    Err(e) => Err(e),
                },
                Err(e) => Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, e)),
            },
            Some(Protocol::Pws) | Some(Protocol::Pwss) => {
                pws_client_tunnel(client, proxy, &cfg.target, touch, max_idle, counter.clone()).await
            }
            None => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("不支持的代理协议: {}", proxy.scheme()),
            )),
        },
    };

    counter.on_close();
    match result {
        Ok(()) => tracing::info!("{} disconnected {}", short(&cfg), direction),
        Err(e) if is_close_error(&e) => tracing::info!("{} disconnected {}", short(&cfg), direction),
        Err(e) => tracing::error!("{} connection {} err: {e}", short(&cfg), direction),
    }
}
