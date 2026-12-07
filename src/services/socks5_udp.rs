//! SOCKS5 `UDP ASSOCIATE` 中继。
//!
//! 每个 UDP ASSOCIATE 会话持有独立的 UDP socket：来自客户端的报文解析
//! SOCKS5 UDP 头后转发给目标；来自目标（其它来源）的报文加上 SOCKS5 UDP
//! 头后回给客户端。对应 Java 的 `Socks5UdpRelay.Session`。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::UdpSocket;

use crate::metrics::Counter;
use crate::net::Touch;

/// 运行一个 UDP 中继会话，直到空闲超时或 UDP socket 出错。
pub async fn run_session(
    udp: UdpSocket,
    client_ip: IpAddr,
    touch: Touch,
    max_idle: u64,
    counter: Arc<Counter>,
) -> std::io::Result<()> {
    let mut buf = vec![0u8; 65536];
    // 记录客户端 UDP 源地址：中继用同一个 socket 同时收发，
    // 只能靠“是否来自客户端”来区分方向
    let mut client_addr: Option<SocketAddr> = None;

    let tick = Duration::from_millis(max_idle.clamp(100, 1000).max(100));
    let mut idle = tokio::time::interval(tick);
    idle.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            r = udp.recv_from(&mut buf) => {
                let (n, sender) = r?;
                let from_client = match client_addr {
                    Some(addr) => addr == sender,
                    None => sender.ip() == client_ip,
                };

                if from_client {
                    client_addr = Some(sender);
                    if let Some((target, offset)) = parse_header(&buf[..n]).await {
                        let _ = udp.send_to(&buf[offset..n], target).await;
                        counter.bytes_in.fetch_add((n - offset) as u64, Ordering::Relaxed);
                        touch.hit();
                    }
                } else if let Some(client) = client_addr {
                    let packet = wrap_reply(&sender, &buf[..n]);
                    let _ = udp.send_to(&packet, client).await;
                    counter.bytes_out.fetch_add(n as u64, Ordering::Relaxed);
                    touch.hit();
                }
            }
            _ = idle.tick() => {
                if max_idle > 0 && touch.idle_ms() >= max_idle as i64 {
                    return Ok(());
                }
            }
        }
    }
}

/// 解析 SOCKS5 UDP 请求头，返回（目标地址，数据起始偏移）。
/// 格式：RSV(2) FRAG(1) ATYP(1) ADDR PORT DATA
async fn parse_header(buf: &[u8]) -> Option<(SocketAddr, usize)> {
    if buf.len() < 4 {
        return None;
    }
    // RSV(2) + FRAG(1) + ATYP(1)
    if buf[2] != 0 {
        return None; // 丢弃分片包
    }
    let atyp = buf[3];
    let mut idx = 4;
    let ip: IpAddr;
    match atyp {
        1 => {
            if buf.len() < idx + 4 + 2 {
                return None;
            }
            ip = IpAddr::V4(Ipv4Addr::new(buf[idx], buf[idx + 1], buf[idx + 2], buf[idx + 3]));
            idx += 4;
        }
        3 => {
            if buf.len() < idx + 1 {
                return None;
            }
            let len = buf[idx] as usize;
            idx += 1;
            if buf.len() < idx + len + 2 {
                return None;
            }
            let domain = std::str::from_utf8(&buf[idx..idx + len]).ok()?;
            idx += len;
            // 端口在后面，先解析出来用于 DNS
            let port = u16::from_be_bytes([buf[idx], buf[idx + 1]]);
            let resolved = tokio::net::lookup_host((domain, port)).await.ok()?.next()?;
            idx += 2;
            return Some((resolved, idx));
        }
        4 => {
            if buf.len() < idx + 16 + 2 {
                return None;
            }
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&buf[idx..idx + 16]);
            ip = IpAddr::V6(Ipv6Addr::from(octets));
            idx += 16;
        }
        _ => return None,
    }
    if buf.len() < idx + 2 {
        return None;
    }
    let port = u16::from_be_bytes([buf[idx], buf[idx + 1]]);
    idx += 2;
    Some((SocketAddr::new(ip, port), idx))
}

/// 把目标回包包装成 SOCKS5 UDP 响应：RSV(2)=0 FRAG(1)=0 ATYP ADDR PORT DATA
fn wrap_reply(sender: &SocketAddr, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(22 + data.len());
    out.extend_from_slice(&[0, 0, 0]);
    match sender.ip() {
        IpAddr::V4(v4) => {
            out.push(1);
            out.extend_from_slice(&v4.octets());
        }
        IpAddr::V6(v6) => {
            out.push(4);
            out.extend_from_slice(&v6.octets());
        }
    }
    out.extend_from_slice(&sender.port().to_be_bytes());
    out.extend_from_slice(data);
    out
}
