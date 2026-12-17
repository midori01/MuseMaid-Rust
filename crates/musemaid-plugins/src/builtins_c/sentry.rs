//! Sentry error reporting: port of `musemaid/modules/sentry.py`.
//! No command; startup + process-error hooks.
//!
//! Ported: `before_send` decision logic (session-revoked errors
//! delete the session and exit(1); 30-second rate limiting),
//! init configuration, user/context/tag payload construction,
//! DSN parsing/validation, and a Sentry event payload builder.
//! Nothing is sent.
//!
//! Gaps: actual delivery needs an HTTP client and either the
//! `sentry` crate (sentry-rust, tokio integration) or hand-rolled
//! envelope POSTs to `{dsn-host}/api/{project}/envelope/`;
//! `git rev-parse HEAD` for the release string is a shell-out the
//! wiring phase does (or build-time `env!("GIT_HASH")`);
//! session-file deletion + exit are process capabilities.
//!
//! Replicated quirk: the rate limiter updates its timestamp even
//! when dropping an event, so a steady stream of errors (one per
//! <30s) starves reporting indefinitely. Python:
//! `if time() <= last + 30: last = time(); return None`.
//!
//! Note: PLAN.md lists sentry as "Drop" (phone-home). Ported for
//! parity assessment; the DSN is config-supplied and never
//! hardcoded here (Python config has a built-in default DSN —
//! do not replicate that).

use super::json::{obj, Json};

pub const RATE_LIMIT_SECS: f64 = 30.0;
pub const TRACES_SAMPLE_RATE: f64 = 1.0;
pub const ENVIRONMENT: &str = "production";

/// `sentry_sdk.init(...)` arguments, or disabled (`init()` with no
/// DSN, which installs a no-op hub — the Python "fixme" notes the
/// web server may still report if it started enabled).
#[derive(Debug, Clone, PartialEq)]
pub struct SentryConfig {
    pub dsn: Option<String>,
    pub traces_sample_rate: f64,
    /// `git rev-parse HEAD` output.
    pub release: Option<String>,
    pub environment: &'static str,
    /// Python registers HttpxIntegration; the Rust equivalent is
    /// whatever HTTP client instrumentation the wiring phase picks.
    pub http_integration: bool,
}

impl SentryConfig {
    pub fn from_config(error_report: bool, dsn: &str, git_hash: Option<String>) -> Self {
        if error_report {
            Self {
                dsn: Some(dsn.to_string()),
                traces_sample_rate: TRACES_SAMPLE_RATE,
                release: git_hash,
                environment: ENVIRONMENT,
                http_integration: true,
            }
        } else {
            Self {
                dsn: None,
                traces_sample_rate: 0.0,
                release: None,
                environment: ENVIRONMENT,
                http_integration: false,
            }
        }
    }

    pub fn enabled(&self) -> bool {
        self.dsn.as_deref().is_some_and(|d| !d.is_empty())
    }
}

/// Parsed DSN: `https://{public_key}@{host}/{project_id}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dsn {
    pub scheme: String,
    pub public_key: String,
    pub host: String,
    pub project_id: String,
}

impl Dsn {
    pub fn parse(dsn: &str) -> Option<Self> {
        let (scheme, rest) = dsn.split_once("://")?;
        let (public_key, host_and_project) = rest.split_once('@')?;
        let (host, project_id) = host_and_project.rsplit_once('/')?;
        if scheme.is_empty() || public_key.is_empty() || host.is_empty() || project_id.is_empty() {
            return None;
        }
        Some(Self {
            scheme: scheme.to_string(),
            public_key: public_key.to_string(),
            host: host.to_string(),
            project_id: project_id.to_string(),
        })
    }

    /// Envelope ingestion endpoint for hand-rolled delivery.
    pub fn envelope_url(&self) -> String {
        format!(
            "{}://{}/api/{}/envelope/",
            self.scheme, self.host, self.project_id
        )
    }

    /// `X-Sentry-Auth` header value (sentry_version 7).
    pub fn auth_header(&self, client: &str) -> String {
        format!(
            "Sentry sentry_version=7, sentry_client={client}, sentry_key={}",
            self.public_key
        )
    }
}

// ---------------------------------------------------------------------
// before_send
// ---------------------------------------------------------------------

/// Exception categories `before_send` distinguishes. Python checks
/// `isinstance(exc, (Unauthorized, UsernameInvalid))` — account
/// deleted/deactivated or session revoked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Unauthorized,
    UsernameInvalid,
    Other,
}

impl ErrorKind {
    pub fn from_type_name(name: &str) -> Self {
        match name {
            "Unauthorized" => ErrorKind::Unauthorized,
            "UsernameInvalid" => ErrorKind::UsernameInvalid,
            _ => ErrorKind::Other,
        }
    }
    pub fn is_session_fatal(&self) -> bool {
        matches!(self, ErrorKind::Unauthorized | ErrorKind::UsernameInvalid)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BeforeSend {
    /// Send the event.
    Send,
    /// Drop it (rate limited).
    Drop,
    /// Delete the session file and exit(1); event not sent.
    RemoveSessionAndExit,
}

/// Stateful `sentry_before_send`. Initialised with the module-load
/// time, so errors in the first 30s after startup are dropped.
#[derive(Debug, Clone)]
pub struct BeforeSendFilter {
    last_report_time: f64,
}

impl BeforeSendFilter {
    pub fn new(start_time: f64) -> Self {
        Self {
            last_report_time: start_time,
        }
    }

    pub fn decide(&mut self, kind: ErrorKind, now: f64) -> BeforeSend {
        if kind.is_session_fatal() {
            return BeforeSend::RemoveSessionAndExit;
        }
        let decision = if now <= self.last_report_time + RATE_LIMIT_SECS {
            BeforeSend::Drop
        } else {
            BeforeSend::Send
        };
        // Python updates the timestamp on both paths (starvation
        // quirk documented at module level).
        self.last_report_time = now;
        decision
    }
}

// ---------------------------------------------------------------------
// User / context / event payloads
// ---------------------------------------------------------------------

/// `sentry_sdk.set_user({...})` from the startup hook.
pub fn user_payload(id: i64, first_name: &str, username: Option<&str>) -> Json {
    let mut user = obj(vec![
        ("id", Json::Int(id)),
        ("name", Json::Str(first_name.to_string())),
        ("ip_address", Json::Str("{{auto}}".into())),
    ]);
    if let Some(username) = username {
        user.set("username", Json::Str(username.to_string()));
    }
    user
}

/// `set_context("Target", {...})` + `set_tag("com", command)` from
/// the process-error hook. Sender: `from_user.id` overridden by
/// `sender_chat.id`, `""` if neither (Python stringifies both ids).
pub fn target_context(
    chat_id: i64,
    from_user_id: Option<i64>,
    sender_chat_id: Option<i64>,
    message_text: Option<&str>,
) -> Json {
    let sender = sender_chat_id
        .or(from_user_id)
        .map(|id| id.to_string())
        .unwrap_or_default();
    obj(vec![
        ("ChatID", Json::Str(chat_id.to_string())),
        ("UserID", Json::Str(sender)),
        ("Msg", Json::Str(message_text.unwrap_or("").to_string())),
    ])
}

/// Minimal Sentry event payload (what `capture_exception` builds):
/// exception type/value, level, platform, release, environment,
/// user, Target context, `com` tag. Stack frames are the SDK's
/// job in the wiring phase.
#[allow(clippy::too_many_arguments)]
pub fn event_payload(
    config: &SentryConfig,
    event_id: &str,
    timestamp: f64,
    exc_type: &str,
    exc_value: &str,
    user: Option<Json>,
    target: Option<Json>,
    command: Option<&str>,
) -> Json {
    let mut event = obj(vec![
        ("event_id", Json::Str(event_id.to_string())),
        ("timestamp", Json::Float(timestamp)),
        ("platform", Json::Str("other".into())),
        ("level", Json::Str("error".into())),
        ("environment", Json::Str(config.environment.into())),
        (
            "exception",
            obj(vec![(
                "values",
                Json::Arr(vec![obj(vec![
                    ("type", Json::Str(exc_type.to_string())),
                    ("value", Json::Str(exc_value.to_string())),
                ])]),
            )]),
        ),
    ]);
    if let Some(release) = &config.release {
        event.set("release", Json::Str(release.clone()));
    }
    if let Some(user) = user {
        event.set("user", user);
    }
    if let Some(target) = target {
        event.set("contexts", obj(vec![("Target", target)]));
    }
    if let Some(command) = command {
        event.set("tags", obj(vec![("com", Json::Str(command.to_string()))]));
    }
    event
}

/// Whether the process-error hook reports at all.
pub fn should_report(error_report_enabled: bool) -> bool {
    error_report_enabled
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_enabled_and_disabled() {
        let on = SentryConfig::from_config(true, "https://k@o1.ingest.sentry.io/2", Some("abc".into()));
        assert!(on.enabled());
        assert_eq!(on.traces_sample_rate, 1.0);
        assert_eq!(on.release.as_deref(), Some("abc"));
        let off = SentryConfig::from_config(false, "https://k@h/2", Some("abc".into()));
        assert!(!off.enabled());
        assert_eq!(off.dsn, None);
    }

    #[test]
    fn dsn_parsing() {
        let dsn = Dsn::parse("https://publickey@o416616.ingest.sentry.io/4506478732443653").unwrap();
        assert_eq!(dsn.public_key, "publickey");
        assert_eq!(dsn.host, "o416616.ingest.sentry.io");
        assert_eq!(dsn.project_id, "4506478732443653");
        assert_eq!(
            dsn.envelope_url(),
            "https://o416616.ingest.sentry.io/api/4506478732443653/envelope/"
        );
        assert!(dsn.auth_header("musemaid/0.1").contains("sentry_key=publickey"));
        assert_eq!(Dsn::parse("not a dsn"), None);
        assert_eq!(Dsn::parse("https://@host/1"), None);
        assert_eq!(Dsn::parse("https://key@host/"), None);
    }

    #[test]
    fn before_send_rate_limit_and_fatal() {
        let mut f = BeforeSendFilter::new(1000.0);
        // Within 30s of startup: dropped.
        assert_eq!(f.decide(ErrorKind::Other, 1010.0), BeforeSend::Drop);
        // Starvation quirk: each dropped event pushes the window.
        assert_eq!(f.decide(ErrorKind::Other, 1039.0), BeforeSend::Drop);
        assert_eq!(f.decide(ErrorKind::Other, 1068.0), BeforeSend::Drop);
        // A >30s gap lets one through.
        assert_eq!(f.decide(ErrorKind::Other, 1100.0), BeforeSend::Send);
        assert_eq!(f.decide(ErrorKind::Other, 1110.0), BeforeSend::Drop);
        // Session-fatal wins regardless of rate limit.
        assert_eq!(
            f.decide(ErrorKind::Unauthorized, 1111.0),
            BeforeSend::RemoveSessionAndExit
        );
        assert_eq!(
            f.decide(ErrorKind::UsernameInvalid, 9999.0),
            BeforeSend::RemoveSessionAndExit
        );
        assert_eq!(ErrorKind::from_type_name("ValueError"), ErrorKind::Other);
    }

    #[test]
    fn payloads() {
        let user = user_payload(42, "Midori", Some("midori"));
        let v: serde_json::Value = serde_json::from_str(&user.to_compact()).unwrap();
        assert_eq!(v["id"], 42);
        assert_eq!(v["ip_address"], "{{auto}}");
        assert_eq!(v["username"], "midori");
        let user = user_payload(42, "Midori", None);
        assert!(user.get("username").is_none());

        let target = target_context(-100, Some(7), Some(-100), Some("-apt list"));
        let v: serde_json::Value = serde_json::from_str(&target.to_compact()).unwrap();
        assert_eq!(v["ChatID"], "-100");
        assert_eq!(v["UserID"], "-100"); // sender_chat overrides
        assert_eq!(v["Msg"], "-apt list");
        let target = target_context(5, None, None, None);
        let v: serde_json::Value = serde_json::from_str(&target.to_compact()).unwrap();
        assert_eq!(v["UserID"], "");
        assert_eq!(v["Msg"], "");

        let cfg = SentryConfig::from_config(true, "https://k@h/1", Some("deadbeef".into()));
        let event = event_payload(
            &cfg,
            "0123456789abcdef0123456789abcdef",
            1_700_000_000.0,
            "ValueError",
            "boom",
            Some(user_payload(42, "Midori", None)),
            Some(target_context(5, Some(42), None, Some("-dc"))),
            Some("dc"),
        );
        let v: serde_json::Value = serde_json::from_str(&event.to_compact()).unwrap();
        assert_eq!(v["exception"]["values"][0]["type"], "ValueError");
        assert_eq!(v["release"], "deadbeef");
        assert_eq!(v["environment"], "production");
        assert_eq!(v["tags"]["com"], "dc");
        assert_eq!(v["contexts"]["Target"]["ChatID"], "5");
        assert!(should_report(true));
        assert!(!should_report(false));
    }
}
