//! 内网穿透（entry / relay）。
//!
//! 拓扑：客户端 A -> 公网入口 D(entry)  ==长连接==  E(relay) -> 目标 B。
//! relay 主动连 entry，因此 entry 无需能直连 relay。
//!
//! 帧格式与 Java 版完全一致：
//! ```text
//! 心跳    : [0]
//! 转发    : [1] + id(4,BE) + len(4,BE) + body
//! 关闭    : [2] + id(4,BE)
//! ```

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicI32, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::app::Shared;
use crate::config::{Config, IntranetConfig, IntranetType};
use crate::metrics::Counter;
use crate::net::{bind_any, fmt_addr, is_close_error, now_ms, Touch};

const MSG_HEARTBEAT: u8 = 0;
const MSG_TRANSMIT: u8 = 1;
const MSG_CONNECT_CLOSE: u8 = 2;

/// 单帧上限，防止对端发送异常长度把内存吃满
const MAX_FRAME: usize = 32 * 1024 * 1024;
const RELAY_RETRY_GAP: Duration = Duration::from_secs(5);

pub struct IntranetService {
    tasks: HashMap<String, (IntranetConfig, Vec<JoinHandle<()>>)>,
}

impl IntranetService {
    pub fn new() -> Self {
        Self { tasks: HashMap::new() }
    }

    pub fn apply(&mut self, cfg: &Config, shared: Arc<Shared>) {
        let mut desired: HashMap<String, IntranetConfig> = HashMap::new();
        for c in &cfg.intranet {
            desired.insert(key(c), c.clone());
        }

        self.tasks.retain(|k, (old, handles)| {
            let keep = desired.get(k).map(|new| new == old).unwrap_or(false);
            if !keep {
                for h in handles {
                    h.abort();
                }
            }
            keep
        });

        for (k, c) in desired {
            if self.tasks.contains_key(&k) {
                continue;
            }
            let handles = match c.kind {
                IntranetType::Entry => {
                    let s = shared.clone();
                    let c2 = c.clone();
                    vec![tokio::spawn(async move { run_entry(s, c2).await })]
                }
                IntranetType::Relay => {
                    let s = shared.clone();
                    let c2 = c.clone();
                    vec![tokio::spawn(async move { run_relay(s, c2).await })]
                }
            };
            self.tasks.insert(k, (c, handles));
        }
    }
}

fn key(c: &IntranetConfig) -> String {
    match c.kind {
        IntranetType::Entry => format!("entry|{}|{}", c.port.unwrap_or(0), c.relay.unwrap_or(0)),
        IntranetType::Relay => format!(
            "relay|{}|{}",
            c.entry.as_ref().map(|e| e.to_string()).unwrap_or_default(),
            c.target.as_ref().map(|t| t.to_string()).unwrap_or_default()
        ),
    }
}

// ==================================================================
// entry
// ==================================================================

struct RelayLink {
    generation: u64,
    tx: mpsc::Sender<Vec<u8>>,
    /// 新 relay 接入时通知旧链路退出。只靠丢弃 tx 不够：
    /// 旧链路的 heartbeat 任务还持有 tx 的克隆，会把连接一直吊着。
    shutdown: mpsc::Sender<()>,
}

struct EntryState {
    port: u16,
    max_idle: u64,
    counter: Arc<Counter>,
    relay: Mutex<Option<RelayLink>>,
    conns: Mutex<HashMap<i32, mpsc::Sender<DownMsg>>>,
    next_id: AtomicI32,
    generation: AtomicI64,
}

enum DownMsg {
    Data(Vec<u8>),
    Close,
}

async fn run_entry(shared: Arc<Shared>, cfg: IntranetConfig) {
    let Some(port) = cfg.port else { return };
    let Some(relay_port) = cfg.relay else { return };

    let client_listener = match bind_any(cfg.client_bind_host(), port).await {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("{port} intranet entry 启动失败: {e}");
            return;
        }
    };
    let relay_listener = match bind_any(cfg.relay_bind_host(), relay_port).await {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("{port} intranet entry relay端口启动失败: {e}");
            return;
        }
    };
    tracing::info!("{port} intranet entry启动");

    let state = Arc::new(EntryState {
        port,
        max_idle: shared.max_idle(),
        counter: shared.metrics.counter("intranet-entry", &port.to_string()),
        relay: Mutex::new(None),
        conns: Mutex::new(HashMap::new()),
        next_id: AtomicI32::new(0),
        generation: AtomicI64::new(0),
    });

    let mut conns = tokio::task::JoinSet::new();

    tokio::select! {
        _ = accept_relay_loop(state.clone(), relay_listener, cfg.clone()) => {}
        _ = async {
            loop {
                match client_listener.accept().await {
                    Ok((stream, peer)) => {
                        conns.spawn(entry_client(state.clone(), stream, peer));
                    }
                    Err(e) => {
                        if !is_close_error(&e) {
                            tracing::warn!("{port} entry accept err: {e}");
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
                while conns.try_join_next().is_some() {}
            }
        } => {}
    }
}

async fn accept_relay_loop(state: Arc<EntryState>, listener: TcpListener, cfg: IntranetConfig) {
    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                tracing::info!("{} intranet relay {} 接入", state.port, fmt_addr(&peer));
                let state = state.clone();
                let cfg = cfg.clone();
                tokio::spawn(async move { serve_relay(state, stream, cfg).await });
            }
            Err(e) => {
                if !is_close_error(&e) {
                    tracing::warn!("{} entry relay accept err: {e}", state.port);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }
}

async fn serve_relay(state: Arc<EntryState>, stream: TcpStream, cfg: IntranetConfig) {
    let generation = state.generation.fetch_add(1, Ordering::SeqCst) as u64 + 1;

    // 新 relay 接入：通知旧链路退出，其上所有客户端连接一并关闭（与原实现一致）
    if let Some(old) = state.relay.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = old.shutdown.try_send(());
    }
    close_all_clients(&state);

    let (mut reader, writer) = stream.into_split();
    let (tx, rx) = mpsc::channel::<Vec<u8>>(1024);
    let (shutdown_tx, mut shutdown_rx) = mpsc::channel::<()>(1);
    *state.relay.lock().unwrap_or_else(|e| e.into_inner()) =
        Some(RelayLink { generation, tx: tx.clone(), shutdown: shutdown_tx });

    let last_heartbeat = Arc::new(AtomicI64::new(now_ms()));
    let write_task = tokio::spawn(write_loop(writer, rx));
    let hb_task = tokio::spawn(heartbeat_loop(
        tx.clone(),
        last_heartbeat.clone(),
        cfg.heartbeat_interval,
        cfg.heartbeat_miss_timeout,
    ));

    let read_result = tokio::select! {
        r = relay_read_loop(state.clone(), &mut reader, &last_heartbeat) => r,
        // 被新接入的 relay 取代：主动断开旧链路
        _ = shutdown_rx.recv() => {
            tracing::info!("{} intranet relay 被新连接取代", state.port);
            Ok(())
        }
    };

    write_task.abort();
    hb_task.abort();

    if let Err(e) = &read_result {
        if !is_close_error(e) {
            tracing::error!("{} relay err: {e}", state.port);
        }
    }

    // 只有当前代际才允许清理，避免把刚接入的新链路的连接关掉
    let is_current = state
        .relay
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|l| l.generation == generation)
        .unwrap_or(false);
    if is_current {
        *state.relay.lock().unwrap_or_else(|e| e.into_inner()) = None;
        close_all_clients(&state);
        tracing::info!("{} intranet relay 断开", state.port);
    }
}

async fn relay_read_loop(
    state: Arc<EntryState>,
    reader: &mut OwnedReadHalf,
    last_heartbeat: &AtomicI64,
) -> std::io::Result<()> {
    loop {
        match read_frame(reader).await? {
            Frame::Heartbeat => {
                last_heartbeat.store(now_ms(), Ordering::Relaxed);
            }
            Frame::Transmit(id, data) => {
                let tx = {
                    let conns = state.conns.lock().unwrap_or_else(|e| e.into_inner());
                    conns.get(&id).cloned()
                };
                if let Some(tx) = tx {
                    let _ = tx.send(DownMsg::Data(data)).await;
                }
            }
            Frame::ConnectClose(id) => {
                let tx = {
                    let mut conns = state.conns.lock().unwrap_or_else(|e| e.into_inner());
                    conns.remove(&id)
                };
                if let Some(tx) = tx {
                    let _ = tx.send(DownMsg::Close).await;
                }
            }
            Frame::Unknown(t) => tracing::warn!("{} unknown msg type : {t}", state.port),
        }
    }
}

async fn entry_client(state: Arc<EntryState>, client: TcpStream, peer: SocketAddr) {
    let id = loop {
        let id = state.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let conns = state.conns.lock().unwrap_or_else(|e| e.into_inner());
        if !conns.contains_key(&id) {
            break id;
        }
    };

    let (down_tx, mut down_rx) = mpsc::channel::<DownMsg>(256);
    state
        .conns
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, down_tx.clone());

    state.counter.on_open();
    let direction = format!("{}->{}", fmt_addr(&peer), state.port);
    tracing::info!("{} connected {}", state.port, direction);

    let (mut r, mut w) = client.into_split();
    let touch = Touch::new();
    let mut buf = vec![0u8; 16 * 1024];
    let tick = Duration::from_millis(state.max_idle.clamp(100, 1000).max(100));
    let mut idle = tokio::time::interval(tick);
    idle.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let mut client_eof = false;
    loop {
        tokio::select! {
            r = r.read(&mut buf) => {
                match r {
                    Ok(0) => { client_eof = true; break; }
                    Ok(n) => {
                        let frame = transmit_frame(id, &buf[..n]);
                        if !relay_send(&state, frame).await { break; }
                        touch.hit();
                    }
                    Err(_) => { client_eof = true; break; }
                }
            }
            msg = down_rx.recv() => {
                match msg {
                    Some(DownMsg::Data(data)) => {
                        if w.write_all(&data).await.is_err() { break; }
                        touch.hit();
                    }
                    Some(DownMsg::Close) | None => break,
                }
            }
            _ = idle.tick() => {
                if state.max_idle > 0 && touch.idle_ms() >= state.max_idle as i64 { break; }
            }
        }
    }

    state
        .conns
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&id);
    if client_eof {
        // 客户端正常结束：通知对端关闭对应目标连接
        let _ = relay_send(&state, connect_close_frame(id)).await;
    }

    state.counter.on_close();
    tracing::info!("{} disconnected {}", state.port, direction);
}

async fn relay_send(state: &EntryState, frame: Vec<u8>) -> bool {
    let tx = {
        let guard = state.relay.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().map(|l| l.tx.clone())
    };
    match tx {
        Some(tx) => tx.send(frame).await.is_ok(),
        None => false,
    }
}

fn close_all_clients(state: &EntryState) {
    let mut conns = state.conns.lock().unwrap_or_else(|e| e.into_inner());
    for (_, tx) in conns.drain() {
        let _ = tx.try_send(DownMsg::Close);
    }
}

// ==================================================================
// relay
// ==================================================================

struct RelayState {
    max_idle: u64,
    counter: Arc<Counter>,
    conns: Mutex<HashMap<i32, mpsc::Sender<DownMsg>>>,
}

async fn run_relay(shared: Arc<Shared>, cfg: IntranetConfig) {
    let Some(entry) = cfg.entry.clone() else { return };
    let Some(target) = cfg.target.clone() else { return };

    loop {
        tracing::info!("与entry({entry})服务连接中...");
        match entry.connect().await {
            Ok(stream) => {
                tracing::info!("与entry({entry})服务连接建立");
                serve_relay_side(shared.clone(), cfg.clone(), target.clone(), stream).await;
                tracing::info!("与entry({entry})服务连接断开，{RELAY_RETRY_GAP:?}后重试");
            }
            Err(e) => {
                tracing::error!("尝试与entry({entry})服务建立连接失败，{RELAY_RETRY_GAP:?}后重试: {e}");
            }
        }
        tokio::time::sleep(RELAY_RETRY_GAP).await;
    }
}

async fn serve_relay_side(
    shared: Arc<Shared>,
    cfg: IntranetConfig,
    target: crate::net::HostPort,
    stream: TcpStream,
) {
    let state = Arc::new(RelayState {
        max_idle: shared.max_idle(),
        counter: shared.metrics.counter("intranet-relay", &target.to_string()),
        conns: Mutex::new(HashMap::new()),
    });

    let (mut reader, writer) = stream.into_split();
    let (tx, rx) = mpsc::channel::<Vec<u8>>(1024);

    let last_heartbeat = Arc::new(AtomicI64::new(now_ms()));
    let write_task = tokio::spawn(write_loop(writer, rx));
    let hb_task = tokio::spawn(heartbeat_loop(
        tx.clone(),
        last_heartbeat.clone(),
        cfg.heartbeat_interval,
        cfg.heartbeat_miss_timeout,
    ));

    // 读循环与心跳超时谁先结束，就整体断开
    let read = relay_side_read_loop(state.clone(), &mut reader, &last_heartbeat, &tx, &target);
    tokio::select! {
        r = read => {
            if let Err(e) = &r {
                if !is_close_error(e) {
                    tracing::error!("{target} relay 连接 err: {e}");
                }
            }
        }
        _ = hb_task => { tracing::error!("{target} relay 心跳超时"); }
    }

    write_task.abort();
    close_all_relay_conns(&state);
}

async fn relay_side_read_loop(
    state: Arc<RelayState>,
    reader: &mut OwnedReadHalf,
    last_heartbeat: &AtomicI64,
    tx: &mpsc::Sender<Vec<u8>>,
    target: &crate::net::HostPort,
) -> std::io::Result<()> {
    loop {
        match read_frame(reader).await? {
            Frame::Heartbeat => {
                last_heartbeat.store(now_ms(), Ordering::Relaxed);
            }
            Frame::Transmit(id, data) => {
                let conn_tx = {
                    let mut conns = state.conns.lock().unwrap_or_else(|e| e.into_inner());
                    match conns.get(&id) {
                        Some(tx) => tx.clone(),
                        None => {
                            let (tx2, rx2) = mpsc::channel::<DownMsg>(256);
                            conns.insert(id, tx2.clone());
                            tokio::spawn(relay_target_conn(
                                state.clone(),
                                id,
                                target.clone(),
                                rx2,
                                tx.clone(),
                            ));
                            tx2
                        }
                    }
                };
                let _ = conn_tx.send(DownMsg::Data(data)).await;
            }
            Frame::ConnectClose(id) => {
                let conn_tx = {
                    let mut conns = state.conns.lock().unwrap_or_else(|e| e.into_inner());
                    conns.remove(&id)
                };
                if let Some(tx) = conn_tx {
                    let _ = tx.send(DownMsg::Close).await;
                }
            }
            Frame::Unknown(t) => tracing::warn!("{target} unknown msg type : {t}"),
        }
    }
}

/// relay 侧为每个连接编号建立到目标服务的连接并转发
async fn relay_target_conn(
    state: Arc<RelayState>,
    id: i32,
    target: crate::net::HostPort,
    mut down_rx: mpsc::Receiver<DownMsg>,
    entry_tx: mpsc::Sender<Vec<u8>>,
) {
    let stream = match target.connect().await {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("{target} initial connection err: {e}");
            state
                .conns
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            return;
        }
    };

    let (mut r, mut w) = stream.into_split();
    let touch = Touch::new();
    let mut buf = vec![0u8; 16 * 1024];
    let tick = Duration::from_millis(state.max_idle.clamp(100, 1000).max(100));
    let mut idle = tokio::time::interval(tick);
    idle.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let mut target_eof = false;
    loop {
        tokio::select! {
            r = r.read(&mut buf) => {
                match r {
                    Ok(0) => { target_eof = true; break; }
                    Ok(n) => {
                        if entry_tx.send(transmit_frame(id, &buf[..n])).await.is_err() { break; }
                        state.counter.bytes_out.fetch_add(n as u64, Ordering::Relaxed);
                        touch.hit();
                    }
                    Err(_) => { target_eof = true; break; }
                }
            }
            msg = down_rx.recv() => {
                match msg {
                    Some(DownMsg::Data(data)) => {
                        if w.write_all(&data).await.is_err() { break; }
                        state.counter.bytes_in.fetch_add(data.len() as u64, Ordering::Relaxed);
                        touch.hit();
                    }
                    Some(DownMsg::Close) | None => break,
                }
            }
            _ = idle.tick() => {
                if state.max_idle > 0 && touch.idle_ms() >= state.max_idle as i64 { break; }
            }
        }
    }

    state
        .conns
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&id);
    if target_eof {
        let _ = entry_tx.send(connect_close_frame(id)).await;
    }
}

fn close_all_relay_conns(state: &RelayState) {
    let mut conns = state.conns.lock().unwrap_or_else(|e| e.into_inner());
    for (_, tx) in conns.drain() {
        let _ = tx.try_send(DownMsg::Close);
    }
}

// ==================================================================
// 公共
// ==================================================================

async fn write_loop(mut w: OwnedWriteHalf, mut rx: mpsc::Receiver<Vec<u8>>) {
    while let Some(frame) = rx.recv().await {
        if w.write_all(&frame).await.is_err() {
            return;
        }
    }
}

async fn heartbeat_loop(
    tx: mpsc::Sender<Vec<u8>>,
    last_heartbeat: Arc<AtomicI64>,
    interval_ms: u64,
    miss_timeout_ms: u64,
) {
    let mut ticker = tokio::time::interval(Duration::from_millis(interval_ms.max(1)));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        // 对端心跳停了足够久：判定失联，结束本任务让上层断开重连
        if miss_timeout_ms > 0 && now_ms() - last_heartbeat.load(Ordering::Relaxed) >= miss_timeout_ms as i64 {
            return;
        }
        if tx.send(vec![MSG_HEARTBEAT]).await.is_err() {
            return;
        }
    }
}

enum Frame {
    Heartbeat,
    Transmit(i32, Vec<u8>),
    ConnectClose(i32),
    Unknown(u8),
}

async fn read_frame(r: &mut OwnedReadHalf) -> std::io::Result<Frame> {
    let mut t = [0u8; 1];
    r.read_exact(&mut t).await?;
    match t[0] {
        MSG_HEARTBEAT => Ok(Frame::Heartbeat),
        MSG_TRANSMIT => {
            let mut id = [0u8; 4];
            r.read_exact(&mut id).await?;
            let mut len = [0u8; 4];
            r.read_exact(&mut len).await?;
            let len = i32::from_be_bytes(len);
            if len < 0 || len as usize > MAX_FRAME {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("非法的帧长度: {len}"),
                ));
            }
            let mut body = vec![0u8; len as usize];
            r.read_exact(&mut body).await?;
            Ok(Frame::Transmit(i32::from_be_bytes(id), body))
        }
        MSG_CONNECT_CLOSE => {
            let mut id = [0u8; 4];
            r.read_exact(&mut id).await?;
            Ok(Frame::ConnectClose(i32::from_be_bytes(id)))
        }
        other => Ok(Frame::Unknown(other)),
    }
}

fn transmit_frame(id: i32, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(9 + data.len());
    out.push(MSG_TRANSMIT);
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&(data.len() as i32).to_be_bytes());
    out.extend_from_slice(data);
    out
}

fn connect_close_frame(id: i32) -> Vec<u8> {
    let mut out = Vec::with_capacity(5);
    out.push(MSG_CONNECT_CLOSE);
    out.extend_from_slice(&id.to_be_bytes());
    out
}
