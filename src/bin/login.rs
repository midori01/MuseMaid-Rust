use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{bail, ensure, Context, Result};
use musemaid::config::Config;
use musemaid::login::{self, Method, Options};

const DEFAULT_QR_PORT: u16 = 8765;

const HELP: &str = "\
Log MuseMaid-Rust in to Telegram, creating a new session

Usage: login [options]

  --config <path>         musemaid.toml or a legacy config.yml (default:
                          ./musemaid.toml, else ~/musemaid/data/config.yml)
  --session <path>        session file (default: musemaid.session)
  --method qr|phone       login method (default: qr)
  --phone <+number>       phone number; implies --method phone
  --proxy <url>           socks5:// or http://[user:pass@]host:port
  --no-proxy              connect directly, ignoring config and environment
  --qr-web [port]         show the QR code on http://127.0.0.1:<port>/
                          (default: 8765)
  --no-qr-web             no web page
  --qr-png <path>         also write the QR code to this file (default:
                          ~/musemaid-deploy/login-qr.png)
  --no-qr-png             no PNG
  --password-file <path>  read the 2FA password from this file, which is then
                          deleted; waits up to 10 minutes for it to appear.
                          Also MUSEMAID_2FA_PASSWORD_FILE
  --help                  print this text

MUSEMAID_API_ID, MUSEMAID_API_HASH and MUSEMAID_PROXY override the config.
Without a configured proxy, https_proxy and http_proxy are used.";

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.trim().is_empty())
}

fn run() -> Result<()> {
    let home = PathBuf::from(env("HOME").unwrap_or_default());
    let mut config_path = None;
    let mut proxy = None;
    let mut options = Options {
        api_id: 0,
        api_hash: String::new(),
        session: "musemaid.session".into(),
        method: Method::Qr,
        phone: None,
        proxy: None,
        direct: false,
        qr_port: Some(DEFAULT_QR_PORT),
        qr_png: Some(home.join("musemaid-deploy/login-qr.png")),
        password_file: env("MUSEMAID_2FA_PASSWORD_FILE").map(PathBuf::from),
    };
    let mut argv = std::env::args().skip(1).peekable();
    while let Some(arg) = argv.next() {
        if arg == "--qr-web" {
            let port = argv.next_if(|value| value.parse::<u16>().is_ok()).and_then(|port| port.parse().ok());
            options.qr_port = port.or(Some(DEFAULT_QR_PORT));
            continue;
        }
        let mut value = || argv.next().with_context(|| format!("{arg} requires a value"));
        match arg.as_str() {
            "--config" => config_path = Some(PathBuf::from(value()?)),
            "--session" => options.session = value()?.into(),
            "--method" => {
                options.method = match value()?.as_str() {
                    "qr" => Method::Qr,
                    "phone" | "code" => Method::Phone,
                    other => bail!("unknown method {other:?} (qr or phone)"),
                }
            }
            "--phone" => {
                options.phone = Some(value()?);
                options.method = Method::Phone;
            }
            "--proxy" => {
                proxy = Some(value()?);
                options.direct = false;
            }
            "--no-proxy" => options.direct = true,
            "--no-qr-web" => options.qr_port = None,
            "--qr-png" => options.qr_png = Some(value()?.into()),
            "--no-qr-png" => options.qr_png = None,
            "--password-file" => options.password_file = Some(value()?.into()),
            "--help" | "-h" => {
                println!("{HELP}");
                return Ok(());
            }
            _ => bail!("unknown argument: {arg} (try --help)"),
        }
    }
    let (config, _) = Config::load(config_path.as_deref())?;
    ensure!(config.has_credentials(), "api_id and api_hash are not configured (see --help)");
    options.proxy = proxy.or(env("MUSEMAID_PROXY")).or(config.proxy.as_ref().map(|proxy| proxy.url()));
    options.api_id = config.api_id;
    options.api_hash = config.api_hash;
    let session = options.session.clone();
    let who = tokio::runtime::Runtime::new()?.block_on(login::run(options))?;
    println!("Logged in as {who}.\nSession saved to {}", session.display());
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("LOGIN FAILED: {e:#}");
            ExitCode::FAILURE
        }
    }
}
