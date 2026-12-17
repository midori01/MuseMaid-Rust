//! Mixpanel analytics: port of `musemaid/modules/mixpanel.py`.
//! No command; startup + command-postprocessor hooks, plus the
//! sponsored-message read/click tracker.
//!
//! Ported: event/people payload construction byte-for-byte
//! (compact JSON, insertion order, `$insert_id`, `mp_lib`,
//! `$lib_version`), endpoint/form-parameter construction,
//! people-set once-only state, sender-id resolution, command
//! properties, sponsored track payloads and scheduling bounds,
//! `ALLOW_ANALYTIC` gating. Nothing is sent: builders return an
//! [`ApiCall`] the wiring phase POSTs (10s timeout, errors
//! suppressed, exactly like Python).
//!
//! Gaps: HTTP client; `$insert_id` needs a UUID source (caller
//! supplies it; [`insert_id_from_seed`] formats one from entropy
//! the caller provides); sponsored messages need raw MTProto
//! (`GetSponsoredMessages`/`ViewSponsoredMessage`/
//! `ClickSponsoredMessage`) via grammers' `tl` layer; the 1–5h
//! interval job needs the scheduler.
//!
//! Note: PLAN.md lists mixpanel as "Drop" (analytics phone-home).
//! It is ported here for parity assessment; whether it ships, and
//! whether `ALLOW_ANALYTIC` defaults on, is a product decision.
//! The token is config-supplied and never hardcoded here (Python
//! config has a built-in default token — do not replicate that).

use super::json::{obj, Json};

pub const API_HOST: &str = "api.mixpanel.com";
pub const LIB_VERSION: &str = "4.10.0";
pub const SPONSORED_CHANNELS: [&str; 1] = ["MuseMaid_Modify"];

/// A ready-to-send Mixpanel API call: POST `url` with form params
/// `data` (compact JSON), `verbose=1`, `ip=0`.
#[derive(Debug, Clone, PartialEq)]
pub struct ApiCall {
    pub url: String,
    pub data: String,
    pub verbose: u8,
    pub ip: u8,
    /// Python suppresses all request errors and uses timeout=10.0.
    pub timeout_secs: f64,
}

impl ApiCall {
    fn new(endpoint: &str, data: String) -> Option<Self> {
        let url = match endpoint {
            "events" => format!("https://{API_HOST}/track"),
            "people" => format!("https://{API_HOST}/engage"),
            _ => return None,
        };
        Some(Self {
            url,
            data,
            verbose: 1,
            ip: 0,
            timeout_secs: 10.0,
        })
    }
}

/// Python `Mixpanel` client state (token + people-set flag).
#[derive(Debug, Clone)]
pub struct Mixpanel {
    token: String,
    pub is_people_set: bool,
}

impl Mixpanel {
    pub fn new(token: impl Into<String>) -> Self {
        Self {
            token: token.into(),
            is_people_set: false,
        }
    }

    /// `track(distinct_id, event_name, properties)` payload.
    /// `now` is `time.time()` (float seconds), `insert_id` is
    /// `uuid.uuid4().hex` (32 hex chars, no dashes).
    pub fn track(
        &self,
        distinct_id: &str,
        event_name: &str,
        properties: Vec<(&str, Json)>,
        now: f64,
        insert_id: &str,
    ) -> ApiCall {
        let mut all = obj(vec![
            ("token", Json::Str(self.token.clone())),
            ("distinct_id", Json::Str(distinct_id.to_string())),
            ("time", Json::Float(now)),
            ("$insert_id", Json::Str(insert_id.to_string())),
            ("mp_lib", Json::Str("python".into())),
            ("$lib_version", Json::Str(LIB_VERSION.into())),
        ]);
        // Caller properties update() over the defaults.
        for (k, v) in properties {
            all.set(k, v);
        }
        let event = obj(vec![
            ("event", Json::Str(event_name.to_string())),
            ("properties", all),
        ]);
        ApiCall::new("events", event.to_compact()).expect("events endpoint exists")
    }

    /// `people_set(distinct_id, properties, force_update)` payload.
    /// Returns `None` when already set and not forced (Python
    /// returns early); otherwise marks people as set, as Python
    /// does after the call regardless of its result.
    pub fn people_set(
        &mut self,
        distinct_id: &str,
        properties: Vec<(&str, Json)>,
        force_update: bool,
        now: f64,
    ) -> Option<ApiCall> {
        if self.is_people_set && !force_update {
            return None;
        }
        let record = obj(vec![
            ("$token", Json::Str(self.token.clone())),
            ("$time", Json::Float(now)),
            ("$distinct_id", Json::Str(distinct_id.to_string())),
            ("$set", obj(properties)),
        ]);
        self.is_people_set = true;
        ApiCall::new("people", record.to_compact())
    }
}

/// Format 16 entropy bytes as a uuid4-style hex insert id
/// (version/variant bits set like `uuid.uuid4().hex`).
pub fn insert_id_from_seed(mut bytes: [u8; 16]) -> String {
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Python `DatetimeSerializer`: `%Y-%m-%dT%H:%M:%S` (naive, local).
/// Here: UTC from a Unix timestamp, pure civil-date conversion.
pub fn format_datetime_utc(unix_secs: i64) -> String {
    let days = unix_secs.div_euclid(86_400);
    let secs = unix_secs.rem_euclid(86_400);
    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}",
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

// ---------------------------------------------------------------------
// Hook payload logic
// ---------------------------------------------------------------------

/// `set_people` profile properties from `bot.me`.
pub fn people_properties(
    first_name: &str,
    is_premium: bool,
    username: Option<&str>,
) -> Vec<(&'static str, Json)> {
    let mut props = vec![
        ("$first_name", Json::Str(first_name.to_string())),
        ("is_premium", Json::Bool(is_premium)),
    ];
    if let Some(username) = username {
        props.push(("username", Json::Str(username.to_string())));
    }
    props
}

/// Sender resolution in `mixpanel_report`: `from_user.id`, overridden
/// by `sender_chat.id`; a negative id on an outgoing message means
/// "posted as channel" and is replaced with the bot's own id.
/// (Python initialises `sender_id = ""` and would TypeError on
/// `"" < 0` if both are missing; here that case yields `me_id`.)
pub fn resolve_sender_id(
    from_user_id: Option<i64>,
    sender_chat_id: Option<i64>,
    outgoing: bool,
    me_id: i64,
) -> i64 {
    let sender = sender_chat_id.or(from_user_id).unwrap_or(me_id);
    if sender < 0 && outgoing {
        me_id
    } else {
        sender
    }
}

/// Command-postprocessor event: name `Function {command}`,
/// properties `{command, bot_id[, sub_command]}`.
pub fn command_event(
    mp: &Mixpanel,
    sender_id: i64,
    me_id: i64,
    command: &str,
    sub_command: Option<&str>,
    now: f64,
    insert_id: &str,
) -> ApiCall {
    let mut props = vec![
        ("command", Json::Str(command.to_string())),
        ("bot_id", Json::Int(me_id)),
    ];
    if let Some(sub) = sub_command {
        props.push(("sub_command", Json::Str(sub.to_string())));
    }
    mp.track(
        &sender_id.to_string(),
        &format!("Function {command}"),
        props,
        now,
        insert_id,
    )
}

// ---------------------------------------------------------------------
// Sponsored messages
// ---------------------------------------------------------------------

/// Premium users get no sponsored messages; Python skips entirely.
pub fn sponsored_tracking_allowed(allow_analytic: bool, is_premium: bool) -> bool {
    allow_analytic && !is_premium
}

/// `Sponsored Read` / `Sponsored Click` track payload.
pub fn sponsored_event(
    mp: &Mixpanel,
    me_id: i64,
    channel_id: i64,
    clicked: bool,
    now: f64,
    insert_id: &str,
) -> ApiCall {
    mp.track(
        &me_id.to_string(),
        if clicked {
            "Sponsored Click"
        } else {
            "Sponsored Read"
        },
        vec![
            ("channel_id", Json::Int(channel_id)),
            ("bot_id", Json::Int(me_id)),
        ],
        now,
        insert_id,
    )
}

/// Randomised bounds Python uses: sleep 1–5s between view/click,
/// repeat job every 1–5 hours. Validated here; the randomness and
/// scheduling are wiring.
pub fn valid_sponsored_sleep_secs(secs: u64) -> bool {
    (1..=5).contains(&secs)
}

pub fn valid_sponsored_interval_hours(hours: u64) -> bool {
    (1..=5).contains(&hours)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn track_payload_matches_python_shape() {
        let mp = Mixpanel::new("TOKEN");
        let call = command_event(
            &mp,
            42,
            42,
            "apt",
            Some("install"),
            1_700_000_000.5,
            "0123456789abcdef0123456789abcdef",
        );
        assert_eq!(call.url, "https://api.mixpanel.com/track");
        assert_eq!(call.verbose, 1);
        assert_eq!(call.ip, 0);
        let v: serde_json::Value = serde_json::from_str(&call.data).unwrap();
        assert_eq!(v["event"], "Function apt");
        assert_eq!(v["properties"]["token"], "TOKEN");
        assert_eq!(v["properties"]["distinct_id"], "42");
        assert_eq!(v["properties"]["mp_lib"], "python");
        assert_eq!(v["properties"]["$lib_version"], "4.10.0");
        assert_eq!(v["properties"]["command"], "apt");
        assert_eq!(v["properties"]["sub_command"], "install");
        assert_eq!(v["properties"]["bot_id"], 42);
        // Compact separators, no spaces.
        assert!(!call.data.contains(": "));
    }

    #[test]
    fn people_set_once_unless_forced() {
        let mut mp = Mixpanel::new("TOKEN");
        let props = people_properties("Midori", false, Some("midori"));
        let call = mp.people_set("42", props.clone(), false, 100.0).unwrap();
        assert_eq!(call.url, "https://api.mixpanel.com/engage");
        let v: serde_json::Value = serde_json::from_str(&call.data).unwrap();
        assert_eq!(v["$token"], "TOKEN");
        assert_eq!(v["$distinct_id"], "42");
        assert_eq!(v["$set"]["$first_name"], "Midori");
        assert_eq!(v["$set"]["username"], "midori");
        assert!(mp.people_set("42", props.clone(), false, 101.0).is_none());
        assert!(mp.people_set("42", props, true, 102.0).is_some());
        // No username -> key absent.
        let props = people_properties("Midori", true, None);
        assert_eq!(props.len(), 2);
    }

    #[test]
    fn sender_resolution() {
        assert_eq!(resolve_sender_id(Some(1), None, true, 99), 1);
        assert_eq!(resolve_sender_id(Some(1), Some(-100), true, 99), 99);
        assert_eq!(resolve_sender_id(Some(1), Some(-100), false, 99), -100);
        assert_eq!(resolve_sender_id(None, None, true, 99), 99);
    }

    #[test]
    fn insert_id_and_datetime() {
        let id = insert_id_from_seed([0u8; 16]);
        assert_eq!(id.len(), 32);
        assert_eq!(&id[12..13], "4"); // version nibble
        assert_eq!(format_datetime_utc(0), "1970-01-01T00:00:00");
        assert_eq!(format_datetime_utc(1_700_000_000), "2023-11-14T22:13:20");
        assert_eq!(format_datetime_utc(-1), "1969-12-31T23:59:59");
    }

    #[test]
    fn sponsored_logic() {
        assert!(sponsored_tracking_allowed(true, false));
        assert!(!sponsored_tracking_allowed(true, true));
        assert!(!sponsored_tracking_allowed(false, false));
        let mp = Mixpanel::new("T");
        let call = sponsored_event(&mp, 42, -100123, true, 1.0, "ab");
        let v: serde_json::Value = serde_json::from_str(&call.data).unwrap();
        assert_eq!(v["event"], "Sponsored Click");
        assert_eq!(v["properties"]["channel_id"], -100123);
        assert!(valid_sponsored_sleep_secs(3));
        assert!(!valid_sponsored_sleep_secs(6));
        assert!(valid_sponsored_interval_hours(5));
        assert!(!valid_sponsored_interval_hours(0));
    }
}
