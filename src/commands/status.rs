use std::time::{Duration, Instant};

use anyhow::Result;
use grammers_client::peer::Peer;
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};

use crate::context::Ctx;
use crate::markdown::escape_code;
use crate::util::shell;

pub fn hostname() -> String {
    read("/proc/sys/kernel/hostname").trim().to_string()
}

fn read(path: &str) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

pub async fn sysinfo(ctx: &Ctx) -> Result<()> {
    ctx.edit("Loading system information...").await?;
    let info = shell(
        "if command -v fastfetch >/dev/null; then
             exec fastfetch --config none --logo none --pipe --structure title:separator:os:kernel:uptime:loadavg:packages:initsystem:shell:locale:processes:memory:swap:disk:netio
         elif command -v neofetch >/dev/null; then
             exec neofetch --config none --stdout
         fi
         echo 'Could not find fastfetch or neofetch, please install one of them.'",
    )
    .await?;
    ctx.edit(&format!("`{}`", escape_code(&info))).await
}

/// CPU ticks: `(busy, total)` of the machine and used by this process.
fn cpu_ticks() -> (u64, u64, u64) {
    let stat = read("/proc/stat");
    // user nice system idle iowait irq softirq steal
    let ticks: Vec<u64> =
        stat.lines().next().unwrap_or_default().split_whitespace().skip(1).take(8).flat_map(str::parse).collect();
    let total = ticks.iter().sum();
    let idle: u64 = ticks.iter().skip(3).take(2).sum();
    // The process name may contain spaces; utime and stime are fields 14 and 15.
    let own = read("/proc/self/stat");
    let own = own.rsplit(')').next().unwrap_or_default().split_whitespace().skip(11).take(2);
    (total - idle, total, own.flat_map(str::parse::<u64>).sum())
}

/// A `kB` field of /proc/meminfo or /proc/self/status.
fn kib(text: &str, field: &str) -> f64 {
    let line = text.lines().find_map(|line| line.strip_prefix(field)?.strip_prefix(':'));
    line.and_then(|value| value.split_whitespace().next()?.parse().ok()).unwrap_or(0.0)
}

fn percent(part: f64, whole: f64) -> f64 {
    if whole > 0.0 { part / whole * 100.0 } else { 0.0 }
}

pub async fn status(ctx: &Ctx) -> Result<()> {
    let before = cpu_ticks();
    sleep(Duration::from_millis(200)).await;
    let after = cpu_ticks();
    let total = after.1.saturating_sub(before.1) as f64;
    let cpu = percent(after.0.saturating_sub(before.0) as f64, total);
    let own_cpu = percent(after.2.saturating_sub(before.2) as f64, total);

    let memory = read("/proc/meminfo");
    let (ram, swap) = (kib(&memory, "MemTotal"), kib(&memory, "SwapTotal"));
    let ram_used = percent(ram - kib(&memory, "MemAvailable"), ram);
    let swap_used = percent(swap - kib(&memory, "SwapFree"), swap);
    let own_ram = kib(&read("/proc/self/status"), "VmRSS");
    let own_ram_used = percent(own_ram, ram);
    let own_mib = own_ram / 1024.0;

    let minutes = ctx.app.started.elapsed().as_secs() / 60;
    ctx.edit(&format!(
        "**MuseMaid-Rust Running Status** \nHostname: `{}` \nPlatform: `{}` \nKernel: `{}` \nRuntime: `Rust` \n\
         MTProto: `grammers 0.12` \nMuseMaid: `{}`\nCPU Usage: `{own_cpu:.2}%` / `{cpu:.1}%`\n\
         RAM Usage: `{own_ram_used:.2}%` / `{ram_used:.1}%`\nProcess Memory: `{own_mib:.1} MiB`\n\
         SWAP Usage: `{swap_used:.1}%`\nUptime: `{}d {:02}:{:02}`",
        escape_code(&hostname()),
        std::env::consts::OS,
        escape_code(read("/proc/sys/kernel/osrelease").trim()),
        crate::VERSION,
        minutes / 1440,
        minutes / 60 % 24,
        minutes % 60,
    ))
    .await
}

pub async fn stats(ctx: &Ctx) -> Result<()> {
    ctx.edit("Loading...").await?;
    let [mut all, mut private, mut group, mut supergroup, mut channel, mut bot] = [0; 6];
    let mut dialogs = ctx.client().iter_dialogs();
    while let Some(dialog) = dialogs.next().await? {
        all += 1;
        match dialog.peer() {
            Peer::User(user) if user.is_bot() => bot += 1,
            Peer::User(_) => private += 1,
            Peer::Group(chat) if chat.is_megagroup() => supergroup += 1,
            Peer::Group(_) => group += 1,
            Peer::Channel(_) => channel += 1,
            Peer::Community(_) => {}
        }
    }
    ctx.edit(&format!(
        "**Conversations Status** \nTotal: `{all}` \nPM: `{private}` \nGroup: `{group}` \nSuperGroup: `{supergroup}` \n\
         Channel: `{channel}` \nBot: `{bot}`"
    ))
    .await
}

/// TCP connect time: ICMP needs privileges the service does not have.
pub async fn pingdc(ctx: &Ctx) -> Result<()> {
    let mut lines = Vec::new();
    for (name, ip) in [
        ("🇺🇸DC1(Miami,FL,US)", "149.154.175.50"),
        ("🇳🇱DC2(Amsterdam,NL)", "149.154.167.51"),
        ("🇺🇸DC3(Miami,FL,US)", "149.154.175.100"),
        ("🇳🇱DC4(Amsterdam,NL)", "149.154.167.91"),
        ("🇸🇬DC5(Singapore,SG)", "91.108.56.130"),
    ] {
        let start = Instant::now();
        let result = timeout(Duration::from_secs(2), TcpStream::connect((ip, 443))).await;
        let time = match result {
            Ok(Ok(_)) => format!("{:.1}ms", start.elapsed().as_secs_f64() * 1000.0),
            _ => "unreachable".into(),
        };
        lines.push(format!("{name}: `{time}`"));
    }
    ctx.edit(&lines.join("\n")).await
}

pub async fn ping(ctx: &Ctx) -> Result<()> {
    let start = Instant::now();
    ctx.client().invoke(&grammers_client::tl::functions::Ping { ping_id: 0 }).await?;
    let ping = start.elapsed().as_secs_f64() * 1000.0;
    let start = Instant::now();
    ctx.edit("Pong!").await?;
    let message = start.elapsed().as_secs_f64() * 1000.0;
    ctx.edit(&format!("Pong!| PING: {ping:.1}ms | MSG: {message:.1}ms")).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_fields() {
        let text = "MemTotal:       2048 kB\nMemAvailable:   512 kB\n";
        assert_eq!((kib(text, "MemTotal"), kib(text, "MemAvailable"), kib(text, "Mem")), (2048.0, 512.0, 0.0));
        assert_eq!((percent(1.0, 4.0), percent(1.0, 0.0)), (25.0, 0.0));
    }
}
