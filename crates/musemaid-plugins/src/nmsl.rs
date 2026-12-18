//! `nmsl` plugin: ban the author of the replied-to message and
//! delete their history in the group. Port of plugins/nmsl.py.
//!
//! The ban/delete-history/edit/delete operations sit behind the
//! local [`NmslBackend`] trait because `musemaid_core::plugin::
//! CommandContext` carries only the reply message id — not its
//! author, mention, or the chat title, all of which Python reads
//! off the Pyrogram message. The transport layer is expected to
//! build a [`BanTarget`] and call [`run_nmsl`].
//!
//! Listener flags: `need_admin=True, groups_only=True`. In Python
//! groups_only is a filter, so in private chats the command simply
//! never triggers; [`NmslPlugin::handle`] mirrors that with
//! `PluginOutcome::None`.
//!
//! i18n: the plain consts are the zh text (byte-identical to the
//! Python original); every user-visible string also has a
//! `<name>_text(en)` selector and every text-producing function
//! takes `en: bool` as its last parameter. The scaffold
//! [`NmslPlugin::handle`] has no language in its context and
//! defaults to English (the configured user language).

use musemaid_core::markdown::escape as md_escape;
use musemaid_core::plugin::{BoxFuture, CommandContext, Plugin, PluginOutcome};
use std::fmt;
use std::sync::Arc;

pub const NEED_ADMIN: bool = true;
pub const GROUPS_ONLY: bool = true;

/// Edited in when the command does not reply to a user message;
/// after 10 seconds the command message is deleted.
pub const MUST_REPLY: &str = "必须回复目标消息";
pub const MUST_REPLY_DELETE_AFTER_SECS: u64 = 10;
/// Edited in on Pyrogram's `ChatAdminRequired`.
pub const NO_PERMISSION: &str = "没有足够的权限封禁用户";

/// plugins/nmsl.py passes no description to @listener.
pub const DESCRIPTION: &str = "";
pub const PARAMETERS: &str = "";

pub fn description_text(en: bool) -> &'static str {
    // Python passes no description; English-only help needs one.
    if en {
        "Ban the author of the replied-to message and delete their history (groups only)"
    } else {
        DESCRIPTION
    }
}

pub fn parameters_text(en: bool) -> &'static str {
    let _ = en;
    PARAMETERS
}

pub fn must_reply_text(en: bool) -> &'static str {
    if en {
        "You must reply to the target message"
    } else {
        MUST_REPLY
    }
}

pub fn no_permission_text(en: bool) -> &'static str {
    if en {
        "Insufficient permission to ban the user"
    } else {
        NO_PERMISSION
    }
}

/// The replied-to user plus chat title, as Python reads them:
/// `reply.from_user.id`, `reply.from_user.mention` (Pyrogram's
/// markdown mention link), `message.chat.title`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BanTarget {
    pub user_id: i64,
    pub mention: String,
    /// `None` renders as `None`, matching Python f-string of a
    /// missing chat title.
    pub chat_title: Option<String>,
}

/// `f'用户 {user_mention} (`{user_id}`) 已在群组 {chat_title} (`{chat_id}`) 被封禁。'`
pub fn format_ban_success(
    user_mention: &str,
    user_id: i64,
    chat_title: Option<&str>,
    chat_id: i64,
    en: bool,
) -> String {
    if en {
        format!(
            "User {user_mention} (`{user_id}`) has been banned from group {} (`{chat_id}`).",
            md_escape(chat_title.unwrap_or("None"))
        )
    } else {
        format!(
            "用户 {user_mention} (`{user_id}`) 已在群组 {} (`{chat_id}`) 被封禁。",
            md_escape(chat_title.unwrap_or("None"))
        )
    }
}

/// `f"出现错误：{e}"` for any non-ChatAdminRequired exception.
pub fn format_error(error: &str, en: bool) -> String {
    if en {
        format!("An error occurred: {}", md_escape(error))
    } else {
        format!("出现错误：{}", md_escape(error))
    }
}

/// Transport errors. `ChatAdminRequired` is distinguished because
/// Python catches it separately; it can surface from either the ban
/// or the history deletion, and both map to [`NO_PERMISSION`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NmslError {
    ChatAdminRequired,
    Other(String),
}

impl fmt::Display for NmslError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ChatAdminRequired => f.write_str("ChatAdminRequired"),
            Self::Other(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for NmslError {}

/// Telegram operations nmsl needs (`bot.ban_chat_member`,
/// `bot.delete_user_history`, `message.edit/delete`,
/// `asyncio.sleep`).
pub trait NmslBackend: Send + Sync {
    fn ban_chat_member(
        &self,
        chat_id: i64,
        user_id: i64,
    ) -> BoxFuture<'_, Result<(), NmslError>>;
    fn delete_user_history(
        &self,
        chat_id: i64,
        user_id: i64,
    ) -> BoxFuture<'_, Result<(), NmslError>>;
    fn edit_message(
        &self,
        chat_id: i64,
        message_id: i64,
        text: String,
    ) -> BoxFuture<'_, Result<(), NmslError>>;
    fn delete_message(
        &self,
        chat_id: i64,
        message_id: i64,
    ) -> BoxFuture<'_, Result<(), NmslError>>;
    fn sleep(&self, secs: u64) -> BoxFuture<'_, ()>;
}

/// Full nmsl flow. `target: None` is Python's
/// `not reply or not reply.from_user` branch (edit, sleep 10,
/// delete, outcome None). Otherwise ban + delete history, with the
/// result edited into the command message via the returned outcome
/// (success / no-permission / error text, exactly as Python).
/// Only failures of the must-reply edit/delete themselves return
/// `Err`, matching Python letting them propagate.
pub async fn run_nmsl(
    backend: &dyn NmslBackend,
    chat_id: i64,
    message_id: i64,
    target: Option<BanTarget>,
    en: bool,
) -> Result<PluginOutcome, NmslError> {
    let Some(target) = target else {
        backend
            .edit_message(chat_id, message_id, must_reply_text(en).to_string())
            .await?;
        backend.sleep(MUST_REPLY_DELETE_AFTER_SECS).await;
        backend.delete_message(chat_id, message_id).await?;
        return Ok(PluginOutcome::None);
    };

    // ban_user_and_notify: ban, delete history, then edit success.
    let result = async {
        backend.ban_chat_member(chat_id, target.user_id).await?;
        backend.delete_user_history(chat_id, target.user_id).await
    }
    .await;
    let text = match result {
        Ok(()) => format_ban_success(
            &target.mention,
            target.user_id,
            target.chat_title.as_deref(),
            chat_id,
            en,
        ),
        Err(NmslError::ChatAdminRequired) => no_permission_text(en).to_string(),
        Err(NmslError::Other(e)) => format_error(&e, en),
    };
    Ok(PluginOutcome::Edit(text))
}

/// Plugin wiring. The current CommandContext cannot supply a
/// [`BanTarget`], so even with a backend only the no-reply branch
/// can run from `handle`; a reply edits to a "not wired" notice
/// until musemaid-telegram passes the target through (then it should
/// call [`run_nmsl`] directly). Private chats return None
/// (groups_only filter parity).
pub struct NmslPlugin {
    backend: Option<Arc<dyn NmslBackend>>,
}

impl NmslPlugin {
    pub fn new() -> Self {
        Self { backend: None }
    }

    pub fn with_backend(backend: Arc<dyn NmslBackend>) -> Self {
        Self { backend: Some(backend) }
    }
}

impl Default for NmslPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for NmslPlugin {
    fn name(&self) -> &'static str {
        "nmsl"
    }

    fn description(&self) -> &'static str {
        description_text(true)
    }

    fn handle<'a>(&'a self, ctx: &'a CommandContext) -> BoxFuture<'a, PluginOutcome> {
        Box::pin(async move {
            if ctx.is_private() {
                return PluginOutcome::None;
            }
            if ctx.reply_to_message_id.is_some() {
                return PluginOutcome::Edit(
                    "nmsl: not wired yet (MuseMaid-Rust Phase 1 scaffold)".to_string(),
                );
            }
            match &self.backend {
                Some(backend) => {
                    match run_nmsl(backend.as_ref(), ctx.chat_id, ctx.message_id, None, true)
                        .await
                    {
                        Ok(outcome) => outcome,
                        Err(e) => PluginOutcome::Edit(format_error(&e.to_string(), true)),
                    }
                }
                // No backend: cannot sleep+delete, edit only (gap).
                None => PluginOutcome::Edit(must_reply_text(true).to_string()),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use musemaid_core::command::parse_command;
    use std::future::Future;
    use std::sync::Mutex;
    use std::task::{Context, Poll, Wake};

    struct NoopWaker;
    impl Wake for NoopWaker {
        fn wake(self: Arc<Self>) {}
    }

    fn block_on<F: Future>(fut: F) -> F::Output {
        let mut fut = Box::pin(fut);
        let waker = Arc::new(NoopWaker).into();
        let mut cx = Context::from_waker(&waker);
        loop {
            match fut.as_mut().poll(&mut cx) {
                Poll::Ready(v) => return v,
                Poll::Pending => std::thread::yield_now(),
            }
        }
    }

    #[derive(Default)]
    struct Mock {
        calls: Mutex<Vec<String>>,
        ban_error: Option<NmslError>,
        history_error: Option<NmslError>,
    }

    impl Mock {
        fn record(&self, s: String) {
            self.calls.lock().unwrap().push(s);
        }
    }

    impl NmslBackend for Mock {
        fn ban_chat_member(
            &self,
            chat_id: i64,
            user_id: i64,
        ) -> BoxFuture<'_, Result<(), NmslError>> {
            self.record(format!("ban {chat_id} {user_id}"));
            let err = self.ban_error.clone();
            Box::pin(async move { err.map_or(Ok(()), Err) })
        }
        fn delete_user_history(
            &self,
            chat_id: i64,
            user_id: i64,
        ) -> BoxFuture<'_, Result<(), NmslError>> {
            self.record(format!("del_history {chat_id} {user_id}"));
            let err = self.history_error.clone();
            Box::pin(async move { err.map_or(Ok(()), Err) })
        }
        fn edit_message(
            &self,
            chat_id: i64,
            message_id: i64,
            text: String,
        ) -> BoxFuture<'_, Result<(), NmslError>> {
            self.record(format!("edit {chat_id} {message_id} {text}"));
            Box::pin(async { Ok(()) })
        }
        fn delete_message(
            &self,
            chat_id: i64,
            message_id: i64,
        ) -> BoxFuture<'_, Result<(), NmslError>> {
            self.record(format!("delete {chat_id} {message_id}"));
            Box::pin(async { Ok(()) })
        }
        fn sleep(&self, secs: u64) -> BoxFuture<'_, ()> {
            self.record(format!("sleep {secs}"));
            Box::pin(async {})
        }
    }

    fn target() -> BanTarget {
        BanTarget {
            user_id: 4242,
            mention: "[Spam](tg://user?id=4242)".to_string(),
            chat_title: Some("测试群".to_string()),
        }
    }

    #[test]
    fn format_strings_match_python() {
        assert_eq!(
            format_ban_success("[Spam](tg://user?id=4242)", 4242, Some("测试群"), -1001, false),
            "用户 [Spam](tg://user?id=4242) (`4242`) 已在群组 测试群 (`-1001`) 被封禁。"
        );
        assert_eq!(
            format_ban_success("x", 1, None, -2, false),
            "用户 x (`1`) 已在群组 None (`-2`) 被封禁。"
        );
        assert_eq!(format_error("boom", false), "出现错误：boom");
        assert_eq!(MUST_REPLY, "必须回复目标消息");
        assert_eq!(NO_PERMISSION, "没有足够的权限封禁用户");
    }

    #[test]
    fn run_nmsl_success_bans_then_deletes_history() {
        let mock = Mock::default();
        let out = block_on(run_nmsl(&mock, -1001, 55, Some(target()), false)).unwrap();
        assert_eq!(
            out,
            PluginOutcome::Edit(
                "用户 [Spam](tg://user?id=4242) (`4242`) 已在群组 测试群 (`-1001`) 被封禁。"
                    .into()
            )
        );
        assert_eq!(
            *mock.calls.lock().unwrap(),
            vec!["ban -1001 4242", "del_history -1001 4242"]
        );
    }

    #[test]
    fn run_nmsl_no_reply_edits_sleeps_deletes() {
        let mock = Mock::default();
        let out = block_on(run_nmsl(&mock, -1001, 55, None, false)).unwrap();
        assert_eq!(out, PluginOutcome::None);
        assert_eq!(
            *mock.calls.lock().unwrap(),
            vec!["edit -1001 55 必须回复目标消息", "sleep 10", "delete -1001 55"]
        );
    }

    #[test]
    fn run_nmsl_admin_required_and_generic_error() {
        // From the ban itself: history deletion never runs.
        let mock = Mock {
            ban_error: Some(NmslError::ChatAdminRequired),
            ..Default::default()
        };
        let out = block_on(run_nmsl(&mock, -1001, 55, Some(target()), false)).unwrap();
        assert_eq!(out, PluginOutcome::Edit("没有足够的权限封禁用户".into()));
        assert_eq!(*mock.calls.lock().unwrap(), vec!["ban -1001 4242"]);

        // From delete_user_history after a successful ban: same text.
        let mock = Mock {
            history_error: Some(NmslError::ChatAdminRequired),
            ..Default::default()
        };
        let out = block_on(run_nmsl(&mock, -1001, 55, Some(target()), false)).unwrap();
        assert_eq!(out, PluginOutcome::Edit("没有足够的权限封禁用户".into()));

        let mock = Mock {
            ban_error: Some(NmslError::Other("FloodWait".into())),
            ..Default::default()
        };
        let out = block_on(run_nmsl(&mock, -1001, 55, Some(target()), false)).unwrap();
        assert_eq!(out, PluginOutcome::Edit("出现错误：FloodWait".into()));
    }

    #[test]
    fn plugin_groups_only_and_no_reply() {
        let plugin = NmslPlugin::new();
        let ctx = |chat_id: i64, reply: Option<i64>| CommandContext {
            chat_id,
            message_id: 55,
            sender_id: 7,
            reply_to_message_id: reply,
            command: parse_command("-nmsl", "-").unwrap(),
        };
        assert_eq!(block_on(plugin.handle(&ctx(123, None))), PluginOutcome::None);
        assert_eq!(
            block_on(plugin.handle(&ctx(-1001, None))),
            PluginOutcome::Edit("You must reply to the target message".into())
        );
        assert!(matches!(
            block_on(plugin.handle(&ctx(-1001, Some(54)))),
            PluginOutcome::Edit(t) if t.contains("not wired")
        ));
        assert_eq!(plugin.name(), "nmsl");
    }

    #[test]
    fn english_output() {
        assert_eq!(
            format_ban_success("[Spam](tg://user?id=4242)", 4242, Some("Test Group"), -1001, true),
            "User [Spam](tg://user?id=4242) (`4242`) has been banned from group Test Group (`-1001`)."
        );
        assert_eq!(format_error("boom", true), "An error occurred: boom");
        assert_eq!(must_reply_text(true), "You must reply to the target message");
        assert_eq!(must_reply_text(false), MUST_REPLY);
        assert_eq!(
            no_permission_text(true),
            "Insufficient permission to ban the user"
        );
        assert_eq!(no_permission_text(false), NO_PERMISSION);
        assert!(!description_text(true).is_empty());
        let mock = Mock::default();
        let out = block_on(run_nmsl(&mock, -1001, 55, None, true)).unwrap();
        assert_eq!(out, PluginOutcome::None);
        assert_eq!(
            *mock.calls.lock().unwrap(),
            vec![
                "edit -1001 55 You must reply to the target message",
                "sleep 10",
                "delete -1001 55"
            ]
        );
        let mock = Mock {
            ban_error: Some(NmslError::ChatAdminRequired),
            ..Default::default()
        };
        let out = block_on(run_nmsl(&mock, -1001, 55, Some(target()), true)).unwrap();
        assert_eq!(
            out,
            PluginOutcome::Edit("Insufficient permission to ban the user".into())
        );
    }
}
