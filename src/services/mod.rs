//! 各代理协议的服务端实现。
//!
//! 每个 service 都维护自己的 `(监听项 -> task handle)` 表，配置热更新时
//! 只增删变化的监听项，对应 Java 里 `Config.changeCallback_xxx` 的那套逻辑。

pub mod http;
pub mod intranet;
pub mod pws;
pub mod socks5;
pub mod socks5_udp;
pub mod tcp;
