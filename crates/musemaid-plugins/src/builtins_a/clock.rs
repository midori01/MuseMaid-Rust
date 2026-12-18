//! `-time [area]` — world clock. Port of `musemaid/modules/clock.py`.
//!
//! (There is no auto-rename/clock-name feature in the Python source;
//! the module is only this query command.)
//!
//! Python resolves the area through `pytz.country_names` /
//! `country_timezones` (first zone per country); that table is
//! embedded verbatim below ([`COUNTRIES`], 249 entries). Turning a
//! zone name + instant into a UTC offset needs the tz database
//! (DST rules) — no tz crate is in this crate's dependency set, so
//! that step is the [`TzOffset`] trait for the transport to supply
//! (e.g. chrono-tz). `Etc/GMT±n` fixed offsets (the numeric-argument
//! path) are implemented here, so `-time 8` works with no resolver.
//!
//! Config inputs mirror `Config.REGION` / `TIME_FORM` / `DATE_FORM`.

use super::{Action, Lang};
use musemaid_core::markdown::{escape as md_escape, escape_code as md_escape_code};
use std::fmt;

pub const COMMAND: &str = "time";
pub const DESCRIPTION_KEY: &str = "time_des";
pub const PARAMETERS_KEY: &str = "time_parameters";
pub const DEFAULT_TIME_FORM: &str = "%H:%M";
pub const DEFAULT_DATE_FORM: &str = "%A %y/%m/%d";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClockError {
    /// Python: `country_timezones[code]` KeyError for BV/HM (no zone
    /// in pytz) — uncaught, surfaces as the generic run-error edit.
    NoTimezoneForCountry(String),
    /// The supplied [`TzOffset`] resolver does not know this zone.
    UnknownTimezone(String),
}

impl fmt::Display for ClockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClockError::NoTimezoneForCountry(c) => {
                write!(f, "no timezone for country {c}")
            }
            ClockError::UnknownTimezone(z) => write!(f, "unknown timezone {z}"),
        }
    }
}
impl std::error::Error for ClockError {}

/// UTC offset lookup for an IANA zone name at an instant (DST-aware
/// in a real implementation).
pub trait TzOffset {
    fn offset_seconds(&self, tz_name: &str, unix_seconds: i64) -> Option<i32>;
}

/// Resolver covering only `Etc/GMT`, `Etc/GMT±n` and `UTC` — enough
/// for the numeric-offset path and for tests.
pub struct EtcGmtResolver;

impl TzOffset for EtcGmtResolver {
    fn offset_seconds(&self, tz_name: &str, _unix_seconds: i64) -> Option<i32> {
        etc_gmt_offset(tz_name)
    }
}

/// `Etc/GMT-8` is UTC+8 (POSIX sign inversion, as in pytz).
pub fn etc_gmt_offset(tz_name: &str) -> Option<i32> {
    if tz_name == "UTC" || tz_name == "Etc/GMT" || tz_name == "Etc/UTC" {
        return Some(0);
    }
    let rest = tz_name.strip_prefix("Etc/GMT")?;
    let n: i32 = rest.parse().ok()?;
    Some(-n * 3600)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClockConfig {
    /// `Config.REGION`, e.g. `"CN"` or `"China"`; may be empty.
    pub region: String,
    pub time_form: String,
    pub date_form: String,
}

impl Default for ClockConfig {
    fn default() -> Self {
        ClockConfig {
            region: String::new(),
            time_form: DEFAULT_TIME_FORM.into(),
            date_form: DEFAULT_DATE_FORM.into(),
        }
    }
}

/// What `-time` resolved to, before formatting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimeTarget {
    /// Named zone from the country table.
    Zone { display_name: String, tz_name: String },
    /// Numeric argument: `UTC±n`, clamped to ±12 like Python.
    UtcOffset { display_name: String, offset_hours: i32 },
    /// Empty REGION: Python `datetime.now(None)` = local time,
    /// displayed with the empty region name.
    Local { display_name: String },
}

/// Python `get_timezone(target)`: quirky name normalisations, then
/// match by country name, then by country code. Returns the first
/// zone for the country.
pub fn get_timezone(target: &str) -> Result<Option<&'static str>, ClockError> {
    let mut target = target.to_string();
    // Order and spelling exactly as Python (str.replace = all).
    if target.contains("(Uk)") {
        target = target.replace("Uk", "UK");
    }
    if target.contains("(Us)") {
        target = target.replace("Us", "US");
    }
    if target.contains(" Of ") {
        target = target.replace(" Of ", " of ");
    }
    if target.contains("(Western)") {
        target = target.replace("(Western)", "(western)");
    }
    if target.contains("Minor Outlying Islands") {
        target = target.replace("Minor Outlying Islands", "minor outlying islands");
    }
    if target.contains("Nl") {
        target = target.replace("Nl", "NL");
    }
    for (code, name, tz) in COUNTRIES {
        if target == *name {
            if tz.is_empty() {
                return Err(ClockError::NoTimezoneForCountry(code.to_string()));
            }
            return Ok(Some(tz));
        }
    }
    for (code, _name, tz) in COUNTRIES {
        if target == *code {
            if tz.is_empty() {
                return Err(ClockError::NoTimezoneForCountry(code.to_string()));
            }
            return Ok(Some(tz));
        }
    }
    Ok(None)
}

fn country_name(code_or_name: &str) -> String {
    // Python: country_names[country] except KeyError: country.
    for (code, name, _) in COUNTRIES {
        if code_or_name == *code {
            return name.to_string();
        }
    }
    code_or_name.to_string()
}

/// Python `str.title()` approximation: a letter following a
/// non-letter is upper-cased, other letters lower-cased. This is
/// why `-time CN` fails in Python (`"Cn"` matches nothing) while
/// `-time China` works — parity kept.
pub fn py_title(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_is_letter = false;
    for c in s.chars() {
        if c.is_alphabetic() {
            if prev_is_letter {
                out.extend(c.to_lowercase());
            } else {
                out.extend(c.to_uppercase());
            }
            prev_is_letter = true;
        } else {
            out.push(c);
            prev_is_letter = false;
        }
    }
    out
}

/// Python `int(s)`: surrounding whitespace, optional sign, digits
/// with single underscores between them.
pub fn py_int(s: &str) -> Option<i64> {
    let t = s.trim();
    let (sign, digits) = match t.strip_prefix('-') {
        Some(d) => (-1i64, d),
        None => (1, t.strip_prefix('+').unwrap_or(t)),
    };
    if digits.is_empty()
        || digits.starts_with('_')
        || digits.ends_with('_')
        || digits.contains("__")
        || !digits.chars().all(|c| c.is_ascii_digit() || c == '_')
    {
        return None;
    }
    digits.replace('_', "").parse::<i64>().ok().map(|n| sign * n)
}

/// Resolve the command argument exactly like Python, including its
/// quirks: only a *single* token is treated as the area (two or
/// more tokens fall back to `Config.REGION`, and if that fails the
/// first token is still tried as a numeric offset); no token uses
/// REGION and errors with `time_config` when REGION is invalid.
pub fn resolve_target(
    config: &ClockConfig,
    args: &[String],
) -> Result<Result<TimeTarget, ResolveError>, ClockError> {
    let country = if args.len() == 1 {
        py_title(&args[0])
    } else {
        config.region.clone()
    };
    if country.is_empty() {
        // get_timezone("") is None in Python; now(None) = local.
        return Ok(Ok(TimeTarget::Local {
            display_name: config.region.clone(),
        }));
    }
    match get_timezone(&country)? {
        Some(tz) => Ok(Ok(TimeTarget::Zone {
            display_name: country_name(&country),
            tz_name: tz.to_string(),
        })),
        None => {
            if args.is_empty() {
                return Ok(Err(ResolveError::ConfigError));
            }
            match py_int(&args[0]) {
                Some(n) => {
                    // Python clamps via Etc/GMT∓12 beyond ±12.
                    let offset_hours = n.clamp(-12, 12) as i32;
                    let display_name = if offset_hours == 0 {
                        "UTC".to_string()
                    } else {
                        format!("UTC{offset_hours:+}")
                    };
                    Ok(Ok(TimeTarget::UtcOffset {
                        display_name,
                        offset_hours,
                    }))
                }
                None => Ok(Err(ResolveError::ArgError)),
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveError {
    /// `lang("time_config")` — no argument and REGION invalid.
    ConfigError,
    /// `lang("arg_error")` — argument is neither area nor number.
    ArgError,
}

/// Handle `-time [area]` at instant `now_unix` (seconds).
/// `local_offset_seconds` is used only for the empty-REGION local
/// branch. Output is Python's exact format, fullwidth colon and
/// all: `**{name} {time_time}：**\n`{date} {time}``.
pub fn handle(
    config: &ClockConfig,
    lang: Lang,
    resolver: &dyn TzOffset,
    now_unix: i64,
    local_offset_seconds: i32,
    args: &[String],
) -> Result<Vec<Action>, ClockError> {
    let (time_form, date_form) = validated_forms(config);
    let target = match resolve_target(config, args)? {
        Ok(t) => t,
        Err(ResolveError::ConfigError) => {
            return Ok(vec![Action::Edit(lang.get("time_config").into())]);
        }
        Err(ResolveError::ArgError) => {
            return Ok(vec![Action::Edit(lang.get("arg_error").into())]);
        }
    };
    let (display_name, offset) = match &target {
        TimeTarget::Zone {
            display_name,
            tz_name,
        } => {
            let offset = etc_gmt_offset(tz_name)
                .or_else(|| resolver.offset_seconds(tz_name, now_unix))
                .ok_or_else(|| ClockError::UnknownTimezone(tz_name.clone()))?;
            (display_name.clone(), offset)
        }
        TimeTarget::UtcOffset {
            display_name,
            offset_hours,
        } => (display_name.clone(), offset_hours * 3600),
        TimeTarget::Local { display_name } => (display_name.clone(), local_offset_seconds),
    };
    let local = now_unix + offset as i64;
    Ok(vec![Action::Edit(format!(
        "**{} {}：**\n`{} {}`",
        md_escape(&display_name),
        lang.get("time_time"),
        md_escape_code(&strftime(&date_form, local)),
        md_escape_code(&strftime(&time_form, local)),
    ))])
}

/// Python validates both forms by formatting `now` and falls back
/// to the defaults on `ValueError`/`KeyError`. We validate the
/// directive set we support; an unsupported directive (e.g. `%U`)
/// therefore also falls back — a known, documented divergence.
pub fn validated_forms(config: &ClockConfig) -> (String, String) {
    if valid_form(&config.time_form) && valid_form(&config.date_form) {
        (config.time_form.clone(), config.date_form.clone())
    } else {
        (DEFAULT_TIME_FORM.into(), DEFAULT_DATE_FORM.into())
    }
}

const SUPPORTED: &str = "YymdHMSAaBbhpIjFeTk lPDRrcxX%";

fn valid_form(form: &str) -> bool {
    let mut chars = form.chars();
    while let Some(c) = chars.next() {
        if c == '%' {
            match chars.next() {
                Some(d) if SUPPORTED.contains(d) => {}
                _ => return false,
            }
        }
    }
    true
}

/// Minimal `strftime` over a Unix timestamp already shifted into
/// the target zone. English day/month names (Python's C locale).
/// Unknown directives pass through literally, like glibc.
pub fn strftime(form: &str, local_unix: i64) -> String {
    let days = local_unix.div_euclid(86_400);
    let secs = local_unix.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let (hour, minute, second) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    // 1970-01-01 was a Thursday; weekday 0 = Sunday.
    let weekday = (days + 4).rem_euclid(7) as usize;
    let yday = days - days_from_civil(year, 1, 1) + 1;
    let hour12 = match hour % 12 {
        0 => 12,
        h => h,
    };
    let mut out = String::new();
    let mut chars = form.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match chars.next() {
            None => out.push('%'),
            Some('%') => out.push('%'),
            Some('Y') => out += &format!("{year:04}"),
            Some('y') => out += &format!("{:02}", year.rem_euclid(100)),
            Some('m') => out += &format!("{month:02}"),
            Some('d') => out += &format!("{day:02}"),
            Some('e') => out += &format!("{day:2}"),
            Some('H') => out += &format!("{hour:02}"),
            Some('k') => out += &format!("{hour:2}"),
            Some('I') => out += &format!("{hour12:02}"),
            Some('l') => out += &format!("{hour12:2}"),
            Some('M') => out += &format!("{minute:02}"),
            Some('S') => out += &format!("{second:02}"),
            Some('p') => out.push_str(if hour < 12 { "AM" } else { "PM" }),
            Some('P') => out.push_str(if hour < 12 { "am" } else { "pm" }),
            Some('A') => out.push_str(WEEKDAYS[weekday]),
            Some('a') => out.push_str(&WEEKDAYS[weekday][..3]),
            Some('B') => out.push_str(MONTHS[(month - 1) as usize]),
            Some('b') | Some('h') => out.push_str(&MONTHS[(month - 1) as usize][..3]),
            Some('j') => out += &format!("{yday:03}"),
            Some('F') => out += &strftime("%Y-%m-%d", local_unix),
            Some('T') => out += &strftime("%H:%M:%S", local_unix),
            Some('D') => out += &strftime("%m/%d/%y", local_unix),
            Some('R') => out += &strftime("%H:%M", local_unix),
            Some('r') => out += &strftime("%I:%M:%S %p", local_unix),
            Some('c') => out += &strftime("%a %b %e %H:%M:%S %Y", local_unix),
            Some('x') => out += &strftime("%m/%d/%y", local_unix),
            Some('X') => out += &strftime("%H:%M:%S", local_unix),
            Some(' ') => out.push(' '),
            Some(other) => {
                out.push('%');
                out.push(other);
            }
        }
    }
    out
}

const WEEKDAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// Howard Hinnant's civil-from-days algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `(code, country_name, first_timezone)` from pytz
/// `country_names` / `country_timezones`, verbatim. Empty zone =
/// pytz has none (BV, HM); Python crashes on those.
pub static COUNTRIES: &[(&str, &str, &str)] = &[
    ("AD", "Andorra", "Europe/Andorra"),
    ("AE", "United Arab Emirates", "Asia/Dubai"),
    ("AF", "Afghanistan", "Asia/Kabul"),
    ("AG", "Antigua & Barbuda", "America/Antigua"),
    ("AI", "Anguilla", "America/Anguilla"),
    ("AL", "Albania", "Europe/Tirane"),
    ("AM", "Armenia", "Asia/Yerevan"),
    ("AO", "Angola", "Africa/Luanda"),
    ("AQ", "Antarctica", "Antarctica/McMurdo"),
    ("AR", "Argentina", "America/Argentina/Buenos_Aires"),
    ("AS", "Samoa (American)", "Pacific/Pago_Pago"),
    ("AT", "Austria", "Europe/Vienna"),
    ("AU", "Australia", "Australia/Lord_Howe"),
    ("AW", "Aruba", "America/Aruba"),
    ("AX", "Åland Islands", "Europe/Mariehamn"),
    ("AZ", "Azerbaijan", "Asia/Baku"),
    ("BA", "Bosnia & Herzegovina", "Europe/Sarajevo"),
    ("BB", "Barbados", "America/Barbados"),
    ("BD", "Bangladesh", "Asia/Dhaka"),
    ("BE", "Belgium", "Europe/Brussels"),
    ("BF", "Burkina Faso", "Africa/Ouagadougou"),
    ("BG", "Bulgaria", "Europe/Sofia"),
    ("BH", "Bahrain", "Asia/Bahrain"),
    ("BI", "Burundi", "Africa/Bujumbura"),
    ("BJ", "Benin", "Africa/Porto-Novo"),
    ("BL", "St Barthelemy", "America/St_Barthelemy"),
    ("BM", "Bermuda", "Atlantic/Bermuda"),
    ("BN", "Brunei", "Asia/Brunei"),
    ("BO", "Bolivia", "America/La_Paz"),
    ("BQ", "Caribbean NL", "America/Kralendijk"),
    ("BR", "Brazil", "America/Noronha"),
    ("BS", "Bahamas", "America/Nassau"),
    ("BT", "Bhutan", "Asia/Thimphu"),
    ("BV", "Bouvet Island", ""),
    ("BW", "Botswana", "Africa/Gaborone"),
    ("BY", "Belarus", "Europe/Minsk"),
    ("BZ", "Belize", "America/Belize"),
    ("CA", "Canada", "America/St_Johns"),
    ("CC", "Cocos (Keeling) Islands", "Indian/Cocos"),
    ("CD", "Congo (Dem. Rep.)", "Africa/Kinshasa"),
    ("CF", "Central African Rep.", "Africa/Bangui"),
    ("CG", "Congo (Rep.)", "Africa/Brazzaville"),
    ("CH", "Switzerland", "Europe/Zurich"),
    ("CI", "Côte d’Ivoire", "Africa/Abidjan"),
    ("CK", "Cook Islands", "Pacific/Rarotonga"),
    ("CL", "Chile", "America/Santiago"),
    ("CM", "Cameroon", "Africa/Douala"),
    ("CN", "China", "Asia/Shanghai"),
    ("CO", "Colombia", "America/Bogota"),
    ("CR", "Costa Rica", "America/Costa_Rica"),
    ("CU", "Cuba", "America/Havana"),
    ("CV", "Cape Verde", "Atlantic/Cape_Verde"),
    ("CW", "Curaçao", "America/Curacao"),
    ("CX", "Christmas Island", "Indian/Christmas"),
    ("CY", "Cyprus", "Asia/Nicosia"),
    ("CZ", "Czech Republic", "Europe/Prague"),
    ("DE", "Germany", "Europe/Berlin"),
    ("DJ", "Djibouti", "Africa/Djibouti"),
    ("DK", "Denmark", "Europe/Copenhagen"),
    ("DM", "Dominica", "America/Dominica"),
    ("DO", "Dominican Republic", "America/Santo_Domingo"),
    ("DZ", "Algeria", "Africa/Algiers"),
    ("EC", "Ecuador", "America/Guayaquil"),
    ("EE", "Estonia", "Europe/Tallinn"),
    ("EG", "Egypt", "Africa/Cairo"),
    ("EH", "Western Sahara", "Africa/El_Aaiun"),
    ("ER", "Eritrea", "Africa/Asmara"),
    ("ES", "Spain", "Europe/Madrid"),
    ("ET", "Ethiopia", "Africa/Addis_Ababa"),
    ("FI", "Finland", "Europe/Helsinki"),
    ("FJ", "Fiji", "Pacific/Fiji"),
    ("FK", "Falkland Islands", "Atlantic/Stanley"),
    ("FM", "Micronesia", "Pacific/Chuuk"),
    ("FO", "Faroe Islands", "Atlantic/Faroe"),
    ("FR", "France", "Europe/Paris"),
    ("GA", "Gabon", "Africa/Libreville"),
    ("GB", "Britain (UK)", "Europe/London"),
    ("GD", "Grenada", "America/Grenada"),
    ("GE", "Georgia", "Asia/Tbilisi"),
    ("GF", "French Guiana", "America/Cayenne"),
    ("GG", "Guernsey", "Europe/Guernsey"),
    ("GH", "Ghana", "Africa/Accra"),
    ("GI", "Gibraltar", "Europe/Gibraltar"),
    ("GL", "Greenland", "America/Nuuk"),
    ("GM", "Gambia", "Africa/Banjul"),
    ("GN", "Guinea", "Africa/Conakry"),
    ("GP", "Guadeloupe", "America/Guadeloupe"),
    ("GQ", "Equatorial Guinea", "Africa/Malabo"),
    ("GR", "Greece", "Europe/Athens"),
    ("GS", "South Georgia & the South Sandwich Islands", "Atlantic/South_Georgia"),
    ("GT", "Guatemala", "America/Guatemala"),
    ("GU", "Guam", "Pacific/Guam"),
    ("GW", "Guinea-Bissau", "Africa/Bissau"),
    ("GY", "Guyana", "America/Guyana"),
    ("HK", "Hong Kong", "Asia/Hong_Kong"),
    ("HM", "Heard Island & McDonald Islands", ""),
    ("HN", "Honduras", "America/Tegucigalpa"),
    ("HR", "Croatia", "Europe/Zagreb"),
    ("HT", "Haiti", "America/Port-au-Prince"),
    ("HU", "Hungary", "Europe/Budapest"),
    ("ID", "Indonesia", "Asia/Jakarta"),
    ("IE", "Ireland", "Europe/Dublin"),
    ("IL", "Israel", "Asia/Jerusalem"),
    ("IM", "Isle of Man", "Europe/Isle_of_Man"),
    ("IN", "India", "Asia/Kolkata"),
    ("IO", "British Indian Ocean Territory", "Indian/Chagos"),
    ("IQ", "Iraq", "Asia/Baghdad"),
    ("IR", "Iran", "Asia/Tehran"),
    ("IS", "Iceland", "Atlantic/Reykjavik"),
    ("IT", "Italy", "Europe/Rome"),
    ("JE", "Jersey", "Europe/Jersey"),
    ("JM", "Jamaica", "America/Jamaica"),
    ("JO", "Jordan", "Asia/Amman"),
    ("JP", "Japan", "Asia/Tokyo"),
    ("KE", "Kenya", "Africa/Nairobi"),
    ("KG", "Kyrgyzstan", "Asia/Bishkek"),
    ("KH", "Cambodia", "Asia/Phnom_Penh"),
    ("KI", "Kiribati", "Pacific/Tarawa"),
    ("KM", "Comoros", "Indian/Comoro"),
    ("KN", "St Kitts & Nevis", "America/St_Kitts"),
    ("KP", "Korea (North)", "Asia/Pyongyang"),
    ("KR", "Korea (South)", "Asia/Seoul"),
    ("KW", "Kuwait", "Asia/Kuwait"),
    ("KY", "Cayman Islands", "America/Cayman"),
    ("KZ", "Kazakhstan", "Asia/Almaty"),
    ("LA", "Laos", "Asia/Vientiane"),
    ("LB", "Lebanon", "Asia/Beirut"),
    ("LC", "St Lucia", "America/St_Lucia"),
    ("LI", "Liechtenstein", "Europe/Vaduz"),
    ("LK", "Sri Lanka", "Asia/Colombo"),
    ("LR", "Liberia", "Africa/Monrovia"),
    ("LS", "Lesotho", "Africa/Maseru"),
    ("LT", "Lithuania", "Europe/Vilnius"),
    ("LU", "Luxembourg", "Europe/Luxembourg"),
    ("LV", "Latvia", "Europe/Riga"),
    ("LY", "Libya", "Africa/Tripoli"),
    ("MA", "Morocco", "Africa/Casablanca"),
    ("MC", "Monaco", "Europe/Monaco"),
    ("MD", "Moldova", "Europe/Chisinau"),
    ("ME", "Montenegro", "Europe/Podgorica"),
    ("MF", "St Martin (French)", "America/Marigot"),
    ("MG", "Madagascar", "Indian/Antananarivo"),
    ("MH", "Marshall Islands", "Pacific/Majuro"),
    ("MK", "North Macedonia", "Europe/Skopje"),
    ("ML", "Mali", "Africa/Bamako"),
    ("MM", "Myanmar (Burma)", "Asia/Yangon"),
    ("MN", "Mongolia", "Asia/Ulaanbaatar"),
    ("MO", "Macau", "Asia/Macau"),
    ("MP", "Northern Mariana Islands", "Pacific/Saipan"),
    ("MQ", "Martinique", "America/Martinique"),
    ("MR", "Mauritania", "Africa/Nouakchott"),
    ("MS", "Montserrat", "America/Montserrat"),
    ("MT", "Malta", "Europe/Malta"),
    ("MU", "Mauritius", "Indian/Mauritius"),
    ("MV", "Maldives", "Indian/Maldives"),
    ("MW", "Malawi", "Africa/Blantyre"),
    ("MX", "Mexico", "America/Mexico_City"),
    ("MY", "Malaysia", "Asia/Kuala_Lumpur"),
    ("MZ", "Mozambique", "Africa/Maputo"),
    ("NA", "Namibia", "Africa/Windhoek"),
    ("NC", "New Caledonia", "Pacific/Noumea"),
    ("NE", "Niger", "Africa/Niamey"),
    ("NF", "Norfolk Island", "Pacific/Norfolk"),
    ("NG", "Nigeria", "Africa/Lagos"),
    ("NI", "Nicaragua", "America/Managua"),
    ("NL", "Netherlands", "Europe/Amsterdam"),
    ("NO", "Norway", "Europe/Oslo"),
    ("NP", "Nepal", "Asia/Kathmandu"),
    ("NR", "Nauru", "Pacific/Nauru"),
    ("NU", "Niue", "Pacific/Niue"),
    ("NZ", "New Zealand", "Pacific/Auckland"),
    ("OM", "Oman", "Asia/Muscat"),
    ("PA", "Panama", "America/Panama"),
    ("PE", "Peru", "America/Lima"),
    ("PF", "French Polynesia", "Pacific/Tahiti"),
    ("PG", "Papua New Guinea", "Pacific/Port_Moresby"),
    ("PH", "Philippines", "Asia/Manila"),
    ("PK", "Pakistan", "Asia/Karachi"),
    ("PL", "Poland", "Europe/Warsaw"),
    ("PM", "St Pierre & Miquelon", "America/Miquelon"),
    ("PN", "Pitcairn", "Pacific/Pitcairn"),
    ("PR", "Puerto Rico", "America/Puerto_Rico"),
    ("PS", "Palestine", "Asia/Gaza"),
    ("PT", "Portugal", "Europe/Lisbon"),
    ("PW", "Palau", "Pacific/Palau"),
    ("PY", "Paraguay", "America/Asuncion"),
    ("QA", "Qatar", "Asia/Qatar"),
    ("RE", "Réunion", "Indian/Reunion"),
    ("RO", "Romania", "Europe/Bucharest"),
    ("RS", "Serbia", "Europe/Belgrade"),
    ("RU", "Russia", "Europe/Kaliningrad"),
    ("RW", "Rwanda", "Africa/Kigali"),
    ("SA", "Saudi Arabia", "Asia/Riyadh"),
    ("SB", "Solomon Islands", "Pacific/Guadalcanal"),
    ("SC", "Seychelles", "Indian/Mahe"),
    ("SD", "Sudan", "Africa/Khartoum"),
    ("SE", "Sweden", "Europe/Stockholm"),
    ("SG", "Singapore", "Asia/Singapore"),
    ("SH", "St Helena", "Atlantic/St_Helena"),
    ("SI", "Slovenia", "Europe/Ljubljana"),
    ("SJ", "Svalbard & Jan Mayen", "Arctic/Longyearbyen"),
    ("SK", "Slovakia", "Europe/Bratislava"),
    ("SL", "Sierra Leone", "Africa/Freetown"),
    ("SM", "San Marino", "Europe/San_Marino"),
    ("SN", "Senegal", "Africa/Dakar"),
    ("SO", "Somalia", "Africa/Mogadishu"),
    ("SR", "Suriname", "America/Paramaribo"),
    ("SS", "South Sudan", "Africa/Juba"),
    ("ST", "Sao Tome & Principe", "Africa/Sao_Tome"),
    ("SV", "El Salvador", "America/El_Salvador"),
    ("SX", "St Maarten (Dutch)", "America/Lower_Princes"),
    ("SY", "Syria", "Asia/Damascus"),
    ("SZ", "Eswatini (Swaziland)", "Africa/Mbabane"),
    ("TC", "Turks & Caicos Is", "America/Grand_Turk"),
    ("TD", "Chad", "Africa/Ndjamena"),
    ("TF", "French S. Terr.", "Indian/Kerguelen"),
    ("TG", "Togo", "Africa/Lome"),
    ("TH", "Thailand", "Asia/Bangkok"),
    ("TJ", "Tajikistan", "Asia/Dushanbe"),
    ("TK", "Tokelau", "Pacific/Fakaofo"),
    ("TL", "East Timor", "Asia/Dili"),
    ("TM", "Turkmenistan", "Asia/Ashgabat"),
    ("TN", "Tunisia", "Africa/Tunis"),
    ("TO", "Tonga", "Pacific/Tongatapu"),
    ("TR", "Turkey", "Europe/Istanbul"),
    ("TT", "Trinidad & Tobago", "America/Port_of_Spain"),
    ("TV", "Tuvalu", "Pacific/Funafuti"),
    ("TW", "Taiwan", "Asia/Taipei"),
    ("TZ", "Tanzania", "Africa/Dar_es_Salaam"),
    ("UA", "Ukraine", "Europe/Simferopol"),
    ("UG", "Uganda", "Africa/Kampala"),
    ("UM", "US minor outlying islands", "Pacific/Midway"),
    ("US", "United States", "America/New_York"),
    ("UY", "Uruguay", "America/Montevideo"),
    ("UZ", "Uzbekistan", "Asia/Samarkand"),
    ("VA", "Vatican City", "Europe/Vatican"),
    ("VC", "St Vincent", "America/St_Vincent"),
    ("VE", "Venezuela", "America/Caracas"),
    ("VG", "Virgin Islands (UK)", "America/Tortola"),
    ("VI", "Virgin Islands (US)", "America/St_Thomas"),
    ("VN", "Vietnam", "Asia/Ho_Chi_Minh"),
    ("VU", "Vanuatu", "Pacific/Efate"),
    ("WF", "Wallis & Futuna", "Pacific/Wallis"),
    ("WS", "Samoa (western)", "Pacific/Apia"),
    ("YE", "Yemen", "Asia/Aden"),
    ("YT", "Mayotte", "Indian/Mayotte"),
    ("ZA", "South Africa", "Africa/Johannesburg"),
    ("ZM", "Zambia", "Africa/Lusaka"),
    ("ZW", "Zimbabwe", "Africa/Harare"),
];

#[cfg(test)]
mod tests {
    use super::*;

    // 2026-12-17 16:03:55 JST = 07:03:55 UTC (a Thursday).
    fn now() -> i64 {
        // 2026-12-17T07:03:55Z
        days_from_civil(2026, 12, 17) * 86_400 + 7 * 3600 + 3 * 60 + 55
    }

    struct FixedResolver;
    impl TzOffset for FixedResolver {
        fn offset_seconds(&self, tz_name: &str, _unix: i64) -> Option<i32> {
            match tz_name {
                "Asia/Shanghai" => Some(8 * 3600),
                "Asia/Tokyo" => Some(9 * 3600),
                _ => None,
            }
        }
    }

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }
    fn cfg(region: &str) -> ClockConfig {
        ClockConfig {
            region: region.into(),
            ..Default::default()
        }
    }

    #[test]
    fn numeric_offsets_and_clamping() {
        let lang = Lang::zh_cn();
        for (arg, expect) in [
            ("8", "**UTC+8 时间：**\n`Thursday 26/12/17 15:03`"),
            ("0", "**UTC 时间：**\n`Thursday 26/12/17 07:03`"),
            ("-5", "**UTC-5 时间：**\n`Thursday 26/12/17 02:03`"),
            ("13", "**UTC+12 时间：**\n`Thursday 26/12/17 19:03`"),
            ("-99", "**UTC-12 时间：**\n`Wednesday 26/12/16 19:03`"),
            ("+8", "**UTC+8 时间：**\n`Thursday 26/12/17 15:03`"),
        ] {
            let out = handle(
                &cfg(""),
                lang,
                &EtcGmtResolver,
                now(),
                0,
                &args(&[arg]),
            )
            .unwrap();
            assert_eq!(out, vec![Action::Edit(expect.into())], "arg {arg}");
        }
    }

    #[test]
    fn country_by_name_and_region_by_code() {
        let lang = Lang::zh_cn();
        // Single-token country name, title-cased.
        let out = handle(
            &cfg(""),
            lang,
            &FixedResolver,
            now(),
            0,
            &args(&["china"]),
        )
        .unwrap();
        assert_eq!(
            out,
            vec![Action::Edit(
                "**China 时间：**\n`Thursday 26/12/17 15:03`".into()
            )]
        );
        // REGION as a code: display name from country_names.
        let out = handle(&cfg("JP"), lang, &FixedResolver, now(), 0, &args(&[])).unwrap();
        assert_eq!(
            out,
            vec![Action::Edit(
                "**Japan 时间：**\n`Thursday 26/12/17 16:03`".into()
            )]
        );
        // "-time CN" title-cases to "Cn", matches nothing, and is
        // not a number -> arg_error (Python parity).
        let out = handle(&cfg(""), lang, &FixedResolver, now(), 0, &args(&["CN"])).unwrap();
        assert_eq!(
            out,
            vec![Action::Edit("您好像输入了一个无效的参数。".into())]
        );
    }

    #[test]
    fn region_fallbacks_and_quirks() {
        let lang = Lang::zh_cn();
        // No arg + invalid REGION -> time_config.
        let out = handle(&cfg("Nowhere"), lang, &FixedResolver, now(), 0, &args(&[])).unwrap();
        assert_eq!(
            out,
            vec![Action::Edit("出错了呜呜呜 ~ 配置文件填写错误".into())]
        );
        // Empty REGION + no arg -> local time, empty display name.
        let out = handle(
            &cfg(""),
            lang,
            &FixedResolver,
            now(),
            9 * 3600,
            &args(&[]),
        )
        .unwrap();
        assert_eq!(
            out,
            vec![Action::Edit("** 时间：**\n`Thursday 26/12/17 16:03`".into())]
        );
        // Two tokens: area ignored, REGION used (Python parity)...
        let out = handle(
            &cfg("JP"),
            lang,
            &FixedResolver,
            now(),
            0,
            &args(&["United", "States"]),
        )
        .unwrap();
        assert_eq!(
            out,
            vec![Action::Edit(
                "**Japan 时间：**\n`Thursday 26/12/17 16:03`".into()
            )]
        );
        // ...and with an invalid REGION the first token is still
        // tried as a numeric offset.
        let out = handle(
            &cfg("Nowhere"),
            lang,
            &FixedResolver,
            now(),
            0,
            &args(&["8", "foo"]),
        )
        .unwrap();
        assert_eq!(
            out,
            vec![Action::Edit(
                "**UTC+8 时间：**\n`Thursday 26/12/17 15:03`".into()
            )]
        );
    }

    #[test]
    fn timezone_lookup_normalisations() {
        assert_eq!(get_timezone("China").unwrap(), Some("Asia/Shanghai"));
        assert_eq!(get_timezone("CN").unwrap(), Some("Asia/Shanghai"));
        assert_eq!(get_timezone("Nowhere").unwrap(), None);
        // BV has no pytz zone: Python KeyError -> our error.
        assert!(matches!(
            get_timezone("Bouvet Island"),
            Err(ClockError::NoTimezoneForCountry(_))
        ));
        assert_eq!(COUNTRIES.len(), 249);
    }

    #[test]
    fn strftime_and_form_validation() {
        let t = now() + 9 * 3600;
        assert_eq!(strftime("%A %y/%m/%d", t), "Thursday 26/12/17");
        assert_eq!(strftime("%H:%M:%S", t), "16:03:55");
        assert_eq!(strftime("%Y-%m-%d %I %p %j", t), "2026-12-17 04 PM 351");
        assert_eq!(strftime("100%%", t), "100%");
        // Invalid configured form -> both fall back to defaults.
        let bad = ClockConfig {
            region: "JP".into(),
            time_form: "%Q".into(),
            date_form: "%Y".into(),
        };
        assert_eq!(
            validated_forms(&bad),
            (DEFAULT_TIME_FORM.into(), DEFAULT_DATE_FORM.into())
        );
        // py_title / py_int edges.
        assert_eq!(py_title("united states"), "United States");
        assert_eq!(py_title("CN"), "Cn");
        assert_eq!(py_int(" 1_0 "), Some(10));
        assert_eq!(py_int("_10"), None);
        assert_eq!(py_int("8.5"), None);
    }
}
