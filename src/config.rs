//! 配置模型。
//!
//! 目标：**直接复用原 Java 项目的 `application.yml`**，字段名、嵌套结构、
//! 甚至 `logging:` / `server.port` 这些 Spring 配置段都保持可解析，
//! 这样从 Java 版切到 Rust 版时配置文件几乎不用改。
//!
//! 与原实现的差异（都是有意为之）：
//! - `management.server.port` 忽略，actuator 与管理界面合并到 `admin.port`；
//! - `spring.main.web-application-type: none` 不再关闭管理界面，
//!   改用 `admin.enabled: false` 显式关闭；
//! - `maxIdleTime` 缺省为 60000（原实现缺省 0，会导致连接立即被回收）。

use std::collections::HashMap;

use serde::de::{self, Deserialize, Deserializer};
use serde::Deserialize as Derive;
use url::Url;

use crate::net::HostPort;
fn default_max_idle() -> u64 {
    60_000
}

/// 与原 Java 版 jar 内置 application.yml 一致的默认日志文件
pub const DEFAULT_LOG_FILE: &str = "logs/proxy.log";

#[derive(Debug, Clone, Derive)]
#[serde(rename_all = "camelCase", default)]
pub struct Config {
    /// 连接多久没有数据传输就断开（毫秒）
    pub max_idle_time: u64,
    pub tcp: Vec<TcpConfig>,
    // 三个字段都接受「标量」或「序列」两种写法。
    //
    // Spring 的属性绑定会把 `socks5: 1080` 自动当成 `[1080]`，而 serde 不会
    // ——直接声明 `Vec<T>` 时，标量写法会报
    // `invalid type: integer, expected a sequence`。
    // 生产环境的 ConfigMap 用的正是标量写法，不兼容就起不来。
    #[serde(default, deserialize_with = "one_or_many")]
    pub socks5: Vec<Socks5Entry>,
    #[serde(default, deserialize_with = "one_or_many")]
    pub http: Vec<u16>,
    pub intranet: Vec<IntranetConfig>,
    #[serde(default, deserialize_with = "one_or_many")]
    pub pws: Vec<PwsEntry>,
    pub auth: AuthConfig,
    pub admin: AdminConfig,
    /// 兼容原 Spring 配置的 `management` 段（actuator 端口）
    #[serde(default)]
    pub management: ManagementConfig,
    /// 兼容原 Spring 配置的 `logging` 段
    pub logging: LoggingConfig,
    /// 兼容原 Spring 配置的 `server.port` / `server.address`
    pub server: ServerConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            max_idle_time: default_max_idle(),
            tcp: Vec::new(),
            socks5: Vec::new(),
            http: Vec::new(),
            intranet: Vec::new(),
            pws: Vec::new(),
            auth: AuthConfig::default(),
            admin: AdminConfig::default(),
            management: ManagementConfig::default(),
            logging: LoggingConfig::default(),
            server: ServerConfig::default(),
        }
    }
}

impl Config {
    /// 管理界面/自监控端口。
    ///
    /// 优先级与原实现对齐：原项目的 actuator 在 `management.server.port`，
    /// 管理页面在 `server.port`。这里统一到一个端口，取第一个有值的：
    /// `admin.port` -> `management.server.port` -> `server.port` -> 8080。
    pub fn admin_port(&self) -> u16 {
        self.admin
            .port
            .or(self.management.server_port())
            .or(self.server.port)
            .unwrap_or(8080)
    }

    /// 管理界面绑定的地址。
    ///
    /// 原项目通过 `server.address: 127.0.0.1` 让管理端口只对本机开放；
    /// 这里沿用同一语义，避免把管理界面暴露到局域网。
    pub fn admin_host(&self) -> String {
        self.admin
            .host
            .clone()
            .or_else(|| self.server.address.clone())
            .filter(|h| !h.trim().is_empty())
            .unwrap_or_else(|| "0.0.0.0".to_string())
    }

    /// 日志文件路径。
    ///
    /// 缺省值与原 Java 版保持一致：原项目的 jar 内置 `application.yml` 里写了
    /// `logging.file: logs/proxy.log`，外部配置一般只覆盖级别，所以即使外部
    /// 配置没写，Java 版依然会写文件。Rust 版没有内置配置，必须在这里兜底，
    /// 否则日志只会写 stdout，重启后不落盘。
    ///
    /// 注意：只配了 `logging.file.max-size` / `logging.file.max-history`
    /// 而没写路径时，`file` 会被解析成没有 `name` 的对象——此时也要回退到
    /// 默认路径，否则日志会静默变成只输出控制台。
    pub fn log_file(&self) -> Option<&str> {
        let path = self.logging.file.as_ref().and_then(|f| f.path());
        match path.map(str::trim).filter(|s| !s.is_empty()) {
            Some(p) => Some(p),
            None => Some(DEFAULT_LOG_FILE),
        }
    }

    /// 日志滚动参数。
    ///
    /// 缺省值与 Java 版 jar 内置配置一致：
    /// `logging.file.max-size` 缺省 10MB、`logging.file.max-history: 30`。
    /// 为什么要有缺省：代理是按连接打日志的，纯按天滚动会让单日文件无上限增长；
    /// 保留 30 个历史文件也避免了磁盘被历史日志慢慢吃满。
    pub fn log_roll_config(&self) -> crate::logging::RollConfig {
        use crate::logging::RollConfig;
        let opts = match &self.logging.file {
            Some(FileConfig::Full(o)) => Some(o),
            _ => None,
        };
        let max_size = opts
            .and_then(|o| o.max_size.as_deref())
            .and_then(parse_size)
            .filter(|v| *v > 0)
            .unwrap_or(10 * 1024 * 1024);
        // 显式写 0 表示不限，与 logback 的 maxHistory=0 语义一致
        let max_history = opts.and_then(|o| o.max_history).unwrap_or(30);
        RollConfig { max_size, max_history }
    }

    /// 是否需要给浏览器开一个管理端口。
    ///
    /// 管理接口默认走命名管道（不占端口）。但 `/author/` 用户管理页是
    /// HTML 页面，只能用浏览器打开，而浏览器访问不了命名管道。
    /// 因此只有**配置了本地 token 认证器**（即有用户凭据要维护）时，
    /// 才额外开一个 TCP 端口。没配就完全不占端口。
    /// 是否要为浏览器开一个管理端口。
    ///
    /// 规则：
    /// - 显式配了 `admin.port` → **一定**开（容器场景推荐，端口可预测）
    /// - 否则配了 LocalToken 认证器 → 开（有网页管理需求）
    /// - 都没有 → 不开（桌面端默认，不占端口）
    ///
    /// 只有开了 TCP 端口，容器里才能用浏览器/探针访问；桌面端的 GUI
    /// 走命名管道，不需要端口。
    pub fn needs_tcp_admin(&self) -> bool {
        self.admin.port.is_some() || self.needs_browser_admin()
    }

    pub fn needs_browser_admin(&self) -> bool {
        self.auth.authors.iter().any(|a| {
            matches!(
                crate::auth::AuthorKind::parse(&a.kind),
                Some(crate::auth::AuthorKind::LocalToken)
            )
        })
    }

    pub fn log_level(&self) -> String {
        // Spring 的 `logging.level.ROOT` 大小写不敏感，这里同样处理，
        // 否则 `logging.level.ROOT: info` 会被忽略而退回默认级别
        self.logging
            .level
            .as_ref()
            .and_then(|m| {
                m.iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("root"))
                    .map(|(_, v)| v.clone())
            })
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "info".to_string())
    }

    /// 校验配置。与原实现一样，非法配置应当在启动时失败，
    /// 而不是静默跳过——代理配置写错却“启动成功”是最危险的状态。
    pub fn validate(&self) -> Result<(), String> {
        for c in &self.tcp {
            if c.port == 0 {
                return Err("tcp 代理，port 必须在 (0~65535] 内".into());
            }
            if let Some(p) = &c.proxy {
                check_proxy_url(p)?;
            }
        }

        for e in &self.socks5 {
            let c = e.as_full();
            if c.port == 0 {
                return Err("socks5 代理，port 必须在 (0~65535] 内".into());
            }
            match (c.udp_port_min, c.udp_port_max) {
                (Some(min), Some(max)) if min <= max => {}
                (None, None) => {}
                (Some(_), Some(_)) => {
                    return Err("socks5 代理，udpPortMin 必须 <= udpPortMax".into())
                }
                _ => return Err("socks5 代理，udpPortMin/udpPortMax 必须同时配置".into()),
            }
        }

        for p in &self.pws {
            let c = p.as_full();
            if c.port == 0 {
                return Err("pws 代理，port 必须在 (0~65535] 内".into());
            }
            // 认证器 id 写错时启动失败，而非静默地变成不认证
            if let Some(auth) = &c.auth {
                if self.auth.author(auth.author_id.trim()).is_none() {
                    return Err(format!(
                        "pws 代理，引用的认证器不存在: {}",
                        auth.author_id
                    ));
                }
            }
        }

        for c in &self.intranet {
            match c.kind {
                IntranetType::Entry => {
                    if c.port.is_none() {
                        return Err("intranet entry，port 配置不能为空".into());
                    }
                    if c.relay.is_none() {
                        return Err("intranet entry，relay 配置不能为空".into());
                    }
                }
                IntranetType::Relay => {
                    if c.entry.is_none() {
                        return Err("intranet relay，entry 配置不能为空".into());
                    }
                    if c.target.is_none() {
                        return Err("intranet relay，target 配置不能为空".into());
                    }
                }
            }
        }

        // 认证器：id 非空且唯一，类型可识别
        let mut ids = std::collections::HashSet::new();
        for a in &self.auth.authors {
            if a.id.trim().is_empty() {
                return Err("认证器，id 不能为空".into());
            }
            if !ids.insert(a.id.clone()) {
                return Err(format!("认证器 id 重复: {}", a.id));
            }
            if crate::auth::AuthorKind::parse(&a.kind).is_none() {
                return Err(format!(
                    "认证器[{}]，type 不支持: {}（可选 LocalToken / Ldap）",
                    a.id, a.kind
                ));
            }
        }

        Ok(())
    }
}

fn check_proxy_url(u: &Url) -> Result<(), String> {
    match u.scheme() {
        "socks5" | "http" | "pws" | "pwss" => {}
        other => return Err(format!("代理配置中协议不支持: {other}")),
    }
    if u.port().is_none() {
        return Err(format!("代理配置中缺少端口: {u}"));
    }
    Ok(())
}

// ---------------------------------------------------------------- tcp

#[derive(Debug, Clone, Derive, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TcpConfig {
    /// 绑定的 host，为空则绑定全部地址
    #[serde(default)]
    pub host: Option<String>,
    pub port: u16,
    pub target: HostPort,
    /// 出口再经由其它代理，如 `socks5://host:1080`
    #[serde(default, deserialize_with = "de_proxy")]
    pub proxy: Option<Url>,
}

fn de_proxy<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Url>, D::Error> {
    let raw = Option::<String>::deserialize(d)?;
    match raw.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(s) => {
            let u = Url::parse(&s).map_err(|e| de::Error::custom(format!("非法的代理格式 {s}: {e}")))?;
            check_proxy_url(&u).map_err(de::Error::custom)?;
            Ok(Some(u))
        }
    }
}

// ---------------------------------------------------------------- socks5

/// socks5 配置项，兼容两种写法：`- 1080` 与 `- {port: 1080, ...}`。
#[derive(Debug, Clone, Derive)]
#[serde(untagged)]
pub enum Socks5Entry {
    Port(u16),
    Full(Socks5Config),
}

impl Socks5Entry {
    pub fn as_full(&self) -> Socks5Config {
        match self {
            Socks5Entry::Port(p) => Socks5Config {
                port: *p,
                udp_advertise_host: None,
                udp_port_min: None,
                udp_port_max: None,
            },
            Socks5Entry::Full(c) => c.clone(),
        }
    }
}

#[derive(Debug, Clone, Derive, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Socks5Config {
    pub port: u16,
    /// UDP 中继对外通告地址，为空时取 TCP 连接的本地地址
    #[serde(default)]
    pub udp_advertise_host: Option<String>,
    /// UDP 中继端口范围下限（含），为空时由系统分配
    #[serde(default)]
    pub udp_port_min: Option<u16>,
    /// UDP 中继端口范围上限（含）
    #[serde(default)]
    pub udp_port_max: Option<u16>,
}

// ---------------------------------------------------------------- pws

#[derive(Debug, Clone, Derive)]
#[serde(untagged)]
pub enum PwsEntry {
    Port(u16),
    Full(PwsConfig),
}

impl PwsEntry {
    pub fn as_full(&self) -> PwsConfig {
        match self {
            PwsEntry::Port(p) => PwsConfig {
                port: *p,
                auth: None,
            },
            PwsEntry::Full(c) => c.clone(),
        }
    }
}

#[derive(Debug, Clone, Derive, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PwsConfig {
    pub port: u16,
    #[serde(default)]
    pub auth: Option<PwsAuthConfig>,
}

impl PwsConfig {
    pub fn author_id(&self) -> Option<&str> {
        self.auth.as_ref().map(|a| a.author_id.as_str())
    }
}

#[derive(Debug, Clone, Derive, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PwsAuthConfig {
    /// 引用 `auth.authors` 中声明的认证器 id
    pub author_id: String,
}

// ---------------------------------------------------------------- intranet

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntranetType {
    Entry,
    Relay,
}

impl<'de> Deserialize<'de> for IntranetType {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        match s.trim().to_ascii_lowercase().as_str() {
            "entry" => Ok(IntranetType::Entry),
            "relay" => Ok(IntranetType::Relay),
            other => Err(de::Error::custom(format!(
                "intranet type 只支持 entry / relay，实际: {other}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Derive, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct IntranetConfig {
    #[serde(rename = "type")]
    pub kind: IntranetType,

    /// entry：接收客户端请求的端口绑定的地址（为空取 host）
    #[serde(default)]
    pub host: Option<String>,
    /// entry：接收客户端请求的端口
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub entry_host: Option<String>,
    /// entry：转发服务接入的端口
    #[serde(default)]
    pub relay: Option<u16>,
    #[serde(default)]
    pub relay_host: Option<String>,

    /// relay：入口服务地址
    #[serde(default)]
    pub entry: Option<HostPort>,
    /// relay：最终目标服务地址
    #[serde(default)]
    pub target: Option<HostPort>,

    /// 心跳间隔（毫秒）
    #[serde(default = "default_heartbeat_interval")]
    pub heartbeat_interval: u64,
    /// 多久没收到心跳判定对端失联（毫秒）
    #[serde(default = "default_heartbeat_miss")]
    pub heartbeat_miss_timeout: u64,
}

fn default_heartbeat_interval() -> u64 {
    10_000
}
fn default_heartbeat_miss() -> u64 {
    60_000
}

impl IntranetConfig {
    /// entry 客户端端口实际绑定的地址
    pub fn client_bind_host(&self) -> Option<&str> {
        self.entry_host.as_deref().or(self.host.as_deref())
    }
    /// entry relay 端口实际绑定的地址
    pub fn relay_bind_host(&self) -> Option<&str> {
        self.relay_host.as_deref().or(self.host.as_deref())
    }
}

// ---------------------------------------------------------------- auth

#[derive(Debug, Clone, Derive, Default)]
#[serde(rename_all = "camelCase")]
pub struct AuthConfig {
    #[serde(default)]
    pub authors: Vec<AuthorConfig>,
}

impl AuthConfig {
    pub fn author(&self, id: &str) -> Option<&AuthorConfig> {
        self.authors.iter().find(|a| a.id == id)
    }
}

#[derive(Debug, Clone, Derive, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AuthorConfig {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, deserialize_with = "de_args")]
    pub args: HashMap<String, String>,
}

/// 原 Spring 的 `Map<String, String>` 能接受 yaml 里的数字/布尔标量，
/// 这里做同样宽松的转换，避免 `cacheMillis: 300000` 这类配置解析失败。
fn de_args<'de, D: Deserializer<'de>>(d: D) -> Result<HashMap<String, String>, D::Error> {
    let raw = HashMap::<String, serde_yaml::Value>::deserialize(d)?;
    Ok(raw
        .into_iter()
        .map(|(k, v)| (k, yaml_scalar_to_string(v)))
        .collect())
}

/// 接受「单个值」或「值列表」两种 yaml 写法。
///
/// 对应 Spring 的属性绑定行为：
/// ```yaml
/// socks5: 1080          # 标量
/// socks5: [1080, 1081]  # 序列
/// ```
/// 两者都解析成 `vec![...]`。
///
/// 实现上**不能用 `#[serde(untagged)] enum OneOrMany<T>`**：元素类型
/// 本身可能就是 untagged 枚举（`Socks5Entry` / `PwsEntry`），两层 untagged
/// 叠加后 serde 无法消歧义，会报
/// `data did not match any variant of untagged enum OneOrMany`。
/// 这里改为先按序列反序列化，失败再按单值处理——语义明确、不产生歧义。
fn one_or_many<'de, D, T>(d: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    use serde::de::Error as _;
    use serde_yaml::Value;

    let raw = Value::deserialize(d)?;
    match raw {
        // 空值（`socks5:` 后面什么都不写）应当解析为空列表。
        // 不处理的话会尝试把它当成单个元素反序列化，报
        // `data did not match any variant of untagged enum Socks5Entry`
        // ——真实配置里"暂时关掉某个代理"就是这种写法。
        Value::Null => Ok(Vec::new()),
        Value::Sequence(seq) => {
            let mut out = Vec::with_capacity(seq.len());
            for item in seq {
                out.push(T::deserialize(item).map_err(D::Error::custom)?);
            }
            Ok(out)
        }
        // 标量/映射：当成只有一个元素
        other => Ok(vec![T::deserialize(other).map_err(D::Error::custom)?]),
    }
}
/// 接受数字或字符串形式的端口。
///
/// 为什么要宽松：配置里常见
/// ```yaml
/// management:
///   server.port: 8081
/// server.port: ${management.server.port}   # 占位符展开后变成字符串 "8081"
/// ```
/// `${...}` 展开是纯文本替换，展开结果必然是字符串。Spring 的类型转换
/// 会自动把它转成数字，serde 不会——直接报
/// `invalid type: string "8081", expected u16`。
fn de_port_opt<'de, D>(d: D) -> Result<Option<u16>, D::Error>
where
    D: Deserializer<'de>,
{
    use serde::de::Error as _;

    let raw = Option::<serde_yaml::Value>::deserialize(d)?;
    match raw {
        None | Some(serde_yaml::Value::Null) => Ok(None),
        Some(serde_yaml::Value::Number(n)) => n
            .as_u64()
            .and_then(|v| u16::try_from(v).ok())
            .map(Some)
            .ok_or_else(|| D::Error::custom(format!("端口超出范围: {n}"))),
        // 字符串：可能是占位符展开的结果，也可能是用户手写了引号
        Some(serde_yaml::Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                return Ok(None);
            }
            t.parse::<u16>()
                .map(Some)
                .map_err(|_| D::Error::custom(format!("非法的端口: {t}")))
        }
        Some(other) => Err(D::Error::custom(format!(
            "端口必须是数字或数字字符串，实际是: {other:?}"
        ))),
    }
}

pub fn parse_str(text: &str) -> Result<Config, String> {
    let mut value: serde_yaml::Value =
        serde_yaml::from_str(text).map_err(|e| format!("yaml 解析失败: {e}"))?;
    // Spring 允许把嵌套写成点号键（`server.address: 127.0.0.1`、
    // `logging.level.ROOT: info`），这里先归一化成嵌套结构再反序列化
    value = normalize_dotted_keys(value);
    let props = collect_props(&value);
    expand(&mut value, &props, 0)?;
    serde_yaml::from_value(value).map_err(|e| format!("配置解析失败: {e}"))
}

/// 把形如 `a.b.c` 的键展开成嵌套映射，与 Spring 的属性写法保持一致。
fn normalize_dotted_keys(v: serde_yaml::Value) -> serde_yaml::Value {
    use serde_yaml::{Mapping, Value};
    match v {
        Value::Mapping(m) => {
            let mut out = Mapping::new();
            for (k, val) in m {
                let val = normalize_dotted_keys(val);
                let Some(key) = k.as_str() else {
                    out.insert(k, val);
                    continue;
                };
                let parts: Vec<&str> = key.split('.').collect();
                if parts.len() == 1 {
                    merge_into(&mut out, Value::String(key.to_string()), val);
                } else {
                    // 从最内层开始逐级包裹剩余部分，得到 a -> b -> c -> val，
                    // 再以首段 `a` 作为键并入当前层
                    let mut cur = val;
                    for part in parts[1..].iter().rev() {
                        let mut inner = Mapping::new();
                        inner.insert(Value::String(part.to_string()), cur);
                        cur = Value::Mapping(inner);
                    }
                    merge_into(&mut out, Value::String(parts[0].to_string()), cur);
                }
            }
            Value::Mapping(out)
        }
        Value::Sequence(s) => {
            Value::Sequence(s.into_iter().map(normalize_dotted_keys).collect())
        }
        other => other,
    }
}

/// 把 `incoming` 合并进 `target` 的 `key` 位置。
///
/// 三种情况：
/// - 两边都是 mapping：深合并；
/// - 已存在的是标量、来的是 mapping：把标量收进 `name` 字段再合并。
///   Spring 的属性空间是扁平的，`logging.file: logs/proxy.log` 与
///   `logging.file.max-history: 30` 是两个独立属性、可以共存；
///   直接让后者覆盖前者会丢掉日志文件路径，所以必须保留标量。
/// - 其余：以 `incoming` 为准。
fn merge_into(target: &mut serde_yaml::Mapping, key: serde_yaml::Value, incoming: serde_yaml::Value) {
    use serde_yaml::Value;
    let existing = target.get(&key).cloned();
    match (existing, incoming) {
        (Some(Value::Mapping(existing)), Value::Mapping(new_map)) => {
            let mut merged = existing;
            for (k, v) in new_map {
                merge_into(&mut merged, k, v);
            }
            target.insert(key, Value::Mapping(merged));
        }
        (Some(scalar), Value::Mapping(new_map)) => {
            let mut merged = serde_yaml::Mapping::new();
            merged.insert(Value::String("name".to_string()), scalar);
            for (k, v) in new_map {
                merge_into(&mut merged, k, v);
            }
            target.insert(key, Value::Mapping(merged));
        }
        // 反向顺序：先有 `a.b: x` 再有 `a: y`，同样不能丢 b
        (Some(Value::Mapping(mut existing)), scalar) => {
            existing.insert(Value::String("name".to_string()), scalar);
            target.insert(key, Value::Mapping(existing));
        }
        (_, incoming) => {
            target.insert(key, incoming);
        }
    }
}

/// 把 yaml 展平成 `点分路径 -> 标量字符串`，用于占位符查找。
fn collect_props(v: &serde_yaml::Value) -> HashMap<String, String> {
    let mut out = HashMap::new();
    walk(v, "", &mut out);
    out
}

fn walk(v: &serde_yaml::Value, prefix: &str, out: &mut HashMap<String, String>) {
    match v {
        serde_yaml::Value::Mapping(m) => {
            for (k, val) in m {
                let Some(key) = k.as_str() else { continue };
                let path = if prefix.is_empty() {
                    key.to_string()
                } else {
                    format!("{prefix}.{key}")
                };
                walk(val, &path, out);
            }
        }
        serde_yaml::Value::Sequence(s) => {
            for (i, val) in s.iter().enumerate() {
                walk(val, &format!("{prefix}[{i}]"), out);
            }
        }
        serde_yaml::Value::String(s) => {
            out.insert(prefix.to_string(), s.clone());
        }
        serde_yaml::Value::Number(n) => {
            out.insert(prefix.to_string(), n.to_string());
        }
        serde_yaml::Value::Bool(b) => {
            out.insert(prefix.to_string(), b.to_string());
        }
        _ => {}
    }
}

/// 递归展开所有字符串里的 `${key}` / `${key:默认值}`。
///
/// 限制递归深度，避免 `a: ${b}` + `b: ${a}` 这类配置把进程卡死。
fn expand(
    v: &mut serde_yaml::Value,
    props: &HashMap<String, String>,
    depth: usize,
) -> Result<(), String> {
    if depth > 10 {
        return Err("占位符嵌套过深（存在循环引用？）".into());
    }
    match v {
        serde_yaml::Value::String(s) => {
            let replaced = substitute(s, props)?;
            if replaced != *s {
                *s = replaced;
                // 替换后可能还有占位符，继续展开
                expand(v, props, depth + 1)?;
            }
        }
        serde_yaml::Value::Mapping(m) => {
            for (_, val) in m.iter_mut() {
                expand(val, props, depth)?;
            }
        }
        serde_yaml::Value::Sequence(s) => {
            for val in s.iter_mut() {
                expand(val, props, depth)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// 替换单个字符串中的全部 `${...}`。
fn substitute(s: &str, props: &HashMap<String, String>) -> Result<String, String> {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            // 没有闭合，原样保留
            out.push_str(&rest[start..]);
            return Ok(out);
        };
        let expr = &after[..end];
        let (key, default) = match expr.split_once(':') {
            Some((k, d)) => (k.trim(), Some(d)),
            None => (expr.trim(), None),
        };
        match props.get(key) {
            Some(val) => out.push_str(val),
            None => match default {
                // `${key:默认值}`：找不到时用默认值
                Some(d) => out.push_str(d),
                None => {
                    return Err(format!("占位符 ${{{key}}} 未定义"));
                }
            },
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

// ---------------------------------------------------------------- admin / logging
//
// 以下结构体原先在 one_or_many 附近，写新实现时被误删，这里补回。

#[derive(Debug, Clone, Derive)]
#[serde(rename_all = "camelCase", default)]
pub struct AdminConfig {
    /// 是否启用管理接口
    pub enabled: bool,
    /// 显式指定管理端口时**一定**开启 TCP 监听（容器场景推荐）。
    /// 未配置时仅当有 LocalToken 认证器才开，见 `Config::admin_tcp_port`。
    #[serde(default, deserialize_with = "de_port_opt")]
    pub port: Option<u16>,
    /// 管理接口绑定地址，未配置时取 server.address，再缺省 0.0.0.0
    pub host: Option<String>,
}

impl Default for AdminConfig {
    fn default() -> Self {
        Self { enabled: true, port: None, host: None }
    }
}

/// 原 Spring actuator 的 `management` 段。
#[derive(Debug, Clone, Derive, Default)]
#[serde(default)]
pub struct ManagementConfig {
    pub server: ManagementServer,
}

#[derive(Debug, Clone, Derive, Default)]
#[serde(default)]
pub struct ManagementServer {
    #[serde(default, deserialize_with = "de_port_opt")]
    pub port: Option<u16>,
}

impl ManagementConfig {
    pub fn server_port(&self) -> Option<u16> {
        self.server.port
    }
}

#[derive(Debug, Clone, Derive, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ServerConfig {
    #[serde(default, deserialize_with = "de_port_opt")]
    pub port: Option<u16>,
    /// 服务绑定地址，原实现用它把管理端口限制在本机
    pub address: Option<String>,
}

#[derive(Debug, Clone, Derive, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct LoggingConfig {
    /// 日志文件路径，缺省见 `Config::log_file`
    pub file: Option<FileConfig>,
    /// 形如 `{ROOT: info}`，键大小写不敏感
    pub level: Option<HashMap<String, String>>,
}

/// `logging.file` 既可能是字符串，也可能是带滚动参数的对象。
#[derive(Debug, Clone, Derive, PartialEq)]
#[serde(untagged)]
pub enum FileConfig {
    Raw(String),
    Full(FileOptions),
}

impl FileConfig {
    pub fn path(&self) -> Option<&str> {
        match self {
            FileConfig::Raw(s) => Some(s.as_str()),
            FileConfig::Full(o) => o.name.as_deref(),
        }
    }
}

#[derive(Debug, Clone, Derive, PartialEq, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct FileOptions {
    /// 日志文件路径。Spring 里 `logging.file: xxx` 与
    /// `logging.file.max-history: n` 是两个独立属性，归一化后前者落在这里。
    pub name: Option<String>,
    /// 单个文件上限（如 `10MB`）；缺省 10MB
    #[serde(alias = "max-size")]
    pub max_size: Option<String>,
    /// 保留多少个历史文件，超出删最老的；0 表示不限。缺省 30
    #[serde(alias = "max-history")]
    pub max_history: Option<usize>,
}

/// 解析 `10MB` / `512KB` / `1048576` 这类大小写法。
pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let lower = s.to_ascii_lowercase();
    let (num, unit) = if let Some(v) = lower.strip_suffix("gb") {
        (v, 1024u64 * 1024 * 1024)
    } else if let Some(v) = lower.strip_suffix("mb") {
        (v, 1024 * 1024)
    } else if let Some(v) = lower.strip_suffix("kb") {
        (v, 1024)
    } else if let Some(v) = lower.strip_suffix('b') {
        (v, 1)
    } else {
        (lower.as_str(), 1)
    };
    num.trim().parse::<f64>().ok().map(|n| (n * unit as f64) as u64)
}

/// yaml 标量转字符串。原 Spring 的 `Map<String, String>` 能接受
/// 数字/布尔标量（如 `cacheMillis: 300000`），这里做同样的转换。
fn yaml_scalar_to_string(v: serde_yaml::Value) -> String {
    match v {
        serde_yaml::Value::String(s) => s,
        serde_yaml::Value::Number(n) => n.to_string(),
        serde_yaml::Value::Bool(b) => b.to_string(),
        serde_yaml::Value::Null => String::new(),
        other => serde_yaml::to_string(&other).unwrap_or_default(),
    }
}

#[cfg(test)]
mod scalar_compat_tests {
    use super::*;

    /// 生产 ConfigMap 用的是标量写法（`socks5: 1080`、`http: 80`）。
    /// Spring 会把它当成单元素列表，我们早期版本直接报
    /// `invalid type: integer, expected a sequence`，容器起不来。
    #[test]
    fn scalar_socks5_and_http() {
        let cfg = parse_str("socks5: 1080
http: 80
").unwrap();
        assert_eq!(cfg.socks5.len(), 1);
        assert_eq!(cfg.socks5[0].as_full().port, 1080);
        assert_eq!(cfg.http, vec![80]);
    }

    /// 序列写法也要照常工作
    #[test]
    fn sequence_socks5_and_http() {
        let cfg = parse_str("socks5: [1080, 1081]
http: [80, 8080]
").unwrap();
        assert_eq!(cfg.socks5.len(), 2);
        assert_eq!(cfg.http, vec![80, 8080]);
    }

    /// pws 元素本身是 untagged 枚举（支持 `90` 与 `{port: 90}`）。
    /// 曾因外层套了第二个 untagged 而消歧义失败，
    /// 报 `data did not match any variant of untagged enum OneOrMany`。
    #[test]
    fn pws_port_only_and_object_forms() {
        let by_object = parse_str("pws:
- port: 90
").unwrap();
        assert_eq!(by_object.pws.len(), 1);
        assert_eq!(by_object.pws[0].as_full().port, 90);

        let by_scalar = parse_str("pws: [90]
").unwrap();
        assert_eq!(by_scalar.pws.len(), 1);
        assert_eq!(by_scalar.pws[0].as_full().port, 90);

        let single = parse_str("pws: 90
").unwrap();
        assert_eq!(single.pws.len(), 1);
        assert_eq!(single.pws[0].as_full().port, 90);
    }

    /// `server.port: ${management.server.port}` 这种写法：
    /// 占位符展开是纯文本替换，结果必然是字符串，端口字段要能接受。
    /// 早期版本直接报 `invalid type: string "8081", expected u16`，
    /// 导致 Java 版的原始配置文件根本无法加载。
    #[test]
    fn port_from_placeholder_expansion() {
        let yaml = "management:
  server.port: 8081
server.port: ${management.server.port}
";
        let cfg = parse_str(yaml).unwrap();
        assert_eq!(cfg.admin_port(), 8081);
    }

    /// 引号包起来的端口也要接受
    #[test]
    fn quoted_port_is_accepted() {
        let cfg = parse_str("server:
  port: \"9090\"
").unwrap();
        assert_eq!(cfg.admin_port(), 9090);
    }

    /// 空配置不能报错
    #[test]
    fn absent_fields_are_empty() {
        let cfg = parse_str("maxIdleTime: 1000
").unwrap();
        assert!(cfg.socks5.is_empty());
        assert!(cfg.http.is_empty());
        assert!(cfg.pws.is_empty());
    }

    /// `socks5:` 后留空（null）也应解析为空列表。
    /// 真实配置里"暂时关掉某个代理"就是这么写的。
    #[test]
    fn null_value_is_empty_list() {
        let cfg = parse_str("socks5:
http:
pws:
").unwrap();
        assert!(cfg.socks5.is_empty());
        assert!(cfg.http.is_empty());
        assert!(cfg.pws.is_empty());
    }
}

