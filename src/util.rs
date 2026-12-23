use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

const EGRESS_PROXY: &str = "http://hatch-egress-proxy:3128";
const OUTPUT_LIMIT: usize = 20_000;

pub fn now_unix() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// Process-unique number; the clock keeps it distinct across restarts.
pub fn unique_id() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
    nanos ^ COUNTER.fetch_add(1, Ordering::Relaxed).wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

pub fn home_path(relative: &str) -> PathBuf {
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty());
    home.map_or_else(|| "/home/hatch".into(), PathBuf::from).join(relative)
}

pub fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

pub fn create_parent(path: &Path) -> std::io::Result<()> {
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => std::fs::create_dir_all(dir),
        _ => Ok(()),
    }
}

/// Atomically replace `path`; the content is never readable by other users.
pub fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    create_parent(path)?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = path.with_file_name(format!(".{name}.{:x}.tmp", unique_id()));
    let result = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut file| {
            file.write_all(data)?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&tmp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

pub fn restrict_session(path: &Path) {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut file = path.as_os_str().to_os_string();
        file.push(suffix);
        let _ = std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600));
    }
}

/// Uniquely named temporary path, removed on drop.
pub struct TempPath(PathBuf);

impl TempPath {
    pub fn new(suffix: &str) -> Self {
        Self(std::env::temp_dir().join(format!("musemaid-{:x}{suffix}", unique_id())))
    }

    /// In `dir`, so that it can be renamed to files there.
    pub fn within(dir: &Path) -> Self {
        Self(dir.join(format!(".musemaid-{:x}", unique_id())))
    }
}

impl std::ops::Deref for TempPath {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempPath {
    fn drop(&mut self) {
        let _ = if self.0.is_dir() { std::fs::remove_dir_all(&self.0) } else { std::fs::remove_file(&self.0) };
    }
}

/// Run a shell command for at most 30 s; returns stdout and stderr, capped.
pub async fn shell(command: &str) -> Result<String> {
    let mut cmd = Command::new("timeout");
    cmd.args(["30", "sh", "-c", &format!("exec 2>&1\n{command}")])
        .envs([("TERM", "dumb"), ("NO_COLOR", "1"), ("CLICOLOR", "0")])
        .stdin(Stdio::null())
        .stdout(Stdio::piped());
    for name in ["MUSEMAID_API_HASH", "MUSEMAID_API_ID", "MUSEMAID_PROXY"] {
        cmd.env_remove(name);
    }
    // curl reads only the lowercase http_proxy.
    for (lower, upper) in [("http_proxy", "HTTP_PROXY"), ("https_proxy", "HTTPS_PROXY")] {
        if std::env::var_os(lower).is_none() {
            cmd.env(lower, std::env::var(upper).unwrap_or_else(|_| EGRESS_PROXY.into()));
        }
    }
    let mut child = cmd.spawn()?;
    let mut output = Vec::new();
    let stdout = child.stdout.take().context("no stdout")?;
    stdout.take(OUTPUT_LIMIT as u64 + 1).read_to_end(&mut output).await?;
    child.wait().await?;
    Ok(cap_output(&output))
}

fn cap_output(output: &[u8]) -> String {
    let mut text = String::from_utf8_lossy(output).into_owned();
    if text.len() > OUTPUT_LIMIT {
        text.truncate(text.floor_char_boundary(OUTPUT_LIMIT));
        text.push_str("\n[truncated]");
    }
    text.trim().to_string()
}

/// Run a program for at most `secs`; returns stdout, or an error with stderr.
pub async fn run(secs: u32, program: &str, args: &[&str]) -> Result<Vec<u8>> {
    output(Command::new("timeout").arg(secs.to_string()).arg(program).args(args)).await.with_context(|| program.to_string())
}

/// Stdout of a command, or an error with its stderr.
pub async fn output(command: &mut Command) -> Result<Vec<u8>> {
    let output = command.stdin(Stdio::null()).kill_on_drop(true).output().await?;
    if !output.status.success() {
        bail!("{}: {}", output.status, String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(output.stdout)
}

/// curl with the proxy and CA bundle of the environment.
pub fn curl() -> Command {
    let mut command = Command::new("curl");
    command.args(["-sS", "--connect-timeout", "10"]).kill_on_drop(true);
    let proxy = ["https_proxy", "http_proxy", "HTTPS_PROXY", "HTTP_PROXY"].iter().find_map(|name| env_nonempty(name));
    match proxy {
        Some(proxy) => command.args(["-x", &proxy]),
        None => command.args(["--noproxy", "*"]),
    };
    let bundles = [env_nonempty("SSL_CERT_FILE"), Some("/run/hatch/egress-tls/ca-bundle.pem".into())];
    if let Some(bundle) = bundles.into_iter().flatten().find(|path| Path::new(path).exists()) {
        command.args(["--cacert", &bundle]);
    }
    command
}

pub async fn http_get(url: &str) -> Result<Vec<u8>> {
    output(curl().args(["-f", "-m", "30", "--", url])).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_is_capped_on_a_character_boundary() {
        assert_eq!(cap_output("中".repeat(6_667).as_bytes()), "中".repeat(6_666) + "\n[truncated]");
    }

    #[tokio::test]
    async fn endless_shell_output_stops_at_the_cap() {
        assert!(shell("yes").await.unwrap().ends_with("[truncated]"));
        assert_eq!(shell("echo a; echo b >&2").await.unwrap(), "a\nb");
    }

    #[test]
    fn private_files_are_replaced_with_mode_600() {
        let path = TempPath::new(".txt");
        std::fs::write(&*path, "old").unwrap();
        write_private(&path, b"new").unwrap();
        assert_eq!(std::fs::read(&*path).unwrap(), b"new");
        assert_eq!(std::fs::metadata(&*path).unwrap().permissions().mode() & 0o777, 0o600);
    }
}
