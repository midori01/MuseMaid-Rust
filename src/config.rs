use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde::{Deserialize, Deserializer};
use serde_yaml::{Mapping, Value};

use crate::util::{env_nonempty, home_path, write_private};

// No Debug derive: the config holds credentials.
#[derive(Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    pub prefix: String,
    /// 0 = unset.
    pub api_id: i32,
    pub api_hash: String,
    pub log_chat_id: Option<i64>,
    pub proxy: Option<ProxyConfig>,
    /// Chats where any member may use `-sum`.
    pub sum_public_chat_ids: Vec<i64>,
    /// Exact titles, resolved to ids once at startup.
    pub sum_public_chat_titles: Vec<String>,
    pub sum_public_max_n: u32,
    pub sum_public_cooldown_secs: u64,
    pub sum_public_user_cooldown_secs: u64,
    pub autochangename: AutoChangeName,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            prefix: "-".into(),
            api_id: 0,
            api_hash: String::new(),
            log_chat_id: None,
            proxy: None,
            sum_public_chat_ids: Vec::new(),
            sum_public_chat_titles: Vec::new(),
            sum_public_max_n: 200,
            sum_public_cooldown_secs: 300,
            sum_public_user_cooldown_secs: 900,
            autochangename: AutoChangeName::default(),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct AutoChangeName {
    pub enabled: bool,
    /// Unset: extracted from the profile and written back to the config.
    pub base_name: Option<String>,
    pub timezone: String,
    pub template: String,
    pub pause_on_manual: bool,
}

impl Default for AutoChangeName {
    fn default() -> Self {
        Self {
            enabled: false,
            base_name: None,
            timezone: "+09:00".into(),
            template: "{period}{hour}:{minute} {emoji}".into(),
            pause_on_manual: true,
        }
    }
}

#[derive(Clone, Deserialize)]
pub struct ProxyConfig {
    #[serde(default, deserialize_with = "proxy_scheme")]
    pub kind: ProxyKind,
    pub addr: String,
    pub port: u16,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
}

#[derive(Clone, Copy, Default, PartialEq)]
pub enum ProxyKind {
    #[default]
    Socks5,
    Http,
}

fn proxy_scheme<'de, D: Deserializer<'de>>(deserializer: D) -> Result<ProxyKind, D::Error> {
    let kind = String::deserialize(deserializer)?;
    match kind.to_ascii_lowercase().as_str() {
        "socks5" | "socks" | "" => Ok(ProxyKind::Socks5),
        "http" | "http_connect" | "connect" => Ok(ProxyKind::Http),
        _ => Err(serde::de::Error::custom(format!("unknown proxy kind {kind:?} (socks5 or http)"))),
    }
}

/// As little as a URL allows: grammers does not decode SOCKS5 credentials.
const CREDENTIALS: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-').remove(b'_').remove(b'.').remove(b'~').remove(b'!').remove(b'$')
    .remove(b'&').remove(b'*').remove(b'(').remove(b')').remove(b'+').remove(b',');

impl ProxyConfig {
    pub fn url(&self) -> String {
        let encode = |s: &str| utf8_percent_encode(s, CREDENTIALS).to_string();
        let auth = match (self.username.trim(), self.password.trim()) {
            ("", _) => String::new(),
            (_, "") => format!("{}@", encode(&self.username)),
            _ => format!("{}:{}@", encode(&self.username), encode(&self.password)),
        };
        format!("{}://{auth}{}:{}", self.scheme(), self.addr, self.port)
    }

    fn scheme(&self) -> &'static str {
        if self.kind == ProxyKind::Http { "http" } else { "socks5" }
    }
}

impl Config {
    /// Load the explicit file, else `./musemaid.toml`, else the legacy
    /// Python config, else defaults; environment credentials win.
    pub fn load(explicit: Option<&Path>) -> Result<(Self, Option<PathBuf>)> {
        let candidates = [PathBuf::from("musemaid.toml"), home_path("musemaid/data/config.yml")];
        let path = explicit.map(PathBuf::from).or_else(|| candidates.into_iter().find(|p| p.exists()));
        let mut config = match &path {
            Some(path) => Self::read(path).with_context(|| format!("failed to load {}", path.display()))?,
            None => Self::default(),
        };
        if let Some(id) = env_nonempty("MUSEMAID_API_ID") {
            config.api_id = id.trim().parse().context("MUSEMAID_API_ID is not a number")?;
        }
        if let Some(hash) = env_nonempty("MUSEMAID_API_HASH") {
            config.api_hash = hash.trim().into();
        }
        Ok((config, path))
    }

    fn read(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)?;
        match path.extension().and_then(|e| e.to_str()) {
            Some("toml") => Self::from_toml(&text),
            Some("yml" | "yaml") => Self::from_yaml(&text),
            _ => bail!("unknown config format"),
        }
    }

    fn from_toml(text: &str) -> Result<Self> {
        let config: Self = toml::from_str(text).map_err(|e| {
            // Display would quote the offending line, which may be a secret.
            let line = e.span().map_or(0, |span| text[..span.start].matches('\n').count() + 1);
            anyhow!("line {line}: {}", e.message())
        })?;
        Ok(config.normalized())
    }

    fn from_yaml(text: &str) -> Result<Self> {
        let map = yaml_mapping(text)?;
        let string = |key: &str| map.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
        let log = map.get("log").and_then(|log| log.get("log_chatid"));
        let proxy = |addr: &str, port: &str, kind| {
            let port = yaml_int(map.get(port)).and_then(|port| u16::try_from(port).ok()).filter(|port| *port > 0)?;
            let addr = Some(string(addr)).filter(|addr| !addr.is_empty())?;
            Some(ProxyConfig { kind, addr, port, username: String::new(), password: String::new() })
        };
        let config = Self {
            prefix: string("prefix"),
            api_id: yaml_int(map.get("api_id")).unwrap_or(0).try_into().context("api_id out of range")?,
            api_hash: string("api_hash"),
            log_chat_id: yaml_int(map.get("log_chatid")).or_else(|| yaml_int(log)),
            proxy: proxy("proxy_addr", "proxy_port", ProxyKind::Socks5)
                .or_else(|| proxy("http_addr", "http_port", ProxyKind::Http)),
            ..Self::default()
        };
        Ok(config.normalized())
    }

    /// Blank strings mean "unset".
    fn normalized(mut self) -> Self {
        let default = Self::default();
        let or_default = |value: &mut String, default: String| {
            if value.trim().is_empty() {
                *value = default;
            }
        };
        or_default(&mut self.prefix, default.prefix);
        or_default(&mut self.autochangename.timezone, default.autochangename.timezone);
        or_default(&mut self.autochangename.template, default.autochangename.template);
        self.autochangename.base_name = self.autochangename.base_name.filter(|name| !name.trim().is_empty());
        self.log_chat_id = self.log_chat_id.filter(|id| *id != 0);
        self.sum_public_chat_titles.retain(|title| !title.trim().is_empty());
        self.sum_public_max_n = self.sum_public_max_n.clamp(1, 1000);
        self.sum_public_cooldown_secs = self.sum_public_cooldown_secs.min(86_400);
        self.sum_public_user_cooldown_secs = self.sum_public_user_cooldown_secs.min(86_400);
        self
    }

    pub fn has_credentials(&self) -> bool {
        self.api_id > 0 && !self.api_hash.trim().is_empty()
    }

    /// One line without secrets.
    pub fn summary(&self) -> String {
        let credentials = if self.has_credentials() { "set" } else { "unset" };
        let log_chat = self.log_chat_id.map_or("unset".into(), |id| id.to_string());
        let proxy =
            self.proxy.as_ref().map_or("none".into(), |p| format!("{}://{}:{}", p.scheme(), p.addr, p.port));
        let public = self.sum_public_chat_ids.len() + self.sum_public_chat_titles.len();
        format!(
            "prefix={:?} credentials={credentials} log_chat_id={log_chat} proxy={proxy} sum_public_chats={public}",
            self.prefix
        )
    }
}

fn yaml_int(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::String(s) => s.trim().parse().ok(),
        value => value.as_i64(),
    }
}

/// The Python config may repeat top-level keys (PyYAML keeps the last
/// one), which serde_yaml rejects; merge the top-level blocks instead.
fn yaml_mapping(text: &str) -> Result<Mapping> {
    let error = match serde_yaml::from_str::<Mapping>(text) {
        Ok(map) => return Ok(map),
        Err(error) => error,
    };
    let mut blocks = vec![String::new()];
    for line in text.lines() {
        if line.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_') {
            blocks.push(String::new());
        }
        let block = blocks.last_mut().expect("never empty");
        block.push_str(line);
        block.push('\n');
    }
    let mut merged = Mapping::new();
    for block in blocks {
        match serde_yaml::from_str::<Option<Mapping>>(&block) {
            Ok(map) => merged.extend(map.unwrap_or_default()),
            Err(_) => return Err(error.into()),
        }
    }
    Ok(merged)
}

/// Set `[autochangename] base_name`, keeping the rest of the file as is.
pub fn persist_base_name(path: &Path, base: &str) -> Result<()> {
    let mut doc: toml_edit::DocumentMut = std::fs::read_to_string(path)?.parse()?;
    let table = doc.entry("autochangename").or_insert(toml_edit::table());
    let table = table.as_table_like_mut().context("autochangename is not a table")?;
    table.insert("base_name", toml_edit::value(base));
    write_private(path, doc.to_string().as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::TempPath;

    fn toml_error(text: &str) -> String {
        Config::from_toml(text).err().unwrap().to_string()
    }

    #[test]
    fn example_configs_parse() {
        let text = include_str!("../config.example.toml");
        let config = Config::from_toml(text).unwrap();
        assert_eq!(config.prefix, "-");
        assert!(!config.has_credentials());
        assert_eq!(config.proxy.unwrap().url(), "http://hatch-egress-proxy:3128");
    }

    #[test]
    fn blank_values_fall_back_and_limits_are_clamped() {
        let config = Config::from_toml(
            "prefix = ''\nsum_public_chat_titles = ['', 'A']\nsum_public_max_n = 5000\n[autochangename]\nbase_name = ' '",
        )
        .unwrap();
        assert_eq!(config.prefix, "-");
        assert_eq!(config.sum_public_chat_titles, ["A"]);
        assert_eq!(config.sum_public_max_n, 1000);
        assert_eq!(config.autochangename.base_name, None);
    }

    #[test]
    fn errors_name_the_line_but_not_its_content() {
        let error = toml_error("prefix = '-'\napi_hash = secret");
        assert!(error.starts_with("line 2:") && !error.contains("secret"), "{error}");
        assert!(toml_error("[proxy]\nkind = 'https'\naddr = 'a'\nport = 1").contains("unknown proxy kind"));
    }

    #[test]
    fn proxy_credentials_are_encoded() {
        let config = Config::from_toml(
            "[proxy]\nkind = 'socks5'\naddr = '127.0.0.1'\nport = 1080\nusername = 'u@x'\npassword = 'p:s'",
        )
        .unwrap();
        assert_eq!(config.proxy.unwrap().url(), "socks5://u%40x:p%3As@127.0.0.1:1080");
    }

    #[test]
    fn legacy_yaml_with_repeated_keys_and_quoted_numbers() {
        let config = Config::from_yaml(
            "api_id: \"42\"\napi_hash: abc\nlog:\n  log_chatid: 1\nhttp_addr: h\nhttp_port: 3128\n# note\nlog:\n  log_chatid: \"-100\"\n",
        )
        .unwrap();
        assert_eq!((config.api_id, config.log_chat_id), (42, Some(-100)));
        assert_eq!(config.proxy.unwrap().url(), "http://h:3128");
        assert!(Config::from_yaml("api_id: [").is_err());
    }

    #[test]
    fn base_name_is_persisted_in_place() {
        let path = TempPath::new(".toml");
        for (before, after) in [
            ("a = 1 # keep\n", "a = 1 # keep\n\n[autochangename]\nbase_name = \"x\\\"y\"\n"),
            (
                "[autochangename]\nbase_name = \"old\"\nenabled = true\n",
                "[autochangename]\nbase_name = \"x\\\"y\"\nenabled = true\n",
            ),
        ] {
            std::fs::write(&*path, before).unwrap();
            persist_base_name(&path, "x\"y").unwrap();
            let text = std::fs::read_to_string(&*path).unwrap();
            assert_eq!(text.replace("'x\"y'", "\"x\\\"y\""), after);
        }
    }
}
