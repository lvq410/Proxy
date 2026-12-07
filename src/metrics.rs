//! 轻量自监控指标。
//!
//! 原项目靠 Spring actuator + micrometer 输出 Prometheus 指标；
//! 这里手写 Prometheus 文本格式，协议完全兼容，抓取端配置不用改，
//! 但去掉了 actuator 那一整套反射/自动配置。

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Debug, Default)]
pub struct Counter {
    pub total: AtomicU64,
    pub active: AtomicI64,
    pub bytes_in: AtomicU64,
    pub bytes_out: AtomicU64,
}

impl Counter {
    pub fn on_open(&self) {
        self.total.fetch_add(1, Ordering::Relaxed);
        self.active.fetch_add(1, Ordering::Relaxed);
    }
    pub fn on_close(&self) {
        // 用 CAS 避免极端情况下变成负数（重复调用 on_close）
        let mut cur = self.active.load(Ordering::Relaxed);
        while cur > 0 {
            match self.active.compare_exchange_weak(
                cur,
                cur - 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return,
                Err(actual) => cur = actual,
            }
        }
    }
}

/// 指标注册表：key 为 (协议, 监听标识)。
#[derive(Default)]
pub struct Metrics {
    counters: Mutex<HashMap<(String, String), Arc<Counter>>>,
}

impl Metrics {
    pub fn counter(&self, protocol: &str, listener: &str) -> Arc<Counter> {
        let mut map = self.counters.lock().unwrap_or_else(|e| e.into_inner());
        map.entry((protocol.to_string(), listener.to_string()))
            .or_default()
            .clone()
    }

    /// 当前所有监听项的活动连接总数（供 /info 使用）
    pub fn snapshot(&self) -> Vec<Snapshot> {
        let map = self.counters.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<_> = map
            .iter()
            .map(|((p, l), c)| Snapshot {
                protocol: p.clone(),
                listener: l.clone(),
                total: c.total.load(Ordering::Relaxed),
                active: c.active.load(Ordering::Relaxed),
                bytes_in: c.bytes_in.load(Ordering::Relaxed),
                bytes_out: c.bytes_out.load(Ordering::Relaxed),
            })
            .collect();
        out.sort_by(|a, b| (&a.protocol, &a.listener).cmp(&(&b.protocol, &b.listener)));
        out
    }
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub protocol: String,
    pub listener: String,
    pub total: u64,
    pub active: i64,
    pub bytes_in: u64,
    pub bytes_out: u64,
}

