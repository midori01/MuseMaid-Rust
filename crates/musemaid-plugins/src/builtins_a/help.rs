//! `-help [command]`, `-help_raw [command]`, `-lang [language]`,
//! `-alias {list|del|set} <source> <to>`.
//! Port of `musemaid/modules/help.py`.
//!
//! Python builds `static.help_messages` at listener-registration
//! time: command -> {permission, use, priority}. Here that is a
//! plain [`HelpEntry`] slice supplied by the registry owner, and
//! [`build_use_text`] reproduces the registration-time format.
//! One deliberate divergence: Python hardcodes `,` as the prefix in
//! the use-text (`listener.py`) and the help footer (`help.py`)
//! even when the configured prefix is `-`; we use the configured
//! prefix passed in by the caller.
//!
//! `-lang` and `-alias` are `need_admin=True`, `-alias` also
//! `disallow_alias=True`; gating lives in dispatch.

use super::sudo::PermissionEngine;
use super::{Action, Lang};
use musemaid_core::markdown::{escape as md_escape, escape_code as md_escape_code};

pub const HELP_COMMAND: &str = "help";
pub const HELP_RAW_COMMAND: &str = "help_raw";
pub const LANG_COMMAND: &str = "lang";
pub const ALIAS_COMMAND: &str = "alias";
pub const HELP_DESCRIPTION_KEY: &str = "help_des";
pub const LANG_DESCRIPTION_KEY: &str = "lang_des";
pub const ALIAS_DESCRIPTION_KEY: &str = "alias_des";
pub const ALIAS_PARAMETERS: &str = "{list|del|set} <source> <to>";

/// One `help_messages` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelpEntry {
    pub command: String,
    pub description: String,
    pub parameters: String,
    /// e.g. `"modules.help"`, `"plugins.dc"`.
    pub permission: String,
    pub use_text: String,
}

/// Registration-time use-text from `listener.py`:
/// `**{use_method}:** `{prefix}{command} {parameters}`\n
///  **{need_permission}:** `{permission}`\n{description}`
/// (Python writes `,` for `{prefix}` unconditionally — see module
/// docs.)
pub fn build_use_text(
    lang: Lang,
    prefix: &str,
    command: &str,
    parameters: &str,
    permission: &str,
    description: &str,
) -> String {
    format!(
        "**{}:** `{}{} {}`\n**{}:** `{}`\n{}",
        lang.get("use_method"),
        md_escape_code(prefix),
        md_escape_code(command),
        md_escape_code(parameters),
        lang.get("need_permission"),
        md_escape_code(permission),
        md_escape(description)
    )
}

/// Permission gate for help visibility: Python
/// `enforce_permission(from_msg_get_sudo_uid(message), permission)`.
pub trait HelpPermission {
    fn can_view(&self, sudo_uid: i64, permission: &str) -> bool;
}

impl HelpPermission for PermissionEngine {
    fn can_view(&self, sudo_uid: i64, permission: &str) -> bool {
        // Python raises on a malformed permission name; help entries
        // are registration-generated and always well-formed, so a
        // malformed one simply hides the command here.
        self.enforce_permission(sudo_uid, permission)
            .unwrap_or(false)
    }
}

/// Who is asking: `from_self(message)` short-circuits every
/// permission check in Python.
#[derive(Debug, Clone, Copy)]
pub struct HelpContext {
    pub from_self: bool,
    pub sudo_uid: i64,
}

/// Commands `-help` hides from the list (they are documented
/// elsewhere) unless nothing else remains. Verbatim from help.py,
/// order included.
pub const SUPPORT_COMMANDS: &[&str] = &[
    "username", "name", "pfp", "bio", "rmpfp", "profile", "block", "unblock",
    "ghost", "deny", "convert", "caption", "ocr", "highlight", "time",
    "translate", "tts", "google", "animate", "teletype", "widen", "owo",
    "flip", "rng", "aaa", "tuxsay", "coin", "help", "lang", "alias", "id",
    "uslog", "log", "re", "leave", "hitokoto", "apt", "prune", "selfprune",
    "yourprune", "del", "genqr", "parseqr", "sb", "sysinfo", "status",
    "stats", "speedtest", "connection", "pingdc", "ping", "topcloud", "s",
    "sticker", "sh", "restart", "trace", "chat", "update",
];

fn visible<'a>(
    entries: &'a [HelpEntry],
    perms: &dyn HelpPermission,
    ctx: HelpContext,
) -> Vec<&'a HelpEntry> {
    // Complete list (user decision 2026-12-17): Python hid
    // SUPPORT_COMMANDS from ~help, which dropped most working
    // commands. Every registered non-hidden command is listed.
    let mut sorted: Vec<&HelpEntry> = entries.iter().collect();
    sorted.sort_by(|a, b| a.command.cmp(&b.command));
    sorted
        .into_iter()
        .filter(|e| ctx.from_self || perms.can_view(ctx.sudo_uid, &e.permission))
        .collect()
}

fn list_body(
    entries: &[HelpEntry],
    perms: &dyn HelpPermission,
    ctx: HelpContext,
    lang: Lang,
    prefix: &str,
) -> String {
    let visible = visible(entries, perms, ctx);
    let mut result = format!("📖 **MuseMaid-Rust {} ({})**\n", lang.get("help_list"), visible.len());
    // Grouped by permission root: plugins / modules / system.
    let groups: [(&str, &[&str]); 3] = [
        ("🧩 Plugins", &["plugins.", "plugins_root."]),
        ("📦 Modules", &["modules."]),
        ("🛠 System", &["system."]),
    ];
    for (title, roots) in groups {
        let mut lines = Vec::new();
        for e in visible.iter().filter(|e| roots.iter().any(|r| e.permission.starts_with(r))) {
            let desc_full = e.description.lines().next().unwrap_or("").trim();
            // Concise one-liners; -help <command> has the full text.
            let desc: String = if desc_full.chars().count() > 72 {
                format!("{}…", desc_full.chars().take(72).collect::<String>())
            } else {
                desc_full.to_string()
            };
            if desc.is_empty() {
                lines.push(format!("`{}{}`", md_escape_code(prefix), md_escape_code(&e.command)));
            } else {
                lines.push(format!("`{}{}` — {}", md_escape_code(prefix), md_escape_code(&e.command), md_escape(&desc)));
            }
        }
        if !lines.is_empty() {
            result += &format!("\n**{title}**\n{}\n", lines.join("\n"));
        }
    }
    result.trim_end().to_string()
}

fn single(
    entries: &[HelpEntry],
    perms: &dyn HelpPermission,
    ctx: HelpContext,
    lang: Lang,
    arguments: &str,
) -> Option<Vec<Action>> {
    if arguments.is_empty() {
        return None;
    }
    match entries.iter().find(|e| e.command == arguments) {
        Some(entry) => {
            if ctx.from_self || perms.can_view(ctx.sudo_uid, &entry.permission) {
                Some(vec![Action::Edit(entry.use_text.clone())])
            } else {
                Some(vec![Action::Edit(lang.get("help_no_permission").into())])
            }
        }
        None => Some(vec![Action::Edit(lang.get("arg_error").into())]),
    }
}

/// `-help [command]`. `arguments` is the raw remainder after the
/// command name (Python `message.arguments`), matched verbatim
/// against command names.
pub fn handle_help(
    entries: &[HelpEntry],
    perms: &dyn HelpPermission,
    ctx: HelpContext,
    lang: Lang,
    prefix: &str,
    arguments: &str,
) -> Vec<Action> {
    if let Some(actions) = single(entries, perms, ctx, lang, arguments) {
        return actions;
    }
    let body = list_body(entries, perms, ctx, lang, prefix);
    vec![Action::EditMarkdownNoPreview(format!(
        "{body}\n\n**{} \"{}help <{}>\" {}**",
        lang.get("help_send"),
        md_escape(prefix),
        lang.get("command"),
        lang.get("help_see"),
    ))]
}

/// `-help_raw [command]`: same, but the list includes support
/// commands and the footer carries only the source link, glued to
/// the previous line (Python parity).
pub fn handle_help_raw(
    entries: &[HelpEntry],
    perms: &dyn HelpPermission,
    ctx: HelpContext,
    lang: Lang,
    prefix: &str,
    arguments: &str,
) -> Vec<Action> {
    if let Some(actions) = single(entries, perms, ctx, lang, arguments) {
        return actions;
    }
    let body = list_body(entries, perms, ctx, lang, prefix);
    vec![Action::EditMarkdownNoPreview(format!(
        "{body}\n\n**{} \"{}help <{}>\" {}**",
        lang.get("help_send"),
        md_escape(prefix),
        lang.get("command"),
        lang.get("help_see"),
    ))]
}

/// `-lang` storage: `Config.LANGUAGE`, the `languages/built-in`
/// directory listing, and `CONFIG_PATH` read/write.
pub trait LangConfigStore {
    fn current_language(&self) -> String;
    /// Raw directory listing of `languages/built-in` (order as the
    /// OS returns it — Python `os.listdir` order leaks into the
    /// "all languages" message).
    fn language_dir_listing(&self) -> Vec<String>;
    fn read_config(&self) -> String;
    fn write_config(&mut self, text: String);
}

/// Python: `[i[:-4] for i in listdir if "yml" in i]`.
pub fn available_languages(listing: &[String]) -> Vec<String> {
    listing
        .iter()
        .filter(|i| i.contains("yml"))
        .map(|i| {
            let mut chars: Vec<char> = i.chars().collect();
            chars.truncate(chars.len().saturating_sub(4));
            chars.into_iter().collect()
        })
        .collect()
}

/// `-lang [language]`: switch + reload when the argument names an
/// available language, otherwise report current + available. The
/// config rewrite is Python's exact string replacement of
/// `application_language: "{from}"` (a no-op replacement still
/// "succeeds" and reloads — parity).
pub fn handle_lang(
    store: &mut dyn LangConfigStore,
    lang: Lang,
    arguments: &str,
) -> Vec<Action> {
    let to_lang = arguments;
    let from_lang = store.current_language();
    let available = available_languages(&store.language_dir_listing());
    if available.iter().any(|l| l == to_lang) {
        let file = store.read_config().replace(
            &format!("application_language: \"{from_lang}\""),
            &format!("application_language: \"{to_lang}\""),
        );
        store.write_config(file);
        vec![
            Action::Edit(format!(
                "{} {to_lang}, {}",
                lang.get("lang_change_to"),
                lang.get("lang_reboot")
            )),
            Action::ReloadAll,
        ]
    } else {
        vec![Action::Edit(format!(
            "{} {}\n\n{}{}",
            lang.get("lang_current_lang"),
            from_lang,
            lang.get("lang_all_lang"),
            available.join("，")
        ))]
    }
}

/// `Config.alias_dict` + `data/alias.json` persistence
/// (`common/alias.AliasManager`). Order is dict insertion order.
pub trait AliasStore {
    fn aliases(&self) -> Vec<(String, String)>;
    /// `Err` mirrors Python `KeyError` (no such source command).
    fn delete_alias(&mut self, source: &str) -> Result<(), ()>;
    fn add_alias(&mut self, source: &str, to: &str);
}

#[derive(Debug, Default, Clone)]
pub struct InMemoryAliasStore {
    pub map: Vec<(String, String)>,
}

impl AliasStore for InMemoryAliasStore {
    fn aliases(&self) -> Vec<(String, String)> {
        self.map.clone()
    }
    fn delete_alias(&mut self, source: &str) -> Result<(), ()> {
        match self.map.iter().position(|(k, _)| k == source) {
            Some(i) => {
                self.map.remove(i);
                Ok(())
            }
            None => Err(()),
        }
    }
    fn add_alias(&mut self, source: &str, to: &str) {
        match self.map.iter_mut().find(|(k, _)| k == source) {
            Some(slot) => slot.1 = to.to_string(),
            None => self.map.push((source.to_string(), to.to_string())),
        }
    }
}

/// `-alias ...`. Python dispatches purely on `len(message.parameter)`
/// (the first token is never actually checked): 0 = arg_error,
/// 1 = list, 2 = delete `parameter[1]`, 3 = set
/// `parameter[1]` -> `parameter[2]` unless the target is an existing
/// command, >3 = silence. Parity kept, quirks included.
pub fn handle_alias(
    store: &mut dyn AliasStore,
    entries: &[HelpEntry],
    lang: Lang,
    args: &[String],
) -> Vec<Action> {
    match args.len() {
        0 => vec![Action::Edit(lang.get("arg_error").into())],
        1 => {
            let aliases = store.aliases();
            if aliases.is_empty() {
                vec![Action::Edit(lang.get("alias_no").into())]
            } else {
                let text = aliases
                    .iter()
                    .map(|(command, alias)| format!("`{command}` > `{alias}`"))
                    .collect::<Vec<_>>()
                    .join("\n");
                vec![Action::Edit(format!(
                    "{}\n\n{text}",
                    lang.get("alias_list")
                ))]
            }
        }
        2 => match store.delete_alias(&args[1]) {
            Ok(()) => vec![
                Action::Edit(lang.get("alias_success").into()),
                Action::ReloadAll,
            ],
            Err(()) => vec![Action::Edit(lang.get("alias_no_exist").into())],
        },
        3 => {
            if entries.iter().any(|e| e.command == args[2]) {
                return vec![Action::Edit(lang.get("alias_exist").into())];
            }
            store.add_alias(&args[1], &args[2]);
            vec![
                Action::Edit(lang.get("alias_success").into()),
                Action::ReloadAll,
            ]
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builtins_a::sudo::Permission;

    fn entry(command: &str) -> HelpEntry {
        HelpEntry {
            command: command.into(),
            description: format!("{command} description"),
            parameters: String::new(),
            permission: format!("modules.{command}"),
            use_text: format!("use {command}"),
        }
    }
    fn entries() -> Vec<HelpEntry> {
        vec![entry("sudo"), entry("help"), entry("dc"), entry("ghost")]
    }
    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }
    const SELF: HelpContext = HelpContext {
        from_self: true,
        sudo_uid: 1,
    };

    #[test]
    fn help_list_is_complete_with_descriptions() {
        // Complete list: support commands (ghost/help) included,
        // one line per command with description, English.
        let expected = "📖 **MuseMaid-Rust Commands (4)**\n\
            \n**📦 Modules**\n\
            `-dc` — dc description\n\
            `-ghost` — ghost description\n\
            `-help` — help description\n\
            `-sudo` — sudo description\n\n\
            **Issue \"\\-help <command>\" to view help for a specific command.**";
        for out in [
            handle_help(&entries(), &PermissionEngine::default(), SELF, Lang::en(), "-", ""),
            handle_help_raw(&entries(), &PermissionEngine::default(), SELF, Lang::en(), "-", ""),
        ] {
            assert_eq!(
                out,
                vec![Action::EditMarkdownNoPreview(expected.into())]
            );
        }
        // Empty registry: header + footer only.
        let out = handle_help(&[], &PermissionEngine::default(), SELF, Lang::en(), "-", "");
        let Action::EditMarkdownNoPreview(text) = &out[0] else {
            panic!("{out:?}")
        };
        assert!(text.starts_with("📖 **MuseMaid-Rust Commands (0)**\n\n**Issue"), "{text}");
    }

    #[test]
    fn help_single_permission_gate() {
        let mut perms = PermissionEngine::default();
        perms.add_permission_for_user("42", &Permission::new("modules.dc")).unwrap();
        let sudo_ctx = HelpContext {
            from_self: false,
            sudo_uid: 42,
        };
        let lang = Lang::en();
        assert_eq!(
            handle_help(&entries(), &perms, sudo_ctx, lang, "-", "dc"),
            vec![Action::Edit("use dc".into())]
        );
        assert_eq!(
            handle_help(&entries(), &perms, sudo_ctx, lang, "-", "sudo"),
            vec![Action::Edit(
                "Sorry, you don't have permission to view help information for this command.".into()
            )]
        );
        assert_eq!(
            handle_help(&entries(), &perms, sudo_ctx, lang, "-", "nope"),
            vec![Action::Edit("Invalid argument.".into())]
        );
        // Sudo list view only shows permitted commands.
        let out = handle_help(&entries(), &perms, sudo_ctx, lang, "-", "");
        let Action::EditMarkdownNoPreview(text) = &out[0] else {
            panic!("{out:?}")
        };
        assert!(
            text.starts_with("📖 **MuseMaid-Rust Commands (1)**\n\n**📦 Modules**\n`-dc` — dc description\n"),
            "{text}"
        );
    }

    #[test]
    fn use_text_format_uses_dash_prefix() {
        assert_eq!(
            build_use_text(
                Lang::zh_cn(),
                "-",
                "sudo",
                "{on|off}",
                "modules.sudo",
                "允许其他用户来使用你的 MuseMaid-Rust"
            ),
            "**使用方法:** `-sudo {on|off}`\n\
             **所需权限:** `modules.sudo`\n\
             允许其他用户来使用你的 MuseMaid-Rust"
        );
    }

    struct MockLangStore {
        current: String,
        config: String,
        written: Option<String>,
    }
    impl LangConfigStore for MockLangStore {
        fn current_language(&self) -> String {
            self.current.clone()
        }
        fn language_dir_listing(&self) -> Vec<String> {
            args(&["en.yml", "zh-cn.yml", "README.md", "ja.yml"])
        }
        fn read_config(&self) -> String {
            self.config.clone()
        }
        fn write_config(&mut self, text: String) {
            self.written = Some(text);
        }
    }

    #[test]
    fn lang_switch_and_report() {
        let mut store = MockLangStore {
            current: "zh-cn".into(),
            config: "application_language: \"zh-cn\"\nother: 1\n".into(),
            written: None,
        };
        let out = handle_lang(&mut store, Lang::zh_cn(), "en");
        assert_eq!(
            out,
            vec![
                Action::Edit("语言已切换到 en, 正在重新加载。".into()),
                Action::ReloadAll,
            ]
        );
        assert_eq!(
            store.written.as_deref(),
            Some("application_language: \"en\"\nother: 1\n")
        );
        // Unknown / empty argument reports current + available,
        // joined with fullwidth commas, listdir order preserved.
        let out = handle_lang(&mut store, Lang::zh_cn(), "");
        assert_eq!(
            out,
            vec![Action::Edit(
                "当前语言是 zh-cn\n\n所有可用的语言有：en，zh-cn，ja".into()
            )]
        );
    }

    #[test]
    fn alias_list_set_delete_and_quirks() {
        let lang = Lang::zh_cn();
        let mut store = InMemoryAliasStore::default();
        assert_eq!(
            handle_alias(&mut store, &entries(), lang, &args(&[])),
            vec![Action::Edit("您好像输入了一个无效的参数。".into())]
        );
        assert_eq!(
            handle_alias(&mut store, &entries(), lang, &args(&["list"])),
            vec![Action::Edit("您还没有重定向任何原始命令。".into())]
        );
        // Target already a real command -> alias_exist, no change.
        assert_eq!(
            handle_alias(&mut store, &entries(), lang, &args(&["set", "d", "dc"])),
            vec![Action::Edit(
                "出错了呜呜呜 ~ 重定向指向的命令已被占用。".into()
            )]
        );
        assert!(store.map.is_empty());
        assert_eq!(
            handle_alias(&mut store, &entries(), lang, &args(&["set", "d", "mydc"])),
            vec![
                Action::Edit(
                    "编辑重定向命令成功，MuseMaid-Rust 正在重新加载。".into()
                ),
                Action::ReloadAll,
            ]
        );
        assert_eq!(
            handle_alias(&mut store, &entries(), lang, &args(&["list"])),
            vec![Action::Edit(
                "以下是重定向命令列表：\n\n`d` > `mydc`".into()
            )]
        );
        assert_eq!(
            handle_alias(&mut store, &entries(), lang, &args(&["del", "nope"])),
            vec![Action::Edit(
                "出错了呜呜呜 ~ 原始命令没有被重定向。".into()
            )]
        );
        assert_eq!(
            handle_alias(&mut store, &entries(), lang, &args(&["del", "d"])),
            vec![
                Action::Edit(
                    "编辑重定向命令成功，MuseMaid-Rust 正在重新加载。".into()
                ),
                Action::ReloadAll,
            ]
        );
        // >3 tokens: Python does nothing at all.
        assert!(handle_alias(
            &mut store,
            &entries(),
            lang,
            &args(&["set", "a", "b", "c"])
        )
        .is_empty());
    }
}
