use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use chrono::DateTime;
use futures_util::future::join_all;
use tokio::time::{sleep, timeout};

use super::ip::{self, Info};
use crate::context::Ctx;
use crate::markdown::{self, escape, escape_code, escape_url};
use crate::util::{curl, now_unix, output, run as run_program, TempPath};

const SERVER: &str = "https://speed.cloudflare.com";
const STREAMS: usize = 8;
const PHASE: Duration = Duration::from_secs(10);
const PROBES: usize = 10;
const UPLOAD_BYTES: usize = 2_000_000;
const RENDER: &str = include_str!("speedtest.py");

pub async fn run(ctx: &Ctx) -> Result<()> {
    ctx.edit("Running the test script . . .").await?;
    let result = timeout(Duration::from_secs(120), measure()).await.context("timed out")??;
    let info = ip::lookup("").await.ok().flatten().unwrap_or_default();
    let time = DateTime::from_timestamp(now_unix(), 0).context("clock out of range")?;
    let time = time.format("%Y-%m-%d %H:%M:%S").to_string();
    let caption = caption(&result, &info, &Interface::default_route(), &time);

    let card = async {
        let image = render(&result, &info, &time).await?;
        let photo = ctx.app.upload("speedtest.png", &image).await?;
        ctx.send_reply(markdown::message(&caption).photo(photo)).await
    };
    if let Err(e) = card.await {
        eprintln!("musemaid: s: cannot send the card: {e:#}");
        return ctx.edit(&caption).await;
    }
    ctx.delete_answer().await
}

struct Measurement {
    ping_ms: f64,
    jitter_ms: f64,
    down: Transfer,
    up: Transfer,
}

struct Transfer {
    bytes: u64,
    seconds: f64,
}

impl Transfer {
    fn bits_per_second(&self) -> f64 {
        self.bytes as f64 * 8.0 / self.seconds
    }
}

async fn measure() -> Result<Measurement> {
    let mut command = curl();
    command.args(["-f", "-m", "40"]);
    for _ in 0..=PROBES {
        command.args(["-o", "/dev/null", "-w", "%{time_total}\n", &format!("{SERVER}/__down?bytes=0")]);
    }
    let times = String::from_utf8(output(&mut command).await?)?;
    // The first request also sets up the connection.
    let times: Vec<f64> = times.lines().skip(1).flat_map(str::parse).map(|seconds: f64| seconds * 1000.0).collect();
    let (ping_ms, jitter_ms) = median_and_deviation(times).context("no ping results")?;

    let down = transfer(|left| async move {
        let limit = left.as_secs_f64().max(0.05).to_string();
        let args = ["-f", "-m", &limit, "-o", "/dev/null", "-w", "%{size_download}"];
        let url = format!("{SERVER}/__down?bytes=25000000");
        // Running into the time limit is expected; what arrived counts.
        let result = curl().args(args).arg(url).output().await?;
        let bytes = String::from_utf8(result.stdout)?.parse()?;
        ensure!(bytes > 0, "download failed");
        Ok(bytes)
    })
    .await;
    let payload = TempPath::new(".bin");
    std::fs::write(&*payload, vec![0; UPLOAD_BYTES])?;
    let data = format!("@{}", payload.display());
    let up = transfer(|_| async {
        output(curl().args(["-f", "-m", "30", "-o", "/dev/null", "--data-binary", &data, &format!("{SERVER}/__up")])).await?;
        Ok(UPLOAD_BYTES as u64)
    })
    .await;
    ensure!(down.bytes > 0 || up.bytes > 0, "cannot connect to the speedtest server");
    Ok(Measurement { ping_ms, jitter_ms, down, up })
}

/// Repeat a request on parallel streams for the length of a phase. It gets the
/// time left and returns the bytes it moved.
async fn transfer<F, R>(request: F) -> Transfer
where
    F: Fn(Duration) -> R,
    R: std::future::Future<Output = Result<u64>>,
{
    let start = Instant::now();
    let stream = || async {
        let mut bytes = 0;
        while let Some(left) = PHASE.checked_sub(start.elapsed()).filter(|left| !left.is_zero()) {
            match request(left).await {
                Ok(moved) => bytes += moved,
                Err(_) => sleep(Duration::from_millis(200)).await,
            }
        }
        bytes
    };
    let bytes = join_all((0..STREAMS).map(|_| stream())).await.iter().sum();
    Transfer { bytes, seconds: start.elapsed().as_secs_f64() }
}

fn median_and_deviation(mut values: Vec<f64>) -> Option<(f64, f64)> {
    values.sort_by(f64::total_cmp);
    let count = values.len();
    let median = (values.get(count / 2)? + values[(count - 1) / 2]) / 2.0;
    let mean = values.iter().sum::<f64>() / count as f64;
    let variance = values.iter().map(|value| (value - mean).powi(2)).sum::<f64>() / count as f64;
    Some((median, variance.sqrt()))
}

#[derive(Default)]
struct Interface {
    name: String,
    mtu: u64,
    rx: u64,
    tx: u64,
}

impl Interface {
    fn default_route() -> Self {
        let routes = std::fs::read_to_string("/proc/net/route").unwrap_or_default();
        let is_default = |line: &&str| line.split_whitespace().nth(1) == Some("00000000");
        let Some(name) = routes.lines().find(is_default).and_then(|line| line.split_whitespace().next()) else {
            return Self { name: "proxy".into(), ..Self::default() };
        };
        let read = |file: &str| {
            let value = std::fs::read_to_string(Path::new("/sys/class/net").join(name).join(file));
            value.ok().and_then(|value| value.trim().parse().ok()).unwrap_or(0)
        };
        Self {
            name: name.into(),
            mtu: read("mtu"),
            rx: read("statistics/rx_bytes"),
            tx: read("statistics/tx_bytes"),
        }
    }
}

fn scaled(mut value: f64, unit: &str) -> String {
    for prefix in ["", "K", "M", "G"] {
        if value < 1000.0 {
            return format!("{value:.2}{prefix}{unit}");
        }
        value /= 1000.0;
    }
    format!("{value:.2}T{unit}")
}

fn caption(result: &Measurement, info: &Info, interface: &Interface, time: &str) -> String {
    let flag: String = info.country_code.chars().filter_map(|c| char::from_u32(0x1F1A5 + c as u32)).collect();
    let country = match info.country.as_str() {
        "Hong Kong" | "Macao" | "Macau" => "china".into(),
        country => country.to_lowercase().replace(' ', "-"),
    };
    let asn = info.r#as.split_whitespace().next().unwrap_or_default();
    let name = if info.isp.is_empty() { &info.query } else { &info.isp };
    format!(
        "> **⚡️SPEEDTEST by Cloudflare [@{}{flag}](https://www.submarinecablemap.com/country/{})**\n\
         `Name``  ``{}`` `[{}](https://bgp.tools/{})\n\
         `Node``  ``Cloudflare` - `speed.cloudflare.com`\n\
         `Conn``  ``{}` - `{}` - `MTU` `{}`\n\
         `Ping``  `⇔`{:.1}ms`` `±`{:.1}ms`\n\
         `Rate``  `↓`{}`` `↑`{}`\n\
         `Data``  `↓`{}`` `↑`{}`\n\
         `Stat``  `RX `{}`` `TX `{}`\n\
         `Time``  ``{time}`",
        escape(&info.country_code),
        escape_url(&country),
        escape_code(name),
        escape(asn),
        escape_url(asn),
        if info.query.contains(':') { "IPv6" } else { "IPv4" },
        escape_code(&interface.name),
        interface.mtu,
        result.ping_ms,
        result.jitter_ms,
        scaled(result.down.bits_per_second(), "bps"),
        scaled(result.up.bits_per_second(), "bps"),
        scaled(result.down.bytes as f64, "B"),
        scaled(result.up.bytes as f64, "B"),
        scaled(interface.rx as f64, "B"),
        scaled(interface.tx as f64, "B"),
    )
}

async fn render(result: &Measurement, info: &Info, time: &str) -> Result<Vec<u8>> {
    let image = TempPath::new(".png");
    let path = image.to_string_lossy();
    let numbers = [
        result.down.bits_per_second() / 1e6,
        result.up.bits_per_second() / 1e6,
        result.ping_ms,
        result.jitter_ms,
    ]
    .map(|number| number.to_string());
    let asn = info.r#as.split_whitespace().next().unwrap_or_default();
    let mut footer = vec![info.isp.as_str(), asn, &info.query, &info.country_code];
    footer.push("Server: Cloudflare (speed.cloudflare.com)");
    footer.retain(|part| !part.is_empty());
    let footer = footer.join("  ·  ");
    let mut args = vec!["-c", RENDER, &path];
    args.extend(numbers.iter().map(String::as_str));
    args.extend([time, &footer]);
    run_program(60, "python3", &args).await?;
    Ok(std::fs::read(&*image)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statistics() {
        assert_eq!(median_and_deviation(vec![3.0, 1.0]), Some((2.0, 1.0)));
        assert_eq!(median_and_deviation(vec![9.0, 5.0, 5.0]).unwrap().0, 5.0);
        assert_eq!(median_and_deviation(Vec::new()), None);
        assert_eq!([scaled(999.0, "B"), scaled(1500.0, "B"), scaled(2.5e12, "bps")], ["999.00B", "1.50KB", "2.50Tbps"]);
    }

    #[test]
    fn caption_text() {
        let transfer = |bytes| Transfer { bytes, seconds: 10.0 };
        let result = Measurement { ping_ms: 1.25, jitter_ms: 0.5, down: transfer(1_000_000_000), up: transfer(0) };
        let info = Info { country: "Hong Kong".into(), country_code: "HK".into(), isp: "a`b".into(), ..Info::default() };
        let interface = Interface { name: "eth0".into(), mtu: 1500, ..Interface::default() };
        let (text, _) = markdown::parse(&caption(&result, &info, &interface, "now"));
        assert!(text.contains("SPEEDTEST by Cloudflare @HK🇭🇰\nName  a`b"), "{text}");
        assert!(text.contains("\nConn  IPv4 - eth0 - MTU 1500\n"), "{text}");
        assert!(text.contains("\nRate  ↓800.00Mbps ↑0.00bps\nData  ↓1.00GB ↑0.00B\n"), "{text}");
    }
}
