//! 本地 token 认证器与凭据存储。
//!
//! **存储格式与 Java 版完全兼容**：`users.json` 里的加盐哈希算法、
//! base64 编码方式、字段名都保持一致，切换实现后老的用户凭据继续可用。
//!
//! 凭据只保存加盐哈希，不保存明文，因此 token 一旦生成后无法再从服务端查看，
//! 只能重置。哈希用加盐 SHA-256 而非 BCrypt：这里存的是服务端生成的
//! 32 字节高熵随机 token，暴力穷举不可行，慢哈希只会拖慢每次连接。

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::AuthorConfig;

/// 生成 token 的字节数
const TOKEN_BYTES: usize = 32;
/// 盐的字节数
const SALT_BYTES: usize = 16;

// ---------------------------------------------------------------- 认证器

/// 本地 token 认证器，对应 Java 的 `LocalTokenAuthor`。
pub struct LocalTokenAuthor {
    store: UserStore,
}

impl LocalTokenAuthor {
    pub fn new(cfg: &AuthorConfig) -> Result<Self, String> {
        let path = cfg
            .args
            .get("userStore")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "LocalToken 认证器，args.userStore 不能为空".to_string())?;
        Ok(Self { store: UserStore::open(path)? })
    }

    pub fn authenticate(&self, username: &str, credential: &str) -> bool {
        self.store.authenticate(username, credential)
    }

    pub fn store(&self) -> &UserStore {
        &self.store
    }
}

// ---------------------------------------------------------------- 存储

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StoreData {
    /// 管理员凭据
    #[serde(default)]
    pub admin: Option<String>,
    #[serde(default)]
    pub users: Vec<User>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct User {
    pub username: String,
    /// 加盐哈希后的凭据，格式 `salt:hash`（均为 base64url 无填充）
    pub credential: String,
    #[serde(default)]
    pub remark: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 创建时间戳（毫秒）
    ///
    /// 用 alias 兼容 Java 版写的 `createdAt`：生产 PVC 上的 users.json
    /// 是 Java 版生成的，字段名是驼峰。不加 alias 的话这个字段会被
    /// 当成缺失而默认为 0，界面上创建时间全显示成 1970 年。
    #[serde(default, alias = "createdAt")]
    pub created_at: i64,
}

fn default_true() -> bool {
    true
}

/// 本地用户凭据存储，以 json 文件保存。
pub struct UserStore {
    file: PathBuf,
    /// 内存中的数据，写操作后同步落盘
    data: RwLock<StoreData>,
}

impl UserStore {
    /// 打开（或初始化）存储文件。
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let file = path.as_ref().to_path_buf();
        let store = Self { file, data: RwLock::new(StoreData::default()) };
        store.load()?;
        Ok(store)
    }

    fn load(&self) -> Result<(), String> {
        if !self.file.exists() {
            self.init()?;
            return Ok(());
        }
        let raw = fs::read_to_string(&self.file)
            .map_err(|e| format!("用户存储文件读取失败 {}: {e}", self.file.display()))?;
        let data: StoreData = serde_json::from_str(&raw)
            // 文件损坏时不能静默重置，否则会丢失所有用户且悄无声息地变为不可认证
            .map_err(|e| format!("用户存储文件解析失败 {}: {e}", self.file.display()))?;
        *self.write() = data;
        Ok(())
    }

    /// 首次初始化：生成管理员 token 并打印到日志。
    ///
    /// 打印明文是为了让首次部署能进入管理界面，拿到后应尽快在界面中重置。
    fn init(&self) -> Result<(), String> {
        let token = generate_token();
        let data = StoreData {
            admin: Some(credential(&token)),
            users: Vec::new(),
        };
        *self.write() = data;
        self.save()?;
        let abs = fs::canonicalize(&self.file)
            .map(strip_verbatim)
            .unwrap_or_else(|_| self.file.clone())
            .display()
            .to_string();
        tracing::warn!("=================================================================");
        tracing::warn!(" 已初始化用户存储:{abs}");
        tracing::warn!(" 管理员token(仅本次打印,请立即保存并在管理界面重置):");
        tracing::warn!("   {token}");
        tracing::warn!("=================================================================");
        Ok(())
    }

    /// 落盘：先写临时文件再原子替换，避免写一半进程退出导致文件损坏。
    fn save(&self) -> Result<(), String> {
        let data = self.read().clone();
        if let Some(dir) = self.file.parent() {
            if !dir.as_os_str().is_empty() {
                fs::create_dir_all(dir)
                    .map_err(|e| format!("用户存储目录创建失败 {}: {e}", dir.display()))?;
            }
        }
        let tmp = self.file.with_extension("json.tmp");
        let text = serde_json::to_string_pretty(&data)
            .map_err(|e| format!("用户存储序列化失败: {e}"))?;
        fs::write(&tmp, text)
            .map_err(|e| format!("用户存储文件写入失败 {}: {e}", tmp.display()))?;
        // Windows 上 rename 会以 MOVEFILE_REPLACE_EXISTING 覆盖目标
        fs::rename(&tmp, &self.file)
            .map_err(|e| format!("用户存储文件保存失败 {}: {e}", self.file.display()))?;
        Ok(())
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, StoreData> {
        self.data.read().unwrap_or_else(|e| e.into_inner())
    }
    fn write(&self) -> std::sync::RwLockWriteGuard<'_, StoreData> {
        self.data.write().unwrap_or_else(|e| e.into_inner())
    }

    // ------------------------------------------------------------ 认证

    /// 校验普通用户凭据
    pub fn authenticate(&self, username: &str, token: &str) -> bool {
        if username.is_empty() || token.is_empty() {
            return false;
        }
        let data = self.read();
        let Some(user) = data.users.iter().find(|u| u.username == username) else {
            return false;
        };
        user.enabled && matches(token, &user.credential)
    }

    /// 校验管理员凭据
    pub fn authenticate_admin(&self, token: &str) -> bool {
        if token.is_empty() {
            return false;
        }
        let data = self.read();
        match data.admin.as_deref() {
            Some(c) => matches(token, c),
            None => false,
        }
    }

    // ------------------------------------------------------------ 管理

    /// 用户列表，不含凭据
    pub fn list(&self) -> Vec<UserView> {
        self.read()
            .users
            .iter()
            .map(|u| UserView {
                username: u.username.clone(),
                remark: u.remark.clone(),
                enabled: u.enabled,
                created_at: u.created_at,
            })
            .collect()
    }

    /// 新增用户并生成 token，返回的 token 明文仅此一次可见
    pub fn add(&self, username: &str, remark: Option<&str>, now: i64) -> Result<String, String> {
        let username = username.trim();
        if username.is_empty() {
            return Err("用户名不能为空".into());
        }
        let mut data = self.write();
        if data.users.iter().any(|u| u.username == username) {
            return Err(format!("用户已存在:{username}"));
        }
        let token = generate_token();
        data.users.push(User {
            username: username.to_string(),
            credential: credential(&token),
            remark: remark.map(str::to_string),
            enabled: true,
            created_at: now,
        });
        drop(data);
        self.save()?;
        Ok(token)
    }

    /// 重置用户 token，返回新 token 明文
    pub fn reset_token(&self, username: &str) -> Result<String, String> {
        let mut data = self.write();
        let idx = data
            .users
            .iter()
            .position(|u| u.username == username)
            .ok_or_else(|| format!("用户不存在:{username}"))?;
        let token = generate_token();
        data.users[idx].credential = credential(&token);
        drop(data);
        self.save()?;
        Ok(token)
    }

    /// 启用/停用用户，停用后立即无法认证
    pub fn set_enabled(&self, username: &str, enabled: bool) -> Result<(), String> {
        let mut data = self.write();
        let user = data
            .users
            .iter_mut()
            .find(|u| u.username == username)
            .ok_or_else(|| format!("用户不存在:{username}"))?;
        user.enabled = enabled;
        drop(data);
        self.save()
    }

    pub fn remove(&self, username: &str) -> Result<(), String> {
        let mut data = self.write();
        let idx = data
            .users
            .iter()
            .position(|u| u.username == username)
            .ok_or_else(|| format!("用户不存在:{username}"))?;
        data.users.remove(idx);
        drop(data);
        self.save()
    }

    /// 重置管理员 token，返回新 token 明文
    pub fn reset_admin_token(&self) -> Result<String, String> {
        let mut data = self.write();
        let token = generate_token();
        data.admin = Some(credential(&token));
        drop(data);
        self.save()?;
        Ok(token)
    }
}

/// 去掉 Windows 的 `\\?\` 扩展长度路径前缀。
///
/// `canonicalize` 在 Windows 上返回 `\\?\D:\...`，那是 verbatim 路径，
/// 打印给用户看会很突兀。这里仅为日志展示做处理。
///
/// 注：与 `src/bin/ui/main.rs` 里的同名函数是两份实现——两个 bin
/// 目标之间无法互相引用，为此把工程改成 lib 不划算。
fn strip_verbatim(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        return PathBuf::from(rest.to_string());
    }
    p
}

/// 用户列表的展示结构（不含凭据）
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserView {
    pub username: String,
    pub remark: Option<String>,
    pub enabled: bool,
    pub created_at: i64,
}

// ---------------------------------------------------------------- 哈希

fn generate_token() -> String {
    let mut bs = [0u8; TOKEN_BYTES];
    OsRng.fill_bytes(&mut bs);
    B64.encode(bs)
}

/// 计算凭据，格式 `salt:hash`，均为 base64url 无填充
fn credential(token: &str) -> String {
    let mut salt = [0u8; SALT_BYTES];
    OsRng.fill_bytes(&mut salt);
    format!("{}:{}", B64.encode(salt), hash(token, &salt))
}

/// 比对 token 与已保存的凭据（定长比对，避免提前返回泄露匹配位置）
fn matches(token: &str, credential: &str) -> bool {
    if token.is_empty() || credential.is_empty() {
        return false;
    }
    let Some((salt_b64, expected)) = credential.split_once(':') else {
        return false;
    };
    let Ok(salt) = B64.decode(salt_b64) else {
        return false;
    };
    let actual = hash(token, &salt);
    constant_time_eq(actual.as_bytes(), expected.as_bytes())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn hash(token: &str, salt: &[u8]) -> String {
    let mut md = Sha256::new();
    md.update(salt);
    md.update(token.as_bytes());
    B64.encode(md.finalize())
}

/// 兼容性自检：确保与 Java 版产生的凭据可以互相校验。
/// 这里不做断言，真正的兼容性由集成测试覆盖；保留函数是为了说明格式。
#[allow(dead_code)]
fn _format_note() -> HashMap<&'static str, &'static str> {
    HashMap::from([
        ("credential", "base64url(salt):base64url(sha256(salt || token))"),
        ("token", "base64url(32 random bytes)"),
    ])
}

#[cfg(test)]
mod compat_tests {
    use super::*;

    /// Java 版写的 users.json 用驼峰字段名 `createdAt`。
    /// 不加 alias 的话它会被当成缺失、默认 0，界面上创建时间全变成 1970 年。
    /// 生产 PVC 上就是这种格式，必须兼容。
    #[test]
    fn reads_java_style_users_json() {
        let dir = std::env::temp_dir().join(format!("proxy-compat-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("users.json");
        std::fs::write(
            &path,
            r#"{
  "admin": "abc:def",
  "users": [
    {
      "username": "legacy",
      "credential": "salt:hash",
      "remark": "from java",
      "enabled": true,
      "createdAt": 1700000000000
    }
  ]
}"#,
        )
        .unwrap();

        let store = UserStore::open(&path).unwrap();
        let list = store.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].username, "legacy");
        assert_eq!(list[0].created_at, 1_700_000_000_000, "createdAt 未能解析");
        assert_eq!(list[0].remark.as_deref(), Some("from java"));
        assert!(list[0].enabled);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
