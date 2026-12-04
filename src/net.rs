//! 网络基础设施：地址类型、双向转发、空闲回收。
//!
//! 原 Java 版用 `ChannelReader`/`ChannelWriter`/`ChannelTransmitter` 三套
//! 自研 Selector 线程来复用 IO（约 900 行胶水代码）。Rust 侧由 tokio 提供
//! 等价的 readiness 模型，一个连接一个 task 即可，代码量归零。

use std::fmt;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use serde::de::{self, Deserialize, Deserializer};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// 进程内单调时钟的起点。
///
/// 不用 `SystemTime` 是因为它会被系统校时影响，空闲回收一旦时钟回拨
/// 就会误杀连接（Java 版用的 `System.currentTimeMillis()` 存在该隐患）。
fn clock() -> &'static Instant {
    static CLOCK: OnceLock<Instant> = OnceLock::new();
    CLOCK.get_or_init(Instant::now)
}

/// 当前单调时钟毫秒数。
pub fn now_ms() -> i64 {
    clock().elapsed().as_millis() as i64
}

/// 主机与端口，对应 Java 侧的 guava `HostAndPort`。
///
/// 配置里写作 `host:port`；IPv6 写作 `[::1]:8080`。
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HostPort {
    pub host: String,
    pub port: u16,
}

impl HostPort {
    pub fn new(host: impl Into<String>, port: u16) -> Self {
        Self { host: host.into(), port }
    }

    /// 解析 `host:port`。
    ///
    /// 与 Java 版一致：缺少端口视为非法（原实现里 `validHostPort` 会因
    /// "缺少端口" 返回 null，最终导致配置校验失败）。
    pub fn parse(s: &str) -> Result<Self, String> {
        let s = s.trim();
        if s.is_empty() {
            return Err("空地址".into());
        }
        // IPv6：[::1]:8080
        if let Some(rest) = s.strip_prefix('[') {
            let (host, tail) = rest
                .split_once(']')
                .ok_or_else(|| format!("非法的地址: {s}"))?;
            let port = tail
                .strip_prefix(':')
                .ok_or_else(|| format!("缺少端口: {s}"))?
                .parse::<u16>()
                .map_err(|_| format!("非法的端口: {s}"))?;
            return Ok(Self::new(host, port));
        }
        let (host, port) = match s.rsplit_once(':') {
            Some(v) => v,
            None => return Err(format!("缺少端口: {s}")),
        };
        if host.is_empty() {
            return Err(format!("非法的地址: {s}"));
        }
        let port = port.parse::<u16>().map_err(|_| format!("非法的端口: {s}"))?;
        Ok(Self::new(host, port))
    }

    /// 是否是可以直接判定的 IP 字面量（不做 DNS 解析）。
    /// 对应 guava `InetAddresses.isInetAddress`，socks5 客户端据此选择 ATYP。
    pub fn literal_ip(&self) -> Option<IpAddr> {
        self.host.parse::<IpAddr>().ok()
    }

    /// 建立 TCP 连接。
    ///
    /// 走 DNS 缓存而不是 `TcpStream::connect((host, port))`：
    /// 后者每次都要调系统 `getaddrinfo`，DNS 抖动时直接失败；
    /// 缓存版在解析失败时能沿用上次的 IP（见 `dns` 模块说明）。
    pub async fn connect(&self) -> io::Result<TcpStream> {
        crate::dns::connect_cached(&self.host, self.port).await
    }
}

impl fmt::Display for HostPort {
    /// 与 guava 的 `toString` 对齐：IPv6 需要加方括号。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.host.contains(':') {
            write!(f, "[{}]:{}", self.host, self.port)
        } else {
            write!(f, "{}:{}", self.host, self.port)
        }
    }
}

impl std::str::FromStr for HostPort {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl<'de> Deserialize<'de> for HostPort {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        HostPort::parse(&s).map_err(de::Error::custom)
    }
}

/// 把 socket 地址格式化成日志/展示用的 `ip:port`（不带前导斜杠）。
pub fn fmt_addr(addr: &SocketAddr) -> String {
    addr.to_string()
}

/// 绑定监听端口，`host` 为空时绑定全部地址（对应 Java 传 null）。
pub async fn bind_any(host: Option<&str>, port: u16) -> io::Result<TcpListener> {
    match host.map(str::trim).filter(|h| !h.is_empty()) {
        Some(h) => TcpListener::bind((h, port)).await,
        None => TcpListener::bind(("0.0.0.0", port)).await,
    }
}

/// 判断是否为“对端正常关闭”这类无需打印错误日志的异常。
///
/// 对应 Java 的 `ProxyApp.isCloseException`：连接重置、管道中断都属于
/// 代理场景的常态，打 error 只会制造噪音。
pub fn is_close_error(e: &io::Error) -> bool {
    use io::ErrorKind::*;
    matches!(
        e.kind(),
        ConnectionReset
            | ConnectionAborted
            | BrokenPipe
            | UnexpectedEof
            | NotConnected
            | TimedOut
    )
}

/// 记录最近一次数据传输时间，用于空闲回收。
#[derive(Clone, Debug)]
pub struct Touch(Arc<AtomicI64>);

impl Touch {
    pub fn new() -> Self {
        Self(Arc::new(AtomicI64::new(now_ms())))
    }
    pub fn hit(&self) {
        self.0.store(now_ms(), Ordering::Relaxed);
    }
    pub fn idle_ms(&self) -> i64 {
        now_ms() - self.0.load(Ordering::Relaxed)
    }
}

impl Default for Touch {
    fn default() -> Self {
        Self::new()
    }
}

/// 空闲看门狗：超过 `max_idle` 毫秒无数据则返回。
///
/// `max_idle == 0` 表示不回收（Java 版 0 会立即回收所有连接，是个坑，
/// 这里按“关闭空闲回收”处理并在配置校验处提示）。
pub async fn idle_watchdog(touch: Touch, max_idle: u64) {
    if max_idle == 0 {
        std::future::pending::<()>().await;
    }
    let tick = Duration::from_millis(max_idle.clamp(100, 1000));
    loop {
        tokio::time::sleep(tick).await;
        if touch.idle_ms() >= max_idle as i64 {
            return;
        }
    }
}

async fn copy_dir<R, W>(r: &mut R, w: &mut W, touch: &Touch, bytes: &AtomicU64) -> io::Result<u64>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buf = vec![0u8; 16 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = r.read(&mut buf).await?;
        if n == 0 {
            return Ok(total);
        }
        w.write_all(&buf[..n]).await?;
        touch.hit();
        bytes.fetch_add(n as u64, Ordering::Relaxed);
        total += n as u64;
    }
}

/// 双向转发两条 TCP 连接。
///
/// 语义对齐 Java 的 `ChannelTransmitter`：**任意方向结束（EOF 或异常）
/// 就整体关闭**，而不是半关闭后等待另一方向。这与原实现一致，
/// 也避免了对端已断开却因另一方向静默而长时间挂住连接。
pub async fn pipe_sockets(
    a: TcpStream,
    b: TcpStream,
    touch: Touch,
    max_idle: u64,
    counter: Arc<crate::metrics::Counter>,
) -> io::Result<()> {
    let (mut ar, mut aw) = a.into_split();
    let (mut br, mut bw) = b.into_split();

    let up = {
        let touch = touch.clone();
        let counter = counter.clone();
        async move { copy_dir(&mut ar, &mut bw, &touch, &counter.bytes_in).await }
    };
    let down = {
        let touch = touch.clone();
        let counter = counter.clone();
        async move { copy_dir(&mut br, &mut aw, &touch, &counter.bytes_out).await }
    };

    tokio::select! {
        r = up => r.map(|_| ()),
        r = down => r.map(|_| ()),
        _ = idle_watchdog(touch, max_idle) => {
            Err(io::Error::new(io::ErrorKind::TimedOut, "idle timeout"))
        }
    }
}
