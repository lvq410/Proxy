//! SOCKS5 代理服务端。
//!
//! 仅支持版本 5、仅支持无身份认证、仅支持 CONNECT 与 UDP ASSOCIATE
//! （BIND 不支持），与原 Java 实现的能力范围一致。

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::task::{JoinHandle, JoinSet};

use crate::app::Shared;
use crate::config::{Config, Socks5Config};
use crate::metrics::Counter;
use crate::net::{bind_any, fmt_addr, is_close_error, pipe_sockets, Touch};
use crate::protocol::socks5;

pub struct Socks5Service {
    tasks: HashMap<u16, (Socks5Config, JoinHandle<()>)>,
}

impl Socks5Service {
    pub fn new() -> Self {
        Self { tasks: HashMap::new() }
    }

    pub fn apply(&mut self, cfg: &Config, shared: Arc<Shared>) {
        let mut desired: HashMap<u16, Socks5Config> = HashMap::new();
        for e in &cfg.socks5 {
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
            let shared = shared.clone();
            let task_cfg = c.clone();
            let handle = tokio::spawn(async move { run_listener(shared, task_cfg).await });
            self.tasks.insert(port, (c, handle));
        }
    }
}

async fn run_listener(shared: Arc<Shared>, cfg: Socks5Config) {
    let port = cfg.port;
    let listener = match bind_any(None, port).await {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("{port} socks5代理启动失败: {e}");
            return;
        }
    };
    tracing::info!("{port} socks5代理启动");

    let counter = shared.metrics.counter("socks5", &port.to_string());
    let mut conns = JoinSet::new();

    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                conns.spawn(handle_client(
                    shared.clone(),
                    cfg.clone(),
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
    cfg: Socks5Config,
    client: TcpStream,
    peer: SocketAddr,
    counter: Arc<Counter>,
) {
    counter.on_open();
    let touch = Touch::new();
    let direction = format!("{}->{}", fmt_addr(&peer), cfg.port);

    let result = serve(&shared, &cfg, client, &touch, counter.clone()).await;
    counter.on_close();

    match result {
        Ok(()) => tracing::info!("{} disconnected {}", cfg.port, direction),
        Err(e) if is_close_error(&e) => tracing::info!("{} disconnected {}", cfg.port, direction),
        Err(e) => tracing::error!("{} connection {} err: {e}", cfg.port, direction),
    }
}

async fn serve(
    shared: &Arc<Shared>,
    cfg: &Socks5Config,
    mut client: TcpStream,
    touch: &Touch,
    counter: Arc<Counter>,
) -> std::io::Result<()> {
    let max_idle = shared.max_idle();

    // ---- 握手阶段
    let mut b = [0u8; 1];
    client.read_exact(&mut b).await?;
    if b[0] != 5 {
        client.write_all(&socks5::NO_ACCEPTABLE).await?;
        return Err(reject(format!("no acceptable socket ver : {}", b[0])));
    }
    client.read_exact(&mut b).await?;
    let nmethods = b[0];
    if nmethods == 0 {
        client.write_all(&socks5::NO_ACCEPTABLE).await?;
        return Err(reject("no acceptable nmethods : 0"));
    }
    let mut methods = vec![0u8; nmethods as usize];
    client.read_exact(&mut methods).await?;
    if !methods.contains(&socks5::NO_AUTH) {
        client.write_all(&socks5::NO_ACCEPTABLE).await?;
        return Err(reject(format!("only accept no auth but : {methods:?}")));
    }
    client.write_all(&socks5::ACCEPTED).await?;

    // ---- 请求阶段
    client.read_exact(&mut b).await?;
    if b[0] != 5 {
        client.write_all(&socks5::FAIL).await?;
        return Err(reject(format!("no acceptable socket ver : {}", b[0])));
    }
    client.read_exact(&mut b).await?;
    let cmd = b[0];

    // RSV
    client.read_exact(&mut b).await?;

    match cmd {
        1 => {
            // CONNECT
            let (host, port) = match read_target(&mut client).await? {
                Some(v) => v,
                None => {
                    client.write_all(&socks5::FAIL).await?;
                    return Err(reject("no acceptable addr"));
                }
            };
            // 用 (host, port) 让 tokio 依次尝试解析出的所有地址：
            // 只挑第一个会在 localhost 解析出 ::1 而目标只监听 IPv4 时误判失败
            match TcpStream::connect((host.as_str(), port)).await {
                Ok(target) => {
                    client.write_all(&socks5::SUCCESS).await?;
                    pipe_sockets(client, target, touch.clone(), max_idle, counter).await
                }
                Err(e) => {
                    client.write_all(&socks5::FAIL).await?;
                    Err(e)
                }
            }
        }
        3 => {
            // UDP ASSOCIATE：请求里的地址仅需消费掉
            if read_target(&mut client).await?.is_none() {
                client.write_all(&socks5::FAIL).await?;
                return Err(reject("no acceptable addr"));
            }
            udp_associate(cfg, &mut client, touch.clone(), max_idle, counter).await
        }
        other => {
            client.write_all(&socks5::FAIL).await?;
            Err(reject(format!("no acceptable cmd : {other}")))
        }
    }
}

/// 读取 ATYP + DST.ADDR + DST.PORT
///
/// 域名直接以字符串返回（交给 tokio 连接时做解析并逐个尝试），
/// 不在这里提前解析成单个 IP。
async fn read_target(client: &mut TcpStream) -> std::io::Result<Option<(String, u16)>> {
    let mut b = [0u8; 1];
    client.read_exact(&mut b).await?;
    let host = match b[0] {
        1 => {
            let mut addr = [0u8; 4];
            client.read_exact(&mut addr).await?;
            IpAddr::V4(Ipv4Addr::from(addr)).to_string()
        }
        3 => {
            client.read_exact(&mut b).await?;
            let len = b[0] as usize;
            if len == 0 {
                return Ok(None);
            }
            let mut domain = vec![0u8; len];
            client.read_exact(&mut domain).await?;
            let mut port = [0u8; 2];
            client.read_exact(&mut port).await?;
            let port = u16::from_be_bytes(port);
            return Ok(Some((String::from_utf8_lossy(&domain).to_string(), port)));
        }
        4 => {
            let mut addr = [0u8; 16];
            client.read_exact(&mut addr).await?;
            IpAddr::V6(Ipv6Addr::from(addr)).to_string()
        }
        _ => return Ok(None),
    };
    let mut port = [0u8; 2];
    client.read_exact(&mut port).await?;
    Ok(Some((host, u16::from_be_bytes(port))))
}

async fn udp_associate(
    cfg: &Socks5Config,
    client: &mut TcpStream,
    touch: Touch,
    max_idle: u64,
    counter: Arc<Counter>,
) -> std::io::Result<()> {
    let local_ip = client.local_addr()?.ip();
    let bind_ip = match &cfg.udp_advertise_host {
        Some(h) if !h.trim().is_empty() => match tokio::net::lookup_host((h.trim(), 0)).await {
            Ok(mut it) => match it.next() {
                Some(a) => a.ip(),
                None => local_ip,
            },
            Err(_) => local_ip,
        },
        _ => local_ip,
    };

    let udp = bind_udp(bind_ip, cfg.udp_port_min, cfg.udp_port_max).await?;
    let bound = udp.local_addr()?;

    // 通告给客户端的地址：配置了 udpAdvertiseHost 时用它，否则用实际绑定地址
    let advertise = match &cfg.udp_advertise_host {
        Some(h) if !h.trim().is_empty() => SocketAddr::new(bind_ip, bound.port()),
        _ => bound,
    };
    client.write_all(&build_response(advertise)).await?;

    tracing::info!("{} udp associated {}->udp:{}", cfg.port, fmt_addr(&client.peer_addr()?), bound.port());

    let client_ip = client.peer_addr()?.ip();
    let session = tokio::spawn(super::socks5_udp::run_session(
        udp,
        client_ip,
        touch.clone(),
        max_idle,
        counter,
    ));

    // TCP 控制连接一直保持到客户端关闭（RFC1928：UDP 关联随 TCP 连接结束而终止）
    let mut buf = [0u8; 256];
    loop {
        match client.read(&mut buf).await {
            Ok(0) => break,
            Ok(_) => touch.hit(),
            Err(_) => break,
        }
    }
    session.abort();
    Ok(())
}

async fn bind_udp(
    ip: IpAddr,
    min: Option<u16>,
    max: Option<u16>,
) -> std::io::Result<UdpSocket> {
    match (min, max) {
        (Some(min), Some(max)) if min <= max => {
            for p in min..=max {
                if let Ok(s) = UdpSocket::bind(SocketAddr::new(ip, p)).await {
                    return Ok(s);
                }
            }
            Err(std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                format!("UDP端口范围[{min},{max}]内无可用端口"),
            ))
        }
        _ => UdpSocket::bind(SocketAddr::new(ip, 0)).await,
    }
}

/// 构造带实际地址的 SOCKS5 响应：VER REP RSV ATYP BND.ADDR BND.PORT
fn build_response(addr: SocketAddr) -> Vec<u8> {
    let mut out = vec![5u8, 0, 0];
    match addr.ip() {
        IpAddr::V4(v4) => {
            out.push(1);
            out.extend_from_slice(&v4.octets());
        }
        IpAddr::V6(v6) => {
            out.push(4);
            out.extend_from_slice(&v6.octets());
        }
    }
    out.extend_from_slice(&addr.port().to_be_bytes());
    out
}

fn reject(msg: impl Into<String>) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, msg.into())
}
