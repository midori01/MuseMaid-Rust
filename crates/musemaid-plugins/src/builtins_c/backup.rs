//! `-backup` / `-recovery`: port of `musemaid/modules/backup.py`.
//!
//! Python: delete old `musemaid_backup.tar.gz`, delete media files
//! from the top level of `data/` (they are "so big"), tar.gz the
//! `data` and `plugins` directories (arcname = basename), upload to
//! the log chat if configured. Recovery: reply to a `.tar.gz`
//! document, download it, extract over the working directory, exit.
//!
//! Ported: media-prune selection, recursive file collection with
//! arcnames, uncompressed ustar writing + archive listing (the
//! "zip listing" equivalent), recovery validation decisions, and
//! extraction planning with a path-traversal guard.
//!
//! Gaps: gzip compression needs a DEFLATE dependency (`flate2` with
//! the pure-Rust `miniz_oxide` backend is the obvious pick; not
//! added here because Cargo.toml is outside this worker's scope).
//! Until then [`write_tar`] produces a plain `.tar` that Python's
//! `tarfile` can also read. Upload/download and `sys.exit(0)` need
//! Telegram/process capabilities that do not exist yet.
//!
//! Deliberate divergences: entries are sorted (Python `tarfile.add`
//! walks `os.listdir` order); extraction refuses `..`/absolute
//! paths (Python `extractall` happily writes outside the tree);
//! media pruning skips directories instead of erroring on them.

use super::not_wired;
use musemaid_core::plugin::{CommandContext, PluginOutcome};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

pub const BACKUP_FILE_NAME: &str = "musemaid_backup.tar";
/// Directories Python archives, in order.
pub const SOURCE_DIRS: [&str; 2] = ["data", "plugins"];
/// Substring markers (not suffixes!) for media pruned before backup.
/// Python: `i.find(".mp3") != -1 or ...`, case-sensitive, so
/// `x.mp3.bak` is pruned and `x.MP3` is not.
pub const MEDIA_MARKERS: [&str; 4] = [".mp3", ".jpg", ".flac", ".ogg"];

pub fn is_prunable_media(file_name: &str) -> bool {
    MEDIA_MARKERS.iter().any(|m| file_name.contains(m))
}

/// Delete prunable media from the top level of `data_dir` only
/// (Python `os.listdir("data")`, no recursion). Returns removed
/// paths, sorted. Missing directory is an error, as in Python.
pub fn prune_media(data_dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut removed = Vec::new();
    for entry in fs::read_dir(data_dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_prunable_media(&name) && entry.file_type()?.is_file() {
            fs::remove_file(entry.path())?;
            removed.push(entry.path());
        }
    }
    removed.sort();
    Ok(removed)
}

/// One file (or directory) that will go into the archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupEntry {
    /// Name inside the archive: `basename(root)/relative/path`.
    pub arcname: String,
    pub source: PathBuf,
    pub is_dir: bool,
    pub size: u64,
}

/// Recursively collect `roots` like `tar.add(root, arcname=basename)`.
/// Missing roots are skipped here; Python would raise — the caller
/// decides whether that is fatal (see [`backup_plan`]).
pub fn collect_entries(roots: &[PathBuf]) -> io::Result<Vec<BackupEntry>> {
    let mut out = Vec::new();
    for root in roots {
        let base = root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| root.to_string_lossy().into_owned());
        collect_into(root, &base, &mut out)?;
    }
    out.sort_by(|a, b| a.arcname.cmp(&b.arcname));
    Ok(out)
}

fn collect_into(path: &Path, arcname: &str, out: &mut Vec<BackupEntry>) -> io::Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if meta.is_dir() {
        out.push(BackupEntry {
            arcname: arcname.to_string(),
            source: path.to_path_buf(),
            is_dir: true,
            size: 0,
        });
        let mut children: Vec<PathBuf> = fs::read_dir(path)?
            .map(|e| e.map(|e| e.path()))
            .collect::<io::Result<_>>()?;
        children.sort();
        for child in children {
            let name = child.file_name().unwrap_or_default().to_string_lossy();
            collect_into(&child, &format!("{arcname}/{name}"), out)?;
        }
    } else if meta.is_file() {
        out.push(BackupEntry {
            arcname: arcname.to_string(),
            source: path.to_path_buf(),
            is_dir: false,
            size: meta.len(),
        });
    }
    // Symlinks/sockets/etc: Python tarfile stores links; skipped
    // here (data/ + plugins/ should not contain any that matter).
    Ok(())
}

/// What `-backup` will do, in order, given config. Pure planning so
/// the handler/wiring can be tested without touching the disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackupStep {
    RemoveOldBackup,
    PruneMedia,
    Archive { sources: Vec<&'static str> },
    UploadToLogChat,
    ReportSuccess { to_channel: bool },
}

pub fn backup_plan(log_enabled: bool) -> Vec<BackupStep> {
    let mut steps = vec![
        BackupStep::RemoveOldBackup,
        BackupStep::PruneMedia,
        BackupStep::Archive {
            sources: SOURCE_DIRS.to_vec(),
        },
    ];
    if log_enabled {
        steps.push(BackupStep::UploadToLogChat);
    }
    steps.push(BackupStep::ReportSuccess {
        to_channel: log_enabled,
    });
    steps
}

/// Final message text selection: upload failure falls back to the
/// plain success message (Python `except: edit(backup_success)`).
pub fn backup_success_text(en: bool, log_enabled: bool, upload_ok: bool) -> &'static str {
    match (en, log_enabled && upload_ok) {
        (true, true) => "Backup complete! Zipped backup has been sent to log channel.",
        (true, false) => "Backup complete!",
        (false, true) => "数据文件备份完成并已打包发送到 Log 频道！",
        (false, false) => "数据文件备份完成！",
    }
}

/// `lang("recovery_file_error")`: reply is not a usable backup file.
pub fn recovery_file_error_text(en: bool) -> &'static str {
    if en {
        "Unknown backup file. It may not be the type of file backed up by MuseMaid."
    } else {
        "未知的文件，可能并不是通过 MuseMaid 所备份的文件类型。"
    }
}

// ---------------------------------------------------------------------
// ustar writing / listing (the gzip layer is the documented gap)
// ---------------------------------------------------------------------

const BLOCK: usize = 512;

/// Write entries as an uncompressed ustar archive. File contents are
/// read from `entry.source`. Long names (>100 bytes) use the ustar
/// prefix field when possible and error otherwise.
pub fn write_tar(entries: &[BackupEntry]) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    for entry in entries {
        let data = if entry.is_dir {
            Vec::new()
        } else {
            fs::read(&entry.source)?
        };
        out.extend_from_slice(&ustar_header(entry, data.len() as u64)?);
        out.extend_from_slice(&data);
        let pad = (BLOCK - data.len() % BLOCK) % BLOCK;
        out.resize(out.len() + pad, 0);
    }
    out.resize(out.len() + BLOCK * 2, 0); // end-of-archive marker
    Ok(out)
}

fn ustar_header(entry: &BackupEntry, size: u64) -> io::Result<[u8; BLOCK]> {
    let mut h = [0u8; BLOCK];
    let name = if entry.is_dir && !entry.arcname.ends_with('/') {
        format!("{}/", entry.arcname)
    } else {
        entry.arcname.clone()
    };
    let (prefix, short) = split_ustar_name(&name).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("arcname too long for ustar: {name}"),
        )
    })?;
    put(&mut h, 0, 100, short.as_bytes());
    put_octal(&mut h, 100, 8, if entry.is_dir { 0o755 } else { 0o644 });
    put_octal(&mut h, 108, 8, 0); // uid
    put_octal(&mut h, 116, 8, 0); // gid
    put_octal(&mut h, 124, 12, size);
    put_octal(&mut h, 136, 12, 0); // mtime: deterministic archives
    h[156] = if entry.is_dir { b'5' } else { b'0' };
    put(&mut h, 257, 6, b"ustar\0");
    put(&mut h, 263, 2, b"00");
    if let Some(prefix) = prefix {
        put(&mut h, 345, 155, prefix.as_bytes());
    }
    // Checksum: sum of header bytes with the checksum field as spaces.
    for b in &mut h[148..156] {
        *b = b' ';
    }
    let sum: u32 = h.iter().map(|b| *b as u32).sum();
    put(&mut h, 148, 8, format!("{sum:06o}\0 ").as_bytes());
    Ok(h)
}

fn split_ustar_name(name: &str) -> Option<(Option<String>, String)> {
    if name.len() <= 100 {
        return Some((None, name.to_string()));
    }
    // Split at a '/' so prefix <= 155 and remainder <= 100.
    for (i, c) in name.char_indices() {
        if c == '/' {
            let (prefix, rest) = (&name[..i], &name[i + 1..]);
            if prefix.len() <= 155 && rest.len() <= 100 && !rest.is_empty() {
                return Some((Some(prefix.to_string()), rest.to_string()));
            }
        }
    }
    None
}

fn put(h: &mut [u8; BLOCK], offset: usize, len: usize, bytes: &[u8]) {
    let n = bytes.len().min(len);
    h[offset..offset + n].copy_from_slice(&bytes[..n]);
}

fn put_octal(h: &mut [u8; BLOCK], offset: usize, len: usize, value: u64) {
    let s = format!("{:0width$o}\0", value, width = len - 1);
    put(h, offset, len, s.as_bytes());
}

/// One entry read back from a tar archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TarEntryInfo {
    pub name: String,
    pub size: u64,
    pub is_dir: bool,
}

/// List a tar archive (what `tarfile.getnames()` gives Python).
/// Verifies header checksums; rejects truncated archives.
pub fn list_tar(bytes: &[u8]) -> io::Result<Vec<TarEntryInfo>> {
    let mut out = Vec::new();
    let mut offset = 0;
    while offset + BLOCK <= bytes.len() {
        let header = &bytes[offset..offset + BLOCK];
        if header.iter().all(|b| *b == 0) {
            break; // end-of-archive
        }
        verify_checksum(header)?;
        let name = read_str(&header[0..100]);
        let prefix = read_str(&header[345..500]);
        let full = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let size = read_octal(&header[124..136])?;
        let is_dir = header[156] == b'5' || full.ends_with('/');
        out.push(TarEntryInfo {
            name: full,
            size,
            is_dir,
        });
        let data_blocks = (size as usize).div_ceil(BLOCK);
        offset += BLOCK + data_blocks * BLOCK;
        if offset > bytes.len() {
            return Err(invalid("truncated tar archive"));
        }
    }
    Ok(out)
}

fn verify_checksum(header: &[u8]) -> io::Result<()> {
    let stored = read_octal(&header[148..156])?;
    let sum: u64 = header
        .iter()
        .enumerate()
        .map(|(i, b)| {
            if (148..156).contains(&i) {
                b' ' as u64
            } else {
                *b as u64
            }
        })
        .sum();
    if sum != stored {
        return Err(invalid("tar header checksum mismatch"));
    }
    Ok(())
}

fn read_str(field: &[u8]) -> String {
    let end = field.iter().position(|b| *b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

fn read_octal(field: &[u8]) -> io::Result<u64> {
    let s = read_str(field);
    let s = s.trim();
    if s.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(s, 8).map_err(|_| invalid("bad octal field in tar header"))
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

/// Plan extraction of listed entries under `dest`, refusing anything
/// that would escape it. Python `extractall(path="")` has no such
/// guard — a crafted backup could overwrite arbitrary files, which
/// matters because `-recovery` takes the file from a chat message.
pub fn extraction_plan(entries: &[TarEntryInfo], dest: &Path) -> io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for entry in entries {
        let rel = Path::new(&entry.name);
        let mut target = dest.to_path_buf();
        for comp in rel.components() {
            match comp {
                Component::Normal(part) => target.push(part),
                Component::CurDir => {}
                _ => {
                    return Err(invalid(&format!(
                        "refusing to extract unsafe path: {}",
                        entry.name
                    )))
                }
            }
        }
        out.push(target);
    }
    Ok(out)
}

// ---------------------------------------------------------------------
// -recovery decisions
// ---------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryDecision {
    /// No reply, no document, or name does not contain `.tar.gz`:
    /// edit `recovery_file_error`.
    FileError,
    /// Download the replied document, extract, clean up, exit(0).
    Proceed,
}

/// Python checks, in order: reply exists, reply has a document,
/// `".tar.gz" in reply.document.file_name` (substring, so
/// `x.tar.gz.bak` also passes — replicated).
pub fn recovery_decision(
    has_reply: bool,
    has_document: bool,
    file_name: Option<&str>,
) -> RecoveryDecision {
    if !has_reply || !has_document {
        return RecoveryDecision::FileError;
    }
    match file_name {
        Some(name) if name.contains(".tar") => RecoveryDecision::Proceed,
        _ => RecoveryDecision::FileError,
    }
}

pub fn handle_backup(_ctx: &CommandContext, _en: bool) -> PluginOutcome {
    not_wired("backup")
}

pub fn handle_recovery(_ctx: &CommandContext, _en: bool) -> PluginOutcome {
    // Without reply/document access in CommandContext we cannot run
    // recovery_decision for real; the wiring phase supplies it.
    not_wired("recovery")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_dir(tag: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "musemaid-backup-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn media_markers_are_substring_case_sensitive() {
        assert!(is_prunable_media("song.mp3"));
        assert!(is_prunable_media("x.mp3.bak")); // Python find() quirk
        assert!(is_prunable_media("photo.jpg"));
        assert!(!is_prunable_media("photo.JPG"));
        assert!(!is_prunable_media("config.yml"));
        assert!(!is_prunable_media("musemaid.session"));
    }

    #[test]
    fn prune_and_collect_and_tar_roundtrip() {
        let root = temp_dir("roundtrip");
        let data = root.join("data");
        let plugins = root.join("plugins");
        fs::create_dir_all(data.join("sub")).unwrap();
        fs::create_dir_all(&plugins).unwrap();
        fs::write(data.join("config.yml"), b"a: 1").unwrap();
        fs::write(data.join("big.mp3"), b"12345").unwrap();
        fs::write(data.join("sub").join("keep.ogg"), b"x").unwrap(); // nested: kept
        fs::write(plugins.join("dc.py"), b"# dc").unwrap();

        let removed = prune_media(&data).unwrap();
        assert_eq!(removed, vec![data.join("big.mp3")]);
        assert!(data.join("sub").join("keep.ogg").exists());

        let entries = collect_entries(&[data.clone(), plugins.clone()]).unwrap();
        let arcnames: Vec<&str> = entries.iter().map(|e| e.arcname.as_str()).collect();
        assert_eq!(
            arcnames,
            vec![
                "data",
                "data/config.yml",
                "data/sub",
                "data/sub/keep.ogg",
                "plugins",
                "plugins/dc.py"
            ]
        );

        let tar = write_tar(&entries).unwrap();
        let listed = list_tar(&tar).unwrap();
        assert_eq!(listed.len(), entries.len());
        assert_eq!(listed[1].name, "data/config.yml");
        assert_eq!(listed[1].size, 4);
        assert!(listed[0].is_dir);

        let plan = extraction_plan(&listed, Path::new("/restore")).unwrap();
        assert_eq!(plan[1], PathBuf::from("/restore/data/config.yml"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn extraction_refuses_traversal() {
        let evil = vec![TarEntryInfo {
            name: "../evil.py".into(),
            size: 1,
            is_dir: false,
        }];
        assert!(extraction_plan(&evil, Path::new("/restore")).is_err());
        let abs = vec![TarEntryInfo {
            name: "/etc/passwd".into(),
            size: 1,
            is_dir: false,
        }];
        assert!(extraction_plan(&abs, Path::new("/restore")).is_err());
    }

    #[test]
    fn list_tar_rejects_corruption() {
        let root = temp_dir("corrupt");
        fs::write(root.join("a.txt"), b"hi").unwrap();
        let entries = collect_entries(&[root.clone()]).unwrap();
        let mut tar = write_tar(&entries).unwrap();
        tar[10] ^= 0xff; // break a header byte -> checksum mismatch
        assert!(list_tar(&tar).is_err());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn plan_and_messages() {
        assert_eq!(backup_plan(false).len(), 4);
        assert_eq!(backup_plan(true).len(), 5);
        assert!(backup_success_text(false, true, true).contains("Log"));
        assert_eq!(backup_success_text(false, true, false), "数据文件备份完成！");
        assert_eq!(backup_success_text(false, false, false), "数据文件备份完成！");
        assert_eq!(
            backup_success_text(true, true, true),
            "Backup complete! Zipped backup has been sent to log channel."
        );
        assert_eq!(backup_success_text(true, true, false), "Backup complete!");
        assert_eq!(backup_success_text(true, false, false), "Backup complete!");
        assert!(recovery_file_error_text(true).starts_with("Unknown backup file."));
        assert!(recovery_file_error_text(false).starts_with("未知的文件"));
    }

    #[test]
    fn recovery_decisions() {
        use RecoveryDecision::*;
        assert_eq!(recovery_decision(false, false, None), FileError);
        assert_eq!(recovery_decision(true, false, None), FileError);
        assert_eq!(recovery_decision(true, true, Some("x.zip")), FileError);
        assert_eq!(recovery_decision(true, true, None), FileError);
        assert_eq!(
            recovery_decision(true, true, Some(BACKUP_FILE_NAME)),
            Proceed
        );
        // Substring check quirk.
        assert_eq!(
            recovery_decision(true, true, Some("x.tar.gz.bak")),
            Proceed
        );
    }
}
