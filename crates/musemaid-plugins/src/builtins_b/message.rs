//! `message.py`: `-id`, `-uslog`, `-log`, `-re`.
//! (No pin/unpin in this tree's `message.py`.)

use super::{py_int, Action, CommandSpec, Lang};
use musemaid_core::markdown::{escape as md_escape, escape_code as md_escape_code};

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec { name: "id", description_key: "id_des", parameters: None, outgoing: true, need_admin: false },
    CommandSpec { name: "uslog", description_key: "uslog_des", parameters: Some("<string>"), outgoing: true, need_admin: false },
    CommandSpec { name: "log", description_key: "log_des", parameters: Some("<string>"), outgoing: true, need_admin: false },
    CommandSpec { name: "re", description_key: "re_des", parameters: Some("re_parameters"), outgoing: true, need_admin: false },
];

// --------------------------------------------------------------------- id

/// pyrogram `ChatType` as `-id` distinguishes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdChatKind {
    Private,
    Group,
    Supergroup,
    Channel,
    Bot,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicInfo {
    pub title: String,
    pub id: i64,
}

/// `message.chat` reduced to what `-id` reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatInfo {
    pub id: i64,
    pub kind: IdChatKind,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    /// Outer `None` = attribute missing (Python `AttributeError`
    /// → `leave_not_group` on the supergroup/channel path);
    /// inner `None` = no username set.
    pub username: Option<Option<String>>,
    pub title: Option<String>,
    pub has_protected_content: bool,
    pub topic: Option<TopicInfo>,
}

/// A user as `-id` renders one (reply author / forward author).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdUser {
    pub id: i64,
    pub is_bot: bool,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub username: Option<String>,
    /// Falsy (`None`/`0`) → line omitted, as in Python.
    pub dc_id: Option<i64>,
}

/// A chat as `-id` renders `sender_chat` / `forward_from_chat`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdChat {
    pub id: i64,
    /// Python concatenates `title` directly; `None` crashes the
    /// handler there. Modelled as an error here (divergence:
    /// error instead of crash, no partial edit either way).
    pub title: Option<String>,
    pub username: Option<String>,
}

/// The replied-to message, reduced to what `-id` reads.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReplyInfo {
    pub id: i64,
    pub photo_file_id: Option<String>,
    pub video_file_id: Option<String>,
    pub document_file_id: Option<String>,
    pub from_user: Option<IdUser>,
    pub sender_chat: Option<IdChat>,
    pub forward_from_chat: Option<IdChat>,
    pub forward_from_user: Option<IdUser>,
    pub forward_sender_name: Option<String>,
    /// Falsy (`None`/`0`) → line omitted.
    pub forward_from_message_id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdError {
    /// Edit `leave_not_group` (username attribute missing on a
    /// supergroup/channel chat).
    LeaveNotGroup,
    /// Python would raise `TypeError` concatenating a `None`
    /// title; no edit happens.
    MissingTitle,
}

fn render_user_block(lang: Lang, header: &str, user: &IdUser) -> String {
    let mut text = format!("\n\n**{header}**\nid: `{}`", user.id);
    if user.is_bot {
        text += &format!("\nis_bot: {}", lang.get("id_is_bot_yes"));
    }
    match &user.first_name {
        Some(name) => text += &format!("\nfirst_name: `{}`", md_escape_code(name)),
        // Python: "`" + None raises TypeError → dead-account line.
        None => text += &format!("\n**{}**", lang.get("id_da")),
    }
    if let Some(name) = &user.last_name {
        text += &format!("\nlast_name: `{}`", md_escape_code(name));
    }
    if let Some(name) = &user.username {
        text += &format!("\nusername: @{}", md_escape(name));
    }
    if let Some(dc) = user.dc_id.filter(|d| *d != 0) {
        text += &format!("\ndc: `{dc}`");
    }
    text
}

/// The `-id` report, byte-for-byte, including the `id_da` line
/// for a private chat without first name (Python hardcodes the
/// zh-cn text there even under en; we use the lang string, which
/// is byte-identical in zh-cn) and `protected: \`True/False\``
/// Python bool spelling.
pub fn format_id(
    lang: Lang,
    message_id: i64,
    chat: &ChatInfo,
    reply: Option<&ReplyInfo>,
) -> Result<String, IdError> {
    let mut text = format!("Message ID: `{message_id}`\n\n**Chat**\nid:`{}`\n", chat.id);
    if chat.kind == IdChatKind::Private {
        match &chat.first_name {
            Some(name) => text += &format!("first_name: `{}`\n", md_escape_code(name)),
            None => text += &format!("**{}**\n", lang.get("id_da")),
        }
        if let Some(name) = &chat.last_name {
            text += &format!("last_name: `{}`\n", md_escape_code(name));
        }
        if let Some(Some(name)) = &chat.username {
            text += &format!("username: @{}\n", md_escape(name));
        }
    }
    if matches!(chat.kind, IdChatKind::Supergroup | IdChatKind::Channel) {
        // f"title: `{title}`" — None renders as "None" here.
        text += &format!(
            "title: `{}`\n",
            md_escape_code(chat.title.as_deref().unwrap_or("None"))
        );
        if let Some(topic) = &chat.topic {
            text += &format!("topic title: `{}`\n", md_escape_code(&topic.title));
            text += &format!("topic ID: `{}`\n", topic.id);
        }
        match &chat.username {
            None => return Err(IdError::LeaveNotGroup),
            Some(Some(name)) => text += &format!("username: @{}\n", md_escape(name)),
            Some(None) => {}
        }
        text += &format!(
            "protected: `{}`\n",
            if chat.has_protected_content { "True" } else { "False" }
        );
    }
    if let Some(reply) = reply {
        text += &format!("\n{}\nMessage ID: `{}`", lang.get("id_hint"), reply.id);
        if let Some(fid) = &reply.photo_file_id {
            text += &format!("\nphoto_id: `{}`", md_escape_code(fid));
        }
        if let Some(fid) = &reply.video_file_id {
            text += &format!("\nvideo_id: `{}`", md_escape_code(fid));
        }
        if let Some(fid) = &reply.document_file_id {
            text += &format!("\ndocument_id: `{}`", md_escape_code(fid));
        }
        if let Some(user) = &reply.from_user {
            text += &render_user_block(lang, "User", user);
        }
        if let Some(sender) = &reply.sender_chat {
            let title = sender.title.as_deref().ok_or(IdError::MissingTitle)?;
            text += &format!("\n\n**Chat**\nid: `{}`\ntitle: `{}`", sender.id, md_escape_code(title));
            if let Some(name) = &sender.username {
                text += &format!("\nusername: @{}", md_escape(name));
            }
        }
        if let Some(fwd) = &reply.forward_from_chat {
            let title = fwd.title.as_deref().ok_or(IdError::MissingTitle)?;
            text += &format!(
                "\n\n**Forward From Channel**\nid: `{}`\ntitle: `{}`",
                fwd.id,
                md_escape_code(title)
            );
            if let Some(name) = &fwd.username {
                text += &format!("\nusername: @{}", md_escape(name));
            }
            if let Some(mid) = reply.forward_from_message_id.filter(|m| *m != 0) {
                text += &format!("\nmessage_id: `{mid}`");
            }
            if let Some(name) = &reply.forward_sender_name {
                text += &format!("\npost_author: `{}`", md_escape_code(name));
            }
        } else if let Some(user) = &reply.forward_from_user {
            text += &render_user_block(lang, "Forward From User", user);
        } else if let Some(name) = &reply.forward_sender_name {
            text += &format!("\n\n**Forward From User**\nsender_name: `{}`", md_escape_code(name));
        }
    }
    Ok(text)
}

/// `-id` as an action: report edit, `leave_not_group` edit, or
/// nothing (Python crash on missing title).
pub fn id_action(
    lang: Lang,
    message_id: i64,
    chat: &ChatInfo,
    reply: Option<&ReplyInfo>,
) -> Option<Action> {
    match format_id(lang, message_id, chat, reply) {
        Ok(text) => Some(Action::Edit(text)),
        Err(IdError::LeaveNotGroup) => {
            Some(Action::Edit(lang.get("leave_not_group").to_string()))
        }
        Err(IdError::MissingTitle) => None,
    }
}

// -------------------------------------------------------------- uslog/log

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogKind {
    /// `-uslog`: confirms with `uslog_success` edit.
    Uslog,
    /// `-log`: silently `safe_delete`s the command.
    Log,
}

/// What `-uslog`/`-log` should do, in Python order: logging
/// disabled → `uslog_log_disable` edit; reply → forward it to the
/// log chat; non-empty arguments → `log(arguments)`; else
/// `arg_error` edit. `arguments` is Python's raw remainder
/// (whitespace-only is truthy).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogPlan {
    Edit(String),
    ForwardReply { reply_id: i64, then: Action },
    LogText { text: String, then: Action },
}

pub fn plan_log(
    lang: Lang,
    kind: LogKind,
    log_enabled: bool,
    reply_id: Option<i64>,
    arguments: &str,
) -> LogPlan {
    if !log_enabled {
        return LogPlan::Edit(lang.get("uslog_log_disable").to_string());
    }
    let then = match kind {
        LogKind::Uslog => Action::Edit(lang.get("uslog_success").to_string()),
        LogKind::Log => Action::SafeDeleteCommand,
    };
    if let Some(reply_id) = reply_id {
        LogPlan::ForwardReply { reply_id, then }
    } else if !arguments.is_empty() {
        LogPlan::LogText { text: arguments.to_string(), then }
    } else {
        LogPlan::Edit(lang.get("arg_error").to_string())
    }
}

/// Flatten a [`LogPlan`] to actions for the transport.
pub fn log_actions(plan: LogPlan) -> Vec<Action> {
    match plan {
        LogPlan::Edit(text) => vec![Action::Edit(text)],
        LogPlan::ForwardReply { reply_id, then } => {
            vec![Action::ForwardToLog { message_id: reply_id }, then]
        }
        LogPlan::LogText { text, then } => vec![Action::Log(text), then],
    }
}

// --------------------------------------------------------------------- re

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReMode {
    /// Chat not protected: `reply.forward(...)` with the
    /// *reply's* thread id.
    Forward,
    /// Protected chat: `reply.copy(...)` with the *command's*
    /// thread id (Python asymmetry, preserved).
    Copy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RePlan {
    pub num: i64,
    pub mode: ReMode,
    /// `re_too_big` edit shown when `num > 100` — Python does
    /// **not** return after it; it still deletes the command and
    /// repeats `num` times. Preserved.
    pub too_big_warning: Option<String>,
}

/// `-re` gate: no reply → `not_reply`; empty arguments → 1;
/// non-integer → `re_arg_error`. `num <= 0` repeats zero times
/// (command still safe-deleted).
pub fn plan_re(
    lang: Lang,
    has_reply: bool,
    arguments: &str,
    chat_has_protected_content: bool,
) -> Result<RePlan, Action> {
    if !has_reply {
        return Err(Action::Edit(lang.get("not_reply").to_string()));
    }
    let num = if arguments.is_empty() {
        1
    } else {
        match py_int(arguments) {
            Some(n) => n,
            None => return Err(Action::Edit(lang.get("re_arg_error").to_string())),
        }
    };
    Ok(RePlan {
        num,
        mode: if chat_has_protected_content {
            ReMode::Copy
        } else {
            ReMode::Forward
        },
        too_big_warning: (num > 100).then(|| lang.get("re_too_big").to_string()),
    })
}

/// Local trait for `-re`'s repeat call. Any error stops the loop
/// (Python catches `Forbidden`, `FloodWait` and everything else).
pub trait ReStore {
    fn repeat(&mut self, mode: ReMode) -> Result<(), String>;
    fn safe_delete_command(&mut self);
}

/// Full `-re` flow; returns actions performed and how many repeats
/// succeeded before an error stopped the loop.
pub fn run_re(
    store: &mut dyn ReStore,
    lang: Lang,
    reply_id: Option<i64>,
    arguments: &str,
    chat_id: i64,
    chat_has_protected_content: bool,
    command_thread_id: Option<i64>,
    reply_thread_id: Option<i64>,
) -> (Vec<Action>, i64) {
    let plan = match plan_re(lang, reply_id.is_some(), arguments, chat_has_protected_content)
    {
        Ok(plan) => plan,
        Err(action) => return (vec![action], 0),
    };
    let reply_id = reply_id.expect("plan implies reply");
    let mut actions = Vec::new();
    if let Some(warning) = &plan.too_big_warning {
        actions.push(Action::Edit(warning.clone()));
    }
    store.safe_delete_command();
    actions.push(Action::SafeDeleteCommand);
    let thread_id = match plan.mode {
        ReMode::Forward => reply_thread_id,
        ReMode::Copy => command_thread_id,
    };
    let mut done = 0;
    for _ in 0..plan.num.clamp(0, 100) {
        if store.repeat(plan.mode).is_err() {
            break;
        }
        done += 1;
        actions.push(match plan.mode {
            ReMode::Forward => Action::Forward {
                message_id: reply_id,
                chat_id,
                message_thread_id: thread_id,
            },
            ReMode::Copy => Action::Copy {
                message_id: reply_id,
                chat_id,
                message_thread_id: thread_id,
            },
        });
    }
    (actions, done)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat(kind: IdChatKind) -> ChatInfo {
        ChatInfo {
            id: -1001,
            kind,
            first_name: None,
            last_name: None,
            username: Some(None),
            title: None,
            has_protected_content: false,
            topic: None,
        }
    }

    #[test]
    fn id_private_and_dead() {
        let lang = Lang::zh_cn();
        let mut c = chat(IdChatKind::Private);
        c.id = 42;
        c.first_name = Some("Mi".into());
        c.last_name = Some("Dori".into());
        c.username = Some(Some("midori".into()));
        assert_eq!(
            format_id(lang, 10, &c, None).unwrap(),
            "Message ID: `10`\n\n**Chat**\nid:`42`\nfirst_name: `Mi`\n\
             last_name: `Dori`\nusername: @midori\n"
        );
        c.first_name = None;
        c.last_name = None;
        c.username = Some(None);
        assert_eq!(
            format_id(lang, 10, &c, None).unwrap(),
            "Message ID: `10`\n\n**Chat**\nid:`42`\n**死号**\n"
        );
    }

    #[test]
    fn id_dead_account_en() {
        // Private chat without first name: id_da in en, not 死号.
        let mut c = chat(IdChatKind::Private);
        c.id = 42;
        assert_eq!(
            format_id(Lang::en(), 10, &c, None).unwrap(),
            "Message ID: `10`\n\n**Chat**\nid:`42`\n**dead number**\n"
        );
    }

    #[test]
    fn id_supergroup_topic_protected() {
        let lang = Lang::zh_cn();
        let mut c = chat(IdChatKind::Supergroup);
        c.title = Some("Group".into());
        c.username = Some(Some("grp".into()));
        c.has_protected_content = true;
        c.topic = Some(TopicInfo { title: "Topic".into(), id: 5 });
        assert_eq!(
            format_id(lang, 10, &c, None).unwrap(),
            "Message ID: `10`\n\n**Chat**\nid:`-1001`\ntitle: `Group`\n\
             topic title: `Topic`\ntopic ID: `5`\nusername: @grp\nprotected: `True`\n"
        );
        // Missing username attribute → leave_not_group.
        c.username = None;
        assert_eq!(format_id(lang, 10, &c, None), Err(IdError::LeaveNotGroup));
        assert_eq!(
            id_action(lang, 10, &c, None),
            Some(Action::Edit("出错了呜呜呜 ~ 当前聊天似乎不是群聊。".into()))
        );
        // Plain group: no title/protected lines at all.
        let c = chat(IdChatKind::Group);
        assert_eq!(
            format_id(lang, 10, &c, None).unwrap(),
            "Message ID: `10`\n\n**Chat**\nid:`-1001`\n"
        );
    }

    #[test]
    fn id_reply_full() {
        let lang = Lang::zh_cn();
        let reply = ReplyInfo {
            id: 9,
            photo_file_id: Some("ph".into()),
            from_user: Some(IdUser {
                id: 7,
                is_bot: true,
                first_name: Some("Bot".into()),
                last_name: None,
                username: Some("bot".into()),
                dc_id: Some(5),
            }),
            sender_chat: Some(IdChat {
                id: -2002,
                title: Some("Chan".into()),
                username: None,
            }),
            forward_from_chat: Some(IdChat {
                id: -3003,
                title: Some("Fwd".into()),
                username: Some("fwd".into()),
            }),
            forward_sender_name: Some("author".into()),
            forward_from_message_id: Some(123),
            ..Default::default()
        };
        assert_eq!(
            format_id(lang, 10, &chat(IdChatKind::Group), Some(&reply)).unwrap(),
            "Message ID: `10`\n\n**Chat**\nid:`-1001`\n\n以下是被回复消息的信息\n\
             Message ID: `9`\nphoto_id: `ph`\n\n**User**\nid: `7`\nis_bot: 是\n\
             first_name: `Bot`\nusername: @bot\ndc: `5`\n\n**Chat**\nid: `-2002`\n\
             title: `Chan`\n\n**Forward From Channel**\nid: `-3003`\ntitle: `Fwd`\n\
             username: @fwd\nmessage_id: `123`\npost_author: `author`"
        );
    }

    #[test]
    fn id_forward_variants() {
        let lang = Lang::zh_cn();
        // Forward from hidden user: sender_name only.
        let reply = ReplyInfo {
            id: 9,
            forward_sender_name: Some("Hidden".into()),
            ..Default::default()
        };
        let out = format_id(lang, 10, &chat(IdChatKind::Group), Some(&reply)).unwrap();
        assert!(out.ends_with("\n\n**Forward From User**\nsender_name: `Hidden`"));
        // Forward from dead user: id_da line, dc 0 omitted.
        let reply = ReplyInfo {
            id: 9,
            forward_from_user: Some(IdUser {
                id: 7,
                is_bot: false,
                first_name: None,
                last_name: None,
                username: None,
                dc_id: Some(0),
            }),
            ..Default::default()
        };
        let out = format_id(lang, 10, &chat(IdChatKind::Group), Some(&reply)).unwrap();
        assert!(out.ends_with("\n\n**Forward From User**\nid: `7`\n**死号**"));
        // Missing sender_chat title → error, no action.
        let reply = ReplyInfo {
            id: 9,
            sender_chat: Some(IdChat { id: -1, title: None, username: None }),
            ..Default::default()
        };
        assert_eq!(
            format_id(lang, 10, &chat(IdChatKind::Group), Some(&reply)),
            Err(IdError::MissingTitle)
        );
        assert_eq!(id_action(lang, 10, &chat(IdChatKind::Group), Some(&reply)), None);
    }

    #[test]
    fn log_plans() {
        let lang = Lang::zh_cn();
        assert_eq!(
            plan_log(lang, LogKind::Uslog, false, Some(1), "x"),
            LogPlan::Edit("出错了呜呜呜 ~ 日志记录已禁用。".into())
        );
        assert_eq!(
            log_actions(plan_log(lang, LogKind::Uslog, true, Some(9), "")),
            vec![
                Action::ForwardToLog { message_id: 9 },
                Action::Edit("已记录。".into()),
            ]
        );
        assert_eq!(
            log_actions(plan_log(lang, LogKind::Log, true, None, "hello")),
            vec![Action::Log("hello".into()), Action::SafeDeleteCommand]
        );
        // Whitespace arguments are truthy in Python.
        assert!(matches!(
            plan_log(lang, LogKind::Log, true, None, " "),
            LogPlan::LogText { .. }
        ));
        assert_eq!(
            plan_log(lang, LogKind::Log, true, None, ""),
            LogPlan::Edit("您好像输入了一个无效的参数。".into())
        );
    }

    #[derive(Default)]
    struct MockRe {
        calls: i64,
        fail_at: Option<i64>,
    }
    impl ReStore for MockRe {
        fn repeat(&mut self, _mode: ReMode) -> Result<(), String> {
            self.calls += 1;
            if self.fail_at == Some(self.calls) {
                Err("FloodWait".into())
            } else {
                Ok(())
            }
        }
        fn safe_delete_command(&mut self) {}
    }

    #[test]
    fn re_plans_and_flow() {
        let lang = Lang::zh_cn();
        assert_eq!(
            plan_re(lang, false, "", false),
            Err(Action::Edit(lang.get("not_reply").into()))
        );
        assert_eq!(plan_re(lang, true, "", false).unwrap().num, 1);
        assert_eq!(
            plan_re(lang, true, "x", false),
            Err(Action::Edit("呜呜呜出错了...可能参数包含了数字以外的符号".into()))
        );
        // >100 warns but still repeats (Python quirk).
        let plan = plan_re(lang, true, "101", true).unwrap();
        assert_eq!(plan.num, 101);
        assert_eq!(plan.mode, ReMode::Copy);
        assert_eq!(plan.too_big_warning.as_deref(), Some("呜呜呜出错了...这个数字太大惹"));

        let mut store = MockRe::default();
        let (actions, done) =
            run_re(&mut store, lang, Some(9), "3", -1, false, Some(1), Some(2));
        assert_eq!(done, 3);
        assert_eq!(actions[0], Action::SafeDeleteCommand);
        // Forward uses reply thread id.
        assert_eq!(
            actions[1],
            Action::Forward { message_id: 9, chat_id: -1, message_thread_id: Some(2) }
        );
        // Error stops the loop.
        let mut store = MockRe { fail_at: Some(2), ..Default::default() };
        let (_, done) = run_re(&mut store, lang, Some(9), "5", -1, true, Some(1), Some(2));
        assert_eq!(done, 1);
        // Negative count: delete only.
        let mut store = MockRe::default();
        let (actions, done) =
            run_re(&mut store, lang, Some(9), "-2", -1, false, None, None);
        assert_eq!(done, 0);
        assert_eq!(actions, vec![Action::SafeDeleteCommand]);
    }
}
