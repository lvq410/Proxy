//! 进程级共享状态：当前配置、认证器注册表、指标。

use std::sync::{Arc, RwLock};
use std::time::Instant;

use crate::auth::AuthorRegistry;
use crate::config::Config;
use crate::metrics::Metrics;

pub struct Shared {
    cfg: RwLock<Arc<Config>>,
    pub auth: AuthorRegistry,
    pub metrics: Metrics,
    /// 进程启动时刻。用于管理界面展示运行时长。
    ///
    /// 不复用 `net::now_ms()`：那个是懒初始化的（首次调用时才记起点），
    /// 且在连接池内部使用，语义上是"单调计时"而非"启动时间"。
    started: Instant,
}

impl Shared {
    pub fn new(cfg: Config) -> Arc<Self> {
        Arc::new(Self {
            cfg: RwLock::new(Arc::new(cfg)),
            auth: AuthorRegistry::new(),
            metrics: Metrics::default(),
            started: Instant::now(),
        })
    }

    pub fn config(&self) -> Arc<Config> {
        self.cfg.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn replace_config(&self, cfg: Config) -> Arc<Config> {
        let cfg = Arc::new(cfg);
        *self.cfg.write().unwrap_or_else(|e| e.into_inner()) = cfg.clone();
        cfg
    }

    pub fn max_idle(&self) -> u64 {
        self.config().max_idle_time
    }

    /// 已运行秒数
    pub fn uptime_secs(&self) -> u64 {
        self.started.elapsed().as_secs()
    }

    /// DNS 缓存快照，供 /info 输出
    pub fn dns_cache(&self) -> Vec<serde_json::Value> {
        crate::dns::snapshot()
            .into_iter()
            .map(|(host, addrs, age)| {
                serde_json::json!({
                    "host": host,
                    "ips": addrs.iter().map(|a| a.to_string()).collect::<Vec<_>>(),
                    "ageSecs": age,
                })
            })
            .collect()
    }
}
