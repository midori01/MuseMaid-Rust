//! `autochangename` plugin pure logic: time-of-day name generation.
//! Port of plugins/autochangename.py. The Python plugin is not a
//! command: an APScheduler cron job (`second=0`, i.e. every minute on
//! the minute) rewrites the account's first name to
//! `ミドリ♪ {period}{hour12}:{minute} {emoji}` in JST (UTC+9), then
//! re-reads the profile and logs a traceback if the name did not
//! stick. Scheduling, `update_profile` and `get_me` are transport
//! concerns for a later phase; everything decidable offline lives
//! here: the emoji/period tables, UTC->JST conversion, template
//! rendering, next-run delay, and the verify/log strings.

/// APScheduler job id in Python (`id="autochangename"`).
pub const JOB_ID: &str = "autochangename";

/// Fixed offset the Python plugin converts to
/// (`timezone(timedelta(hours=9))`, no DST).
pub const UTC_OFFSET_HOURS: i64 = 9;

/// The exact first-name template hard-coded in Python:
/// `f"ミドリ♪ {period}{hour}:{minu} {emoji}"` where `hour` is
/// `strftime("%-I")` (12-hour, no zero pad) and `minu` is
/// `strftime("%M")` (zero-padded minute).
pub const DEFAULT_TEMPLATE: &str = "ミドリ♪ {period}{hour}:{minu} {emoji}";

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

/// First name for a JST hour/minute using [`DEFAULT_TEMPLATE`],
/// exactly as Python builds `_first_name`.
pub fn first_name_for(hour: u8, minute: u8) -> String {
    render_name(DEFAULT_TEMPLATE, hour, minute)
}

/// First name for a Unix timestamp (converted to JST first).
pub fn first_name_at(unix_seconds: i64) -> String {
    let t = jst_from_unix(unix_seconds);
    first_name_for(t.hour, t.minute)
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
    format!("更新失败! \n{traceback}")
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
