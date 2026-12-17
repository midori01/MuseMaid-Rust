//! Interactive fresh login for MuseMaid-Rust.
//!
//! Creates a NEW Telegram authorization (own auth key / session
//! file), coexisting with the Python MuseMaid's Pyrogram session.
//! QR login is the default; `--method phone` uses phone + code.
//! 2FA password is prompted (hidden input) when the account needs it,
//! or read once from `--password-file <path>` (or the
//! MUSEMAID_2FA_PASSWORD_FILE env var) for background runs with no tty:
//! the file is deleted right after reading. If the file does not
//! exist yet when 2FA is reached, login waits up to 10 minutes for
//! it to appear, so the password can be supplied after QR scan.
//!
//! The QR code is shown in the terminal, on
//! http://127.0.0.1:8765/ (auto-refreshing) and as a PNG at
//! ~/musemaid-deploy/login-qr.png (atomically replaced on
//! every refresh, ~25s, before the ~30s token expires; removed
//! when login ends). On the Muse VM the DC connection goes
//! through the in-process SOCKS5 -> HTTP CONNECT bridge fed by
//! the https_proxy environment, unless --proxy/--no-proxy says
//! otherwise.
//!
//! After login, test the Rust instance with its `~` prefix
//! (e.g. `-dc`); the Python instance keeps `-`.
//!
//! Usage:
//!   cargo run -p musemaid --features login --bin login -- [options]
//!
//! Credentials come from `--config <musemaid.toml|config.yml>` or
//! the MUSEMAID_API_ID / MUSEMAID_API_HASH environment variables (env wins).

use musemaid_core::{Config, ProxyKind};
use musemaid_telegram::login::{
    render_qr_terminal, run_blocking, LoginMethod, LoginOptions, Prompter,
};
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

const DEFAULT_SESSION: &str = "musemaid.session";
const DEFAULT_QR_WEB_PORT: u16 = 8765;

/// Default QR PNG location: a stable, known path the operator can
/// pick up and show the user while login runs.
fn default_qr_png() -> PathBuf {
    match std::env::var_os("HOME") {
        Some(home) if !home.is_empty() => {
            PathBuf::from(home).join("musemaid-deploy/login-qr.png")
        }
        _ => PathBuf::from("musemaid-deploy/login-qr.png"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Args {
    config: Option<PathBuf>,
    session: PathBuf,
    method: LoginMethod,
    phone: Option<String>,
    proxy: Option<String>,
    no_proxy: bool,
    qr_web: Option<u16>,
    qr_png: Option<PathBuf>,
    password_file: Option<PathBuf>,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            config: None,
            session: PathBuf::from(DEFAULT_SESSION),
            method: LoginMethod::Qr,
            phone: None,
            proxy: None,
            no_proxy: false,
            // QR on the local web page and as a PNG by default:
            // the terminal alone is easy to miss when login is
            // started for the user by someone/something else.
            qr_web: Some(DEFAULT_QR_WEB_PORT),
            qr_png: Some(default_qr_png()),
            password_file: None,
        }
    }
}

fn print_help() {
    println!(
        "login — fresh Telegram login for MuseMaid-Rust (new session,\n\
         coexists with the Python instance; QR by default)\n\
         \n\
         USAGE:\n    login [options]\n\
         \n\
         OPTIONS:\n\
         \x20   --config <path>     musemaid.toml or legacy config.yml\n\
         \x20                       (default: ./musemaid.toml if present)\n\
         \x20   --session <path>    Rust session file (default: {DEFAULT_SESSION})\n\
         \x20   --method qr|phone   login method (default: qr)\n\
         \x20   --phone <+number>   phone number for --method phone\n\
         \x20   --proxy <url>       socks5://[user:pass@]host:port, or\n\
         \x20                       http://... (bridged to SOCKS5 locally)\n\
         \x20   --no-proxy          direct connection (ignore config and\n\
         \x20                       http_proxy/https_proxy environment)\n\
         \x20   --qr-web [port]     serve the QR code at\n\
         \x20                       http://127.0.0.1:<port>/ (default {DEFAULT_QR_WEB_PORT})\n\
         \x20   --no-qr-web         do not serve the QR web page\n\
         \x20   --qr-png <path>     QR PNG file, refreshed atomically\n\
         \x20                       (default ~/musemaid-deploy/login-qr.png)\n\
         \x20   --no-qr-png         do not write the QR PNG file\n\
         \x20   --password-file <path>\n\
         \x20                       read the 2FA password from this file\n\
         \x20                       instead of prompting (background runs\n\
         \x20                       with no tty); file deleted after\n\
         \x20                       reading, waited for up to 10 min if\n\
         \x20                       absent. Env: MUSEMAID_2FA_PASSWORD_FILE\n\
         \x20   --help              this text\n\
         \n\
         Credentials: config file, or MUSEMAID_API_ID / MUSEMAID_API_HASH env\n\
         (env wins). MUSEMAID_PROXY overrides the config proxy. With no\n\
         proxy configured, the http_proxy/https_proxy environment is\n\
         bridged automatically (Muse VM egress).\n\
         \n\
         After login, test the Rust instance with -dc (prefix -);\n\
         the Python instance keeps -."
    );
}

fn parse_args(argv: &[String]) -> Result<Option<Args>, String> {
    let mut args = Args::default();
    let mut i = 0;
    let take = |i: &mut usize, flag: &str| -> Result<String, String> {
        *i += 1;
        argv.get(*i)
            .cloned()
            .ok_or_else(|| format!("{flag} requires a value"))
    };
    while i < argv.len() {
        match argv[i].as_str() {
            "--help" | "-h" => return Ok(None),
            "--config" => args.config = Some(PathBuf::from(take(&mut i, "--config")?)),
            "--session" => args.session = PathBuf::from(take(&mut i, "--session")?),
            "--method" => {
                let v = take(&mut i, "--method")?;
                args.method = LoginMethod::parse(&v)
                    .ok_or_else(|| format!("unknown --method {v:?} (qr|phone)"))?;
            }
            "--phone" => {
                args.phone = Some(take(&mut i, "--phone")?);
                args.method = LoginMethod::Phone;
            }
            "--proxy" => {
                args.proxy = Some(take(&mut i, "--proxy")?);
                args.no_proxy = false;
            }
            "--no-proxy" => {
                args.no_proxy = true;
                args.proxy = None;
            }
            "--qr-web" => {
                // Optional value: only consume the next arg if it is
                // a bare port number.
                match argv.get(i + 1).and_then(|v| v.parse::<u16>().ok()) {
                    Some(port) => {
                        args.qr_web = Some(port);
                        i += 1;
                    }
                    None => args.qr_web = Some(DEFAULT_QR_WEB_PORT),
                }
            }
            "--no-qr-web" => args.qr_web = None,
            "--qr-png" => args.qr_png = Some(PathBuf::from(take(&mut i, "--qr-png")?)),
            "--no-qr-png" => args.qr_png = None,
            "--password-file" => {
                args.password_file = Some(PathBuf::from(take(&mut i, "--password-file")?))
            }
            other => return Err(format!("unknown argument: {other} (try --help)")),
        }
        i += 1;
    }
    Ok(Some(args))
}

struct StdinPrompter {
    password_file: Option<PathBuf>,
}

/// How long to wait for the 2FA password file to appear.
const PASSWORD_FILE_WAIT_SECS: u64 = 600;

/// Read the 2FA password from `path`, deleting the file right after
/// reading (it is a credential at rest). Only the trailing newline
/// is trimmed; other whitespace may be part of the password.
fn read_password_file(path: &std::path::Path) -> std::io::Result<String> {
    let contents = std::fs::read_to_string(path)?;
    let _ = std::fs::remove_file(path);
    let trimmed = contents.strip_suffix('\n').unwrap_or(&contents);
    let trimmed = trimmed.strip_suffix('\r').unwrap_or(trimmed);
    Ok(trimmed.to_string())
}

/// Wait (up to [`PASSWORD_FILE_WAIT_SECS`]) for the password file,
/// then read+delete it. Lets the operator supply the password
/// after the QR scan, when 2FA is actually reached.
fn wait_and_read_password_file(path: &std::path::Path) -> std::io::Result<String> {
    let deadline = std::time::Instant::now()
        + std::time::Duration::from_secs(PASSWORD_FILE_WAIT_SECS);
    loop {
        match read_password_file(path) {
            Ok(pw) => return Ok(pw),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if std::time::Instant::now() >= deadline {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!(
                            "2FA password file {} did not appear within {}s",
                            path.display(),
                            PASSWORD_FILE_WAIT_SECS
                        ),
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            Err(e) => return Err(e),
        }
    }
}

impl StdinPrompter {
    fn prompt_line(&mut self, label: &str) -> std::io::Result<String> {
        print!("{label}");
        std::io::stdout().flush()?;
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line)? == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "stdin closed",
            ));
        }
        Ok(line.trim().to_string())
    }
}

impl Prompter for StdinPrompter {
    fn info(&mut self, msg: &str) {
        println!("{msg}");
        let _ = std::io::stdout().flush();
    }

    fn phone(&mut self) -> std::io::Result<String> {
        self.prompt_line("Phone number (+countrycode...): ")
    }

    fn code(&mut self) -> std::io::Result<String> {
        self.prompt_line("Login code: ")
    }

    fn password(&mut self, hint: Option<&str>) -> std::io::Result<String> {
        if let Some(path) = &self.password_file {
            println!(
                "2FA password: reading from {} (waiting up to {}s if absent; file deleted after reading)",
                path.display(),
                PASSWORD_FILE_WAIT_SECS
            );
            let _ = std::io::stdout().flush();
            return wait_and_read_password_file(path);
        }
        match hint {
            Some(hint) if !hint.is_empty() => {
                rpassword::prompt_password(format!("2FA password (hint: {hint}): "))
            }
            _ => rpassword::prompt_password("2FA password: "),
        }
    }

    fn show_qr(&mut self, url: &str, expires_in_secs: i64, generation: u32) {
        match render_qr_terminal(url) {
            Some(qr) => println!("\n{qr}"),
            None => println!("(could not render QR in terminal)"),
        }
        println!("{url}");
        println!(
            "(QR code #{generation}, expires in {expires_in_secs}s; \
             a fresh code replaces it automatically before then)"
        );
        let _ = std::io::stdout().flush();
    }
}

/// Percent-encode proxy credentials for the socks5:// URL. Only the
/// characters that would break URL parsing are encoded.
fn encode_cred(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Config proxy as a URL for the login runner: SOCKS5 is used by
/// grammers directly; HTTP CONNECT is handed over as `http://…`
/// and the runner bridges it to SOCKS5 in-process.
fn proxy_url_from_config(cfg: &Config) -> Option<String> {
    let p = cfg.proxy.as_ref()?;
    let scheme = match p.kind {
        ProxyKind::Socks5 => "socks5",
        ProxyKind::HttpConnect => "http",
    };
    let auth = match (&p.username, &p.password) {
        (Some(u), Some(pw)) => format!("{}:{}@", encode_cred(u), encode_cred(pw)),
        (Some(u), None) => format!("{}@", encode_cred(u)),
        _ => String::new(),
    };
    Some(format!("{scheme}://{auth}{}:{}", p.addr, p.port))
}

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let args = match parse_args(&argv) {
        Ok(Some(args)) => args,
        Ok(None) => {
            print_help();
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };

    let config = match &args.config {
        Some(path) => match Config::load_file(path) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("failed to load {}: {e}", path.display());
                return ExitCode::FAILURE;
            }
        },
        None => {
            let default = PathBuf::from("musemaid.toml");
            if default.exists() {
                match Config::load_file(&default) {
                    Ok(c) => c,
                    Err(e) => {
                        eprintln!("failed to load {}: {e}", default.display());
                        return ExitCode::FAILURE;
                    }
                }
            } else {
                Config::default()
            }
        }
    };

    let api_id = std::env::var("MUSEMAID_API_ID")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .or(config.api_id);
    let api_hash = std::env::var("MUSEMAID_API_HASH")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| config.api_hash.clone());
    let (api_id, api_hash) = match (api_id, api_hash) {
        (Some(id), Some(hash)) if id > 0 && id <= i32::MAX as i64 => (id as i32, hash),
        _ => {
            eprintln!(
                "api_id/api_hash not configured: pass --config <musemaid.toml|config.yml> \
                 or set MUSEMAID_API_ID and MUSEMAID_API_HASH"
            );
            return ExitCode::FAILURE;
        }
    };

    let proxy_url = if args.no_proxy {
        None
    } else {
        args.proxy
            .clone()
            .or_else(|| std::env::var("MUSEMAID_PROXY").ok().filter(|v| !v.trim().is_empty()))
            .or_else(|| proxy_url_from_config(&config))
    };

    let options = LoginOptions {
        api_id,
        api_hash,
        session_path: args.session.clone(),
        method: args.method,
        phone: args.phone.clone(),
        proxy_url,
        // Bridge https_proxy/http_proxy when nothing else is
        // configured (Muse VM egress); --no-proxy opts out.
        env_proxy_bridge: !args.no_proxy,
        qr_web_port: args.qr_web,
        qr_png_path: args.qr_png.clone(),
    };
    println!(
        "MuseMaid-Rust login: method={:?} session={}",
        options.method,
        options.session_path.display()
    );
    println!("This creates a new authorization; the Python instance is unaffected.");
    if options.method == LoginMethod::Qr {
        if let Some(port) = options.qr_web_port {
            println!("QR web page: http://127.0.0.1:{port}/");
        }
        if let Some(path) = &options.qr_png_path {
            println!("QR PNG file: {}", path.display());
        }
    }

    let password_file = args.password_file.clone().or_else(|| {
        std::env::var_os("MUSEMAID_2FA_PASSWORD_FILE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    });
    if let Some(path) = &password_file {
        println!(
            "2FA password file: {} (read once when 2FA is reached, then deleted)",
            path.display()
        );
    }
    let mut prompter = StdinPrompter { password_file };
    match run_blocking(options, &mut prompter) {
        Ok(outcome) => {
            let who = match (&outcome.first_name, &outcome.username, outcome.user_id) {
                (Some(name), Some(user), _) => format!("{name} (@{user})"),
                (Some(name), None, _) => name.clone(),
                (None, Some(user), _) => format!("@{user}"),
                (None, None, Some(id)) => format!("user {id}"),
                _ => "unknown user".to_string(),
            };
            if outcome.already_authorized {
                println!("Already logged in as {who}.");
            } else {
                println!("Logged in as {who}.");
            }
            println!("Session saved to {}", outcome.session_path.display());
            println!(
                "Next: start the Rust instance and test with -dc \
                 (Rust prefix is -)."
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("LOGIN FAILED: {e}");
            eprintln!(
                "No session was authorized. Re-run to try again \
                 (or use --method phone); the Python instance is unaffected."
            );
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn defaults_are_qr() {
        let args = parse_args(&argv(&[])).unwrap().unwrap();
        assert_eq!(args.method, LoginMethod::Qr);
        assert_eq!(args.session, PathBuf::from(DEFAULT_SESSION));
        assert_eq!(args.qr_web, Some(DEFAULT_QR_WEB_PORT));
        assert!(args.qr_png.as_ref().is_some_and(|p| p.ends_with("musemaid-deploy/login-qr.png")));
        assert!(!args.no_proxy);
    }

    #[test]
    fn parse_all_flags() {
        let args = parse_args(&argv(&[
            "--config",
            "data/config.yml",
            "--session",
            "rust.session",
            "--method",
            "phone",
            "--phone",
            "+819012345678",
            "--proxy",
            "socks5://127.0.0.1:1080",
            "--qr-web",
            "9999",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(args.config, Some(PathBuf::from("data/config.yml")));
        assert_eq!(args.session, PathBuf::from("rust.session"));
        assert_eq!(args.method, LoginMethod::Phone);
        assert_eq!(args.phone.as_deref(), Some("+819012345678"));
        assert_eq!(args.qr_web, Some(9999));
    }

    #[test]
    fn qr_web_optional_port_and_phone_implies_method() {
        let args = parse_args(&argv(&["--qr-web"])).unwrap().unwrap();
        assert_eq!(args.qr_web, Some(DEFAULT_QR_WEB_PORT));
        // A following flag is not swallowed as the port.
        let args = parse_args(&argv(&["--qr-web", "--method", "phone"]))
            .unwrap()
            .unwrap();
        assert_eq!(args.qr_web, Some(DEFAULT_QR_WEB_PORT));
        assert_eq!(args.method, LoginMethod::Phone);
        let args = parse_args(&argv(&["--phone", "+1234567"])).unwrap().unwrap();
        assert_eq!(args.method, LoginMethod::Phone);
    }

    #[test]
    fn parse_errors() {
        assert!(parse_args(&argv(&["--nope"])).is_err());
        assert!(parse_args(&argv(&["--method"])).is_err());
        assert!(parse_args(&argv(&["--method", "sms"])).is_err());
        assert!(parse_args(&argv(&["--help"])).unwrap().is_none());
    }

    #[test]
    fn opt_out_flags() {
        let args = parse_args(&argv(&["--no-qr-web", "--no-qr-png", "--no-proxy"]))
            .unwrap()
            .unwrap();
        assert_eq!(args.qr_web, None);
        assert_eq!(args.qr_png, None);
        assert!(args.no_proxy);
        let args = parse_args(&argv(&["--qr-png", "/tmp/q.png", "--proxy", "http://127.0.0.1:3128"]))
            .unwrap()
            .unwrap();
        assert_eq!(args.qr_png, Some(PathBuf::from("/tmp/q.png")));
        assert_eq!(args.proxy.as_deref(), Some("http://127.0.0.1:3128"));
        assert!(!args.no_proxy);
        // --proxy after --no-proxy re-enables proxying, and vice versa.
        let args = parse_args(&argv(&["--no-proxy", "--proxy", "socks5://127.0.0.1:1080"]))
            .unwrap()
            .unwrap();
        assert!(!args.no_proxy);
        let args = parse_args(&argv(&["--proxy", "socks5://127.0.0.1:1080", "--no-proxy"]))
            .unwrap()
            .unwrap();
        assert!(args.no_proxy);
        assert_eq!(args.proxy, None);
    }

    #[test]
    fn password_file_flag() {
        let args = parse_args(&argv(&["--password-file", "/tmp/pw.txt"]))
            .unwrap()
            .unwrap();
        assert_eq!(args.password_file, Some(PathBuf::from("/tmp/pw.txt")));
        assert!(parse_args(&argv(&["--password-file"])).is_err());
        let args = parse_args(&argv(&[])).unwrap().unwrap();
        assert_eq!(args.password_file, None);
    }

    #[test]
    fn password_file_read_trims_newline_and_deletes() {
        let dir = std::env::temp_dir().join(format!("musemaid-pw-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pw.txt");
        std::fs::write(&path, "s3cret pass \r\n").unwrap();
        assert_eq!(read_password_file(&path).unwrap(), "s3cret pass ");
        assert!(!path.exists(), "password file must be deleted after reading");
        // No trailing newline: password kept verbatim.
        std::fs::write(&path, "plain").unwrap();
        assert_eq!(wait_and_read_password_file(&path).unwrap(), "plain");
        assert!(!path.exists());
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn proxy_url_building() {
        let cfg = Config::from_toml_str(
            "api_id = 1\napi_hash = \"h\"\n[proxy]\nkind = \"socks5\"\n\
             addr = \"127.0.0.1\"\nport = 1080\nusername = \"u@x\"\npassword = \"p:ss\"\n",
        )
        .unwrap();
        assert_eq!(
            proxy_url_from_config(&cfg).as_deref(),
            Some("socks5://u%40x:p%3Ass@127.0.0.1:1080")
        );
        // HTTP CONNECT config is passed through as http:// and
        // bridged to SOCKS5 by the login runner.
        let cfg = Config::from_toml_str(
            "[proxy]\nkind = \"http\"\naddr = \"127.0.0.1\"\nport = 1080\n",
        )
        .unwrap();
        assert_eq!(
            proxy_url_from_config(&cfg).as_deref(),
            Some("http://127.0.0.1:1080")
        );
        assert_eq!(proxy_url_from_config(&Config::default()), None);
    }
}
