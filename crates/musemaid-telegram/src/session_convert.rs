//! Pyrogram session -> grammers session conversion (OPTIONAL migration).
//!
//! The Rust version normally logs in fresh with its own authorization
//! (see [`crate::login`]), coexisting with the Python instance. This
//! module exists only for the alternative cutover strategy: reuse the
//! existing Pyrogram authorization instead of creating a new one.
//! That must only run while the Python instance is stopped — two
//! clients sharing one auth key race on updates/edits.
//!
//! Formats (researched from the installed Pyrogram source,
//! `pyrogram/storage/sqlite_storage.py`, schema VERSION 7, and from
//! grammers-session 0.12.0 `storages/sqlite.rs`, schema v1):
//!
//! * Pyrogram: SQLite file, one row in
//!   `sessions(dc_id, server_address, port, api_id, test_mode,
//!   auth_key BLOB(256), date, user_id, is_bot)`. Older schema
//!   versions may lack `api_id` (added v3) or `server_address`/`port`
//!   (added v7); missing optional columns are tolerated.
//! * grammers: SQLite file, `PRAGMA user_version = 1`, tables
//!   `dc_home(dc_id)`, `dc_option(dc_id, ipv4, ipv6, auth_key)`,
//!   `peer_info(peer_id, hash, subtype)`,
//!   `update_state(pts, qts, date, seq)`,
//!   `channel_state(peer_id, pts)`. `ipv4`/`ipv6` are socket-address
//!   strings; `peer_id` is the Bot-API dialog id; `subtype` bit 1 =
//!   self, bit 2 = bot.
//!
//! Only the auth key, home DC and self peer are carried over. Peer
//! cache, usernames and update state are deliberately dropped: the
//! client rebuilds them (`updates.getState` on first use), and stale
//! pts/qts from another client is more harmful than a fresh state.
//!
//! The input file is opened read-only and never modified. The output
//! is written to a temporary sibling and renamed into place, mode
//! 0600 on Unix. Existing output is refused unless `overwrite` is set.

use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};
use std::path::{Path, PathBuf};

/// Length of an MTProto permanent authorization key.
pub const AUTH_KEY_LEN: usize = 256;

/// grammers-session SQLite schema version we write.
pub const GRAMMERS_SCHEMA_VERSION: i64 = 1;

/// Statically known production DC options, mirroring
/// grammers-session 0.12.0 `KNOWN_DC_OPTIONS` (ipv4, ipv6, port 443).
/// Kept in sync manually; a unit test cross-checks this table against
/// `SessionData::default()` when the `grammers` feature is on.
pub const KNOWN_DC_OPTIONS: [(i32, Ipv4Addr, Ipv6Addr); 5] = [
    (1, Ipv4Addr::new(149, 154, 175, 53), Ipv6Addr::new(0x2001, 0xb28, 0xf23d, 0xf001, 0, 0, 0, 0xa)),
    (2, Ipv4Addr::new(149, 154, 167, 41), Ipv6Addr::new(0x2001, 0x67c, 0x4e8, 0xf002, 0, 0, 0, 0xa)),
    (3, Ipv4Addr::new(149, 154, 175, 100), Ipv6Addr::new(0x2001, 0xb28, 0xf23d, 0xf003, 0, 0, 0, 0xa)),
    (4, Ipv4Addr::new(149, 154, 167, 92), Ipv6Addr::new(0x2001, 0x67c, 0x4e8, 0xf004, 0, 0, 0, 0xa)),
    (5, Ipv4Addr::new(91, 108, 56, 104), Ipv6Addr::new(0x2001, 0xb28, 0xf23f, 0xf005, 0, 0, 0, 0xa)),
];

/// One row of Pyrogram's `sessions` table, validated.
#[derive(Clone, PartialEq, Eq)]
pub struct PyrogramSession {
    pub dc_id: i32,
    pub server_address: Option<String>,
    pub port: Option<u16>,
    pub api_id: Option<i64>,
    pub test_mode: bool,
    pub auth_key: [u8; AUTH_KEY_LEN],
    /// Pyrogram's last-save timestamp (unix seconds); informational.
    pub date: i64,
    pub user_id: Option<i64>,
    pub is_bot: Option<bool>,
}

// Manual Debug: the auth key is a full account credential.
impl fmt::Debug for PyrogramSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PyrogramSession")
            .field("dc_id", &self.dc_id)
            .field("server_address", &self.server_address)
            .field("port", &self.port)
            .field("api_id", &self.api_id)
            .field("test_mode", &self.test_mode)
            .field("auth_key", &"<256 bytes>")
            .field("date", &self.date)
            .field("user_id", &self.user_id)
            .field("is_bot", &self.is_bot)
            .finish()
    }
}

#[derive(Debug)]
pub enum ConvertError {
    Io(std::io::Error),
    Sqlite(libsql::Error),
    /// No `sessions` row (fresh/never-logged-in Pyrogram file).
    NoSessionRow,
    /// More than one `sessions` row; refusing to guess which is live.
    AmbiguousSessionRows(usize),
    /// `auth_key` missing, wrong length, or all zero.
    InvalidAuthKey(Option<usize>),
    InvalidDcId(i64),
    InvalidUserId(i64),
    /// Test-DC auth keys cannot be pointed at production DCs.
    TestModeUnsupported,
    /// DC is not one of the known production DCs and the Pyrogram row
    /// has no usable server_address/port to build an endpoint from.
    UnknownDcEndpoint(i32),
    OutputExists(PathBuf),
    /// Input and output resolve to the same file.
    SameFile,
}

impl fmt::Display for ConvertError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "io error: {e}"),
            Self::Sqlite(e) => write!(f, "sqlite error: {e}"),
            Self::NoSessionRow => write!(f, "pyrogram session has no sessions row"),
            Self::AmbiguousSessionRows(n) => {
                write!(f, "pyrogram session has {n} sessions rows, expected 1")
            }
            Self::InvalidAuthKey(None) => write!(f, "pyrogram auth_key is NULL (not logged in?)"),
            Self::InvalidAuthKey(Some(n)) => {
                write!(f, "pyrogram auth_key has length {n}, expected {AUTH_KEY_LEN}")
            }
            Self::InvalidDcId(id) => write!(f, "invalid dc_id {id}"),
            Self::InvalidUserId(id) => write!(f, "invalid user_id {id}"),
            Self::TestModeUnsupported => {
                write!(f, "test_mode sessions cannot be converted to production DCs")
            }
            Self::UnknownDcEndpoint(id) => write!(
                f,
                "dc_id {id} is not a known production DC and no server_address/port is stored"
            ),
            Self::OutputExists(p) => {
                write!(f, "output {} already exists (pass overwrite to replace)", p.display())
            }
            Self::SameFile => write!(f, "input and output are the same file"),
        }
    }
}

impl std::error::Error for ConvertError {}

impl From<std::io::Error> for ConvertError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<libsql::Error> for ConvertError {
    fn from(e: libsql::Error) -> Self {
        Self::Sqlite(e)
    }
}

pub type Result<T> = std::result::Result<T, ConvertError>;

/// Summary of a finished conversion. Contains no secrets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConvertReport {
    pub dc_id: i32,
    pub user_id: Option<i64>,
    pub is_bot: Option<bool>,
    pub api_id: Option<i64>,
    pub output: PathBuf,
}

/// Read and validate a Pyrogram session file. Read-only: the file is
/// never modified (no VACUUM, no journal), so this is safe to run
/// against a copy; against the live file it still must not be *used*
/// for a second client while Python is running.
pub async fn read_pyrogram_session(path: &Path) -> Result<PyrogramSession> {
    let db = libsql::Builder::new_local(path)
        .flags(libsql::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .build()
        .await?;
    let conn = db.connect()?;

    // Tolerate older Pyrogram schema versions: api_id (v3+) and
    // server_address/port (v7+) may be absent.
    let mut columns = Vec::new();
    {
        let mut rows = conn.query("PRAGMA table_info(sessions)", ()).await?;
        while let Some(row) = rows.next().await? {
            columns.push(row.get::<String>(1)?);
        }
    }
    if columns.is_empty() {
        return Err(ConvertError::NoSessionRow);
    }
    let col = |name: &str| -> String {
        if columns.iter().any(|c| c == name) {
            name.to_string()
        } else {
            "NULL".to_string()
        }
    };
    let sql = format!(
        "SELECT dc_id, {}, {}, {}, test_mode, auth_key, date, user_id, is_bot FROM sessions",
        col("server_address"),
        col("port"),
        col("api_id"),
    );
    let mut rows = conn.query(&sql, ()).await?;
    let mut found = Vec::new();
    while let Some(row) = rows.next().await? {
        found.push((
            row.get::<i64>(0)?,
            row.get::<Option<String>>(1)?,
            row.get::<Option<i64>>(2)?,
            row.get::<Option<i64>>(3)?,
            row.get::<Option<i64>>(4)?,
            row.get::<Option<Vec<u8>>>(5)?,
            row.get::<i64>(6)?,
            row.get::<Option<i64>>(7)?,
            row.get::<Option<i64>>(8)?,
        ));
    }
    let (dc_id, server_address, port, api_id, test_mode, auth_key, date, user_id, is_bot) =
        match found.len() {
            0 => return Err(ConvertError::NoSessionRow),
            1 => found.into_iter().next().unwrap(),
            n => return Err(ConvertError::AmbiguousSessionRows(n)),
        };

    let auth_key: [u8; AUTH_KEY_LEN] = match auth_key {
        None => return Err(ConvertError::InvalidAuthKey(None)),
        Some(bytes) => bytes
            .try_into()
            .map_err(|v: Vec<u8>| ConvertError::InvalidAuthKey(Some(v.len())))?,
    };
    if auth_key.iter().all(|b| *b == 0) {
        return Err(ConvertError::InvalidAuthKey(Some(AUTH_KEY_LEN)));
    }
    let dc_id = i32::try_from(dc_id).map_err(|_| ConvertError::InvalidDcId(dc_id))?;
    if dc_id <= 0 {
        return Err(ConvertError::InvalidDcId(dc_id as i64));
    }
    if let Some(uid) = user_id {
        if uid <= 0 {
            return Err(ConvertError::InvalidUserId(uid));
        }
    }
    let session = PyrogramSession {
        dc_id,
        server_address: server_address.filter(|s| !s.trim().is_empty()),
        port: port.and_then(|p| u16::try_from(p).ok()).filter(|p| *p != 0),
        api_id: api_id.filter(|id| *id != 0),
        test_mode: test_mode.unwrap_or(0) != 0,
        auth_key,
        date,
        user_id,
        is_bot: is_bot.map(|v| v != 0),
    };
    session.validate_convertible()?;
    Ok(session)
}

impl PyrogramSession {
    /// Checks that must hold before this session can become a
    /// grammers session. Called by [`read_pyrogram_session`]; call it
    /// again for hand-constructed values.
    pub fn validate_convertible(&self) -> Result<()> {
        if self.test_mode {
            return Err(ConvertError::TestModeUnsupported);
        }
        // Resolve the endpoint now so conversion cannot half-succeed.
        self.home_dc_endpoint()?;
        Ok(())
    }

    /// IPv4/IPv6 endpoints for the home DC. Known production DCs use
    /// grammers' table, with the IPv4 address overridden by the one
    /// Pyrogram stored (proven reachable; e.g. DC2 .51 vs .41 are both
    /// valid endpoints). Unknown DCs (e.g. 203) are built from the
    /// stored server_address/port with an IPv4-mapped IPv6.
    pub fn home_dc_endpoint(&self) -> Result<(SocketAddrV4, SocketAddrV6)> {
        let stored_ipv4 = self
            .server_address
            .as_deref()
            .and_then(|s| s.trim().parse::<Ipv4Addr>().ok())
            .map(|ip| SocketAddrV4::new(ip, self.port.unwrap_or(443)));
        if let Some((_, ipv4, ipv6)) = KNOWN_DC_OPTIONS.iter().find(|(id, _, _)| *id == self.dc_id)
        {
            let ipv4 = stored_ipv4.unwrap_or_else(|| SocketAddrV4::new(*ipv4, 443));
            return Ok((ipv4, SocketAddrV6::new(*ipv6, 443, 0, 0)));
        }
        match stored_ipv4 {
            Some(ipv4) => {
                let mapped = ipv4.ip().to_ipv6_mapped();
                Ok((ipv4, SocketAddrV6::new(mapped, ipv4.port(), 0, 0)))
            }
            None => Err(ConvertError::UnknownDcEndpoint(self.dc_id)),
        }
    }

    /// In-memory grammers representation, for import into any
    /// `grammers_session::Session` storage via `import_to`.
    #[cfg(feature = "grammers")]
    pub fn to_session_data(&self) -> Result<grammers_session::SessionData> {
        use grammers_session::types::{DcOption, PeerId, PeerInfo};

        self.validate_convertible()?;
        let mut data = grammers_session::SessionData::default();
        data.home_dc = self.dc_id;
        let (ipv4, ipv6) = self.home_dc_endpoint()?;
        data.dc_options.insert(
            self.dc_id,
            DcOption { id: self.dc_id, ipv4, ipv6, auth_key: Some(self.auth_key) },
        );
        if let Some(user_id) = self.user_id {
            let peer_id = PeerId::user(user_id).ok_or(ConvertError::InvalidUserId(user_id))?;
            data.peer_infos.insert(
                peer_id,
                PeerInfo::User {
                    id: user_id,
                    auth: None,
                    bot: self.is_bot,
                    is_self: Some(true),
                },
            );
        }
        Ok(data)
    }
}

/// Write `session` as a grammers SQLite session file (schema v1).
/// Refuses to overwrite unless `overwrite`; the write goes to a
/// temporary sibling file renamed into place, mode 0600 on Unix.
pub async fn write_grammers_session(
    session: &PyrogramSession,
    output: &Path,
    overwrite: bool,
) -> Result<()> {
    session.validate_convertible()?;
    if output.exists() && !overwrite {
        return Err(ConvertError::OutputExists(output.to_path_buf()));
    }
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let tmp = tmp_sibling(output);
    let _ = std::fs::remove_file(&tmp);
    let result = write_grammers_session_inner(session, &tmp).await;
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, output)?;
    Ok(())
}

fn tmp_sibling(output: &Path) -> PathBuf {
    let mut name = output
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| "session".into());
    name.push(format!(".tmp-{}", std::process::id()));
    output.with_file_name(name)
}

async fn write_grammers_session_inner(session: &PyrogramSession, path: &Path) -> Result<()> {
    let db = libsql::Builder::new_local(path).build().await?;
    let conn = db.connect()?;
    // Schema copied from grammers-session 0.12.0 storages/sqlite.rs
    // migrate_v0_to_v1. If upstream bumps the schema, the round-trip
    // test through SqliteSession::open is what catches it.
    conn.execute_batch(
        "CREATE TABLE dc_home (
            dc_id INTEGER NOT NULL,
            PRIMARY KEY(dc_id));
         CREATE TABLE dc_option (
            dc_id INTEGER NOT NULL,
            ipv4 TEXT NOT NULL,
            ipv6 TEXT NOT NULL,
            auth_key BLOB,
            PRIMARY KEY (dc_id));
         CREATE TABLE peer_info (
            peer_id INTEGER NOT NULL,
            hash INTEGER,
            subtype INTEGER,
            PRIMARY KEY (peer_id));
         CREATE TABLE update_state (
            pts INTEGER NOT NULL,
            qts INTEGER NOT NULL,
            date INTEGER NOT NULL,
            seq INTEGER NOT NULL);
         CREATE TABLE channel_state (
            peer_id INTEGER NOT NULL,
            pts INTEGER NOT NULL,
            PRIMARY KEY (peer_id));",
    )
    .await?;
    let tx = conn.transaction().await?;
    tx.execute("INSERT INTO dc_home VALUES (?1)", libsql::params![session.dc_id])
        .await?;
    for (id, ipv4, ipv6) in KNOWN_DC_OPTIONS {
        let (ipv4, ipv6, auth_key) = if id == session.dc_id {
            let (v4, v6) = session.home_dc_endpoint()?;
            (v4, v6, libsql::Value::Blob(session.auth_key.to_vec()))
        } else {
            (
                SocketAddrV4::new(ipv4, 443),
                SocketAddrV6::new(ipv6, 443, 0, 0),
                libsql::Value::Null,
            )
        };
        tx.execute(
            "INSERT INTO dc_option VALUES (?1, ?2, ?3, ?4)",
            libsql::params![id, ipv4.to_string(), ipv6.to_string(), auth_key],
        )
        .await?;
    }
    if !KNOWN_DC_OPTIONS.iter().any(|(id, _, _)| *id == session.dc_id) {
        let (ipv4, ipv6) = session.home_dc_endpoint()?;
        tx.execute(
            "INSERT INTO dc_option VALUES (?1, ?2, ?3, ?4)",
            libsql::params![
                session.dc_id,
                ipv4.to_string(),
                ipv6.to_string(),
                libsql::Value::Blob(session.auth_key.to_vec())
            ],
        )
        .await?;
    }
    if let Some(user_id) = session.user_id {
        // subtype bits: 1 = self, 2 = bot (grammers PeerSubtype).
        let subtype: i64 = 1 | if session.is_bot == Some(true) { 2 } else { 0 };
        tx.execute(
            "INSERT INTO peer_info VALUES (?1, NULL, ?2)",
            libsql::params![user_id, subtype],
        )
        .await?;
    }
    tx.commit().await?;
    conn.execute(
        &format!("PRAGMA user_version = {GRAMMERS_SCHEMA_VERSION}"),
        (),
    )
    .await?;
    drop(conn);
    drop(db);
    restrict_permissions(path)?;
    Ok(())
}

#[cfg(unix)]
fn restrict_permissions(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) -> Result<()> {
    Ok(())
}

/// CLI-shaped entry point: convert a Pyrogram session file to a
/// grammers session file. Refuses to overwrite `output` and refuses
/// `input == output`. See module docs for the safety rules — in
/// particular, only *use* the result while Python is stopped.
///
/// Async because libsql (the SQLite engine grammers-session itself
/// uses) is async; [`convert_blocking`] wraps it for sync callers.
pub async fn convert(input: &Path, output: &Path) -> Result<ConvertReport> {
    convert_with_options(input, output, false).await
}

pub async fn convert_with_options(
    input: &Path,
    output: &Path,
    overwrite: bool,
) -> Result<ConvertReport> {
    if let (Ok(a), Ok(b)) = (std::fs::canonicalize(input), std::fs::canonicalize(output)) {
        if a == b {
            return Err(ConvertError::SameFile);
        }
    }
    let session = read_pyrogram_session(input).await?;
    write_grammers_session(&session, output, overwrite).await?;
    Ok(ConvertReport {
        dc_id: session.dc_id,
        user_id: session.user_id,
        is_bot: session.is_bot,
        api_id: session.api_id,
        output: output.to_path_buf(),
    })
}

/// Blocking [`convert`] for non-async callers. Must not be called
/// from within a tokio runtime.
pub fn convert_blocking(input: &Path, output: &Path) -> Result<ConvertReport> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(convert(input, output))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;

    fn run<T>(fut: impl Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(fut)
    }

    fn synthetic_key() -> [u8; AUTH_KEY_LEN] {
        let mut key = [0u8; AUTH_KEY_LEN];
        for (i, b) in key.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(31).wrapping_add(7);
        }
        key
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "musemaid-session-convert-test-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    async fn open(path: &Path) -> libsql::Connection {
        libsql::Builder::new_local(path)
            .build()
            .await
            .unwrap()
            .connect()
            .unwrap()
    }

    async fn scalar_i64(path: &Path, sql: &str) -> i64 {
        let conn = open(path).await;
        let mut rows = conn.query(sql, ()).await.unwrap();
        rows.next().await.unwrap().unwrap().get::<i64>(0).unwrap()
    }

    /// Fabricate a Pyrogram session DB (schema v7 shape) with
    /// synthetic data only.
    #[allow(clippy::too_many_arguments)]
    fn write_pyrogram_fixture(
        path: &Path,
        dc_id: i64,
        server: Option<&str>,
        port: Option<i64>,
        test_mode: i64,
        auth_key: Option<&[u8]>,
        user_id: Option<i64>,
        is_bot: Option<i64>,
    ) {
        let path = path.to_path_buf();
        let server = server.map(str::to_string);
        let auth_key = auth_key.map(|k| k.to_vec());
        run(async move {
            let conn = open(&path).await;
            conn.execute_batch(
                "CREATE TABLE sessions (
                    dc_id INTEGER PRIMARY KEY,
                    server_address TEXT,
                    port INTEGER,
                    api_id INTEGER,
                    test_mode INTEGER,
                    auth_key BLOB,
                    date INTEGER NOT NULL,
                    user_id INTEGER,
                    is_bot INTEGER
                );
                CREATE TABLE version (number INTEGER PRIMARY KEY);
                INSERT INTO version VALUES (7);",
            )
            .await
            .unwrap();
            conn.execute(
                "INSERT INTO sessions VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                libsql::params![
                    dc_id,
                    server,
                    port,
                    1234567_i64,
                    test_mode,
                    auth_key.map(libsql::Value::Blob).unwrap_or(libsql::Value::Null),
                    1700000000_i64,
                    user_id,
                    is_bot
                ],
            )
            .await
            .unwrap();
        });
    }

    #[test]
    fn convert_round_trip_synthetic() {
        let dir = temp_dir("roundtrip");
        let input = dir.join("legacy.session");
        let output = dir.join("musemaid.session");
        let key = synthetic_key();
        write_pyrogram_fixture(
            &input,
            2,
            Some("149.154.167.51"),
            Some(443),
            0,
            Some(&key),
            Some(424242),
            Some(0),
        );

        let report = run(convert(&input, &output)).unwrap();
        assert_eq!(report.dc_id, 2);
        assert_eq!(report.user_id, Some(424242));
        assert_eq!(report.is_bot, Some(false));
        assert_eq!(report.api_id, Some(1234567));

        run(async {
            assert_eq!(scalar_i64(&output, "PRAGMA user_version").await, GRAMMERS_SCHEMA_VERSION);
            assert_eq!(scalar_i64(&output, "SELECT dc_id FROM dc_home").await, 2);
            let conn = open(&output).await;
            let mut rows = conn
                .query("SELECT ipv4, auth_key FROM dc_option WHERE dc_id = 2", ())
                .await
                .unwrap();
            let row = rows.next().await.unwrap().unwrap();
            // Pyrogram's stored endpoint wins over grammers' default.
            assert_eq!(row.get::<String>(0).unwrap(), "149.154.167.51:443");
            assert_eq!(row.get::<Vec<u8>>(1).unwrap(), key.to_vec());
            assert_eq!(
                scalar_i64(
                    &output,
                    "SELECT COUNT(*) FROM dc_option WHERE dc_id != 2 AND auth_key IS NOT NULL"
                )
                .await,
                0
            );
            assert_eq!(scalar_i64(&output, "SELECT COUNT(*) FROM dc_option").await, 5);
            let mut rows = conn
                .query("SELECT peer_id, subtype FROM peer_info", ())
                .await
                .unwrap();
            let row = rows.next().await.unwrap().unwrap();
            assert_eq!(row.get::<i64>(0).unwrap(), 424242);
            assert_eq!(row.get::<i64>(1).unwrap(), 1);
        });

        // Output is not overwritten by a second run; overwrite works;
        // input == output is refused.
        assert!(matches!(
            run(convert(&input, &output)),
            Err(ConvertError::OutputExists(_))
        ));
        assert!(run(convert_with_options(&input, &output, true)).is_ok());
        assert!(matches!(
            run(convert(&input, &input)),
            Err(ConvertError::SameFile)
        ));
        // Blocking wrapper agrees.
        let output2 = dir.join("out2.session");
        assert!(convert_blocking(&input, &output2).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn output_permissions_are_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("perms");
        let input = dir.join("in.session");
        let output = dir.join("out.session");
        write_pyrogram_fixture(&input, 4, None, None, 0, Some(&synthetic_key()), None, None);
        run(convert(&input, &output)).unwrap();
        let mode = std::fs::metadata(&output).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_bad_inputs() {
        let dir = temp_dir("bad");

        let p = dir.join("null.session");
        write_pyrogram_fixture(&p, 2, None, None, 0, None, None, None);
        assert!(matches!(
            run(read_pyrogram_session(&p)),
            Err(ConvertError::InvalidAuthKey(None))
        ));

        let p = dir.join("short.session");
        write_pyrogram_fixture(&p, 2, None, None, 0, Some(&[1u8; 32]), None, None);
        assert!(matches!(
            run(read_pyrogram_session(&p)),
            Err(ConvertError::InvalidAuthKey(Some(32)))
        ));

        let p = dir.join("zero.session");
        write_pyrogram_fixture(&p, 2, None, None, 0, Some(&[0u8; 256]), None, None);
        assert!(matches!(
            run(read_pyrogram_session(&p)),
            Err(ConvertError::InvalidAuthKey(Some(256)))
        ));

        let p = dir.join("test.session");
        write_pyrogram_fixture(&p, 2, None, None, 1, Some(&synthetic_key()), Some(1), Some(0));
        assert!(matches!(
            run(read_pyrogram_session(&p)),
            Err(ConvertError::TestModeUnsupported)
        ));

        let p = dir.join("empty.session");
        write_pyrogram_fixture(&p, 2, None, None, 0, Some(&synthetic_key()), None, None);
        run(async {
            open(&p)
                .await
                .execute("DELETE FROM sessions", ())
                .await
                .unwrap();
        });
        assert!(matches!(
            run(read_pyrogram_session(&p)),
            Err(ConvertError::NoSessionRow)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_schema_without_optional_columns() {
        // Pre-v3 shape: no api_id, no server_address/port.
        let dir = temp_dir("old");
        let input = dir.join("old.session");
        let output = dir.join("out.session");
        run(async {
            let conn = open(&input).await;
            conn.execute_batch(
                "CREATE TABLE sessions (
                    dc_id INTEGER PRIMARY KEY,
                    test_mode INTEGER,
                    auth_key BLOB,
                    date INTEGER NOT NULL,
                    user_id INTEGER,
                    is_bot INTEGER
                );",
            )
            .await
            .unwrap();
            conn.execute(
                "INSERT INTO sessions VALUES (5, 0, ?1, 1700000000, 777, 1)",
                libsql::params![libsql::Value::Blob(synthetic_key().to_vec())],
            )
            .await
            .unwrap();
        });

        let report = run(convert(&input, &output)).unwrap();
        assert_eq!(report.dc_id, 5);
        assert_eq!(report.api_id, None);
        assert_eq!(report.is_bot, Some(true));
        assert_eq!(
            run(scalar_i64(&output, "SELECT subtype FROM peer_info")),
            3 // self | bot
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_dc_needs_stored_endpoint() {
        let dir = temp_dir("dc203");
        let key = synthetic_key();

        let p = dir.join("noaddr.session");
        write_pyrogram_fixture(&p, 203, None, None, 0, Some(&key), Some(9), Some(0));
        assert!(matches!(
            run(read_pyrogram_session(&p)),
            Err(ConvertError::UnknownDcEndpoint(203))
        ));

        let p = dir.join("addr.session");
        let out = dir.join("out.session");
        write_pyrogram_fixture(
            &p,
            203,
            Some("91.105.192.100"),
            Some(443),
            0,
            Some(&key),
            Some(9),
            Some(0),
        );
        run(convert(&p, &out)).unwrap();
        run(async {
            let conn = open(&out).await;
            let mut rows = conn
                .query("SELECT ipv4 FROM dc_option WHERE dc_id = 203", ())
                .await
                .unwrap();
            let row = rows.next().await.unwrap().unwrap();
            assert_eq!(row.get::<String>(0).unwrap(), "91.105.192.100:443");
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn debug_redacts_auth_key() {
        let session = PyrogramSession {
            dc_id: 2,
            server_address: None,
            port: None,
            api_id: None,
            test_mode: false,
            auth_key: synthetic_key(),
            date: 0,
            user_id: Some(1),
            is_bot: Some(false),
        };
        let dbg = format!("{session:?}");
        assert!(dbg.contains("<256 bytes>"));
        assert!(!dbg.contains("7, 38"));
    }

    /// Cross-check our hardcoded DC table and written file against the
    /// real grammers-session storage. This is the test that catches
    /// upstream schema drift.
    #[cfg(feature = "grammers")]
    #[test]
    fn grammers_opens_converted_file() {
        use grammers_session::storages::SqliteSession;
        use grammers_session::Session as _;

        // Table parity with SessionData::default().
        let default = grammers_session::SessionData::default();
        assert_eq!(default.dc_options.len(), KNOWN_DC_OPTIONS.len());
        for (id, ipv4, ipv6) in KNOWN_DC_OPTIONS {
            let opt = &default.dc_options[&id];
            assert_eq!(opt.ipv4, SocketAddrV4::new(ipv4, 443));
            assert_eq!(opt.ipv6, SocketAddrV6::new(ipv6, 443, 0, 0));
            assert_eq!(opt.auth_key, None);
        }

        let dir = temp_dir("grammers-open");
        let input = dir.join("in.session");
        let output = dir.join("out.session");
        let key = synthetic_key();
        write_pyrogram_fixture(
            &input,
            1,
            Some("149.154.175.53"),
            Some(443),
            0,
            Some(&key),
            Some(31337),
            Some(0),
        );
        run(convert(&input, &output)).unwrap();

        // Also exercise to_session_data().
        let parsed = run(read_pyrogram_session(&input)).unwrap();
        let data = parsed.to_session_data().unwrap();
        assert_eq!(data.home_dc, 1);
        assert_eq!(data.dc_options[&1].auth_key, Some(key));
        assert_eq!(data.peer_infos.len(), 1);

        run(async {
            let session = SqliteSession::open(&output).await.unwrap();
            assert_eq!(session.home_dc_id().unwrap(), 1);
            let opt = session.dc_option(1).unwrap().unwrap();
            assert_eq!(opt.auth_key, Some(key));
            let peer = session
                .peer(grammers_session::types::PeerId::self_user())
                .await
                .unwrap()
                .unwrap();
            match peer {
                grammers_session::types::PeerInfo::User { id, is_self, bot, .. } => {
                    assert_eq!(id, 31337);
                    assert_eq!(is_self, Some(true));
                    assert_eq!(bot, Some(false));
                }
                other => panic!("unexpected peer {other:?}"),
            }
        });
        let _ = std::fs::remove_dir_all(&dir);
    }
}
