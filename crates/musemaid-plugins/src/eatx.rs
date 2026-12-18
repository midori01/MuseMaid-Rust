//! `eatx` plugin (command `-x`): generate an "eat avatar" sticker.
//! Port of plugins/eatx.py — decision logic plus (Phase 3) the
//! real backend.
//!
//! Python composites with PIL: the target's avatar is masked by
//! `mask<N>.png` and pasted onto `eat<N>.png` at `positions[N]`,
//! optionally rotated 180°, optionally under the base (`isSwap`),
//! optionally followed by a chained second template
//! (`positions[N][2]`), then scaled so the long side is 512 and
//! saved as WebP. [`EatBackend::composite`] runs that exact PIL
//! pipeline via an embedded script (musemaid-plugins has no image
//! dependency and this worker may not edit `Cargo.toml`; native
//! replacement is the `image` crate with png/jpeg/webp). The
//! backend also downloads builtin/remote templates with curl
//! through the egress proxy, parses/merges `config.json`, and
//! executes every control action. [`EatImageBackend`]/[`eat_it`]
//! remain as the pure-geometry port.
//!
//! Transport gaps (precisely what musemaid-core/`musemaid-telegram` must
//! add): resolving the target user (`get_users`, reply sender),
//! confirming `user.photo` exists, downloading target and sender
//! avatars to files, progress edits (`正在更新远程配置文件`,
//! `正在生成 …`), sending the WebP document
//! (`SendDocument { path, reply_to_message_id,
//! message_thread_id, delete_command_on_success, fallback_edit }`
//! plus `CommandContext.message_thread_id`), and a sqlite-backed
//! [`EatKvStore`] for `eat.default-config` /
//! `eat.configFileRemoteUrl` (interim: [`JsonFileKvStore`]).
//! [`EatBackend::execute`] is the full post-photo-gate flow;
//! [`EatxPlugin::handle`] runs control actions through it and
//! reports the transport gap for generation. One deliberate
//! divergence: Python refuses control actions when the *self*
//! user has no avatar (photo check precedes dispatch); without
//! transport photo access the handler cannot reproduce that gate.
//!
//! Quirks preserved:
//! - The single argument is overloaded: username/uid *or* a control
//!   token (`.`/`/`/`-`/`!` prefixed). With two parameters Python
//!   only ever looks at `parameter[0]` for control tokens and
//!   `parameter[1]` is ignored entirely (the target then comes from
//!   the reply or `parameter[0]`); >2 parameters is an error.
//! - A control token still requires the *self* user to have an
//!   avatar and downloads it first — config commands fail with
//!   "此用户无头像" if you have no avatar. The decision order below
//!   keeps that: [`EatAction`] is only reached after the caller
//!   confirms the target photo exists.
//! - Template selection precedence: explicit token value >
//!   `eat.default-config` (only when not rotated... see
//!   [`select_template`]) > random 1..=6. A non-numeric explicit
//!   value is a template *name* (e.g. `tui` from remote config).
//! - `!`/`！` list hides chained second templates
//!   (`positions[key][2]` values) from the listing.
//!
//! i18n: the plain consts are the zh text (byte-identical to the
//! Python original); every user-visible string also has a
//! `<name>_text(en)` selector and every text-producing function
//! takes `en: bool` as its last parameter. The scaffold
//! [`EatxPlugin::handle`] has no language in its context and
//! defaults to English (the configured user language). Notify
//! verbs from a remote config are user data and pass through
//! untranslated, except the two built-ins (吃头像/踢人).

use musemaid_core::markdown::escape as md_escape;
use musemaid_core::plugin::{BoxFuture, CommandContext, Plugin, PluginOutcome};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// Process-unique suffix for temp files, so concurrent `-x`
/// invocations never share a path. Commands run on separate
/// blocking threads, so fixed names (`eat.webp`, per-peer avatar
/// files) let one invocation truncate, send, or delete another's
/// file mid-flight. Mixed from time/pid/counter (splitmix64, as
/// in `sum::fresh_req_id`); the counter alone guarantees
/// uniqueness within the process.
pub fn fresh_temp_suffix() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut z = nanos
        ^ (u64::from(std::process::id()) << 32)
        ^ COUNTER.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
    // splitmix64 finalizer
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    format!("{z:016x}")
}

/// Unique temp path next to `path` (same directory, so the final
/// `rename` stays on one filesystem and is atomic). Hidden name
/// so template/config scans never mistake it for a real file.
fn temp_sibling(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "tmp".to_string());
    let tmp_name = format!(".{name}.{}.tmp", fresh_temp_suffix());
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    }
}

/// Write `bytes` to `path` atomically (unique tmp + rename):
/// concurrent readers see the old file or the new one, never a
/// truncated/partial write.
fn write_atomically(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let tmp = temp_sibling(path);
    let result =
        std::fs::write(&tmp, bytes).and_then(|()| std::fs::rename(&tmp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Best-effort removal of the downloaded avatar temp files.
fn remove_avatar_files(photo: &Path, sender_photo: Option<&Path>) {
    let _ = std::fs::remove_file(photo);
    if let Some(sender) = sender_photo {
        let _ = std::fs::remove_file(sender);
    }
}

pub const COMMAND: &str = "x";
pub const DESCRIPTION: &str = "生成一张 吃头像 图片\n\
可选：当第二个参数是数字时，读取预存的配置；\n\n\
当第二个参数是 . 开头时，头像旋转 180°，并且判断 . 后面是数字则读取对应的配置生成\n\n\
当第二个参数是 / 开头时，在 / 后面加 URL 则从该地址下载配置文件保存到本地，如果就一个 /，则直接更新配置文件，删除则是 /delete；或者 / 后面加模版 id 可以手动更新指定模版配置\n\n\
当第二个参数是 - 开头时，在-后面加上模版 id，即可设置默认模版，删除默认模版是 -x -\n\n\
当第二个参数是 ! 开头时，列出当前可用模版";
pub const PARAMETERS: &str = "[username/uid] [随意内容]";

/// `git_source` — built-in templates 1..=6 are fetched from here.
pub const GIT_SOURCE: &str = "https://repo.lvlv.lv/";
/// Default remote template subscription, so a fresh install can
/// use remote templates (e.g. `gnn`) out of the box: the config
/// is fetched on first use and only the needed template files
/// are downloaded. `-x /delete` opts out (empty-string tombstone
/// in the kv store); `-x /<url>` overrides the subscription.
pub const DEFAULT_REMOTE_CONFIG_URL: &str = "https://repo.lvlv.lv/eat/config.json";
pub const CONFIG_FILE_REMOTE_URL_KEY: &str = "eat.configFileRemoteUrl";
pub const DEFAULT_CONFIG_KEY: &str = "eat.default-config";
/// Long side of the finished sticker (`eat_it` rescales to 512).
pub const OUTPUT_LONG_SIDE: u32 = 512;
/// `max_number = len(positions)` for the built-in table. Python
/// computes it once at import, so remote config never raises the
/// random range.
pub const MAX_NUMBER: u32 = 6;

pub const ERR_TOO_MANY_PARAMS: &str = "出错了呜呜呜 ~ 无效的参数。";
pub const ERR_NO_PHOTO: &str = "出错了呜呜呜 ~ 此用户无头像。";
pub const ERR_PHOTO_INVISIBLE: &str = "此用户未设置头像或头像对您不可见。";
pub const ERR_LOAD_CONFIG: &str = "加载配置文件异常，请确认从远程下载的配置文件格式是否正确";
pub const ERR_DOWNLOAD_CONFIG: &str = "下载配置文件异常，请确认url是否正确";
pub const MSG_UPDATING_REMOTE: &str = "正在更新远程配置文件";
pub const MSG_CLEARED_REMOTE_URL: &str = "已清空远程配置文件url";
pub const MSG_DOWNLOAD_LOAD_OK: &str = "下载并加载配置文件成功";
pub const MSG_NO_REMOTE_SUB: &str = "你没有订阅远程配置文件，更新个🔨";
pub const MSG_UPDATE_REMOTE_OK: &str = "从远程更新配置文件成功";
pub const ERR_UPDATE_REMOTE: &str =
    "更新配置文件异常，请确认是否订阅远程配置文件，或从远程下载的配置文件格式是否正确";
pub const MSG_CLEARED_DEFAULT: &str = "已经清空默认配置";
pub const ERR_UPDATE_TEMPLATES: &str = "更新下载模版图片失败，请确认配置文件是否正确";
pub const DEFAULT_NOTIFY: &str = "吃头像";

pub fn description_text(en: bool) -> &'static str {
    if en {
        "Generate an \"eat avatar\" image\n\
         Optional: when the second parameter is a number, load the stored config;\n\n\
         When the second parameter starts with ., rotate the avatar 180°, and if what follows the . is a number, load the corresponding config to generate\n\n\
         When the second parameter starts with /, adding a URL after / downloads the config file from that address and saves it locally; a lone / updates the config file directly, /delete deletes it; or adding a template id after / manually updates that template's config\n\n\
         When the second parameter starts with -, adding a template id after - sets the default template; -x - deletes the default template\n\n\
         When the second parameter starts with !, list the currently available templates"
    } else {
        DESCRIPTION
    }
}

pub fn parameters_text(en: bool) -> &'static str {
    if en { "[username/uid] [anything]" } else { PARAMETERS }
}

pub fn err_too_many_params_text(en: bool) -> &'static str {
    if en { "Oops ~ invalid parameters." } else { ERR_TOO_MANY_PARAMS }
}

pub fn err_no_photo_text(en: bool) -> &'static str {
    if en { "Oops ~ this user has no avatar." } else { ERR_NO_PHOTO }
}

pub fn err_photo_invisible_text(en: bool) -> &'static str {
    if en {
        "This user has not set an avatar, or their avatar is not visible to you."
    } else {
        ERR_PHOTO_INVISIBLE
    }
}

pub fn err_load_config_text(en: bool) -> &'static str {
    if en {
        "Failed to load the config file; please check that the remotely downloaded config file is correctly formatted"
    } else {
        ERR_LOAD_CONFIG
    }
}

pub fn err_download_config_text(en: bool) -> &'static str {
    if en {
        "Failed to download the config file; please check that the url is correct"
    } else {
        ERR_DOWNLOAD_CONFIG
    }
}

pub fn msg_updating_remote_text(en: bool) -> &'static str {
    if en { "Updating the remote config file" } else { MSG_UPDATING_REMOTE }
}

pub fn msg_cleared_remote_url_text(en: bool) -> &'static str {
    if en {
        "Cleared the remote config file url"
    } else {
        MSG_CLEARED_REMOTE_URL
    }
}

pub fn msg_download_load_ok_text(en: bool) -> &'static str {
    if en {
        "Downloaded and loaded the config file successfully"
    } else {
        MSG_DOWNLOAD_LOAD_OK
    }
}

pub fn msg_no_remote_sub_text(en: bool) -> &'static str {
    if en {
        "You have not subscribed to a remote config file, so there's nothing to update 🔨"
    } else {
        MSG_NO_REMOTE_SUB
    }
}

pub fn msg_update_remote_ok_text(en: bool) -> &'static str {
    if en {
        "Updated the config file from remote successfully"
    } else {
        MSG_UPDATE_REMOTE_OK
    }
}

pub fn err_update_remote_text(en: bool) -> &'static str {
    if en {
        "Failed to update the config file; please check whether you have subscribed to a remote config file, or whether the remotely downloaded config file is correctly formatted"
    } else {
        ERR_UPDATE_REMOTE
    }
}

pub fn msg_cleared_default_text(en: bool) -> &'static str {
    if en { "Cleared the default config" } else { MSG_CLEARED_DEFAULT }
}

pub fn err_update_templates_text(en: bool) -> &'static str {
    if en {
        "Failed to update/download template images; please check that the config file is correct"
    } else {
        ERR_UPDATE_TEMPLATES
    }
}

pub fn default_notify_text(en: bool) -> &'static str {
    if en { "eat avatar" } else { DEFAULT_NOTIFY }
}

/// One template placement: paste offset plus optional chained
/// second template (`positions[key] == [x, y]` or `[x, y, next]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Position {
    pub x: i64,
    pub y: i64,
    pub next: Option<String>,
}

impl Position {
    pub const fn new(x: i64, y: i64) -> Self {
        Self { x, y, next: None }
    }
}

/// Built-in `positions` table from eatx.py.
pub fn builtin_positions() -> BTreeMap<String, Position> {
    [
        ("1", 297, 288),
        ("2", 85, 368),
        ("3", 127, 105),
        ("4", 76, 325),
        ("5", 256, 160),
        ("6", 298, 22),
    ]
    .into_iter()
    .map(|(k, x, y)| (k.to_string(), Position::new(x, y)))
    .collect()
}

/// Built-in `notifyStrArr`: progress-message verb per template.
pub fn builtin_notifies() -> BTreeMap<String, String> {
    [("6".to_string(), "踢人".to_string())].into_iter().collect()
}

/// `mergeDict(d1, d2)`: shallow merge, `d2` wins per key. Python
/// merges remote config over the built-ins this way for
/// `positions`, `notifies` and `extensionConfig`.
pub fn merge_dict<V: Clone>(
    base: &BTreeMap<String, V>,
    over: &BTreeMap<String, V>,
) -> BTreeMap<String, V> {
    let mut out = base.clone();
    for (k, v) in over {
        out.insert(k.clone(), v.clone());
    }
    out
}

/// Template identifier: numeric id or remote-config name. Python
/// keeps it as `int` when it parses, else `str`; both stringify
/// identically for file names, so one string form suffices, but
/// the distinction drives selection precedence (see
/// [`select_template`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplateId {
    Number(i64),
    Name(String),
}

impl TemplateId {
    /// Python `int(s)` success test (also accepts `+3`/`-3` and
    /// surrounding whitespace; parameters never contain spaces).
    pub fn parse(s: &str) -> Self {
        match s.trim().parse::<i64>() {
            Ok(n) => Self::Number(n),
            Err(_) => Self::Name(s.to_string()),
        }
    }
    pub fn as_str(&self) -> String {
        match self {
            Self::Number(n) => n.to_string(),
            Self::Name(s) => s.clone(),
        }
    }
    pub fn is_truthy(&self) -> bool {
        match self {
            Self::Number(n) => *n != 0,
            Self::Name(s) => !s.is_empty(),
        }
    }
}

/// Who the avatar belongs to, as Python resolves it before any
/// control-token handling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EatTarget {
    /// Reply target, or self when the argument is a control token
    /// or absent. Caller already has the user object.
    Known,
    /// `parameter[0]` to resolve via `get_users` (username or uid).
    Lookup(String),
}

/// What the command should do once the target's photo is confirmed
/// to exist (Python checks the photo before dispatching control
/// tokens — see module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EatAction {
    /// Generate the sticker. `template: None` = caller supplies
    /// `randint(1, MAX_NUMBER)` / default-config resolution via
    /// [`select_template`].
    Generate {
        rotate180: bool,
        explicit: Option<TemplateId>,
    },
    /// `-<id>`: store `eat.default-config = <id>`.
    SetDefault(TemplateId),
    /// `-` alone: delete `eat.default-config`.
    ClearDefault,
    /// `/<url>`: download config from URL, store the URL, load it.
    SubscribeRemote(String),
    /// `/delete`: delete the stored remote-config URL.
    DeleteRemote,
    /// `/` alone: re-download + load the subscribed config.
    UpdateRemote,
    /// `/<id>[,<id>...]`: re-download named templates only.
    UpdateTemplates(Vec<String>),
    /// `!` / `！`: list available templates.
    ListTemplates,
}

/// First phase, before photo check: parameter-count validation and
/// target resolution. `has_reply` = command replies to a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EatPlan {
    TooManyParams,
    Proceed { target: EatTarget },
}

pub fn plan(params: &[String], has_reply: bool) -> EatPlan {
    if params.len() > 2 {
        return EatPlan::TooManyParams;
    }
    if has_reply || params.len() != 1 {
        // Reply wins; with 0 or 2 params Python falls back to
        // self / parameter[0]-as-user only in the len==1 branch,
        // so 2 params also means self (parameter[1] ignored).
        // NOTE: with 2 params and no reply Python uses self, not
        // parameter[0] — preserved here.
        return EatPlan::Proceed {
            target: EatTarget::Known,
        };
    }
    let p = &params[0];
    if p.starts_with(['.', '/', '-', '!']) {
        EatPlan::Proceed {
            target: EatTarget::Known,
        }
    } else {
        EatPlan::Proceed {
            target: EatTarget::Lookup(p.clone()),
        }
    }
}

/// Second phase: dispatch on `parameter[0]` once the target photo
/// exists. Mirrors the `len(parameter) == 1` block; any other
/// arity (or a plain username/uid) generates.
pub fn action(params: &[String]) -> EatAction {
    if params.len() != 1 {
        return EatAction::Generate {
            rotate180: false,
            explicit: None,
        };
    }
    let p1 = &params[0];
    let mut chars = p1.chars();
    match chars.next() {
        Some('.') => {
            let rest = chars.as_str();
            EatAction::Generate {
                rotate180: true,
                explicit: (!rest.is_empty()).then(|| TemplateId::parse(rest)),
            }
        }
        Some('-') => {
            let rest = chars.as_str();
            if rest.is_empty() {
                EatAction::ClearDefault
            } else {
                let id = TemplateId::parse(rest);
                // Python: `if p2:` — `-0` is falsy and clears.
                if id.is_truthy() {
                    EatAction::SetDefault(id)
                } else {
                    EatAction::ClearDefault
                }
            }
        }
        Some('/') => {
            let rest = chars.as_str();
            if rest.is_empty() {
                EatAction::UpdateRemote
            } else if rest == "delete" {
                EatAction::DeleteRemote
            } else if rest.starts_with("http") {
                EatAction::SubscribeRemote(rest.to_string())
            } else {
                // Split on ASCII comma if present anywhere, else
                // full-width comma (Python picks one separator).
                let sep = if rest.contains(',') { ',' } else { '，' };
                EatAction::UpdateTemplates(
                    rest.split(sep).map(str::to_string).collect(),
                )
            }
        }
        Some('!') | Some('！') => EatAction::ListTemplates,
        _ => EatAction::Generate {
            rotate180: false,
            explicit: None,
        },
    }
}

/// Final template choice for [`EatAction::Generate`], mirroring
/// Python's precedence chain. `param0` is the raw single parameter
/// (`None` when arity != 1), `default_config` the stored
/// `eat.default-config` value, `random` the caller's
/// `randint(1, MAX_NUMBER)` roll. Returns (template, rotate180) —
/// rotation can also come from a `.`-prefixed default config.
///
/// Python chain:
/// 1. explicit token value (`p2`): name always wins, number wins
///    if > 0;
/// 2. else if not rotating and param0 exists: param0 itself as
///    template (number if it parses) — this is how `,x 3` and
///    `,x tui` select, and also why `,x @user` tries template
///    "@user" and fails template load (preserved);
/// 3. else stored default (`.` prefix = rotate + rest);
/// 4. else the random roll (initial value).
pub fn select_template(
    explicit: Option<&TemplateId>,
    rotate180: bool,
    param0: Option<&str>,
    default_config: Option<&str>,
    random: u32,
) -> (TemplateId, bool) {
    if let Some(id) = explicit {
        match id {
            TemplateId::Name(_) => return (id.clone(), rotate180),
            TemplateId::Number(n) if *n > 0 => return (id.clone(), rotate180),
            TemplateId::Number(_) => {}
        }
    }
    if !rotate180 {
        if let Some(p1) = param0 {
            // p1 as int > 0 or any string: Python's condition is
            // `(isinstance(p1,int) and p1>0) or isinstance(p1,str)`
            // and parameters are always str, so always taken.
            return (TemplateId::parse(p1), false);
        }
    }
    if let Some(cfg) = default_config.filter(|c| !c.is_empty()) {
        if let Ok(n) = cfg.trim().parse::<i64>() {
            return (TemplateId::Number(n), rotate180);
        }
        if let Some(rest) = cfg.strip_prefix('.') {
            return (TemplateId::parse(rest), true);
        }
        return (TemplateId::Name(cfg.to_string()), rotate180);
    }
    (TemplateId::Number(i64::from(random)), rotate180)
}

/// `f"正在生成 {notifyStr} 图片中 . . ."`; notify verb from
/// `notifyStrArr`, default [`DEFAULT_NOTIFY`].
pub fn generating_message(
    notifies: &BTreeMap<String, String>,
    template: &TemplateId,
    en: bool,
) -> String {
    let verb = notifies
        .get(&template.as_str())
        .map(String::as_str)
        .unwrap_or(DEFAULT_NOTIFY);
    if en {
        // Built-in verbs translate; remote-config verbs are user
        // data and pass through as-is.
        let verb = match verb {
            "吃头像" => "eat avatar",
            "踢人" => "kick",
            other => other,
        };
        format!("Generating {} image . . .", md_escape(verb))
    } else {
        format!("正在生成 {} 图片中 . . .", md_escape(verb))
    }
}

pub fn set_default_message(id: &TemplateId, en: bool) -> String {
    if en {
        format!("Default config set to: {}", md_escape(&id.as_str()))
    } else {
        format!("已经设置默认配置为：{}", md_escape(&id.as_str()))
    }
}

/// `!` listing: keys joined with `，`, chained second templates
/// hidden. Python builds `，k1，k2...`, deletes `，<next>` for each
/// chained target, then strips the leading comma. Iteration order
/// is dict insertion order in Python; `BTreeMap` sorts — callers
/// needing insertion order should pass keys via
/// [`template_list_from_keys`].
pub fn template_list(positions: &BTreeMap<String, Position>, en: bool) -> String {
    let keys: Vec<(&String, &Position)> = positions.iter().collect();
    template_list_from_keys(&keys, en)
}

pub fn template_list_from_keys(keys: &[(&String, &Position)], en: bool) -> String {
    let sep = if en { ", " } else { "，" };
    let mut txt = String::new();
    let mut hidden: Vec<&str> = Vec::new();
    for (key, pos) in keys {
        txt.push_str(sep);
        txt.push_str(key);
        if let Some(next) = &pos.next {
            hidden.push(next);
        }
    }
    for h in hidden {
        txt = txt.replace(&format!("{sep}{h}"), "");
    }
    let txt = txt.strip_prefix(sep).unwrap_or(&txt);
    if en {
        format!("Available templates:\n{}", md_escape(txt))
    } else {
        format!("目前已有的模版列表如下：\n{}", md_escape(txt))
    }
}

/// Template-load failure: `f"图片模版加载出错，请检查并更新配置：{number}"`
/// (chained layer uses `mask<next>.png` as the suffix instead).
pub fn template_load_error(suffix: &str, en: bool) -> String {
    if en {
        format!("Failed to load image template; please check and update the config: {}", md_escape(suffix))
    } else {
        format!("图片模版加载出错，请检查并更新配置：{}", md_escape(suffix))
    }
}

pub fn download_file_error(url: &str, en: bool) -> String {
    if en {
        format!("Failed to download file, url: {}", md_escape(url))
    } else {
        format!("下载文件异常，url：{}", md_escape(url))
    }
}

pub fn send_sticker_error(error: &str, en: bool) -> String {
    if en {
        format!("Failed to send sticker: {}", md_escape(error))
    } else {
        format!("发送贴纸失败: {}", md_escape(error))
    }
}

/// Result text of `downloadFileByIds`. Python joins Python sets,
/// so multi-id order is hash order — nondeterministic upstream;
/// here insertion order of the given slices is kept.
pub fn update_templates_message(
    success: &[String],
    failure: &[String],
    en: bool,
) -> String {
    if en {
        let mut s = "Template update complete".to_string();
        if !success.is_empty() {
            s.push_str(&format!("\nSuccessful templates: {}", success.iter().map(|n| md_escape(n)).collect::<Vec<_>>().join(", ")));
        }
        if !failure.is_empty() {
            s.push_str(&format!("\nFailed templates: {}", failure.iter().map(|n| md_escape(n)).collect::<Vec<_>>().join(", ")));
        }
        s
    } else {
        let mut s = "更新模版完成".to_string();
        if !success.is_empty() {
            s.push_str(&format!("\n成功模版如下：{}", success.iter().map(|n| md_escape(n)).collect::<Vec<_>>().join("，")));
        }
        if !failure.is_empty() {
            s.push_str(&format!("\n失败模版如下：{}", failure.iter().map(|n| md_escape(n)).collect::<Vec<_>>().join("，")));
        }
        s
    }
}

/// Template id extracted from a `needDownloadFileList` URL:
/// basename, up to first `.`, with `eat`/`mask` substrings removed
/// (Python `.replace`, all occurrences).
pub fn template_id_from_url(url: &str) -> String {
    let base = url.rsplit('/').next().unwrap_or(url);
    let stem = base.split('.').next().unwrap_or(base);
    stem.replace("eat", "").replace("mask", "")
}

/// Whether a download-list URL belongs to the requested id set:
/// Python tests `f",{fileName}," in f',{",".join(ids)},'`.
pub fn url_matches_ids(url: &str, ids: &[String]) -> bool {
    let ids_str = format!(",{},", ids.join(","));
    ids_str.contains(&format!(",{},", template_id_from_url(url)))
}

/// Built-in template file URLs ensured before generation.
pub fn builtin_template_urls() -> Vec<String> {
    (1..=MAX_NUMBER)
        .flat_map(|n| {
            [
                format!("{GIT_SOURCE}eat/eat{n}.png"),
                format!("{GIT_SOURCE}eat/mask{n}.png"),
            ]
        })
        .collect()
}

// --- Image compositing decisions (eat_it) ---------------------------

/// Pixel operations `eat_it` needs, abstracted over PIL. Sizes are
/// `(width, height)`. Implementations wrap a real image type;
/// this crate stays dependency-free.
pub trait EatImageBackend {
    type Image;
    fn size(&self, img: &Self::Image) -> (u32, u32);
    /// `Image.new("RGBA", size)`.
    fn new_rgba(&self, size: (u32, u32)) -> Self::Image;
    /// `img.resize(size, Image.LANCZOS)`.
    fn resize(&self, img: Self::Image, size: (u32, u32)) -> Self::Image;
    /// `img.crop((0, 0, w, h))`.
    fn crop(&self, img: Self::Image, size: (u32, u32)) -> Self::Image;
    /// `dst.paste(src, (x, y), mask)` — alpha-composite via mask.
    fn paste_masked(
        &self,
        dst: &mut Self::Image,
        src: &Self::Image,
        at: (i64, i64),
        mask: &Self::Image,
    );
    /// `img.rotate(180)`.
    fn rotate180(&self, img: Self::Image) -> Self::Image;
}

/// Geometry `eat_it` applies to the avatar before masking: if the
/// mask is smaller than the photo in *both* dimensions, scale the
/// photo down by `photo_h / mask_h` (truncating), then crop to the
/// mask size. Returns (resize_to, crop_to); resize is `None` when
/// Python skips it.
pub fn photo_fit(mask: (u32, u32), photo: (u32, u32)) -> (Option<(u32, u32)>, (u32, u32)) {
    let resize = if mask.0 < photo.0 && mask.1 < photo.1 {
        let scale = f64::from(photo.1) / f64::from(mask.1);
        Some((
            (f64::from(photo.0) / scale) as u32,
            (f64::from(photo.1) / scale) as u32,
        ))
    } else {
        None
    };
    (resize, mask)
}

/// Final rescale: long side to 512, truncating, skipped when the
/// long side already is 512. `None` = keep size.
pub fn output_size(base: (u32, u32)) -> Option<(u32, u32)> {
    let temp = base.0.max(base.1);
    if temp == OUTPUT_LONG_SIDE {
        return None;
    }
    let scale = f64::from(OUTPUT_LONG_SIDE) / f64::from(temp);
    Some((
        (f64::from(base.0) * scale) as u32,
        (f64::from(base.1) * scale) as u32,
    ))
}

/// One compositing layer decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EatLayer {
    pub position: Position,
    /// `extensionConfig[id]["isSwap"]`: avatar layer under base.
    pub swap: bool,
    /// Chained second template id, only at layer 0.
    pub chain: Option<String>,
}

pub fn layer_decision(
    positions: &BTreeMap<String, Position>,
    extension_swap: &BTreeMap<String, bool>,
    template: &TemplateId,
    layer: u32,
) -> Option<EatLayer> {
    let pos = positions.get(&template.as_str())?.clone();
    let swap = extension_swap
        .get(&template.as_str())
        .copied()
        .unwrap_or(false);
    let chain = if layer == 0 { pos.next.clone() } else { None };
    Some(EatLayer {
        position: pos,
        swap,
        chain,
    })
}

/// Run one `eat_it` layer (without the chained recursion, which
/// needs a fresh avatar download — caller recurses with
/// `layer + 1` when [`EatLayer::chain`] is set, using the
/// *command sender's* avatar, as Python does).
pub fn eat_it<B: EatImageBackend>(
    backend: &B,
    mut base: B::Image,
    mask: &B::Image,
    photo: B::Image,
    decision: &EatLayer,
) -> B::Image {
    let mask_size = backend.size(mask);
    let (resize, crop) = photo_fit(mask_size, backend.size(&photo));
    let photo = match resize {
        Some(size) => backend.resize(photo, size),
        None => photo,
    };
    let photo = backend.crop(photo, crop);
    let mut masked = backend.new_rgba(mask_size);
    backend.paste_masked(&mut masked, &photo, (0, 0), mask);
    let at = (decision.position.x, decision.position.y);
    if decision.swap {
        let mut bg = backend.new_rgba(backend.size(&base));
        backend.paste_masked(&mut bg, &masked, at, &masked);
        backend.paste_masked(&mut bg, &base, (0, 0), &base);
        base = bg;
    } else {
        backend.paste_masked(&mut base, &masked, at, &masked);
    }
    if let Some(size) = output_size(backend.size(&base)) {
        base = backend.resize(base, size);
    }
    base
}

// --- Backend ----------------------------------------------------------

/// Minimal JSON value (config.json + kv file). musemaid-plugins has
/// `serde` but no JSON format crate in its dependencies, and the
/// config shape is small; object order is preserved because the
/// template listing follows Python dict insertion order.
#[derive(Debug, Clone, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }
}

fn parse_json(text: &str) -> Result<Json, String> {
    struct P<'a> {
        chars: std::iter::Peekable<std::str::Chars<'a>>,
    }
    impl P<'_> {
        fn ws(&mut self) {
            while self.chars.peek().is_some_and(|c| c.is_whitespace()) {
                self.chars.next();
            }
        }
        fn expect(&mut self, want: char) -> Result<(), String> {
            self.ws();
            match self.chars.next() {
                Some(c) if c == want => Ok(()),
                other => Err(format!("expected {want:?}, got {other:?}")),
            }
        }
        fn value(&mut self) -> Result<Json, String> {
            self.ws();
            match self.chars.peek() {
                Some('{') => {
                    self.chars.next();
                    let mut entries = Vec::new();
                    self.ws();
                    if self.chars.peek() == Some(&'}') {
                        self.chars.next();
                        return Ok(Json::Obj(entries));
                    }
                    loop {
                        let key = match self.value()? {
                            Json::Str(s) => s,
                            _ => return Err("object key is not a string".into()),
                        };
                        self.expect(':')?;
                        let val = self.value()?;
                        entries.push((key, val));
                        self.ws();
                        match self.chars.next() {
                            Some(',') => continue,
                            Some('}') => break,
                            other => return Err(format!("expected , or }}, got {other:?}")),
                        }
                    }
                    Ok(Json::Obj(entries))
                }
                Some('[') => {
                    self.chars.next();
                    let mut items = Vec::new();
                    self.ws();
                    if self.chars.peek() == Some(&']') {
                        self.chars.next();
                        return Ok(Json::Arr(items));
                    }
                    loop {
                        items.push(self.value()?);
                        self.ws();
                        match self.chars.next() {
                            Some(',') => continue,
                            Some(']') => break,
                            other => return Err(format!("expected , or ], got {other:?}")),
                        }
                    }
                    Ok(Json::Arr(items))
                }
                Some('"') => Ok(Json::Str(self.string()?)),
                Some('t') => self.literal("true", Json::Bool(true)),
                Some('f') => self.literal("false", Json::Bool(false)),
                Some('n') => self.literal("null", Json::Null),
                Some(_) => self.number(),
                None => Err("unexpected end of JSON".into()),
            }
        }
        fn literal(&mut self, word: &str, value: Json) -> Result<Json, String> {
            for want in word.chars() {
                if self.chars.next() != Some(want) {
                    return Err(format!("bad literal, expected {word}"));
                }
            }
            Ok(value)
        }
        fn number(&mut self) -> Result<Json, String> {
            let mut s = String::new();
            while let Some(c) = self.chars.peek() {
                if c.is_ascii_digit() || matches!(c, '-' | '+' | '.' | 'e' | 'E') {
                    s.push(*c);
                    self.chars.next();
                } else {
                    break;
                }
            }
            s.parse::<f64>()
                .map(Json::Num)
                .map_err(|_| format!("bad number {s:?}"))
        }
        fn hex4(&mut self) -> Result<u32, String> {
            let mut v = 0u32;
            for _ in 0..4 {
                let c = self.chars.next().ok_or("short \\u escape")?;
                v = v * 16 + c.to_digit(16).ok_or("bad \\u escape")?;
            }
            Ok(v)
        }
        fn string(&mut self) -> Result<String, String> {
            self.expect('"')?;
            let mut out = String::new();
            loop {
                match self.chars.next().ok_or("unterminated string")? {
                    '"' => return Ok(out),
                    '\\' => match self.chars.next().ok_or("unterminated escape")? {
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        '/' => out.push('/'),
                        'b' => out.push('\u{0008}'),
                        'f' => out.push('\u{000C}'),
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        'u' => {
                            let hi = self.hex4()?;
                            if (0xD800..0xDC00).contains(&hi) {
                                // Surrogate pair.
                                if self.chars.next() == Some('\\')
                                    && self.chars.next() == Some('u')
                                {
                                    let lo = self.hex4()?;
                                    let c = 0x10000
                                        + ((hi - 0xD800) << 10)
                                        + lo.saturating_sub(0xDC00);
                                    out.push(char::from_u32(c).unwrap_or('\u{FFFD}'));
                                } else {
                                    out.push('\u{FFFD}');
                                }
                            } else {
                                out.push(char::from_u32(hi).unwrap_or('\u{FFFD}'));
                            }
                        }
                        other => return Err(format!("bad escape \\{other}")),
                    },
                    c => out.push(c),
                }
            }
        }
    }
    let mut parser = P {
        chars: text.chars().peekable(),
    };
    let value = parser.value()?;
    parser.ws();
    if parser.chars.next().is_some() {
        return Err("trailing data after JSON value".into());
    }
    Ok(value)
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Merged template config: builtins with remote `config.json`
/// merged over them (Python `loadConfigFile`). Positions keep
/// insertion order for the `!` listing. Unlike Python's globals,
/// each load starts from the builtins, so keys removed from the
/// remote config actually disappear.
#[derive(Debug, Clone, PartialEq)]
pub struct EatConfig {
    pub positions: Vec<(String, Position)>,
    pub notifies: BTreeMap<String, String>,
    pub extension_swap: BTreeMap<String, bool>,
    pub need_download: Vec<String>,
}

impl EatConfig {
    pub fn builtin() -> Self {
        Self {
            positions: builtin_positions().into_iter().collect(),
            notifies: builtin_notifies(),
            extension_swap: BTreeMap::new(),
            need_download: Vec::new(),
        }
    }

    pub fn positions_map(&self) -> BTreeMap<String, Position> {
        self.positions.iter().cloned().collect()
    }

    pub fn template_list(&self, en: bool) -> String {
        let keys: Vec<(&String, &Position)> =
            self.positions.iter().map(|(k, v)| (k, v)).collect();
        template_list_from_keys(&keys, en)
    }

    /// Parse remote config JSON and merge over the builtins.
    /// `positions`, `notifies` and `needDownloadFileList` are
    /// required (Python KeyError → load failure);
    /// `extensionConfig` is optional.
    pub fn from_remote_json(content: &str) -> Result<Self, String> {
        let root = parse_json(content)?;
        let mut config = Self::builtin();

        let positions = root
            .get("positions")
            .ok_or("config missing \"positions\"")?;
        let Json::Obj(entries) = positions else {
            return Err("\"positions\" is not an object".into());
        };
        for (key, value) in entries {
            let Json::Arr(items) = value else {
                return Err(format!("positions[{key:?}] is not an array"));
            };
            let num = |i: usize| -> Result<i64, String> {
                match items.get(i) {
                    Some(Json::Num(n)) => Ok(*n as i64),
                    _ => Err(format!("positions[{key:?}][{i}] is not a number")),
                }
            };
            let pos = Position {
                x: num(0)?,
                y: num(1)?,
                next: items.get(2).and_then(Json::as_str).map(str::to_string),
            };
            match config.positions.iter_mut().find(|(k, _)| k == key) {
                Some((_, slot)) => *slot = pos,
                None => config.positions.push((key.clone(), pos)),
            }
        }

        let notifies = root.get("notifies").ok_or("config missing \"notifies\"")?;
        let Json::Obj(entries) = notifies else {
            return Err("\"notifies\" is not an object".into());
        };
        for (key, value) in entries {
            if let Some(s) = value.as_str() {
                config.notifies.insert(key.clone(), s.to_string());
            }
        }

        if let Some(Json::Obj(entries)) = root.get("extensionConfig") {
            for (key, value) in entries {
                let swap = match value.get("isSwap") {
                    Some(Json::Bool(b)) => *b,
                    Some(Json::Null) | None => false,
                    Some(_) => true, // Python truthiness
                };
                config.extension_swap.insert(key.clone(), swap);
            }
        }

        let need = root
            .get("needDownloadFileList")
            .ok_or("config missing \"needDownloadFileList\"")?;
        let Json::Arr(items) = need else {
            return Err("\"needDownloadFileList\" is not an array".into());
        };
        config.need_download = items
            .iter()
            .filter_map(|i| i.as_str().map(str::to_string))
            .collect();
        Ok(config)
    }
}

/// Key-value store for `eat.default-config` and
/// `eat.configFileRemoteUrl` (Python `sqlite[...]`). The
/// transport should supply a sqlite-backed store at cutover;
/// until then [`JsonFileKvStore`] keeps the values in a JSON file
/// next to the templates.
pub trait EatKvStore {
    fn get(&self, key: &str) -> Option<String>;
    fn set(&mut self, key: &str, value: &str);
    fn delete(&mut self, key: &str);
}

#[derive(Debug, Default)]
pub struct MemoryKvStore(pub BTreeMap<String, String>);

impl EatKvStore for MemoryKvStore {
    fn get(&self, key: &str) -> Option<String> {
        self.0.get(key).cloned()
    }
    fn set(&mut self, key: &str, value: &str) {
        self.0.insert(key.to_string(), value.to_string());
    }
    fn delete(&mut self, key: &str) {
        self.0.remove(key);
    }
}

#[derive(Debug, Clone)]
pub struct JsonFileKvStore {
    pub path: PathBuf,
}

impl JsonFileKvStore {
    fn read_all(&self) -> BTreeMap<String, String> {
        let Ok(content) = std::fs::read_to_string(&self.path) else {
            return BTreeMap::new();
        };
        match parse_json(&content) {
            Ok(Json::Obj(entries)) => entries
                .into_iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_string())))
                .collect(),
            _ => BTreeMap::new(),
        }
    }
    fn write_all(&self, map: &BTreeMap<String, String>) {
        let body = map
            .iter()
            .map(|(k, v)| format!("{}: {}", json_escape(k), json_escape(v)))
            .collect::<Vec<_>>()
            .join(", ");
        // Atomic tmp + rename: a concurrent reader must never see
        // the truncated file an in-place write exposes (it would
        // parse as an empty store and drop every other key).
        let _ = write_atomically(&self.path, format!("{{{body}}}").as_bytes());
    }
}

/// Serializes [`JsonFileKvStore`] read-modify-write cycles.
/// Each command builds its own store instance on its own
/// blocking thread, so without this two concurrent `set`s read
/// the same snapshot and the later write loses the earlier key.
/// One userbot process owns the file, so an in-process lock
/// suffices; `get` needs none (writes land by atomic rename).
static KV_WRITE_LOCK: Mutex<()> = Mutex::new(());

impl EatKvStore for JsonFileKvStore {
    fn get(&self, key: &str) -> Option<String> {
        self.read_all().get(key).cloned()
    }
    fn set(&mut self, key: &str, value: &str) {
        let _guard = KV_WRITE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut map = self.read_all();
        map.insert(key.to_string(), value.to_string());
        self.write_all(&map);
    }
    fn delete(&mut self, key: &str) {
        let _guard = KV_WRITE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut map = self.read_all();
        map.remove(key);
        self.write_all(&map);
    }
}

/// What the transport should do after [`EatBackend::execute`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EatOutcome {
    /// Edit the command message to this text.
    Edit(String),
    /// Edit the command to `progress_message`, send `path` as a
    /// document (replying to `reply_to_message_id` when set),
    /// delete the command on success, edit it to
    /// `send_sticker_error(...)` on failure, and remove `path`
    /// afterwards — Python's exact sequence. `chain_error` is
    /// edited into the progress message mid-flight when the
    /// chained template failed to load (sticker still sent).
    Sticker {
        progress_message: String,
        path: PathBuf,
        reply_to_message_id: Option<i64>,
        chain_error: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EatCompositeError {
    /// Base/mask template image missing or unreadable.
    TemplateLoad(String),
    /// Avatar file missing or unreadable.
    PhotoLoad,
    /// PIL subprocess failed some other way.
    Backend(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EatCompositeOutcome {
    pub path: PathBuf,
    pub chain_error: Option<String>,
}

/// Template/config/image backend. Default `eat_dir` is
/// `~/musemaid/plugins/eat` (override `MUSEMAID_EAT_DIR`).
#[derive(Debug, Clone)]
pub struct EatBackend {
    pub eat_dir: PathBuf,
    pub python_bin: PathBuf,
    pub curl_bin: PathBuf,
    pub proxy: Option<String>,
    pub ca_file: Option<PathBuf>,
    pub git_source: String,
    /// Test hook: fixed `randint(1, MAX_NUMBER)` roll.
    pub forced_random: Option<u32>,
}

impl Default for EatBackend {
    fn default() -> Self {
        Self {
            eat_dir: crate::env_or_home("MUSEMAID_EAT_DIR", "musemaid/plugins/eat"),
            python_bin: PathBuf::from(
                std::env::var("MUSEMAID_PYTHON_BIN").unwrap_or_else(|_| "python3".into()),
            ),
            curl_bin: PathBuf::from("curl"),
            proxy: crate::proxy_from_env(),
            ca_file: crate::ca_file_from_env(),
            git_source: GIT_SOURCE.to_string(),
            forced_random: None,
        }
    }
}

impl EatBackend {
    pub fn config_path(&self) -> PathBuf {
        self.eat_dir.join("config.json")
    }

    /// Python `downloadFileFromUrl`: 0 on success (body written
    /// regardless of HTTP status), -1 on transport error.
    /// Downloads to a unique sibling temp file and renames over
    /// `path` only on success: writing straight to `path` would
    /// expose a partial file to concurrent commands (their
    /// `exists()` checks pass on a truncated template/config)
    /// and a failed re-download would clobber the previously
    /// good file, since curl truncates its `-o` target up front.
    pub fn download_url_to(&self, url: &str, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let tmp = temp_sibling(path);
        let mut cmd = Command::new(&self.curl_bin);
        cmd.args(crate::curl_base_args(
            self.proxy.as_deref(),
            self.ca_file.as_deref(),
        ))
        .args(["--max-time", "60", "-o"])
        .arg(&tmp)
        .arg(url);
        let result = match cmd.output() {
            Ok(out) if out.status.success() && tmp.exists() => {
                std::fs::rename(&tmp, path).map_err(|e| e.to_string())
            }
            Ok(out) => Err(format!("curl exited {}", out.status)),
            Err(e) => Err(e.to_string()),
        };
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    /// Ensure builtin templates 1..=6 exist, downloading missing
    /// ones from `git_source` (Python does this on every command,
    /// after the avatar download). Returns failed URLs.
    pub fn ensure_builtin_templates(&self) -> Vec<String> {
        let mut failed = Vec::new();
        for n in 1..=MAX_NUMBER {
            for kind in ["eat", "mask"] {
                let path = self.eat_dir.join(format!("{kind}{n}.png"));
                if !path.exists() {
                    let url = format!("{}eat/{kind}{n}.png", self.git_source);
                    if self.download_url_to(&url, &path).is_err() {
                        failed.push(url);
                    }
                }
            }
        }
        failed
    }

    /// Python `loadConfigFile`: parse + merge config.json, then
    /// download `needDownloadFileList` entries that are missing
    /// (or all of them when `force_download`).
    pub fn load_config(
        &self,
        force_download: bool,
        en: bool,
    ) -> Result<EatConfig, String> {
        let content =
            std::fs::read_to_string(self.config_path()).map_err(|e| e.to_string())?;
        let config = EatConfig::from_remote_json(&content)?;
        for url in &config.need_download {
            let file_name = url.rsplit('/').next().unwrap_or(url);
            let path = self.eat_dir.join(file_name);
            if force_download || !path.exists() {
                self.download_url_to(url, &path)
                    .map_err(|_| download_file_error(url, en))?;
            }
        }
        Ok(config)
    }

    /// Effective subscription URL: explicit subscription, else
    /// the default; `None` only after `-x /delete` (tombstone).
    fn remote_url(kv: &dyn EatKvStore) -> Option<String> {
        match kv.get(CONFIG_FILE_REMOTE_URL_KEY) {
            Some(url) if url.is_empty() => None,
            Some(url) => Some(url),
            None => Some(DEFAULT_REMOTE_CONFIG_URL.to_string()),
        }
    }

    /// Fetch the remote config on first use (fresh install).
    /// Returns true when a config file is present afterwards.
    fn ensure_remote_config(&self, kv: &mut dyn EatKvStore) -> bool {
        if self.config_path().exists() {
            return true;
        }
        let Some(url) = Self::remote_url(kv) else {
            return false;
        };
        if self.download_url_to(&url, &self.config_path()).is_err() {
            return false;
        }
        if kv.get(CONFIG_FILE_REMOTE_URL_KEY).is_none() {
            kv.set(CONFIG_FILE_REMOTE_URL_KEY, &url);
        }
        true
    }

    /// Parse the local config without downloading templates.
    fn parse_local_config(&self) -> Result<EatConfig, String> {
        let content =
            std::fs::read_to_string(self.config_path()).map_err(|e| e.to_string())?;
        EatConfig::from_remote_json(&content)
    }

    /// Download only the eat/mask files for `template` (and its
    /// chained second template) that are still missing.
    fn ensure_template_files(&self, config: &EatConfig, template: &TemplateId) {
        let mut ids = vec![template.as_str()];
        if let Some((_, pos)) = config.positions.iter().find(|(k, _)| *k == ids[0]) {
            if let Some(next) = &pos.next {
                ids.push(next.clone());
            }
        }
        for url in &config.need_download {
            if !ids.contains(&template_id_from_url(url)) {
                continue;
            }
            let file_name = url.rsplit('/').next().unwrap_or(url);
            let path = self.eat_dir.join(file_name);
            if !path.exists() {
                let _ = self.download_url_to(url, &path);
            }
        }
    }

    /// Python `downloadFileByIds`: re-download only the named
    /// templates from the config's download list. `Err` carries
    /// the user-visible failure message.
    pub fn download_by_ids(
        &self,
        ids: &[String],
        en: bool,
    ) -> Result<String, String> {
        let content = std::fs::read_to_string(self.config_path())
            .map_err(|_| err_update_templates_text(en).to_string())?;
        let root = parse_json(&content)
            .map_err(|_| err_update_templates_text(en).to_string())?;
        let Some(Json::Arr(items)) = root.get("needDownloadFileList") else {
            return Err(err_update_templates_text(en).to_string());
        };
        let mut success: Vec<String> = Vec::new();
        let mut failure: Vec<String> = Vec::new();
        for item in items {
            let Some(url) = item.as_str() else { continue };
            if !url_matches_ids(url, ids) {
                continue;
            }
            let id = template_id_from_url(url);
            let file_name = url.rsplit('/').next().unwrap_or(url);
            let path = self.eat_dir.join(file_name);
            let bucket = if self.download_url_to(url, &path).is_ok() {
                &mut success
            } else {
                &mut failure
            };
            if !bucket.contains(&id) {
                bucket.push(id);
            }
        }
        Ok(update_templates_message(&success, &failure, en))
    }

    /// Composite one sticker with PIL. `photo` is the target
    /// avatar file; `sender_photo` the command sender's avatar
    /// (chained templates composite it as the second layer, as
    /// Python re-downloads `context.from_user`'s photo). Output
    /// is a unique `<eat_dir>/eat-<suffix>.webp` per call (the
    /// fixed `eat.webp` let concurrent commands overwrite, send,
    /// and delete each other's sticker); the caller removes it
    /// after sending.
    pub fn composite(
        &self,
        config: &EatConfig,
        template: &TemplateId,
        rotate180: bool,
        photo: &Path,
        sender_photo: Option<&Path>,
        en: bool,
    ) -> Result<EatCompositeOutcome, EatCompositeError> {
        let out_path = self
            .eat_dir
            .join(format!("eat-{}.webp", fresh_temp_suffix()));
        let positions = config
            .positions
            .iter()
            .map(|(k, p)| {
                let next = match &p.next {
                    Some(n) => format!(", {}", json_escape(n)),
                    None => String::new(),
                };
                format!("{}: [{}, {}{}]", json_escape(k), p.x, p.y, next)
            })
            .collect::<Vec<_>>()
            .join(", ");
        let swap = config
            .extension_swap
            .iter()
            .map(|(k, v)| format!("{}: {}", json_escape(k), v))
            .collect::<Vec<_>>()
            .join(", ");
        let sender = match sender_photo {
            Some(p) => json_escape(&p.display().to_string()),
            None => "null".to_string(),
        };
        let spec = format!(
            "{{\"eat_dir\": {}, \"template\": {}, \"rotate\": {}, \
             \"photo\": {}, \"sender_photo\": {}, \
             \"positions\": {{{}}}, \"swap\": {{{}}}, \"out\": {}}}",
            json_escape(&self.eat_dir.display().to_string()),
            json_escape(&template.as_str()),
            rotate180,
            json_escape(&photo.display().to_string()),
            sender,
            positions,
            swap,
            json_escape(&out_path.display().to_string()),
        );
        let mut child = Command::new(&self.python_bin)
            .args(["-c", COMPOSITE_SCRIPT])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| EatCompositeError::Backend(e.to_string()))?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(spec.as_bytes());
        }
        let out = child
            .wait_with_output()
            .map_err(|e| EatCompositeError::Backend(e.to_string()))?;
        let result = match out.status.code() {
            Some(0) => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                let chain_error = stdout
                    .lines()
                    .find_map(|l| l.strip_prefix("CHAIN_ERROR "))
                    .map(|suffix| template_load_error(suffix.trim(), en));
                Ok(EatCompositeOutcome {
                    path: out_path.clone(),
                    chain_error,
                })
            }
            Some(3) => Err(EatCompositeError::TemplateLoad(template.as_str())),
            Some(4) => Err(EatCompositeError::PhotoLoad),
            _ => Err(EatCompositeError::Backend(
                String::from_utf8_lossy(&out.stderr).trim().to_string(),
            )),
        };
        if result.is_err() {
            // Unique name means nothing overwrites a partial
            // output later; don't litter eat_dir with it.
            let _ = std::fs::remove_file(&out_path);
        }
        result
    }

    fn random_roll(&self) -> u32 {
        if let Some(n) = self.forced_random {
            return n.clamp(1, MAX_NUMBER);
        }
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        (nanos % u128::from(MAX_NUMBER)) as u32 + 1
    }

    /// Full post-photo-gate flow: the caller has resolved the
    /// target, confirmed it has an avatar, and downloaded it to
    /// `photo` (control actions ignore `photo`, but Python still
    /// requires the gate). Mirrors eatx.py dispatch order,
    /// including builtin-template ensure before dispatch and
    /// avatar-file cleanup after a successful composite.
    pub fn execute(
        &self,
        params: &[String],
        kv: &mut dyn EatKvStore,
        photo: Option<&Path>,
        sender_photo: Option<&Path>,
        reply_to_message_id: Option<i64>,
        en: bool,
    ) -> EatOutcome {
        let _ = std::fs::create_dir_all(&self.eat_dir);
        self.ensure_builtin_templates();
        match action(params) {
            EatAction::SetDefault(id) => {
                kv.set(DEFAULT_CONFIG_KEY, &id.as_str());
                EatOutcome::Edit(set_default_message(&id, en))
            }
            EatAction::ClearDefault => {
                kv.delete(DEFAULT_CONFIG_KEY);
                EatOutcome::Edit(msg_cleared_default_text(en).to_string())
            }
            EatAction::DeleteRemote => {
                // Tombstone: opt out of the default subscription
                // instead of re-fetching it on next use.
                kv.set(CONFIG_FILE_REMOTE_URL_KEY, "");
                let _ = std::fs::remove_file(self.config_path());
                EatOutcome::Edit(msg_cleared_remote_url_text(en).to_string())
            }
            EatAction::SubscribeRemote(url) => {
                if self.download_url_to(&url, &self.config_path()).is_err() {
                    return EatOutcome::Edit(err_download_config_text(en).to_string());
                }
                kv.set(CONFIG_FILE_REMOTE_URL_KEY, &url);
                match self.load_config(true, en) {
                    Ok(_) => EatOutcome::Edit(msg_download_load_ok_text(en).to_string()),
                    Err(_) => EatOutcome::Edit(err_load_config_text(en).to_string()),
                }
            }
            EatAction::UpdateRemote => {
                if let Some(url) = Self::remote_url(kv) {
                    if self.download_url_to(&url, &self.config_path()).is_err()
                        || self.load_config(true, en).is_err()
                    {
                        return EatOutcome::Edit(err_update_remote_text(en).to_string());
                    }
                }
                EatOutcome::Edit(msg_update_remote_ok_text(en).to_string())
            }
            EatAction::UpdateTemplates(ids) => {
                let Some(url) = Self::remote_url(kv) else {
                    return EatOutcome::Edit(msg_no_remote_sub_text(en).to_string());
                };
                if self.download_url_to(&url, &self.config_path()).is_err() {
                    return EatOutcome::Edit(err_download_config_text(en).to_string());
                }
                if self.load_config(false, en).is_err() {
                    return EatOutcome::Edit(err_load_config_text(en).to_string());
                }
                match self.download_by_ids(&ids, en) {
                    Ok(msg) => EatOutcome::Edit(msg),
                    Err(msg) => EatOutcome::Edit(msg),
                }
            }
            EatAction::ListTemplates => {
                if self.ensure_remote_config(kv) {
                    match self.parse_local_config() {
                        Ok(config) => EatOutcome::Edit(config.template_list(en)),
                        Err(_) => EatOutcome::Edit(err_load_config_text(en).to_string()),
                    }
                } else {
                    EatOutcome::Edit(EatConfig::builtin().template_list(en))
                }
            }
            EatAction::Generate {
                rotate180,
                explicit,
            } => {
                let Some(photo) = photo else {
                    return EatOutcome::Edit(err_photo_invisible_text(en).to_string());
                };
                let param0 = if params.len() == 1 {
                    Some(params[0].as_str())
                } else {
                    None
                };
                let default_config = kv.get(DEFAULT_CONFIG_KEY);
                let (template, rotate) = select_template(
                    explicit.as_ref(),
                    rotate180,
                    param0,
                    default_config.as_deref(),
                    self.random_roll(),
                );
                let config = if self.ensure_remote_config(kv) {
                    match self.parse_local_config() {
                        Ok(c) => c,
                        Err(_) => {
                            remove_avatar_files(photo, sender_photo);
                            return EatOutcome::Edit(
                                err_load_config_text(en).to_string(),
                            );
                        }
                    }
                } else {
                    EatConfig::builtin()
                };
                self.ensure_template_files(&config, &template);
                let progress = generating_message(&config.notifies, &template, en);
                let result =
                    self.composite(&config, &template, rotate, photo, sender_photo, en);
                // Python safe_remove of the downloaded avatar
                // files after saving the sticker; also on failure,
                // since avatar paths are unique per invocation now
                // and nothing would ever overwrite a leaked file.
                remove_avatar_files(photo, sender_photo);
                match result {
                    Ok(outcome) => EatOutcome::Sticker {
                        progress_message: progress,
                        path: outcome.path,
                        reply_to_message_id,
                        chain_error: outcome.chain_error,
                    },
                    Err(EatCompositeError::TemplateLoad(id)) => {
                        EatOutcome::Edit(template_load_error(&id, en))
                    }
                    Err(EatCompositeError::PhotoLoad) => {
                        EatOutcome::Edit(err_photo_invisible_text(en).to_string())
                    }
                    Err(EatCompositeError::Backend(msg)) => {
                        EatOutcome::Edit(send_sticker_error(&msg, en))
                    }
                }
            }
        }
    }
}

/// Embedded PIL compositor, ported from eatx.py `eat_it` + the
/// generate tail. Spec JSON on stdin; exit 3 = template load
/// failure, 4 = avatar load failure; `CHAIN_ERROR <suffix>` on
/// stdout when the chained layer failed (sticker still saved).
const COMPOSITE_SCRIPT: &str = r#"
import json, sys
from PIL import Image

spec = json.load(sys.stdin)
positions = spec["positions"]
swap = spec["swap"]
eat_path = spec["eat_dir"].rstrip("/") + "/"
template = spec["template"]

def eat_it(base, mask, photo, number, layer=0):
    mask_size = mask.size
    photo_size = photo.size
    if mask_size[0] < photo_size[0] and mask_size[1] < photo_size[1]:
        scale = photo_size[1] / mask_size[1]
        photo = photo.resize(
            (int(photo_size[0] / scale), int(photo_size[1] / scale)), Image.LANCZOS)
    photo = photo.crop((0, 0, mask_size[0], mask_size[1]))
    mask1 = Image.new("RGBA", mask_size)
    mask1.paste(photo, mask=mask)
    number_position = positions[str(number)]
    is_swap = bool(swap.get(str(number), False))
    if is_swap:
        photo_bg = Image.new("RGBA", base.size)
        photo_bg.paste(mask1, (number_position[0], number_position[1]), mask1)
        photo_bg.paste(base, (0, 0), base)
        base = photo_bg
    else:
        base.paste(mask1, (number_position[0], number_position[1]), mask1)
    is_continue = len(number_position) > 2 and layer == 0
    if is_continue:
        try:
            mark_img = Image.open(spec["sender_photo"])
            mask_img = Image.open(
                f"{eat_path}mask{number_position[2]}.png").convert("RGBA")
        except Exception:
            print(f"CHAIN_ERROR mask{number_position[2]}.png")
            return base
        base = eat_it(base, mask_img, mark_img, number_position[2], layer + 1)
    temp = base.size[0] if base.size[0] > base.size[1] else base.size[1]
    if temp != 512:
        scale = 512 / temp
        base = base.resize(
            (int(base.size[0] * scale), int(base.size[1] * scale)), Image.LANCZOS)
    return base

try:
    mark_img = Image.open(spec["photo"])
except Exception:
    sys.exit(4)
try:
    eat_img = Image.open(f"{eat_path}eat{template}.png")
    mask_img = Image.open(f"{eat_path}mask{template}.png").convert("RGBA")
except Exception:
    sys.exit(3)
if spec["rotate"]:
    mark_img = mark_img.rotate(180)
result = eat_it(eat_img, mask_img, mark_img, template)
result.save(spec["out"])
"#;

/// Generation needs avatar download + document send from the
/// transport (see module docs); control actions run for real.
pub const MSG_TRANSPORT_NOT_WIRED: &str =
    "x: avatar download/sticker send not wired yet (transport)";

pub fn msg_transport_not_wired_text(en: bool) -> &'static str {
    let _ = en;
    MSG_TRANSPORT_NOT_WIRED
}

/// Plugin descriptor with the real backend.
pub struct EatxPlugin {
    backend: EatBackend,
}

impl Default for EatxPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl EatxPlugin {
    pub fn new() -> Self {
        Self {
            backend: EatBackend::default(),
        }
    }
    pub fn with_backend(backend: EatBackend) -> Self {
        Self { backend }
    }
}

impl Plugin for EatxPlugin {
    fn name(&self) -> &'static str {
        COMMAND
    }
    fn description(&self) -> &'static str {
        description_text(true)
    }
    fn handle<'a>(&'a self, ctx: &'a CommandContext) -> BoxFuture<'a, PluginOutcome> {
        let params = ctx.command.args.clone();
        match plan(&params, ctx.reply_to_message_id.is_some()) {
            EatPlan::TooManyParams => {
                Box::pin(async {
                    PluginOutcome::Edit(err_too_many_params_text(true).to_string())
                })
            }
            EatPlan::Proceed { .. } => {
                if matches!(action(&params), EatAction::Generate { .. }) {
                    Box::pin(async {
                        PluginOutcome::Edit(msg_transport_not_wired_text(true).to_string())
                    })
                } else {
                    let backend = self.backend.clone();
                    crate::run_blocking(move || {
                        let mut kv = JsonFileKvStore {
                            path: backend.eat_dir.join("eat-kv.json"),
                        };
                        match backend.execute(&params, &mut kv, None, None, None, true) {
                            EatOutcome::Edit(text) => PluginOutcome::Edit(text),
                            // Control actions never produce stickers.
                            EatOutcome::Sticker { progress_message, .. } => {
                                PluginOutcome::Edit(progress_message)
                            }
                        }
                    })
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn eatx_plan_targets() {
        assert_eq!(plan(&params(&["a", "b", "c"]), false), EatPlan::TooManyParams);
        assert_eq!(
            plan(&params(&["@user"]), false),
            EatPlan::Proceed { target: EatTarget::Lookup("@user".into()) }
        );
        assert_eq!(
            plan(&params(&["12345"]), false),
            EatPlan::Proceed { target: EatTarget::Lookup("12345".into()) }
        );
        for tok in [".3", "/delete", "-2", "!"] {
            assert_eq!(
                plan(&params(&[tok]), false),
                EatPlan::Proceed { target: EatTarget::Known },
                "{tok}"
            );
        }
        // Reply or 0/2 params: known target, second param ignored.
        assert_eq!(plan(&params(&["@user"]), true), EatPlan::Proceed { target: EatTarget::Known });
        assert_eq!(plan(&params(&[]), false), EatPlan::Proceed { target: EatTarget::Known });
        assert_eq!(plan(&params(&["@user", "3"]), false), EatPlan::Proceed { target: EatTarget::Known });
    }

    #[test]
    fn eatx_actions() {
        assert_eq!(
            action(&params(&[".3"])),
            EatAction::Generate { rotate180: true, explicit: Some(TemplateId::Number(3)) }
        );
        assert_eq!(
            action(&params(&["."])),
            EatAction::Generate { rotate180: true, explicit: None }
        );
        assert_eq!(
            action(&params(&[".tui"])),
            EatAction::Generate { rotate180: true, explicit: Some(TemplateId::Name("tui".into())) }
        );
        assert_eq!(action(&params(&["-2"])), EatAction::SetDefault(TemplateId::Number(2)));
        assert_eq!(action(&params(&["-tui"])), EatAction::SetDefault(TemplateId::Name("tui".into())));
        assert_eq!(action(&params(&["-"])), EatAction::ClearDefault);
        assert_eq!(action(&params(&["-0"])), EatAction::ClearDefault);
        assert_eq!(action(&params(&["/"])), EatAction::UpdateRemote);
        assert_eq!(action(&params(&["/delete"])), EatAction::DeleteRemote);
        assert_eq!(
            action(&params(&["/https://example.com/c.json"])),
            EatAction::SubscribeRemote("https://example.com/c.json".into())
        );
        assert_eq!(
            action(&params(&["/1,3"])),
            EatAction::UpdateTemplates(vec!["1".into(), "3".into()])
        );
        assert_eq!(
            action(&params(&["/tui，jm"])),
            EatAction::UpdateTemplates(vec!["tui".into(), "jm".into()])
        );
        assert_eq!(action(&params(&["!"])), EatAction::ListTemplates);
        assert_eq!(action(&params(&["！"])), EatAction::ListTemplates);
        assert_eq!(
            action(&params(&["3"])),
            EatAction::Generate { rotate180: false, explicit: None }
        );
    }

    #[test]
    fn eatx_select_template_precedence() {
        // Explicit name/number wins.
        assert_eq!(
            select_template(Some(&TemplateId::Name("tui".into())), true, Some(".tui"), Some("2"), 5),
            (TemplateId::Name("tui".into()), true)
        );
        assert_eq!(
            select_template(Some(&TemplateId::Number(3)), true, Some(".3"), None, 5),
            (TemplateId::Number(3), true)
        );
        // Explicit 0 falls through to default (rotating).
        assert_eq!(
            select_template(Some(&TemplateId::Number(0)), true, Some(".0"), Some("2"), 5),
            (TemplateId::Number(2), true)
        );
        // Bare param0 is the template.
        assert_eq!(
            select_template(None, false, Some("4"), Some("2"), 5),
            (TemplateId::Number(4), false)
        );
        assert_eq!(
            select_template(None, false, Some("tui"), None, 5),
            (TemplateId::Name("tui".into()), false)
        );
        // Rotating with no explicit: default config, dot = rotate.
        assert_eq!(
            select_template(None, true, Some("."), Some(".3"), 5),
            (TemplateId::Number(3), true)
        );
        assert_eq!(
            select_template(None, true, Some("."), Some("tui"), 5),
            (TemplateId::Name("tui".into()), true)
        );
        // Nothing: random roll.
        assert_eq!(
            select_template(None, false, None, None, 5),
            (TemplateId::Number(5), false)
        );
        assert_eq!(
            select_template(None, true, Some("."), Some(""), 6),
            (TemplateId::Number(6), true)
        );
    }

    #[test]
    fn eatx_messages_exact() {
        let notifies = builtin_notifies();
        assert_eq!(
            generating_message(&notifies, &TemplateId::Number(6), false),
            "正在生成 踢人 图片中 . . ."
        );
        assert_eq!(
            generating_message(&notifies, &TemplateId::Number(1), false),
            "正在生成 吃头像 图片中 . . ."
        );
        assert_eq!(set_default_message(&TemplateId::Number(2), false), "已经设置默认配置为：2");
        assert_eq!(template_load_error("3", false), "图片模版加载出错，请检查并更新配置：3");
        assert_eq!(
            template_load_error("maskjm1.png", false),
            "图片模版加载出错，请检查并更新配置：maskjm1.png"
        );
        assert_eq!(download_file_error("https://x/y.png", false), "下载文件异常，url：https://x/y.png");
        assert_eq!(send_sticker_error("boom", false), "发送贴纸失败: boom");
        assert_eq!(update_templates_message(&[], &[], false), "更新模版完成");
        assert_eq!(
            update_templates_message(&["1".into(), "tui".into()], &["3".into()], false),
            "更新模版完成\n成功模版如下：1，tui\n失败模版如下：3"
        );
    }

    #[test]
    fn eatx_template_list_hides_chained() {
        let mut positions = builtin_positions();
        assert_eq!(
            template_list(&positions, false),
            "目前已有的模版列表如下：\n1，2，3，4，5，6"
        );
        positions.insert(
            "jm".into(),
            Position { x: 267, y: 89, next: Some("jm1".into()) },
        );
        positions.insert("jm1".into(), Position::new(51, 87));
        let list = template_list(&positions, false);
        assert!(list.contains("jm"), "{list}");
        assert!(!list.contains("jm1"), "{list}");
    }

    #[test]
    fn eatx_merge_and_url_ids() {
        let base = builtin_positions();
        let over: BTreeMap<String, Position> =
            [("1".to_string(), Position::new(0, 0))].into_iter().collect();
        let merged = merge_dict(&base, &over);
        assert_eq!(merged["1"], Position::new(0, 0));
        assert_eq!(merged["2"], Position::new(85, 368));

        assert_eq!(template_id_from_url("https://repo.lvlv.lv/eat/eat3.png"), "3");
        assert_eq!(template_id_from_url("https://x/masktui.png"), "tui");
        assert!(url_matches_ids("https://x/eat3.png", &params(&["3", "tui"])));
        assert!(!url_matches_ids("https://x/eat30.png", &params(&["3"])));
        assert_eq!(builtin_template_urls().len(), 12);
        assert_eq!(builtin_template_urls()[0], "https://repo.lvlv.lv/eat/eat1.png");
    }

    #[test]
    fn eatx_geometry() {
        // Mask smaller in both dims: scale by height ratio, crop.
        assert_eq!(photo_fit((100, 50), (400, 200)), (Some((100, 50)), (100, 50)));
        assert_eq!(photo_fit((100, 100), (300, 200)), (Some((150, 100)), (100, 100)));
        // Not smaller in both: crop only.
        assert_eq!(photo_fit((100, 50), (80, 200)), (None, (100, 50)));
        assert_eq!(photo_fit((100, 50), (400, 40)), (None, (100, 50)));

        assert_eq!(output_size((512, 300)), None);
        assert_eq!(output_size((256, 128)), Some((512, 256)));
        assert_eq!(output_size((1000, 500)), Some((512, 256)));
        assert_eq!(output_size((300, 512)), None);
    }

    #[test]
    fn eatx_layer_decision() {
        let mut positions = builtin_positions();
        positions.insert(
            "jm".into(),
            Position { x: 267, y: 89, next: Some("jm1".into()) },
        );
        let swap: BTreeMap<String, bool> =
            [("jm".to_string(), true)].into_iter().collect();
        let d = layer_decision(&positions, &swap, &TemplateId::Name("jm".into()), 0).unwrap();
        assert!(d.swap);
        assert_eq!(d.chain.as_deref(), Some("jm1"));
        // Chain only at layer 0.
        let d1 = layer_decision(&positions, &swap, &TemplateId::Name("jm".into()), 1).unwrap();
        assert_eq!(d1.chain, None);
        assert!(layer_decision(&positions, &swap, &TemplateId::Number(99), 0).is_none());
    }

    /// Recording backend: verifies eat_it op order/geometry.
    #[derive(Debug, Clone, PartialEq)]
    struct FakeImg {
        size: (u32, u32),
        log: Vec<String>,
    }
    struct Fake;
    impl EatImageBackend for Fake {
        type Image = FakeImg;
        fn size(&self, img: &FakeImg) -> (u32, u32) {
            img.size
        }
        fn new_rgba(&self, size: (u32, u32)) -> FakeImg {
            FakeImg { size, log: vec![format!("new{size:?}")] }
        }
        fn resize(&self, mut img: FakeImg, size: (u32, u32)) -> FakeImg {
            img.log.push(format!("resize{size:?}"));
            img.size = size;
            img
        }
        fn crop(&self, mut img: FakeImg, size: (u32, u32)) -> FakeImg {
            img.log.push(format!("crop{size:?}"));
            img.size = size;
            img
        }
        fn paste_masked(&self, dst: &mut FakeImg, src: &FakeImg, at: (i64, i64), _m: &FakeImg) {
            dst.log.push(format!("paste{:?}@{at:?}", src.size));
            dst.log.extend(src.log.iter().cloned());
        }
        fn rotate180(&self, mut img: FakeImg) -> FakeImg {
            img.log.push("rotate180".into());
            img
        }
    }

    #[test]
    fn eatx_eat_it_composites_and_scales() {
        let positions = builtin_positions();
        let decision =
            layer_decision(&positions, &BTreeMap::new(), &TemplateId::Number(1), 0).unwrap();
        let base = FakeImg { size: (512, 512), log: vec!["base".into()] };
        let mask = FakeImg { size: (100, 100), log: vec![] };
        let photo = FakeImg { size: (400, 400), log: vec!["photo".into()] };
        let out = eat_it(&Fake, base, &mask, photo, &decision);
        assert_eq!(out.size, (512, 512));
        assert!(out.log.iter().any(|l| l == "paste(100, 100)@(297, 288)"), "{:?}", out.log);
        assert!(out.log.iter().any(|l| l == "resize(100, 100)"), "{:?}", out.log);
    }

    // --- Backend tests ----------------------------------------------

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "musemaid-eatx-test-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    const REMOTE_CONFIG: &str = r#"{
        "positions": {"tui": [5, 125], "jm": [267, 89, "jm1"], "jm1": [51, 87], "1": [10, 20]},
        "notifies": {"tui": "tuì～"},
        "extensionConfig": {"tui": {"isSwap": true}},
        "needDownloadFileList": [
            "https://repo.lvlv.lv/eat/eatqv.png",
            "https://repo.lvlv.lv/eat/maskqv.png"
        ]
    }"#;

    /// Fake curl: config URLs copy the fixture, mask3 fails,
    /// everything else writes dummy bytes to the -o target.
    fn fake_curl(dir: &PathBuf) -> PathBuf {
        std::fs::write(dir.join("remote-config.json"), REMOTE_CONFIG).unwrap();
        let path = dir.join("fake-curl.sh");
        std::fs::write(
            &path,
            format!(
                "#!/bin/sh\n\
                 out=\"\"; url=\"\"\n\
                 while [ $# -gt 0 ]; do\n\
                 case \"$1\" in\n\
                 -o) out=\"$2\"; shift 2 ;;\n\
                 http*) url=\"$1\"; shift ;;\n\
                 *) shift ;;\n\
                 esac\n\
                 done\n\
                 case \"$url\" in\n\
                 *mask3*) exit 1 ;;\n\
                 *config*) cp \"{}/remote-config.json\" \"$out\" ;;\n\
                 *) printf 'PNGDATA' > \"$out\" ;;\n\
                 esac\n",
                dir.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }
        path
    }

    fn fake_backend(dir: &PathBuf) -> EatBackend {
        // Pre-create builtin templates so ensure_* is a no-op.
        for n in 1..=MAX_NUMBER {
            std::fs::write(dir.join(format!("eat{n}.png")), b"PNGDATA").unwrap();
            std::fs::write(dir.join(format!("mask{n}.png")), b"PNGDATA").unwrap();
        }
        EatBackend {
            eat_dir: dir.clone(),
            curl_bin: fake_curl(dir),
            proxy: None,
            ca_file: None,
            forced_random: Some(1),
            ..EatBackend::default()
        }
    }

    #[test]
    fn eatx_config_parse_merge_order() {
        let config = EatConfig::from_remote_json(REMOTE_CONFIG).unwrap();
        // Builtin "1" overridden in place; remote keys appended.
        let keys: Vec<&str> = config.positions.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, vec!["1", "2", "3", "4", "5", "6", "tui", "jm", "jm1"]);
        assert_eq!(config.positions[0].1, Position::new(10, 20));
        assert_eq!(
            config.positions.iter().find(|(k, _)| k == "jm").unwrap().1.next.as_deref(),
            Some("jm1")
        );
        assert_eq!(config.notifies.get("tui").map(String::as_str), Some("tuì～"));
        assert_eq!(config.notifies.get("6").map(String::as_str), Some("踢人"));
        assert_eq!(config.extension_swap.get("tui"), Some(&true));
        assert_eq!(config.need_download.len(), 2);
        // Chained jm1 hidden from listing.
        let list = config.template_list(false);
        assert!(list.contains("jm"), "{list}");
        assert!(!list.contains("jm1"), "{list}");
        // Missing required keys fail like Python KeyError.
        assert!(EatConfig::from_remote_json("{}").is_err());
        assert!(EatConfig::from_remote_json("not json").is_err());
        assert!(EatConfig::from_remote_json(
            "{\"positions\": {}, \"notifies\": {}}"
        )
        .is_err());
    }

    #[test]
    fn eatx_kv_json_file_store() {
        let dir = test_dir("kv");
        let mut kv = JsonFileKvStore {
            path: dir.join("eat-kv.json"),
        };
        assert_eq!(kv.get(DEFAULT_CONFIG_KEY), None);
        kv.set(DEFAULT_CONFIG_KEY, "tui");
        kv.set(CONFIG_FILE_REMOTE_URL_KEY, "https://example.com/c.json");
        assert_eq!(kv.get(DEFAULT_CONFIG_KEY).as_deref(), Some("tui"));
        kv.delete(DEFAULT_CONFIG_KEY);
        assert_eq!(kv.get(DEFAULT_CONFIG_KEY), None);
        assert_eq!(
            kv.get(CONFIG_FILE_REMOTE_URL_KEY).as_deref(),
            Some("https://example.com/c.json")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn eatx_kv_concurrent_sets_do_not_lose_keys() {
        let dir = test_dir("kv-concurrent");
        let path = dir.join("eat-kv.json");
        // Each command builds its own store on its own thread;
        // concurrent read-modify-write must not lose keys.
        let handles: Vec<_> = (0..16)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let mut kv = JsonFileKvStore { path };
                    kv.set(&format!("key{i}"), &format!("value{i}"));
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        let kv = JsonFileKvStore { path };
        for i in 0..16 {
            assert_eq!(
                kv.get(&format!("key{i}")).as_deref(),
                Some(format!("value{i}").as_str()),
                "key{i} lost"
            );
        }
        // No temp litter from the atomic writes.
        assert!(std::fs::read_dir(&dir).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp")
        }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn eatx_download_is_atomic_and_preserves_on_failure() {
        let dir = test_dir("download-atomic");
        let backend = fake_backend(&dir);
        let target = dir.join("mask3.png");
        std::fs::write(&target, b"OLD").unwrap();
        // Fake curl fails for mask3 without writing its -o file:
        // the previously good file must survive untouched.
        assert!(backend
            .download_url_to("https://repo.lvlv.lv/eat/mask3.png", &target)
            .is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"OLD");
        // A successful download replaces it wholesale.
        backend
            .download_url_to("https://repo.lvlv.lv/eat/eatqv.png", &target)
            .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"PNGDATA");
        // No temp litter either way.
        assert!(std::fs::read_dir(&dir).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp")
        }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn eatx_execute_control_actions() {
        let dir = test_dir("execute");
        let backend = fake_backend(&dir);
        let mut kv = MemoryKvStore::default();

        // Set/clear default.
        assert_eq!(
            backend.execute(&params(&["-2"]), &mut kv, None, None, None, false),
            EatOutcome::Edit("已经设置默认配置为：2".into())
        );
        assert_eq!(kv.get(DEFAULT_CONFIG_KEY).as_deref(), Some("2"));
        assert_eq!(
            backend.execute(&params(&["-"]), &mut kv, None, None, None, false),
            EatOutcome::Edit(MSG_CLEARED_DEFAULT.into())
        );
        assert_eq!(kv.get(DEFAULT_CONFIG_KEY), None);

        // Fresh install: listing auto-fetches the default
        // subscription config, remote templates included.
        match backend.execute(&params(&["!"]), &mut kv, None, None, None, false) {
            EatOutcome::Edit(text) => {
                assert!(text.contains("tui"), "{text}");
                assert!(!text.contains("jm1"), "{text}");
            }
            other => panic!("expected Edit, got {other:?}"),
        }
        assert_eq!(
            kv.get(CONFIG_FILE_REMOTE_URL_KEY).as_deref(),
            Some(DEFAULT_REMOTE_CONFIG_URL)
        );

        // Update works against the default subscription.
        assert_eq!(
            backend.execute(&params(&["/"]), &mut kv, None, None, None, false),
            EatOutcome::Edit(MSG_UPDATE_REMOTE_OK.into())
        );

        // Subscribe: downloads config + needDownload templates.
        assert_eq!(
            backend.execute(
                &params(&["/https://example.com/config.json"]),
                &mut kv,
                None,
                None,
                None,
                false
            ),
            EatOutcome::Edit(MSG_DOWNLOAD_LOAD_OK.into())
        );
        assert_eq!(
            kv.get(CONFIG_FILE_REMOTE_URL_KEY).as_deref(),
            Some("https://example.com/config.json")
        );
        assert!(dir.join("config.json").exists());
        assert!(dir.join("eatqv.png").exists());
        assert!(dir.join("maskqv.png").exists());

        // List now includes remote templates, chained hidden.
        match backend.execute(&params(&["!"]), &mut kv, None, None, None, false) {
            EatOutcome::Edit(text) => {
                assert!(text.contains("tui"), "{text}");
                assert!(!text.contains("jm1"), "{text}");
            }
            other => panic!("expected Edit, got {other:?}"),
        }

        // Re-download named template.
        assert_eq!(
            backend.execute(&params(&["/qv"]), &mut kv, None, None, None, false),
            EatOutcome::Edit("更新模版完成\n成功模版如下：qv".into())
        );

        // Delete subscription.
        assert_eq!(
            backend.execute(&params(&["/delete"]), &mut kv, None, None, None, false),
            EatOutcome::Edit(MSG_CLEARED_REMOTE_URL.into())
        );
        // Tombstone: opted out, default is not re-fetched.
        assert_eq!(kv.get(CONFIG_FILE_REMOTE_URL_KEY).as_deref(), Some(""));
        assert!(!dir.join("config.json").exists());
        assert_eq!(
            backend.execute(&params(&["/qv"]), &mut kv, None, None, None, false),
            EatOutcome::Edit(MSG_NO_REMOTE_SUB.into())
        );

        // Generate without a photo file: invisible-avatar error.
        assert_eq!(
            backend.execute(&params(&["1"]), &mut kv, None, None, None, false),
            EatOutcome::Edit(ERR_PHOTO_INVISIBLE.into())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn eatx_download_by_ids_partial_failure() {
        let dir = test_dir("byids");
        let backend = fake_backend(&dir);
        std::fs::write(
            dir.join("config.json"),
            "{\"needDownloadFileList\": [\
             \"https://repo.lvlv.lv/eat/eat3.png\", \
             \"https://repo.lvlv.lv/eat/mask3.png\", \
             \"https://repo.lvlv.lv/eat/eatqv.png\"]}",
        )
        .unwrap();
        // mask3 download fails in the fake curl; id 3 lands in
        // both buckets exactly as Python's sets do.
        let msg = backend
            .download_by_ids(&params(&["3"]), false)
            .unwrap();
        assert_eq!(msg, "更新模版完成\n成功模版如下：3\n失败模版如下：3");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn pil_available() -> bool {
        Command::new("python3")
            .args(["-c", "import PIL"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    #[test]
    fn eatx_composite_pil_and_chain() {
        if !pil_available() {
            return;
        }
        let dir = test_dir("composite");
        // Fixtures: red base, white mask, blue avatar; jm chain.
        let setup = Command::new("python3")
            .args([
                "-c",
                &format!(
                    "from PIL import Image\n\
                     d = {dir:?}\n\
                     Image.new('RGBA', (512, 512), (255, 0, 0, 255)).save(d + '/eat1.png')\n\
                     Image.new('RGBA', (100, 100), (255, 255, 255, 255)).save(d + '/mask1.png')\n\
                     Image.new('RGB', (400, 400), (0, 0, 255)).save(d + '/photo.jpg')\n\
                     Image.new('RGBA', (512, 512), (255, 0, 0, 255)).save(d + '/eatjm.png')\n\
                     Image.new('RGBA', (80, 80), (255, 255, 255, 255)).save(d + '/maskjm.png')\n\
                     Image.new('RGBA', (60, 60), (255, 255, 255, 255)).save(d + '/maskjm1.png')\n\
                     Image.new('RGB', (300, 300), (0, 255, 0)).save(d + '/sender.jpg')\n",
                    dir = dir.display().to_string()
                ),
            ])
            .output()
            .unwrap();
        assert!(setup.status.success(), "{}", String::from_utf8_lossy(&setup.stderr));

        let backend = EatBackend {
            eat_dir: dir.clone(),
            proxy: None,
            ca_file: None,
            ..EatBackend::default()
        };
        let config = EatConfig::from_remote_json(REMOTE_CONFIG).unwrap();
        let photo = dir.join("photo.jpg");
        // Builtin positions for template 1 (remote config moves it).
        let outcome = backend
            .composite(
                &EatConfig::builtin(),
                &TemplateId::Number(1),
                false,
                &photo,
                None,
                false,
            )
            .unwrap();
        assert_eq!(outcome.chain_error, None);
        let first_path = outcome.path.clone();
        let bytes = std::fs::read(&outcome.path).unwrap();
        assert_eq!(&bytes[..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WEBP");
        // Pixel inside the pasted avatar (297+50, 288+50) is blue,
        // corner stays red; long side 512.
        let check = Command::new("python3")
            .args([
                "-c",
                &format!(
                    "from PIL import Image\n\
                     im = Image.open({path:?}).convert('RGB')\n\
                     print(im.size, im.getpixel((347, 338)), im.getpixel((5, 5)))",
                    path = outcome.path.display().to_string()
                ),
            ])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&check.stdout).to_string();
        assert!(text.contains("(512, 512)"), "{text}");
        assert!(text.contains("(0, 0, 255)") || text.contains("255)"), "{text}");

        // Chained template with sender avatar: no chain error.
        let sender = dir.join("sender.jpg");
        let outcome = backend
            .composite(
                &config,
                &TemplateId::Name("jm".into()),
                false,
                &photo,
                Some(&sender),
                false,
            )
            .unwrap();
        assert_eq!(outcome.chain_error, None);
        // Each composite gets its own output file, so concurrent
        // commands cannot overwrite/send/delete each other's.
        assert_ne!(outcome.path, first_path);
        assert!(first_path.exists());
        // Without sender avatar the chain fails but sticker saves.
        let outcome = backend
            .composite(&config, &TemplateId::Name("jm".into()), true, &photo, None, false)
            .unwrap();
        assert_eq!(
            outcome.chain_error.as_deref(),
            Some("图片模版加载出错，请检查并更新配置：maskjm1.png")
        );
        assert!(outcome.path.exists());
        // Missing template / missing photo map to typed errors.
        assert_eq!(
            backend.composite(&config, &TemplateId::Number(99), false, &photo, None, false),
            Err(EatCompositeError::TemplateLoad("99".into()))
        );
        assert_eq!(
            backend.composite(
                &config,
                &TemplateId::Number(1),
                false,
                &dir.join("nope.jpg"),
                None,
                false
            ),
            Err(EatCompositeError::PhotoLoad)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Parse the real deployed config.json when present
    /// (read-only). Run explicitly:
    /// `cargo test -p musemaid-plugins -- --ignored eatx_real_config`.
    #[test]
    #[ignore]
    fn eatx_real_config_parses() {
        let path = crate::home_join("musemaid/plugins/eat/config.json");
        let Ok(content) = std::fs::read_to_string(&path) else {
            return;
        };
        let config = EatConfig::from_remote_json(&content).unwrap();
        assert!(config.positions.len() > 50, "{}", config.positions.len());
        assert!(config.need_download.len() > 100);
        let jm = config
            .positions
            .iter()
            .find(|(k, _)| k == "jm")
            .expect("jm template");
        assert_eq!(jm.1.next.as_deref(), Some("jm1"));
        assert!(!config.template_list(false).contains("jm1"));
    }

    #[test]
    fn eatx_english_output() {
        let notifies = builtin_notifies();
        assert_eq!(
            generating_message(&notifies, &TemplateId::Number(6), true),
            "Generating kick image . . ."
        );
        assert_eq!(
            generating_message(&notifies, &TemplateId::Number(1), true),
            "Generating eat avatar image . . ."
        );
        // Remote-config notify verbs are user data: pass through.
        let custom: BTreeMap<String, String> =
            [("9".to_string(), "tuì～".to_string())].into_iter().collect();
        assert_eq!(
            generating_message(&custom, &TemplateId::Number(9), true),
            "Generating tuì～ image . . ."
        );
        assert_eq!(
            set_default_message(&TemplateId::Number(2), true),
            "Default config set to: 2"
        );
        assert_eq!(
            template_load_error("3", true),
            "Failed to load image template; please check and update the config: 3"
        );
        assert_eq!(
            download_file_error("https://x/y.png", true),
            "Failed to download file, url: https://x/y.png"
        );
        assert_eq!(send_sticker_error("boom", true), "Failed to send sticker: boom");
        assert_eq!(update_templates_message(&[], &[], true), "Template update complete");
        assert_eq!(
            update_templates_message(&["1".into(), "tui".into()], &["3".into()], true),
            "Template update complete\nSuccessful templates: 1, tui\nFailed templates: 3"
        );
        let mut positions = builtin_positions();
        assert_eq!(
            template_list(&positions, true),
            "Available templates:\n1, 2, 3, 4, 5, 6"
        );
        positions.insert(
            "jm".into(),
            Position { x: 267, y: 89, next: Some("jm1".into()) },
        );
        positions.insert("jm1".into(), Position::new(51, 87));
        let list = template_list(&positions, true);
        assert!(list.contains("jm"), "{list}");
        assert!(!list.contains("jm1"), "{list}");
        // Const selectors.
        assert!(description_text(true).starts_with("Generate an"));
        assert_eq!(description_text(false), DESCRIPTION);
        assert_eq!(parameters_text(true), "[username/uid] [anything]");
        assert_eq!(err_too_many_params_text(true), "Oops ~ invalid parameters.");
        assert_eq!(err_no_photo_text(false), ERR_NO_PHOTO);
        assert!(err_photo_invisible_text(true).contains("not visible to you"));
        assert!(err_load_config_text(true).starts_with("Failed to load"));
        assert!(err_download_config_text(true).starts_with("Failed to download"));
        assert_eq!(msg_updating_remote_text(true), "Updating the remote config file");
        assert_eq!(msg_cleared_remote_url_text(false), MSG_CLEARED_REMOTE_URL);
        assert!(msg_download_load_ok_text(true).contains("successfully"));
        assert!(msg_no_remote_sub_text(true).contains("nothing to update"));
        assert!(msg_update_remote_ok_text(true).contains("successfully"));
        assert!(err_update_remote_text(true).starts_with("Failed to update"));
        assert_eq!(msg_cleared_default_text(true), "Cleared the default config");
        assert!(err_update_templates_text(true).starts_with("Failed to update/download"));
        assert_eq!(default_notify_text(true), "eat avatar");
        assert_eq!(msg_transport_not_wired_text(true), MSG_TRANSPORT_NOT_WIRED);
        // execute() threads en through control actions.
        let dir = test_dir("execute-en");
        let backend = fake_backend(&dir);
        let mut kv = MemoryKvStore::default();
        assert_eq!(
            backend.execute(&params(&["-2"]), &mut kv, None, None, None, true),
            EatOutcome::Edit("Default config set to: 2".into())
        );
        assert_eq!(
            backend.execute(&params(&["!"]), &mut kv, None, None, None, true),
            EatOutcome::Edit("Available templates:\n1, 2, 3, 4, 5, 6, tui, jm".into())
        );
        // Default subscription: named-template update works.
        match backend.execute(&params(&["/qv"]), &mut kv, None, None, None, true) {
            EatOutcome::Edit(text) => assert!(text.contains("qv"), "{text}"),
            other => panic!("expected Edit, got {other:?}"),
        }
        assert_eq!(
            backend.execute(&params(&["1"]), &mut kv, None, None, None, true),
            EatOutcome::Edit(err_photo_invisible_text(true).into())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
