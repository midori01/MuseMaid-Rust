//! Fresh interactive login for MuseMaid-Rust.
//!
//! The Rust version creates its **own** authorization (its own auth
//! key / session file), so it can coexist with the running Python
//! MuseMaid, which keeps its separate Pyrogram session. Two methods:
//!
//! * **QR login (default, preferred)** — `auth.exportLoginToken`
//!   polled until scanned; the `tg://login?token=…` URL is rendered
//!   as a terminal QR code, on a local web page (`--qr-web`,
//!   127.0.0.1:8765 by default in the binary) and as a PNG file
//!   (default `~/musemaid-deploy/login-qr.png`, replaced
//!   atomically on every refresh, removed when login ends) so the
//!   code can be shown to the user promptly. Tokens live ~30s; a
//!   fresh one is exported [`QR_REFRESH_MARGIN_SECS`] before expiry
//!   so the displayed code never sits expired. If the account has
//!   2FA, `SESSION_PASSWORD_NEEDED` leads to a password prompt,
//!   completed via grammers' SRP `check_password`.
//!
//! Proxy: grammers speaks SOCKS5 only. An `http://` proxy URL, or
//! (when no proxy is configured) the standard `http_proxy` /
//! `https_proxy` environment — the Muse VM egress path — is served
//! by starting the in-process SOCKS5 -> HTTP CONNECT bridge
//! ([`crate::proxy_bridge`]) on an ephemeral localhost port and
//! pointing grammers at it. Direct DC connections are only made
//! when no proxy is configured and none is in the environment (or
//! the caller disabled the env bridge).
//! * **Phone / code / 2FA** — grammers `request_login_code` +
//!   `sign_in`, with `SignInError::PasswordRequired` handled the
//!   same way.
//!
//! grammers-client 0.12 has no QR helper, so QR uses raw TL calls
//! (`tl::functions::auth::{ExportLoginToken, ImportLoginToken}`)
//! through `Client::invoke`. After a QR `LoginTokenSuccess`, the
//! steps grammers' private `complete_login` performs are replicated
//! with public API: cache the self peer and fetch update state.
//!
//! Session persistence: `grammers_session::storages::SqliteSession`
//! (SQLite file, created if absent). The sender pool persists the
//! generated auth key and home DC into it as soon as they exist, so
//! a completed login survives process exit. The file is chmod 0600.
//!
//! Nothing in this module runs at import time; the network runner is
//! only entered from the `login` binary, interactively, by the user.

use std::fmt;
use std::path::PathBuf;

// ---------------------------------------------------------------------
// Pure input parsing / state machine (unit-tested, no network)
// ---------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginMethod {
    Qr,
    Phone,
}

impl LoginMethod {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "qr" => Some(Self::Qr),
            "phone" | "code" => Some(Self::Phone),
            _ => None,
        }
    }
}

/// Normalize a phone number to `+<digits>` (E.164-ish). Accepts
/// spaces, dashes and parentheses as separators; a leading `00` is
/// treated as `+`. Returns `None` for anything implausible.
pub fn normalize_phone(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let mut digits = String::new();
    let mut plus = false;
    for (i, ch) in trimmed.chars().enumerate() {
        match ch {
            '+' if i == 0 => plus = true,
            '0'..='9' => digits.push(ch),
            ' ' | '-' | '(' | ')' | '.' => {}
            _ => return None,
        }
    }
    if !plus {
        if let Some(rest) = digits.strip_prefix("00") {
            digits = rest.to_string();
            plus = true;
        }
    }
    if !plus || !(7..=15).contains(&digits.len()) || digits.starts_with('0') {
        return None;
    }
    Some(format!("+{digits}"))
}

/// Normalize a login code: digits only (separators stripped),
/// 4–8 digits (Telegram currently sends 5).
pub fn normalize_code(raw: &str) -> Option<String> {
    let digits: String = raw.chars().filter(|c| !c.is_whitespace() && *c != '-').collect();
    if (4..=8).contains(&digits.len()) && digits.chars().all(|c| c.is_ascii_digit()) {
        Some(digits)
    } else {
        None
    }
}

/// URL-safe base64 without padding, as used in `tg://login?token=…`.
pub fn base64url_nopad(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(n >> 6) as usize & 63] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[n as usize & 63] as char);
        }
    }
    out
}

pub fn qr_login_url(token: &[u8]) -> String {
    format!("tg://login?token={}", base64url_nopad(token))
}

/// Render `url` as a terminal QR code (Unicode half-blocks, quiet
/// zone included). Returns `None` if the payload cannot be encoded.
pub fn render_qr_terminal(url: &str) -> Option<String> {
    let code = qrcode::QrCode::new(url.as_bytes()).ok()?;
    Some(
        code.render::<qrcode::render::unicode::Dense1x2>()
            .quiet_zone(true)
            .build(),
    )
}

/// Render `url` as an SVG QR code for the local web page.
pub fn render_qr_svg(url: &str) -> Option<String> {
    let code = qrcode::QrCode::new(url.as_bytes()).ok()?;
    Some(
        code.render::<qrcode::render::svg::Color>()
            .min_dimensions(320, 320)
            .quiet_zone(true)
            .build(),
    )
}

/// Pixels per QR module in the PNG (plus a 4-module quiet zone):
/// a typical login token renders ~540x540, crisp in chat clients.
pub const QR_PNG_SCALE: u32 = 12;
const QR_PNG_QUIET_MODULES: u32 = 4;

/// Render `url` as a grayscale PNG. Hand-rolled encoder (stored,
/// i.e. uncompressed, zlib blocks) so no image crate is needed;
/// the file is a few hundred KB and rewritten every ~25s, which
/// is fine.
pub fn render_qr_png(url: &str) -> Option<Vec<u8>> {
    let code = qrcode::QrCode::new(url.as_bytes()).ok()?;
    let modules = code.width() as u32;
    let side_modules = modules + 2 * QR_PNG_QUIET_MODULES;
    let side_px = side_modules * QR_PNG_SCALE;

    // Raw scanlines: filter byte 0 + one gray byte per pixel.
    let mut raw = Vec::with_capacity((side_px as usize + 1) * side_px as usize);
    for y in 0..side_px {
        raw.push(0u8);
        let my = y / QR_PNG_SCALE;
        for x in 0..side_px {
            let mx = x / QR_PNG_SCALE;
            let dark = mx >= QR_PNG_QUIET_MODULES
                && my >= QR_PNG_QUIET_MODULES
                && mx < QR_PNG_QUIET_MODULES + modules
                && my < QR_PNG_QUIET_MODULES + modules
                && code[(
                    (mx - QR_PNG_QUIET_MODULES) as usize,
                    (my - QR_PNG_QUIET_MODULES) as usize,
                )] == qrcode::Color::Dark;
            raw.push(if dark { 0 } else { 255 });
        }
    }

    let mut png = Vec::new();
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&side_px.to_be_bytes());
    ihdr.extend_from_slice(&side_px.to_be_bytes());
    ihdr.extend_from_slice(&[8, 0, 0, 0, 0]); // 8-bit grayscale
    write_png_chunk(&mut png, b"IHDR", &ihdr);
    write_png_chunk(&mut png, b"IDAT", &zlib_stored(&raw));
    write_png_chunk(&mut png, b"IEND", &[]);
    Some(png)
}

fn write_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc_data = Vec::with_capacity(4 + data.len());
    crc_data.extend_from_slice(kind);
    crc_data.extend_from_slice(data);
    out.extend_from_slice(&crc32(&crc_data).to_be_bytes());
}

/// zlib stream of stored (uncompressed) DEFLATE blocks.
fn zlib_stored(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01]; // zlib header, no/low compression
    if data.is_empty() {
        out.extend_from_slice(&[1, 0, 0, 0xff, 0xff]);
    }
    for (i, block) in data.chunks(0xffff).enumerate() {
        let last = (i + 1) * 0xffff >= data.len();
        out.push(if last { 1 } else { 0 });
        let len = block.len() as u16;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(block);
    }
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for chunk in data.chunks(5552) {
        for &byte in chunk {
            a += byte as u32;
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    (b << 16) | a
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & (0u32.wrapping_sub(crc & 1)));
        }
    }
    !crc
}

/// Atomically replace `path` with the QR PNG for `url`: write a
/// temp file in the same directory (0600 — the QR is a login
/// credential while valid), fsync, then rename over `path`, so a
/// reader never sees a half-written image.
pub fn write_qr_png_atomic(path: &std::path::Path, url: &str) -> std::io::Result<()> {
    let png = render_qr_png(url).ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "cannot encode QR PNG")
    })?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty());
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "login-qr.png".to_string());
    let tmp_name = format!(".{file_name}.tmp-{}", std::process::id());
    let tmp_path = match dir {
        Some(d) => d.join(tmp_name),
        None => PathBuf::from(tmp_name),
    };
    let write = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp_path)?;
        f.write_all(&png)?;
        f.sync_all()?;
        drop(f);
        restrict_file_permissions(&tmp_path);
        std::fs::rename(&tmp_path, path)?;
        restrict_file_permissions(path);
        Ok(())
    })();
    if write.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    write
}

/// Best-effort removal of the QR PNG (login finished / scanned):
/// a stale code must not linger where it could be re-shown.
pub fn remove_qr_png(path: &std::path::Path) {
    let _ = std::fs::remove_file(path);
}

pub(crate) fn restrict_file_permissions(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

pub const MAX_CODE_ATTEMPTS: u32 = 3;
pub const MAX_PASSWORD_ATTEMPTS: u32 = 3;
/// QR tokens live ~30s; 120 refreshes ≈ 50 minutes of waiting
/// (enough for a code relayed to the user through chat).
pub const MAX_QR_REFRESHES: u32 = 120;
/// Export a fresh QR token this many seconds *before* the current
/// one expires, so a code on screen / in the PNG is always valid.
pub const QR_REFRESH_MARGIN_SECS: i64 = 5;
/// How often to poll `exportLoginToken` for a scan.
pub const QR_POLL_INTERVAL_SECS: u64 = 2;

/// Seconds from now at which the displayed QR token should be
/// replaced: `QR_REFRESH_MARGIN_SECS` before expiry, but always at
/// least 1s out (a token already inside the margin is replaced
/// almost immediately rather than shown expired).
pub fn qr_refresh_after_secs(expires_in_secs: i64) -> i64 {
    (expires_in_secs - QR_REFRESH_MARGIN_SECS).max(1)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginState {
    Start,
    /// Phone method: code sent, waiting for the user to type it.
    AwaitingCode { attempts: u32 },
    /// QR method: token displayed, polling for a scan.
    QrWaiting { refreshes: u32 },
    /// 2FA password needed (either method).
    AwaitingPassword { attempts: u32, hint: Option<String> },
    Done,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginEvent {
    CodeRequested,
    CodeRejected,
    QrTokenIssued,
    QrExpired,
    PasswordRequired { hint: Option<String> },
    PasswordRejected { hint: Option<String> },
    Succeeded,
    Fatal(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidTransition {
    pub state: LoginState,
    pub event: LoginEvent,
}

impl fmt::Display for InvalidTransition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid login transition: {:?} on {:?}", self.state, self.event)
    }
}

impl std::error::Error for InvalidTransition {}

impl LoginState {
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Done | Self::Failed(_))
    }

    /// Pure transition function. Attempt/refresh limits turn into
    /// `Failed` rather than looping forever against Telegram's
    /// flood limits.
    pub fn transition(self, event: LoginEvent) -> std::result::Result<Self, InvalidTransition> {
        use LoginEvent as E;
        use LoginState as S;
        let next = match (&self, &event) {
            (_, E::Fatal(msg)) => S::Failed(msg.clone()),
            (S::Start, E::CodeRequested) => S::AwaitingCode { attempts: 0 },
            (S::Start, E::QrTokenIssued) => S::QrWaiting { refreshes: 0 },
            (S::Start, E::Succeeded) => S::Done, // already authorized
            (S::AwaitingCode { attempts }, E::CodeRejected) => {
                if attempts + 1 >= MAX_CODE_ATTEMPTS {
                    S::Failed(format!("login code rejected {MAX_CODE_ATTEMPTS} times"))
                } else {
                    S::AwaitingCode { attempts: attempts + 1 }
                }
            }
            (S::QrWaiting { refreshes }, E::QrExpired) => {
                if refreshes + 1 >= MAX_QR_REFRESHES {
                    S::Failed("QR login timed out (too many token refreshes)".into())
                } else {
                    S::QrWaiting { refreshes: refreshes + 1 }
                }
            }
            (S::QrWaiting { .. }, E::QrTokenIssued) => self.clone(),
            (S::AwaitingCode { .. } | S::QrWaiting { .. }, E::PasswordRequired { hint }) => {
                S::AwaitingPassword { attempts: 0, hint: hint.clone() }
            }
            (S::AwaitingPassword { attempts, .. }, E::PasswordRejected { hint }) => {
                if attempts + 1 >= MAX_PASSWORD_ATTEMPTS {
                    S::Failed(format!("2FA password rejected {MAX_PASSWORD_ATTEMPTS} times"))
                } else {
                    S::AwaitingPassword { attempts: attempts + 1, hint: hint.clone() }
                }
            }
            (
                S::AwaitingCode { .. } | S::QrWaiting { .. } | S::AwaitingPassword { .. },
                E::Succeeded,
            ) => S::Done,
            _ => return Err(InvalidTransition { state: self, event }),
        };
        Ok(next)
    }
}

// ---------------------------------------------------------------------
// Options / prompting
// ---------------------------------------------------------------------

#[derive(Clone)]
pub struct LoginOptions {
    pub api_id: i32,
    pub api_hash: String,
    /// grammers SQLite session file (created if absent). Must NOT be
    /// the Pyrogram session file.
    pub session_path: PathBuf,
    pub method: LoginMethod,
    /// Pre-filled phone for the phone method; prompted if `None`.
    pub phone: Option<String>,
    /// `socks5://[user:pass@]host:port` (used directly) or
    /// `http://[user:pass@]host:port` (served via the in-process
    /// SOCKS5 -> HTTP CONNECT bridge), if egress needs a proxy.
    pub proxy_url: Option<String>,
    /// When `proxy_url` is `None`, fall back to bridging the
    /// `http_proxy`/`https_proxy` environment (Muse VM egress).
    /// Disable only for a deliberately direct connection.
    pub env_proxy_bridge: bool,
    /// Serve the QR code on `http://127.0.0.1:<port>/` as well.
    pub qr_web_port: Option<u16>,
    /// Write the current QR code to this PNG path on every refresh
    /// (atomic replace; removed when login ends).
    pub qr_png_path: Option<PathBuf>,
}

impl fmt::Debug for LoginOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginOptions")
            .field("api_id", &self.api_id)
            .field("api_hash", &"<set>")
            .field("session_path", &self.session_path)
            .field("method", &self.method)
            .field("phone", &self.phone)
            .field("proxy_url", &self.proxy_url.as_ref().map(|_| "<set>"))
            .field("env_proxy_bridge", &self.env_proxy_bridge)
            .field("qr_web_port", &self.qr_web_port)
            .field("qr_png_path", &self.qr_png_path)
            .finish()
    }
}

/// Interactive I/O, supplied by the binary (stdin/stdout) or by tests.
pub trait Prompter {
    fn info(&mut self, msg: &str);
    fn phone(&mut self) -> std::io::Result<String>;
    fn code(&mut self) -> std::io::Result<String>;
    /// `hint` is the account's 2FA hint, if Telegram provided one.
    fn password(&mut self, hint: Option<&str>) -> std::io::Result<String>;
    /// A fresh QR token is ready to scan. `url` is the tg:// URL;
    /// `expires_in_secs` is its remaining lifetime; `generation`
    /// counts displayed codes from 1 (it increments on refresh).
    fn show_qr(&mut self, url: &str, expires_in_secs: i64, generation: u32);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginOutcome {
    pub user_id: Option<i64>,
    pub first_name: Option<String>,
    pub username: Option<String>,
    /// True when the session file was already authorized and no
    /// login flow ran.
    pub already_authorized: bool,
    pub session_path: PathBuf,
}

#[derive(Debug)]
pub enum LoginError {
    Io(std::io::Error),
    InvalidInput(String),
    /// Refusing to touch what looks like the Pyrogram session file.
    PyrogramSessionPath(PathBuf),
    Failed(String),
}

impl fmt::Display for LoginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "io error: {e}"),
            Self::InvalidInput(m) => write!(f, "invalid input: {m}"),
            Self::PyrogramSessionPath(p) => write!(
                f,
                "refusing to use {} as the Rust session: that is the Pyrogram \
                 session filename. Pick a different path (e.g. musemaid.session) \
                 so the Python instance keeps its own authorization.",
                p.display()
            ),
            Self::Failed(m) => write!(f, "login failed: {m}"),
        }
    }
}

impl std::error::Error for LoginError {}

impl From<std::io::Error> for LoginError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, LoginError>;

/// Guard rail: the Rust session must never be the Python one.
/// grammers opening a Pyrogram file would write its own tables into
/// it, and sharing one auth key makes the two clients fight.
pub fn check_session_path(path: &std::path::Path) -> Result<()> {
    if path.file_name().is_some_and(|n| n == "pagermaid.session") {
        return Err(LoginError::PyrogramSessionPath(path.to_path_buf()));
    }
    Ok(())
}

/// How the DC connection will be proxied, decided purely (the
/// runner then starts the bridge if the plan asks for one).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProxyPlan {
    /// No proxy anywhere: dial Telegram DCs directly.
    Direct,
    /// Hand this `socks5://…` URL to grammers as-is.
    Socks5(String),
    /// Start the local SOCKS5 -> HTTP CONNECT bridge to this
    /// upstream and hand grammers the bridge endpoint.
    BridgeHttp(crate::proxy_bridge::UpstreamProxy),
}

impl ProxyPlan {
    /// One-line, credential-free description for startup output.
    pub fn describe(&self) -> String {
        match self {
            Self::Direct => "direct (no proxy)".to_string(),
            Self::Socks5(_) => "SOCKS5 proxy (configured)".to_string(),
            Self::BridgeHttp(up) => {
                format!("local SOCKS5 bridge -> HTTP CONNECT {}", up.addr)
            }
        }
    }
}

/// Decide the proxy plan. An explicit `proxy_url` wins
/// (`socks5://` direct, `http://` bridged); otherwise the proxy
/// environment is bridged when `env_proxy_bridge` allows it —
/// that is what makes login work on the Muse VM, whose only
/// egress is the HTTP CONNECT proxy in `https_proxy`.
pub fn plan_proxy(
    proxy_url: Option<&str>,
    env_upstream: Option<crate::proxy_bridge::UpstreamProxy>,
    env_proxy_bridge: bool,
) -> Result<ProxyPlan> {
    match proxy_url.map(str::trim).filter(|u| !u.is_empty()) {
        Some(url) if url.starts_with("socks5://") => Ok(ProxyPlan::Socks5(url.to_string())),
        Some(url) if url.starts_with("http://") => {
            let upstream = crate::proxy_bridge::UpstreamProxy::from_proxy_url(url)
                .map_err(|e| LoginError::InvalidInput(format!("bad proxy URL: {e}")))?;
            Ok(ProxyPlan::BridgeHttp(upstream))
        }
        Some(url) => Err(LoginError::InvalidInput(format!(
            "unsupported proxy URL scheme in {url:?}: use socks5:// or http://"
        ))),
        None if env_proxy_bridge => match env_upstream {
            Some(upstream) => Ok(ProxyPlan::BridgeHttp(upstream)),
            None => Ok(ProxyPlan::Direct),
        },
        None => Ok(ProxyPlan::Direct),
    }
}

// ---------------------------------------------------------------------
// Optional local web page showing the QR code
// ---------------------------------------------------------------------

/// The QR code currently on display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrDisplay {
    pub url: String,
    /// Unix time the token expires (a fresh one is shown
    /// [`QR_REFRESH_MARGIN_SECS`] before this).
    pub expires_at_unix: i64,
    /// 1 for the first code, incrementing on every refresh.
    pub generation: u32,
}

/// Shared slot the login runner updates with the current QR code
/// and the web thread renders. `None` = login finished / not
/// started / already scanned.
pub type QrSlot = std::sync::Arc<std::sync::Mutex<Option<QrDisplay>>>;

pub fn qr_web_html(display: Option<&QrDisplay>, now_unix: i64) -> String {
    let body = match display.and_then(|d| render_qr_svg(&d.url).map(|svg| (d, svg))) {
        Some((d, svg)) => format!(
            "<p>Scan with Telegram: Settings &rarr; Devices &rarr; Link Desktop Device</p>{svg}\
             <p>Code #{} &middot; expires in {}s &middot; this page refreshes automatically</p>\
             <p><code>{}</code></p>",
            d.generation,
            (d.expires_at_unix - now_unix).max(0),
            html_escape(&d.url)
        ),
        None => "<p>Waiting for QR token&hellip; (or login already finished)</p>".to_string(),
    };
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\">\
         <meta http-equiv=\"refresh\" content=\"2\">\
         <title>MuseMaid-Rust QR login</title></head>\
         <body style=\"font-family:sans-serif;text-align:center\">\
         <h1>MuseMaid-Rust QR login</h1>{body}</body></html>"
    )
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Bind the QR web page listener on 127.0.0.1:`port`. Split from
/// serving so the caller learns about a busy port immediately and
/// can warn (terminal QR + PNG still work) instead of failing
/// silently in a thread. Localhost only: the QR token is a login
/// credential while valid.
pub fn bind_qr_web(port: u16) -> std::io::Result<std::net::TcpListener> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", port))?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// Serve [`qr_web_html`] on an already-bound listener until `stop`
/// is set. The page meta-refreshes every 2s, so it always shows
/// the current code and its countdown.
pub fn serve_qr_web_listener(
    listener: std::net::TcpListener,
    slot: QrSlot,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> std::io::Result<()> {
    use std::io::{Read, Write};
    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let display = slot.lock().ok().and_then(|g| g.clone());
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                let html = qr_web_html(display.as_ref(), now);
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
                     Content-Length: {}\r\nCache-Control: no-store\r\n\
                     Referrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\n\
                     Connection: close\r\n\r\n{}",
                    html.len(),
                    html
                );
                let _ = stream.write_all(response.as_bytes());
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Bind + serve in one call (see [`bind_qr_web`] for why the login
/// runner binds separately).
pub fn serve_qr_web(
    port: u16,
    slot: QrSlot,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> std::io::Result<()> {
    serve_qr_web_listener(bind_qr_web(port)?, slot, stop)
}

// ---------------------------------------------------------------------
// Network runner (grammers)
// ---------------------------------------------------------------------

#[cfg(feature = "grammers")]
mod runner {
    use super::*;
    use grammers_client::client::{LoginToken, PasswordToken};
    use grammers_client::{sender::ConnectionParams, tl, Client, SenderPool, SignInError};
    use grammers_session::storages::SqliteSession;
    use grammers_session::types::{PeerInfo, UpdateState, UpdatesState};
    use grammers_session::Session as _;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    /// Blocking entry point for the `login` binary. Builds a tokio
    /// runtime and runs the interactive flow to completion.
    pub fn run_blocking(options: LoginOptions, prompter: &mut dyn Prompter) -> Result<LoginOutcome> {
        check_session_path(&options.session_path)?;
        if options.api_id <= 0 || options.api_hash.trim().is_empty() {
            return Err(LoginError::InvalidInput(
                "api_id/api_hash missing (config file or MUSEMAID_API_ID/MUSEMAID_API_HASH)".into(),
            ));
        }
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        rt.block_on(run(options, prompter))
    }

    async fn run(options: LoginOptions, prompter: &mut dyn Prompter) -> Result<LoginOutcome> {
        if let Some(parent) = options.session_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let session = Arc::new(
            SqliteSession::open(&options.session_path)
                .await
                .map_err(|e| LoginError::Failed(format!("cannot open session file: {e}")))?,
        );
        restrict_permissions(&options.session_path);

        // Proxy: explicit socks5:// goes to grammers as-is; an
        // http:// proxy — configured, or from the environment when
        // nothing is configured (Muse VM egress) — is served by
        // the in-process SOCKS5 -> HTTP CONNECT bridge, since
        // grammers cannot speak HTTP CONNECT itself.
        let plan = plan_proxy(
            options.proxy_url.as_deref(),
            crate::proxy_bridge::UpstreamProxy::from_env(),
            options.env_proxy_bridge,
        )?;
        prompter.info(&format!("Proxy: {}", plan.describe()));
        let (proxy_url, bridge) = match plan {
            ProxyPlan::Direct => (None, None),
            ProxyPlan::Socks5(url) => (Some(url), None),
            ProxyPlan::BridgeHttp(upstream) => {
                let bridge = crate::proxy_bridge::start_bridge("127.0.0.1:0", upstream)
                    .await
                    .map_err(|e| {
                        LoginError::Failed(format!("cannot start local proxy bridge: {e}"))
                    })?;
                let url = format!("socks5://{}", bridge.socks5_endpoint());
                (Some(url), Some(bridge))
            }
        };

        let params = ConnectionParams {
            device_model: "MuseMaid-Rust".to_string(),
            system_version: std::env::consts::OS.to_string(),
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            proxy_url,
            // Same FloodWait retry policy as the daemon runtime
            // (see flood_wait module); login calls such as
            // request_login_code flood too, and a bounded,
            // logged wait beats failing the interactive flow.
            retry_policy: crate::flood_wait::boxed_policy(),
            ..Default::default()
        };
        let pool = SenderPool::with_configuration(Arc::clone(&session), options.api_id, params);
        let handle = pool.handle.clone();
        let runner = tokio::spawn(pool.runner.run());
        // Updates are not consumed during login; dropping the
        // receiver makes the pool drop them instead of buffering.
        drop(pool.updates);
        let client = Client::new(pool.handle);

        let result = run_flow(&options, &client, &session, prompter).await;

        handle.thin.quit();
        let _ = runner.await;
        if let Some(bridge) = bridge {
            bridge.shutdown();
        }
        restrict_permissions(&options.session_path);
        result
    }

    fn restrict_permissions(path: &std::path::Path) {
        restrict_file_permissions(path);
        // SQLite sidecars can hold the same auth key material.
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut sidecar = path.as_os_str().to_os_string();
            sidecar.push(suffix);
            restrict_file_permissions(std::path::Path::new(&sidecar));
        }
    }

    async fn run_flow(
        options: &LoginOptions,
        client: &Client,
        session: &Arc<SqliteSession>,
        prompter: &mut dyn Prompter,
    ) -> Result<LoginOutcome> {
        let mut state = LoginState::Start;
        match client.is_authorized().await {
            Ok(true) => {
                state = transition(state, LoginEvent::Succeeded)?;
                debug_assert_eq!(state, LoginState::Done);
                let me = client.get_me().await.ok();
                prompter.info("Session is already authorized; nothing to do.");
                return Ok(outcome(options, me.as_ref(), true));
            }
            Ok(false) => {}
            Err(e) => {
                return Err(LoginError::Failed(format!(
                    "cannot reach Telegram / check authorization: {e}"
                )))
            }
        }

        let user = match options.method {
            LoginMethod::Qr => qr_login(options, client, session, prompter, &mut state).await?,
            LoginMethod::Phone => phone_login(options, client, prompter, &mut state).await?,
        };
        // Do not report success on the flow's word alone: the
        // persisted session must actually be authorized.
        match client.is_authorized().await {
            Ok(true) => {}
            Ok(false) => {
                return Err(LoginError::Failed(
                    "login flow finished but the session is not authorized; \
                     delete the session file and try again"
                        .into(),
                ))
            }
            Err(e) => {
                return Err(LoginError::Failed(format!(
                    "login flow finished but authorization could not be verified: {e}"
                )))
            }
        }
        state = transition(state, LoginEvent::Succeeded)?;
        debug_assert_eq!(state, LoginState::Done);
        Ok(outcome(options, Some(&user), false))
    }

    fn outcome(
        options: &LoginOptions,
        user: Option<&grammers_client::peer::User>,
        already_authorized: bool,
    ) -> LoginOutcome {
        LoginOutcome {
            user_id: user.and_then(|u| u.id().bare_id()),
            first_name: user.and_then(|u| u.first_name().map(str::to_string)),
            username: user.and_then(|u| u.username().map(str::to_string)),
            already_authorized,
            session_path: options.session_path.clone(),
        }
    }

    fn transition(state: LoginState, event: LoginEvent) -> Result<LoginState> {
        state
            .transition(event)
            .map_err(|e| LoginError::Failed(e.to_string()))
    }

    // -- phone / code / 2FA -------------------------------------------

    async fn phone_login(
        options: &LoginOptions,
        client: &Client,
        prompter: &mut dyn Prompter,
        state: &mut LoginState,
    ) -> Result<grammers_client::peer::User> {
        let phone_raw = match &options.phone {
            Some(p) => p.clone(),
            None => prompter.phone()?,
        };
        let phone = normalize_phone(&phone_raw).ok_or_else(|| {
            LoginError::InvalidInput(format!("phone number {phone_raw:?} is not in +<country><number> form"))
        })?;
        let token: LoginToken = client
            .request_login_code(&phone, &options.api_hash)
            .await
            .map_err(|e| LoginError::Failed(format!("requesting login code: {e}")))?;
        *state = transition(state.clone(), LoginEvent::CodeRequested)?;
        prompter.info("Login code sent (check your other Telegram clients / SMS).");

        loop {
            let code_raw = prompter.code()?;
            let code = match normalize_code(&code_raw) {
                Some(c) => c,
                None => {
                    prompter.info("That does not look like a login code; try again.");
                    continue;
                }
            };
            match client.sign_in(&token, &code).await {
                Ok(user) => return Ok(user),
                Err(SignInError::InvalidCode) => {
                    *state = transition(state.clone(), LoginEvent::CodeRejected)?;
                    if let LoginState::Failed(msg) = state {
                        return Err(LoginError::Failed(msg.clone()));
                    }
                    prompter.info("Invalid code; try again.");
                }
                Err(SignInError::PasswordRequired(pw_token)) => {
                    return password_login(client, prompter, state, pw_token).await;
                }
                Err(SignInError::SignUpRequired) => {
                    return Err(LoginError::Failed(
                        "account does not exist; sign up with an official client first".into(),
                    ));
                }
                Err(e) => return Err(LoginError::Failed(format!("sign in: {e}"))),
            }
        }
    }

    // -- QR ------------------------------------------------------------

    async fn qr_login(
        options: &LoginOptions,
        client: &Client,
        session: &Arc<SqliteSession>,
        prompter: &mut dyn Prompter,
        state: &mut LoginState,
    ) -> Result<grammers_client::peer::User> {
        // Optional local web page mirroring the current QR token.
        // Bind first so a busy port is reported now, not lost in
        // the serving thread; login continues without the page.
        let slot: QrSlot = Arc::new(std::sync::Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let web_thread = options.qr_web_port.and_then(|port| match bind_qr_web(port) {
            Ok(listener) => {
                let slot = Arc::clone(&slot);
                let stop = Arc::clone(&stop);
                prompter.info(&format!(
                    "QR web page: http://127.0.0.1:{port}/ (auto-refreshing)"
                ));
                Some(std::thread::spawn(move || {
                    serve_qr_web_listener(listener, slot, stop)
                }))
            }
            Err(e) => {
                prompter.info(&format!(
                    "WARNING: cannot serve QR web page on 127.0.0.1:{port} ({e}); \
                     continuing with terminal QR and PNG only."
                ));
                None
            }
        });
        if let Some(path) = &options.qr_png_path {
            prompter.info(&format!(
                "QR PNG file: {} (updated on every refresh)",
                path.display()
            ));
        }
        let result = qr_login_inner(options, client, session, prompter, state, &slot).await;
        stop.store(true, Ordering::Relaxed);
        clear_qr_artifacts(options, &slot);
        if let Some(thread) = web_thread {
            let _ = thread.join();
        }
        result
    }

    /// The displayed code is no longer scannable (scanned, or login
    /// over): blank the web page and delete the PNG so nothing
    /// stale can be re-shown.
    fn clear_qr_artifacts(options: &LoginOptions, slot: &QrSlot) {
        if let Ok(mut guard) = slot.lock() {
            *guard = None;
        }
        if let Some(path) = &options.qr_png_path {
            remove_qr_png(path);
        }
    }

    async fn qr_login_inner(
        options: &LoginOptions,
        client: &Client,
        session: &Arc<SqliteSession>,
        prompter: &mut dyn Prompter,
        state: &mut LoginState,
        slot: &QrSlot,
    ) -> Result<grammers_client::peer::User> {
        use tl::enums::auth::LoginToken as QrToken;

        prompter.info(
            "Scan the QR code with Telegram: Settings -> Devices -> Link Desktop Device.",
        );
        let mut generation: u32 = 0;
        loop {
            let exported = client
                .invoke(&tl::functions::auth::ExportLoginToken {
                    api_id: options.api_id,
                    api_hash: options.api_hash.clone(),
                    except_ids: Vec::new(),
                })
                .await;
            let token = match exported {
                Ok(t) => t,
                Err(e) if e.is("SESSION_PASSWORD_NEEDED") => {
                    // Scanned, but the account has 2FA.
                    clear_qr_artifacts(options, slot);
                    prompter.info("QR code scanned; 2FA password required.");
                    let pw_token = fetch_password_token(client).await?;
                    return password_login(client, prompter, state, pw_token).await;
                }
                Err(e) => {
                    return Err(LoginError::Failed(format!("exporting QR login token: {e}")))
                }
            };
            match token {
                QrToken::Token(t) => {
                    if matches!(state, LoginState::Start) {
                        *state = transition(state.clone(), LoginEvent::QrTokenIssued)?;
                    }
                    generation += 1;
                    let url = qr_login_url(&t.token);
                    let expires_in = (t.expires as i64 - now_unix()).max(0);
                    // PNG first, then terminal/web, then the marker
                    // line: whoever watches stdout or the file sees
                    // a complete, current image.
                    if let Some(path) = &options.qr_png_path {
                        match write_qr_png_atomic(path, &url) {
                            Ok(()) => prompter.info(&format!(
                                "QR_PNG_UPDATED {} generation={generation} expires_in={expires_in}s",
                                path.display()
                            )),
                            Err(e) => prompter.info(&format!(
                                "WARNING: cannot write QR PNG {} ({e}); \
                                 use the terminal QR or web page.",
                                path.display()
                            )),
                        }
                    }
                    if let Ok(mut guard) = slot.lock() {
                        *guard = Some(QrDisplay {
                            url: url.clone(),
                            expires_at_unix: t.expires as i64,
                            generation,
                        });
                    }
                    prompter.show_qr(&url, expires_in, generation);
                    // Poll for a scan, but replace the code
                    // QR_REFRESH_MARGIN_SECS *before* it expires so
                    // the displayed QR is never a dead one. A scan
                    // makes a poll return Success / MigrateTo /
                    // SESSION_PASSWORD_NEEDED.
                    let refresh_at = now_unix() + qr_refresh_after_secs(expires_in);
                    while now_unix() < refresh_at {
                        let remaining = (refresh_at - now_unix()).max(0) as u64;
                        tokio::time::sleep(Duration::from_secs(
                            QR_POLL_INTERVAL_SECS.min(remaining.max(1)),
                        ))
                        .await;
                        match poll_qr_once(options, client, session, &t.token).await? {
                            QrPoll::Pending => {}
                            QrPoll::Done(user) => return Ok(user),
                            QrPoll::Password(pw_token) => {
                                clear_qr_artifacts(options, slot);
                                prompter.info("QR code scanned; 2FA password required.");
                                return password_login(client, prompter, state, pw_token).await;
                            }
                            QrPoll::Refreshed => break,
                        }
                    }
                    *state = transition(state.clone(), LoginEvent::QrExpired)?;
                    if let LoginState::Failed(msg) = state {
                        return Err(LoginError::Failed(msg.clone()));
                    }
                    prompter.info("Refreshing QR code before it expires...");
                }
                QrToken::MigrateTo(m) => {
                    let user = import_qr_token(options, client, session, m.dc_id, m.token).await?;
                    return finish_qr_user(client, session, user).await;
                }
                QrToken::Success(s) => {
                    return finish_qr_authorization(client, session, s.authorization).await;
                }
            }
        }
    }

    enum QrPoll {
        Pending,
        /// A new token was issued (old one superseded); re-display.
        Refreshed,
        Done(grammers_client::peer::User),
        Password(PasswordToken),
    }

    async fn poll_qr_once(
        options: &LoginOptions,
        client: &Client,
        session: &Arc<SqliteSession>,
        displayed_token: &[u8],
    ) -> Result<QrPoll> {
        use tl::enums::auth::LoginToken as QrToken;
        match client
            .invoke(&tl::functions::auth::ExportLoginToken {
                api_id: options.api_id,
                api_hash: options.api_hash.clone(),
                except_ids: Vec::new(),
            })
            .await
        {
            Ok(QrToken::Token(t)) => {
                if t.token == displayed_token {
                    Ok(QrPoll::Pending)
                } else {
                    // Server superseded the displayed token; the
                    // outer loop re-exports and re-displays.
                    Ok(QrPoll::Refreshed)
                }
            }
            Ok(QrToken::MigrateTo(m)) => {
                let user = import_qr_token(options, client, session, m.dc_id, m.token).await?;
                Ok(QrPoll::Done(finish_qr_user(client, session, user).await?))
            }
            Ok(QrToken::Success(s)) => Ok(QrPoll::Done(
                finish_qr_authorization(client, session, s.authorization).await?,
            )),
            Err(e) if e.is("SESSION_PASSWORD_NEEDED") => {
                Ok(QrPoll::Password(fetch_password_token(client).await?))
            }
            // Token superseded/expired server-side: refresh display.
            Err(e) if e.is("AUTH_TOKEN_EXPIRED") || e.is("AUTH_TOKEN_INVALID") => {
                Ok(QrPoll::Refreshed)
            }
            Err(e) => Err(LoginError::Failed(format!("polling QR login token: {e}"))),
        }
    }

    /// The account's home DC differs from the DC we exported the
    /// token on: switch home DC and import the token there.
    async fn import_qr_token(
        _options: &LoginOptions,
        client: &Client,
        session: &Arc<SqliteSession>,
        dc_id: i32,
        token: Vec<u8>,
    ) -> Result<tl::enums::auth::Authorization> {
        use tl::enums::auth::LoginToken as QrToken;
        let old_dc = session
            .home_dc_id()
            .map_err(|e| LoginError::Failed(format!("reading home DC: {e}")))?;
        session
            .set_home_dc_id(dc_id)
            .await
            .map_err(|e| LoginError::Failed(format!("switching home DC: {e}")))?;
        let imported = client
            .invoke_in_dc(dc_id, &tl::functions::auth::ImportLoginToken { token })
            .await
            .map_err(|e| LoginError::Failed(format!("importing QR login token: {e}")))?;
        // Old DC connection is no longer needed (mirrors grammers'
        // request_login_code migration handling). The handle is not
        // reachable from Client, so this is best-effort via a fresh
        // invoke path only; the pool reaps idle connections itself.
        let _ = old_dc;
        match imported {
            QrToken::Success(s) => Ok(s.authorization),
            QrToken::Token(_) => Err(LoginError::Failed(
                "QR token import returned a pending token; restart login".into(),
            )),
            QrToken::MigrateTo(m) => Err(LoginError::Failed(format!(
                "QR token import asked to migrate again to DC {}; restart login",
                m.dc_id
            ))),
        }
    }

    async fn finish_qr_user(
        client: &Client,
        session: &Arc<SqliteSession>,
        auth: tl::enums::auth::Authorization,
    ) -> Result<grammers_client::peer::User> {
        finish_qr_authorization(client, session, auth).await
    }

    /// Replicate grammers' private `complete_login` with public API:
    /// cache the self peer and persist the update state.
    async fn finish_qr_authorization(
        client: &Client,
        session: &Arc<SqliteSession>,
        auth: tl::enums::auth::Authorization,
    ) -> Result<grammers_client::peer::User> {
        let auth = match auth {
            tl::enums::auth::Authorization::Authorization(a) => a,
            tl::enums::auth::Authorization::SignUpRequired(_) => {
                return Err(LoginError::Failed(
                    "account does not exist; sign up with an official client first".into(),
                ));
            }
        };
        if let tl::enums::User::User(u) = &auth.user {
            let _ = session
                .cache_peer(PeerInfo::User {
                    id: u.id,
                    auth: u.access_hash.map(grammers_session::types::PeerAuth::from_hash),
                    bot: Some(u.bot),
                    is_self: Some(true),
                })
                .await;
        }
        if let Ok(tl::enums::updates::State::State(s)) =
            client.invoke(&tl::functions::updates::GetState {}).await
        {
            let _ = session
                .set_update_state(UpdateState::All(UpdatesState {
                    pts: s.pts,
                    qts: s.qts,
                    date: s.date,
                    seq: s.seq,
                    channels: Vec::new(),
                }))
                .await;
        }
        client
            .get_me()
            .await
            .map_err(|e| LoginError::Failed(format!("fetching own profile after QR login: {e}")))
    }

    async fn fetch_password_token(client: &Client) -> Result<PasswordToken> {
        let password = client
            .invoke(&tl::functions::account::GetPassword {})
            .await
            .map_err(|e| LoginError::Failed(format!("fetching 2FA parameters: {e}")))?;
        Ok(PasswordToken::new(password.into()))
    }

    // -- shared 2FA -----------------------------------------------------

    async fn password_login(
        client: &Client,
        prompter: &mut dyn Prompter,
        state: &mut LoginState,
        mut pw_token: PasswordToken,
    ) -> Result<grammers_client::peer::User> {
        *state = transition(
            state.clone(),
            LoginEvent::PasswordRequired { hint: pw_token.hint().map(str::to_string) },
        )?;
        prompter.info(
            "This account has two-step verification. Enter the 2FA password \
             (input is hidden; it is sent only to Telegram).",
        );
        loop {
            let hint = pw_token.hint().map(str::to_string);
            let password = prompter.password(hint.as_deref())?;
            if password.is_empty() {
                prompter.info("Empty password; try again.");
                continue;
            }
            match client.check_password(pw_token, password.into_bytes()).await {
                Ok(user) => return Ok(user),
                Err(SignInError::InvalidPassword(next_token)) => {
                    pw_token = next_token;
                    *state = transition(
                        state.clone(),
                        LoginEvent::PasswordRejected {
                            hint: pw_token.hint().map(str::to_string),
                        },
                    )?;
                    if let LoginState::Failed(msg) = state {
                        return Err(LoginError::Failed(msg.clone()));
                    }
                    let left = match state {
                        LoginState::AwaitingPassword { attempts, .. } => {
                            MAX_PASSWORD_ATTEMPTS - *attempts
                        }
                        _ => 0,
                    };
                    prompter.info(&format!(
                        "Invalid 2FA password; try again ({left} attempt(s) left)."
                    ));
                }
                Err(e) => return Err(LoginError::Failed(format!("2FA check: {e}"))),
            }
        }
    }

    fn now_unix() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    }
}

#[cfg(feature = "grammers")]
pub use runner::run_blocking;

#[cfg(not(feature = "grammers"))]
pub fn run_blocking(_options: LoginOptions, _prompter: &mut dyn Prompter) -> Result<LoginOutcome> {
    Err(LoginError::Failed(
        "musemaid-telegram built without the `grammers` feature".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phone_normalization() {
        assert_eq!(normalize_phone("+81 90-1234-5678").as_deref(), Some("+819012345678"));
        assert_eq!(normalize_phone("0081 (90) 1234 5678").as_deref(), Some("+819012345678"));
        assert_eq!(normalize_phone("+1 (415) 555-0132").as_deref(), Some("+14155550132"));
        assert_eq!(normalize_phone("090-1234-5678"), None); // no country code
        assert_eq!(normalize_phone("+0123"), None);
        assert_eq!(normalize_phone("+81-90-abcd"), None);
        assert_eq!(normalize_phone(""), None);
        assert_eq!(normalize_phone("+1234567890123456"), None); // >15 digits
    }

    #[test]
    fn code_normalization() {
        assert_eq!(normalize_code("12345").as_deref(), Some("12345"));
        assert_eq!(normalize_code(" 12 345 ").as_deref(), Some("12345"));
        assert_eq!(normalize_code("123-45").as_deref(), Some("12345"));
        assert_eq!(normalize_code("123"), None);
        assert_eq!(normalize_code("123456789"), None);
        assert_eq!(normalize_code("12a45"), None);
        assert_eq!(normalize_code(""), None);
    }

    #[test]
    fn base64url_and_qr_url() {
        assert_eq!(base64url_nopad(b""), "");
        assert_eq!(base64url_nopad(b"f"), "Zg");
        assert_eq!(base64url_nopad(b"fo"), "Zm8");
        assert_eq!(base64url_nopad(b"foo"), "Zm9v");
        assert_eq!(base64url_nopad(&[0xfb, 0xff, 0xfe]), "-__-");
        assert_eq!(qr_login_url(b"foo"), "tg://login?token=Zm9v");
    }

    #[test]
    fn qr_rendering() {
        let url = qr_login_url(&[7u8; 32]);
        let term = render_qr_terminal(&url).unwrap();
        assert!(term.lines().count() > 10);
        let svg = render_qr_svg(&url).unwrap();
        assert!(svg.contains("<svg"));
        let display = QrDisplay { url: url.clone(), expires_at_unix: 1_030, generation: 3 };
        let html = qr_web_html(Some(&display), 1_000);
        assert!(html.contains("<svg"));
        assert!(html.contains("tg://login?token="));
        assert!(html.contains("Code #3"));
        assert!(html.contains("expires in 30s"));
        assert!(html.contains("http-equiv=\"refresh\""));
        assert!(qr_web_html(None, 1_000).contains("Waiting"));
    }

    #[test]
    fn qr_png_structure_and_atomic_write() {
        let url = qr_login_url(&[7u8; 32]);
        let png = render_qr_png(&url).unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        // Walk chunks, verify CRCs, collect IDAT.
        let mut pos = 8;
        let mut idat = Vec::new();
        let mut ihdr = None;
        while pos < png.len() {
            let len = u32::from_be_bytes(png[pos..pos + 4].try_into().unwrap()) as usize;
            let kind = &png[pos + 4..pos + 8];
            let data = &png[pos + 8..pos + 8 + len];
            let crc = u32::from_be_bytes(
                png[pos + 8 + len..pos + 12 + len].try_into().unwrap(),
            );
            let mut crc_data = kind.to_vec();
            crc_data.extend_from_slice(data);
            assert_eq!(crc, crc32(&crc_data), "chunk {kind:?} CRC");
            match kind {
                b"IHDR" => ihdr = Some(data.to_vec()),
                b"IDAT" => idat.extend_from_slice(data),
                b"IEND" => assert_eq!(pos + 12 + len, png.len()),
                other => panic!("unexpected chunk {other:?}"),
            }
            pos += 12 + len;
        }
        let ihdr = ihdr.unwrap();
        let width = u32::from_be_bytes(ihdr[0..4].try_into().unwrap());
        let height = u32::from_be_bytes(ihdr[4..8].try_into().unwrap());
        assert_eq!(width, height);
        assert!(width >= 400, "PNG too small: {width}");
        assert_eq!(&ihdr[8..13], &[8, 0, 0, 0, 0]);
        // IDAT is a zlib stream of stored blocks: decode it back.
        assert_eq!(&idat[..2], &[0x78, 0x01]);
        let mut raw = Vec::new();
        let mut p = 2;
        loop {
            let last = idat[p] == 1;
            let len = u16::from_le_bytes(idat[p + 1..p + 3].try_into().unwrap()) as usize;
            let nlen = u16::from_le_bytes(idat[p + 3..p + 5].try_into().unwrap());
            assert_eq!(len as u16, !nlen);
            raw.extend_from_slice(&idat[p + 5..p + 5 + len]);
            p += 5 + len;
            if last {
                break;
            }
        }
        let adler = u32::from_be_bytes(idat[p..p + 4].try_into().unwrap());
        assert_eq!(adler, adler32(&raw));
        assert_eq!(raw.len(), (width as usize + 1) * height as usize);
        // Quiet zone is white; finder pattern has dark pixels.
        assert!(raw[1..width as usize].iter().all(|&b| b == 255));
        assert!(raw.iter().any(|&b| b == 0));

        // Atomic write: creates parents, replaces, 0600, no temp left.
        let dir = std::env::temp_dir().join(format!("musemaid-qr-png-test-{}", std::process::id()));
        let path = dir.join("nested/login-qr.png");
        write_qr_png_atomic(&path, &url).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), png);
        write_qr_png_atomic(&path, &qr_login_url(&[9u8; 32])).unwrap();
        assert_ne!(std::fs::read(&path).unwrap(), png);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
        remove_qr_png(&path);
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn qr_refresh_timing() {
        assert_eq!(qr_refresh_after_secs(30), 25);
        assert_eq!(qr_refresh_after_secs(6), 1);
        assert_eq!(qr_refresh_after_secs(3), 1);
        assert_eq!(qr_refresh_after_secs(0), 1);
        assert_eq!(qr_refresh_after_secs(-10), 1);
    }

    #[test]
    fn proxy_planning() {
        use crate::proxy_bridge::UpstreamProxy;
        let env = || Some(UpstreamProxy::new("hatch-egress-proxy:3128"));
        // Explicit SOCKS5 wins, env ignored.
        assert_eq!(
            plan_proxy(Some("socks5://127.0.0.1:1080"), env(), true).unwrap(),
            ProxyPlan::Socks5("socks5://127.0.0.1:1080".into())
        );
        // Explicit HTTP proxy is bridged.
        match plan_proxy(Some("http://user:pass@proxy.example:8080"), None, true).unwrap() {
            ProxyPlan::BridgeHttp(up) => assert_eq!(up.addr, "proxy.example:8080"),
            other => panic!("expected bridge, got {other:?}"),
        }
        // Nothing configured + env present -> bridge (Muse VM).
        match plan_proxy(None, env(), true).unwrap() {
            ProxyPlan::BridgeHttp(up) => assert_eq!(up.addr, "hatch-egress-proxy:3128"),
            other => panic!("expected bridge, got {other:?}"),
        }
        // Env bridge disabled or no env -> direct.
        assert_eq!(plan_proxy(None, env(), false).unwrap(), ProxyPlan::Direct);
        assert_eq!(plan_proxy(None, None, true).unwrap(), ProxyPlan::Direct);
        // Unknown scheme is a clear error, not a silent direct dial.
        assert!(plan_proxy(Some("https://proxy.example:8443"), None, true).is_err());
        // Describe never leaks credentials.
        let plan = plan_proxy(Some("http://user:secret@proxy.example:8080"), None, true).unwrap();
        assert!(!plan.describe().contains("secret"));
    }

    #[test]
    fn state_machine_phone_happy_and_limits() {
        let s = LoginState::Start
            .transition(LoginEvent::CodeRequested)
            .unwrap();
        assert_eq!(s, LoginState::AwaitingCode { attempts: 0 });
        let s = s.transition(LoginEvent::CodeRejected).unwrap();
        let s = s
            .transition(LoginEvent::PasswordRequired { hint: Some("h".into()) })
            .unwrap();
        assert_eq!(
            s,
            LoginState::AwaitingPassword { attempts: 0, hint: Some("h".into()) }
        );
        let s = s.transition(LoginEvent::Succeeded).unwrap();
        assert_eq!(s, LoginState::Done);
        assert!(s.is_terminal());

        // Code attempt limit.
        let mut s = LoginState::Start.transition(LoginEvent::CodeRequested).unwrap();
        for _ in 0..MAX_CODE_ATTEMPTS {
            s = s.transition(LoginEvent::CodeRejected).unwrap();
        }
        assert!(matches!(s, LoginState::Failed(_)));

        // Password attempt limit.
        let mut s = LoginState::AwaitingPassword { attempts: 0, hint: None };
        for _ in 0..MAX_PASSWORD_ATTEMPTS {
            s = s
                .transition(LoginEvent::PasswordRejected { hint: None })
                .unwrap();
        }
        assert!(matches!(s, LoginState::Failed(_)));
    }

    #[test]
    fn state_machine_qr_refresh_and_2fa() {
        let mut s = LoginState::Start.transition(LoginEvent::QrTokenIssued).unwrap();
        for _ in 0..MAX_QR_REFRESHES - 1 {
            s = s.transition(LoginEvent::QrExpired).unwrap();
            assert!(matches!(s, LoginState::QrWaiting { .. }));
        }
        s = s.transition(LoginEvent::QrExpired).unwrap();
        assert!(matches!(s, LoginState::Failed(_)));

        let s = LoginState::QrWaiting { refreshes: 2 }
            .transition(LoginEvent::PasswordRequired { hint: None })
            .unwrap();
        assert!(matches!(s, LoginState::AwaitingPassword { .. }));
        let s = s.transition(LoginEvent::Succeeded).unwrap();
        assert_eq!(s, LoginState::Done);
    }

    #[test]
    fn state_machine_rejects_nonsense() {
        assert!(LoginState::Start
            .transition(LoginEvent::CodeRejected)
            .is_err());
        assert!(LoginState::Done.transition(LoginEvent::QrExpired).is_err());
        assert!(LoginState::AwaitingCode { attempts: 0 }
            .transition(LoginEvent::QrTokenIssued)
            .is_err());
        // Fatal works from anywhere.
        let s = LoginState::QrWaiting { refreshes: 0 }
            .transition(LoginEvent::Fatal("boom".into()))
            .unwrap();
        assert_eq!(s, LoginState::Failed("boom".into()));
    }

    #[test]
    fn session_path_guard() {
        assert!(check_session_path(std::path::Path::new("musemaid.session")).is_ok());
        assert!(check_session_path(std::path::Path::new("data/musemaid.session")).is_ok());
        assert!(matches!(
            check_session_path(std::path::Path::new("data/pagermaid.session")),
            Err(LoginError::PyrogramSessionPath(_))
        ));
    }

    #[test]
    fn method_parsing_and_debug_redaction() {
        assert_eq!(LoginMethod::parse("qr"), Some(LoginMethod::Qr));
        assert_eq!(LoginMethod::parse("PHONE"), Some(LoginMethod::Phone));
        assert_eq!(LoginMethod::parse("sms"), None);
        let opts = LoginOptions {
            api_id: 1,
            api_hash: "secret-hash".into(),
            session_path: "x.session".into(),
            method: LoginMethod::Qr,
            phone: None,
            proxy_url: Some("socks5://u:p@127.0.0.1:1080".into()),
            env_proxy_bridge: true,
            qr_web_port: Some(8765),
            qr_png_path: Some("login-qr.png".into()),
        };
        let dbg = format!("{opts:?}");
        assert!(!dbg.contains("secret-hash"));
        assert!(!dbg.contains("u:p@"));
    }
}
