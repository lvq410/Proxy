//! 管理通道的客户端。
//!
//! 与代理侧 `src/admin.rs` 对应：Windows 走命名管道，Unix 走 socket。
//! **协议仍是 HTTP**，只是传输层换掉了，所以请求/响应格式与原来一致。
//!
//! 注意：`ADMIN_ENDPOINT` 必须与 `src/admin.rs` 里的同名常量保持一致——
//! 两个 bin 目标之间无法共享代码，只能各写一份。

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[cfg(windows)]
pub const ADMIN_ENDPOINT: &str = r"\\.\pipe\proxy-admin";
#[cfg(not(windows))]
pub const ADMIN_ENDPOINT: &str = "/tmp/proxy-admin.sock";

const TIMEOUT: Duration = Duration::from_millis(1500);

/// 与 `src/admin.rs` 的 `ENV_ADMIN_ENDPOINT` 同名：
/// 多实例/测试场景下用它区分各自的管道。
const ENV_ADMIN_ENDPOINT: &str = "PROXY_ADMIN_ENDPOINT";

/// 解析实际使用的通道地址
fn endpoint() -> String {
    std::env::var(ENV_ADMIN_ENDPOINT)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| ADMIN_ENDPOINT.to_string())
}

/// 发一个 GET 请求，返回响应体（去掉 HTTP 头）。
pub async fn get(path: &str) -> Result<String, String> {
    let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    raw_request(&req).await
}

/// 发一个无体 POST（用于 /dns/clear 这类动作）
pub async fn post(path: &str) -> Result<(), String> {
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    raw_request(&req).await.map(|_| ())
}

async fn raw_request(req: &str) -> Result<String, String> {
    // 超时包住整个收发：代理没起来时不能让 UI 卡住
    match tokio::time::timeout(TIMEOUT, do_request(req)).await {
        Ok(r) => r,
        Err(_) => Err("管理通道超时（代理未启动或忙碌）".to_string()),
    }
}

#[cfg(windows)]
async fn do_request(req: &str) -> Result<String, String> {
    use tokio::net::windows::named_pipe::ClientOptions;

    // 管道是单实例连接的：上一个客户端还没释放时 open 会返回 ERROR_PIPE_BUSY。
    // 代理侧每接受一个连接都会补建新实例，短暂重试即可。
    let mut client = None;
    for _ in 0..20 {
        match ClientOptions::new().open(endpoint()) {
            Ok(c) => {
                client = Some(c);
                break;
            }
            Err(e) => {
                // 2 = ERROR_FILE_NOT_FOUND（代理未启动），231 = ERROR_PIPE_BUSY（稍后重试）
                if e.raw_os_error() == Some(231) {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    continue;
                }
                return Err(format!("连接管理通道失败: {e}"));
            }
        }
    }
    let Some(mut client) = client else {
        return Err("管理通道忙，多次重试仍失败".to_string());
    };

    exchange(&mut client, req).await
}

#[cfg(not(windows))]
async fn do_request(req: &str) -> Result<String, String> {
    let mut client = tokio::net::UnixStream::connect(&endpoint())
        .await
        .map_err(|e| format!("连接管理通道失败: {e}"))?;
    exchange(&mut client, req).await
}

/// 在已建立的连接上收发一次 HTTP 请求
async fn exchange<S>(stream: &mut S, req: &str) -> Result<String, String>
where
    S: AsyncReadExt + AsyncWriteExt + Unpin,
{
    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| format!("写入失败: {e}"))?;
    stream.flush().await.ok();

    let mut raw = Vec::with_capacity(4096);
    stream
        .read_to_end(&mut raw)
        .await
        .map_err(|e| format!("读取失败: {e}"))?;

    Ok(parse_http_body(&raw))
}

/// 从原始 HTTP 响应里取出响应体
fn parse_http_body(raw: &[u8]) -> String {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4)
        .unwrap_or(0);

    let head = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
    let mut body = raw[split..].to_vec();

    // 简易 chunked 解码（axum 在 Connection: close 下可能用 chunked）
    if head.contains("transfer-encoding: chunked") {
        body = decode_chunked(&body);
    }
    String::from_utf8_lossy(&body).to_string()
}

fn decode_chunked(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let mut j = i;
        while j + 1 < raw.len() && !(raw[j] == b'\r' && raw[j + 1] == b'\n') {
            j += 1;
        }
        if j + 1 >= raw.len() {
            break;
        }
        let line = String::from_utf8_lossy(&raw[i..j]);
        let size_str = line.split(';').next().unwrap_or("").trim();
        let Ok(size) = usize::from_str_radix(size_str, 16) else { break };
        i = j + 2;
        if size == 0 {
            break;
        }
        let end = (i + size).min(raw.len());
        out.extend_from_slice(&raw[i..end]);
        i = end + 2;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_body() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi";
        assert_eq!(parse_http_body(raw), "hi");
    }

    #[test]
    fn parses_chunked_body() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
        assert_eq!(parse_http_body(raw), "hello");
    }

    #[test]
    fn endpoint_is_non_empty() {
        assert!(!ADMIN_ENDPOINT.is_empty());
    }
}
