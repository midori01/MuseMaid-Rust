//! Telegram transport adapter (grammers).
//!
//! Phase 3: [`runtime`] wires grammers updates to command
//! dispatch (prefix `~`; the Python instance uses `-`) and
//! executes handler result actions (edit/send/delete/photo/
//! inline-result/forward/copy/log). It never logs in — the
//! session file must already be authorized by the `login`
//! binary, and must be distinct from the Pyrogram session so
//! the two instances coexist during dual-run.

use musemaid_core::{Config, ProxyKind};
use std::fmt;
use std::path::PathBuf;

pub mod flood_wait;
pub mod login;
pub mod proxy_bridge;
#[cfg(feature = "grammers")]
pub mod runtime;
pub mod session_convert;

/// Re-exported so the binary can spawn/block without its own
/// tokio dependency (its Cargo.toml predates the runtime).
pub use tokio;

pub use proxy_bridge::{
    start_bridge, start_bridge_from_config, BridgeHandle, UpstreamProxy,
};

#[cfg(feature = "grammers")]
pub use grammers_client::{media, message, peer, session, tl, update, Client};
#[cfg(feature = "grammers")]
pub use runtime::{
    execute_actions, gate, html_input, markdown_input, permission_name, reply_to_message_id_of, run_blocking as run_runtime_blocking,
    Action, BackgroundJob, ChatKind, CommandEntry, CommandHandler, CommandMeta,
    CommandRegistry, FnHandler, ForwardSnapshot, GateDecision, IncomingDecision,
    Invocation, MediaSnapshot, MessageFacts, NoSudo, ParseMode, PluginAdapter,
    ReplySnapshot, RuntimeError, RuntimeOptions, SudoAuthorizer, Transport,
    DEFAULT_PREFIX, DEFAULT_SESSION_PATH, EGRESS_PROXY_ADDR,
};

/// How the session will be obtained when login is implemented.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionPlan {
    /// Interactive phone/code login, fresh session file.
    FreshLogin { session_path: PathBuf },
    /// Import the auth key from the existing Pyrogram
    /// `musemaid.session` (SQLite) at cutover only, so the account
    /// keeps its existing authorization instead of creating a new one.
    /// Must only run while the Python instance is stopped.
    ImportPyrogramAuthKey {
        pyrogram_session: PathBuf,
        session_path: PathBuf,
    },
}

/// grammers supports SOCKS5 proxies only. Where egress requires HTTP
/// CONNECT (Muse VM), run a local bridge: listen SOCKS5, dial out via
/// HTTP CONNECT to the upstream egress proxy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyBridge {
    /// Local SOCKS5 listen address grammers connects to.
    pub listen: String,
    /// Upstream HTTP CONNECT proxy (host:port).
    pub upstream_http_connect: String,
}

#[derive(Clone, PartialEq, Eq)]
pub struct TelegramSettings {
    pub api_id: i64,
    pub api_hash: String,
    pub session: SessionPlan,
    /// SOCKS5 endpoint for grammers, if any (bridge listen addr when
    /// bridging). `None` = direct connection.
    pub socks5: Option<String>,
    pub bridge: Option<ProxyBridge>,
}

impl fmt::Debug for TelegramSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelegramSettings")
            .field("api_id", &self.api_id)
            .field("api_hash", &"<set>")
            .field("session", &self.session)
            .field("socks5", &self.socks5)
            .field("bridge", &self.bridge)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsError {
    MissingCredentials,
    /// Config asks for HTTP CONNECT directly; grammers cannot do
    /// that — a SOCKS5->HTTP CONNECT bridge must be configured.
    HttpConnectNeedsBridge,
}

impl fmt::Display for SettingsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingCredentials => write!(f, "api_id/api_hash not configured"),
            Self::HttpConnectNeedsBridge => write!(
                f,
                "HTTP CONNECT proxy configured but grammers is SOCKS5-only; \
                 configure a SOCKS5->HTTP CONNECT bridge"
            ),
        }
    }
}

impl std::error::Error for SettingsError {}

impl TelegramSettings {
    pub fn from_config(
        cfg: &Config,
        session: SessionPlan,
        bridge: Option<ProxyBridge>,
    ) -> Result<Self, SettingsError> {
        let (api_id, api_hash) = match (cfg.api_id, &cfg.api_hash) {
            (Some(id), Some(hash)) => (id, hash.clone()),
            _ => return Err(SettingsError::MissingCredentials),
        };
        let socks5 = match (&cfg.proxy, &bridge) {
            (Some(p), _) if p.kind == ProxyKind::Socks5 => {
                Some(format!("{}:{}", p.addr, p.port))
            }
            (Some(p), Some(b)) if p.kind == ProxyKind::HttpConnect => {
                Some(b.listen.clone())
            }
            (Some(_), None) => return Err(SettingsError::HttpConnectNeedsBridge),
            _ => bridge.as_ref().map(|b| b.listen.clone()),
        };
        Ok(Self { api_id, api_hash, session, socks5, bridge })
    }
}

/// Superseded by [`runtime::run_blocking`]; kept so older callers
/// fail loudly instead of silently doing nothing.
#[deprecated(note = "use runtime::run_blocking")]
pub fn connect(_settings: &TelegramSettings) -> Result<(), &'static str> {
    Err("use runtime::run_blocking")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_with_proxy(kind: &str) -> Config {
        Config::from_toml_str(&format!(
            "api_id = 1\napi_hash = \"h\"\n[proxy]\nkind = \"{kind}\"\n\
             addr = \"127.0.0.1\"\nport = 1080\n"
        ))
        .unwrap()
    }

    fn plan() -> SessionPlan {
        SessionPlan::FreshLogin { session_path: "musemaid.session".into() }
    }

    #[test]
    fn socks5_passes_through() {
        let s = TelegramSettings::from_config(&cfg_with_proxy("socks5"), plan(), None)
            .unwrap();
        assert_eq!(s.socks5.as_deref(), Some("127.0.0.1:1080"));
    }

    #[test]
    fn http_connect_without_bridge_is_rejected() {
        let err = TelegramSettings::from_config(&cfg_with_proxy("http"), plan(), None)
            .unwrap_err();
        assert_eq!(err, SettingsError::HttpConnectNeedsBridge);
    }

    #[test]
    fn http_connect_with_bridge_uses_bridge_listen() {
        let bridge = ProxyBridge {
            listen: "127.0.0.1:11080".into(),
            upstream_http_connect: "127.0.0.1:1080".into(),
        };
        let s = TelegramSettings::from_config(
            &cfg_with_proxy("http"),
            plan(),
            Some(bridge),
        )
        .unwrap();
        assert_eq!(s.socks5.as_deref(), Some("127.0.0.1:11080"));
    }

    #[test]
    fn missing_credentials_rejected_and_connect_is_stub() {
        assert_eq!(
            TelegramSettings::from_config(&Config::default(), plan(), None)
                .unwrap_err(),
            SettingsError::MissingCredentials
        );
        let s = TelegramSettings::from_config(&cfg_with_proxy("socks5"), plan(), None)
            .unwrap();
        assert!(connect(&s).is_err());
        assert!(!format!("{s:?}").contains("\"h\""));
    }
}
