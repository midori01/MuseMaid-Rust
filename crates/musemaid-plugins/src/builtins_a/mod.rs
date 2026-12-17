//! Built-in modules group 1: `sudo`, `avoid` (`-ghost`/`-deny`),
//! `clock` (`-time`), `help` (`-help`/`-help_raw`/`-lang`/`-alias`).
//!
//! Port of `musemaid/modules/{sudo,avoid,clock,help}.py`. Pure logic
//! plus local traits for every Telegram/storage side effect, so the
//! whole group is unit-testable without a login. The transport layer
//! (`musemaid-telegram`, later phase) executes the returned [`Action`]s.
//!
//! Command prefix is `-` (the running instance's configured prefix);
//! it is a parameter everywhere user-visible text embeds it. Note the
//! Python source hardcodes `,` in help strings (`listener.py` use-text
//! and `help.py` footer) regardless of the configured prefix — we
//! deliberately use the configured prefix instead (see help.rs).
//!
//! Python `message.parameter` semantics replicated here: for a
//! sub-command, `parameter[0]` is the sub-command name and the rest
//! are the arguments split on single spaces; for a top-level command
//! `parameter` is just the split arguments. Callers pass `args`
//! (arguments after the command name, already split); each module
//! reconstructs the Python indexing where it matters.

pub mod avoid;
pub mod clock;
pub mod help;
pub mod sudo;

/// Side effects a handler asks the transport layer to perform, in
/// order. Mirrors the Python calls: `message.edit`, `edit_delete`
/// (edit, wait 5s, delete; for sudo senders it replies instead —
/// that distinction stays in the transport), `message.safe_delete`,
/// `log(...)` to the log chat, `client.read_chat_history`,
/// `reload_all()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Edit(String),
    /// Python `edit_delete(message, text)` with default 5s delay.
    EditDelete(String),
    /// Edit with `ParseMode.MARKDOWN` + link preview disabled
    /// (help list output).
    EditMarkdownNoPreview(String),
    SafeDelete,
    Log(String),
    ReadChatHistory(i64),
    ReloadAll,
}

/// Python `lang(key)`: look up in the active language dict, fall back
/// to the default dict, then to the key itself
/// (`utils/_config_utils.py`). Tables below carry every key these
/// four modules use, for `zh-cn` (default) and `en`, copied verbatim
/// from `languages/built-in/{zh-cn,en}.yml`. `zh-tw`/`ja` are not
/// embedded — the transport can supply its own table via
/// [`Lang::from_table`]; unknown keys fall back to zh-cn then key.
#[derive(Debug, Clone, Copy)]
pub struct Lang {
    table: &'static [(&'static str, &'static str)],
}

impl Default for Lang {
    fn default() -> Self {
        Self::zh_cn()
    }
}

impl Lang {
    pub fn zh_cn() -> Self {
        Lang { table: ZH_CN }
    }
    pub fn en() -> Self {
        Lang { table: EN }
    }
    pub fn from_table(table: &'static [(&'static str, &'static str)]) -> Self {
        Lang { table }
    }
    pub fn get(&self, key: &'static str) -> &'static str {
        lookup(self.table, key)
            .or_else(|| lookup(ZH_CN, key))
            .unwrap_or(key)
    }
}

fn lookup(table: &[(&'static str, &'static str)], key: &str) -> Option<&'static str> {
    table.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

pub static ZH_CN: &[(&str, &str)] = &[
    ("arg_error", "您好像输入了一个无效的参数。"),
    ("error_prefix", "出错了呜呜呜 ~"),
    ("sudo_des", "允许其他用户来使用你的 MuseMaid-Rust"),
    ("sudo_has_enabled", "Sudo 模式没有关闭"),
    ("sudo_enable", "Sudo 模式开启成功"),
    ("sudo_no_sudo", "请注意：你还没有添加 Sudo 管理员"),
    ("sudo_disable", "Sudo 模式关闭成功"),
    ("sudo_has_disabled", "Sudo 模式没有开启"),
    ("sudo_add", "成功添加此用户到 Sudo 管理员列表"),
    ("sudo_add_chat", "成功添加此会话到 Sudo 管理员列表"),
    ("sudo_no", "此用户不存在于 Sudo 管理员列表"),
    ("sudo_remove", "成功将此用户移出 Sudo 管理员列表"),
    ("sudo_remove_chat", "成功将此会话移出 Sudo 管理员列表"),
    ("sudo_no_one", "你还没有添加任何用户到 Sudo 管理员列表"),
    ("sudo_group_list", "权限组有以下权限："),
    ("sudo_group_add_user", "添加此用户到此权限组成功"),
    ("sudo_group_del_user", "从此权限组删除此用户成功"),
    ("sudo_group_add_per", "从此权限组中添加此权限成功"),
    ("sudo_group_del_per", "从此权限组中移除此权限成功"),
    ("sudo_group_rename_per", "重命名此权限组成功"),
    ("sudo_user_add_per", "从此用户中添加此权限成功"),
    ("sudo_user_del_per", "从此用户中移除此权限成功"),
    ("sudo_list", "Sudo 管理员列表："),
    ("ghost_des", "开启对话的自动已读，需要 Redis"),
    ("ghost_e_mark", "在？为什么要在收藏夹里面用？"),
    ("ghost_set_f", "已成功将"),
    ("ghost_set_l", "添加到自动已读对话列表中。"),
    ("ghost_cancel", "从自动已读对话列表中移除。"),
    ("ghost_e_noexist", "emm...当前对话不存在于自动已读对话列表中。"),
    ("ghost_e_exist", "emm...当前对话存在于自动已读对话列表中。"),
    ("deny_des", "拒绝聊天功能，需要 redis"),
    ("deny_set", "已被添加到自动拒绝对话列表中。"),
    ("deny_cancel", "已从自动拒绝对话列表中移除。"),
    ("deny_e_noexist", "emm...当前对话不在自动拒绝对话列表中。"),
    ("deny_e_exist", "emm...当前对话在自动拒绝对话列表中。"),
    ("time_des", "显示特定区域的时间，如果参数为空，则默认显示配置值。"),
    ("time_parameters", "<地区>"),
    ("time_time", "时间"),
    ("time_config", "出错了呜呜呜 ~ 配置文件填写错误"),
    ("help_des", "显示命令列表或单个命令的帮助。"),
    ("help_list", "命令列表"),
    ("help_send", "发送"),
    ("help_see", "以查看特定命令的帮助"),
    ("help_no_permission", "很抱歉，您暂时无权查看此命令的帮助信息"),
    ("help_source", "🖥 源代码"),
    ("help_plugin", "🔅 插件列表"),
    ("help_module", "💠 內置模块"),
    ("command", "命令"),
    ("lang_des", "切换语言。"),
    ("lang_change_to", "语言已切换到"),
    ("lang_reboot", "正在重新加载。"),
    ("lang_current_lang", "当前语言是"),
    ("lang_all_lang", "所有可用的语言有："),
    ("alias_des", "重定向原始命令。"),
    ("alias_list", "以下是重定向命令列表："),
    ("alias_no", "您还没有重定向任何原始命令。"),
    ("alias_success", "编辑重定向命令成功，MuseMaid-Rust 正在重新加载。"),
    ("alias_exist", "出错了呜呜呜 ~ 重定向指向的命令已被占用。"),
    ("alias_no_exist", "出错了呜呜呜 ~ 原始命令没有被重定向。"),
    ("use_method", "使用方法"),
    ("need_permission", "所需权限"),
];
pub static EN: &[(&str, &str)] = &[
    ("arg_error", "Invalid argument."),
    ("error_prefix", "Oops ~"),
    ("sudo_des", "Allow other users to use your MuseMaid-Rust."),
    ("sudo_has_enabled", "Sudo Mode is not turned off."),
    ("sudo_enable", "Sudo Mode on successfully."),
    ("sudo_no_sudo", "Please note: You haven't added a Sudo administrator yet."),
    ("sudo_disable", "Sudo Mode off successfully."),
    ("sudo_has_disabled", "Sudo Mode is not on."),
    ("sudo_add", "Successfully added this user to the Sudo Administrators list."),
    ("sudo_add_chat", "Successfully added this chat to Sudo admin list."),
    ("sudo_no", "This user does not exist in the Sudo Administrators list."),
    ("sudo_remove", "Successful removal of this user from the Sudo administrator list."),
    ("sudo_remove_chat", "Successfully removed this chat from Sudo admin list"),
    ("sudo_no_one", "You haven't added any users to the Sudo admin list yet."),
    ("sudo_group_list", "Group have the following permissions:"),
    ("sudo_group_add_user", "Add this user to this permission group successfully."),
    ("sudo_group_del_user", "Successfully removed this user from this permission group."),
    ("sudo_group_add_per", "Successfully added this permission to this permission group."),
    ("sudo_group_del_per", "Successfully removed this permission from this permission group."),
    ("sudo_group_rename_per", "Successfully renamed this permission group."),
    ("sudo_user_add_per", "This permission was added to this user."),
    ("sudo_user_del_per", "Successfully removed this permission from this user."),
    ("sudo_list", "Sudo Administrator List:"),
    ("ghost_des", "Toggles ghosting of chat, requires redis."),
    ("ghost_e_mark", "Unable to set flag on self."),
    ("ghost_set_f", "ChatID"),
    ("ghost_set_l", "added to ghosted chats."),
    ("ghost_cancel", "removed from ghosted chats."),
    ("ghost_e_noexist", "Current chat is not ghosted."),
    ("ghost_e_exist", "Current chat is ghosted."),
    ("deny_des", "Toggles denying of chat, requires redis."),
    ("deny_set", "added to denied chats."),
    ("deny_cancel", "removed from denied chats."),
    ("deny_e_noexist", "Current chat is not denied."),
    ("deny_e_exist", "Current chat is denied."),
    ("time_des", "Display the time in a specific area. If the parameter is empty, the configuration value will be displayed by default."),
    ("time_parameters", "<area>"),
    ("time_time", "time"),
    ("time_config", "Something went wrong oh woo woo ~ Please check your config file."),
    ("help_des", "Shows a list of commands or help string of a single command."),
    ("help_list", "Commands"),
    ("help_send", "Issue"),
    ("help_see", "to view help for a specific command."),
    ("help_no_permission", "Sorry, you don't have permission to view help information for this command."),
    ("help_source", "🖥 Source"),
    ("help_plugin", "🔅 Plugins"),
    ("help_module", "💠 Modules"),
    ("command", "command"),
    ("lang_des", "Switch language."),
    ("lang_change_to", "The language has been switched to"),
    ("lang_reboot", "Reloading."),
    ("lang_current_lang", "The current language is"),
    ("lang_all_lang", "All available languages are"),
    ("alias_des", "Redirect original command."),
    ("alias_list", "The following is a list of redirect commands:"),
    ("alias_no", "You have not redirected any original commands."),
    ("alias_success", "Edit redirection command success，MuseMaid-Rust is reloading."),
    ("alias_exist", "Something went wrong, woooo~ The command that is redirected is already occupied."),
    ("alias_no_exist", "Something went wrong, woooo~ The original command is not redirected."),
    ("use_method", "Usage"),
    ("need_permission", "Required Permission"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lang_lookup_and_fallback() {
        assert_eq!(Lang::zh_cn().get("arg_error"), "您好像输入了一个无效的参数。");
        assert_eq!(Lang::en().get("arg_error"), "Invalid argument.");
        // Unknown key falls back to the key itself, like Python.
        assert_eq!(Lang::en().get("no_such_key"), "no_such_key");
        // Custom table missing a key falls back to zh-cn (Python's
        // default-dict fallback).
        // Every key exists in both tables, so en never falls back
        // to zh-cn, and no en value still contains Chinese.
        for (k, _) in ZH_CN {
            assert!(lookup(EN, k).is_some(), "en missing {k}");
        }
        for (k, v) in EN {
            assert!(lookup(ZH_CN, k).is_some(), "zh-cn missing {k}");
            assert!(
                !v.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
                "en {k} contains Chinese: {v}"
            );
        }
        let custom = Lang::from_table(&[("arg_error", "x")]);
        assert_eq!(custom.get("arg_error"), "x");
        assert_eq!(custom.get("sudo_list"), "Sudo 管理员列表：");
    }
}
