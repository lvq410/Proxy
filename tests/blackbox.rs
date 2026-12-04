//! 黑盒集成测试：启动真实的 `proxy` 二进制，通过真实端口验证各协议。
//!
//! 原 Java 单测是白盒的（用反射把 Service、ChannelReader 等注入 Spring 容器），
//! 无法直接驱动 Rust 二进制；这里改为对齐它们的**线上断言**：
//! 起真实服务、按协议收发字节、校验结果。覆盖 tcp / socks5 / socks5-udp /
//! http(CONNECT+绝对URI) / pws(含认证) / 内网穿透 / 管理接口。

use std::net::TcpListener as StdTcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64URL;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

// ==================================================================
// 测试基础设施
// ==================================================================

struct ProxyProc {
    child: Child,
    dir: PathBuf,
}

impl Drop for ProxyProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // 兜底：万一被测进程又派生了子进程（例如误进 GUI 模式后自动拉起代理），
        // 按 pid 文件补杀，避免测试结束后留下一堆孤儿进程。
        // 这不是理论上多余——误进 GUI 模式真的发生过，弹出了一批界面窗口。
        if let Ok(text) = std::fs::read_to_string(self.dir.join("pid")) {
            if let Ok(pid) = text.trim().parse::<u32>() {
                #[cfg(windows)]
                {
                    let _ = std::process::Command::new("taskkill")
                        .args(["/F", "/PID", &pid.to_string()])
                        .output();
                }
                #[cfg(not(windows))]
                {
                    let _ = std::process::Command::new("kill").arg(pid.to_string()).status();
                }
            }
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let p = std::env::temp_dir().join(format!(
        "proxy-rs-test-{}-{}-{}",
        tag,
        std::process::id(),
        nanos
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// 取一个当前空闲的端口（绑定后立即释放）
fn free_port() -> u16 {
    StdTcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// 每个测试用独立的管道名。
///
/// 命名管道名字全系统唯一：如果沿用默认名，本机跑着的正式实例会占住它，
/// 测试进程起不来管道，反而连到正式实例上——表现为"数据对不上"。
async fn start_proxy(tag: &str, cfg: &str) -> (ProxyProc, PathBuf) {
    start_proxy_with_pipe(tag, cfg, &default_pipe(tag)).await
}

fn default_pipe(tag: &str) -> String {
    #[cfg(windows)]
    {
        // 用拼接而不是字面量，避免源码里的反斜杠被多层转义搞错
        let bs = '\\';
        format!(
            "{bs}{bs}.{bs}pipe{bs}proxy-test-{tag}-{}",
            std::process::id()
        )
    }
    #[cfg(not(windows))]
    {
        format!("/tmp/proxy-test-{tag}-{}.sock", std::process::id())
    }
}

async fn start_proxy_with_pipe(
    tag: &str,
    cfg: &str,
    pipe: &str,
) -> (ProxyProc, PathBuf) {
    let dir = temp_dir(tag);
    let cfg_path = dir.join("application.yml");
    std::fs::write(&cfg_path, cfg).unwrap();

    let stdout = std::fs::File::create(dir.join("stdout.log")).unwrap();
    let stderr = std::fs::File::create(dir.join("stderr.log")).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_proxy"))
        // **必须**带 --agent：不带参数会进 GUI 模式，
        // 测试就会为每个用例弹出一个界面窗口（已踩过）。
        .arg("--agent")
        .arg(&cfg_path)
        .current_dir(&dir)
        // 关键：让这个实例用独立的管道名，不与正式实例/其它测试冲突
        .env("PROXY_ADMIN_ENDPOINT", pipe)
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .spawn()
        .expect("启动 proxy 二进制失败");

    (ProxyProc { child, dir: dir.clone() }, dir)
}

async fn wait_port(port: u16) {
    for _ in 0..200 {
        if TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("端口 {port} 在 10 秒内未就绪");
}

/// 回显服务：把收到的字节原样写回
async fn echo_server() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = l.accept().await else { return };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                loop {
                    match s.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if s.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            });
        }
    });
    port
}

/// 最小的 HTTP 服务：读完整请求头后返回固定响应
async fn http_server() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = l.accept().await else { return };
            tokio::spawn(async move {
                // 必须读完整请求头再响应：代理是先写请求行、再管道转发剩余头部的，
                // 只读一次就拿到的可能只是请求行
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match timeout(deadline - tokio::time::Instant::now(), s.read(&mut chunk)).await {
                        Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                        Ok(Ok(n)) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let _ = s
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi")
                    .await;
                let _ = s.shutdown().await;
            });
        }
    });
    port
}

async fn read_exact_n(s: &mut TcpStream, n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    s.read_exact(&mut buf).await.unwrap();
    buf
}

async fn read_until(s: &mut TcpStream, needle: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut b = [0u8; 1];
    loop {
        let n = s.read(&mut b).await.unwrap();
        if n == 0 {
            panic!("连接提前关闭，已读: {:?}", String::from_utf8_lossy(&out));
        }
        out.push(b[0]);
        if out.ends_with(needle) {
            return out;
        }
        assert!(out.len() < 64 * 1024, "响应过长");
    }
}

fn base_config(admin_port: u16) -> String {
    format!(
        "maxIdleTime: 30000\nadmin:\n  enabled: true\n  port: {admin_port}\nlogging:\n  file: logs/proxy.log\n  level:\n    root: info\n"
    )
}

// ==================================================================
// tcp 反向代理
// ==================================================================

#[tokio::test]
async fn tcp_reverse_proxy() {
    let echo = echo_server().await;
    let listen = free_port();
    let admin = free_port();

    let mut cfg = base_config(admin);
    cfg.push_str(&format!(
        "tcp:\n- port: {listen}\n  target: 127.0.0.1:{echo}\n"
    ));

    let (_p, _dir) = start_proxy("tcp", &cfg).await;
    wait_port(listen).await;

    let mut s = TcpStream::connect(("127.0.0.1", listen)).await.unwrap();
    s.write_all(b"hello-tcp").await.unwrap();
    assert_eq!(read_exact_n(&mut s, 9).await, b"hello-tcp");
}

#[tokio::test]
async fn tcp_reverse_proxy_with_host_bind() {
    let echo = echo_server().await;
    let listen = free_port();
    let admin = free_port();

    let mut cfg = base_config(admin);
    cfg.push_str(&format!(
        "tcp:\n- host: 127.0.0.1\n  port: {listen}\n  target: 127.0.0.1:{echo}\n"
    ));

    let (_p, _dir) = start_proxy("tcp-host", &cfg).await;
    wait_port(listen).await;

    let mut s = TcpStream::connect(("127.0.0.1", listen)).await.unwrap();
    s.write_all(b"x").await.unwrap();
    assert_eq!(read_exact_n(&mut s, 1).await, b"x");
}

// ==================================================================
// socks5
// ==================================================================

async fn socks5_connect(port: u16, target_host: &str, target_port: u16) -> TcpStream {
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    // 握手：VER=5, NMETHODS=1, NOAUTH
    s.write_all(&[5, 1, 0]).await.unwrap();
    assert_eq!(read_exact_n(&mut s, 2).await, vec![5, 0]);

    let mut req = vec![5u8, 1, 0];
    match target_host.parse::<std::net::Ipv4Addr>() {
        Ok(ip) => {
            req.push(1);
            req.extend_from_slice(&ip.octets());
        }
        Err(_) => {
            req.push(3);
            req.push(target_host.len() as u8);
            req.extend_from_slice(target_host.as_bytes());
        }
    }
    req.extend_from_slice(&target_port.to_be_bytes());
    s.write_all(&req).await.unwrap();

    let resp = read_exact_n(&mut s, 10).await;
    assert_eq!(resp[0], 5, "VER");
    assert_eq!(resp[1], 0, "REP 应为成功");
    s
}

#[tokio::test]
async fn socks5_connect_by_ip() {
    let echo = echo_server().await;
    let proxy = free_port();
    let admin = free_port();

    let mut cfg = base_config(admin);
    cfg.push_str(&format!("socks5:\n- {proxy}\n"));

    let (_p, _dir) = start_proxy("socks5-ip", &cfg).await;
    wait_port(proxy).await;

    let mut s = socks5_connect(proxy, "127.0.0.1", echo).await;
    s.write_all(b"via-socks5").await.unwrap();
    assert_eq!(read_exact_n(&mut s, 10).await, b"via-socks5");
}

#[tokio::test]
async fn socks5_connect_by_domain() {
    let echo = echo_server().await;
    let proxy = free_port();
    let admin = free_port();

    let mut cfg = base_config(admin);
    cfg.push_str(&format!("socks5:\n- {proxy}\n"));

    let (_p, _dir) = start_proxy("socks5-domain", &cfg).await;
    wait_port(proxy).await;

    let mut s = socks5_connect(proxy, "localhost", echo).await;
    s.write_all(b"domain").await.unwrap();
    assert_eq!(read_exact_n(&mut s, 6).await, b"domain");
}

#[tokio::test]
async fn socks5_rejects_unknown_version() {
    let proxy = free_port();
    let admin = free_port();
    let mut cfg = base_config(admin);
    cfg.push_str(&format!("socks5:\n- {proxy}\n"));

    let (_p, _dir) = start_proxy("socks5-bad", &cfg).await;
    wait_port(proxy).await;

    let mut s = TcpStream::connect(("127.0.0.1", proxy)).await.unwrap();
    s.write_all(&[4, 1, 0]).await.unwrap();
    // 应回 {5, 0xFF}；对端也可能直接关闭（还有未读字节时会产生 RST），两者都算拒绝
    let mut resp = [0u8; 2];
    match s.read_exact(&mut resp).await {
        Ok(_) => assert_eq!(resp, [5, 0xFF]),
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
        Err(e) => panic!("非预期错误: {e}"),
    }
}

#[tokio::test]
async fn socks5_udp_associate() {
    // UDP 回显服务
    let udp_echo = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let udp_echo_port = udp_echo.local_addr().unwrap().port();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 2048];
        loop {
            let Ok((n, from)) = udp_echo.recv_from(&mut buf).await else { return };
            let _ = udp_echo.send_to(&buf[..n], from).await;
        }
    });

    let proxy = free_port();
    let admin = free_port();
    let mut cfg = base_config(admin);
    cfg.push_str(&format!("socks5:\n- {proxy}\n"));

    let (_p, _dir) = start_proxy("socks5-udp", &cfg).await;
    wait_port(proxy).await;

    let mut s = TcpStream::connect(("127.0.0.1", proxy)).await.unwrap();
    s.write_all(&[5, 1, 0]).await.unwrap();
    assert_eq!(read_exact_n(&mut s, 2).await, vec![5, 0]);
    // UDP ASSOCIATE，地址填 0.0.0.0:0
    s.write_all(&[5, 3, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();

    let resp = read_exact_n(&mut s, 10).await;
    assert_eq!(resp[1], 0, "UDP ASSOCIATE 应成功");
    let relay = std::net::SocketAddr::from((
        [resp[4], resp[5], resp[6], resp[7]],
        u16::from_be_bytes([resp[8], resp[9]]),
    ));

    let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    // 构造 SOCKS5 UDP 头 + 数据
    let mut packet = vec![0u8, 0, 0, 1, 127, 0, 0, 1];
    packet.extend_from_slice(&udp_echo_port.to_be_bytes());
    packet.extend_from_slice(b"udp-payload");
    client.send_to(&packet, relay).await.unwrap();

    let mut buf = vec![0u8; 2048];
    let (n, _) = timeout(Duration::from_secs(5), client.recv_from(&mut buf))
        .await
        .expect("UDP 回包超时")
        .unwrap();
    // 去掉 SOCKS5 UDP 头（10 字节 ipv4）后应为原始数据
    assert_eq!(&buf[10..n], b"udp-payload");

    // TCP 控制连接仍保持
    drop(s);
}

// ==================================================================
// http
// ==================================================================

#[tokio::test]
async fn http_connect_tunnel() {
    let echo = echo_server().await;
    let proxy = free_port();
    let admin = free_port();
    let mut cfg = base_config(admin);
    cfg.push_str(&format!("http:\n- {proxy}\n"));

    let (_p, _dir) = start_proxy("http-connect", &cfg).await;
    wait_port(proxy).await;

    let mut s = TcpStream::connect(("127.0.0.1", proxy)).await.unwrap();
    let req = format!("CONNECT 127.0.0.1:{echo} HTTP/1.0\r\nHost: 127.0.0.1:{proxy}\r\n\r\n");
    s.write_all(req.as_bytes()).await.unwrap();

    let resp = read_until(&mut s, b"\r\n\r\n").await;
    let text = String::from_utf8_lossy(&resp);
    assert!(text.contains("200 Connection established"), "响应: {text}");

    s.write_all(b"through-connect").await.unwrap();
    assert_eq!(read_exact_n(&mut s, 15).await, b"through-connect");
}

#[tokio::test]
async fn http_absolute_uri() {
    let target = http_server().await;
    let proxy = free_port();
    let admin = free_port();
    let mut cfg = base_config(admin);
    cfg.push_str(&format!("http:\n- {proxy}\n"));

    let (_p, dir) = start_proxy("http-direct", &cfg).await;
    wait_port(proxy).await;

    let mut s = TcpStream::connect(("127.0.0.1", proxy)).await.unwrap();
    let req = format!(
        "GET http://127.0.0.1:{target}/hello HTTP/1.1\r\nHost: 127.0.0.1:{target}\r\n\r\n"
    );
    s.write_all(req.as_bytes()).await.unwrap();

    let resp = timeout(Duration::from_secs(5), async {
        let mut out = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            let n = s.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
            if out.windows(2).any(|w| w == b"hi") {
                break;
            }
        }
        out
    })
    .await
    .expect("等待响应超时");

    let log = std::fs::read_to_string(dir.join("stdout.log")).unwrap_or_default();
    let text = String::from_utf8_lossy(&resp);
    assert!(text.contains("200 OK"), "响应: {text}\n代理日志:\n{log}");
    assert!(text.ends_with("hi"), "响应: {text}\n代理日志:\n{log}");
}

// ==================================================================
// pws
// ==================================================================

async fn ws_connect(
    port: u16,
    target: &str,
    authorization: Option<&str>,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>> {
    let url = format!("ws://127.0.0.1:{port}/");
    let mut req = url.as_str().into_client_request().unwrap();
    req.headers_mut()
        .insert("Pws-Target", target.parse().unwrap());
    if let Some(a) = authorization {
        req.headers_mut().insert("Authorization", a.parse().unwrap());
    }
    let (ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    ws
}

#[tokio::test]
async fn pws_roundtrip() {
    let echo = echo_server().await;
    let pws = free_port();
    let admin = free_port();
    let mut cfg = base_config(admin);
    cfg.push_str(&format!("pws:\n- {pws}\n"));

    let (_p, _dir) = start_proxy("pws", &cfg).await;
    wait_port(pws).await;

    let mut ws = ws_connect(pws, &format!("127.0.0.1:{echo}"), None).await;
    ws.send(Message::binary(b"pws-data".to_vec())).await.unwrap();

    let msg = timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("等待回包超时")
        .unwrap()
        .unwrap();
    assert_eq!(msg, Message::binary(b"pws-data".to_vec()));

    // 文本帧 Close 应关闭连接
    ws.send(Message::text("Close")).await.unwrap();
    let _ = timeout(Duration::from_secs(5), ws.next()).await;
}

/// 生成与 Java 版兼容的凭据：base64url(salt) : base64url(sha256(salt||token))
fn credential(token: &str, salt: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(salt);
    h.update(token.as_bytes());
    format!(
        "{}:{}",
        B64URL.encode(salt),
        B64URL.encode(h.finalize())
    )
}

#[tokio::test]
async fn pws_auth() {
    let echo = echo_server().await;
    let pws = free_port();
    let admin = free_port();
    let dir = temp_dir("pws-auth-files");

    let salt = [7u8; 16];
    let token = "s3cret-token";
    let users = format!(
        r#"{{"admin":"{}","users":[{{"username":"u1","credential":"{}","remark":"test","enabled":true,"createdAt":0}}]}}"#,
        credential("admin-token", &salt),
        credential(token, &salt)
    );
    let users_path = dir.join("users.json");
    std::fs::write(&users_path, users).unwrap();

    let mut cfg = base_config(admin);
    cfg.push_str(&format!(
        "pws:\n- port: {pws}\n  auth:\n    authorId: local-token\nauth:\n  authors:\n  - id: local-token\n    type: LocalToken\n    args:\n      userStore: {}\n",
        users_path.display().to_string().replace('\\', "/")
    ));

    let (_p, _dir) = start_proxy("pws-auth", &cfg).await;
    wait_port(pws).await;

    // 正确凭据
    let auth = format!("Basic {}", base64_std(&format!("u1:{token}")));
    let mut ws = ws_connect(pws, &format!("127.0.0.1:{echo}"), Some(&auth)).await;
    ws.send(Message::binary(b"authed".to_vec())).await.unwrap();
    let msg = timeout(Duration::from_secs(5), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(msg, Message::binary(b"authed".to_vec()));

    // 错误凭据：连接会被以 1008 关闭，不应发生数据回显
    let bad = format!("Basic {}", base64_std("u1:wrong"));
    let mut ws = ws_connect(pws, &format!("127.0.0.1:{echo}"), Some(&bad)).await;
    let _ = ws.send(Message::binary(b"nope".to_vec())).await;
    match timeout(Duration::from_secs(5), ws.next()).await {
        Ok(Some(Ok(Message::Close(_)))) | Ok(None) => {}
        // 对端也可能直接断链产生 RST，同样视为拒绝
        Ok(Some(Err(_))) => {}
        other => panic!("期望连接被关闭，实际: {other:?}"),
    }
}

fn base64_std(s: &str) -> String {
    use base64::engine::general_purpose::STANDARD;
    STANDARD.encode(s.as_bytes())
}

// ==================================================================
// 内网穿透
// ==================================================================

#[tokio::test]
async fn intranet_entry_relay() {
    let echo = echo_server().await;
    let entry_port = free_port();
    let relay_port = free_port();
    let admin = free_port();

    let mut cfg = base_config(admin);
    cfg.push_str(&format!(
        "intranet:\n- type: entry\n  port: {entry_port}\n  relay: {relay_port}\n  heartbeatInterval: 200\n  heartbeatMissTimeout: 5000\n\
         - type: relay\n  entry: 127.0.0.1:{relay_port}\n  target: 127.0.0.1:{echo}\n  heartbeatInterval: 200\n  heartbeatMissTimeout: 5000\n"
    ));

    let (_p, dir) = start_proxy("intranet", &cfg).await;
    // 注意：不能去探测 relay 端口——任何 TCP 连接都会被 entry 当作新 relay 接入，
    // 从而踢掉正在使用的链路（与原 Java 实现行为一致）
    wait_port(entry_port).await;

    // relay 与 entry 建立长连接需要一点时间
    let mut ok = false;
    for _ in 0..100 {
        let mut c = TcpStream::connect(("127.0.0.1", entry_port)).await.unwrap();
        c.write_all(b"tunnel").await.unwrap();
        if timeout(Duration::from_millis(300), read_exact_n_opt(&mut c, 6))
            .await
            .ok()
            .flatten()
            .as_deref()
            == Some(b"tunnel".as_slice())
        {
            ok = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let log = std::fs::read_to_string(dir.join("stdout.log")).unwrap_or_default();
    assert!(ok, "内网穿透未打通\n代理日志:\n{log}");
}

async fn read_exact_n_opt(s: &mut TcpStream, n: usize) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; n];
    s.read_exact(&mut buf).await.ok()?;
    Some(buf)
}

// ==================================================================
// 管理接口 / 自监控
// ==================================================================

// ---- 管理通道（命名管道 / Unix socket）客户端 ----
//
// 管理接口不再监听 TCP 端口，测试必须走管道。

/// 通过管理通道发一个原始 HTTP 请求，返回完整响应文本
async fn admin_request_at(pipe: &str, req: &str) -> String {
    // 代理启动后管道可能需要一点时间就绪，重试到超时
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(resp) = try_admin_request(pipe, req).await {
            return resp;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("管理通道 10 秒内未就绪: {pipe}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(windows)]
async fn try_admin_request(pipe: &str, req: &str) -> Option<String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    // ClientOptions::open 是同步阻塞的，放到阻塞线程池里避免卡住运行时
    let ep = pipe.to_string();
    let mut c = tokio::task::spawn_blocking(move || {
        tokio::net::windows::named_pipe::ClientOptions::new().open(&ep)
    })
    .await
    .ok()?
    .ok()?;

    c.write_all(req.as_bytes()).await.ok()?;
    let mut raw = Vec::new();
    c.read_to_end(&mut raw).await.ok()?;
    if raw.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(&raw).to_string())
}

#[cfg(not(windows))]
async fn try_admin_request(pipe: &str, req: &str) -> Option<String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut c = tokio::net::UnixStream::connect(pipe).await.ok()?;
    c.write_all(req.as_bytes()).await.ok()?;
    let mut raw = Vec::new();
    c.read_to_end(&mut raw).await.ok()?;
    if raw.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(&raw).to_string())
}

/// 便捷：对指定管道 GET 一个路径
async fn admin_get_at(pipe: &str, path: &str) -> String {
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    );
    admin_request_at(pipe, &req).await
}


async fn http_request(port: u16, req: &str) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match timeout(Duration::from_secs(3), s.read(&mut buf)).await {
            Ok(Ok(0)) | Err(_) => break,
            Ok(Ok(n)) => {
                out.extend_from_slice(&buf[..n]);
                if let Some(idx) = find_headers_end(&out) {
                    let head = String::from_utf8_lossy(&out[..idx]).to_string();
                    if let Some(len) = content_length(&head) {
                        if out.len() >= idx + len {
                            break;
                        }
                    } else {
                        break;
                    }
                }
            }
            Ok(Err(_)) => break,
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

fn find_headers_end(b: &[u8]) -> Option<usize> {
    b.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

fn content_length(head: &str) -> Option<usize> {
    head.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        if k.eq_ignore_ascii_case("content-length") {
            v.trim().parse().ok()
        } else {
            None
        }
    })
}

#[tokio::test]
async fn admin_endpoints() {
    let cfg = base_config(0);
    let pipe = default_pipe("admin");
    let (_p, _dir) = start_proxy_with_pipe("admin", &cfg, &pipe).await;

    // 探针：K8s 用这个
    let health = admin_get_at(&pipe, "/health").await;
    assert!(health.contains("200 OK"), "{health}");
    assert!(health.contains("\"status\":\"UP\""), "{health}");

    // Prometheus 端点已按需求移除
    let metrics = admin_get_at(&pipe, "/metrics").await;
    assert!(metrics.contains("404"), "metrics 应已移除: {metrics}");

    // actuator 别名一并移除，探针改用 /health
    let act = admin_get_at(&pipe, "/actuator/health").await;
    assert!(act.contains("404"), "actuator 别名应已移除: {act}");

    // 未配置认证器时，/author/list 返回空列表（页面的登录框需要它）
    let authors = admin_get_at(&pipe, "/author/list").await;
    assert!(authors.contains("\"authors\":[]"), "{authors}");

    // 未配置认证器时页面给出配置引导，而不是放行或报错
    let page = admin_get_at(&pipe, "/").await;
    assert!(
        page.contains("尚未配置认证器") || page.contains("no-auth"),
        "未配置认证器应显示引导页: {}",
        &page[..page.len().min(300)]
    );

    // 登录页始终可访问
    let login = admin_get_at(&pipe, "/login").await;
    assert!(login.contains("200 OK"), "{login}");
}

#[tokio::test]
async fn admin_user_crud() {
    let admin = free_port();
    let dir = temp_dir("admin-crud");
    let salt = [3u8; 16];
    let users = format!(
        r#"{{"admin":"{}","users":[]}}"#,
        credential("admin-token", &salt)
    );
    let users_path = dir.join("users.json");
    std::fs::write(&users_path, users).unwrap();

    let mut cfg = base_config(admin);
    cfg.push_str(&format!(
        "auth:\n  authors:\n  - id: local-token\n    type: LocalToken\n    args:\n      userStore: {}\n",
        users_path.display().to_string().replace('\\', "/")
    ));
    let pipe = default_pipe("crud");
    let (_p, _dir) = start_proxy_with_pipe("admin-crud", &cfg, &pipe).await;
    // 配了 LocalToken 认证器时，除命名管道外还会额外开一个 TCP 端口，
    // 供浏览器打开 /author/ 管理页面
    wait_port(admin).await;

    // 同一份服务也应能通过命名管道访问
    let via_pipe = admin_get_at(&pipe, "/author/list").await;
    assert!(via_pipe.contains("local-token"), "管道应也能访问: {via_pipe}");

    let auth = format!("Basic {}", base64_std("admin:admin-token"));
    // 新增用户
    let body = r#"{"username":"alice","remark":"test"}"#;
    let add = http_request(
        admin,
        &format!(
            "POST /author/local-token/users HTTP/1.1\r\nHost: x\r\nAuthorization: {auth}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ),
    )
    .await;
    assert!(add.contains("\"ok\":true"), "{add}");
    assert!(add.contains("\"token\""), "{add}");

    // 列表
    let list = http_request(
        admin,
        &format!("GET /author/local-token/users HTTP/1.1\r\nHost: x\r\nAuthorization: {auth}\r\n\r\n"),
    )
    .await;
    assert!(list.contains("alice"), "{list}");

    // 无凭据应 401
    let denied = http_request(
        admin,
        "GET /author/local-token/users HTTP/1.1\r\nHost: x\r\n\r\n",
    )
    .await;
    assert!(denied.contains("401"), "{denied}");
}

// ==================================================================
// 配置热更新
// ==================================================================

#[tokio::test]
async fn config_reload_opens_new_listener() {
    let echo = echo_server().await;
    let first = free_port();
    let second = free_port();
    let admin = free_port();

    let mut cfg = base_config(admin);
    cfg.push_str(&format!(
        "tcp:\n- port: {first}\n  target: 127.0.0.1:{echo}\n"
    ));

    let (p, dir) = start_proxy("reload", &cfg).await;
    wait_port(first).await;

    // 改写配置：换端口
    let mut cfg2 = base_config(admin);
    cfg2.push_str(&format!(
        "tcp:\n- port: {second}\n  target: 127.0.0.1:{echo}\n"
    ));
    tokio::time::sleep(Duration::from_millis(1100)).await;
    std::fs::write(dir.join("application.yml"), cfg2).unwrap();

    wait_port(second).await;
    let mut s = TcpStream::connect(("127.0.0.1", second)).await.unwrap();
    s.write_all(b"reloaded").await.unwrap();
    assert_eq!(read_exact_n(&mut s, 8).await, b"reloaded");

    drop(p);
}
