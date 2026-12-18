//! `dme` plugin: delete a specific number of your own messages.
//!
//! Port of plugins/dme.py, which is a thin wrapper: under the
//! listener lock it drops the `(chat_id, message_id)` entry from
//! `read_context` (suppressing all errors), then delegates to
//! `self_prune` in musemaid/modules/prune.py. The full self_prune
//! logic is ported here as pure planning/collection functions plus
//! an executor over the local [`DmeBackend`] trait, since
//! `musemaid_core::plugin::CommandContext` cannot fetch history, search,
//! or delete messages yet.
//!
//! Output strings come from `lang(...)`; the deployed
//! `application_language` is `"en"`, so [`PruneStrings::EN`] is the
//! default and [`PruneStrings::ZH_CN`] is provided for parity checks.

use musemaid_core::markdown::escape as md_escape;
use musemaid_core::plugin::{BoxFuture, CommandContext, Plugin, PluginOutcome};
use std::fmt;
use std::sync::Arc;

/// `lang("sp_des")` with application_language = "en".
pub const DESCRIPTION: &str = "delete a specific number of messages sent by you in the \
    current conversation. Limit, 1000 messages based on message ID, more than 1000 may \
    trigger the limit of deleting messages too quickly. Non-administrators cannot delete \
    the group message. (Reverse order) When the number is large enough, all messages can \
    be deleted.";
/// `lang("sp_parameters")` (en).
pub const PARAMETERS: &str = "<quantity>";
/// Listener flags from plugins/dme.py (`is_plugin=False` also gives
/// it module priority 0 in the Python listener).
pub const NEED_ADMIN: bool = true;
pub const IS_PLUGIN: bool = false;

/// Batch size at which Python flushes `delete_messages` calls.
pub const DELETE_BATCH: usize = 100;
/// `get_chat_history(..., limit=100)` in self_prune.
pub const HISTORY_LIMIT: u32 = 100;

/// The `lang(...)` strings self_prune uses, per language file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PruneStrings {
    pub arg_error: &'static str,
    pub prune_hint1: &'static str,
    pub sp_hint: &'static str,
    pub prune_hint2: &'static str,
    pub spn_deleted: &'static str,
}

impl PruneStrings {
    pub const EN: Self = Self {
        arg_error: "Invalid argument.",
        prune_hint1: "Deleted in bulk",
        sp_hint: "self-sent",
        prune_hint2: "messages.",
        spn_deleted: "deleted",
    };
    pub const ZH_CN: Self = Self {
        arg_error: "您好像输入了一个无效的参数。",
        prune_hint1: "批量删除了",
        sp_hint: "自行发送的",
        prune_hint2: "条消息。",
        spn_deleted: "删除了",
    };

    /// `log(f"{prune_hint1}{sp_hint} {count_buffer} / {count} {prune_hint2}")`
    /// — note there is deliberately no space between the two hints
    /// (en renders "Deleted in bulkself-sent ...", as Python does).
    pub fn format_log(&self, count_buffer: i64, count: i64) -> String {
        format!(
            "{}{} {} / {} {}",
            self.prune_hint1, self.sp_hint, count_buffer, count, self.prune_hint2
        )
    }

    /// Notification text from `send_prune_notify`:
    /// `f"{spn_deleted} {count_buffer} / {count} {prune_hint2}"`.
    pub fn format_notify(&self, count_buffer: i64, count: i64) -> String {
        format!(
            "{} {} / {} {}",
            self.spn_deleted, count_buffer, count, self.prune_hint2
        )
    }
}

/// Python `int(s)` for a single argument token: optional sign,
/// ASCII/Unicode decimal digits, single underscores between digits
/// (`int("1_000") == 1000`). Values beyond i64 clamp instead of
/// erroring (Python bigints; any count that large just means
/// "delete everything found", same as the clamp).
pub fn parse_count(s: &str) -> Option<i64> {
    let s = s.trim();
    let (sign, digits) = match s.strip_prefix('-') {
        Some(rest) => (-1i128, rest),
        None => (1i128, s.strip_prefix('+').unwrap_or(s)),
    };
    if digits.is_empty() || digits.starts_with('_') || digits.ends_with('_') {
        return None;
    }
    let mut value: i128 = 0;
    let mut prev_underscore = false;
    for ch in digits.chars() {
        if ch == '_' {
            if prev_underscore {
                return None;
            }
            prev_underscore = true;
            continue;
        }
        let d = ch.to_digit(10)? as i128;
        prev_underscore = false;
        value = value.saturating_mul(10).saturating_add(d);
        if value > i64::MAX as i128 + 1 {
            value = i64::MAX as i128 + 1;
        }
    }
    if prev_underscore {
        return None;
    }
    let signed = sign * value;
    Some(signed.clamp(i64::MIN as i128, i64::MAX as i128) as i64)
}

/// What self_prune decided to do, before touching Telegram.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrunePlan {
    /// How many of your own messages to delete. May be <= 0:
    /// Python `count=0` deletes nothing, a negative count never
    /// equals `count_buffer` so everything found is deleted.
    pub count: i64,
    /// Reply target id bounding the scan, 0 = unbounded. Only set
    /// when the argument count is not exactly 1.
    pub offset: i64,
    /// Python deletes the command message itself, but only on the
    /// explicit-count path (after `int()` succeeds).
    pub delete_command: bool,
}

/// `lang("arg_error")` path: edit the command message to arg_error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArgError;

/// Port of self_prune's argument handling:
///
/// ```python
/// if len(message.parameter) != 1:
///     if not message.reply_to_message: edit(arg_error); return
///     offset = message.reply_to_message.id
/// if message.parameter:
///     count = int(message.parameter[0])   # ValueError -> arg_error
///     await message.delete()
/// else:
///     count = message.id - offset
/// ```
///
/// Note the quirks kept: with 2+ args and a reply, `args[0]` is the
/// count and the reply still bounds the scan; with exactly 1 arg a
/// reply is ignored entirely.
pub fn plan(
    args: &[String],
    reply_to_message_id: Option<i64>,
    message_id: i64,
) -> Result<PrunePlan, ArgError> {
    let mut offset = 0;
    if args.len() != 1 {
        match reply_to_message_id {
            Some(id) => offset = id,
            None => return Err(ArgError),
        }
    }
    if let Some(first) = args.first() {
        let count = parse_count(first).ok_or(ArgError)?;
        Ok(PrunePlan { count, offset, delete_command: true })
    } else {
        Ok(PrunePlan {
            count: message_id - offset,
            offset,
            delete_command: false,
        })
    }
}

/// One history entry reduced to what self_prune checks
/// (`msg.id`, `msg.from_user and msg.from_user.is_self`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryMessage {
    pub id: i64,
    pub from_self: bool,
}

/// Result of offering one message to [`PruneCollector`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    /// A full batch of 100 ids to delete immediately, if one filled.
    pub batch: Option<Vec<i64>>,
    /// Python `break`: stop scanning this source.
    pub stop: bool,
}

/// Pure port of self_prune's two scan loops' bookkeeping. The
/// executor offers history messages first (flushing full batches
/// as they fill, exactly like Python, so the later search does not
/// re-find already-deleted messages), then search results, then
/// [`PruneCollector::finish`] for the remainder. Duplicates between
/// the two sources are kept, as in Python: when fewer than 100
/// history messages were collected nothing has been deleted yet
/// when the search runs, so the same ids are collected twice.
#[derive(Debug, Clone)]
pub struct PruneCollector {
    count: i64,
    offset: i64,
    buffer: Vec<i64>,
    collected: i64,
    seen: std::collections::HashSet<i64>,
}

impl PruneCollector {
    pub fn new(plan: &PrunePlan) -> Self {
        Self {
            count: plan.count,
            offset: plan.offset,
            buffer: Vec::new(),
            collected: 0,
            seen: std::collections::HashSet::new(),
        }
    }

    /// Python `count_buffer`.
    pub fn collected(&self) -> i64 {
        self.collected
    }

    fn push(&mut self, id: i64) -> Option<Vec<i64>> {
        // Dedupe history/search overlap: Python counted duplicates
        // toward the quota, deleting fewer unique messages than N.
        if !self.seen.insert(id) {
            return None;
        }
        self.buffer.push(id);
        self.collected += 1;
        if self.buffer.len() == DELETE_BATCH {
            Some(std::mem::take(&mut self.buffer))
        } else {
            None
        }
    }

    /// One iteration of the `get_chat_history(limit=100)` loop.
    pub fn offer_history(&mut self, msg: HistoryMessage) -> Offer {
        if self.collected == self.count {
            return Offer { batch: None, stop: true };
        }
        let batch = if msg.from_self { self.push(msg.id) } else { None };
        Offer {
            batch,
            stop: self.offset != 0 && msg.id == self.offset,
        }
    }

    /// One iteration of the `search_messages(from_user="me",
    /// min_id=offset)` loop (no is_self check; search guarantees it).
    pub fn offer_search(&mut self, id: i64) -> Offer {
        if self.collected == self.count {
            return Offer { batch: None, stop: true };
        }
        let batch = self.push(id);
        Offer {
            batch,
            stop: self.offset != 0 && id == self.offset,
        }
    }

    /// Final `if msgs: delete_messages(...)` remainder.
    pub fn finish(&mut self) -> Option<Vec<i64>> {
        if self.buffer.is_empty() {
            None
        } else {
            Some(std::mem::take(&mut self.buffer))
        }
    }
}

/// Errors from the transport. `ValueError` is distinguished because
/// Python suppresses exactly that around the notification
/// send/sleep/delete; everything else propagates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PruneError {
    ValueError(String),
    Other(String),
}

impl fmt::Display for PruneError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ValueError(m) | Self::Other(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for PruneError {}

/// Telegram operations dme/self_prune need. Implemented by
/// musemaid-telegram later; faked in tests here.
pub trait DmeBackend: Send + Sync {
    /// Drop `read_context[(chat_id, message_id)]`. Python holds the
    /// listener `_lock` for this and suppresses all exceptions, so
    /// implementations must serialize it and never fail the command.
    fn forget_read_context(&self, chat_id: i64, message_id: i64) -> BoxFuture<'_, ()>;
    fn delete_command_message(
        &self,
        chat_id: i64,
        message_id: i64,
    ) -> BoxFuture<'_, Result<(), PruneError>>;
    /// `get_chat_history(chat_id, limit)`, newest first.
    fn chat_history(
        &self,
        chat_id: i64,
        limit: u32,
    ) -> BoxFuture<'_, Result<Vec<HistoryMessage>, PruneError>>;
    /// `search_messages(chat_id, from_user="me", min_id=offset)`,
    /// newest first, ids only.
    fn search_own_messages(
        &self,
        chat_id: i64,
        min_id: i64,
    ) -> BoxFuture<'_, Result<Vec<i64>, PruneError>>;
    fn delete_messages(
        &self,
        chat_id: i64,
        ids: Vec<i64>,
    ) -> BoxFuture<'_, Result<(), PruneError>>;
    /// `musemaid.utils.bot_utils.log` (log channel / stdout).
    fn log(&self, text: String) -> BoxFuture<'_, ()>;
    /// `send_prune_notify`: send the notification, return its id.
    /// `message_thread_id` is Python's topic threading, carried
    /// from the command message so the notification lands in
    /// the same forum topic.
    fn send_notify(
        &self,
        chat_id: i64,
        text: String,
        message_thread_id: Option<i64>,
    ) -> BoxFuture<'_, Result<i64, PruneError>>;
    /// `asyncio.sleep(1)` before deleting the notification.
    fn sleep_one_second(&self) -> BoxFuture<'_, ()>;
    fn delete_notification(
        &self,
        chat_id: i64,
        message_id: i64,
    ) -> BoxFuture<'_, Result<(), PruneError>>;
}

/// Everything `run_dme` needs from the triggering message.
#[derive(Debug, Clone)]
pub struct DmeRequest {
    pub chat_id: i64,
    pub message_id: i64,
    pub args: Vec<String>,
    pub reply_to_message_id: Option<i64>,
    pub message_thread_id: Option<i64>,
}

/// Full dme + self_prune flow. `Ok(PluginOutcome::None)` on success
/// (command message and notification are deleted, nothing to edit);
/// `Ok(Edit(arg_error))` on bad arguments.
pub async fn run_dme(
    backend: &dyn DmeBackend,
    req: &DmeRequest,
    strings: &PruneStrings,
) -> Result<PluginOutcome, PruneError> {
    // plugins/dme.py wrapper, before delegating to self_prune.
    backend.forget_read_context(req.chat_id, req.message_id).await;

    let plan = match plan(&req.args, req.reply_to_message_id, req.message_id) {
        Ok(p) => p,
        Err(ArgError) => return Ok(PluginOutcome::Edit(strings.arg_error.to_string())),
    };
    if plan.delete_command {
        backend.delete_command_message(req.chat_id, req.message_id).await?;
    }

    let mut collector = PruneCollector::new(&plan);
    for msg in backend.chat_history(req.chat_id, HISTORY_LIMIT).await? {
        let offer = collector.offer_history(msg);
        if let Some(batch) = offer.batch {
            backend.delete_messages(req.chat_id, batch).await?;
        }
        if offer.stop {
            break;
        }
    }
    for id in backend.search_own_messages(req.chat_id, plan.offset).await? {
        let offer = collector.offer_search(id);
        if let Some(batch) = offer.batch {
            backend.delete_messages(req.chat_id, batch).await?;
        }
        if offer.stop {
            break;
        }
    }
    if let Some(rest) = collector.finish() {
        backend.delete_messages(req.chat_id, rest).await?;
    }

    let collected = collector.collected();
    backend.log(strings.format_log(collected, plan.count)).await;

    // with contextlib.suppress(ValueError): notify, sleep 1, delete.
    let notify = async {
        let id = backend
            .send_notify(
                req.chat_id,
                strings.format_notify(collected, plan.count),
                req.message_thread_id,
            )
            .await?;
        backend.sleep_one_second().await;
        backend.delete_notification(req.chat_id, id).await
    }
    .await;
    match notify {
        Ok(()) | Err(PruneError::ValueError(_)) => Ok(PluginOutcome::None),
        Err(e) => Err(e),
    }
}

/// Plugin wiring. Without a backend (Phase 1 scaffold) arguments are
/// still validated for arg_error parity; a valid command edits to a
/// "not wired" notice like the dc/ip stubs. With a backend the full
/// flow runs; transport errors edit to the error text because
/// PluginOutcome has no error channel yet (Python lets them
/// propagate to the framework — noted parity gap).
pub struct DmePlugin {
    backend: Option<Arc<dyn DmeBackend>>,
}

impl DmePlugin {
    pub fn new() -> Self {
        Self { backend: None }
    }

    pub fn with_backend(backend: Arc<dyn DmeBackend>) -> Self {
        Self { backend: Some(backend) }
    }
}

impl Default for DmePlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for DmePlugin {
    fn name(&self) -> &'static str {
        "dme"
    }

    fn description(&self) -> &'static str {
        DESCRIPTION
    }

    fn handle<'a>(&'a self, ctx: &'a CommandContext) -> BoxFuture<'a, PluginOutcome> {
        Box::pin(async move {
            let req = DmeRequest {
                chat_id: ctx.chat_id,
                message_id: ctx.message_id,
                args: ctx.command.args.clone(),
                reply_to_message_id: ctx.reply_to_message_id,
                message_thread_id: None,
            };
            match &self.backend {
                Some(backend) => match run_dme(backend.as_ref(), &req, &PruneStrings::EN).await {
                    Ok(outcome) => outcome,
                    Err(e) => PluginOutcome::Edit(format!("dme: {}", md_escape(&e.to_string()))),
                },
                None => match plan(&req.args, req.reply_to_message_id, req.message_id) {
                    Err(ArgError) => {
                        PluginOutcome::Edit(PruneStrings::EN.arg_error.to_string())
                    }
                    Ok(_) => PluginOutcome::Edit(
                        "dme: not wired yet (MuseMaid-Rust Phase 1 scaffold)".to_string(),
                    ),
                },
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

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parse_count_python_int() {
        assert_eq!(parse_count("5"), Some(5));
        assert_eq!(parse_count("+5"), Some(5));
        assert_eq!(parse_count("-5"), Some(-5));
        assert_eq!(parse_count("1_000"), Some(1000));
        assert_eq!(parse_count("0"), Some(0));
        assert_eq!(parse_count("abc"), None);
        assert_eq!(parse_count("1.5"), None);
        assert_eq!(parse_count(""), None);
        assert_eq!(parse_count("_5"), None);
        assert_eq!(parse_count("5_"), None);
        assert_eq!(parse_count("1__0"), None);
        assert_eq!(parse_count("99999999999999999999999"), Some(i64::MAX));
    }

    #[test]
    fn plan_paths() {
        // -dme 5 : explicit count, command deleted, reply ignored.
        assert_eq!(
            plan(&args(&["5"]), Some(10), 100),
            Ok(PrunePlan { count: 5, offset: 0, delete_command: true })
        );
        // -dme (reply to 90, command id 100): count = 10, no delete.
        assert_eq!(
            plan(&args(&[]), Some(90), 100),
            Ok(PrunePlan { count: 10, offset: 90, delete_command: false })
        );
        // -dme with no args and no reply -> arg_error.
        assert_eq!(plan(&args(&[]), None, 100), Err(ArgError));
        // -dme x -> arg_error; -dme 1 2 without reply -> arg_error.
        assert_eq!(plan(&args(&["x"]), None, 100), Err(ArgError));
        assert_eq!(plan(&args(&["1", "2"]), None, 100), Err(ArgError));
        // -dme 3 2 with reply: count from args[0], reply bounds scan.
        assert_eq!(
            plan(&args(&["3", "2"]), Some(90), 100),
            Ok(PrunePlan { count: 3, offset: 90, delete_command: true })
        );
    }

    #[test]
    fn collector_batches_and_stops() {
        let p = PrunePlan { count: 250, offset: 0, delete_command: true };
        let mut c = PruneCollector::new(&p);
        let mut batches = Vec::new();
        for id in (1..=250).rev() {
            if let Some(b) = c.offer_search(id).batch {
                batches.push(b);
            }
        }
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0].len(), 100);
        assert_eq!(c.finish().unwrap().len(), 50);
        assert_eq!(c.collected(), 250);

        // count reached -> stop before collecting more.
        let p = PrunePlan { count: 1, offset: 0, delete_command: true };
        let mut c = PruneCollector::new(&p);
        assert!(!c.offer_search(9).stop);
        let offer = c.offer_search(8);
        assert!(offer.stop && offer.batch.is_none());
        assert_eq!(c.finish(), Some(vec![9]));

        // count=0 collects nothing; offset stops after that message.
        let p = PrunePlan { count: 0, offset: 0, delete_command: true };
        let mut c = PruneCollector::new(&p);
        assert!(c.offer_history(HistoryMessage { id: 5, from_self: true }).stop);
        assert_eq!(c.collected(), 0);

        let p = PrunePlan { count: 10, offset: 7, delete_command: false };
        let mut c = PruneCollector::new(&p);
        assert!(!c.offer_history(HistoryMessage { id: 9, from_self: false }).stop);
        assert!(c.offer_history(HistoryMessage { id: 7, from_self: true }).stop);
        assert_eq!(c.finish(), Some(vec![7]));
    }

    #[test]
    fn strings_match_lang_files() {
        assert_eq!(
            PruneStrings::EN.format_log(3, 5),
            "Deleted in bulkself-sent 3 / 5 messages."
        );
        assert_eq!(PruneStrings::EN.format_notify(3, 5), "deleted 3 / 5 messages.");
        assert_eq!(
            PruneStrings::ZH_CN.format_log(3, 5),
            "批量删除了自行发送的 3 / 5 条消息。"
        );
        assert_eq!(PruneStrings::ZH_CN.format_notify(3, 5), "删除了 3 / 5 条消息。");
        assert_eq!(PruneStrings::EN.arg_error, "Invalid argument.");
    }

    #[derive(Default)]
    struct Mock {
        calls: Mutex<Vec<String>>,
        history: Vec<HistoryMessage>,
        search: Vec<i64>,
        notify_error: Option<PruneError>,
    }

    impl Mock {
        fn record(&self, s: String) {
            self.calls.lock().unwrap().push(s);
        }
    }

    impl DmeBackend for Mock {
        fn forget_read_context(&self, chat_id: i64, message_id: i64) -> BoxFuture<'_, ()> {
            self.record(format!("forget {chat_id} {message_id}"));
            Box::pin(async {})
        }
        fn delete_command_message(
            &self,
            chat_id: i64,
            message_id: i64,
        ) -> BoxFuture<'_, Result<(), PruneError>> {
            self.record(format!("del_cmd {chat_id} {message_id}"));
            Box::pin(async { Ok(()) })
        }
        fn chat_history(
            &self,
            chat_id: i64,
            limit: u32,
        ) -> BoxFuture<'_, Result<Vec<HistoryMessage>, PruneError>> {
            self.record(format!("history {chat_id} {limit}"));
            let history = self.history.clone();
            Box::pin(async move { Ok(history) })
        }
        fn search_own_messages(
            &self,
            chat_id: i64,
            min_id: i64,
        ) -> BoxFuture<'_, Result<Vec<i64>, PruneError>> {
            self.record(format!("search {chat_id} {min_id}"));
            let search = self.search.clone();
            Box::pin(async move { Ok(search) })
        }
        fn delete_messages(
            &self,
            chat_id: i64,
            ids: Vec<i64>,
        ) -> BoxFuture<'_, Result<(), PruneError>> {
            self.record(format!("del {chat_id} {ids:?}"));
            Box::pin(async { Ok(()) })
        }
        fn log(&self, text: String) -> BoxFuture<'_, ()> {
            self.record(format!("log {text}"));
            Box::pin(async {})
        }
        fn send_notify(
            &self,
            chat_id: i64,
            text: String,
            _thread: Option<i64>,
        ) -> BoxFuture<'_, Result<i64, PruneError>> {
            self.record(format!("notify {chat_id} {text}"));
            let err = self.notify_error.clone();
            Box::pin(async move { err.map_or(Ok(999), Err) })
        }
        fn sleep_one_second(&self) -> BoxFuture<'_, ()> {
            self.record("sleep".into());
            Box::pin(async {})
        }
        fn delete_notification(
            &self,
            chat_id: i64,
            message_id: i64,
        ) -> BoxFuture<'_, Result<(), PruneError>> {
            self.record(format!("del_notify {chat_id} {message_id}"));
            Box::pin(async { Ok(()) })
        }
    }

    fn req(args: &[&str], reply: Option<i64>) -> DmeRequest {
        DmeRequest {
            chat_id: -1001,
            message_id: 100,
            args: args.iter().map(|s| s.to_string()).collect(),
            reply_to_message_id: reply,
            message_thread_id: None,
        }
    }

    #[test]
    fn run_dme_explicit_count_full_flow() {
        let mock = Mock {
            history: vec![
                HistoryMessage { id: 99, from_self: true },
                HistoryMessage { id: 98, from_self: false },
                HistoryMessage { id: 97, from_self: true },
            ],
            // Search re-finds 99/97 (nothing deleted yet, <100 batch)
            // plus older 50; count=3 stops after the third collect.
            search: vec![99, 97, 50],
            ..Default::default()
        };
        let out = block_on(run_dme(&mock, &req(&["3"], None), &PruneStrings::EN)).unwrap();
        assert_eq!(out, PluginOutcome::None);
        assert_eq!(
            *mock.calls.lock().unwrap(),
            vec![
                "forget -1001 100",
                "del_cmd -1001 100",
                "history -1001 100",
                "search -1001 0",
                "del -1001 [99, 97, 50]",
                "log Deleted in bulkself-sent 3 / 3 messages.",
                "notify -1001 deleted 3 / 3 messages.",
                "sleep",
                "del_notify -1001 999",
            ]
        );
    }

    #[test]
    fn run_dme_arg_error_and_notify_value_error_suppressed() {
        let mock = Mock::default();
        let out = block_on(run_dme(&mock, &req(&[], None), &PruneStrings::EN)).unwrap();
        assert_eq!(out, PluginOutcome::Edit("Invalid argument.".into()));
        // forget_read_context still ran first, as in dme.py.
        assert_eq!(*mock.calls.lock().unwrap(), vec!["forget -1001 100"]);

        let mock = Mock {
            notify_error: Some(PruneError::ValueError("nope".into())),
            ..Default::default()
        };
        let out = block_on(run_dme(&mock, &req(&["1"], None), &PruneStrings::EN)).unwrap();
        assert_eq!(out, PluginOutcome::None);

        let mock = Mock {
            notify_error: Some(PruneError::Other("boom".into())),
            ..Default::default()
        };
        assert_eq!(
            block_on(run_dme(&mock, &req(&["1"], None), &PruneStrings::EN)),
            Err(PruneError::Other("boom".into()))
        );
    }

    #[test]
    fn plugin_without_backend_validates_args() {
        let plugin = DmePlugin::new();
        let ctx = |text: &str| CommandContext {
            chat_id: -1001,
            message_id: 100,
            sender_id: 7,
            reply_to_message_id: None,
            command: parse_command(text, "-").unwrap(),
        };
        assert_eq!(
            block_on(plugin.handle(&ctx("-dme"))),
            PluginOutcome::Edit("Invalid argument.".into())
        );
        assert!(matches!(
            block_on(plugin.handle(&ctx("-dme 5"))),
            PluginOutcome::Edit(t) if t.contains("not wired")
        ));
        assert_eq!(plugin.name(), "dme");
    }
}
