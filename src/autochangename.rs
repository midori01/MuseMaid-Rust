//! Shows the time in the account's name, e.g. `name 朝7:05 💄`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use chrono::{DateTime, FixedOffset, NaiveDateTime, Timelike};
use chrono_tz::Tz;
use grammers_client::tl;
use serde::{Deserialize, Serialize};
use tokio::time::sleep;

use crate::config::{persist_base_name, AutoChangeName};
use crate::context::App;
use crate::util::{now_unix, write_private};

const NAME_MAX_CHARS: usize = 64;

/// From each hour on: period of the day.
const PERIODS: [(u32, &str); 9] = [
    (0, "未明"),
    (3, "明け方"),
    (6, "朝"),
    (9, "昼前"),
    (11, "昼頃"),
    (13, "昼過ぎ"),
    (15, "夕方"),
    (18, "夜初め"),
    (21, "夜遅く"),
];

/// By hour.
const EMOJIS: [&str; 24] = [
    "🌙", "💤", "💤", "💤", "💤", "💤", "☀️", "💄", "🍳", "🪞", "🐟", "💅", "🍚", "🥱", "🧹", "🛍️", "🍰", "🥗", "🥘", "🍓",
    "🧸", "🛁", "🧴", "🌙",
];

type Name = (String, Option<String>);

/// What we last wrote, to notice manual renames.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
struct Memory {
    base: Option<String>,
    /// The time goes into the last name.
    use_last: bool,
    last_first: Option<String>,
    last_last: Option<String>,
}

pub async fn run(app: Arc<App>, config_path: Option<PathBuf>) {
    let mut path = app.state_path.clone().into_os_string();
    path.push(".autochangename.json");
    let mut job = Job { config: app.config.autochangename.clone(), config_path, path: path.into(), memory: Memory::default() };
    if let Ok(text) = std::fs::read(&job.path) {
        job.memory = serde_json::from_slice(&text).unwrap_or_default();
    }
    let mut failures = 0;
    loop {
        // One second into the next minute.
        let mut wait = 61 - now_unix().rem_euclid(60) as u64;
        match job.round(&app).await {
            Ok(()) => failures = 0,
            Err(e) => {
                eprintln!("musemaid: autochangename: {e:#}");
                let flood = match e.downcast_ref::<grammers_client::InvocationError>() {
                    Some(grammers_client::InvocationError::Rpc(e)) if e.code == 420 => e.value,
                    _ => None,
                };
                failures += 1;
                let backoff = (60 << failures.min(4)).min(900);
                wait = wait.max(flood.map_or(backoff, |seconds| u64::from(seconds) + 5));
            }
        }
        sleep(Duration::from_secs(wait)).await;
    }
}

struct Job {
    config: AutoChangeName,
    config_path: Option<PathBuf>,
    path: PathBuf,
    memory: Memory,
}

impl Job {
    async fn round(&mut self, app: &App) -> Result<()> {
        let me = app.client.get_me().await?;
        let current = normalize(me.first_name(), me.last_name());
        let (base, use_last, paused) = plan(&current, &self.memory, &self.config);
        ensure!(!base.is_empty(), "the profile has no base name; set [autochangename] base_name");
        if paused {
            eprintln!("musemaid: autochangename: renamed by hand, skipping a round; the base is now {base:?}");
            return self.remember(base, use_last, current);
        }
        let now = local_time(&self.config.timezone, now_unix()).context("unknown timezone")?;
        let time = render(&self.config.template, &base, now.hour(), now.minute());
        let name = compose(&base, use_last, &time);
        if name != current {
            let request = tl::functions::account::UpdateProfile {
                first_name: Some(name.0.clone()),
                // Empty clears it.
                last_name: Some(name.1.clone().unwrap_or_default()),
                about: None,
            };
            let tl::enums::User::User(user) = app.client.invoke(&request).await? else {
                anyhow::bail!("no profile in the response");
            };
            let actual = normalize(user.first_name.as_deref(), user.last_name.as_deref());
            ensure!(actual == name, "the name is {actual:?} instead of {name:?}");
        }
        self.remember(base, use_last, name)
    }

    fn remember(&mut self, base: String, use_last: bool, (first, last): Name) -> Result<()> {
        if self.config.base_name.as_deref().map(str::trim) != Some(&base) {
            if let Some(Err(e)) = self.config_path.as_ref().map(|path| persist_base_name(path, &base)) {
                eprintln!("musemaid: autochangename: cannot save base_name: {e:#}");
            }
            self.config.base_name = Some(base.clone());
        }
        self.memory = Memory { base: Some(base), use_last, last_first: Some(first), last_last: last };
        write_private(&self.path, &serde_json::to_vec(&self.memory)?)?;
        Ok(())
    }
}

fn normalize(first: Option<&str>, last: Option<&str>) -> Name {
    let last = last.map(str::trim).filter(|last| !last.is_empty());
    (first.unwrap_or_default().into(), last.map(str::to_string))
}

/// `(base name, time goes into the last name, pause this round)`.
fn plan(current: &Name, memory: &Memory, config: &AutoChangeName) -> (String, bool, bool) {
    let (first, last) = current;
    let renamed = memory.last_first.as_ref().is_some_and(|known| known != first || memory.last_last != *last);
    if renamed && config.pause_on_manual {
        let (base, use_last) = extract_base(first, last.as_deref());
        return (base, use_last, true);
    }
    if let Some(base) = &config.base_name {
        let use_last = if memory.last_first.is_some() { memory.use_last } else { last.is_some() };
        return (base.trim().into(), use_last, false);
    }
    match &memory.base {
        Some(base) if !renamed && !base.trim().is_empty() => (base.clone(), memory.use_last, false),
        _ => {
            let (base, use_last) = extract_base(first, last.as_deref());
            (base, use_last, false)
        }
    }
}

fn period(hour: u32) -> &'static str {
    PERIODS.iter().rev().find(|(start, _)| hour >= *start).map_or("", |(_, period)| period)
}

/// `zone` is an IANA name or an offset such as "+09:00".
fn local_time(zone: &str, unix: i64) -> Option<NaiveDateTime> {
    let now = DateTime::from_timestamp(unix, 0)?;
    if let Ok(offset) = zone.parse::<FixedOffset>() {
        return Some(now.with_timezone(&offset).naive_local());
    }
    Some(now.with_timezone(&zone.parse::<Tz>().ok()?).naive_local())
}

/// Expand `{period}`, `{emoji}`, `{hour}`, `{hour24}`, `{minute}` and
/// `{base}`; `{{` and `}}` are literal braces.
fn render(template: &str, base: &str, hour: u32, minute: u32) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out += &rest[..open].replace("}}", "}");
        rest = &rest[open..];
        if let Some(after) = rest.strip_prefix("{{") {
            out.push('{');
            rest = after;
            continue;
        }
        let Some(close) = rest.find('}') else {
            return out + rest;
        };
        match &rest[1..close] {
            "period" => out += period(hour),
            "emoji" => out += EMOJIS[hour as usize % 24],
            "hour" => out += &((hour + 11) % 12 + 1).to_string(),
            "hour24" => out += &format!("{hour:02}"),
            "minute" | "minu" => out += &format!("{minute:02}"),
            "base" => out += base,
            _ => out += &rest[..=close],
        }
        rest = &rest[close + 1..];
    }
    out + &rest.replace("}}", "}")
}

/// Cut a rendered `period hour:minute emoji` off the end; `None` without one.
fn strip_time(name: &str) -> Option<&str> {
    let name = name.trim_end();
    // Some clients drop the emoji's variation selector.
    let emoji = EMOJIS.into_iter().chain(["☀", "🛍"]).find_map(|emoji| name.strip_suffix(emoji));
    let (hours, minute) = emoji.unwrap_or(name).trim_end().rsplit_once(':')?;
    if minute.len() != 2 || !minute.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let before = hours.trim_end_matches(|c: char| c.is_ascii_digit());
    if !(1..=2).contains(&(hours.len() - before.len())) {
        return None;
    }
    let period = PERIODS.iter().find_map(|(_, period)| before.strip_suffix(period));
    // A bare 12:34 may well be part of the name.
    if emoji.is_none() && period.is_none() {
        return None;
    }
    let base = period.unwrap_or(before);
    (base.is_empty() || base.ends_with(char::is_whitespace)).then(|| base.trim_end())
}

fn extract_base(first: &str, last: Option<&str>) -> (String, bool) {
    let strip = |name: &str| strip_time(name).unwrap_or(name.trim_end()).to_string();
    let parts = [strip(first), last.map(strip).unwrap_or_default()];
    (parts.into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" "), last.is_some())
}

fn truncate(text: &str, max: usize) -> String {
    text.trim().chars().take(max).collect::<String>().trim_end().into()
}

fn compose(base: &str, use_last: bool, time: &str) -> Name {
    let time = truncate(time, NAME_MAX_CHARS);
    if use_last {
        return (truncate(base, NAME_MAX_CHARS), Some(time).filter(|time| !time.is_empty()));
    }
    let room = NAME_MAX_CHARS.saturating_sub(time.chars().count() + 1);
    let name = format!("{} {time}", truncate(base, room));
    (name.trim().into(), None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(base: Option<&str>) -> AutoChangeName {
        AutoChangeName { base_name: base.map(str::to_string), ..AutoChangeName::default() }
    }

    fn name(first: &str, last: Option<&str>) -> Name {
        (first.into(), last.map(str::to_string))
    }

    #[test]
    fn rendering() {
        let default = AutoChangeName::default().template;
        assert_eq!(render(&default, "", 7, 5), "朝7:05 💄");
        assert_eq!(render(&default, "", 0, 0), "未明12:00 🌙");
        assert_eq!(render(&default, "", 23, 59), "夜遅く11:59 🌙");
        assert_eq!(render("{{{hour24}}} {base} {x} {", "b", 13, 0), "{13} b {x} {");
    }

    #[test]
    fn time_zones() {
        let hour = |zone: &str| local_time(zone, 0).map(|time| time.hour());
        assert_eq!(hour(&AutoChangeName::default().timezone), Some(9));
        assert_eq!(["Asia/Tokyo", "-05:00", "UTC", "Etc/GMT-9"].map(hour), [Some(9), Some(19), Some(0), Some(9)]);
        assert_eq!(hour("Mars"), None);
    }

    #[test]
    fn every_rendered_time_is_recognized() {
        let template = AutoChangeName::default().template;
        for hour in 0..24 {
            let full = format!("a b {}", render(&template, "", hour, 9));
            assert_eq!(strip_time(&full), Some("a b"), "{full}");
            assert_eq!(strip_time(&full.replace('\u{fe0f}', "")), Some("a b"), "{full}");
        }
        for plain in ["name 12:34", "name", "x朝7:05", "name 朝123:05"] {
            assert_eq!(strip_time(plain), None, "{plain}");
        }
    }

    #[test]
    fn composing() {
        assert_eq!(compose("a", false, "t"), name("a t", None));
        assert_eq!(compose("a", true, "t"), name("a", Some("t")));
        let (long, _) = compose(&"x".repeat(80), false, "12345");
        assert_eq!((long.chars().count(), long.ends_with("x 12345")), (64, true));
    }

    #[test]
    fn planning() {
        let fresh = Memory::default();
        assert_eq!(plan(&name("a 朝7:05 💄", None), &fresh, &config(None)), ("a".into(), false, false));
        assert_eq!(plan(&name("a", Some("b")), &fresh, &config(None)), ("a b".into(), true, false));
        assert_eq!(plan(&name("a", Some("b")), &fresh, &config(Some("c"))), ("c".into(), true, false));

        let known = Memory { base: Some("a".into()), use_last: false, last_first: Some("a t".into()), last_last: None };
        assert_eq!(plan(&name("a t", None), &known, &config(None)), ("a".into(), false, false));
        assert_eq!(plan(&name("new", None), &known, &config(None)), ("new".into(), false, true));
        let keep_going = AutoChangeName { pause_on_manual: false, ..config(None) };
        assert_eq!(plan(&name("new", None), &known, &keep_going), ("new".into(), false, false));
    }
}
