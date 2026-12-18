//! `status.py`: `-sysinfo`, `-status`, `-stats`, `-pingdc`, `-ping`,
//! plus its Windows-neofetch helpers (`wmic`, `get_uptime`,
//! `readable`, `get_ram`, `partitions`, `neofetch_win`) and the
//! `common/status.py` data gathering behind `-status`.
//!
//! System info is gathered from `/proc` + std where feasible
//! (hostname, kernel release, CPU/RAM/swap percentages, process
//! CPU/RAM). `python_version`/`pyrogram_version` have no Rust
//! equivalent; the caller supplies the strings to display (the
//! transport will pass the Rust/grammers versions at cutover — a
//! deliberate, visible divergence in those two lines only).

use super::{py_float, py_round, Action, CommandSpec, Lang};
use musemaid_core::markdown::{escape_code as md_escape_code, escape_html};
use std::time::Duration;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec { name: "sysinfo", description_key: "sysinfo_des", parameters: None, outgoing: false, need_admin: false },
    CommandSpec { name: "status", description_key: "status_des", parameters: None, outgoing: false, need_admin: false },
    CommandSpec { name: "stats", description_key: "stats_des", parameters: None, outgoing: false, need_admin: false },
    CommandSpec { name: "pingdc", description_key: "pingdc_des", parameters: None, outgoing: false, need_admin: false },
    CommandSpec { name: "ping", description_key: "ping_des", parameters: None, outgoing: false, need_admin: false },
];

/// `DCs` in status.py: DC id → IP pinged by `-pingdc`.
pub const DC_IPS: [(u8, &str); 5] = [
    (1, "149.154.175.50"),
    (2, "149.154.167.51"),
    (3, "149.154.175.100"),
    (4, "149.154.167.91"),
    (5, "91.108.56.130"),
];

pub const FASTFETCH_CMD: &str = "fastfetch --config none --logo none --pipe \
    --structure title:separator:os:kernel:uptime:loadavg:packages:initsystem:shell:locale:processes:memory:swap:disk:netio";
pub const NEOFETCH_CMD: &str = "neofetch --config none --stdout";

// ---------------------------------------------------------------- sysinfo

/// What `-sysinfo` should do, in Python's exact precedence:
/// fastfetch > Windows neofetch > neofetch > not-found text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SysinfoPlan {
    /// Run the shell command, then edit to `` `{result}` ``.
    RunCommand(&'static str),
    /// Windows: edit to `neofetch_win()` with HTML parse mode.
    WindowsNeofetch,
    /// Edit to `` `{sysinfo_not_found}` `` (still backtick-wrapped).
    NotFound,
}

/// `platform` is Python `sys.platform` (`"linux"`, `"win32"`, …).
pub fn sysinfo_plan(has_fastfetch: bool, platform: &str, has_neofetch: bool) -> SysinfoPlan {
    if has_fastfetch {
        SysinfoPlan::RunCommand(FASTFETCH_CMD)
    } else if platform == "win32" {
        SysinfoPlan::WindowsNeofetch
    } else if has_neofetch {
        SysinfoPlan::RunCommand(NEOFETCH_CMD)
    } else {
        SysinfoPlan::NotFound
    }
}

/// Actions before the command runs: the loading edit, unless
/// `Config.SILENT`. (On Windows the loading edit still happens
/// first — Python edits, then returns the HTML edit.)
pub fn sysinfo_loading(lang: Lang, silent: bool) -> Vec<Action> {
    if silent {
        Vec::new()
    } else {
        vec![Action::Edit(lang.get("sysinfo_loading").to_string())]
    }
}

/// Final edit for the command/not-found paths: `` f"`{result}`" ``.
pub fn sysinfo_result_edit(result: &str) -> Action {
    Action::Edit(format!("`{}`", md_escape_code(result)))
}

/// Is `name` on `PATH`? Python `shutil.which(name)` truthiness.
pub fn which(name: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| {
        let candidate = dir.join(name);
        candidate.is_file() && is_executable(&candidate)
    })
}

#[cfg(unix)]
fn is_executable(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(_path: &std::path::Path) -> bool {
    true
}

/// Python `sys.platform` spelling for the host OS.
pub fn python_platform() -> &'static str {
    match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        other => other, // "linux", "freebsd", … match sys.platform
    }
}

// ----------------------------------------------------------------- status

/// `common/status.py::Status` — every field already formatted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusData {
    pub version: String,
    pub run_time: String,
    pub cpu_percent: String,
    pub ram_percent: String,
    pub swap_percent: String,
    pub process_cpu_percent: String,
    pub process_ram_percent: String,
    /// Process RSS, human-readable (e.g. "14.2MiB").
    pub process_ram: String,
}

/// Host fields `-status` reads directly (not via `get_status`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostInfo {
    /// `platform.uname().node`
    pub node: String,
    /// `sys.platform`
    pub platform: String,
    /// `platform.uname().release`
    pub release: String,
    /// Runtime label — caller-supplied (e.g. "Rust").
    pub python_version: String,
    /// MTProto library label — caller-supplied (e.g. "grammers 0.12").
    pub pyrogram_version: String,
}

/// The `-status` message, byte-for-byte (note the trailing spaces
/// after the first six lines and their absence after `status_pgm`).
pub fn format_status(lang: Lang, host: &HostInfo, data: &StatusData) -> String {
    format!(
        "**{}** \n{}: `{}` \n{}: `{}` \n{}: `{}` \n{}: `{}` \n{}: `{}` \n{}: `{}`\n{}: `{}` / `{}`\n{}: `{}` / `{}`\n{}: `{} ({})`\n{}: `{}`\n{}: `{}`",
        lang.get("status_hint"),
        lang.get("status_name"), md_escape_code(&host.node),
        lang.get("status_platform"), md_escape_code(&host.platform),
        lang.get("status_release"), md_escape_code(&host.release),
        lang.get("status_python"), md_escape_code(&host.python_version),
        lang.get("status_pyrogram"), md_escape_code(&host.pyrogram_version),
        lang.get("status_pgm"), md_escape_code(&data.version),
        lang.get("status_cpu"), data.process_cpu_percent, data.cpu_percent,
        lang.get("status_ram"), data.process_ram_percent, data.ram_percent,
        lang.get("status_process_ram"), data.process_ram, data.process_ram_percent,
        lang.get("status_swap"), data.swap_percent,
        lang.get("status_uptime"), md_escape_code(&data.run_time),
    )
}

/// `human_time_duration`: split into 30-day months/days/hours/
/// minutes/seconds and substitute into `start_form`
/// (`Config.START_FORM`, default `"%m/%d %H:%M"`), in that order —
/// so a form containing e.g. `%M` inside an earlier substitution
/// would be re-replaced, exactly as Python's sequential
/// `str.replace` does.
pub fn human_time_duration(seconds: i64, start_form: &str) -> String {
    let mut rest = seconds;
    let mut parts: Vec<(&str, i64)> = Vec::new();
    for (unit, div) in [
        ("%m", 60 * 60 * 24 * 30),
        ("%d", 60 * 60 * 24),
        ("%H", 60 * 60),
        ("%M", 60),
        ("%S", 1),
    ] {
        // Python divmod floors; seconds is never negative here in
        // practice (uptime), but keep floor semantics anyway.
        let amount = rest.div_euclid(div);
        rest = rest.rem_euclid(div);
        parts.push((unit, amount));
    }
    let mut form = start_form.to_string();
    for (key, value) in parts {
        // Zero-pad clock fields (%H/%M/%S) so uptime reads
        // "0/0 00:01", not Python's unpadded "0/0 0:1".
        let rendered = if matches!(key, "%H" | "%M" | "%S") {
            format!("{value:02}")
        } else {
            value.to_string()
        };
        form = form.replace(key, &rendered);
    }
    form
}

/// Gather host info from `/proc/sys/kernel/hostname` (fallback
/// `/etc/hostname`, `$HOSTNAME`, then `"unknown"`) and
/// `/proc/sys/kernel/osrelease`.
pub fn gather_host_info(python_version: &str, pyrogram_version: &str) -> HostInfo {
    // /proc/sys/kernel/hostname is the live utsname nodename
    // (what Python uname().node returns); /etc/hostname may be an
    // empty file (as on the Muse VM) and must not win.
    let node = ["/proc/sys/kernel/hostname", "/etc/hostname"]
        .iter()
        .find_map(|path| {
            std::fs::read_to_string(path)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| std::env::var("HOSTNAME").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "unknown".to_string());
    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    HostInfo {
        node,
        platform: python_platform().to_string(),
        release,
        python_version: python_version.to_string(),
        pyrogram_version: pyrogram_version.to_string(),
    }
}

// --- /proc parsers (pure, fixture-tested) ---

/// One `/proc/stat` aggregate `cpu` line, in jiffies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CpuTimes {
    pub user: u64,
    pub nice: u64,
    pub system: u64,
    pub idle: u64,
    pub iowait: u64,
    pub irq: u64,
    pub softirq: u64,
    pub steal: u64,
}

impl CpuTimes {
    pub fn total(&self) -> u64 {
        self.user + self.nice + self.system + self.idle + self.iowait + self.irq
            + self.softirq + self.steal
    }
    /// psutil counts idle+iowait as idle.
    pub fn idle_all(&self) -> u64 {
        self.idle + self.iowait
    }
}

pub fn parse_proc_stat_cpu(text: &str) -> Option<CpuTimes> {
    let line = text.lines().find(|l| l.starts_with("cpu "))?;
    let mut it = line.split_whitespace().skip(1).map(|v| v.parse::<u64>().ok());
    Some(CpuTimes {
        user: it.next()??,
        nice: it.next()??,
        system: it.next()??,
        idle: it.next()??,
        iowait: it.next().unwrap_or(Some(0))?,
        irq: it.next().unwrap_or(Some(0))?,
        softirq: it.next().unwrap_or(Some(0))?,
        steal: it.next().unwrap_or(Some(0))?,
    })
}

/// psutil `cpu_percent()` between two samples.
pub fn cpu_percent_between(before: CpuTimes, after: CpuTimes) -> f64 {
    let total = after.total().saturating_sub(before.total()) as f64;
    if total <= 0.0 {
        return 0.0;
    }
    let idle = after.idle_all().saturating_sub(before.idle_all()) as f64;
    (total - idle) / total * 100.0
}

/// Fields of `/proc/meminfo` the status report needs (bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MemInfo {
    pub mem_total: u64,
    pub mem_available: u64,
    pub swap_total: u64,
    pub swap_free: u64,
}

pub fn parse_meminfo(text: &str) -> MemInfo {
    let mut m = MemInfo::default();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let (Some(key), Some(value)) = (parts.next(), parts.next()) else {
            continue;
        };
        let Ok(kib) = value.parse::<u64>() else { continue };
        match key {
            "MemTotal:" => m.mem_total = kib * 1024,
            "MemAvailable:" => m.mem_available = kib * 1024,
            "SwapTotal:" => m.swap_total = kib * 1024,
            "SwapFree:" => m.swap_free = kib * 1024,
            _ => {}
        }
    }
    m
}

impl MemInfo {
    /// psutil `virtual_memory().percent`:
    /// `(total - available) / total * 100`, rounded to 1 decimal.
    pub fn ram_percent(&self) -> f64 {
        if self.mem_total == 0 {
            return 0.0;
        }
        py_round(
            (self.mem_total.saturating_sub(self.mem_available)) as f64
                / self.mem_total as f64
                * 100.0,
            1,
        )
    }
    /// psutil `swap_memory().percent`, rounded to 1 decimal;
    /// 0.0 when there is no swap (psutil returns 0.0 there too).
    pub fn swap_percent(&self) -> f64 {
        if self.swap_total == 0 {
            return 0.0;
        }
        py_round(
            (self.swap_total.saturating_sub(self.swap_free)) as f64
                / self.swap_total as f64
                * 100.0,
            1,
        )
    }
}

/// `/proc/self/stat`: (utime+stime jiffies, rss bytes).
/// `page_size` is `sysconf(_SC_PAGESIZE)`, 4096 on every target
/// this runs on; passed in so the parser stays pure.
pub fn parse_self_stat(text: &str, page_size: u64) -> Option<(u64, u64)> {
    // comm (field 2) may contain spaces/parens; fields after the
    // final ')' start at field 3 (state).
    let after = text.rsplit_once(')')?.1;
    let fields: Vec<&str> = after.split_whitespace().collect();
    // fields[0]=state(3) … utime=14 → idx 11, stime=15 → 12, rss=24 → 21
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    let rss_pages: i64 = fields.get(21)?.parse().ok()?;
    Some((utime + stime, rss_pages.max(0) as u64 * page_size))
}

fn read_cpu_times() -> CpuTimes {
    std::fs::read_to_string("/proc/stat")
        .ok()
        .and_then(|t| parse_proc_stat_cpu(&t))
        .unwrap_or_default()
}

fn read_self_cpu_rss() -> (u64, u64) {
    std::fs::read_to_string("/proc/self/stat")
        .ok()
        .and_then(|t| parse_self_stat(&t, 4096))
        .unwrap_or((0, 0))
}

/// `get_status()`: sample CPU over 100ms (psutil primes
/// `cpu_percent()`, sleeps 0.1, reads again), process CPU divided
/// by logical CPU count, process RAM as RSS/total.
/// `uptime_secs` is seconds since process start (Python's
/// `static.start_time`); `version` is `musemaid_version`.
/// Jiffies are assumed USER_HZ=100 (true on Linux x86_64/aarch64).
pub fn gather_status(version: &str, uptime_secs: i64, start_form: &str) -> StatusData {
    let cpu_before = read_cpu_times();
    let (proc_before, _) = read_self_cpu_rss();
    let started = std::time::Instant::now();
    std::thread::sleep(Duration::from_millis(100));
    let elapsed = started.elapsed().as_secs_f64();
    let cpu_after = read_cpu_times();
    let (proc_after, rss) = read_self_cpu_rss();
    let mem = std::fs::read_to_string("/proc/meminfo")
        .map(|t| parse_meminfo(&t))
        .unwrap_or_default();

    let cpu_percent = cpu_percent_between(cpu_before, cpu_after);
    let logical = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1) as f64;
    // psutil process.cpu_percent(): proc jiffy delta / elapsed / hz
    // * 100, then Python divides by logical CPU count.
    let proc_cpu = if elapsed > 0.0 {
        (proc_after.saturating_sub(proc_before) as f64 / 100.0) / elapsed * 100.0
            / logical
    } else {
        0.0
    };
    let proc_ram = if mem.mem_total > 0 {
        rss as f64 / mem.mem_total as f64 * 100.0
    } else {
        0.0
    };
    StatusData {
        version: version.to_string(),
        run_time: human_time_duration(uptime_secs, start_form),
        cpu_percent: format!("{}%", py_float(py_round(cpu_percent, 1))),
        ram_percent: format!("{}%", py_float(mem.ram_percent())),
        swap_percent: format!("{}%", py_float(mem.swap_percent())),
        process_cpu_percent: format!("{proc_cpu:.2}%"),
        process_ram_percent: format!("{proc_ram:.2}%"),
        process_ram: readable(rss as f64),
    }
}

// ------------------------------------------------------------------ stats

/// pyrogram `ChatType` values `-stats` distinguishes; anything
/// else (e.g. `FORUM`) only counts toward the total, as in Python.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatKind {
    Bot,
    Private,
    Group,
    Supergroup,
    Channel,
    Other,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DialogStats {
    pub all: u64,
    pub private: u64,
    pub group: u64,
    pub supergroup: u64,
    pub channel: u64,
    pub bot: u64,
}

pub fn tally_dialogs(kinds: impl IntoIterator<Item = ChatKind>) -> DialogStats {
    let mut s = DialogStats::default();
    for kind in kinds {
        match kind {
            ChatKind::Bot => s.bot += 1,
            ChatKind::Private => s.private += 1,
            ChatKind::Group => s.group += 1,
            ChatKind::Supergroup => s.supergroup += 1,
            ChatKind::Channel => s.channel += 1,
            ChatKind::Other => {}
        }
        s.all += 1;
    }
    s
}

/// `-stats` first edits to the loading text (unconditionally —
/// no `Config.SILENT` check here), then to this report.
pub fn stats_loading(lang: Lang) -> Action {
    Action::Edit(lang.get("stats_loading").to_string())
}

pub fn format_stats(lang: Lang, s: &DialogStats) -> String {
    format!(
        "**{}** \n{}: `{}` \n{}: `{}` \n{}: `{}` \n{}: `{}` \n{}: `{}` \n{}: `{}`",
        lang.get("stats_hint"),
        lang.get("stats_dialogs"), s.all,
        lang.get("stats_private"), s.private,
        lang.get("stats_group"), s.group,
        lang.get("stats_supergroup"), s.supergroup,
        lang.get("stats_channel"), s.channel,
        lang.get("stats_bot"), s.bot,
    )
}

// ----------------------------------------------------------------- pingdc

/// Shell command Python runs per DC. `platform` is `sys.platform`.
pub fn pingdc_command(platform: &str, dc: u8) -> Option<String> {
    let ip = DC_IPS.iter().find(|(id, _)| *id == dc).map(|(_, ip)| *ip)?;
    Some(if platform == "win32" {
        format!("ping -n 1 {ip} | find \"最短\"")
    } else {
        format!("ping -c 1 {ip} | awk -F 'time=' '/time=/ {{print $2}}' | awk '{{print $1}}'")
    })
}

/// Parse one DC's ping result the way Python does.
/// Unix: the awk pipeline already reduced output to a bare number;
/// `str(float(result))`, `"0"` on `ValueError`.
/// Windows: first `= (.*?)ms` capture in the `find "最短"` output,
/// `"0"` when there is no match. Note the capture is *not*
/// float-normalised on Windows.
pub fn parse_pingdc_result(platform: &str, output: &str) -> String {
    if platform == "win32" {
        // re.findall(r"= (.*?)ms", result)
        for (i, _) in output.match_indices("= ") {
            let rest = &output[i + 2..];
            if let Some(end) = rest.find("ms") {
                return rest[..end].to_string();
            }
        }
        "0".to_string()
    } else {
        match output.trim().parse::<f64>() {
            // Python float() also accepts "inf"/"nan" spellings;
            // Rust parse accepts "inf"/"NaN" — close enough for
            // ping output, which is numeric or empty.
            Ok(v) => py_float(v),
            Err(_) => "0".to_string(),
        }
    }
}

pub fn format_pingdc(lang: Lang, data: &[String; 5]) -> String {
    format!(
        "{}: `{}ms`\n{}: `{}ms`\n{}: `{}ms`\n{}: `{}ms`\n{}: `{}ms`",
        lang.get("pingdc_1"), data[0],
        lang.get("pingdc_2"), data[1],
        lang.get("pingdc_3"), data[2],
        lang.get("pingdc_4"), data[3],
        lang.get("pingdc_5"), data[4],
    )
}

// ------------------------------------------------------------------- ping

/// Python `(end - start).microseconds / 1000`: `timedelta.
/// microseconds` is only the sub-second component, so a duration
/// over 1s wraps. Preserved deliberately.
pub fn ping_duration_ms(total_micros: u64) -> f64 {
    (total_micros % 1_000_000) as f64 / 1000.0
}

/// `-ping`: first edits to `Pong!`, then to this line.
pub const PING_FIRST_EDIT: &str = "Pong!";

pub fn format_ping(ping_ms: f64, msg_ms: f64) -> String {
    format!("Pong!| PING: {} | MSG: {}", py_float(ping_ms), py_float(msg_ms))
}

// ------------------------------------------------------- windows neofetch

pub const WMIC_NOT_FOUND: &str =
    r"WMIC.exe was not found... Make sure 'C:\Windows\System32\wbem' is added to PATH.";

/// `wmic()` output cleanup, given stdout already decoded from GBK
/// (std has no GBK codec; the Windows transport decodes). Splits on
/// `\r\r`, drops `\n` and double spaces, keeps chunks longer than
/// 2 chars. A missing wmic.exe yields the single-string error in
/// Python (not a list) — callers index `[-1]`, i.e. its last
/// character; modelled by [`wmic_missing`] returning that string
/// and [`wmic_last`] handling both shapes.
pub fn parse_wmic_output(decoded: &str) -> Vec<String> {
    decoded
        .split("\r\r")
        .map(|g| g.replace('\n', "").replace("  ", ""))
        .filter(|g| g.chars().count() > 2)
        .collect()
}

/// Python `wmic(...)` result: list, or the error string when
/// `Popen` raised `FileNotFoundError`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WmicResult {
    Lines(Vec<String>),
    NotFound,
}

/// Python `result[-1]` on either shape: last line, or the last
/// character of the error string (`.`). `None` for an empty list,
/// where Python raises `IndexError`.
pub fn wmic_last(result: &WmicResult) -> Option<String> {
    match result {
        WmicResult::Lines(lines) => lines.last().cloned(),
        WmicResult::NotFound => WMIC_NOT_FOUND.chars().last().map(|c| c.to_string()),
    }
}

/// `get_uptime()`: device uptime from a rounded second delta
/// (`round(time() - boot_time())`).
pub fn format_device_uptime(delta_secs: i64) -> String {
    let (hours_total, remainder) = (delta_secs.div_euclid(3600), delta_secs.rem_euclid(3600));
    let (minutes, seconds) = (remainder.div_euclid(60), remainder.rem_euclid(60));
    let (days, hours) = (hours_total.div_euclid(24), hours_total.rem_euclid(24));
    let include_s = |text: &str, num: i64| {
        format!("{num} {text}{}", if num == 1 { "" } else { "s" })
    };
    let (d, h, m, s) = (
        include_s("day", days),
        include_s("hour", hours),
        include_s("minute", minutes),
        include_s("second", seconds),
    );
    if days != 0 {
        format!("{d}, {h}, {m} and {s}")
    } else if hours != 0 {
        format!("{h}, {m} and {s}")
    } else if minutes != 0 {
        format!("{m} and {s}")
    } else {
        s
    }
}

/// `readable()`: bytes → `"%3.1f%s%s"` with Ki/Mi/… units.
pub fn readable(mut num: f64) -> String {
    for unit in ["", "Ki", "Mi", "Gi", "Ti", "Pi", "Ei", "Zi"] {
        if num.abs() < 1024.0 {
            return format!("{num:3.1}{unit}B");
        }
        num /= 1024.0;
    }
    format!("{num:.1}YiB")
}

/// `get_ram()`: `"{used} / {total} ({percent}%)"` with percent
/// `round(used/total*100, 2)` rendered as a Python float.
pub fn format_ram(used: u64, total: u64) -> String {
    let percent = if total == 0 {
        0.0 // Python ZeroDivisionError; deliberate divergence.
    } else {
        py_round(used as f64 / total as f64 * 100.0, 2)
    };
    format!(
        "{} / {} ({}%)",
        readable(used as f64),
        readable(total as f64),
        py_float(percent)
    )
}

/// One `disk_partitions()` entry reduced to what `partitions()`
/// prints. `usage: None` = `PermissionError`, skipped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Partition {
    pub device: String,
    pub usage: Option<(u64, u64)>, // (total, used)
}

/// `partitions()` lines: six spaces, first two chars of device
/// (e.g. `C:`), readable used/total and rounded percent.
pub fn format_partitions(parts: &[Partition]) -> Vec<String> {
    parts
        .iter()
        .filter_map(|p| {
            let (total, used) = p.usage?;
            let percent = if total == 0 {
                0.0
            } else {
                py_round(used as f64 / total as f64 * 100.0, 2)
            };
            let dev2: String = p.device.chars().take(2).collect();
            Some(format!(
                "      {dev2} {} / {} ({}%)",
                readable(used as f64),
                readable(total as f64),
                py_float(percent)
            ))
        })
        .collect()
}

/// Inputs `neofetch_win()` assembles; gathering them needs wmic /
/// psutil on Windows and stays in the transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeofetchWin {
    pub user_name: String,
    pub host_name: String,
    /// `wmic os get Caption` last line, `Microsoft ` stripped.
    pub os_caption: String,
    pub uptime: String,
    /// `"{manufacturer} ({product})"` or `"Unknown..."`.
    pub motherboard: String,
    pub cpu: String,
    pub gpu: String,
    pub ram: String,
    pub disks: Vec<String>,
}

impl NeofetchWin {
    /// Build from raw wmic results exactly as Python indexes them.
    /// `None` where Python would raise `IndexError` (empty wmic
    /// list for OS/CPU, GPU list with no entry after the header).
    pub fn from_wmic(
        user_name: String,
        host_name: String,
        os: &WmicResult,
        uptime: String,
        mboard_name: &WmicResult,
        mboard_module: &WmicResult,
        cpu: &WmicResult,
        gpu: &WmicResult,
        ram: String,
        disks: Vec<String>,
    ) -> Option<Self> {
        let os_caption = wmic_last(os)?.replace("Microsoft ", "");
        let motherboard = match (wmic_last(mboard_name), wmic_last(mboard_module)) {
            (Some(name), Some(module)) => format!("{name} ({module})"),
            _ => "Unknown...".to_string(),
        };
        let cpu = wmic_last(cpu)?;
        // gpu = [f"     {g.strip()}" for g in gpu[1:]][0].strip()
        let gpu = match gpu {
            WmicResult::Lines(lines) => lines.get(1)?.trim().to_string(),
            // Slicing the error string [1:] then [0] is its 2nd char.
            WmicResult::NotFound => WMIC_NOT_FOUND.chars().nth(1)?.to_string(),
        };
        Some(NeofetchWin {
            user_name,
            host_name,
            os_caption,
            uptime,
            motherboard,
            cpu,
            gpu,
            ram,
            disks,
        })
    }

    pub fn render(&self) -> String {
        format!(
            "<code>{}@{}\n---------\nOS: {}\nUptime: {}\nMotherboard: {}\nCPU: {}\nGPU: {}\nMemory: {}\nDisk:\n{}</code>",
            escape_html(&self.user_name),
            escape_html(&self.host_name),
            escape_html(&self.os_caption),
            escape_html(&self.uptime),
            escape_html(&self.motherboard),
            escape_html(&self.cpu),
            escape_html(&self.gpu),
            escape_html(&self.ram),
            escape_html(&self.disks.join("\n")),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sysinfo_precedence_and_loading() {
        assert_eq!(sysinfo_plan(true, "win32", true), SysinfoPlan::RunCommand(FASTFETCH_CMD));
        assert_eq!(sysinfo_plan(false, "win32", true), SysinfoPlan::WindowsNeofetch);
        assert_eq!(sysinfo_plan(false, "linux", true), SysinfoPlan::RunCommand(NEOFETCH_CMD));
        assert_eq!(sysinfo_plan(false, "linux", false), SysinfoPlan::NotFound);
        assert_eq!(
            sysinfo_loading(Lang::zh_cn(), false),
            vec![Action::Edit("加载系统信息中 . . .".into())]
        );
        assert!(sysinfo_loading(Lang::zh_cn(), true).is_empty());
        assert_eq!(sysinfo_result_edit("x"), Action::Edit("`x`".into()));
        assert!(which("sh"));
        assert!(!which("definitely-not-a-real-binary-xyz"));
    }

    #[test]
    fn status_format_exact_zh() {
        let host = HostInfo {
            node: "vm".into(),
            platform: "linux".into(),
            release: "6.1.0".into(),
            python_version: "3.12.1".into(),
            pyrogram_version: "2.0.106".into(),
        };
        let data = StatusData {
            version: "1.5.11-midori-apr25".into(),
            run_time: "0/1 02:03".into(),
            cpu_percent: "12.5%".into(),
            ram_percent: "40.0%".into(),
            swap_percent: "0.0%".into(),
            process_cpu_percent: "1.23%".into(),
            process_ram_percent: "4.56%".into(),
            process_ram: "14.2MiB".into(),
        };
        assert_eq!(
            format_status(Lang::zh_cn(), &host, &data),
            "**MuseMaid-Rust 运行状态** \n主机名: `vm` \n主机平台: `linux` \n\
             Kernel 版本: `6.1.0` \n运行时: `3.12.1` \nMTProto 版本: `2.0.106` \n\
             MuseMaid 版本: `1.5.11-midori-apr25`\nCPU 使用率: `1.23%` / `12.5%`\n\
             内存 使用率: `4.56%` / `40.0%`\n进程内存: `14.2MiB (4.56%)`\nSWAP 使用率: `0.0%`\n运行时间: `0/1 02:03`"
        );
    }

    #[test]
    fn human_duration() {
        assert_eq!(human_time_duration(0, "%m/%d %H:%M"), "0/0 00:00");
        assert_eq!(human_time_duration(61, "%m/%d %H:%M"), "0/0 00:01");
        assert_eq!(human_time_duration(90_061, "%m/%d %H:%M:%S"), "0/1 01:01:01");
        assert_eq!(human_time_duration(60 * 60 * 24 * 31, "%m/%d"), "1/1");
    }

    #[test]
    fn proc_parsers() {
        let stat = "cpu  100 0 100 800 0 0 0 0 0 0\ncpu0 50 0 50 400 0 0 0 0\n";
        let a = parse_proc_stat_cpu(stat).unwrap();
        assert_eq!(a.total(), 1000);
        let b = CpuTimes { user: 200, system: 200, idle: 1600, ..Default::default() };
        assert_eq!(cpu_percent_between(a, b), 20.0);
        let mem = parse_meminfo(
            "MemTotal:       16384000 kB\nMemAvailable:    8192000 kB\n\
             SwapTotal:       2097152 kB\nSwapFree:        2097152 kB\n",
        );
        assert_eq!(mem.ram_percent(), 50.0);
        assert_eq!(mem.swap_percent(), 0.0);
        // pid (comm with space) state ppid … utime=30 stime=10 rss=100
        let self_stat = "123 (my proc) S 1 2 3 4 5 6 7 8 9 10 30 10 0 0 20 0 1 0 5 1000000 100";
        assert_eq!(parse_self_stat(self_stat, 4096), Some((40, 409_600)));
    }

    #[test]
    fn gather_status_smoke() {
        let s = gather_status("v", 3661, "%H:%M:%S");
        assert_eq!(s.version, "v");
        assert_eq!(s.run_time, "01:01:01");
        assert!(s.cpu_percent.ends_with('%'));
        // System CPU/RAM/SWAP are 1-decimal (psutil semantics),
        // never a long unrounded float like 4.878048780487805%.
        for v in [&s.cpu_percent, &s.ram_percent, &s.swap_percent] {
            let num = v.trim_end_matches('%');
            let decimals = num.split('.').nth(1).map_or(0, |d| d.len());
            assert!(decimals <= 1, "{v}");
        }
        assert!(s.process_cpu_percent.ends_with('%'));
        let host = gather_host_info("rust", "grammers");
        assert_eq!(host.platform, python_platform());
    }

    #[test]
    fn stats_tally_and_format() {
        let s = tally_dialogs([
            ChatKind::Private,
            ChatKind::Private,
            ChatKind::Group,
            ChatKind::Supergroup,
            ChatKind::Channel,
            ChatKind::Bot,
            ChatKind::Other,
        ]);
        assert_eq!(s.all, 7);
        assert_eq!(
            format_stats(Lang::zh_cn(), &s),
            "**对话统计** \n对话总数: `7` \n您拥有的私聊数为: `2` \n\
             您拥有的普通群组数为: `1` \n您拥有的超级群组数为: `1` \n\
             您拥有的频道数为: `1` \n您激活的机器人数为: `1`"
        );
        assert_eq!(stats_loading(Lang::en()), Action::Edit("Loading...".into()));
    }

    #[test]
    fn pingdc_parse_and_format() {
        assert_eq!(parse_pingdc_result("linux", "12.345\n"), "12.345");
        assert_eq!(parse_pingdc_result("linux", "12\n"), "12.0");
        assert_eq!(parse_pingdc_result("linux", ""), "0");
        assert_eq!(
            parse_pingdc_result("win32", "最短 = 23ms，最长 = 25ms"),
            "23"
        );
        assert_eq!(parse_pingdc_result("win32", "请求超时"), "0");
        assert!(pingdc_command("linux", 5).unwrap().contains("91.108.56.130"));
        assert!(pingdc_command("win32", 1).unwrap().starts_with("ping -n 1 149.154.175.50"));
        assert_eq!(pingdc_command("linux", 9), None);
        let data: [String; 5] = ["1.0", "2.0", "3.0", "4.0", "0"].map(String::from);
        assert_eq!(
            format_pingdc(Lang::zh_cn(), &data),
            "DC1(美国-迈阿密): `1.0ms`\nDC2(荷兰-阿姆斯特丹): `2.0ms`\n\
             DC3(美国-迈阿密): `3.0ms`\nDC4(荷兰-阿姆斯特丹): `4.0ms`\nDC5(新加坡): `0ms`"
        );
    }

    #[test]
    fn ping_format_and_wrap() {
        assert_eq!(ping_duration_ms(12_345), 12.345);
        assert_eq!(ping_duration_ms(1_012_345), 12.345); // wraps, like Python
        assert_eq!(format_ping(12.345, 50.0), "Pong!| PING: 12.345 | MSG: 50.0");
    }

    #[test]
    fn windows_helpers() {
        assert_eq!(
            parse_wmic_output("Caption\r\rMicrosoft Windows 11\r\r"),
            vec!["Caption", "Microsoft Windows 11"]
        );
        assert_eq!(wmic_last(&WmicResult::NotFound).unwrap(), ".");
        assert_eq!(wmic_last(&WmicResult::Lines(vec![])), None);
        assert_eq!(format_device_uptime(0), "0 seconds");
        assert_eq!(format_device_uptime(61), "1 minute and 1 second");
        assert_eq!(format_device_uptime(3661), "1 hour, 1 minute and 1 second");
        assert_eq!(format_device_uptime(90_061), "1 day, 1 hour, 1 minute and 1 second");
        assert_eq!(readable(512.0), "512.0B");
        assert_eq!(readable(1536.0), "1.5KiB");
        assert_eq!(readable(16.0 * 1024.0 * 1024.0 * 1024.0), "16.0GiB");
        assert_eq!(
            format_ram(8 * 1024 * 1024 * 1024, 16 * 1024 * 1024 * 1024),
            "8.0GiB / 16.0GiB (50.0%)"
        );
        let parts = vec![
            Partition { device: "C:\\".into(), usage: Some((100, 25)) },
            Partition { device: "D:\\".into(), usage: None },
        ];
        assert_eq!(format_partitions(&parts), vec!["      C: 25.0B / 100.0B (25.0%)"]);
    }

    #[test]
    fn neofetch_win_assembly() {
        let lines = |v: &[&str]| WmicResult::Lines(v.iter().map(|s| s.to_string()).collect());
        let nf = NeofetchWin::from_wmic(
            "midori".into(),
            "PC".into(),
            &lines(&["Caption", "Microsoft Windows 11 Pro"]),
            "1 day, 0 hours, 0 minutes and 0 seconds".into(),
            &lines(&["Manufacturer"]),
            &lines(&["Product"]),
            &lines(&["Name", "AMD Ryzen"]),
            &lines(&["Name", "  NVIDIA RTX  "]),
            "8.0GiB / 16.0GiB (50.0%)".into(),
            vec!["      C: 25.0B / 100.0B (25.0%)".into()],
        )
        .unwrap();
        assert_eq!(
            nf.render(),
            "<code>midori@PC\n---------\nOS: Windows 11 Pro\n\
             Uptime: 1 day, 0 hours, 0 minutes and 0 seconds\n\
             Motherboard: Manufacturer (Product)\nCPU: AMD Ryzen\nGPU: NVIDIA RTX\n\
             Memory: 8.0GiB / 16.0GiB (50.0%)\nDisk:\n      C: 25.0B / 100.0B (25.0%)</code>"
        );
        // Empty motherboard list → Unknown...; empty GPU → None.
        let nf2 = NeofetchWin::from_wmic(
            "u".into(), "h".into(), &lines(&["Windows"]), "0 seconds".into(),
            &lines(&[]), &lines(&[]), &lines(&["CPU"]), &lines(&["Name", "GPU"]),
            "r".into(), vec![],
        )
        .unwrap();
        assert_eq!(nf2.motherboard, "Unknown...");
        assert!(NeofetchWin::from_wmic(
            "u".into(), "h".into(), &lines(&["Windows"]), "0 seconds".into(),
            &lines(&[]), &lines(&[]), &lines(&["CPU"]), &lines(&["Name"]),
            "r".into(), vec![],
        )
        .is_none());
    }
}
