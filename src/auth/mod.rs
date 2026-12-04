//! 认证器体系，对齐原 Java 的 `auth` 包。
//!
//! 配置中通过 `auth.authors` 声明认证器，使用方（如 pws 代理）通过
//! `authorId` 引用。目前支持两种：
//! - `LocalToken`：凭据存于本地 json 文件，可通过管理界面维护；
//! - `Ldap`：向 ldap 服务做“两次 bind”校验用户名密码。

mod ldap;
mod local_token;

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
pub use ldap::LdapAuthor;
pub use local_token::LocalTokenAuthor;

use crate::config::{AuthConfig, AuthorConfig};

/// 认证方式。对应 Java 的 `AuthorType`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthorKind {
    LocalToken,
    Ldap,
}

impl AuthorKind {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "localtoken" => Some(AuthorKind::LocalToken),
            "ldap" => Some(AuthorKind::Ldap),
            _ => None,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            AuthorKind::LocalToken => "LocalToken",
            AuthorKind::Ldap => "Ldap",
        }
    }
}

/// 认证器实例。
pub enum Author {
    LocalToken(LocalTokenAuthor),
    Ldap(LdapAuthor),
}

impl Author {
    /// 构造认证器。配置缺失或非法时返回错误，由调用方决定是否致命。
    pub fn build(kind: AuthorKind, cfg: &AuthorConfig) -> Result<Self, String> {
        match kind {
            AuthorKind::LocalToken => Ok(Author::LocalToken(LocalTokenAuthor::new(cfg)?)),
            AuthorKind::Ldap => Ok(Author::Ldap(LdapAuthor::new(cfg)?)),
        }
    }

    /// 校验凭据。LDAP 走网络，因此是异步的；本地 token 是内存/文件操作。
    pub async fn authenticate(&self, username: &str, credential: &str) -> bool {
        match self {
            Author::LocalToken(a) => a.authenticate(username, credential),
            Author::Ldap(a) => a.authenticate(username, credential).await,
        }
    }

    /// 取本地 token 认证器，管理界面只管理这一类。
    pub fn as_local(&self) -> Option<&LocalTokenAuthor> {
        match self {
            Author::LocalToken(a) => Some(a),
            _ => None,
        }
    }
}

#[derive(Default)]
struct RegistryData {
    authors: HashMap<String, Arc<Author>>,
    /// 构建该认证器时的配置，用于判断配置是否变化
    configs: HashMap<String, AuthorConfig>,
}

/// 认证器注册表。对应 Java 的 `AuthorRegistry`。
#[derive(Default)]
pub struct AuthorRegistry {
    inner: RwLock<RegistryData>,
}

impl AuthorRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// 按配置重建注册表。
    ///
    /// 配置未变的认证器复用已有实例——LDAP 认证器里有结果缓存，
    /// LocalToken 认证器持有用户文件；重建会丢失缓存并重复读盘。
    pub fn reload(&self, cfg: &AuthConfig) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());

        let mut next = RegistryData::default();
        for c in &cfg.authors {
            let reuse = guard
                .configs
                .get(&c.id)
                .filter(|old| *old == c)
                .and_then(|_| guard.authors.get(&c.id).cloned());

            if let Some(existing) = reuse {
                next.authors.insert(c.id.clone(), existing);
                next.configs.insert(c.id.clone(), c.clone());
                continue;
            }

            let Some(kind) = AuthorKind::parse(&c.kind) else {
                tracing::error!("认证器[{}]类型不支持: {}", c.id, c.kind);
                continue;
            };
            match Author::build(kind, c) {
                Ok(a) => {
                    tracing::info!("认证器[{}]({})已加载", c.id, kind.name());
                    next.authors.insert(c.id.clone(), Arc::new(a));
                    next.configs.insert(c.id.clone(), c.clone());
                }
                Err(e) => tracing::error!("认证器[{}]({})加载失败: {}", c.id, kind.name(), e),
            }
        }

        // 遗留的旧实例随 Arc 引用归零自动释放（LDAP 无长连接、LocalToken 无后台线程）
        *guard = next;
    }

    pub fn get(&self, id: &str) -> Option<Arc<Author>> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard.authors.get(id).cloned()
    }

    /// 取认证器，取不到则报错。
    /// 使用方启动时用它校验 id，保证“认证器 id 写错”不会静默变成不认证。
    pub fn require(&self, id: &str) -> Result<Arc<Author>, String> {
        self.get(id).ok_or_else(|| format!("认证器不存在: {id}"))
    }

    /// 只返回可被管理界面管理的认证器（LocalToken）。
    pub fn local_ids(&self) -> Vec<String> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let mut ids: Vec<_> = guard
            .authors
            .iter()
            .filter(|(_, a)| a.as_local().is_some())
            .map(|(id, _)| id.clone())
            .collect();
        ids.sort();
        ids
    }
}
