//! Built-in modules, group 3: `backup`, `plugin` (apt), `reload`,
//! `update`, `system`, `mixpanel`, `sentry`.
//!
//! Port of `musemaid/modules/{backup,plugin,reload,update,system,
//! mixpanel,sentry}.py` plus the `musemaid/common/{plugin,reload,
//! update,system}.py` logic they delegate to. Command prefix is `-`
//! (the parser also accepts `,` during the transition; see PLAN.md).
//!
//! What is ported here is everything that does not need Telegram,
//! HTTP, a scheduler, or process control: file collection / tar
//! listing, plugin install/list/remove file ops, registry reload
//! bookkeeping, update command planning, shell/eval output
//! formatting and disposition, and Mixpanel/Sentry payload
//! construction. Handlers validate arguments exactly like Python
//! and then return a "not wired" edit: the capability traits
//! (upload/download, exit/restart, HTTP, admin enforcement) do not
//! exist in musemaid-core yet, and several of these commands are
//! `need_admin=True` in Python — executing them before admin checks
//! exist would be a security hole, so they deliberately do nothing.
//!
//! Web admin feasibility lives in `docs/web-feasibility.md`.

pub mod backup;
pub mod mixpanel;
pub mod plugin;
pub mod reload;
pub mod sentry;
pub mod system;
pub mod update;

use musemaid_core::plugin::{BoxFuture, CommandContext, Plugin, PluginOutcome, Registry};
use std::sync::Arc;

/// `lang("arg_error")` (zh-cn), the reply for every bad-argument path.
pub const ARG_ERROR: &str = "您好像输入了一个无效的参数。";
/// `lang("arg_error")` (en).
pub const ARG_ERROR_EN: &str = "Invalid argument.";

/// Bad-argument reply in the active language. Output-producing
/// functions in this group take `en: bool` (true = en, false =
/// zh-cn, byte-identical to the original zh text); en strings are
/// the official `languages/built-in/en.yml` values where a key
/// exists (MuseMaid-Pyro rebranded to MuseMaid-Rust, as in zh).
pub fn arg_error(en: bool) -> &'static str {
    if en { ARG_ERROR_EN } else { ARG_ERROR }
}

pub(crate) fn not_wired(command: &str) -> PluginOutcome {
    PluginOutcome::Edit(format!(
        "{command}: not wired yet (MuseMaid-Rust builtins_c; logic ported, \
         Telegram/process capability pending)"
    ))
}

/// Static command metadata mirroring the Python `@listener(...)`
/// decorators. `need_admin` has no counterpart in the musemaid-core
/// `Plugin` trait yet; it is recorded here so the wiring phase
/// cannot silently drop the check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandSpec {
    pub name: &'static str,
    /// zh-cn description (`lang("*_des")`).
    pub description: &'static str,
    /// en description.
    pub description_en: &'static str,
    /// zh-cn parameters help.
    pub parameters: &'static str,
    /// en parameters help.
    pub parameters_en: &'static str,
    pub need_admin: bool,
    /// Python module the command came from.
    pub module: &'static str,
}

impl CommandSpec {
    pub fn description_for(&self, en: bool) -> &'static str {
        if en { self.description_en } else { self.description }
    }
    pub fn parameters_for(&self, en: bool) -> &'static str {
        if en { self.parameters_en } else { self.parameters }
    }
}

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "backup",
        description: "备份数据文件到本地以及日志频道，支持数据库的全量备份，安全可靠。",
        description_en: "Backup data files to local and log channel, support database backup, safe and reliable.",
        parameters: "",
        parameters_en: "",
        need_admin: false,
        module: "backup",
    },
    CommandSpec {
        name: "recovery",
        description: "从本地备份或者所回复的备份文件中恢复数据，支持数据库的全量恢复，方便快速。",
        description_en: "Restore data from local backup or replied backup file, and support full database recovery easily and quickly.",
        parameters: "",
        parameters_en: "",
        need_admin: true,
        module: "backup",
    },
    CommandSpec {
        name: "apt",
        description: "用于管理安装到 MuseMaid-Rust 的插件。",
        description_en: "Used to manage plugins installed to MuseMaid-Rust.",
        parameters: "{update|search|show|status|install|remove|enable|disable|upload|export} <插件名称/文件>",
        parameters_en: "{update|search|show|status|install|remove|enable|disable|upload|export} <plugin name/file>",
        need_admin: true,
        module: "plugin",
    },
    CommandSpec {
        name: "apt_source",
        description: "添加/删除/查看 自定义插件源",
        description_en: "Add/Del/View Custom Plugin Sources.",
        parameters: "[add/del] [自定义软件源链接]",
        parameters_en: "[add/del] [custom plugin source links]",
        need_admin: true,
        module: "plugin",
    },
    CommandSpec {
        name: "reload",
        description: "重新加载内置模块和插件。",
        description_en: "Reload the MuseMaid-Rust instance.",
        parameters: "",
        parameters_en: "",
        need_admin: true,
        module: "reload",
    },
    CommandSpec {
        name: "update",
        description: "从远程来源检查更新，并将其安装到 MuseMaid-Rust。",
        description_en: "Check for updates from remote sources and install them to MuseMaid-Rust.",
        parameters: "<true/debug>",
        parameters_en: "<true/debug>",
        need_admin: true,
        module: "update",
    },
    CommandSpec {
        name: "sh",
        description: "在 Telegram 上远程执行 Shell 命令。",
        description_en: "remotely execute Shell commands on Telegram.",
        parameters: "<命令>",
        parameters_en: "<command>",
        need_admin: true,
        module: "system",
    },
    CommandSpec {
        name: "restart",
        description: "使 MuseMaid-Rust 重新启动",
        description_en: "Restart MuseMaid-Rust",
        parameters: "",
        parameters_en: "",
        need_admin: true,
        module: "system",
    },
    CommandSpec {
        name: "eval",
        description: "在 Telegram 上远程执行 Python 命令。",
        description_en: "remotely execute Python commands on Telegram.",
        parameters: "<命令>",
        parameters_en: "<command>",
        need_admin: true,
        module: "system",
    },
    CommandSpec {
        name: "send_log",
        description: "将日志文件发送给指定用户",
        description_en: "Send the log file to the specified user.",
        parameters: "",
        parameters_en: "",
        need_admin: true,
        module: "system",
    },
    // mixpanel / sentry register hooks, not commands.
];

macro_rules! builtin_plugin {
    ($struct_name:ident, $name:literal, $desc:literal, $handler:path) => {
        pub struct $struct_name;
        impl Plugin for $struct_name {
            fn name(&self) -> &'static str {
                $name
            }
            fn description(&self) -> &'static str {
                $desc
            }
            fn handle<'a>(&'a self, ctx: &'a CommandContext) -> BoxFuture<'a, PluginOutcome> {
                // Plugin trait carries no language; zh default.
                // Wiring that knows the language should call the
                // handler directly with `en`.
                let outcome = $handler(ctx, false);
                Box::pin(async move { outcome })
            }
        }
    };
}

builtin_plugin!(
    BackupPlugin,
    "backup",
    "备份数据文件到本地以及日志频道，支持数据库的全量备份，安全可靠。",
    backup::handle_backup
);
builtin_plugin!(
    RecoveryPlugin,
    "recovery",
    "从本地备份或者所回复的备份文件中恢复数据，支持数据库的全量恢复，方便快速。",
    backup::handle_recovery
);
builtin_plugin!(
    AptPlugin,
    "apt",
    "用于管理安装到 MuseMaid-Rust 的插件。",
    plugin::handle_apt
);
builtin_plugin!(
    AptSourcePlugin,
    "apt_source",
    "添加/删除/查看 自定义插件源",
    plugin::handle_apt_source
);
builtin_plugin!(
    ReloadPlugin,
    "reload",
    "重新加载内置模块和插件。",
    reload::handle_reload
);
builtin_plugin!(
    UpdatePlugin,
    "update",
    "从远程来源检查更新，并将其安装到 MuseMaid-Rust。",
    update::handle_update
);
builtin_plugin!(
    ShPlugin,
    "sh",
    "在 Telegram 上远程执行 Shell 命令。",
    system::handle_sh
);
builtin_plugin!(
    RestartPlugin,
    "restart",
    "使 MuseMaid-Rust 重新启动",
    system::handle_restart
);
builtin_plugin!(
    EvalPlugin,
    "eval",
    "在 Telegram 上远程执行 Python 命令。",
    system::handle_eval
);
builtin_plugin!(
    SendLogPlugin,
    "send_log",
    "将日志文件发送给指定用户",
    system::handle_send_log
);

/// Every group-3 command plugin, for the wiring phase to register.
/// Not yet added to `default_registry()` (lib.rs only declares the
/// module) so dispatch behaviour does not change until admin
/// enforcement and capabilities land.
pub fn plugins() -> Vec<Arc<dyn Plugin>> {
    vec![
        Arc::new(BackupPlugin),
        Arc::new(RecoveryPlugin),
        Arc::new(AptPlugin),
        Arc::new(AptSourcePlugin),
        Arc::new(ReloadPlugin),
        Arc::new(UpdatePlugin),
        Arc::new(ShPlugin),
        Arc::new(RestartPlugin),
        Arc::new(EvalPlugin),
        Arc::new(SendLogPlugin),
    ]
}

pub fn register(registry: &mut Registry) {
    for plugin in plugins() {
        registry.register(plugin);
    }
}

/// Minimal ordered JSON value for payload construction.
///
/// Python payloads are `dict`s dumped with
/// `json.dumps(..., separators=(",", ":"))`: insertion order is
/// preserved and there is no whitespace. `serde_json` is only a
/// dev-dependency of this crate, so payload builders use this
/// instead; when the wiring phase promotes `serde_json` to a real
/// dependency these can become `serde_json::Value` mechanically.
pub(crate) mod json {
    #[derive(Debug, Clone, PartialEq)]
    pub enum Json {
        Null,
        Bool(bool),
        Int(i64),
        Float(f64),
        Str(String),
        Arr(Vec<Json>),
        /// Insertion-ordered, like a Python dict.
        Obj(Vec<(String, Json)>),
    }

    impl From<&str> for Json {
        fn from(v: &str) -> Self {
            Json::Str(v.to_string())
        }
    }
    impl From<String> for Json {
        fn from(v: String) -> Self {
            Json::Str(v)
        }
    }
    impl From<bool> for Json {
        fn from(v: bool) -> Self {
            Json::Bool(v)
        }
    }
    impl From<i64> for Json {
        fn from(v: i64) -> Self {
            Json::Int(v)
        }
    }
    impl From<f64> for Json {
        fn from(v: f64) -> Self {
            Json::Float(v)
        }
    }
    impl<T: Into<Json>> From<Option<T>> for Json {
        fn from(v: Option<T>) -> Self {
            v.map(Into::into).unwrap_or(Json::Null)
        }
    }

    pub fn obj(pairs: Vec<(&str, Json)>) -> Json {
        Json::Obj(
            pairs
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
        )
    }

    impl Json {
        /// Set `key`, replacing in place if present (Python dict
        /// assignment keeps the original position), else append.
        pub fn set(&mut self, key: &str, value: Json) {
            if let Json::Obj(pairs) = self {
                if let Some(slot) = pairs.iter_mut().find(|(k, _)| k == key) {
                    slot.1 = value;
                    return;
                }
                pairs.push((key.to_string(), value));
            }
        }

        pub fn get(&self, key: &str) -> Option<&Json> {
            match self {
                Json::Obj(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v),
                _ => None,
            }
        }

        /// `json.dumps(data, separators=(",", ":"))`.
        pub fn to_compact(&self) -> String {
            let mut out = String::new();
            self.write(&mut out);
            out
        }

        fn write(&self, out: &mut String) {
            match self {
                Json::Null => out.push_str("null"),
                Json::Bool(true) => out.push_str("true"),
                Json::Bool(false) => out.push_str("false"),
                Json::Int(v) => out.push_str(&v.to_string()),
                Json::Float(v) => out.push_str(&format_float(*v)),
                Json::Str(v) => write_string(v, out),
                Json::Arr(items) => {
                    out.push('[');
                    for (i, item) in items.iter().enumerate() {
                        if i > 0 {
                            out.push(',');
                        }
                        item.write(out);
                    }
                    out.push(']');
                }
                Json::Obj(pairs) => {
                    out.push('{');
                    for (i, (k, v)) in pairs.iter().enumerate() {
                        if i > 0 {
                            out.push(',');
                        }
                        write_string(k, out);
                        out.push(':');
                        v.write(out);
                    }
                    out.push('}');
                }
            }
        }
    }

    /// Python `json` float repr: shortest round-trip, always with a
    /// decimal point or exponent (`1.0`, not `1`).
    fn format_float(v: f64) -> String {
        if v == v.trunc() && v.is_finite() && v.abs() < 1e16 {
            format!("{v:.1}")
        } else {
            format!("{v}")
        }
    }

    fn write_string(s: &str, out: &mut String) {
        out.push('"');
        for c in s.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                '\u{08}' => out.push_str("\\b"),
                '\u{0c}' => out.push_str("\\f"),
                c if (c as u32) < 0x20 => {
                    out.push_str(&format!("\\u{:04x}", c as u32));
                }
                // Python ensure_ascii=True escapes non-ASCII as
                // \uXXXX; Mixpanel/Sentry accept raw UTF-8 too, and
                // raw text keeps payloads diffable. Deliberate
                // divergence, semantically identical JSON.
                c => out.push(c),
            }
        }
        out.push('"');
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn compact_matches_python_separators() {
            let v = obj(vec![
                ("a", Json::Int(1)),
                ("b", Json::Str("x\"y\n".into())),
                ("c", Json::Float(1.0)),
                ("d", Json::Arr(vec![Json::Bool(true), Json::Null])),
            ]);
            assert_eq!(
                v.to_compact(),
                r#"{"a":1,"b":"x\"y\n","c":1.0,"d":[true,null]}"#
            );
            // And it is valid JSON for a real parser.
            let parsed: serde_json::Value = serde_json::from_str(&v.to_compact()).unwrap();
            assert_eq!(parsed["b"], "x\"y\n");
        }

        #[test]
        fn set_replaces_in_place_like_dict() {
            let mut v = obj(vec![("a", Json::Int(1)), ("b", Json::Int(2))]);
            v.set("a", Json::Int(9));
            v.set("c", Json::Int(3));
            assert_eq!(v.to_compact(), r#"{"a":9,"b":2,"c":3}"#);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use musemaid_core::command::parse_command;

    fn ctx(text: &str) -> CommandContext {
        CommandContext {
            chat_id: 1,
            message_id: 2,
            sender_id: 3,
            reply_to_message_id: None,
            command: parse_command(text, "-").unwrap(),
        }
    }

    #[test]
    fn registry_has_all_group3_commands() {
        let mut r = Registry::new();
        register(&mut r);
        let mut expected: Vec<&str> = COMMANDS.iter().map(|c| c.name).collect();
        expected.sort_unstable();
        assert_eq!(r.command_names(), expected);
        assert_eq!(r.len(), 10);
    }

    #[test]
    fn admin_flags_match_python() {
        // Only -backup is not need_admin in Python.
        for spec in COMMANDS {
            assert_eq!(spec.need_admin, spec.name != "backup", "{}", spec.name);
        }
    }

    #[test]
    fn handlers_validate_like_python() {
        // -apt with no subcommand and -sh with no command are arg_error.
        assert_eq!(
            plugin::handle_apt(&ctx("-apt"), false),
            PluginOutcome::Edit(ARG_ERROR.into())
        );
        assert_eq!(
            system::handle_sh(&ctx("-sh"), false),
            PluginOutcome::Edit(ARG_ERROR.into())
        );
        // en bad-argument replies are English.
        assert_eq!(
            plugin::handle_apt(&ctx("-apt"), true),
            PluginOutcome::Edit(ARG_ERROR_EN.into())
        );
        assert_eq!(
            system::handle_sh(&ctx("-sh"), true),
            PluginOutcome::Edit(ARG_ERROR_EN.into())
        );
        // Command metadata has en text for every command.
        for spec in COMMANDS {
            assert!(!spec.description_for(true).is_empty(), "{}", spec.name);
            assert!(
                !spec.description_for(true).chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
                "{} description_en contains Chinese",
                spec.name
            );
        }
        // Valid forms reach the not-wired stub, never execute.
        match reload::handle_reload(&ctx("-reload"), false) {
            PluginOutcome::Edit(t) => assert!(t.contains("not wired")),
            other => panic!("unexpected {other:?}"),
        }
    }
}
