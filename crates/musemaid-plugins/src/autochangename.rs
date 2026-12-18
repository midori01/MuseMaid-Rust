//! `autochangename` plugin pure logic: time-of-day name generation.
//! Port of plugins/autochangename.py, made configurable: base name,
//! timezone (fixed offset or IANA/DST) and suffix template come from
//! `[autochangename]` config. The time suffix is always last: with
//! no last_name it appends to first_name (`{base} {suffix}`); with
//! a last_name, first_name is the base and last_name is the suffix.
//! Scheduling, `update_profile` and `get_me` are transport concerns;
//! everything decidable offline lives here.

use musemaid_core::markdown::escape as md_escape;

/// APScheduler job id in Python (`id="autochangename"`).
pub const JOB_ID: &str = "autochangename";

/// Fixed offset the Python plugin converts to
/// (`timezone(timedelta(hours=9))`, no DST).
pub const UTC_OFFSET_HOURS: i64 = 9;

/// Default time-suffix template (config `template`). The base
/// name is prepended by [`compose`], never baked in here.
pub const DEFAULT_TEMPLATE: &str = "{period}{hour}:{minute} {emoji}";

/// Telegram first/last name length limit (characters).
pub const NAME_MAX_CHARS: usize = 64;

/// Error raised in Python when the re-read first name differs.
pub const VERIFY_FAILED_TEXT: &str = "修改 first_name 失败";

/// Status emoji by JST hour, ported branch-for-branch from
/// `get_status_emoji`. Hours outside 0..=23 fall into the Python
/// `else` arm (🌙), same as 23.
pub fn status_emoji(hour: u8) -> &'static str {
    match hour {
        1..=5 => "💤",
        6 => "☀️",
        7 => "💄",
        8 => "🍳",
        9 => "🪞",
        10 => "🐟",
        11 => "💅",
        12 => "🍚",
        13 => "🥱",
        14 => "🧹",
        15 => "🛍️",
        16 => "🍰",
        17 => "🥗",
        18 => "🥘",
        19 => "🍓",
        20 => "🧸",
        21 => "🛁",
        22 => "🧴",
        // 0, 23, and anything out of range: Python `else`.
        _ => "🌙",
    }
}

/// Japanese time-of-day period by JST hour, ported from
/// `get_time_period`. Hours outside 0..=23 fall into the Python
/// `else` arm (夜遅く), same as 21..=23.
pub fn time_period(hour: u8) -> &'static str {
    match hour {
        0..=2 => "未明",
        3..=5 => "明け方",
        6..=8 => "朝",
        9..=10 => "昼前",
        11..=12 => "昼頃",
        13..=14 => "昼過ぎ",
        15..=17 => "夕方",
        18..=20 => "夜初め",
        _ => "夜遅く",
    }
}

/// `strftime("%-I")`: 12-hour clock without zero padding
/// (0 -> 12, 12 -> 12, 13 -> 1, 23 -> 11).
pub fn hour12(hour: u8) -> u8 {
    match hour % 12 {
        0 => 12,
        h => h,
    }
}

/// Wall-clock time in JST derived from a Unix timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JstTime {
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

/// Convert Unix seconds (UTC) to JST wall time. Python does
/// `datetime.utcnow().replace(tzinfo=timezone.utc).astimezone(+09:00)`;
/// with a fixed offset and no DST this is pure arithmetic, so no
/// chrono/time dependency is needed. Negative timestamps use
/// Euclidean remainder, matching Python's floor-style date math.
pub fn jst_from_unix(unix_seconds: i64) -> JstTime {
    let secs_of_day = (unix_seconds + UTC_OFFSET_HOURS * 3600).rem_euclid(86_400);
    JstTime {
        hour: (secs_of_day / 3600) as u8,
        minute: (secs_of_day % 3600 / 60) as u8,
        second: (secs_of_day % 60) as u8,
    }
}

/// Render a name template for a JST hour/minute. Placeholders:
/// - `{period}` — [`time_period`] (e.g. `昼前`)
/// - `{emoji}` — [`status_emoji`] (e.g. `🪞`)
/// - `{hour}` — 12-hour, unpadded (Python `%-I`, e.g. `9`, `12`)
/// - `{hour24}` — 24-hour, zero-padded (Python `%H`, e.g. `09`)
/// - `{minu}` / `{minute}` — zero-padded minute (Python `%M`)
///
/// `{{` and `}}` render as literal braces. Unknown placeholders
/// (and a lone `}`) are left verbatim rather than erroring, so a
/// typo in a user template degrades visibly instead of breaking
/// the scheduled rename. `minute` is formatted as given; callers
/// pass a real minute (0..=59).
pub fn render_name(template: &str, hour: u8, minute: u8) -> String {
    render_name_with_base(template, "", hour, minute)
}

/// [`render_name`] plus `{base}` substitution.
pub fn render_name_with_base(template: &str, base: &str, hour: u8, minute: u8) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open].replace("}}", "}"));
        let after = &rest[open + 1..];
        if let Some(stripped) = after.strip_prefix('{') {
            out.push('{');
            rest = stripped;
            continue;
        }
        let Some(close) = after.find('}') else {
            // Unterminated placeholder: keep the remainder verbatim.
            out.push_str(&rest[open..]);
            return out;
        };
        let value = match &after[..close] {
            "period" => Some(time_period(hour).to_string()),
            "emoji" => Some(status_emoji(hour).to_string()),
            "hour" => Some(hour12(hour).to_string()),
            "hour24" => Some(format!("{hour:02}")),
            "minu" | "minute" => Some(format!("{minute:02}")),
            "base" => Some(base.to_string()),
            _ => None,
        };
        match value {
            Some(v) => out.push_str(&v),
            None => out.push_str(&rest[open..=open + 1 + close]),
        }
        rest = &after[close + 1..];
    }
    // No more '{'; still honour the '}}' escape in the tail.
    out.push_str(&rest.replace("}}", "}"));
    out
}

/// Legacy Python name (`ミドリ♪` + default suffix), kept for
/// parity tests; the job uses configured base/template instead.
pub fn first_name_for(hour: u8, minute: u8) -> String {
    format!("ミドリ♪ {}", render_name(DEFAULT_TEMPLATE, hour, minute))
}

/// First name for a Unix timestamp (converted to JST first).
pub fn first_name_at(unix_seconds: i64) -> String {
    let t = jst_from_unix(unix_seconds);
    first_name_for(t.hour, t.minute)
}

/// Parse a fixed UTC offset: `+09:00`, `-05:30`, `+0900`, `+09`,
/// `UTC`, `Etc/GMT-9` (POSIX sign inversion). `None` = not fixed
/// (try IANA).
pub fn parse_fixed_offset(tz: &str) -> Option<i64> {
    let tz = tz.trim();
    if tz == "UTC" || tz == "Etc/UTC" || tz == "Etc/GMT" {
        return Some(0);
    }
    if let Some(rest) = tz.strip_prefix("Etc/GMT") {
        let n: i64 = rest.parse().ok()?;
        return Some(-n * 3600);
    }
    let (sign, rest) = match tz.strip_prefix('+') {
        Some(r) => (1i64, r),
        None => (-1i64, tz.strip_prefix('-')?),
    };
    let (h, m) = if let Some((h, m)) = rest.split_once(':') {
        (h.parse::<i64>().ok()?, m.parse::<i64>().ok()?)
    } else if rest.len() == 4 && rest.chars().all(|c| c.is_ascii_digit()) {
        (rest[..2].parse().ok()?, rest[2..].parse().ok()?)
    } else {
        (rest.parse::<i64>().ok()?, 0)
    };
    if !(0..=14).contains(&h) || !(0..60).contains(&m) || (h == 14 && m != 0) {
        return None;
    }
    Some(sign * (h * 3600 + m * 60))
}

/// Wall-clock time for `tz` (fixed offset or IANA name, DST-aware
/// via chrono-tz) at a Unix timestamp.
pub fn wall_time(tz: &str, unix_seconds: i64) -> Result<JstTime, String> {
    if let Some(offset) = parse_fixed_offset(tz) {
        let secs = (unix_seconds + offset).rem_euclid(86_400);
        return Ok(JstTime {
            hour: (secs / 3600) as u8,
            minute: (secs % 3600 / 60) as u8,
            second: (secs % 60) as u8,
        });
    }
    let zone: chrono_tz::Tz = tz
        .trim()
        .parse()
        .map_err(|_| format!("unknown timezone {tz:?}"))?;
    let dt = chrono::DateTime::from_timestamp(unix_seconds, 0)
        .ok_or_else(|| format!("timestamp out of range: {unix_seconds}"))?
        .with_timezone(&zone);
    use chrono::Timelike;
    Ok(JstTime {
        hour: dt.hour() as u8,
        minute: dt.minute() as u8,
        second: dt.second() as u8,
    })
}

const PERIODS: [&str; 9] = [
    "未明", "明け方", "朝", "昼前", "昼頃", "昼過ぎ", "夕方", "夜初め", "夜遅く",
];
const EMOJIS: [&str; 20] = [
    "🌙", "💤", "☀️", "💄", "🍳", "🪞", "🐟", "💅", "🍚", "🥱", "🧹", "🛍️", "🍰",
    "🥗", "🥘", "🍓", "🧸", "🛁", "🧴", "☀",
];

/// Strip a trailing `[period]H:MM` time core. Returns the part
/// before it, or `None` if the tail is not a time core.
fn strip_time_core(s: &str, require_period: bool) -> Option<String> {
    let colon = s.rfind(':')?;
    let minute = &s[colon + 1..];
    if minute.len() != 2 || !minute.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let before = &s[..colon];
    let hour_start = before
        .char_indices()
        .rev()
        .take_while(|(_, c)| c.is_ascii_digit())
        .last()
        .map(|(i, _)| i)?;
    let hour = &before[hour_start..];
    if hour.is_empty() || hour.len() > 2 {
        return None;
    }
    let mut start = hour_start;
    let mut has_period = false;
    for p in PERIODS {
        if before[..hour_start].ends_with(p) {
            start = hour_start - p.len();
            has_period = true;
            break;
        }
    }
    if require_period && !has_period {
        return None;
    }
    if start > 0 && !s[..start].ends_with(char::is_whitespace) {
        return None;
    }
    Some(s[..start].trim_end().to_string())
}

/// Remove a rendered default time suffix (`{period}{hour}:{minute}
/// {emoji}`) from the end of a name. No match = name unchanged.
pub fn strip_time_suffix(name: &str) -> String {
    let t = name.trim_end();
    for emoji in EMOJIS {
        if let Some(core) = t.strip_suffix(emoji) {
            if let Some(stripped) = strip_time_core(core.trim_end(), false) {
                return stripped;
            }
        }
    }
    strip_time_core(t, true).unwrap_or_else(|| t.to_string())
}

/// True when the whole string is a rendered time suffix.
pub fn is_time_suffix(s: &str) -> bool {
    !s.trim().is_empty() && strip_time_suffix(s).is_empty()
}

/// Base name + layout extracted from a current profile name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extracted {
    pub base: String,
    /// True when the profile uses last_name (suffix goes there).
    pub use_last: bool,
}

/// Extract the base from current first/last names. A non-time
/// last_name is part of the user's name: it is preserved by
/// folding it into the base (suffix then takes last_name).
pub fn extract_base(first: &str, last: Option<&str>) -> Extracted {
    let first_base = strip_time_suffix(first);
    match last.map(str::trim).filter(|l| !l.is_empty()) {
        None => Extracted {
            base: first_base,
            use_last: false,
        },
        Some(l) if is_time_suffix(l) => Extracted {
            base: first_base,
            use_last: true,
        },
        Some(l) => Extracted {
            base: if first_base.is_empty() {
                strip_time_suffix(l)
            } else {
                format!("{first_base} {}", strip_time_suffix(l))
            },
            use_last: true,
        },
    }
}

fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect::<String>().trim_end().to_string()
}

/// Compose first/last names with the suffix always last,
/// truncating the base (never the suffix) to Telegram's limit.
pub fn compose(base: &str, use_last: bool, suffix: &str) -> (String, Option<String>) {
    let suffix = truncate_chars(suffix.trim(), NAME_MAX_CHARS);
    if use_last {
        (
            truncate_chars(base.trim(), NAME_MAX_CHARS),
            Some(suffix),
        )
    } else if suffix.is_empty() {
        (truncate_chars(base.trim(), NAME_MAX_CHARS), None)
    } else {
        let room = NAME_MAX_CHARS.saturating_sub(suffix.chars().count() + 1);
        let base = truncate_chars(base.trim(), room);
        if base.is_empty() {
            (suffix, None)
        } else {
            (format!("{base} {suffix}"), None)
        }
    }
}

/// Persisted job state: survives restarts so a manual rename made
/// while the daemon was down is still detected, not overwritten.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PersistedState {
    pub base: Option<String>,
    pub use_last: bool,
    pub last_first: Option<String>,
    pub last_last: Option<String>,
}

/// What one minute-round should do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoundPlan {
    /// Write the composed name for `base`/`use_last`.
    Rename { base: String, use_last: bool },
    /// Manual rename detected: do not write this round; adopt
    /// the extracted base/layout for the next round.
    PauseManual(Extracted),
}

/// Decide a round. `configured_base` wins when set (layout then
/// follows the current profile); otherwise the persisted/
/// extracted base is used. Manual = current differs from what
/// the job last wrote.
pub fn plan_round(
    current_first: &str,
    current_last: Option<&str>,
    state: &PersistedState,
    configured_base: Option<&str>,
    pause_on_manual: bool,
) -> RoundPlan {
    let manual = match &state.last_first {
        Some(last_first) => {
            current_first != last_first
                || current_last.map(str::to_string) != state.last_last
        }
        None => false,
    };
    if manual && pause_on_manual {
        return RoundPlan::PauseManual(extract_base(current_first, current_last));
    }
    if let Some(base) = configured_base.filter(|b| !b.trim().is_empty()) {
        // Layout: persisted if we have written before, else
        // follow whether the profile currently has a last_name.
        let use_last = if state.last_first.is_some() {
            state.use_last
        } else {
            current_last.map(str::trim).is_some_and(|l| !l.is_empty())
        };
        return RoundPlan::Rename {
            base: base.trim().to_string(),
            use_last,
        };
    }
    if manual {
        // pause_on_manual off: adopt the manual name as the new
        // base immediately and rename in the same round.
        let e = extract_base(current_first, current_last);
        return RoundPlan::Rename {
            base: e.base,
            use_last: e.use_last,
        };
    }
    match &state.base {
        Some(base) if !base.trim().is_empty() => RoundPlan::Rename {
            base: base.clone(),
            use_last: state.use_last,
        },
        _ => {
            let e = extract_base(current_first, current_last);
            RoundPlan::Rename {
                base: e.base,
                use_last: e.use_last,
            }
        }
    }
}

/// Seconds from a Telegram FloodWait error string, if present.
/// Covers the raw TL name (`FLOOD_WAIT_123`), Pyrogram-style text
/// (`FloodWait: 123`), and grammers' `RpcError` display
/// (`rpc error 420: FLOOD_WAIT (value: 123)`) — the last is what
/// the transport actually hands us for waits too long for the
/// sender-pool retry policy to sleep through, and it previously
/// matched no marker, so the long-flood backoff never engaged.
pub fn flood_wait_secs(error: &str) -> Option<u64> {
    let lower = error.to_ascii_lowercase();
    for marker in [
        "flood_premium_wait",
        "flood_wait",
        "floodwait",
        "flood wait",
    ] {
        if let Some(pos) = lower.find(marker) {
            let rest = &lower[pos + marker.len()..];
            let digits: String = rest
                .trim_start_matches(|c: char| !c.is_ascii_digit())
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if let Ok(n) = digits.parse::<u64>() {
                return Some(n);
            }
        }
    }
    None
}

/// Seconds until the next cron tick (`second=0` every minute).
/// Exactly on a minute boundary the job has just fired, so the
/// next run is a full minute away: returns 1..=60, never 0.
pub fn seconds_until_next_minute(unix_seconds: i64) -> u32 {
    60 - unix_seconds.rem_euclid(60) as u32
}

/// Python's post-update check: re-read the profile and raise
/// `Exception("修改 first_name 失败")` if the name differs.
pub fn verify_first_name(expected: &str, actual: &str) -> Result<(), &'static str> {
    if actual == expected {
        Ok(())
    } else {
        Err(VERIFY_FAILED_TEXT)
    }
}

/// Failure log line, byte-for-byte from Python:
/// `logs.info(f"更新失败! \n{trac}")` (note the trailing space
/// after `!`). `traceback` is the formatted exception text the
/// transport layer captured.
pub fn format_failure_log(traceback: &str) -> String {
    format!("更新失败! \n{}", md_escape(traceback))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emoji_table_all_hours() {
        let expected = [
            "🌙", "💤", "💤", "💤", "💤", "💤", "☀️", "💄", "🍳", "🪞", "🐟", "💅",
            "🍚", "🥱", "🧹", "🛍️", "🍰", "🥗", "🥘", "🍓", "🧸", "🛁", "🧴", "🌙",
        ];
        for (hour, want) in expected.iter().enumerate() {
            assert_eq!(status_emoji(hour as u8), *want, "hour {hour}");
        }
        // Out of range hits the Python else arm.
        assert_eq!(status_emoji(24), "🌙");
        assert_eq!(status_emoji(255), "🌙");
    }

    #[test]
    fn period_table_all_hours() {
        let expected = [
            "未明", "未明", "未明", "明け方", "明け方", "明け方", "朝", "朝", "朝",
            "昼前", "昼前", "昼頃", "昼頃", "昼過ぎ", "昼過ぎ", "夕方", "夕方", "夕方",
            "夜初め", "夜初め", "夜初め", "夜遅く", "夜遅く", "夜遅く",
        ];
        for (hour, want) in expected.iter().enumerate() {
            assert_eq!(time_period(hour as u8), *want, "hour {hour}");
        }
        assert_eq!(time_period(24), "夜遅く");
    }

    #[test]
    fn hour12_conversion() {
        assert_eq!(hour12(0), 12);
        assert_eq!(hour12(1), 1);
        assert_eq!(hour12(11), 11);
        assert_eq!(hour12(12), 12);
        assert_eq!(hour12(13), 1);
        assert_eq!(hour12(23), 11);
    }

    #[test]
    fn first_name_exact_strings() {
        // Each period/emoji boundary, minute zero-padding included.
        assert_eq!(first_name_for(0, 0), "ミドリ♪ 未明12:00 🌙");
        assert_eq!(first_name_for(1, 5), "ミドリ♪ 未明1:05 💤");
        assert_eq!(first_name_for(6, 30), "ミドリ♪ 朝6:30 ☀️");
        assert_eq!(first_name_for(9, 0), "ミドリ♪ 昼前9:00 🪞");
        assert_eq!(first_name_for(12, 15), "ミドリ♪ 昼頃12:15 🍚");
        assert_eq!(first_name_for(15, 45), "ミドリ♪ 夕方3:45 🛍️");
        assert_eq!(first_name_for(18, 3), "ミドリ♪ 夜初め6:03 🥘");
        assert_eq!(first_name_for(23, 59), "ミドリ♪ 夜遅く11:59 🌙");
    }

    #[test]
    fn jst_from_unix_conversion() {
        // Epoch: 1970-01-01 00:00 UTC = 09:00 JST.
        assert_eq!(
            jst_from_unix(0),
            JstTime { hour: 9, minute: 0, second: 0 }
        );
        assert_eq!(first_name_at(0), "ミドリ♪ 昼前9:00 🪞");
        // 15:00 UTC rolls over to 00:00 JST next day.
        assert_eq!(
            jst_from_unix(15 * 3600),
            JstTime { hour: 0, minute: 0, second: 0 }
        );
        // One second before epoch: 08:59:59 JST.
        assert_eq!(
            jst_from_unix(-1),
            JstTime { hour: 8, minute: 59, second: 59 }
        );
        // Arbitrary anchor, checked against the offset arithmetic.
        let ts = 1_767_000_000;
        let t = jst_from_unix(ts);
        assert_eq!(
            (t.hour as i64 * 3600 + t.minute as i64 * 60 + t.second as i64),
            (ts + 9 * 3600).rem_euclid(86_400)
        );
    }

    #[test]
    fn template_placeholders() {
        assert_eq!(
            render_name("{period} {hour24}:{minute} {emoji}", 9, 5),
            "昼前 09:05 🪞"
        );
        assert_eq!(render_name("{hour}:{minu}", 13, 7), "1:07");
        assert_eq!(render_name("no placeholders", 9, 5), "no placeholders");
        // Unknown / unterminated placeholders stay verbatim.
        assert_eq!(render_name("{name} {hour}", 9, 5), "{name} 9");
        assert_eq!(render_name("{hour", 9, 5), "{hour");
        // Brace escapes.
        assert_eq!(render_name("{{hour}}={hour}", 9, 5), "{hour}=9");
        assert_eq!(render_name("a}}b", 9, 5), "a}b");
        assert_eq!(render_name("a}}b{hour}", 9, 5), "a}b9");
    }

    #[test]
    fn next_minute_delay() {
        assert_eq!(seconds_until_next_minute(0), 60);
        assert_eq!(seconds_until_next_minute(1), 59);
        assert_eq!(seconds_until_next_minute(59), 1);
        assert_eq!(seconds_until_next_minute(60), 60);
        assert_eq!(seconds_until_next_minute(-1), 1);
    }

    #[test]
    fn timezone_fixed_and_iana() {
        assert_eq!(parse_fixed_offset("+09:00"), Some(9 * 3600));
        assert_eq!(parse_fixed_offset("-05:30"), Some(-(5 * 3600 + 1800)));
        assert_eq!(parse_fixed_offset("+0900"), Some(9 * 3600));
        assert_eq!(parse_fixed_offset("Etc/GMT-9"), Some(9 * 3600));
        assert_eq!(parse_fixed_offset("Asia/Tokyo"), None);
        // Epoch UTC = 09:00 in Tokyo, both spellings.
        assert_eq!(wall_time("+09:00", 0).unwrap().hour, 9);
        assert_eq!(wall_time("Asia/Tokyo", 0).unwrap().hour, 9);
        // DST: 2026-07-01 12:00 UTC = 08:00 EDT (UTC-4).
        let jul = 1_782_907_200; // 2026-07-01T12:00:00Z
        assert_eq!(wall_time("America/New_York", jul).unwrap().hour, 8);
        // Winter: 2026-01-15 12:00 UTC = 07:00 EST (UTC-5).
        let jan = 1_768_478_400; // 2026-01-15T12:00:00Z
        assert_eq!(wall_time("America/New_York", jan).unwrap().hour, 7);
        assert!(wall_time("Nowhere/Special", 0).is_err());
    }

    #[test]
    fn strip_and_extract() {
        assert_eq!(strip_time_suffix("ミドリ♪ 昼前9:00 🪞"), "ミドリ♪");
        assert_eq!(strip_time_suffix("Alice"), "Alice");
        assert_eq!(strip_time_suffix("Meeting 3:30"), "Meeting 3:30");
        assert!(is_time_suffix("昼前9:00 🪞"));
        assert!(!is_time_suffix("Smith"));
        // No last name.
        assert_eq!(
            extract_base("ミドリ♪ 昼前9:00 🪞", None),
            Extracted { base: "ミドリ♪".into(), use_last: false }
        );
        // Last name is the suffix.
        assert_eq!(
            extract_base("Alice", Some("昼前9:00 🪞")),
            Extracted { base: "Alice".into(), use_last: true }
        );
        // Non-time last name preserved into base.
        assert_eq!(
            extract_base("Alice", Some("Smith")),
            Extracted { base: "Alice Smith".into(), use_last: true }
        );
    }

    #[test]
    fn compose_layouts_and_truncation() {
        assert_eq!(
            compose("ミドリ♪", false, "昼前9:00 🪞"),
            ("ミドリ♪ 昼前9:00 🪞".into(), None)
        );
        assert_eq!(
            compose("Alice Smith", true, "昼前9:00 🪞"),
            ("Alice Smith".into(), Some("昼前9:00 🪞".into()))
        );
        let long = "あ".repeat(100);
        let (first, last) = compose(&long, false, "昼前9:00 🪞");
        assert!(first.chars().count() <= 64 && first.ends_with("昼前9:00 🪞"));
        assert_eq!(last, None);
        let (first, _) = compose(&long, true, "昼前9:00 🪞");
        assert_eq!(first.chars().count(), 64);
    }

    #[test]
    fn plan_manual_pause_and_adopt() {
        let state = PersistedState {
            base: Some("ミドリ♪".into()),
            use_last: false,
            last_first: Some("ミドリ♪ 昼前9:00 🪞".into()),
            last_last: None,
        };
        // Unchanged: rename with persisted base.
        assert_eq!(
            plan_round("ミドリ♪ 昼前9:00 🪞", None, &state, None, true),
            RoundPlan::Rename { base: "ミドリ♪".into(), use_last: false }
        );
        // Manual rename: pause + re-extract (with last name now).
        assert_eq!(
            plan_round("New Name", Some("Family"), &state, None, true),
            RoundPlan::PauseManual(Extracted {
                base: "New Name Family".into(),
                use_last: true
            })
        );
        // pause_on_manual off: adopt immediately.
        assert_eq!(
            plan_round("New Name", None, &state, None, false),
            RoundPlan::Rename { base: "New Name".into(), use_last: false }
        );
        // First run, no config base: extract from current name.
        assert_eq!(
            plan_round("Bob 昼前9:00 🪞", None, &PersistedState::default(), None, true),
            RoundPlan::Rename { base: "Bob".into(), use_last: false }
        );
        // Configured base wins; layout from current last_name.
        assert_eq!(
            plan_round("X", Some("Y"), &PersistedState::default(), Some("ミドリ♪"), true),
            RoundPlan::Rename { base: "ミドリ♪".into(), use_last: true }
        );
    }

    #[test]
    fn flood_wait_parsing() {
        assert_eq!(flood_wait_secs("FLOOD_WAIT_123"), Some(123));
        assert_eq!(flood_wait_secs("FloodWait: 45 seconds"), Some(45));
        // grammers RpcError display (what the transport returns).
        assert_eq!(
            flood_wait_secs("rpc error 420: FLOOD_WAIT (value: 3600)"),
            Some(3600)
        );
        assert_eq!(
            flood_wait_secs(
                "rpc error 420: FLOOD_PREMIUM_WAIT caused by \
                 account.UpdateProfile (value: 7200)"
            ),
            Some(7200)
        );
        assert_eq!(flood_wait_secs("some other error"), None);
        assert_eq!(
            flood_wait_secs("rpc error 420: PEER_FLOOD"),
            None
        );
    }

    #[test]
    fn verify_and_failure_log() {
        assert_eq!(verify_first_name("ミドリ♪ 朝6:30 ☀️", "ミドリ♪ 朝6:30 ☀️"), Ok(()));
        assert_eq!(
            verify_first_name("ミドリ♪ 朝6:30 ☀️", "ミドリ"),
            Err("修改 first_name 失败")
        );
        assert_eq!(
            format_failure_log("Traceback ..."),
            "更新失败! \nTraceback ..."
        );
    }
}
