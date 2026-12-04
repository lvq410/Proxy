//! LDAP 认证器，对齐原 Java 的 `LdapAuthor`。
//!
//! 采用标准“两次 bind”流程：
//! 1. 用只读账号 bind，在 `baseDn` 下按 `userFilter` 搜索出用户 DN；
//! 2. 用搜到的 DN + 用户密码再次 bind，成功即认证通过。
//!
//! 之所以先搜索而不是直接拼接 DN，是因为不同目录的用户条目层级可能不同，
//! 搜索能适配子树中任意位置的条目。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use ldap3::{LdapConnAsync, Scope, SearchEntry};

use crate::config::AuthorConfig;

pub struct LdapAuthor {
    url: String,
    base_dn: String,
    bind_dn: String,
    bind_password: String,
    user_filter: String,
    cache_millis: i64,
    timeout: Duration,
    /// 认证通过缓存，key 为 `用户名\n密码`，value 为认证通过的时间戳
    passed: Mutex<HashMap<String, i64>>,
}

impl LdapAuthor {
    pub fn new(cfg: &AuthorConfig) -> Result<Self, String> {
        let arg = |k: &str| cfg.args.get(k).map(|s| s.trim().to_string());
        let need = |k: &str| {
            arg(k)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("Ldap 认证器，args.{k} 不能为空"))
        };

        let cache_millis = arg("cacheMillis")
            .filter(|s| !s.is_empty())
            .map(|s| s.parse::<i64>())
            .transpose()
            .map_err(|_| "Ldap 认证器，args.cacheMillis 必须是数字".to_string())?
            .unwrap_or(300_000);
        let connect_timeout = arg("connectTimeout")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(5_000);
        let read_timeout = arg("readTimeout")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(5_000);

        Ok(Self {
            url: need("url")?,
            base_dn: need("baseDn")?,
            bind_dn: need("bindDn")?,
            bind_password: need("bindPassword")?,
            user_filter: arg("userFilter")
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "(uid={0})".to_string()),
            cache_millis,
            timeout: Duration::from_millis(connect_timeout + read_timeout),
            passed: Mutex::new(HashMap::new()),
        })
    }

    pub async fn authenticate(&self, username: &str, password: &str) -> bool {
        // 空密码在部分 ldap 实现下会被当作匿名 bind 从而“认证成功”，必须提前拒绝
        if username.is_empty() || password.is_empty() {
            return false;
        }

        let cache_key = format!("{username}\n{password}");
        if self.cache_millis > 0 {
            let mut cache = self.passed.lock().unwrap_or_else(|e| e.into_inner());
            match cache.get(&cache_key) {
                Some(&at) if now_ms() - at < self.cache_millis => return true,
                Some(_) => {
                    cache.remove(&cache_key);
                }
                None => {}
            }
        }

        let user_dn = match self.search_user_dn(username).await {
            Ok(dn) => dn,
            Err(e) => {
                // 搜索失败通常是 ldap 不可达或只读账号配置有误，属于服务端问题，需要暴露
                tracing::error!("ldap 搜索用户[{username}]失败: {e}");
                return false;
            }
        };
        let Some(user_dn) = user_dn else {
            tracing::info!("ldap 认证失败，用户不存在：{username}");
            return false;
        };

        if !self.bind(&user_dn, password).await {
            tracing::info!("ldap 认证失败，密码错误：{username}");
            return false;
        }

        if self.cache_millis > 0 {
            let mut cache = self.passed.lock().unwrap_or_else(|e| e.into_inner());
            cache.insert(cache_key, now_ms());
        }
        tracing::info!("ldap 认证通过：{username}");
        true
    }

    /// 用只读账号 bind 后搜索用户 DN；搜不到返回 Ok(None)
    async fn search_user_dn(&self, username: &str) -> Result<Option<String>, String> {
        let filter = self
            .user_filter
            .replace("{0}", &escape_filter_value(username));

        let (conn, mut ldap) = LdapConnAsync::new(&self.url)
            .await
            .map_err(|e| e.to_string())?;
        ldap3::drive!(conn);

        let result = async {
            ldap.simple_bind(&self.bind_dn, &self.bind_password)
                .await
                .map_err(|e| e.to_string())?
                .success()
                .map_err(|e| e.to_string())?;
            let (rs, _res) = ldap
                .search(&self.base_dn, Scope::Subtree, &filter, vec!["1.1"])
                .await
                .map_err(|e| e.to_string())?
                .success()
                .map_err(|e| e.to_string())?;
            let mut entries = rs;
            let dn = entries
                .drain(..)
                .next()
                .map(|e| SearchEntry::construct(e).dn);
            Ok::<_, String>(dn)
        };

        // LDAP 客户端没有统一的超时参数，这里整体包一层，避免 ldap 不可达时
        // 认证线程被无限期挂住
        let out = tokio::time::timeout(self.timeout, result).await;
        let _ = ldap.unbind().await;

        match out {
            Ok(r) => r,
            Err(_) => Err("ldap 请求超时".to_string()),
        }
    }

    /// 尝试以指定 DN 和密码 bind；凭据错误返回 false
    async fn bind(&self, dn: &str, password: &str) -> bool {
        let attempt = async {
            let (conn, mut ldap) = LdapConnAsync::new(&self.url).await?;
            ldap3::drive!(conn);
            let res = ldap.simple_bind(dn, password).await;
            let _ = ldap.unbind().await;
            Ok::<_, ldap3::LdapError>(res?.success().is_ok())
        };

        match tokio::time::timeout(self.timeout, attempt).await {
            Ok(Ok(true)) => true,
            // 凭据错误（LDAP result code 49）是正常的认证失败
            Ok(Ok(false)) => false,
            Ok(Err(e)) => {
                tracing::error!("ldap 校验[{dn}]异常: {e}");
                false
            }
            Err(_) => {
                tracing::error!("ldap 校验[{dn}]超时");
                false
            }
        }
    }
}

fn now_ms() -> i64 {
    use std::sync::OnceLock;
    use std::time::Instant;
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as i64
}

/// RFC4515 过滤器值转义，避免用户名中的特殊字符造成 ldap 注入。
fn escape_filter_value(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '*' => out.push_str("\\2a"),
            '(' => out.push_str("\\28"),
            ')' => out.push_str("\\29"),
            '\\' => out.push_str("\\5c"),
            '\0' => out.push_str("\\00"),
            _ => out.push(c),
        }
    }
    out
}
