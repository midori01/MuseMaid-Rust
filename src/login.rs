use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context, Result};
use base64::prelude::{Engine, BASE64_URL_SAFE_NO_PAD};
use grammers_client::client::PasswordToken;
use grammers_client::peer::User;
use grammers_client::{tl, Client, SignInError};
use grammers_session::storages::SqliteSession;
use grammers_session::types::{PeerAuth, PeerInfo, UpdateState, UpdatesState};
use grammers_session::Session;
use qrcode::render::{svg, unicode};
use qrcode::QrCode;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout, Instant};

use crate::telegram::Connection;
use crate::util::{create_parent, now_unix, write_private};

const ATTEMPTS: u32 = 3;
/// Codes live about 30 s, so this waits for about 50 minutes.
const QR_CODES: u32 = 120;
/// A shown code is replaced this many seconds before it expires.
const QR_MARGIN: i64 = 5;
const PASSWORD_FILE_WAIT: Duration = Duration::from_secs(600);

pub enum Method {
    Qr,
    Phone,
}

pub struct Options {
    pub api_id: i32,
    pub api_hash: String,
    pub session: PathBuf,
    pub method: Method,
    pub phone: Option<String>,
    pub proxy: Option<String>,
    /// Ignore the proxy environment too.
    pub direct: bool,
    pub qr_port: Option<u16>,
    pub qr_png: Option<PathBuf>,
    pub password_file: Option<PathBuf>,
}

/// Log in interactively; returns who logged in.
pub async fn run(options: Options) -> Result<String> {
    let proxy = options.proxy.as_deref();
    let (connection, updates) = Connection::open(&options.session, options.api_id, proxy, options.direct).await?;
    // Not consumed here; the pool then drops updates instead of queueing them.
    drop(updates);
    let result = log_in(&options, &connection).await;
    connection.close().await;
    result
}

async fn log_in(options: &Options, connection: &Connection) -> Result<String> {
    let client = &connection.client;
    if client.is_authorized().await.context("cannot reach Telegram")? {
        println!("The session is already authorized.");
        return Ok(describe(&client.get_me().await?));
    }
    let user = match options.method {
        Method::Qr => {
            let screen = QrScreen::open(options).await;
            QrLogin { options, client, session: &connection.session, screen }.run().await?
        }
        Method::Phone => phone_login(options, client).await?,
    };
    ensure!(client.is_authorized().await?, "the session is still not authorized; delete it and try again");
    Ok(describe(&user))
}

fn describe(user: &User) -> String {
    match user.username() {
        Some(username) => format!("{} (@{username})", user.full_name()),
        None => user.full_name(),
    }
}

fn prompt(label: &str) -> Result<String> {
    print!("{label}");
    std::io::stdout().flush()?;
    let mut line = String::new();
    ensure!(std::io::stdin().read_line(&mut line)? > 0, "stdin is closed");
    Ok(line.trim().into())
}

async fn phone_login(options: &Options, client: &Client) -> Result<User> {
    let phone = match &options.phone {
        Some(phone) => phone.clone(),
        None => prompt("Phone number (+countrycode...): ")?,
    };
    let phone = normalize_phone(&phone).context("the phone number must be +<country code><number>")?;
    let token = client.request_login_code(&phone, &options.api_hash).await.context("cannot request a code")?;
    println!("Login code sent (check your other Telegram clients or SMS).");
    for _ in 0..ATTEMPTS {
        let code: String = prompt("Login code: ")?.chars().filter(|c| c.is_ascii_digit()).collect();
        match client.sign_in(&token, &code).await {
            Ok(user) => return Ok(user),
            Err(SignInError::InvalidCode) => println!("Invalid code."),
            Err(SignInError::PasswordRequired(token)) => return password_login(options, client, token).await,
            Err(e) => return Err(anyhow!("sign in: {e}")),
        }
    }
    bail!("too many invalid codes")
}

/// `+<digits>`, with a leading 00 as +.
fn normalize_phone(phone: &str) -> Option<String> {
    let digits: String = phone.chars().filter(|c| !" -().".contains(*c)).collect();
    let digits = digits.strip_prefix('+').or_else(|| digits.strip_prefix("00"))?;
    let valid = (7..=15).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit()) && !digits.starts_with('0');
    valid.then(|| format!("+{digits}"))
}

async fn password_login(options: &Options, client: &Client, mut token: PasswordToken) -> Result<User> {
    println!("This account has two-step verification.");
    for _ in 0..ATTEMPTS {
        let password = match &options.password_file {
            Some(path) => {
                println!("Waiting for the 2FA password in {}", path.display());
                password_from_file(path).await?
            }
            None => rpassword::prompt_password(match token.hint() {
                Some(hint) => format!("2FA password (hint: {hint}): "),
                None => "2FA password: ".into(),
            })?,
        };
        match client.check_password(token, password).await {
            Ok(user) => return Ok(user),
            Err(SignInError::InvalidPassword(next)) => {
                println!("Invalid password.");
                token = next;
            }
            Err(e) => return Err(anyhow!("2FA: {e}")),
        }
    }
    bail!("too many invalid passwords")
}

/// Wait for the file, read it and delete it at once.
async fn password_from_file(path: &Path) -> Result<String> {
    let deadline = Instant::now() + PASSWORD_FILE_WAIT;
    loop {
        match std::fs::read_to_string(path) {
            Ok(password) => {
                std::fs::remove_file(path).context("cannot delete the password file")?;
                let password = password.strip_suffix('\n').unwrap_or(&password);
                return Ok(password.strip_suffix('\r').unwrap_or(password).into());
            }
            Err(e) if e.kind() == ErrorKind::NotFound && Instant::now() < deadline => {
                sleep(Duration::from_millis(500)).await;
            }
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
        }
    }
}

struct QrLogin<'a> {
    options: &'a Options,
    client: &'a Client,
    session: &'a SqliteSession,
    screen: QrScreen,
}

enum Export {
    Token(tl::types::auth::LoginToken),
    /// The shown code is no longer valid.
    Stale,
    PasswordNeeded,
    Authorized(Box<tl::enums::auth::Authorization>),
}

impl QrLogin<'_> {
    async fn run(mut self) -> Result<User> {
        println!("Scan the QR code with Telegram: Settings > Devices > Link Desktop Device.");
        let mut generation = 0;
        let mut export = self.export().await?;
        loop {
            match export {
                Export::Token(token) => {
                    generation += 1;
                    ensure!(generation <= QR_CODES, "nobody scanned the QR code");
                    self.screen.show(&token, generation)?;
                    export = self.wait_for_scan(&token).await?;
                }
                Export::Stale => {
                    sleep(Duration::from_secs(1)).await;
                    export = self.export().await?;
                }
                Export::PasswordNeeded => {
                    println!("QR code scanned.");
                    drop(self.screen);
                    let password = self.client.invoke(&tl::functions::account::GetPassword {}).await?;
                    return password_login(self.options, self.client, PasswordToken::new(password.into())).await;
                }
                Export::Authorized(authorization) => return self.finish(*authorization).await,
            }
        }
    }

    /// Poll until something other than the shown token comes back.
    async fn wait_for_scan(&self, shown: &tl::types::auth::LoginToken) -> Result<Export> {
        let refresh_at = i64::from(shown.expires) - QR_MARGIN;
        loop {
            sleep(Duration::from_secs(2)).await;
            match self.export().await? {
                Export::Token(token) if token.token == shown.token && now_unix() < refresh_at => {}
                export => return Ok(export),
            }
        }
    }

    async fn export(&self) -> Result<Export> {
        let request = tl::functions::auth::ExportLoginToken {
            api_id: self.options.api_id,
            api_hash: self.options.api_hash.clone(),
            except_ids: Vec::new(),
        };
        let mut result = self.client.invoke(&request).await;
        // The account lives in another DC.
        if let Ok(tl::enums::auth::LoginToken::MigrateTo(migrate)) = result {
            self.session.set_home_dc_id(migrate.dc_id).await?;
            let request = tl::functions::auth::ImportLoginToken { token: migrate.token };
            result = self.client.invoke_in_dc(migrate.dc_id, &request).await;
        }
        match result {
            Ok(tl::enums::auth::LoginToken::Token(token)) => Ok(Export::Token(token)),
            Ok(tl::enums::auth::LoginToken::Success(success)) => Ok(Export::Authorized(Box::new(success.authorization))),
            Ok(tl::enums::auth::LoginToken::MigrateTo(_)) => bail!("asked to change the DC twice"),
            Err(e) if e.is("SESSION_PASSWORD_NEEDED") => Ok(Export::PasswordNeeded),
            Err(e) if e.is("AUTH_TOKEN_EXPIRED") || e.is("AUTH_TOKEN_INVALID") => Ok(Export::Stale),
            Err(e) => Err(e).context("QR login"),
        }
    }

    /// What grammers does after its own logins, but does not expose.
    async fn finish(&self, authorization: tl::enums::auth::Authorization) -> Result<User> {
        let tl::enums::auth::Authorization::Authorization(authorization) = authorization else {
            bail!("the account does not exist; sign up with an official client first");
        };
        if let tl::enums::User::User(user) = &authorization.user {
            let info = PeerInfo::User {
                id: user.id,
                auth: user.access_hash.map(PeerAuth::from_hash),
                bot: Some(user.bot),
                is_self: Some(true),
            };
            self.session.cache_peer(info).await?;
        }
        let tl::enums::updates::State::State(state) =
            self.client.invoke(&tl::functions::updates::GetState {}).await?;
        let state = UpdatesState {
            pts: state.pts,
            qts: state.qts,
            date: state.date,
            seq: state.seq,
            channels: Vec::new(),
        };
        self.session.set_update_state(UpdateState::All(state)).await?;
        Ok(self.client.get_me().await?)
    }
}

/// Everywhere the current QR code is shown. It is a credential, so dropping
/// this removes it.
struct QrScreen {
    png: Option<PathBuf>,
    png_written: bool,
    /// Current code as SVG.
    page: Arc<Mutex<String>>,
    _server: JoinSet<()>,
}

impl QrScreen {
    async fn open(options: &Options) -> Self {
        let page = Arc::new(Mutex::new(String::new()));
        let mut server = JoinSet::new();
        if let Some(port) = options.qr_port {
            match TcpListener::bind(("127.0.0.1", port)).await {
                Ok(listener) => {
                    println!("QR web page: http://127.0.0.1:{port}/");
                    server.spawn(serve(listener, Arc::clone(&page)));
                }
                Err(e) => println!("WARNING: no QR web page on port {port}: {e}"),
            }
        }
        Self { png: options.qr_png.clone(), png_written: false, page, _server: server }
    }

    fn show(&mut self, token: &tl::types::auth::LoginToken, generation: u32) -> Result<()> {
        let url = format!("tg://login?token={}", BASE64_URL_SAFE_NO_PAD.encode(&token.token));
        let code = QrCode::new(&url)?;
        *self.page.lock().expect("page lock") = code.render::<svg::Color>().min_dimensions(320, 320).build();
        println!("\n{}\n{url}", code.render::<unicode::Dense1x2>().build());
        let expires_in = (i64::from(token.expires) - now_unix()).max(0);
        println!("(QR code #{generation}, replaced before it expires in {expires_in}s)");
        if let Some(path) = &self.png {
            let written = render_png(&code).and_then(|png| {
                create_parent(path)?;
                Ok(write_private(path, &png)?)
            });
            match written {
                Ok(()) => {
                    self.png_written = true;
                    println!("QR_PNG_UPDATED {} generation={generation} expires_in={expires_in}s", path.display());
                }
                Err(e) => println!("WARNING: cannot write {}: {e:#}", path.display()),
            }
        }
        std::io::stdout().flush()?;
        Ok(())
    }
}

impl Drop for QrScreen {
    fn drop(&mut self) {
        if let Some(path) = self.png.as_ref().filter(|_| self.png_written) {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn render_png(code: &QrCode) -> Result<Vec<u8>> {
    const SCALE: usize = 12;
    const QUIET: usize = 4;
    let modules = code.width();
    let side = (modules + 2 * QUIET) * SCALE;
    let mut pixels = vec![255; side * side];
    for (i, pixel) in pixels.iter_mut().enumerate() {
        let (x, y) = ((i % side / SCALE).wrapping_sub(QUIET), (i / side / SCALE).wrapping_sub(QUIET));
        if x < modules && y < modules && code[(x, y)] == qrcode::Color::Dark {
            *pixel = 0;
        }
    }
    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, side as u32, side as u32);
    encoder.set_color(png::ColorType::Grayscale);
    encoder.write_header()?.write_image_data(&pixels)?;
    Ok(png)
}

async fn serve(listener: TcpListener, page: Arc<Mutex<String>>) {
    loop {
        let Ok((mut stream, _)) = listener.accept().await else {
            sleep(Duration::from_secs(1)).await;
            continue;
        };
        let svg = page.lock().expect("page lock").clone();
        let html = format!(
            "<!doctype html><meta charset=utf-8><meta http-equiv=refresh content=2><title>MuseMaid-Rust login</title>\
             <body style='font-family:sans-serif;text-align:center'><h1>MuseMaid-Rust login</h1>\
             <p>Telegram: Settings &gt; Devices &gt; Link Desktop Device</p>{svg}"
        );
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
             Cache-Control: no-store\r\nConnection: close\r\n\r\n{html}",
            html.len()
        );
        let _ = timeout(Duration::from_secs(2), async {
            let _ = stream.read(&mut [0; 4096]).await;
            stream.write_all(response.as_bytes()).await
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::TempPath;

    #[test]
    fn phone_numbers() {
        assert_eq!(normalize_phone(" +81 (90) 1234-5678").as_deref(), Some("+819012345678"));
        assert_eq!(normalize_phone("0081 90 1234 5678").as_deref(), Some("+819012345678"));
        for bad in ["09012345678", "+12", "+81x9012345", "+0123456789", ""] {
            assert_eq!(normalize_phone(bad), None, "{bad}");
        }
    }

    #[test]
    fn png_has_a_quiet_zone_and_the_code() {
        let code = QrCode::new("tg://login?token=x").unwrap();
        let png = render_png(&code).unwrap();
        let mut reader = png::Decoder::new(png.as_slice()).read_info().unwrap();
        let mut pixels = vec![0; reader.output_buffer_size()];
        let side = reader.next_frame(&mut pixels).unwrap().width as usize;
        assert_eq!(side, (code.width() + 8) * 12);
        // The finder pattern starts dark right after the quiet zone.
        assert_eq!((pixels[0], pixels[48 * side + 47], pixels[48 * side + 48]), (255, 255, 0));
    }

    #[tokio::test]
    async fn password_file_is_read_once() {
        let path = TempPath::new(".pw");
        std::fs::write(&*path, " secret \r\n").unwrap();
        assert_eq!(password_from_file(&path).await.unwrap(), " secret ");
        assert!(!path.exists());
    }
}
