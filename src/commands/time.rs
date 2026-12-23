use anyhow::{Context, Result};
use chrono::{DateTime, FixedOffset, Utc};
use chrono_tz::Tz;

use super::countries::COUNTRIES;
use crate::context::Ctx;
use crate::markdown::escape;
use crate::util::{env_nonempty, now_unix};

/// `-time [country, country code or UTC offset]`
pub async fn run(ctx: &Ctx) -> Result<()> {
    let configured = env_nonempty("MUSEMAID_REGION").unwrap_or_default();
    let area = if ctx.args.is_empty() { &configured } else { &ctx.args };
    let now = DateTime::from_timestamp(now_unix(), 0).context("clock out of range")?;
    let text = match local_time(area, now) {
        Some((name, time)) => format!("**{} time：**\n`{time}`", escape(&name)),
        None if ctx.args.is_empty() => "Something went wrong. Please check MUSEMAID_REGION.".into(),
        None => "Invalid argument.".into(),
    };
    ctx.edit(&text).await
}

fn local_time(area: &str, now: DateTime<Utc>) -> Option<(String, String)> {
    const FORMAT: &str = "%A %y/%m/%d %H:%M";
    if let Ok(hours) = area.parse::<i32>() {
        let hours = hours.clamp(-12, 14);
        let name = if hours == 0 { "UTC".into() } else { format!("UTC{hours:+}") };
        let offset = FixedOffset::east_opt(hours * 3600)?;
        return Some((name, now.with_timezone(&offset).format(FORMAT).to_string()));
    }
    let (name, zone) = if area.is_empty() {
        let zone = env_nonempty("TZ").filter(|tz| tz.parse::<Tz>().is_ok()).unwrap_or("Asia/Tokyo".into());
        (zone.clone(), zone)
    } else {
        let matches = |s: &str| s.to_lowercase() == area.to_lowercase();
        let (_, name, zone) = COUNTRIES.iter().find(|(code, name, _)| matches(code) || matches(name))?;
        (name.to_string(), zone.to_string())
    };
    let zone: Tz = zone.parse().ok()?;
    Some((name, now.with_timezone(&zone).format(FORMAT).to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn areas() {
        let now = DateTime::from_timestamp(0, 0).unwrap();
        let time = |area| local_time(area, now).map(|(name, time)| format!("{name} {time}"));
        assert_eq!(time("cn").unwrap(), "China Thursday 70/01/01 08:00");
        assert_eq!(time("south korea"), None);
        assert_eq!(time("Hong Kong").unwrap(), "Hong Kong Thursday 70/01/01 08:00");
        assert_eq!(time("-3").unwrap(), "UTC-3 Wednesday 69/12/31 21:00");
        assert_eq!(time("0").unwrap(), "UTC Thursday 70/01/01 00:00");
        assert_eq!(time("BV"), None);
    }

    #[test]
    fn every_zone_exists() {
        for (code, _, zone) in COUNTRIES {
            assert!(zone.is_empty() || zone.parse::<Tz>().is_ok(), "{code} {zone}");
        }
    }
}
