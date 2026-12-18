//! Configuration: native TOML, plus a compatibility reader for the
//! Python MuseMaid `data/config.yml` so cutover can reuse the existing
//! file (api_id / api_hash / proxy fields) without transcription.

use serde::Deserialize;
use std::fmt;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProxyKind {
    Socks5,
    HttpConnect,
}

impl ProxyKind {
    fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "socks5" | "socks" => Some(Self::Socks5),
            "http" | "http_connect" | "connect" => Some(Self::HttpConnect),
            _ => None,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct ProxyConfig {
    pub kind: ProxyKind,
    pub addr: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
}

// Manual Debug: never print proxy credentials.
impl fmt::Debug for ProxyConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyConfig")
            .field("kind", &self.kind)
            .field("addr", &self.addr)
            .field("port", &self.port)
            .field("username", &self.username.as_ref().map(|_| "<set>"))
            .field("password", &self.password.as_ref().map(|_| "<set>"))
            .finish()
    }
}

/// `[autochangename]` section: periodic profile rename with a
/// time-of-day suffix (always last). Off unless `enabled` (or the
/// `--autochangename` flag). `base_name` unset = extract from the
/// current profile name on first run and persist it back here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoChangeNameConfig {
    pub enabled: bool,
    pub base_name: Option<String>,
    /// Fixed offset (`+09:00`, `-05:30`) or IANA name
    /// (`Asia/Tokyo`, DST-aware). Default `+09:00`.
    pub timezone: String,
    /// Time-suffix template; placeholders `{period}` `{hour}`
    /// `{hour24}` `{minute}`/`{minu}` `{emoji}` `{base}`.
    pub template: String,
    /// Manual rename detected: pause one round and re-extract
    /// the base instead of overwriting it a minute later.
    pub pause_on_manual: bool,
}

impl Default for AutoChangeNameConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            base_name: None,
            timezone: "+09:00".to_string(),
            template: "{period}{hour}:{minute} {emoji}".to_string(),
            pause_on_manual: true,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Config {
    /// Command prefix ("-" since the Python instance was deleted
    /// from this VM on 2026-12-17).
    pub prefix: String,
    pub api_id: Option<i64>,
    pub api_hash: Option<String>,
    pub language: String,
    pub timezone: String,
    pub log_chat_id: Option<i64>,
    pub proxy: Option<ProxyConfig>,
    /// Chats where any (non-bot) member may trigger `-sum` only.
    /// Empty (default) = owner/sudo only, as before. Prefer chat
    /// ids; titles are a bootstrap fallback (exact match) until
    /// the id is known from the trigger log, then pin the id.
    pub sum_public_chat_ids: Vec<i64>,
    pub sum_public_chat_titles: Vec<String>,
    /// Public `-sum` caps: max messages per request and
    /// cooldowns (seconds) between accepted public requests,
    /// globally and per user. Owner requests are exempt.
    pub sum_public_max_n: u32,
    pub sum_public_cooldown_secs: u64,
    pub sum_public_user_cooldown_secs: u64,
    pub autochangename: AutoChangeNameConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            prefix: "-".to_string(),
            api_id: None,
            api_hash: None,
            language: "zh".to_string(),
            timezone: "Asia/Tokyo".to_string(),
            log_chat_id: None,
            proxy: None,
            sum_public_chat_ids: Vec::new(),
            sum_public_chat_titles: Vec::new(),
            sum_public_max_n: 200,
            sum_public_cooldown_secs: 300,
            sum_public_user_cooldown_secs: 900,
            autochangename: AutoChangeNameConfig::default(),
        }
    }
}

// Manual Debug: api_hash must never reach logs.
impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("prefix", &self.prefix)
            .field("api_id", &self.api_id)
            .field("api_hash", &self.api_hash.as_ref().map(|_| "<set>"))
            .field("language", &self.language)
            .field("timezone", &self.timezone)
            .field("log_chat_id", &self.log_chat_id)
            .field("proxy", &self.proxy)
            .field("sum_public_chat_ids", &self.sum_public_chat_ids)
            .field("sum_public_chat_titles", &self.sum_public_chat_titles)
            .field("autochangename", &self.autochangename)
            .finish()
    }
}

#[derive(Debug)]
pub enum ConfigError {
    Io(std::io::Error),
    Toml(toml::de::Error),
    Yaml(serde_yaml::Error),
    UnknownFormat(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "config io error: {e}"),
            Self::Toml(e) => write!(f, "config toml error: {e}"),
            Self::Yaml(e) => write!(f, "config yaml error: {e}"),
            Self::UnknownFormat(p) => write!(f, "unknown config format: {p}"),
        }
    }
}

impl std::error::Error for ConfigError {}

impl From<std::io::Error> for ConfigError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

#[derive(Debug, Default, Deserialize)]
struct TomlConfig {
    prefix: Option<String>,
    api_id: Option<i64>,
    api_hash: Option<String>,
    language: Option<String>,
    timezone: Option<String>,
    log_chat_id: Option<i64>,
    proxy: Option<TomlProxy>,
    sum_public_chat_ids: Option<Vec<i64>>,
    sum_public_chat_titles: Option<Vec<String>>,
    sum_public_max_n: Option<u32>,
    sum_public_cooldown_secs: Option<u64>,
    sum_public_user_cooldown_secs: Option<u64>,
    autochangename: Option<TomlAutoChangeName>,
}

#[derive(Debug, Default, Deserialize)]
struct TomlAutoChangeName {
    enabled: Option<bool>,
    base_name: Option<String>,
    timezone: Option<String>,
    template: Option<String>,
    pause_on_manual: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct TomlProxy {
    kind: Option<String>,
    addr: String,
    port: u16,
    username: Option<String>,
    password: Option<String>,
}

fn non_empty(s: Option<String>) -> Option<String> {
    s.filter(|v| !v.trim().is_empty())
}

impl Config {
    pub fn from_toml_str(text: &str) -> Result<Self, ConfigError> {
        let raw: TomlConfig = toml::from_str(text).map_err(ConfigError::Toml)?;
        let d = Config::default();
        Ok(Config {
            prefix: non_empty(raw.prefix).unwrap_or(d.prefix),
            // api_id = 0 in the example file means "unset".
            api_id: raw.api_id.filter(|v| *v != 0),
            api_hash: non_empty(raw.api_hash),
            language: non_empty(raw.language).unwrap_or(d.language),
            timezone: non_empty(raw.timezone).unwrap_or(d.timezone),
            log_chat_id: raw.log_chat_id,
            proxy: raw.proxy.map(|p| ProxyConfig {
                kind: p
                    .kind
                    .as_deref()
                    .and_then(ProxyKind::parse)
                    .unwrap_or(ProxyKind::Socks5),
                addr: p.addr,
                port: p.port,
                username: non_empty(p.username),
                password: non_empty(p.password),
            }),
            sum_public_chat_ids: raw.sum_public_chat_ids.unwrap_or_default(),
            sum_public_chat_titles: raw
                .sum_public_chat_titles
                .unwrap_or_default()
                .into_iter()
                .filter(|t| !t.trim().is_empty())
                .collect(),
            sum_public_max_n: raw.sum_public_max_n.unwrap_or(d.sum_public_max_n).clamp(1, 1000),
            sum_public_cooldown_secs: raw
                .sum_public_cooldown_secs
                .unwrap_or(d.sum_public_cooldown_secs)
                .min(86_400),
            sum_public_user_cooldown_secs: raw
                .sum_public_user_cooldown_secs
                .unwrap_or(d.sum_public_user_cooldown_secs)
                .min(86_400),
            autochangename: {
                let a = raw.autochangename.unwrap_or_default();
                let ad = AutoChangeNameConfig::default();
                AutoChangeNameConfig {
                    enabled: a.enabled.unwrap_or(ad.enabled),
                    base_name: non_empty(a.base_name),
                    timezone: non_empty(a.timezone).unwrap_or(ad.timezone),
                    template: non_empty(a.template).unwrap_or(ad.template),
                    pause_on_manual: a.pause_on_manual.unwrap_or(ad.pause_on_manual),
                }
            },
        })
    }

    /// Legacy Python `data/config.yml`. Only the fields the Rust port
    /// needs are mapped; unknown keys (web_login, mixpanel-era flags,
    /// mtp_*, ...) are ignored on purpose.
    pub fn from_yaml_str(text: &str) -> Result<Self, ConfigError> {
        let v: serde_yaml::Value = serde_yaml::from_str(text).map_err(ConfigError::Yaml)?;
        let get = |k: &str| v.get(k);
        let as_str = |k: &str| get(k).and_then(|x| x.as_str()).map(str::to_string);
        let as_i64 = |k: &str| get(k).and_then(|x| x.as_i64());
        let d = Config::default();

        // log_chatid has lived both top-level and nested under `log:`.
        let log_chat_id = as_i64("log_chatid").or_else(|| {
            get("log")
                .and_then(|l| l.get("log_chatid"))
                .and_then(|x| x.as_i64())
        });

        // Python config: proxy_addr/proxy_port = SOCKS5,
        // http_addr/http_port = HTTP proxy. Prefer SOCKS5 (what
        // grammers can use directly).
        let proxy = match (as_str("proxy_addr"), as_i64("proxy_port")) {
            (Some(addr), Some(port)) if !addr.is_empty() && port > 0 => Some(ProxyConfig {
                kind: ProxyKind::Socks5,
                addr,
                port: port as u16,
                username: None,
                password: None,
            }),
            _ => match (as_str("http_addr"), as_i64("http_port")) {
                (Some(addr), Some(port)) if !addr.is_empty() && port > 0 => {
                    Some(ProxyConfig {
                        kind: ProxyKind::HttpConnect,
                        addr,
                        port: port as u16,
                        username: None,
                        password: None,
                    })
                }
                _ => None,
            },
        };

        Ok(Config {
            prefix: non_empty(as_str("prefix")).unwrap_or(d.prefix),
            api_id: as_i64("api_id").filter(|v| *v != 0),
            api_hash: non_empty(as_str("api_hash")),
            language: non_empty(as_str("application_language")).unwrap_or(d.language),
            timezone: non_empty(as_str("timezone")).unwrap_or(d.timezone),
            log_chat_id,
            proxy,
            ..Config::default()
        })
    }

    /// Load by file extension: `.toml` native, `.yml`/`.yaml` legacy.
    pub fn load_file(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path)?;
        match path.extension().and_then(|e| e.to_str()) {
            Some("toml") => Self::from_toml_str(&text),
            Some("yml") | Some("yaml") => Self::from_yaml_str(&text),
            _ => Err(ConfigError::UnknownFormat(path.display().to_string())),
        }
    }

    pub fn has_credentials(&self) -> bool {
        self.api_id.is_some() && self.api_hash.is_some()
    }

    /// Human-readable summary with secrets redacted. Safe to print/log.
    pub fn summary(&self) -> String {
        let proxy = match &self.proxy {
            Some(p) => format!("{:?} {}:{}", p.kind, p.addr, p.port),
            None => "none".to_string(),
        };
        format!(
            "prefix={:?} api_id={} api_hash={} language={} timezone={} \
             log_chat_id={} proxy={} sum_public_chats={}",
            self.prefix,
            self.api_id.map(|v| v.to_string()).unwrap_or_else(|| "<unset>".into()),
            if self.api_hash.is_some() { "<set>" } else { "<unset>" },
            self.language,
            self.timezone,
            self.log_chat_id
                .map(|v| v.to_string())
                .unwrap_or_else(|| "<unset>".into()),
            proxy,
            self.sum_public_chat_ids.len() + self.sum_public_chat_titles.len(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_full() {
        let c = Config::from_toml_str(
            r#"
            prefix = ","
            api_id = 12345
            api_hash = "deadbeef"
            language = "ja"
            timezone = "Asia/Tokyo"
            log_chat_id = -100123
            [proxy]
            kind = "socks5"
            addr = "127.0.0.1"
            port = 1080
            "#,
        )
        .unwrap();
        assert_eq!(c.prefix, ",");
        assert_eq!(c.api_id, Some(12345));
        assert!(c.has_credentials());
        assert_eq!(c.proxy.unwrap().kind, ProxyKind::Socks5);
    }

    #[test]
    fn toml_defaults_and_example_placeholders() {
        let c = Config::from_toml_str("api_id = 0\napi_hash = \"\"\n").unwrap();
        assert_eq!(c.prefix, "-");
        assert_eq!(c.api_id, None);
        assert_eq!(c.api_hash, None);
        assert!(!c.has_credentials());
    }

    #[test]
    fn toml_sum_public_chats() {
        let c = Config::from_toml_str(
            "sum_public_chat_ids = [-100123]\nsum_public_chat_titles = [\"Group\", \" \"]\nsum_public_max_n = 5000\n",
        )
        .unwrap();
        assert_eq!(c.sum_public_chat_ids, vec![-100123]);
        assert_eq!(c.sum_public_chat_titles, vec!["Group"]);
        assert_eq!(c.sum_public_max_n, 1000);
        assert_eq!(c.sum_public_cooldown_secs, 300);
        let d = Config::default();
        assert!(d.sum_public_chat_ids.is_empty() && d.sum_public_chat_titles.is_empty());
    }

    #[test]
    fn toml_autochangename() {
        let c = Config::from_toml_str(
            "[autochangename]\nenabled = true\nbase_name = \"ミドリ♪\"\ntimezone = \"Asia/Tokyo\"\npause_on_manual = false\n",
        )
        .unwrap();
        assert!(c.autochangename.enabled);
        assert_eq!(c.autochangename.base_name.as_deref(), Some("ミドリ♪"));
        assert_eq!(c.autochangename.timezone, "Asia/Tokyo");
        assert_eq!(
            c.autochangename.template,
            "{period}{hour}:{minute} {emoji}"
        );
        assert!(!c.autochangename.pause_on_manual);
        let d = Config::default().autochangename;
        assert!(!d.enabled && d.base_name.is_none());
        assert_eq!(d.timezone, "+09:00");
        assert!(d.pause_on_manual);
    }

    #[test]
    fn yaml_legacy_mapping() {
        let c = Config::from_yaml_str(
            r#"
            api_id: 999
            api_hash: abc123
            application_language: zh
            timezone: Asia/Tokyo
            proxy_addr: 127.0.0.1
            proxy_port: 7890
            http_addr: 127.0.0.1
            http_port: 7891
            web_login: false
            allow_analytic: false
            log:
              log_chatid: -100999
            "#,
        )
        .unwrap();
        assert_eq!(c.api_id, Some(999));
        assert_eq!(c.prefix, "-");
        assert_eq!(c.log_chat_id, Some(-100999));
        let p = c.proxy.unwrap();
        assert_eq!(p.kind, ProxyKind::Socks5);
        assert_eq!(p.port, 7890);
    }

    #[test]
    fn yaml_http_only_proxy() {
        let c = Config::from_yaml_str("http_addr: 10.0.0.1\nhttp_port: 8080\n").unwrap();
        assert_eq!(c.proxy.unwrap().kind, ProxyKind::HttpConnect);
    }

    #[test]
    fn summary_and_debug_redact_secrets() {
        let c = Config::from_toml_str("api_id = 1\napi_hash = \"supersecret\"\n").unwrap();
        assert!(!c.summary().contains("supersecret"));
        assert!(!format!("{c:?}").contains("supersecret"));
    }
}
