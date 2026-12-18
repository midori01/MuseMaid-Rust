//! `-apt` / `-apt_source`: port of `musemaid/modules/plugin.py`
//! and `musemaid/common/plugin.py` (PluginManager /
//! PluginRemoteManager).
//!
//! Ported: local plugin scanning (`plugins/*.py[.disabled]`),
//! `version.json` load/save, install-from-file / remove / enable /
//! disable file ops, remote catalogue model + merge/dedupe,
//! need-update logic, search/show/status/list formatting (including
//! pagination), batch-install classification, export line,
//! custom-source list management, and subcommand argument parsing
//! with Python's exact arity checks.
//!
//! Gaps: downloading `list.json` / `main.py` and downloading a
//! `.py` document from a message need HTTP + Telegram capabilities;
//! `plugins_remotes` persistence is sqlite in Python (here: an
//! in-memory `Vec<PluginRemote>` the wiring phase persists);
//! `reload_all()` after mutations is the reload module's problem.
//! Fundamental: installed `.py` plugins cannot run in a compiled
//! Rust binary at all — see the module docs in `reload.rs`. The
//! file ops are still ported faithfully because the Web admin and
//! a future WASM/dynamic plugin host need exactly this bookkeeping,
//! and because `-apt status/list/search` are read-only useful.
//!
//! Replicated Python quirks (flagged, not silently "fixed"):
//! - `get_plugins_status`: a `.py.disabled` file lands in the
//!   "inactive/failed" bucket and an enabled-but-not-loaded plugin
//!   lands in "disabled" (names are swapped vs intuition).
//! - `-apt list` then swaps the two sets again for its icons, so
//!   disabled plugins show 🔴 and failed ones 🔘.
//! - `-apt export` hardcodes the `,apt install` comma prefix even
//!   though the configured prefix is `-`.
//! - Search treats the query as a regex in Python (`re.search`);
//!   here it is a case-insensitive substring (no regex dependency),
//!   so regex metacharacters in queries behave differently.

use super::{arg_error, not_wired};
use musemaid_core::markdown::{
    escape as md_escape, escape_code as md_escape_code, escape_html,
};
use musemaid_core::plugin::{CommandContext, PluginOutcome};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const PLUGINS_DIR: &str = "plugins";
pub const VERSION_FILE: &str = "version.json";
pub const LIST_PAGE_SIZE: usize = 15;

// ---------------------------------------------------------------------
// Models (common/plugin.py LocalPlugin / RemotePlugin / PluginRemote)
// ---------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct LocalPlugin {
    pub name: String,
    /// Python `status`: `plugins/<name>.py` exists (i.e. enabled).
    pub status: bool,
    /// Present in `version.json` (installed from a remote source).
    pub installed: bool,
    pub version: Option<f64>,
}

impl LocalPlugin {
    pub fn normal_path(&self, dir: &Path) -> PathBuf {
        dir.join(format!("{}.py", self.name))
    }
    pub fn disabled_path(&self, dir: &Path) -> PathBuf {
        dir.join(format!("{}.py.disabled", self.name))
    }
    /// Python `load_status`: name is in the loaded-plugin list.
    pub fn load_status(&self, active: &[String]) -> bool {
        active.iter().any(|n| n == &self.name)
    }
    pub fn remove(&self, dir: &Path) {
        remove_plugin_files(dir, &self.name);
    }
    pub fn enable(&self, dir: &Path) -> bool {
        fs::rename(self.disabled_path(dir), self.normal_path(dir)).is_ok()
    }
    pub fn disable(&self, dir: &Path) -> bool {
        fs::rename(self.normal_path(dir), self.disabled_path(dir)).is_ok()
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct RemotePlugin {
    pub name: String,
    #[serde(default)]
    pub status: bool,
    #[serde(default)]
    pub installed: bool,
    #[serde(default)]
    pub version: Option<f64>,
    pub section: String,
    pub maintainer: String,
    pub size: String,
    pub supported: bool,
    #[serde(default)]
    pub des: String,
    #[serde(default)]
    pub des_short: String,
    /// Filled in by the loader (which source the entry came from);
    /// absent in `list.json` itself.
    #[serde(default)]
    pub remote_source: String,
}

impl RemotePlugin {
    /// URL Python GETs to install: `{remote_source}{name}/main.py`.
    pub fn install_url(&self) -> String {
        format!("{}{}/main.py", self.remote_source, self.name)
    }
}

/// Shape of a remote source's `list.json`: `{"list": [...]}`.
#[derive(Debug, Clone, Deserialize)]
pub struct RemoteList {
    pub list: Vec<RemotePlugin>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginRemote {
    pub url: String,
    pub status: bool,
}

impl PluginRemote {
    /// Python `text` property used by `-apt_source`.
    pub fn text(&self) -> String {
        format!("{} {}", if self.status { "✅" } else { "❌" }, md_escape(&self.url))
    }
}

// ---------------------------------------------------------------------
// version.json
// ---------------------------------------------------------------------

pub type VersionMap = BTreeMap<String, f64>;

/// Parse the flat `{"name": 1.23, ...}` object Python writes.
/// Hand-rolled because `serde_json` is only a dev-dependency here;
/// values that are not numbers are skipped (Python
/// `get_local_version` would `float()`-crash on them, we are lenient).
pub fn parse_version_map(text: &str) -> VersionMap {
    let mut map = VersionMap::new();
    let bytes: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == '"' {
            if let Some((key, next)) = read_json_string(&bytes, i) {
                i = next;
                // skip whitespace and ':'
                while i < bytes.len() && (bytes[i].is_whitespace() || bytes[i] == ':') {
                    i += 1;
                }
                let start = i;
                while i < bytes.len()
                    && (bytes[i].is_ascii_digit() || matches!(bytes[i], '.' | '-' | '+' | 'e' | 'E'))
                {
                    i += 1;
                }
                if start < i {
                    if let Ok(v) = bytes[start..i].iter().collect::<String>().parse::<f64>() {
                        map.insert(key, v);
                    }
                }
                continue;
            }
        }
        i += 1;
    }
    map
}

fn read_json_string(chars: &[char], start: usize) -> Option<(String, usize)> {
    if chars.get(start) != Some(&'"') {
        return None;
    }
    let mut out = String::new();
    let mut i = start + 1;
    while i < chars.len() {
        match chars[i] {
            '"' => return Some((out, i + 1)),
            '\\' if i + 1 < chars.len() => {
                out.push(match chars[i + 1] {
                    'n' => '\n',
                    't' => '\t',
                    'r' => '\r',
                    c => c,
                });
                i += 2;
            }
            c => out.push(c),
        }
        i += 1;
    }
    None
}

/// `json.dump(version_map, f, indent=4)` equivalent (sorted keys —
/// Python keeps insertion order; sorted is deterministic and the
/// file is machine-read only).
pub fn format_version_map(map: &VersionMap) -> String {
    if map.is_empty() {
        return "{}".to_string();
    }
    let mut out = String::from("{\n");
    let n = map.len();
    for (idx, (k, v)) in map.iter().enumerate() {
        out.push_str(&format!(
            "    \"{}\": {}{}\n",
            k.replace('\\', "\\\\").replace('"', "\\\""),
            format_version(*v),
            if idx + 1 < n { "," } else { "" }
        ));
    }
    out.push('}');
    out
}

/// Python float repr for versions: `1.0`, `2.35`.
pub fn format_version(v: f64) -> String {
    if v == v.trunc() && v.is_finite() {
        format!("{v:.1}")
    } else {
        format!("{v}")
    }
}

pub fn load_version_map(dir: &Path) -> VersionMap {
    match fs::read_to_string(dir.join(VERSION_FILE)) {
        Ok(text) => parse_version_map(&text),
        Err(_) => VersionMap::new(),
    }
}

pub fn save_version_map(dir: &Path, map: &VersionMap) -> io::Result<()> {
    fs::write(dir.join(VERSION_FILE), format_version_map(map))
}

// ---------------------------------------------------------------------
// Local scanning and file ops
// ---------------------------------------------------------------------

/// Plugin name from a file name, or `None` if not a plugin file.
/// Python: strip 12 chars for `.py.disabled`, 3 for `.py`.
pub fn plugin_name_from_file(file_name: &str) -> Option<&str> {
    if let Some(name) = file_name.strip_suffix(".py.disabled") {
        Some(name)
    } else {
        file_name.strip_suffix(".py")
    }
}

/// `load_local_plugins`: scan `dir`, join with the version map.
/// Sorted by name (Python `os.listdir` order is arbitrary; every
/// consumer that displays sorts or joins anyway).
pub fn scan_local_plugins(dir: &Path, versions: &VersionMap) -> Vec<LocalPlugin> {
    let mut plugins = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let file_name = entry.file_name().to_string_lossy().into_owned();
            if let Some(name) = plugin_name_from_file(&file_name) {
                if name == "__init__" {
                    continue;
                }
                plugins.push(LocalPlugin {
                    name: name.to_string(),
                    status: dir.join(format!("{name}.py")).exists(),
                    installed: versions.contains_key(name),
                    version: versions.get(name).copied(),
                });
            }
        }
    }
    plugins.sort_by(|a, b| a.name.cmp(&b.name));
    plugins.dedup_by(|a, b| a.name == b.name);
    plugins
}

/// Delete both `<name>.py` and `<name>.py.disabled`, suppressing
/// not-found (Python `contextlib.suppress(FileNotFoundError)`).
pub fn remove_plugin_files(dir: &Path, name: &str) {
    let _ = fs::remove_file(dir.join(format!("{name}.py")));
    let _ = fs::remove_file(dir.join(format!("{name}.py.disabled")));
}

/// `move_plugin`: remove any existing copy, move the downloaded
/// file into the plugins dir. Returns the plugin name (basename
/// minus `.py`). Falls back to copy+delete across filesystems
/// (Python `shutil.move` does the same).
pub fn install_from_file(file_path: &Path, dir: &Path) -> io::Result<String> {
    let file_name = file_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let name = file_name
        .strip_suffix(".py")
        .unwrap_or(&file_name)
        .to_string();
    remove_plugin_files(dir, &name);
    let dest = dir.join(&file_name);
    if fs::rename(file_path, &dest).is_err() {
        fs::copy(file_path, &dest)?;
        fs::remove_file(file_path)?;
    }
    Ok(name)
}

/// Write a downloaded remote plugin body (Python `RemotePlugin.install`
/// after a 200 response): remove old copies, write `<name>.py`.
pub fn install_remote_body(dir: &Path, name: &str, body: &[u8]) -> io::Result<()> {
    remove_plugin_files(dir, name);
    fs::write(dir.join(format!("{name}.py")), body)
}

/// `-apt upload` source lookup: enabled file first, then disabled.
pub fn upload_source_path(dir: &Path, name: &str) -> Option<PathBuf> {
    let normal = dir.join(format!("{name}.py"));
    if normal.exists() {
        return Some(normal);
    }
    let disabled = dir.join(format!("{name}.py.disabled"));
    if disabled.exists() {
        return Some(disabled);
    }
    None
}

/// Which attachment `-apt install` (no name) would download:
/// the replied message's document first, else the command
/// message's own document; only `.py` files count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadSource {
    Reply,
    OwnMessage,
}

pub fn download_source(
    reply_doc_name: Option<&str>,
    own_doc_name: Option<&str>,
) -> Option<DownloadSource> {
    if reply_doc_name.is_some_and(|n| n.ends_with(".py")) {
        Some(DownloadSource::Reply)
    } else if own_doc_name.is_some_and(|n| n.ends_with(".py")) {
        Some(DownloadSource::OwnMessage)
    } else {
        None
    }
}

// ---------------------------------------------------------------------
// Status classification and formatting
// ---------------------------------------------------------------------

/// Python `get_plugins_status` -> (active, disabled, inactive).
/// Faithful to its swapped naming: `status == false` (only a
/// `.py.disabled` file) -> inactive; enabled but not loaded ->
/// disabled.
pub fn plugins_status(
    local: &[LocalPlugin],
    active: &[String],
) -> (Vec<String>, Vec<LocalPlugin>, Vec<LocalPlugin>) {
    let mut disabled = Vec::new();
    let mut inactive = Vec::new();
    for plugin in local {
        if !plugin.status {
            inactive.push(plugin.clone());
        } else if !plugin.load_status(active) {
            disabled.push(plugin.clone());
        }
    }
    (active.to_vec(), disabled, inactive)
}

/// `-apt status` output text.
pub fn format_status(
    en: bool,
    active: &[String],
    disabled: &[LocalPlugin],
    inactive: &[LocalPlugin],
) -> String {
    let join_or = |names: Vec<String>, empty: &str| {
        if names.is_empty() {
            format!("`{empty}`")
        } else {
            names
                .iter()
                .map(|n| md_escape(n))
                .collect::<Vec<_>>()
                .join(", ")
        }
    };
    if en {
        format!(
            "**plugins list**\nrunning: {}\ndisabled: {}\nfailed to load: {}",
            join_or(active.to_vec(), "There are no running plugins."),
            join_or(
                disabled.iter().map(|p| p.name.clone()).collect(),
                "Plugins that are not disabled"
            ),
            join_or(
                inactive.iter().map(|p| p.name.clone()).collect(),
                "No failed plugins loaded"
            ),
        )
    } else {
        format!(
            "**插件列表**\n运行中: {}\n已关闭: {}\n加载失败: {}",
            join_or(active.to_vec(), "没有运行中的插件"),
            join_or(
                disabled.iter().map(|p| p.name.clone()).collect(),
                "没有关闭的插件"
            ),
            join_or(
                inactive.iter().map(|p| p.name.clone()).collect(),
                "没有加载失败的插件"
            ),
        )
    }
}

/// `plugin_need_update`: local 0.0 means "pinned, never update";
/// missing local or remote version means no update.
pub fn plugin_need_update(local: Option<f64>, remote: Option<f64>) -> bool {
    match (local, remote) {
        (Some(l), Some(r)) => l != 0.0 && l < r,
        _ => false,
    }
}

/// Merge catalogues from several sources in order (default
/// GIT_SOURCE first, then custom remotes), first occurrence of a
/// name wins, stamping `remote_source`. Python also flips each
/// source's status flag on fetch success/failure — that is the
/// caller's job here since fetching is not ported.
pub fn merge_remote_catalogues(sources: Vec<(String, Vec<RemotePlugin>)>) -> Vec<RemotePlugin> {
    let mut out: Vec<RemotePlugin> = Vec::new();
    for (source, plugins) in sources {
        for mut plugin in plugins {
            if out.iter().any(|p| p.name == plugin.name) {
                continue;
            }
            plugin.remote_source = source.clone();
            out.push(plugin);
        }
    }
    out
}

/// Case-insensitive substring search (Python: `re.search(name, i.name, I)`).
pub fn search_remote<'a>(remote: &'a [RemotePlugin], query: &str) -> Vec<&'a RemotePlugin> {
    let q = query.to_lowercase();
    remote
        .iter()
        .filter(|p| p.name.to_lowercase().contains(&q))
        .collect()
}

pub fn format_search_results(en: bool, results: &[&RemotePlugin]) -> String {
    if results.is_empty() {
        return if en {
            "No related plugins were found in the plugin repository.".to_string()
        } else {
            "未在插件仓库中搜索到相关插件。".to_string()
        };
    }
    let lines: Vec<String> = results
        .iter()
        .map(|p| {
            format!(
                "`{}` / `{}`\n  {}",
                md_escape_code(&p.name),
                p.version.map(format_version).unwrap_or_default(),
                md_escape(&p.des_short)
            )
        })
        .collect();
    if en {
        format!(
            "The following are the search results of the plugin repository:\n\n{}",
            lines.join("\n\n")
        )
    } else {
        format!("以下是插件仓库的搜索结果:\n\n{}", lines.join("\n\n"))
    }
}

/// `-apt show <name>` output for one catalogue entry. zh labels
/// keep the pre-existing 插件-prefixed forms; en labels are the
/// official apt_plugin_* values.
pub fn format_show(en: bool, p: &RemotePlugin) -> String {
    if en {
        format!(
            "name:`{}`\nversion:`Ver  {}`\ncategory:`{}`\nauthor:`{}`\nsize:`{}`\nsupport:{}\ndescription:{}",
            md_escape_code(&p.name),
            p.version.map(format_version).unwrap_or_default(),
            md_escape_code(&p.section),
            md_escape_code(&p.maintainer),
            md_escape_code(&p.size),
            if p.supported { "maintained" } else { "abandoned" },
            md_escape(&p.des_short),
        )
    } else {
        format!(
            "插件名:`{}`\n插件版本:`Ver  {}`\n插件分类:`{}`\n插件作者:`{}`\n插件大小:`{}`\n插件支持周期:{}\n插件说明:{}",
            md_escape_code(&p.name),
            p.version.map(format_version).unwrap_or_default(),
            md_escape_code(&p.section),
            md_escape_code(&p.maintainer),
            md_escape_code(&p.size),
            if p.supported { "仍在周期中" } else { "已弃疗" },
            md_escape(&p.des_short),
        )
    }
}

/// One page of `-apt list`. `page` is 1-based; out-of-range resets
/// to 1 (Python behaviour). Icons replicate the swapped
/// disabled/inactive sets in Python's list handler.
pub fn format_list_page(
    en: bool,
    remote_sorted: &[RemotePlugin],
    active: &[String],
    disabled: &[LocalPlugin],
    inactive: &[LocalPlugin],
    page: usize,
) -> String {
    let total_pages = remote_sorted.len().div_ceil(LIST_PAGE_SIZE).max(1);
    let page = if (1..=total_pages).contains(&page) {
        page
    } else {
        1
    };
    let start = (page - 1) * LIST_PAGE_SIZE;
    let end = (start + LIST_PAGE_SIZE).min(remote_sorted.len());
    // Python: inactive_set = disabled names, disabled_set = inactive
    // names, then 🔘 for disabled_set and 🔴 for inactive_set.
    let mut text = if en {
        format!("**plugins list ({page}/{total_pages})**\n\n<blockquote expandable>")
    } else {
        format!("**插件列表 ({page}/{total_pages})**\n\n<blockquote expandable>")
    };
    for p in &remote_sorted[start..end] {
        let icon = if active.iter().any(|n| n == &p.name) {
            "🟢"
        } else if inactive.iter().any(|d| d.name == p.name) {
            "🔘"
        } else if disabled.iter().any(|d| d.name == p.name) {
            "🔴"
        } else {
            "⚪️"
        };
        text.push_str(&format!("{icon} `{}`\n  `·` {}\n", md_escape_code(&p.name), md_escape(&p.des_short)));
    }
    // apt_plugin_list_des has no en.yml entry (Python falls back
    // to zh); the en footer is translated here.
    text.push_str(if en {
        "\n🟢: running, 🔘: disabled,  🔴: failed to load, ⚪️: not installed.\n</blockquote>\nUse `-apt list <page>` to jump to a specific page."
    } else {
        "\n🟢: 运行中, 🔘: 已禁用,  🔴: 加载失败, ⚪️: 未安装。\n</blockquote>\n使用 `-apt list <页码>` 跳转指定页。"
    });
    text
}

// ---------------------------------------------------------------------
// Batch install / update / export
// ---------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstallClassification {
    /// In catalogue and (not installed locally or needs update):
    /// Python attempts the download for these.
    pub to_install: Vec<String>,
    /// Installed and already current.
    pub no_need: Vec<String>,
    /// Not in the catalogue.
    pub failed: Vec<String>,
}

pub fn classify_install(
    names: &[String],
    remote: &[RemotePlugin],
    local: &[LocalPlugin],
    versions: &VersionMap,
) -> InstallClassification {
    let mut out = InstallClassification::default();
    for name in names {
        match remote.iter().find(|p| &p.name == name) {
            None => out.failed.push(name.clone()),
            Some(rp) => {
                let is_local = local.iter().any(|p| &p.name == name);
                if is_local
                    && !plugin_need_update(versions.get(name).copied(), rp.version)
                {
                    out.no_need.push(name.clone());
                } else {
                    out.to_install.push(name.clone());
                }
            }
        }
    }
    out
}

/// `-apt install a b c` result text.
pub fn format_install_result(
    en: bool,
    success: &[String],
    failed: &[String],
    no_need: &[String],
) -> String {
    let mut text = if en {
        "<b>MuseMaid-Rust Plugins Manager</b>\n\n".to_string()
    } else {
        "<b>MuseMaid-Rust 插件管理器</b>\n\n".to_string()
    };
    if !success.is_empty() {
        text.push_str(&format!(
            "{} : {}\n",
            if en { "successful installation" } else { "安装成功" },
            success.iter().map(|n| escape_html(n)).collect::<Vec<_>>().join(", ")
        ));
    }
    if !failed.is_empty() {
        text.push_str(&format!(
            "{} {}\n",
            if en { "not founded" } else { "没有找到" },
            failed.iter().map(|n| escape_html(n)).collect::<Vec<_>>().join(", ")
        ));
    }
    if !no_need.is_empty() {
        text.push_str(&format!(
            "{} {}\n",
            if en { "no need to update" } else { "无需更新" },
            no_need.iter().map(|n| escape_html(n)).collect::<Vec<_>>().join(", ")
        ));
    }
    text
}

/// Names `-apt update` would update (installed + remote newer).
pub fn updatable_plugins(remote: &[RemotePlugin], versions: &VersionMap) -> Vec<String> {
    remote
        .iter()
        .filter(|p| plugin_need_update(versions.get(&p.name).copied(), p.version))
        .map(|p| p.name.clone())
        .collect()
}

/// `-apt export`: reinstall line for every version_map entry with a
/// truthy version. The `,apt` comma is hardcoded in Python.
pub fn export_line(versions: &VersionMap) -> Option<String> {
    let names: Vec<&str> = versions
        .iter()
        .filter(|(_, v)| **v != 0.0)
        .map(|(k, _)| k.as_str())
        .collect();
    if names.is_empty() {
        None
    } else {
        Some(format!(",apt install {}", names.join(" ")))
    }
}

// ---------------------------------------------------------------------
// Custom sources (-apt_source / PluginRemoteManager)
// ---------------------------------------------------------------------

/// Python appends `/` if missing, before add/del.
pub fn normalize_remote_url(url: &str) -> String {
    if url.ends_with('/') {
        url.to_string()
    } else {
        format!("{url}/")
    }
}

pub fn add_remote(remotes: &mut Vec<PluginRemote>, url: &str) -> bool {
    if remotes.iter().any(|r| r.url == url) {
        return false;
    }
    remotes.push(PluginRemote {
        url: url.to_string(),
        status: true,
    });
    true
}

pub fn remove_remote(remotes: &mut Vec<PluginRemote>, url: &str) -> bool {
    let before = remotes.len();
    remotes.retain(|r| r.url != url);
    remotes.len() != before
}

pub fn set_remote_status(remotes: &mut [PluginRemote], url: &str, status: bool) -> bool {
    match remotes.iter_mut().find(|r| r.url == url) {
        Some(r) => {
            r.status = status;
            true
        }
        None => false,
    }
}

pub fn format_remotes(en: bool, remotes: &[PluginRemote]) -> String {
    if remotes.is_empty() {
        return if en {
            "There is currently no custom plugin source.".to_string()
        } else {
            "当前没有自定义插件源".to_string()
        };
    }
    let lines: Vec<String> = remotes.iter().map(|r| r.text()).collect();
    if en {
        format!("Current custom plugin source:\n\n{}", lines.join("\n"))
    } else {
        format!("当前自定义插件源:\n\n{}", lines.join("\n"))
    }
}

// ---------------------------------------------------------------------
// Subcommand parsing (arity mirrors len(message.parameter) checks;
// parameter[0] is the subcommand itself)
// ---------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AptAction {
    /// `-apt install` with a replied/attached .py document.
    InstallFromMessage,
    /// `-apt install <name>...`
    InstallRemote(Vec<String>),
    Remove(String),
    Status,
    Enable(String),
    Disable(String),
    Upload(String),
    Update,
    Search(String),
    Show(String),
    List { page: usize },
    Export,
    /// Bare `-apt`, unknown subcommand, or wrong arity: arg_error.
    ArgError,
    /// `-apt search`/`show` with no name: apt_search_no_name.
    SearchNoName,
}

pub fn parse_apt_action(args: &[String]) -> AptAction {
    let Some(sub) = args.first().map(String::as_str) else {
        return AptAction::ArgError;
    };
    let rest = &args[1..];
    match sub {
        "install" => {
            if rest.is_empty() {
                AptAction::InstallFromMessage
            } else {
                AptAction::InstallRemote(rest.to_vec())
            }
        }
        "remove" if rest.len() == 1 => AptAction::Remove(rest[0].clone()),
        "status" if rest.is_empty() => AptAction::Status,
        "enable" if rest.len() == 1 => AptAction::Enable(rest[0].clone()),
        "disable" if rest.len() == 1 => AptAction::Disable(rest[0].clone()),
        "upload" if rest.len() == 1 => AptAction::Upload(rest[0].clone()),
        "update" => AptAction::Update,
        "search" => match rest.len() {
            0 => AptAction::SearchNoName,
            1 => AptAction::Search(rest[0].clone()),
            _ => AptAction::ArgError,
        },
        "show" => match rest.len() {
            0 => AptAction::SearchNoName,
            1 => AptAction::Show(rest[0].clone()),
            _ => AptAction::ArgError,
        },
        "list" => {
            // Python: int(parameter[1]) or arg_error; extra args ignored.
            match rest.first() {
                None => AptAction::List { page: 1 },
                Some(p) => match p.parse::<i64>() {
                    Ok(n) if n >= 1 => AptAction::List { page: n as usize },
                    Ok(_) => AptAction::List { page: 1 },
                    Err(_) => AptAction::ArgError,
                },
            }
        }
        "export" => AptAction::Export,
        _ => AptAction::ArgError,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AptSourceAction {
    List,
    Add(String),
    Del(String),
    ArgError,
}

pub fn parse_apt_source_action(args: &[String]) -> AptSourceAction {
    match args {
        [] => AptSourceAction::List,
        [verb, url] if verb == "add" => {
            AptSourceAction::Add(normalize_remote_url(url))
        }
        [verb, url] if verb == "del" => {
            AptSourceAction::Del(normalize_remote_url(url))
        }
        _ => AptSourceAction::ArgError,
    }
}

pub fn handle_apt(ctx: &CommandContext, en: bool) -> PluginOutcome {
    match parse_apt_action(&ctx.command.args) {
        AptAction::ArgError => PluginOutcome::Edit(arg_error(en).into()),
        AptAction::SearchNoName => PluginOutcome::Edit(
            if en {
                "How can I search without a plugin name?"
            } else {
                "没插件名我怎么搜索？"
            }
            .into(),
        ),
        _ => not_wired("apt"),
    }
}

pub fn handle_apt_source(ctx: &CommandContext, en: bool) -> PluginOutcome {
    match parse_apt_source_action(&ctx.command.args) {
        AptSourceAction::ArgError => PluginOutcome::Edit(arg_error(en).into()),
        _ => not_wired("apt_source"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_dir(tag: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "musemaid-plugin-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn remote(name: &str, version: f64) -> RemotePlugin {
        RemotePlugin {
            name: name.into(),
            status: false,
            installed: false,
            version: Some(version),
            section: "tools".into(),
            maintainer: "someone".into(),
            size: "1KB".into(),
            supported: true,
            des: String::new(),
            des_short: format!("{name} des"),
            remote_source: String::new(),
        }
    }

    #[test]
    fn file_name_parsing() {
        assert_eq!(plugin_name_from_file("dc.py"), Some("dc"));
        assert_eq!(plugin_name_from_file("dc.py.disabled"), Some("dc"));
        assert_eq!(plugin_name_from_file("version.json"), None);
        assert_eq!(plugin_name_from_file("dc.pyc"), None);
    }

    #[test]
    fn version_map_roundtrip() {
        let mut map = VersionMap::new();
        map.insert("dc".into(), 1.0);
        map.insert("ip".into(), 2.35);
        let text = format_version_map(&map);
        assert_eq!(text, "{\n    \"dc\": 1.0,\n    \"ip\": 2.35\n}");
        assert_eq!(parse_version_map(&text), map);
        assert_eq!(parse_version_map("{}"), VersionMap::new());
        assert_eq!(format_version_map(&VersionMap::new()), "{}");
    }

    #[test]
    fn scan_install_enable_disable_remove() {
        let dir = temp_dir("ops");
        fs::write(dir.join("dc.py"), b"# dc").unwrap();
        fs::write(dir.join("ip.py.disabled"), b"# ip").unwrap();
        fs::write(dir.join("version.json"), b"{\"dc\": 1.0}").unwrap();
        let versions = load_version_map(&dir);
        let local = scan_local_plugins(&dir, &versions);
        assert_eq!(local.len(), 2);
        assert_eq!(local[0].name, "dc");
        assert!(local[0].status && local[0].installed);
        assert_eq!(local[0].version, Some(1.0));
        assert!(!local[1].status); // ip only .disabled

        // enable ip, disable dc
        assert!(local[1].enable(&dir));
        assert!(dir.join("ip.py").exists());
        assert!(local[0].disable(&dir));
        assert!(dir.join("dc.py.disabled").exists());
        assert!(!local[0].disable(&dir)); // already disabled

        // install from a downloaded file replaces existing copies
        let dl = temp_dir("dl");
        let src = dl.join("dc.py");
        fs::write(&src, b"# new dc").unwrap();
        let name = install_from_file(&src, &dir).unwrap();
        assert_eq!(name, "dc");
        assert_eq!(fs::read(dir.join("dc.py")).unwrap(), b"# new dc");
        assert!(!dir.join("dc.py.disabled").exists());
        assert!(!src.exists());

        assert_eq!(upload_source_path(&dir, "dc"), Some(dir.join("dc.py")));
        assert_eq!(upload_source_path(&dir, "nope"), None);

        remove_plugin_files(&dir, "dc");
        assert!(!dir.join("dc.py").exists());
        remove_plugin_files(&dir, "dc"); // suppress not-found
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&dl).unwrap();
    }

    #[test]
    fn status_classification_replicates_swapped_buckets() {
        let local = vec![
            LocalPlugin { name: "run".into(), status: true, installed: false, version: None },
            LocalPlugin { name: "off".into(), status: false, installed: false, version: None },
            LocalPlugin { name: "bad".into(), status: true, installed: false, version: None },
        ];
        let active = vec!["run".to_string()];
        let (a, disabled, inactive) = plugins_status(&local, &active);
        assert_eq!(a, active);
        // Enabled but not loaded -> "disabled" bucket.
        assert_eq!(disabled.iter().map(|p| &p.name).collect::<Vec<_>>(), ["bad"]);
        // Only .py.disabled -> "inactive" bucket.
        assert_eq!(inactive.iter().map(|p| &p.name).collect::<Vec<_>>(), ["off"]);
        let text = format_status(false, &a, &disabled, &inactive);
        assert!(text.contains("运行中: run"));
        assert!(text.contains("已关闭: bad"));
        assert!(text.contains("加载失败: off"));
        assert!(format_status(false, &[], &[], &[]).contains("`没有运行中的插件`"));
        let en_text = format_status(true, &a, &disabled, &inactive);
        assert!(en_text.contains("**plugins list**\nrunning: run"), "{en_text}");
        assert!(en_text.contains("disabled: bad"), "{en_text}");
        assert!(en_text.contains("failed to load: off"), "{en_text}");
        assert!(format_status(true, &[], &[], &[])
            .contains("`There are no running plugins.`"));
    }

    #[test]
    fn need_update_rules() {
        assert!(plugin_need_update(Some(1.0), Some(2.0)));
        assert!(!plugin_need_update(Some(2.0), Some(2.0)));
        assert!(!plugin_need_update(Some(0.0), Some(9.9))); // pinned
        assert!(!plugin_need_update(None, Some(1.0)));
        assert!(!plugin_need_update(Some(1.0), None));
    }

    #[test]
    fn catalogue_merge_search_show_list() {
        let merged = merge_remote_catalogues(vec![
            ("https://a/".into(), vec![remote("dc", 1.0), remote("ip", 1.0)]),
            ("https://b/".into(), vec![remote("dc", 9.9), remote("x", 1.0)]),
        ]);
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0].remote_source, "https://a/"); // first wins
        assert_eq!(merged[0].install_url(), "https://a/dc/main.py");

        let hits = search_remote(&merged, "D");
        assert_eq!(hits.len(), 1);
        assert!(format_search_results(false, &hits).contains("`dc` / `1.0`"));
        assert!(format_search_results(false, &[]).contains("未在插件仓库中"));
        assert!(format_search_results(true, &hits)
            .starts_with("The following are the search results"));
        assert_eq!(
            format_search_results(true, &[]),
            "No related plugins were found in the plugin repository."
        );
        assert!(format_show(false, &merged[0]).contains("插件名:`dc`"));
        assert!(format_show(false, &merged[0]).contains("仍在周期中"));
        let en_show = format_show(true, &merged[0]);
        assert!(en_show.contains("name:`dc`"), "{en_show}");
        assert!(en_show.contains("support:maintained"), "{en_show}");

        let mut sorted = merged.clone();
        sorted.sort_by(|a, b| a.name.cmp(&b.name));
        let page = format_list_page(false, &sorted, &["dc".into()], &[], &[], 99);
        assert!(page.contains("插件列表 (1/1)")); // out of range -> 1
        assert!(page.contains("🟢 `dc`"));
        assert!(page.contains("⚪️ `ip`"));
        let en_page = format_list_page(true, &sorted, &["dc".into()], &[], &[], 1);
        assert!(en_page.contains("**plugins list (1/1)**"), "{en_page}");
        assert!(en_page.contains("🟢: running"), "{en_page}");
        assert!(en_page.contains("Use `-apt list <page>`"), "{en_page}");
    }

    #[test]
    fn remote_list_json_shape() {
        // Fixture in the list.json shape; serde_json is dev-only,
        // the wiring phase parses real downloads the same way.
        let text = r#"{"list":[{"name":"dc","version":1.5,"section":"s",
            "maintainer":"m","size":"1KB","supported":true,
            "des_short":"d"}]}"#;
        let parsed: RemoteList = serde_json::from_str(text).unwrap();
        assert_eq!(parsed.list[0].name, "dc");
        assert_eq!(parsed.list[0].version, Some(1.5));
        assert_eq!(parsed.list[0].des, "");
    }

    #[test]
    fn classify_and_format_install() {
        let remote = vec![remote("a", 2.0), remote("b", 1.0), remote("c", 1.0)];
        let local = vec![
            LocalPlugin { name: "a".into(), status: true, installed: true, version: Some(1.0) },
            LocalPlugin { name: "b".into(), status: true, installed: true, version: Some(1.0) },
        ];
        let mut versions = VersionMap::new();
        versions.insert("a".into(), 1.0);
        versions.insert("b".into(), 1.0);
        let names: Vec<String> = ["a", "b", "c", "zzz"].iter().map(|s| s.to_string()).collect();
        let class = classify_install(&names, &remote, &local, &versions);
        assert_eq!(class.to_install, ["a", "c"]); // a outdated, c new
        assert_eq!(class.no_need, ["b"]);
        assert_eq!(class.failed, ["zzz"]);
        let text = format_install_result(false, &class.to_install, &class.failed, &class.no_need);
        assert!(text.contains("安装成功 : a, c"));
        assert!(text.contains("没有找到 zzz"));
        assert!(text.contains("无需更新 b"));
        let en_text =
            format_install_result(true, &class.to_install, &class.failed, &class.no_need);
        assert!(en_text.contains("MuseMaid-Rust Plugins Manager"), "{en_text}");
        assert!(en_text.contains("successful installation : a, c"), "{en_text}");
        assert!(en_text.contains("not founded zzz"), "{en_text}");
        assert!(en_text.contains("no need to update b"), "{en_text}");
        assert_eq!(updatable_plugins(&remote, &versions), ["a"]);
        assert_eq!(export_line(&versions).unwrap(), ",apt install a b");
        assert_eq!(export_line(&VersionMap::new()), None);
    }

    #[test]
    fn remotes_management() {
        let mut remotes = Vec::new();
        assert!(format_remotes(false, &remotes).contains("没有自定义插件源"));
        assert_eq!(
            format_remotes(true, &remotes),
            "There is currently no custom plugin source."
        );
        assert!(add_remote(&mut remotes, "https://x/"));
        assert!(!add_remote(&mut remotes, "https://x/")); // duplicate
        assert!(set_remote_status(&mut remotes, "https://x/", false));
        assert_eq!(remotes[0].text(), "❌ https://x/");
        assert!(format_remotes(false, &remotes).contains("当前自定义插件源:"));
        assert!(format_remotes(true, &remotes).contains("Current custom plugin source:"));
        assert!(remove_remote(&mut remotes, "https://x/"));
        assert!(!remove_remote(&mut remotes, "https://x/"));
        assert_eq!(normalize_remote_url("https://x"), "https://x/");
        assert_eq!(normalize_remote_url("https://x/"), "https://x/");
    }

    #[test]
    fn download_source_preference() {
        assert_eq!(
            download_source(Some("a.py"), Some("b.py")),
            Some(DownloadSource::Reply)
        );
        assert_eq!(
            download_source(Some("a.txt"), Some("b.py")),
            Some(DownloadSource::OwnMessage)
        );
        assert_eq!(download_source(None, None), None);
    }

    #[test]
    fn apt_action_parsing() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(parse_apt_action(&[]), AptAction::ArgError);
        assert_eq!(parse_apt_action(&args(&["install"])), AptAction::InstallFromMessage);
        assert_eq!(
            parse_apt_action(&args(&["install", "a", "b"])),
            AptAction::InstallRemote(args(&["a", "b"]))
        );
        assert_eq!(parse_apt_action(&args(&["status"])), AptAction::Status);
        assert_eq!(parse_apt_action(&args(&["status", "x"])), AptAction::ArgError);
        assert_eq!(parse_apt_action(&args(&["remove"])), AptAction::ArgError);
        assert_eq!(parse_apt_action(&args(&["search"])), AptAction::SearchNoName);
        assert_eq!(parse_apt_action(&args(&["list"])), AptAction::List { page: 1 });
        assert_eq!(parse_apt_action(&args(&["list", "3"])), AptAction::List { page: 3 });
        assert_eq!(parse_apt_action(&args(&["list", "x"])), AptAction::ArgError);
        assert_eq!(parse_apt_action(&args(&["bogus"])), AptAction::ArgError);
        assert_eq!(parse_apt_source_action(&[]), AptSourceAction::List);
        assert_eq!(
            parse_apt_source_action(&args(&["add", "https://x"])),
            AptSourceAction::Add("https://x/".into())
        );
        assert_eq!(
            parse_apt_source_action(&args(&["bogus", "https://x"])),
            AptSourceAction::ArgError
        );
    }
}
