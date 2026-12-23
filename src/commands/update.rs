use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use anyhow::{ensure, Context, Result};
use serde_json::Value;

use super::system::{install_dir, temp_dir};
use crate::context::Ctx;
use crate::markdown::escape;
use crate::util::run;

const LATEST_RELEASE: &str = "https://api.github.com/repos/midori01/MuseMaid-Rust/releases/latest";
const BINARIES: [&str; 2] = ["musemaid", "login"];

pub async fn run_update(ctx: &Ctx) -> Result<()> {
    ctx.edit("Checking for updates...").await?;
    let release = run(180, "curl", &["-fsSL", "-H", "Accept: application/vnd.github+json", LATEST_RELEASE]).await?;
    let release: Value = serde_json::from_slice(&release)?;
    let tag = release["tag_name"].as_str().context("the release has no tag")?;
    if ctx.args != "force" && tag.trim_start_matches('v') == crate::VERSION {
        return ctx.edit(&format!("Already up to date ({}).", escape(tag))).await;
    }
    install(&release, tag).await?;
    ctx.restart(&format!("Updated to {}. Restarting…", escape(tag))).await;
    Ok(())
}

async fn install(release: &Value, tag: &str) -> Result<()> {
    let package = format!("musemaid-rust-{tag}-linux-{}", std::env::consts::ARCH);
    let archive = format!("{package}.tar.gz");
    let checksum = format!("{archive}.sha256");
    let temp = temp_dir()?;
    let path = |name: &str| temp.join(name).to_string_lossy().into_owned();
    for name in [&archive, &checksum] {
        run(180, "curl", &["-fsSL", "-o", &path(name), asset_url(release, name)?]).await?;
    }
    let digest = run(60, "sha256sum", &[&path(&archive)]).await?;
    let expected = fs::read_to_string(temp.join(&checksum))?;
    let first_word = |text: &str| text.split_whitespace().next().unwrap_or_default().to_string();
    ensure!(first_word(&String::from_utf8_lossy(&digest)) == first_word(&expected), "checksum mismatch");
    // Without --no-same-owner, root's tar tries to chown, which the service's
    // empty capability set forbids.
    run(180, "tar", &["--no-same-owner", "-xzf", &path(&archive), "-C", &path("")]).await?;

    let package = temp.join(package);
    smoke_test(&package).await?;
    let dir = install_dir()?;
    back_up(&dir)?;
    if let Err(e) = async { swap(&package, &dir)?; smoke_test(&dir).await }.await {
        roll_back(&dir)?;
        return Err(e.context("rolled back"));
    }
    Ok(())
}

fn asset_url<'a>(release: &'a Value, name: &str) -> Result<&'a str> {
    let mut assets = release["assets"].as_array().into_iter().flatten();
    let asset = assets.find(|asset| asset["name"] == name).with_context(|| format!("the release has no {name}"))?;
    asset["browser_download_url"].as_str().context("the asset has no URL")
}

async fn smoke_test(dir: &Path) -> Result<()> {
    let binary = dir.join("musemaid");
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755))?;
    run(30, &binary.to_string_lossy(), &["--version"]).await?;
    Ok(())
}

/// Keep the binaries as `.bak`; a partial copy never gets that name.
fn back_up(dir: &Path) -> Result<()> {
    for name in BINARIES {
        let backup = dir.join(format!("{name}.bak"));
        let _ = fs::remove_file(&backup);
        if dir.join(name).exists() {
            let staged = dir.join(format!(".{name}.bak"));
            fs::copy(dir.join(name), &staged)?;
            fs::rename(&staged, &backup)?;
        }
    }
    Ok(())
}

/// Replace the binaries by rename: a running one cannot be written to.
fn swap(package: &Path, dir: &Path) -> Result<()> {
    for name in BINARIES {
        let staged = dir.join(format!(".{name}.new"));
        fs::copy(package.join(name), &staged)?;
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o755))?;
        fs::rename(&staged, dir.join(name))?;
    }
    Ok(())
}

fn roll_back(dir: &Path) -> Result<()> {
    for name in BINARIES {
        let backup = dir.join(format!("{name}.bak"));
        if backup.exists() {
            fs::rename(&backup, dir.join(name))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assets_match_by_exact_name() {
        let release = serde_json::json!({"assets": [
            {"name": "a.tar.gz.sha256", "browser_download_url": "sum"},
            {"name": "a.tar.gz", "browser_download_url": "archive"},
        ]});
        assert_eq!(asset_url(&release, "a.tar.gz").unwrap(), "archive");
        assert_eq!(asset_url(&release, "a.tar.gz.sha256").unwrap(), "sum");
        assert!(asset_url(&release, "a").is_err());
    }

    #[test]
    fn swap_and_roll_back() {
        let root = temp_dir().unwrap();
        let (package, live) = (root.join("new"), root.join("live"));
        for (dir, content) in [(&package, "new"), (&live, "old")] {
            fs::create_dir(dir).unwrap();
            for name in BINARIES {
                fs::write(dir.join(name), content).unwrap();
            }
        }
        let contents = || BINARIES.map(|name| fs::read_to_string(live.join(name)).unwrap());
        back_up(&live).unwrap();
        swap(&package, &live).unwrap();
        assert_eq!(contents(), ["new", "new"]);
        roll_back(&live).unwrap();
        assert_eq!(contents(), ["old", "old"]);
    }
}
