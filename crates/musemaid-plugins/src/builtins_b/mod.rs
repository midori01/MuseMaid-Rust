//! Built-in modules group 2: `status` (`-sysinfo`/`-status`/`-stats`/
//! `-pingdc`/`-ping`), `prune` (`-prune`/`-selfprune`/`-yourprune`/
//! `-del`), `account` (`-profile`/`-block`/`-unblock`) and `message`
//! (`-id`/`-uslog`/`-log`/`-re`).
//!
//! Port of `musemaid/modules/{status,prune,account,message}.py`.
//! Note: `message.py` in this tree has no pin/unpin commands — it is
//! exactly `id`/`uslog`/`log`/`re`, and that is what is ported.
//!
//! Pure logic plus local traits for every Telegram side effect, so
//! the whole group is unit-testable without a login. Command prefix
//! is `-` (the running instance's configured prefix); none of these
//! modules embed the prefix in user-visible text. Python quirks are
//! preserved and called out where they bite (prune batch flush on
//! `len == 100` exactly, `re` warning-but-continuing past 100,
//! `ping`'s timedelta-microseconds wraparound, …). Deliberate
//! divergences are documented per function.

pub mod account;
pub mod message;
pub mod prune;
pub mod status;

/// Side effects a handler asks the transport layer to perform, in
/// order. Mirrors the Python calls: `message.edit` (optionally HTML),
/// `message.delete` / `message.safe_delete`, `log(...)` to the log
/// chat, `client.send_message` / `delete_messages`, forwarding /
/// copying a message, `client.send_photo`, removing a downloaded
/// temp file, and `asyncio.sleep`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Edit(String),
    /// `message.edit(text, parse_mode=ParseMode.HTML)`.
    EditHtml(String),
    /// `message.delete()` on the command message.
    DeleteCommand,
    /// `message.safe_delete()` on the command message.
    SafeDeleteCommand,
    /// Delete a specific message (prune `del` target); Python
    /// suppresses every exception from this call.
    DeleteMessage { chat_id: i64, message_id: i64 },
    /// `client.delete_messages(chat_id, ids)` — one batch, as built
    /// by the prune collectors (ids may contain duplicates, exactly
    /// as Python builds the list).
    DeleteMessages { chat_id: i64, ids: Vec<i64> },
    /// `log(text)` — send to the configured log chat (no-op there
    /// when logging is disabled; that check stays in transport,
    /// matching `utils.bot_utils.log`).
    Log(String),
    /// `client.send_message(chat_id, text, message_thread_id=…)`.
    SendMessage {
        chat_id: i64,
        text: String,
        message_thread_id: Option<i64>,
    },
    /// Delete a message previously sent by us (prune notification).
    DeleteSentMessage { chat_id: i64, message_id: i64 },
    /// `reply_msg.forward(log_id)`.
    ForwardToLog { message_id: i64 },
    /// `reply.forward(chat_id, message_thread_id=…)`.
    Forward {
        message_id: i64,
        chat_id: i64,
        message_thread_id: Option<i64>,
    },
    /// `reply.copy(chat_id, message_thread_id=…)`.
    Copy {
        message_id: i64,
        chat_id: i64,
        message_thread_id: Option<i64>,
    },
    /// `client.send_photo(chat_id, photo, caption=…, reply_to_message_id=…)`.
    SendPhoto {
        chat_id: i64,
        photo_path: String,
        caption: String,
        reply_to_message_id: Option<i64>,
    },
    /// `os.remove(photo)` after a successful profile photo send.
    RemoveFile(String),
    /// `asyncio.sleep(secs)`.
    SleepSecs(u64),
}

/// Listener metadata for one command, mirroring the Python
/// `@listener(...)` decorator arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandSpec {
    pub name: &'static str,
    /// `lang(...)` key of the description.
    pub description_key: &'static str,
    /// `parameters=` help text (already a lang key where Python
    /// passes `lang(...)`, a literal where it passes a literal).
    pub parameters: Option<&'static str>,
    pub outgoing: bool,
    pub need_admin: bool,
}

/// Python `lang(key)`: active dict, then default (en) dict, then the
/// key itself (`utils/_config_utils.py`). Tables below carry every
/// key these four modules use, for `zh-cn` (the running instance's
/// language) and `en`, copied verbatim from
/// `languages/built-in/{zh-cn,en}.yml`. `zh-tw`/`ja` are not
/// embedded; unknown keys fall back zh-cn → en → key, matching
/// Python when the active language is zh-cn.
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
            .or_else(|| lookup(EN, key))
            .unwrap_or(key)
    }
}

fn lookup(table: &[(&'static str, &'static str)], key: &str) -> Option<&'static str> {
    table.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

/// Python `int(s)` for the shapes these modules accept: optional
/// surrounding whitespace, optional sign, digits with single
/// underscores between them (`int("1_0") == 10`). `None` where
/// Python raises `ValueError`; overflow of `i64` is also `None`
/// (Python bignums would succeed — callers that care, e.g.
/// `profile`, check overflow separately).
pub fn py_int(s: &str) -> Option<i64> {
    let t = s.trim();
    let (sign, digits) = match t.strip_prefix('-') {
        Some(rest) => (-1i64, rest),
        None => (1i64, t.strip_prefix('+').unwrap_or(t)),
    };
    if digits.is_empty()
        || digits.starts_with('_')
        || digits.ends_with('_')
        || digits.contains("__")
        || !digits.chars().all(|c| c.is_ascii_digit() || c == '_')
    {
        return None;
    }
    let cleaned: String = digits.chars().filter(|c| *c != '_').collect();
    cleaned.parse::<i64>().ok().map(|v| sign * v)
}

/// Python `str(float)` / f-string rendering: `50.0`, `33.33`,
/// `0.30000000000000004`. Rust's `{}` is also shortest-round-trip
/// but drops the trailing `.0`.
pub fn py_float(x: f64) -> String {
    if x.is_nan() {
        return "nan".to_string();
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf" } else { "-inf" }.to_string();
    }
    if x == x.trunc() && x.abs() < 1e16 {
        format!("{x:.1}")
    } else {
        format!("{x}")
    }
}

/// Python `round(x, ndigits)` — banker's rounding (ties to even) on
/// the binary double, like CPython.
pub fn py_round(x: f64, ndigits: i32) -> f64 {
    let scale = 10f64.powi(ndigits);
    (x * scale).round_ties_even() / scale
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lang_fallback_chain() {
        assert_eq!(Lang::zh_cn().get("not_reply"), "出错了呜呜呜 ~ 您好像没有回复一条消息。");
        assert_eq!(Lang::en().get("not_reply"), "Something went wrong ~ You don't seem to reply to a message.");
        assert_eq!(Lang::zh_cn().get("no_such_key"), "no_such_key");
        // Every key the four modules use exists in both tables.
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
    }

    #[test]
    fn py_int_shapes() {
        assert_eq!(py_int("42"), Some(42));
        assert_eq!(py_int(" -7 "), Some(-7));
        assert_eq!(py_int("+3"), Some(3));
        assert_eq!(py_int("1_000"), Some(1000));
        assert_eq!(py_int(""), None);
        assert_eq!(py_int("4.0"), None);
        assert_eq!(py_int("_1"), None);
        assert_eq!(py_int("1__0"), None);
        assert_eq!(py_int("99999999999999999999999"), None);
    }

    #[test]
    fn py_float_and_round() {
        assert_eq!(py_float(50.0), "50.0");
        assert_eq!(py_float(0.0), "0.0");
        assert_eq!(py_float(33.33), "33.33");
        assert_eq!(py_round(2.5, 0), 2.0);
        assert_eq!(py_round(3.5, 0), 4.0);
        assert_eq!(py_round(66.666, 2), 66.67);
    }
}

static ZH_CN: &[(&str, &str)] = &[
    ("arg_error", "您好像输入了一个无效的参数。"),
    ("block_des", "拉黑一个用户"),
    ("block_exist", "已存在黑名单中。"),
    ("block_process", "正在拉黑中 . . ."),
    ("block_success", "成功拉黑"),
    ("del_des", "删除当前对话您回复的那条消息。（需要回复一条消息）"),
    ("del_notification", "删除了一条消息。"),
    ("error_prefix", "出错了呜呜呜 ~"),
    ("id_da", "死号"),
    ("id_des", "获取一条消息的各种信息。"),
    ("id_hint", "以下是被回复消息的信息"),
    ("id_is_bot_yes", "是"),
    ("leave_not_group", "出错了呜呜呜 ~ 当前聊天似乎不是群聊。"),
    ("log_des", "静默转发一条消息到日志。"),
    ("not_reply", "出错了呜呜呜 ~ 您好像没有回复一条消息。"),
    ("ping_des", "计算 MuseMaid-Rust 与 Telegram 之间的封包和信息延迟。"),
    ("pingdc_1", "DC1(美国-迈阿密)"),
    ("pingdc_2", "DC2(荷兰-阿姆斯特丹)"),
    ("pingdc_3", "DC3(美国-迈阿密)"),
    ("pingdc_4", "DC4(荷兰-阿姆斯特丹)"),
    ("pingdc_5", "DC5(新加坡)"),
    ("pingdc_des", "测试您的服务器到 Telegram 数据服务器的延迟之间的延迟。"),
    ("profile_des", "生成一位用户简介 ~ 消息有点长"),
    ("profile_e_long", "指定的 UserID 已超出长度限制，您确定输对了？"),
    ("profile_e_no", "指定的用户不存在。"),
    ("profile_e_nof", "无法通过此 UserID 找到对应的用户。"),
    ("profile_e_nou", "指定的道纹不存在。"),
    ("profile_fname", "名字"),
    ("profile_lname", "姓氏"),
    ("profile_name", "用户简介"),
    ("profile_no", "否"),
    ("profile_noset", "喵喵喵 ~ 好像没有设置"),
    ("profile_process", "正在生成用户简介摘要中 . . ."),
    ("profile_restricted", "受限制"),
    ("profile_type", "类型"),
    ("profile_user", "用户"),
    ("profile_username", "道纹"),
    ("profile_verified", "官方认证"),
    ("profile_yes", "是"),
    ("prune_des", "以此命令回复某条消息，将删除最新一条消息至该条消息之间的所有消息。限制：基于消息 ID 的 1000 条消息，大于 1000 条可能会触发删除消息过快限制。（非群组管理员只删除自己的消息）"),
    ("prune_hint1", "批量删除了"),
    ("prune_hint2", "条消息。"),
    ("re_arg_error", "呜呜呜出错了...可能参数包含了数字以外的符号"),
    ("re_des", "在当前会话复读回复的消息。（需要回复一条消息）"),
    ("re_parameters", "<次数>"),
    ("re_too_big", "呜呜呜出错了...这个数字太大惹"),
    ("sp_des", "删除当前对话您发送的特定数量的消息。限制：基于消息 ID 的 1000 条消息，大于 1000 条可能会触发删除消息过快限制。入群消息非管理员无法删除。（倒序）当数字足够大时即可实现删除所有消息。"),
    ("sp_hint", "自行发送的"),
    ("sp_parameters", "<数量>"),
    ("spn_deleted", "删除了"),
    ("stats_bot", "您激活的机器人数为"),
    ("stats_channel", "您拥有的频道数为"),
    ("stats_des", "查看我的对话统计信息。"),
    ("stats_dialogs", "对话总数"),
    ("stats_group", "您拥有的普通群组数为"),
    ("stats_hint", "对话统计"),
    ("stats_loading", "加载中 . . ."),
    ("stats_private", "您拥有的私聊数为"),
    ("stats_supergroup", "您拥有的超级群组数为"),
    ("status_cpu", "CPU 使用率"),
    ("status_des", "输出 MuseMaid-Rust 的运行状态。"),
    ("status_hint", "MuseMaid-Rust 运行状态"),
    ("status_name", "主机名"),
    ("status_offline", "离线"),
    ("status_online", "在线"),
    ("status_pgm", "MuseMaid 版本"),
    ("status_platform", "主机平台"),
    ("status_pyrogram", "MTProto 版本"),
    ("status_python", "运行时"),
    ("status_ram", "内存 使用率"),
    ("status_process_ram", "进程内存"),
    ("status_release", "Kernel 版本"),
    ("status_swap", "SWAP 使用率"),
    ("status_uptime", "运行时间"),
    ("sysinfo_des", "通过 fastfetch（优先）或 neofetch 检索系统信息。"),
    ("sysinfo_loading", "加载系统信息中 . . ."),
    ("sysinfo_not_found", "未找到 fastfetch 或 neofetch, 请安装其中一个。"),
    ("unblock_des", "取消拉黑一个用户"),
    ("unblock_exist", "不存在黑名单中。"),
    ("unblock_process", "正在取消拉黑中 . . ."),
    ("unblock_success", "成功取消拉黑"),
    ("uslog_des", "转发一条消息到日志。"),
    ("uslog_log_disable", "出错了呜呜呜 ~ 日志记录已禁用。"),
    ("uslog_success", "已记录。"),
    ("yp_des", "删除当前对话您回复用户所发送的特定数量的消息。限制：基于消息 ID 的 1000 条消息，大于 1000 条可能会触发删除消息过快限制。（倒序、需要删除消息权限）当数字足够大时即可实现删除所有消息。"),
    ("yp_hint", "回复用户所发送的"),
];

static EN: &[(&str, &str)] = &[
    ("arg_error", "Invalid argument."),
    ("block_des", "Block an user."),
    ("block_exist", "is already a blacklist."),
    ("block_process", "Processing . . ."),
    ("block_success", "Success block"),
    ("del_des", "Delete the message you replied to in the current conversation. (Need to reply to a message)"),
    ("del_notification", "A message was deleted."),
    ("error_prefix", "Oops ~"),
    ("id_da", "dead number"),
    ("id_des", "Get various information about a message."),
    ("id_hint", "The following is the information of the reply message"),
    ("id_is_bot_yes", "Yes"),
    ("leave_not_group", "Something went wrong ohh~ The current chat does not seem to be a group chat."),
    ("log_des", "silently forward a message to the log."),
    ("not_reply", "Something went wrong ~ You don't seem to reply to a message."),
    ("ping_des", "Estimate ping between Telegram and MuseMaid-Rust (Message and Packet)"),
    ("pingdc_1", "🇺🇸DC1(Miami,FL,US)"),
    ("pingdc_2", "🇳🇱DC2(Amsterdam,NL)"),
    ("pingdc_3", "🇺🇸DC3(Miami,FL,US)"),
    ("pingdc_4", "🇳🇱DC4(Amsterdam,NL)"),
    ("pingdc_5", "🇸🇬DC5(Singapore,SG)"),
    ("pingdc_des", "Test your server to the delay of the telegram data servers."),
    ("profile_des", "Shows user profile in a large message."),
    ("profile_e_long", "The UserID specified have exceeded the integer limit."),
    ("profile_e_no", "The specified user does not exist."),
    ("profile_e_nof", "The UserID specified does not correspond to a user."),
    ("profile_e_nou", "The username specified does not exist."),
    ("profile_fname", "First name"),
    ("profile_lname", "Last name"),
    ("profile_name", "Profile"),
    ("profile_no", "No"),
    ("profile_noset", "Not set."),
    ("profile_process", "Generating user profile summary . . ."),
    ("profile_restricted", "Restricted"),
    ("profile_type", "Type"),
    ("profile_user", "User"),
    ("profile_username", "Username"),
    ("profile_verified", "Verified"),
    ("profile_yes", "Yes"),
    ("prune_des", "Replying to a message with this command will delete all messages between the latest message and the message. Limit, 1000 messages based on message ID, more than 1000 messages may trigger the limit of deleting messages too quickly. (Non-group administrators only delete their own messages)"),
    ("prune_hint1", "Deleted in bulk"),
    ("prune_hint2", "messages."),
    ("re_arg_error", "Oh, something went wrong...maybe the parameter contains symbols other than numbers"),
    ("re_des", "Reread the reply message in the current conversation. (Need to reply to a message)"),
    ("re_parameters", "<number of times>"),
    ("re_too_big", "oh oh something went wrong... this number is too big to provoke"),
    ("sp_des", "delete a specific number of messages sent by you in the current conversation. Limit, 1000 messages based on message ID, more than 1000 may trigger the limit of deleting messages too quickly. Non-administrators cannot delete the group message. (Reverse order) When the number is large enough, all messages can be deleted."),
    ("sp_hint", "self-sent"),
    ("sp_parameters", "<quantity>"),
    ("spn_deleted", "deleted"),
    ("stats_bot", "Bot"),
    ("stats_channel", "Channel"),
    ("stats_des", "View conversation statistics."),
    ("stats_dialogs", "Total"),
    ("stats_group", "Group"),
    ("stats_hint", "Conversations Status"),
    ("stats_loading", "Loading..."),
    ("stats_private", "PM"),
    ("stats_supergroup", "SuperGroup"),
    ("status_cpu", "CPU Usage"),
    ("status_des", "Output the running status of MuseMaid-Rust."),
    ("status_hint", "MuseMaid-Rust Running Status"),
    ("status_name", "Hostname"),
    ("status_offline", "offline"),
    ("status_online", "online"),
    ("status_pgm", "MuseMaid"),
    ("status_platform", "Platform"),
    ("status_pyrogram", "MTProto"),
    ("status_python", "Runtime"),
    ("status_ram", "RAM Usage"),
    ("status_process_ram", "Process Memory"),
    ("status_release", "Kernel"),
    ("status_swap", "SWAP Usage"),
    ("status_uptime", "Uptime"),
    ("sysinfo_des", "Retrieve system information through fastfetch (preferred) or neofetch."),
    ("sysinfo_loading", "Loading system information..."),
    ("sysinfo_not_found", "Could not find fastfetch or neofetch, please install one of them."),
    ("unblock_des", "Unblock an user."),
    ("unblock_exist", "isn't in a blacklist."),
    ("unblock_process", "Processing . . ."),
    ("unblock_success", "Success unblock"),
    ("uslog_des", "forward a message to the log."),
    ("uslog_log_disable", "Something went wrong, woooo~ Logging has been disabled."),
    ("uslog_success", "Logged."),
    ("yp_des", "delete the current conversation you reply to a specific number of messages sent by the user. Limit, 1000 messages based on message ID, more than 1000 may trigger the limit of deleting messages too quickly. (Reverse order, need to delete message permission) When the number is large enough, all messages can be deleted."),
    ("yp_hint", "Reply to what the user sent"),
];
