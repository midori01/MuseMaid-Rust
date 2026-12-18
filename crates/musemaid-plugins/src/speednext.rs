//! `speednext` plugin (command `-s`): Cloudflare speedtest.
//! Port of plugins/speednext.py (the Muse-VM Cloudflare rewrite,
//! not the kix1 Ookla original): unit conversion, ping/jitter/
//! bandwidth statistics, ip-api field shaping, the exact
//! result-card text, subcommand dispatch, result-image layout
//! math, and (Phase 3) the real measurement backend.
//!
//! Backend: musemaid-plugins has no HTTP/TLS dependency (and this
//! worker may not edit `Cargo.toml`), so measurement drives the
//! system `curl` — the same egress path Python's httpx uses:
//! proxy from `HTTPS_PROXY`/`https_proxy` (on the Muse VM that is
//! `hatch-egress-proxy:3128` with credentials), egress CA bundle
//! when present, `--noproxy *` when no proxy is configured
//! (Python `trust_env=False`). Ping probes run in one curl
//! process so the connection is reused exactly like httpx;
//! download/upload use one curl process per stream. The result
//! card is rendered by an embedded PIL script ported from
//! `render_result_image`. Native replacement, when dependency
//! ownership opens: `reqwest` (rustls) + `image` + a font
//! rasterizer, deleting the subprocess paths.
//!
//! Transport gap: Python edits the command to
//! [`MSG_PROCESSING`], then sends the card photo (replying to the
//! replied-to message when there is one) and deletes the command,
//! falling back to a text edit on photo failure/timeout.
//! `PluginOutcome` cannot express progress edits, photo send or
//! deletion yet, so [`SpeednextPlugin::handle`] returns the text
//! edit (Python's fallback) and [`SpeedBackend::run_action`]
//! returns the full [`SpeedAction`] for the transport to execute
//! once musemaid-core gains (precisely):
//! `Sequence(Vec<PluginOutcome>)`,
//! `SendPhoto { path, caption, reply_to_message_id,
//! message_thread_id, delete_command_on_success, fallback_edit,
//! timeout_secs }`, and `CommandContext.message_thread_id`.
//! `need_admin=True` also needs transport-side enforcement;
//! `CommandContext` carries no admin flag.
//!
//! `lang(...)` strings are the zh-cn values from
//! languages/built-in/zh-cn.yml; other locales are a caller-side
//! lookup by the same keys.
//!
//! i18n: the plain consts are the zh text (byte-identical to the
//! Python original); every user-visible string also has a
//! `<name>_text(en)` selector and every text-producing function
//! takes `en: bool` as its last parameter. The result card text
//! is already English in both languages. The scaffold
//! [`SpeednextPlugin::handle`] has no language in its context and
//! defaults to English (the configured user language).

use musemaid_core::markdown::{
    escape as md_escape, escape_code as md_escape_code,
    escape_url as md_escape_url,
};
use musemaid_core::plugin::{BoxFuture, CommandContext, Plugin, PluginOutcome};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const COMMAND: &str = "s";
pub const NEED_ADMIN: bool = true;
pub const PARAMETERS: &str = "(ID/list/set/clear/config/update)";
pub const DESCRIPTION: &str = "执行 speedtest 脚本并发送结果。";
pub const MSG_PROCESSING: &str = "执行测试脚本 . . .";
pub const MSG_CONNECT_FAILURE: &str = "speedtest API 服务器连接失败。。。";
pub const MSG_ARG_ERROR: &str = "您好像输入了一个无效的参数。";

pub fn description_text(en: bool) -> &'static str {
    if en {
        "Run the speedtest script and send the result."
    } else {
        DESCRIPTION
    }
}

pub fn parameters_text(en: bool) -> &'static str {
    let _ = en;
    PARAMETERS
}

pub fn msg_processing_text(en: bool) -> &'static str {
    if en { "Running the test script . . ." } else { MSG_PROCESSING }
}

pub fn msg_connect_failure_text(en: bool) -> &'static str {
    if en {
        "Failed to connect to the speedtest API server..."
    } else {
        MSG_CONNECT_FAILURE
    }
}

pub fn msg_arg_error_text(en: bool) -> &'static str {
    if en {
        "It looks like you entered an invalid parameter."
    } else {
        MSG_ARG_ERROR
    }
}

pub const SPEEDTEST_VERSION: &str = "cloudflare-httpx";
pub const BASE: &str = "https://speed.cloudflare.com";
pub const DOWN_STREAMS: usize = 8;
pub const UP_STREAMS: usize = 8;
pub const DOWN_SECONDS: f64 = 10.0;
pub const UP_SECONDS: f64 = 10.0;
pub const PING_PROBES: usize = 10;
/// Per-request download chunk target (`__down?bytes=25000000`).
pub const DOWN_REQUEST_BYTES: u64 = 25_000_000;
/// Upload payload size per POST (`bytes(2_000_000)`).
pub const UP_PAYLOAD_BYTES: u64 = 2_000_000;
/// Overall measurement timeout (`asyncio.wait_for(..., 120)`).
pub const RUN_TIMEOUT_SECS: u64 = 120;
/// Photo-upload fallback timeout before editing text instead.
pub const PHOTO_TIMEOUT_SECS: u64 = 25;

pub fn down_url() -> String {
    format!("{BASE}/__down?bytes={DOWN_REQUEST_BYTES}")
}
pub fn ping_url() -> String {
    format!("{BASE}/__down?bytes=0")
}
pub fn up_url() -> String {
    format!("{BASE}/__up")
}

/// Python `unit_convert` with a float argument (bandwidths):
/// bits unless `is_bytes`, divide by 1000 while > 1000,
/// `round(x, 2)` (half-even) then Python `str()` — floats keep
/// `.0` (`500.0`, `100.0Mbps`). For integer byte counts use
/// [`unit_convert_int`]. Python raises KeyError beyond TB/Tbps;
/// here the unit saturates at TB/Tbps instead of crashing.
pub fn unit_convert(byte: f64, is_bytes: bool) -> String {
    unit_convert_inner(byte, is_bytes, true)
}

/// [`unit_convert`] with an integer argument (byte counts):
/// values that never divide print without `.0` (`999`, `1000`).
pub fn unit_convert_int(byte: u64, is_bytes: bool) -> String {
    unit_convert_inner(byte as f64, is_bytes, false)
}

fn unit_convert_inner(byte: f64, is_bytes: bool, float_input: bool) -> String {
    const BYTE_UNITS: [&str; 5] = ["", "KB", "MB", "GB", "TB"];
    const BIT_UNITS: [&str; 5] = ["", "Kbps", "Mbps", "Gbps", "Tbps"];
    let mut value = if is_bytes { byte } else { byte * 8.0 };
    let mut zero = 0usize;
    while value > 1000.0 && zero < 4 {
        value /= 1000.0;
        zero += 1;
    }
    let unit = if is_bytes { BYTE_UNITS[zero] } else { BIT_UNITS[zero] };
    // Round half-even to 2dp like Python round(); Rust's {:.2}
    // formatting is also round-half-even on the exact binary value.
    let rounded: f64 = format!("{value:.2}").parse().unwrap_or(value);
    let num = if zero == 0 && !float_input && rounded.fract() == 0.0 {
        format!("{}", rounded as i64)
    } else if rounded.fract() == 0.0 {
        format!("{rounded:.1}")
    } else {
        // Shortest round-trip, matching Python float str for the
        // 2dp values that occur here.
        let s = format!("{rounded:.2}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    };
    format!("{num}{unit}")
}

/// `statistics.median`.
pub fn median(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        (sorted[mid - 1] + sorted[mid]) / 2.0
    }
}

/// `statistics.pstdev` (population, not sample).
pub fn pstdev(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    let var = values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / values.len() as f64;
    var.sqrt()
}

/// (ping, jitter) from probe latencies in ms: median + pstdev
/// (jitter 0.0 with a single probe, per Python).
pub fn ping_stats(lats_ms: &[f64]) -> (f64, f64) {
    let ping = median(lats_ms);
    let jitter = if lats_ms.len() > 1 { pstdev(lats_ms) } else { 0.0 };
    (ping, jitter)
}

/// Bytes/sec over the measured window; 0 when dt is 0.
pub fn bandwidth(bytes: u64, dt_secs: f64) -> f64 {
    if dt_secs == 0.0 {
        0.0
    } else {
        bytes as f64 / dt_secs
    }
}

pub fn mbps(bytes_per_sec: f64) -> f64 {
    bytes_per_sec * 8.0 / 1e6
}

/// A measurement that moved no bytes at all is a connect failure.
pub fn is_connect_failure(down_bytes: u64, up_bytes: u64) -> bool {
    down_bytes == 0 && up_bytes == 0
}

// --- ip-api shaping -------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IpInfo {
    pub as_info: String,
    pub isp: String,
    pub cc_name: String,
    pub cc_code: String,
    pub cc_flag: String,
    pub cc_link: String,
}

/// Regional-indicator flag from a country code:
/// `chr(127397 + ord(c))` per upper-cased char.
pub fn country_flag(cc_code: &str) -> String {
    cc_code
        .to_uppercase()
        .chars()
        .filter_map(|c| char::from_u32(127397 + c as u32))
        .collect()
}

/// Shape ip-api JSON fields (`as`, `isp`, `country`,
/// `countryCode`) as `get_ip_api` does. Python indexes
/// `data["as"].split()[0]`, so an empty/missing `as` raises and
/// the whole tuple comes back empty — preserved.
pub fn shape_ip_info(as_field: &str, isp: &str, country: &str, country_code: &str) -> IpInfo {
    let Some(as_info) = as_field.split_whitespace().next() else {
        return IpInfo::default();
    };
    let cc_flag = if country_code.is_empty() {
        String::new()
    } else {
        country_flag(country_code)
    };
    let slug = if matches!(country, "Hong Kong" | "Macao" | "Macau") {
        "china".to_string()
    } else {
        country.to_lowercase().replace(' ', "-")
    };
    IpInfo {
        as_info: as_info.to_string(),
        isp: isp.to_string(),
        cc_name: country.to_string(),
        cc_code: country_code.to_string(),
        cc_flag,
        cc_link: format!("https://www.submarinecablemap.com/country/{slug}"),
    }
}

pub fn ip_api_url(ip: &str) -> String {
    format!("http://ip-api.com/json/{ip}?fields=as,country,countryCode,isp")
}

/// Default-route interface from `/proc/net/route` content
/// (destination `00000000`); Python falls back to `"proxy"`.
pub fn default_interface(proc_net_route: &str) -> String {
    for line in proc_net_route.lines().skip(1) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() > 1 && fields[1] == "00000000" {
            return fields[0].to_string();
        }
    }
    "proxy".to_string()
}

// --- Result text ----------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct SpeedResult {
    pub ping: f64,
    pub jitter: f64,
    pub down_bw: f64,
    pub down_bytes: u64,
    pub up_bw: f64,
    pub up_bytes: u64,
    pub external_ip: String,
    pub ip: IpInfo,
    pub iface: String,
    pub mtu: u64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    /// `%Y-%m-%d %H:%M:%S` UTC, see [`format_timestamp_utc`].
    pub timestamp: String,
}

/// The exact `des` caption from `run_speedtest`, backtick layout
/// included. Note `Name` falls back to the external IP when ISP
/// is empty, and Conn is IPv6 iff the IP contains `:`.
pub fn format_result(r: &SpeedResult, en: bool) -> String {
    let _ = en; // Card labels are English in both languages.
    let name = if r.ip.isp.is_empty() {
        &r.external_ip
    } else {
        &r.ip.isp
    };
    let conn = if r.external_ip.contains(':') {
        "IPv6"
    } else {
        "IPv4"
    };
    format!(
        "> **⚡️SPEEDTEST by Cloudflare [@{}{}]({})**\n\
         `Name``  ``{}`` `[{as_label}](https://bgp.tools/{as_url})\n\
         `Node``  ``Cloudflare` - `speed.cloudflare.com`\n\
         `Conn``  ``{conn}` - `{iface}` - `MTU` `{mtu}`\n\
         `Ping``  `⇔`{ping:.1}ms`` `±`{jitter:.1}ms`\n\
         `Rate``  `↓`{down_rate}`` `↑`{up_rate}`\n\
         `Data``  `↓`{down_data}`` `↑`{up_data}`\n\
         `Stat``  `RX `{rx}`` `TX `{tx}`\n\
         `Time``  ``{timestamp}`",
        md_escape(&r.ip.cc_code),
        r.ip.cc_flag,
        md_escape_url(&r.ip.cc_link),
        md_escape_code(name),
        as_label = md_escape(&r.ip.as_info),
        as_url = md_escape_url(&r.ip.as_info),
        iface = md_escape_code(&r.iface),
        mtu = r.mtu,
        ping = r.ping,
        jitter = r.jitter,
        down_rate = unit_convert(r.down_bw, false),
        up_rate = unit_convert(r.up_bw, false),
        down_data = unit_convert_int(r.down_bytes, true),
        up_data = unit_convert_int(r.up_bytes, true),
        rx = unit_convert_int(r.rx_bytes, true),
        tx = unit_convert_int(r.tx_bytes, true),
        timestamp = r.timestamp,
    )
}

/// `%Y-%m-%d %H:%M:%S` in UTC from a Unix timestamp (Python
/// `datetime.now(timezone.utc).strftime(...)`), no chrono needed.
pub fn format_timestamp_utc(unix_secs: i64) -> String {
    let days = unix_secs.div_euclid(86_400);
    let secs = unix_secs.rem_euclid(86_400);
    // Civil-from-days (Howard Hinnant's algorithm).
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
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

// --- Subcommands ----------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpeedCommand {
    List,
    /// `set <id>`; `None` when the id is missing (Python raises
    /// IndexError there — caller should edit [`MSG_ARG_ERROR`]).
    Set(Option<String>),
    Clear,
    Config,
    Update,
    /// Empty arguments or a numeric server id (ignored: selection
    /// is automatic).
    Run,
    ArgError,
}

/// Dispatch on `message.arguments` exactly as Python does:
/// `list`/`clear`/`config`/`update` must match whole-string,
/// `set` is a prefix match, digits/empty run the test.
pub fn parse_speed_command(arguments: &str) -> SpeedCommand {
    if arguments == "list" {
        SpeedCommand::List
    } else if arguments.starts_with("set") {
        SpeedCommand::Set(arguments.split_whitespace().nth(1).map(str::to_string))
    } else if arguments == "clear" {
        SpeedCommand::Clear
    } else if arguments == "config" {
        SpeedCommand::Config
    } else if arguments == "update" {
        SpeedCommand::Update
    } else if arguments.is_empty()
        || (!arguments.is_empty() && arguments.bytes().all(|b| b.is_ascii_digit()))
    {
        SpeedCommand::Run
    } else {
        SpeedCommand::ArgError
    }
}

pub fn list_message(en: bool) -> String {
    let _ = en;
    format!(
        "> **⚡️SPEEDTEST by Cloudflare**\n\
         `auto` - `Cloudflare` - `speed.cloudflare.com`\n\
         `{DOWN_STREAMS} download / {UP_STREAMS} upload streams, automatic server selection.`"
    )
}

pub fn set_message(server_id: &str, en: bool) -> String {
    let _ = en;
    format!(
        "> **⚡️SPEEDTEST by Cloudflare**\n\
         `Default server has been set to {} (kept for compatibility; selection is automatic).`", md_escape_code(server_id)
    )
}

pub const CLEAR_MESSAGE: &str =
    "> **⚡️SPEEDTEST by Cloudflare**\n`Default server has been cleared.`";

pub fn clear_message_text(en: bool) -> &'static str {
    let _ = en;
    CLEAR_MESSAGE
}

pub fn config_message(server_id: Option<&str>, en: bool) -> String {
    let _ = en;
    format!(
        "> **⚡️SPEEDTEST by Cloudflare**\n\
         `Default Server: {}\nEngine: {SPEEDTEST_VERSION}\nStreams: {DOWN_STREAMS} down / {UP_STREAMS} up`",
        md_escape_code(server_id.unwrap_or("Auto"))
    )
}

pub const UPDATE_MESSAGE: &str = "> **⚡️SPEEDTEST by Cloudflare**\n\
    `Nothing to update: measurement runs in-process via httpx.`";

pub fn update_message_text(en: bool) -> &'static str {
    let _ = en;
    UPDATE_MESSAGE
}

/// `speedtest.json` content as Python `json.dump` writes it
/// (default separators, `None` → `null`).
pub fn default_server_json(server_id: Option<&str>) -> String {
    match server_id {
        Some(id) => format!(
            "{{\"default_server_id\": \"{}\"}}",
            id.replace('\\', "\\\\").replace('"', "\\\"")
        ),
        None => "{\"default_server_id\": null}".to_string(),
    }
}

/// Read `default_server_id` back out of `speedtest.json` content.
/// Minimal extraction (the file is only ever written by
/// [`default_server_json`]); `None` for null/missing/malformed.
pub fn parse_default_server_json(content: &str) -> Option<String> {
    let after_key = content.split("\"default_server_id\"").nth(1)?;
    let after_colon = after_key.split_once(':')?.1.trim_start();
    if after_colon.starts_with("null") {
        return None;
    }
    let mut chars = after_colon.strip_prefix('"')?.chars();
    let mut out = String::new();
    loop {
        match chars.next()? {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                c => out.push(c),
            },
            c => out.push(c),
        }
    }
}

// --- Result image layout math (render_result_image) -----------------

pub const CARD_WIDTH: u32 = 1200;
pub const CARD_HEIGHT: u32 = 628;
pub const GAUGE_TICKS: [u32; 7] = [0, 10, 50, 100, 250, 500, 1000];

/// Gauge needle angle in degrees (PIL arc, from 3 o'clock):
/// log scale 0..1000 Mbps over start=150°, sweep=240°.
pub fn gauge_angle(mbps_value: f64) -> f64 {
    let frac = (mbps_value.max(0.1) + 1.0).log10() / 1001f64.log10();
    150.0 + 240.0 * frac.min(1.0)
}

/// Right-hand stat rows: (label, value, unit) with Python's
/// `:.2f` / `:.0f` formatting.
pub fn card_rows(
    down_mbps: f64,
    up_mbps: f64,
    ping: f64,
    jitter: f64,
    en: bool,
) -> [(&'static str, String, &'static str); 4] {
    let _ = en; // Card labels are English in both languages.
    [
        ("DOWNLOAD", format!("{down_mbps:.2}"), "Mbps"),
        ("UPLOAD", format!("{up_mbps:.2}"), "Mbps"),
        ("PING", format!("{ping:.0}"), "ms"),
        ("JITTER", format!("{jitter:.0}"), "ms"),
    ]
}

/// Card footer: non-empty parts joined with `  ·  `. ISP wins the
/// first slot, AS is appended only when both are present.
pub fn card_footer(
    isp: &str,
    as_info: &str,
    external_ip: &str,
    cc_code: &str,
    en: bool,
) -> String {
    let _ = en;
    let parts = [
        if isp.is_empty() { as_info } else { isp },
        if !isp.is_empty() && !as_info.is_empty() {
            as_info
        } else {
            ""
        },
        external_ip,
        cc_code,
        "Server: Cloudflare (speed.cloudflare.com)",
    ];
    parts
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("  ·  ")
}

// --- Backend ----------------------------------------------------------

/// Raw measurement, mirroring Python `_measure`'s return tuple.
#[derive(Debug, Clone, PartialEq)]
pub struct Measurement {
    pub ping: f64,
    pub jitter: f64,
    pub down_bw: f64,
    pub down_bytes: u64,
    pub up_bw: f64,
    pub up_bytes: u64,
    pub external_ip: String,
}

/// What the transport should do with a finished run. Python:
/// edit command to [`MSG_PROCESSING`] first; on success send the
/// photo (as a reply to `reply_to_message_id` when set, else to
/// the chat with `message_thread_id`), delete the command, and
/// remove the photo file; on photo error or
/// [`PHOTO_TIMEOUT_SECS`] timeout, edit the command to the text
/// instead. Without a photo it just edits the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpeedAction {
    Edit(String),
    SendPhotoThenDeleteCommand {
        photo: PathBuf,
        caption: String,
        reply_to_message_id: Option<i64>,
        /// Seconds before falling back to editing `caption` into
        /// the command message (Python `asyncio.wait_for(..., 25)`).
        timeout_secs: u64,
    },
}

/// A uniquely named temporary file, removed on drop unless
/// ownership of the path is taken with [`TempFile::into_path`].
struct TempFile {
    path: PathBuf,
}

impl TempFile {
    fn path(&self) -> &Path {
        &self.path
    }
    fn into_path(self) -> PathBuf {
        let path = self.path.clone();
        std::mem::forget(self);
        path
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Create a fresh `<stem>-<pid>-<time>-<counter>.<ext>` file in
/// `dir` and return it with its open handle.
///
/// `create_new` (O_EXCL) is the point: the name is only a hint,
/// and creation fails rather than following a pre-planted
/// symlink or truncating a file another run/process already
/// owns, so concurrent runs can never share, overwrite or
/// delete one another's temp file. Mode 0600 on Unix keeps the
/// file private even in a shared temp directory.
fn create_unique_temp(
    dir: &Path,
    stem: &str,
    ext: &str,
) -> std::io::Result<(TempFile, std::fs::File)> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    for _ in 0..100 {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = if ext.is_empty() {
            format!("{stem}-{}-{nanos:x}-{n:x}", std::process::id())
        } else {
            format!("{stem}-{}-{nanos:x}-{n:x}.{ext}", std::process::id())
        };
        let path = dir.join(name);
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&path) {
            Ok(file) => return Ok((TempFile { path }, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not create a unique temp file",
    ))
}

/// Parent directory of `path`, or `.` for a bare file name
/// (whose parent is the empty path).
fn parent_dir(path: &Path) -> PathBuf {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// `speedtest.json` default-server store (Python
/// `get/save/remove_default_server`). Default path
/// `~/musemaid/plugins/speedtest.json`, override
/// `MUSEMAID_SPEEDNEXT_JSON`.
#[derive(Debug, Clone)]
pub struct SpeedStore {
    pub path: PathBuf,
}

impl Default for SpeedStore {
    fn default() -> Self {
        Self {
            path: crate::env_or_home(
                "MUSEMAID_SPEEDNEXT_JSON",
                "musemaid/plugins/speedtest.json",
            ),
        }
    }
}

impl SpeedStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }
    /// Stored id, `None` when the file is missing/null/malformed
    /// (Python raises on malformed JSON; degrading to Auto is the
    /// safer unattended behaviour).
    pub fn get(&self) -> Option<String> {
        let content = std::fs::read_to_string(&self.path).ok()?;
        parse_default_server_json(&content)
    }
    pub fn save(&self, server_id: Option<&str>) -> std::io::Result<()> {
        // Write a unique temp file in the same directory and
        // rename it over the target: a concurrent `get` sees
        // either the old or the new content, never a torn or
        // truncated file, and concurrent saves cannot
        // interleave (last rename wins).
        let parent = parent_dir(&self.path);
        std::fs::create_dir_all(&parent)?;
        let (tmp, mut file) = create_unique_temp(&parent, ".speedtest", "tmp")?;
        file.write_all(default_server_json(server_id).as_bytes())?;
        drop(file);
        #[cfg(unix)]
        if let Ok(meta) = std::fs::metadata(&self.path) {
            // Keep the replaced file's permissions instead of
            // silently tightening them to the temp file's 0600.
            let _ = std::fs::set_permissions(tmp.path(), meta.permissions());
        }
        std::fs::rename(tmp.path(), &self.path)?;
        let _ = tmp.into_path();
        Ok(())
    }
    /// Python `remove_default_server` + `safe_remove`: missing
    /// file is not an error.
    pub fn remove(&self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Cloudflare measurement backend. All knobs default to the
/// Python constants; tests shrink streams/durations and point
/// `curl_bin` at a fake.
#[derive(Debug, Clone)]
pub struct SpeedBackend {
    /// Egress proxy URL (may carry credentials; never logged).
    pub proxy: Option<String>,
    pub curl_bin: PathBuf,
    pub python_bin: PathBuf,
    pub ca_file: Option<PathBuf>,
    pub base: String,
    pub ipify_url: String,
    pub ip_api_base: String,
    pub down_streams: usize,
    pub up_streams: usize,
    pub down_seconds: f64,
    pub up_seconds: f64,
    pub ping_probes: usize,
    pub down_request_bytes: u64,
    pub up_payload_bytes: u64,
    pub run_timeout_secs: u64,
    /// Template for the rendered-card path: each render writes
    /// a uniquely named sibling (`<stem>-<unique>.<ext>`) and
    /// returns that path, so concurrent runs (including a
    /// timed-out run's orphaned thread) never overwrite or
    /// delete one another's image. The caller owns the
    /// returned file and deletes it after sending.
    pub result_image_path: PathBuf,
    pub proc_net_route: PathBuf,
    pub sys_net_dir: PathBuf,
}

impl Default for SpeedBackend {
    fn default() -> Self {
        let store = SpeedStore::default();
        let image = match std::env::var_os("MUSEMAID_SPEEDNEXT_IMAGE") {
            Some(v) if !v.is_empty() => PathBuf::from(v),
            _ => store
                .path
                .parent()
                .map(|p| p.join("speedtest_result.png"))
                .unwrap_or_else(|| PathBuf::from("speedtest_result.png")),
        };
        Self {
            proxy: crate::proxy_from_env(),
            curl_bin: PathBuf::from("curl"),
            python_bin: PathBuf::from(
                std::env::var("MUSEMAID_PYTHON_BIN").unwrap_or_else(|_| "python3".into()),
            ),
            ca_file: crate::ca_file_from_env(),
            base: BASE.to_string(),
            ipify_url: "https://api.ipify.org".to_string(),
            ip_api_base: "http://ip-api.com".to_string(),
            down_streams: DOWN_STREAMS,
            up_streams: UP_STREAMS,
            down_seconds: DOWN_SECONDS,
            up_seconds: UP_SECONDS,
            ping_probes: PING_PROBES,
            down_request_bytes: DOWN_REQUEST_BYTES,
            up_payload_bytes: UP_PAYLOAD_BYTES,
            run_timeout_secs: RUN_TIMEOUT_SECS,
            result_image_path: image,
            proc_net_route: PathBuf::from("/proc/net/route"),
            sys_net_dir: PathBuf::from("/sys/class/net"),
        }
    }
}

impl SpeedBackend {
    fn curl(&self) -> Command {
        let mut cmd = Command::new(&self.curl_bin);
        cmd.args(crate::curl_base_args(
            self.proxy.as_deref(),
            self.ca_file.as_deref(),
        ));
        cmd
    }

    fn down_url(&self) -> String {
        format!("{}/__down?bytes={}", self.base, self.down_request_bytes)
    }
    fn ping_url(&self) -> String {
        format!("{}/__down?bytes=0", self.base)
    }
    fn up_url(&self) -> String {
        format!("{}/__up", self.base)
    }

    /// Warmup + probes in one curl process (connection reuse,
    /// like httpx). Any curl failure fails the measurement, as a
    /// raised httpx exception fails Python's `_measure`.
    fn ping_probes_ms(&self) -> Result<Vec<f64>, String> {
        let mut cmd = self.curl();
        cmd.args(["--max-time", "40"]);
        for _ in 0..=self.ping_probes {
            cmd.args(["-o", "/dev/null", "-w", "%{time_total}\n"])
                .arg(self.ping_url());
        }
        let out = cmd
            .output()
            .map_err(|e| format!("curl spawn failed: {e}"))?;
        if !out.status.success() {
            return Err(format!("ping curl exited {}", out.status));
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let times: Vec<f64> = text
            .lines()
            .filter_map(|l| l.trim().parse::<f64>().ok())
            .collect();
        if times.len() != self.ping_probes + 1 {
            return Err(format!(
                "ping: expected {} timings, got {}",
                self.ping_probes + 1,
                times.len()
            ));
        }
        // First timing is the warmup/TLS request.
        Ok(times[1..].iter().map(|t| t * 1000.0).collect())
    }

    fn download_phase(&self) -> (u64, f64) {
        let stop = Instant::now() + Duration::from_secs_f64(self.down_seconds);
        let started = Instant::now();
        let counts: Vec<u64> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..self.down_streams)
                .map(|_| {
                    scope.spawn(|| {
                        let mut total: u64 = 0;
                        while Instant::now() < stop {
                            let remaining =
                                stop.saturating_duration_since(Instant::now());
                            let out = self
                                .curl()
                                .args([
                                    "--max-time",
                                    &format!("{:.3}", remaining.as_secs_f64().max(0.05)),
                                    "-o",
                                    "/dev/null",
                                    "-w",
                                    "%{size_download}",
                                ])
                                .arg(self.down_url())
                                .output();
                            match out {
                                Ok(out) => {
                                    // Bytes received count even when
                                    // the transfer is cut at the
                                    // deadline (curl exit 28) or
                                    // fails mid-stream — Python
                                    // counts chunks the same way.
                                    if let Ok(n) = String::from_utf8_lossy(&out.stdout)
                                        .trim()
                                        .parse::<u64>()
                                    {
                                        total += n;
                                    }
                                    if !out.status.success()
                                        && out.status.code() != Some(28)
                                        && Instant::now() < stop
                                    {
                                        std::thread::sleep(Duration::from_millis(200));
                                    }
                                }
                                Err(_) => {
                                    std::thread::sleep(Duration::from_millis(200));
                                }
                            }
                        }
                        total
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap_or(0)).collect()
        });
        (counts.iter().sum(), started.elapsed().as_secs_f64())
    }

    fn upload_phase(&self) -> (u64, f64) {
        // Zero payload file, reused by every stream of this run
        // (Python `bytes(2_000_000)`). Exclusively created with
        // a unique name in the shared temp directory: a
        // predictable name written with `fs::write` would follow
        // a pre-planted symlink and truncate its target, and a
        // colliding run could delete the file mid-upload. The
        // guard removes it when this phase ends, on every path.
        let (payload, mut file) = match create_unique_temp(
            &std::env::temp_dir(),
            "musemaid-speednext-up",
            "bin",
        ) {
            Ok(pair) => pair,
            Err(_) => return (0, 0.0),
        };
        if file
            .write_all(&vec![0u8; self.up_payload_bytes as usize])
            .is_err()
        {
            return (0, 0.0);
        }
        drop(file);
        let payload_path = payload.path().to_path_buf();
        let stop = Instant::now() + Duration::from_secs_f64(self.up_seconds);
        let started = Instant::now();
        let counts: Vec<u64> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..self.up_streams)
                .map(|_| {
                    scope.spawn(|| {
                        let mut total: u64 = 0;
                        while Instant::now() < stop {
                            // No deadline cut: a POST in flight at
                            // `stop` completes and counts, exactly
                            // like Python; 65s bounds a hung write
                            // (httpx write+read timeouts are 30+30).
                            let out = self
                                .curl()
                                .args([
                                    "--max-time",
                                    "65",
                                    "-o",
                                    "/dev/null",
                                    "-w",
                                    "%{http_code}",
                                    "--data-binary",
                                ])
                                .arg(format!("@{}", payload_path.display()))
                                .arg(self.up_url())
                                .output();
                            match out {
                                Ok(out) => {
                                    if String::from_utf8_lossy(&out.stdout).trim()
                                        == "200"
                                    {
                                        total += self.up_payload_bytes;
                                    } else if Instant::now() < stop {
                                        std::thread::sleep(Duration::from_millis(200));
                                    }
                                }
                                Err(_) => {
                                    std::thread::sleep(Duration::from_millis(200));
                                }
                            }
                        }
                        total
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap_or(0)).collect()
        });
        drop(payload);
        (counts.iter().sum(), started.elapsed().as_secs_f64())
    }

    fn external_ip(&self) -> String {
        match self
            .curl()
            .args(["--max-time", "40"])
            .arg(&self.ipify_url)
            .output()
        {
            Ok(out) if out.status.success() => {
                String::from_utf8_lossy(&out.stdout).trim().to_string()
            }
            _ => String::new(),
        }
    }

    /// Python `_measure`. `Err` = the exception path that becomes
    /// [`MSG_CONNECT_FAILURE`].
    pub fn measure(&self) -> Result<Measurement, String> {
        let lats = self.ping_probes_ms()?;
        let (ping, jitter) = ping_stats(&lats);
        let (down_bytes, down_dt) = self.download_phase();
        let (up_bytes, up_dt) = self.upload_phase();
        Ok(Measurement {
            ping,
            jitter,
            down_bw: bandwidth(down_bytes, down_dt),
            down_bytes,
            up_bw: bandwidth(up_bytes, up_dt),
            up_bytes,
            external_ip: self.external_ip(),
        })
    }

    /// Python `get_ip_api`: any failure yields the empty tuple.
    pub fn ip_info(&self, ip: &str) -> IpInfo {
        let url = format!(
            "{}/json/{ip}?fields=as,country,countryCode,isp",
            self.ip_api_base
        );
        let Ok(out) = self.curl().args(["--max-time", "40"]).arg(url).output() else {
            return IpInfo::default();
        };
        if !out.status.success() {
            return IpInfo::default();
        }
        let body = String::from_utf8_lossy(&out.stdout);
        shape_ip_info(
            &json_string_field(&body, "as").unwrap_or_default(),
            &json_string_field(&body, "isp").unwrap_or_default(),
            &json_string_field(&body, "country").unwrap_or_default(),
            &json_string_field(&body, "countryCode").unwrap_or_default(),
        )
    }

    fn interface(&self) -> String {
        match std::fs::read_to_string(&self.proc_net_route) {
            Ok(content) => default_interface(&content),
            Err(_) => "proxy".to_string(),
        }
    }

    /// (rx_bytes, tx_bytes, mtu), all-zero on any error.
    fn interface_traffic(&self, iface: &str) -> (u64, u64, u64) {
        let read = |rel: &str| -> Option<u64> {
            std::fs::read_to_string(self.sys_net_dir.join(iface).join(rel))
                .ok()?
                .trim()
                .parse()
                .ok()
        };
        match (
            read("statistics/rx_bytes"),
            read("statistics/tx_bytes"),
            read("mtu"),
        ) {
            (Some(rx), Some(tx), Some(mtu)) => (rx, tx, mtu),
            _ => (0, 0, 0),
        }
    }

    /// Render the Ookla-style card via embedded PIL (port of
    /// `render_result_image`). `None` on any failure — Python
    /// suppresses render errors and sends text only.
    pub fn render_image(
        &self,
        down_mbps: f64,
        up_mbps: f64,
        ping: f64,
        jitter: f64,
        ip: &IpInfo,
        external_ip: &str,
        timestamp: &str,
    ) -> Option<PathBuf> {
        // Render into a uniquely named sibling of
        // `result_image_path`, reserved exclusively first.
        // Writing the fixed path directly let concurrent runs
        // overwrite each other's card (caption of one run,
        // image of another), let one run's cleanup delete the
        // other's image before it was sent, and let a stale
        // card from an earlier run pass the existence check
        // when the renderer produced nothing.
        let parent = parent_dir(&self.result_image_path);
        std::fs::create_dir_all(&parent).ok()?;
        let stem = self
            .result_image_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("speedtest_result");
        let ext = self
            .result_image_path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("png");
        let (image, file) = create_unique_temp(&parent, stem, ext).ok()?;
        drop(file);
        let out = Command::new(&self.python_bin)
            .arg("-c")
            .arg(RENDER_SCRIPT)
            .arg(image.path())
            .args([
                down_mbps.to_string(),
                up_mbps.to_string(),
                ping.to_string(),
                jitter.to_string(),
                ip.isp.clone(),
                ip.as_info.clone(),
                external_ip.to_string(),
                ip.cc_code.clone(),
                timestamp.to_string(),
            ])
            .output()
            .ok();
        // Success plus a non-empty file: the reserved file
        // starts empty, so a renderer that exits 0 without
        // writing yields `None`, never a stale card. On any
        // failure the guard removes the partial file.
        let rendered = matches!(&out, Some(out) if out.status.success())
            && std::fs::metadata(image.path())
                .map(|meta| meta.len() > 0)
                .unwrap_or(false);
        rendered.then(|| image.into_path())
    }

    /// Python `run_speedtest`: (caption, photo). Connect failure
    /// is a caption, not an error.
    pub fn run(&self, en: bool) -> (String, Option<PathBuf>) {
        let m = match self.measure() {
            Ok(m) => m,
            Err(_) => return (msg_connect_failure_text(en).to_string(), None),
        };
        if is_connect_failure(m.down_bytes, m.up_bytes) {
            return (msg_connect_failure_text(en).to_string(), None);
        }
        let ip = self.ip_info(&m.external_ip);
        let iface = self.interface();
        let (rx_bytes, tx_bytes, mtu) = self.interface_traffic(&iface);
        let timestamp = format_timestamp_utc(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0),
        );
        let result = SpeedResult {
            ping: m.ping,
            jitter: m.jitter,
            down_bw: m.down_bw,
            down_bytes: m.down_bytes,
            up_bw: m.up_bw,
            up_bytes: m.up_bytes,
            external_ip: m.external_ip.clone(),
            ip: ip.clone(),
            iface,
            mtu,
            rx_bytes,
            tx_bytes,
            timestamp: timestamp.clone(),
        };
        let des = format_result(&result, en);
        let photo = self.render_image(
            mbps(m.down_bw),
            mbps(m.up_bw),
            m.ping,
            m.jitter,
            &ip,
            &m.external_ip,
            &timestamp,
        );
        (des, photo)
    }

    /// [`run`](Self::run) under Python's 120s `asyncio.wait_for`:
    /// on timeout the caption is the connect-failure message. The
    /// orphaned measurement thread is bounded by curl timeouts
    /// and finishes on its own.
    pub fn run_with_timeout(&self, en: bool) -> (String, Option<PathBuf>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let backend = self.clone();
        std::thread::spawn(move || {
            let _ = tx.send(backend.run(en));
        });
        rx.recv_timeout(Duration::from_secs(self.run_timeout_secs))
            .unwrap_or_else(|_| (msg_connect_failure_text(en).to_string(), None))
    }

    /// Full transport action for a run (see [`SpeedAction`]).
    /// Caller edits the command to [`MSG_PROCESSING`] first.
    pub fn run_action(
        &self,
        reply_to_message_id: Option<i64>,
        en: bool,
    ) -> SpeedAction {
        let (des, photo) = self.run_with_timeout(en);
        match photo {
            Some(photo) => SpeedAction::SendPhotoThenDeleteCommand {
                photo,
                caption: des,
                reply_to_message_id,
                timeout_secs: PHOTO_TIMEOUT_SECS,
            },
            None => SpeedAction::Edit(des),
        }
    }
}

/// Minimal `"key": "value"` extraction from a flat JSON object
/// (ip-api response). Handles the standard string escapes.
fn json_string_field(body: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let after_key = body.split(&needle).nth(1)?;
    let after_colon = after_key.split_once(':')?.1.trim_start();
    let mut chars = after_colon.strip_prefix('"')?.chars();
    let mut out = String::new();
    loop {
        match chars.next()? {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                'u' => {
                    let hex: String = chars.by_ref().take(4).collect();
                    out.push(
                        u32::from_str_radix(&hex, 16)
                            .ok()
                            .and_then(char::from_u32)?,
                    );
                }
                c => out.push(c),
            },
            c => out.push(c),
        }
    }
}

/// Embedded PIL card renderer, ported line-for-line from
/// speednext.py `render_result_image`/`_font`.
/// argv: path down_mbps up_mbps ping jitter isp as_info
/// external_ip cc_code timestamp.
const RENDER_SCRIPT: &str = r#"
import math, os, sys
from PIL import Image, ImageDraw, ImageFont

path = sys.argv[1]
down_mbps, up_mbps, ping, jitter = (float(x) for x in sys.argv[2:6])
isp, as_info, external_ip, cc_code, timestamp = sys.argv[6:11]

def _font(size, bold=False):
    name = "DejaVuSans-Bold.ttf" if bold else "DejaVuSans.ttf"
    font_dir = os.environ.get("MUSEMAID_FONT_DIR", "")
    candidates = [
        os.path.join(font_dir, name) if font_dir else "",
        os.path.expanduser(os.path.join("~/musemaid-deploy/fonts", name)),
        "/usr/share/fonts/truetype/dejavu/" + name,
        "/usr/share/fonts/truetype/noto/NotoSans-Bold.ttf"
        if bold else "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
    ]
    for p in candidates:
        if os.path.exists(p):
            return ImageFont.truetype(p, size)
    return ImageFont.load_default()

W, H = 1200, 628
img = Image.new("RGB", (W, H), (10, 18, 38))
d = ImageDraw.Draw(img, "RGBA")
for y in range(H):
    ratio = y / H
    d.line([(0, y), (W, y)],
           fill=(int(10 + 14 * ratio), int(18 + 26 * ratio), int(38 + 44 * ratio)))
for cx, cy, r, a in [(1050, -80, 320, 26), (1120, 560, 260, 20), (-60, 600, 240, 16)]:
    d.ellipse([cx - r, cy - r, cx + r, cy + r], outline=(90, 160, 255, a), width=2)

white = (240, 246, 255); muted = (148, 170, 205); purple = (167, 139, 250)
teal = (45, 212, 191); amber = (251, 191, 36)

d.text((56, 44), "SPEEDTEST", font=_font(44, bold=True), fill=white)
d.text((58, 100), "by Cloudflare", font=_font(24), fill=muted)
tw = d.textlength(timestamp, font=_font(22))
d.text((W - 56 - tw, 52), timestamp, font=_font(22), fill=muted)

cx, cy, r = 300, 360, 185
start, sweep = 150, 240
def angle_for(mbps):
    frac = math.log10(max(mbps, 0.1) + 1) / math.log10(1001)
    return start + sweep * min(frac, 1.0)
d.arc([cx - r, cy - r, cx + r, cy + r], start=start, end=start + sweep,
      fill=(52, 72, 110), width=26)
d.arc([cx - r, cy - r, cx + r, cy + r], start=start, end=angle_for(down_mbps),
      fill=purple, width=26)
for tick in (0, 10, 50, 100, 250, 500, 1000):
    ang = math.radians(angle_for(tick))
    x1, y1 = cx + (r - 30) * math.cos(ang), cy + (r - 30) * math.sin(ang)
    x2, y2 = cx + (r - 46) * math.cos(ang), cy + (r - 46) * math.sin(ang)
    d.line([(x1, y1), (x2, y2)], fill=muted, width=3)
    label = str(tick)
    lw = d.textlength(label, font=_font(20))
    lx, ly = cx + (r - 78) * math.cos(ang), cy + (r - 78) * math.sin(ang)
    d.text((lx - lw / 2, ly - 12), label, font=_font(20), fill=muted)
ang = math.radians(angle_for(down_mbps))
d.line([(cx, cy), (cx + (r - 58) * math.cos(ang), cy + (r - 58) * math.sin(ang))],
       fill=white, width=6)
d.ellipse([cx - 13, cy - 13, cx + 13, cy + 13], fill=white)
down_text = f"{down_mbps:.1f}"
dw = d.textlength(down_text, font=_font(72, bold=True))
d.text((cx - dw / 2, cy + 44), down_text, font=_font(72, bold=True), fill=white)
unit = "Mbps DOWNLOAD"
uw = d.textlength(unit, font=_font(22, bold=True))
d.text((cx - uw / 2, cy + 128), unit, font=_font(22, bold=True), fill=purple)

x = 620
rows = [("DOWNLOAD", f"{down_mbps:.2f}", "Mbps", purple),
        ("UPLOAD", f"{up_mbps:.2f}", "Mbps", teal),
        ("PING", f"{ping:.0f}", "ms", amber),
        ("JITTER", f"{jitter:.0f}", "ms", amber)]
y = 176
for label, value, unit, color in rows:
    d.rounded_rectangle([x, y, x + 524, y + 84], radius=14,
                        fill=(255, 255, 255, 14), outline=(120, 160, 220, 60))
    d.ellipse([x + 26, y + 32, x + 46, y + 52], fill=color)
    d.text((x + 64, y + 28), label, font=_font(24, bold=True), fill=muted)
    vw = d.textlength(value, font=_font(46, bold=True))
    d.text((x + 524 - 96 - vw, y + 16), value, font=_font(46, bold=True), fill=white)
    d.text((x + 524 - 84, y + 38), unit, font=_font(22), fill=muted)
    y += 100

footer = "  ·  ".join(part for part in [
    isp or as_info, as_info if isp and as_info else "",
    external_ip, cc_code, "Server: Cloudflare (speed.cloudflare.com)"] if part)
d.text((56, H - 48), footer, font=_font(21), fill=muted)
img.save(path, "PNG")
"#;

/// Plugin descriptor with the real backend. `Run` measures on a
/// blocking thread and edits the text result (Python's
/// photo-failure fallback; see module docs for the photo path).
pub struct SpeednextPlugin {
    backend: SpeedBackend,
    store: SpeedStore,
}

impl Default for SpeednextPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl SpeednextPlugin {
    pub fn new() -> Self {
        Self {
            backend: SpeedBackend::default(),
            store: SpeedStore::default(),
        }
    }
    pub fn with_backend(backend: SpeedBackend, store: SpeedStore) -> Self {
        Self { backend, store }
    }
}

impl Plugin for SpeednextPlugin {
    fn name(&self) -> &'static str {
        COMMAND
    }
    fn description(&self) -> &'static str {
        description_text(true)
    }
    fn handle<'a>(&'a self, ctx: &'a CommandContext) -> BoxFuture<'a, PluginOutcome> {
        match parse_speed_command(&ctx.command.raw_args) {
            SpeedCommand::List => {
                Box::pin(async { PluginOutcome::Edit(list_message(true)) })
            }
            SpeedCommand::Clear => {
                self.store.remove();
                Box::pin(async {
                    PluginOutcome::Edit(clear_message_text(true).to_string())
                })
            }
            SpeedCommand::Update => {
                Box::pin(async {
                    PluginOutcome::Edit(update_message_text(true).to_string())
                })
            }
            SpeedCommand::ArgError | SpeedCommand::Set(None) => {
                Box::pin(async {
                    PluginOutcome::Edit(msg_arg_error_text(true).to_string())
                })
            }
            SpeedCommand::Set(Some(id)) => {
                // Python save_default_server raises on I/O error;
                // surface it in the edit instead of crashing.
                let outcome = match self.store.save(Some(&id)) {
                    Ok(()) => PluginOutcome::Edit(set_message(&id, true)),
                    Err(e) => PluginOutcome::Edit(format!(
                        "> **⚡️SPEEDTEST by Cloudflare**\n`Failed to save default server: {}`", md_escape_code(&e.to_string())
                    )),
                };
                Box::pin(async move { outcome })
            }
            SpeedCommand::Config => {
                let outcome =
                    PluginOutcome::Edit(config_message(self.store.get().as_deref(), true));
                Box::pin(async move { outcome })
            }
            SpeedCommand::Run => {
                let backend = self.backend.clone();
                crate::run_blocking(move || {
                    let (des, photo) = backend.run_with_timeout(true);
                    // No photo-send outcome yet: Python's fallback
                    // edits the text and removes the photo file.
                    if let Some(photo) = photo {
                        let _ = std::fs::remove_file(photo);
                    }
                    PluginOutcome::Edit(des)
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speednext_unit_convert_exact() {
        // Reference values produced by the Python function.
        assert_eq!(unit_convert_int(0, false), "0");
        assert_eq!(unit_convert(0.0, false), "0.0");
        assert_eq!(unit_convert_int(100, false), "800");
        assert_eq!(unit_convert_int(125, false), "1000");
        assert_eq!(unit_convert_int(125_000, false), "1000.0Kbps");
        assert_eq!(unit_convert_int(12_500_000, false), "100.0Mbps");
        assert_eq!(unit_convert(12_500_000.0, false), "100.0Mbps");
        assert_eq!(unit_convert_int(1_250_000_000, false), "10.0Gbps");
        assert_eq!(unit_convert_int(1, false), "8");
        assert_eq!(unit_convert(62.5, false), "500.0");
        assert_eq!(unit_convert_int(1000, true), "1000");
        assert_eq!(unit_convert_int(1001, true), "1.0KB");
        assert_eq!(unit_convert_int(999, true), "999");
        assert_eq!(unit_convert_int(1_234_567, true), "1.23MB");
        assert_eq!(unit_convert_int(25_000_000, true), "25.0MB");
        assert_eq!(unit_convert_int(123_456_789_012, true), "123.46GB");
    }

    #[test]
    fn speednext_stats() {
        assert_eq!(median(&[10.0, 20.0, 30.0]), 20.0);
        assert_eq!(median(&[10.0, 20.0, 30.0, 40.0]), 25.0);
        assert!((pstdev(&[10.0, 20.0, 30.0, 40.0]) - 11.180339887498949).abs() < 1e-12);
        let (ping, jitter) = ping_stats(&[10.0, 20.0, 30.0, 40.0]);
        assert_eq!(ping, 25.0);
        assert!((jitter - 11.180339887498949).abs() < 1e-12);
        assert_eq!(ping_stats(&[42.0]), (42.0, 0.0));
        assert_eq!(bandwidth(1000, 0.0), 0.0);
        assert_eq!(bandwidth(1000, 4.0), 250.0);
        assert_eq!(mbps(12_500_000.0), 100.0);
        assert!(is_connect_failure(0, 0));
        assert!(!is_connect_failure(1, 0));
    }

    #[test]
    fn speednext_ip_shaping() {
        let ip = shape_ip_info("AS12345 Example ISP", "Example ISP", "Japan", "JP");
        assert_eq!(ip.as_info, "AS12345");
        assert_eq!(ip.cc_flag, "🇯🇵");
        assert_eq!(
            ip.cc_link,
            "https://www.submarinecablemap.com/country/japan"
        );
        let hk = shape_ip_info("AS999 Foo", "Foo", "Hong Kong", "HK");
        assert_eq!(hk.cc_link, "https://www.submarinecablemap.com/country/china");
        let us = shape_ip_info("AS1 X", "X", "United States", "US");
        assert_eq!(
            us.cc_link,
            "https://www.submarinecablemap.com/country/united-states"
        );
        // Empty `as` -> whole tuple empty (Python IndexError path).
        assert_eq!(shape_ip_info("", "Foo", "Japan", "JP"), IpInfo::default());
        assert_eq!(country_flag("jp"), "🇯🇵");
        assert_eq!(
            ip_api_url("1.2.3.4"),
            "http://ip-api.com/json/1.2.3.4?fields=as,country,countryCode,isp"
        );
    }

    #[test]
    fn speednext_format_result_exact() {
        let r = SpeedResult {
            ping: 12.34,
            jitter: 1.26,
            down_bw: 12_500_000.0,
            down_bytes: 125_000_000,
            up_bw: 6_250_000.0,
            up_bytes: 62_500_000,
            external_ip: "203.0.113.7".into(),
            ip: shape_ip_info("AS12345 Example", "Example ISP", "Japan", "JP"),
            iface: "eth0".into(),
            mtu: 1500,
            rx_bytes: 1_234_567,
            tx_bytes: 999,
            timestamp: "2026-12-17 07:00:00".into(),
        };
        assert_eq!(
            format_result(&r, false),
            "> **⚡️SPEEDTEST by Cloudflare [@JP🇯🇵](https://www.submarinecablemap.com/country/japan)**\n\
             `Name``  ``Example ISP`` `[AS12345](https://bgp.tools/AS12345)\n\
             `Node``  ``Cloudflare` - `speed.cloudflare.com`\n\
             `Conn``  ``IPv4` - `eth0` - `MTU` `1500`\n\
             `Ping``  `⇔`12.3ms`` `±`1.3ms`\n\
             `Rate``  `↓`100.0Mbps`` `↑`50.0Mbps`\n\
             `Data``  `↓`125.0MB`` `↑`62.5MB`\n\
             `Stat``  `RX `1.23MB`` `TX `999`\n\
             `Time``  ``2026-12-17 07:00:00`"
        );
        // IPv6 + ISP fallback to IP.
        let mut r6 = r.clone();
        r6.external_ip = "2001:db8::1".into();
        r6.ip.isp = String::new();
        let text = format_result(&r6, false);
        assert!(text.contains("`Conn``  ``IPv6`"), "{text}");
        assert!(text.contains("``2001:db8::1``"), "{text}");
    }

    #[test]
    fn speednext_timestamp_utc() {
        assert_eq!(format_timestamp_utc(0), "1970-01-01 00:00:00");
        assert_eq!(format_timestamp_utc(1_767_225_600), "2026-01-01 00:00:00");
        assert_eq!(format_timestamp_utc(1_797_000_000), "2026-12-11 14:40:00");
    }

    #[test]
    fn speednext_subcommands() {
        assert_eq!(parse_speed_command("list"), SpeedCommand::List);
        assert_eq!(
            parse_speed_command("set 12345"),
            SpeedCommand::Set(Some("12345".into()))
        );
        assert_eq!(parse_speed_command("set"), SpeedCommand::Set(None));
        assert_eq!(parse_speed_command("clear"), SpeedCommand::Clear);
        assert_eq!(parse_speed_command("config"), SpeedCommand::Config);
        assert_eq!(parse_speed_command("update"), SpeedCommand::Update);
        assert_eq!(parse_speed_command(""), SpeedCommand::Run);
        assert_eq!(parse_speed_command("12345"), SpeedCommand::Run);
        assert_eq!(parse_speed_command("list extra"), SpeedCommand::ArgError);
        assert_eq!(parse_speed_command("foo"), SpeedCommand::ArgError);

        assert_eq!(
            list_message(false),
            "> **⚡️SPEEDTEST by Cloudflare**\n\
             `auto` - `Cloudflare` - `speed.cloudflare.com`\n\
             `8 download / 8 upload streams, automatic server selection.`"
        );
        assert_eq!(
            set_message("12345", false),
            "> **⚡️SPEEDTEST by Cloudflare**\n\
             `Default server has been set to 12345 (kept for compatibility; selection is automatic).`"
        );
        assert_eq!(
            config_message(None, false),
            "> **⚡️SPEEDTEST by Cloudflare**\n\
             `Default Server: Auto\nEngine: cloudflare-httpx\nStreams: 8 down / 8 up`"
        );
        assert_eq!(
            config_message(Some("777"), false),
            "> **⚡️SPEEDTEST by Cloudflare**\n\
             `Default Server: 777\nEngine: cloudflare-httpx\nStreams: 8 down / 8 up`"
        );
    }

    #[test]
    fn speednext_default_server_json() {
        assert_eq!(
            default_server_json(Some("12345")),
            "{\"default_server_id\": \"12345\"}"
        );
        assert_eq!(
            default_server_json(None),
            "{\"default_server_id\": null}"
        );
        assert_eq!(
            parse_default_server_json("{\"default_server_id\": \"12345\"}").as_deref(),
            Some("12345")
        );
        assert_eq!(parse_default_server_json("{\"default_server_id\": null}"), None);
        assert_eq!(parse_default_server_json("{}"), None);
        assert_eq!(parse_default_server_json("garbage"), None);
    }

    #[test]
    fn speednext_iface_and_card() {
        let route = "Iface\tDestination\tGateway\neth0\t00000000\t0101A8C0\nwlan0\t0001A8C0\t00000000\n";
        assert_eq!(default_interface(route), "eth0");
        assert_eq!(default_interface("Iface Destination\n"), "proxy");

        assert!((gauge_angle(0.0) - 153.311).abs() < 0.01);
        assert!((gauge_angle(1000.0) - 390.0).abs() < 1e-9);
        assert!((gauge_angle(100_000.0) - 390.0).abs() < 1e-9);

        let rows = card_rows(100.0, 50.25, 12.4, 1.6, false);
        assert_eq!(rows[0], ("DOWNLOAD", "100.00".to_string(), "Mbps"));
        assert_eq!(rows[1], ("UPLOAD", "50.25".to_string(), "Mbps"));
        assert_eq!(rows[2], ("PING", "12".to_string(), "ms"));
        assert_eq!(rows[3], ("JITTER", "2".to_string(), "ms"));

        assert_eq!(
            card_footer("Example ISP", "AS12345", "203.0.113.7", "JP", false),
            "Example ISP  ·  AS12345  ·  203.0.113.7  ·  JP  ·  Server: Cloudflare (speed.cloudflare.com)"
        );
        assert_eq!(
            card_footer("", "AS12345", "", "", false),
            "AS12345  ·  Server: Cloudflare (speed.cloudflare.com)"
        );
    }

    // --- Backend tests (fake curl, no network) ----------------------

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "musemaid-speednext-test-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Fake curl: answers by URL pattern, one line per URL arg —
    /// ping timings (warmup 0.500 then 0.010..), download size,
    /// upload 200, ipify IP, ip-api JSON.
    fn fake_curl(dir: &PathBuf) -> PathBuf {
        let path = dir.join("fake-curl.sh");
        std::fs::write(
            &path,
            "#!/bin/sh\n\
             n=0\n\
             for a in \"$@\"; do\n\
             case \"$a\" in\n\
             *ip-api*) printf '%s' '{\"as\":\"AS12345 Example\",\"isp\":\"Example ISP\",\"country\":\"Japan\",\"countryCode\":\"JP\"}' ;;\n\
             *ipify*) printf '203.0.113.7' ;;\n\
             *__up*) sleep 0.02; printf '200' ;;\n\
             *bytes=0*) n=$((n+1)); if [ \"$n\" = 1 ]; then echo 0.500; else echo 0.010; fi ;;\n\
             *__down*) sleep 0.02; printf '1000000' ;;\n\
             esac\n\
             done\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }
        path
    }

    fn fake_backend(dir: &PathBuf) -> SpeedBackend {
        SpeedBackend {
            proxy: None,
            curl_bin: fake_curl(dir),
            python_bin: PathBuf::from("/bin/false"),
            ca_file: None,
            down_streams: 2,
            up_streams: 2,
            down_seconds: 0.25,
            up_seconds: 0.25,
            ping_probes: 4,
            up_payload_bytes: 1000,
            result_image_path: dir.join("speedtest_result.png"),
            proc_net_route: dir.join("route"),
            sys_net_dir: dir.join("net"),
            ..SpeedBackend::default()
        }
    }

    #[test]
    fn speednext_backend_measure_fake_curl() {
        let dir = test_dir("measure");
        let backend = fake_backend(&dir);
        let m = backend.measure().unwrap();
        // Warmup discarded; all probes 10ms.
        assert_eq!(m.ping, 10.0);
        assert_eq!(m.jitter, 0.0);
        assert!(m.down_bytes > 0 && m.down_bytes % 1_000_000 == 0, "{m:?}");
        assert!(m.up_bytes > 0 && m.up_bytes % 1000 == 0, "{m:?}");
        assert!(m.down_bw > 0.0 && m.up_bw > 0.0);
        assert_eq!(m.external_ip, "203.0.113.7");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn speednext_backend_run_text_fallback_and_ip_info() {
        let dir = test_dir("run");
        std::fs::write(
            dir.join("route"),
            "Iface\tDestination\tGateway\neth9\t00000000\t0101A8C0\n",
        )
        .unwrap();
        let iface_dir = dir.join("net/eth9");
        std::fs::create_dir_all(iface_dir.join("statistics")).unwrap();
        std::fs::write(iface_dir.join("statistics/rx_bytes"), "1234567\n").unwrap();
        std::fs::write(iface_dir.join("statistics/tx_bytes"), "999\n").unwrap();
        std::fs::write(iface_dir.join("mtu"), "1500\n").unwrap();

        let backend = fake_backend(&dir);
        let ip = backend.ip_info("203.0.113.7");
        assert_eq!(ip.as_info, "AS12345");
        assert_eq!(ip.isp, "Example ISP");
        assert_eq!(ip.cc_code, "JP");

        // python_bin=/bin/false: render fails, text-only result.
        let (des, photo) = backend.run(false);
        assert_eq!(photo, None);
        assert!(des.contains("SPEEDTEST by Cloudflare [@JP🇯🇵]"), "{des}");
        assert!(des.contains("`Conn``  ``IPv4` - `eth9` - `MTU` `1500`"), "{des}");
        assert!(des.contains("`Stat``  `RX `1.23MB`` `TX `999`"), "{des}");
        assert!(des.contains("`Ping``  `⇔`10.0ms`` `±`0.0ms`"), "{des}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn speednext_backend_connect_failure() {
        let dir = test_dir("fail");
        let mut backend = fake_backend(&dir);
        backend.curl_bin = PathBuf::from("/bin/false");
        let (des, photo) = backend.run(false);
        assert_eq!(des, MSG_CONNECT_FAILURE);
        assert_eq!(photo, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn speednext_store_roundtrip() {
        let dir = test_dir("store");
        let store = SpeedStore::new(dir.join("speedtest.json"));
        assert_eq!(store.get(), None);
        store.save(Some("12345")).unwrap();
        assert_eq!(store.get().as_deref(), Some("12345"));
        assert_eq!(
            std::fs::read_to_string(dir.join("speedtest.json")).unwrap(),
            "{\"default_server_id\": \"12345\"}"
        );
        store.remove();
        assert_eq!(store.get(), None);
        store.remove(); // missing file is fine
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn speednext_unique_temp_files_never_collide() {
        let dir = test_dir("unique-temp");
        // A pre-planted symlink must never be followed: creation
        // is exclusive, so no run can be redirected onto a file
        // it does not own.
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join("victim"), dir.join("planted")).unwrap();
        let paths: Vec<PathBuf> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|t| {
                    let dir = &dir;
                    scope.spawn(move || {
                        (0..25)
                            .map(|i| {
                                let (tmp, mut file) =
                                    create_unique_temp(dir, "probe", "bin").unwrap();
                                file.write_all(format!("{t}-{i}").as_bytes()).unwrap();
                                drop(file);
                                tmp.into_path()
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            handles
                .into_iter()
                .flat_map(|h| h.join().unwrap())
                .collect()
        });
        let unique: std::collections::HashSet<&PathBuf> = paths.iter().collect();
        assert_eq!(unique.len(), paths.len(), "temp paths collided");
        for path in &paths {
            assert!(path.exists(), "{path:?}");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(path).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o600, "{path:?}");
            }
        }
        assert!(!dir.join("victim").exists(), "symlink target was created");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn speednext_render_image_concurrent_runs_isolated() {
        let dir = test_dir("render-race");
        // Fake renderer: writes its down_mbps argument into the
        // path it was given ($1=-c, $2=script, $3=path, $4=down),
        // after a delay so the two renders overlap.
        let renderer = dir.join("fake-render.sh");
        std::fs::write(
            &renderer,
            "#!/bin/sh\nsleep 0.05\nprintf '%s' \"$4\" > \"$3\"\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&renderer, std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }
        let mut backend = fake_backend(&dir);
        backend.python_bin = renderer;
        // A stale card at the fixed template path must neither
        // be returned nor touched.
        std::fs::write(&backend.result_image_path, "stale").unwrap();
        let ip = IpInfo::default();
        let (a, b) = std::thread::scope(|scope| {
            let a = scope.spawn(|| {
                backend.render_image(111.0, 1.0, 1.0, 1.0, &ip, "", "")
            });
            let b = scope.spawn(|| {
                backend.render_image(222.0, 1.0, 1.0, 1.0, &ip, "", "")
            });
            (a.join().unwrap(), b.join().unwrap())
        });
        let a = a.expect("first render");
        let b = b.expect("second render");
        assert_ne!(a, b, "concurrent renders shared a path");
        assert_ne!(a, backend.result_image_path);
        assert_ne!(b, backend.result_image_path);
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "111");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "222");
        assert_eq!(
            std::fs::read_to_string(&backend.result_image_path).unwrap(),
            "stale"
        );
        // Renderer exits 0 but writes nothing: no stale card.
        backend.python_bin = PathBuf::from("/bin/true");
        assert_eq!(
            backend.render_image(111.0, 1.0, 1.0, 1.0, &ip, "", ""),
            None
        );
        // Renderer fails: partial file is cleaned up, only the
        // two finished cards and the stale file remain.
        backend.python_bin = PathBuf::from("/bin/false");
        assert_eq!(
            backend.render_image(111.0, 1.0, 1.0, 1.0, &ip, "", ""),
            None
        );
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("speedtest_result-"))
            .collect();
        assert_eq!(leftovers.len(), 2, "{leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn speednext_store_concurrent_save_never_torn() {
        let dir = test_dir("store-race");
        let store = SpeedStore::new(dir.join("speedtest.json"));
        store.save(Some("11111")).unwrap();
        std::thread::scope(|scope| {
            for id in ["11111", "22222"] {
                let store = &store;
                scope.spawn(move || {
                    for _ in 0..50 {
                        store.save(Some(id)).unwrap();
                    }
                });
            }
            // Every read during the concurrent saves sees one
            // whole value or the other, never a torn file.
            for _ in 0..200 {
                let got = store.get();
                assert!(
                    matches!(got.as_deref(), Some("11111") | Some("22222")),
                    "{got:?}"
                );
            }
        });
        // No temp files leak from the atomic saves.
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn speednext_render_image_pil() {
        // Real PIL render when available (kix1/Muse both have it);
        // skipped where PIL is absent, matching the backend's
        // text-only degradation.
        let pil = Command::new("python3")
            .args(["-c", "import PIL"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !pil {
            return;
        }
        let dir = test_dir("render");
        let mut backend = fake_backend(&dir);
        backend.python_bin = PathBuf::from("python3");
        let ip = shape_ip_info("AS12345 Example", "Example ISP", "Japan", "JP");
        let photo = backend
            .render_image(100.0, 50.0, 12.0, 1.0, &ip, "203.0.113.7", "2026-12-17 07:00:00")
            .expect("render should succeed with PIL present");
        let bytes = std::fs::read(&photo).unwrap();
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
        // IHDR width/height: 1200x628.
        assert_eq!(u32::from_be_bytes(bytes[16..20].try_into().unwrap()), 1200);
        assert_eq!(u32::from_be_bytes(bytes[20..24].try_into().unwrap()), 628);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Live smoke against speed.cloudflare.com through whatever
    /// egress the environment provides (proxy env on the Muse
    /// VM, direct on kix1). Shortened windows; run explicitly:
    /// `cargo test -p musemaid-plugins -- --ignored speednext_live`.
    #[test]
    #[ignore]
    fn speednext_live_measure_short() {
        let dir = test_dir("live");
        let backend = SpeedBackend {
            down_streams: 2,
            up_streams: 2,
            down_seconds: 2.0,
            up_seconds: 2.0,
            ping_probes: 3,
            result_image_path: dir.join("speedtest_result.png"),
            ..SpeedBackend::default()
        };
        let m = backend.measure().expect("live measure");
        assert!(m.ping > 0.0, "{m:?}");
        assert!(m.down_bytes > 0, "{m:?}");
        assert!(m.up_bytes > 0, "{m:?}");
        assert!(!m.external_ip.is_empty(), "{m:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn speednext_english_output() {
        assert_eq!(
            description_text(true),
            "Run the speedtest script and send the result."
        );
        assert_eq!(description_text(false), DESCRIPTION);
        assert_eq!(parameters_text(true), PARAMETERS);
        assert_eq!(msg_processing_text(true), "Running the test script . . .");
        assert_eq!(msg_processing_text(false), MSG_PROCESSING);
        assert_eq!(
            msg_connect_failure_text(true),
            "Failed to connect to the speedtest API server..."
        );
        assert_eq!(msg_connect_failure_text(false), MSG_CONNECT_FAILURE);
        assert_eq!(
            msg_arg_error_text(true),
            "It looks like you entered an invalid parameter."
        );
        assert_eq!(msg_arg_error_text(false), MSG_ARG_ERROR);
        assert_eq!(clear_message_text(true), CLEAR_MESSAGE);
        assert_eq!(update_message_text(true), UPDATE_MESSAGE);
        // Card/subcommand text is English in both languages.
        assert_eq!(list_message(true), list_message(false));
        assert_eq!(set_message("777", true), set_message("777", false));
        assert_eq!(config_message(None, true), config_message(None, false));
        assert_eq!(
            card_rows(100.0, 50.25, 12.4, 1.6, true),
            card_rows(100.0, 50.25, 12.4, 1.6, false)
        );
        assert_eq!(
            card_footer("Example ISP", "AS12345", "203.0.113.7", "JP", true),
            card_footer("Example ISP", "AS12345", "203.0.113.7", "JP", false)
        );
        // Connect failure caption follows en.
        let dir = test_dir("fail-en");
        let mut backend = fake_backend(&dir);
        backend.curl_bin = PathBuf::from("/bin/false");
        let (des, photo) = backend.run(true);
        assert_eq!(des, "Failed to connect to the speedtest API server...");
        assert_eq!(photo, None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
