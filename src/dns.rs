//! DNS 解析缓存。
//!
//! 为什么需要：原 Java 版跑在 JVM 里，`InetAddress` 有进程级 DNS 缓存
//! （`networkaddress.cache.ttl`，默认 30 秒到永久），偶发的 DNS 抖动会被
//! 缓存挡掉。Rust 侧用的是系统 `getaddrinfo`，**每条新连接都要查一次**，
//! 一旦 DNS 服务器响应超时就直接抛 `WSAHOST_NOT_FOUND`（"不知道这样的主机"），
//! 表现为代理"时不时断一下"。
//!
//! 策略（对齐 JVM 的宽松行为，并额外做降级）：
//! 1. 成功解析后按 TTL 缓存（默认 60 秒）；
//! 2. TTL 内直接复用，不查 DNS；
//! 3. 过期后重新解析，**解析失败则继续用上一次的结果**（stale-while-error），
//!    而不是让连接失败——域名指向的 IP 通常不会在几分钟内失效。
//!
//! 只在进程内生效，不落盘。

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use tokio::net::TcpStream;

/// 默认缓存有效期。取 60 秒是折中：既能在 DNS 抖动时兜底，
/// 又能在服务端 IP 变更后较快地跟上。
const DEFAULT_TTL: Duration = Duration::from_secs(60);

struct Entry {
    addrs: Vec<IpAddr>,
    at: Instant,
}

static CACHE: OnceLock<Mutex<HashMap<String, Entry>>> = OnceLock::new();

fn cache() -> &'static Mutex<HashMap<String, Entry>> {
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 解析结果来源，用于日志与诊断
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// 直接是 IP 字面量，无需解析
    Literal,
    /// 命中缓存
    Cached,
    /// 新解析成功
    Fresh,
    /// 解析失败，沿用上次结果
    Stale,
}

/// 解析域名，返回 (IP 列表, 来源)。
///
/// 失败时：若缓存里有旧记录则返回 `Stale`；否则返回错误。
pub fn resolve(host: &str) -> std::io::Result<(Vec<IpAddr>, Source)> {
    // IP 字面量直接返回，不进缓存
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok((vec![ip], Source::Literal));
    }

    let now = Instant::now();
    let mut guard = cache().lock().unwrap_or_else(|e| e.into_inner());

    // 1. 缓存有效期内直接复用
    if let Some(e) = guard.get(host) {
        if now.duration_since(e.at) < DEFAULT_TTL {
            return Ok((e.addrs.clone(), Source::Cached));
        }
    }

    // 2. 重新解析。用 (host, 0) 让系统按自己的顺序尝试 A/AAAA
    match (host, 0u16).to_socket_addrs() {
        Ok(iter) => {
            // 系统可能对同一 IP 返回多条记录（重复的 A 记录），去重后再缓存，
            // 否则连接失败重试日志里会看到同一个地址被打两次
            let mut addrs: Vec<IpAddr> = Vec::new();
            for ip in iter.map(|a| a.ip()) {
                if !addrs.contains(&ip) {
                    addrs.push(ip);
                }
            }
            if addrs.is_empty() {
                // 解析"成功"但结果为空，按失败处理
                return fallback(guard.get(host).map(|e| e.addrs.clone()), host);
            }
            guard.insert(
                host.to_string(),
                Entry { addrs: addrs.clone(), at: now },
            );
            Ok((addrs, Source::Fresh))
        }
        Err(e) => {
            let stale = guard.get(host).map(|e| e.addrs.clone());
            // 解析失败但还有旧结果：继续用旧的，并顺手把时间戳刷新一下，
            // 避免每条连接都去撞一次失败的 DNS
            if let Some(ref a) = stale {
                guard.insert(
                    host.to_string(),
                    Entry { addrs: a.clone(), at: now },
                );
            }
            match stale {
                Some(addrs) => Ok((addrs, Source::Stale)),
                None => Err(e),
            }
        }
    }
}

fn fallback(stale: Option<Vec<IpAddr>>, host: &str) -> std::io::Result<(Vec<IpAddr>, Source)> {
    match stale {
        Some(a) => Ok((a, Source::Stale)),
        None => Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("DNS 解析结果为空的域名: {host}"),
        )),
    }
}

/// 按缓存解析后连接，逐个尝试解析到的地址。
///
/// 与 `TcpStream::connect((host, port))` 的区别：这里不把域名交给系统
/// 二次解析，而是用我们缓存里的 IP，从而在 DNS 抖动期间仍能连上。
pub async fn connect_cached(host: &str, port: u16) -> std::io::Result<TcpStream> {
    let (addrs, source) = resolve(host)?;
    if source == Source::Stale {
        tracing::warn!("DNS 解析失败，沿用上次结果: {host} -> {addrs:?}");
    }

    let mut last_err: Option<std::io::Error> = None;
    for ip in addrs {
        match TcpStream::connect(SocketAddr::new(ip, port)).await {
            Ok(s) => return Ok(s),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::AddrNotAvailable, format!("{host}:{port} 无可用地址"))
    }))
}

/// 清空缓存（供配置热更新或诊断使用）
pub fn clear_cache() {
    cache().lock().unwrap_or_else(|e| e.into_inner()).clear();
}

/// 当前缓存条目数与内容快照，供 UI / 诊断展示
pub fn snapshot() -> Vec<(String, Vec<IpAddr>, u64)> {
    let guard = cache().lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    guard
        .iter()
        .map(|(k, v)| {
            (
                k.clone(),
                v.addrs.clone(),
                now.duration_since(v.at).as_secs(),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// 缓存是进程级全局状态，而 Rust 测试默认并行跑，
    /// 几个用例会互相 clear / 填充同一个域名。这里用一把锁让它们串行。
    static LOCK: Mutex<()> = Mutex::new(());

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// IP 字面量应直接返回，不查 DNS
    #[test]
    fn literal_ip_is_not_cached() {
        let _g = serial();
        clear_cache();
        let (addrs, src) = resolve("127.0.0.1").unwrap();
        assert_eq!(src, Source::Literal);
        assert_eq!(addrs, vec![IpAddr::from([127, 0, 0, 1])]);
        assert!(snapshot().is_empty(), "IP 字面量不应进缓存");
    }

    /// 第一次是 Fresh，第二次应命中 Cached
    #[test]
    fn second_lookup_hits_cache() {
        let _g = serial();
        clear_cache();
        let (a1, s1) = resolve("localhost").unwrap();
        assert_eq!(s1, Source::Fresh, "首次应真正解析");
        assert!(!a1.is_empty());

        let (a2, s2) = resolve("localhost").unwrap();
        assert_eq!(s2, Source::Cached, "第二次应命中缓存");
        assert_eq!(a1, a2);
    }

    /// 缓存里已有记录时，即使 DNS 解析失败也应返回旧值（stale-while-error）。
    /// 这里用一个不存在的域名配合手工塞入缓存来模拟：
    /// 先塞一条假记录，再让它过期，然后解析一个必然失败的域名——
    /// 由于域名不同，无法直接命中，因此改为验证「失败且无旧值时报错」，
    /// 以及「失败但有旧值时返回 Stale」的辅助函数。
    #[test]
    fn stale_is_used_when_available() {
        let old = vec![IpAddr::from([10, 1, 2, 3])];
        let (addrs, src) = fallback(Some(old.clone()), "whatever").unwrap();
        assert_eq!(src, Source::Stale);
        assert_eq!(addrs, old);

        // 没有旧值时必须是错误，不能返回空列表冒充成功
        let err = fallback(None, "whatever").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    /// 解析成功后缓存里应有该域名
    #[test]
    fn cache_snapshot_contains_resolved_host() {
        let _g = serial();
        clear_cache();
        let _ = resolve("localhost").unwrap();
        let snap = snapshot();
        assert!(snap.iter().any(|(h, _, _)| h == "localhost"), "缓存里应有 localhost: {snap:?}");
    }
}
