//! `prune.py`: `-prune`, `-selfprune`, `-yourprune`, `-del`.
//!
//! The collectors are streaming state machines fed message-by-
//! message in the order Python's async iterators yield them
//! (newest first for history, search order for `search_messages`);
//! each returns a batch the moment Python would call
//! `delete_messages`. [`PruneStore`] is the local trait the
//! transport implements; the `run_*` executors drive a store
//! through the full Python flow and record every [`Action`].

use super::{py_int, Action, CommandSpec, Lang};

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec { name: "prune", description_key: "prune_des", parameters: None, outgoing: true, need_admin: true },
    CommandSpec { name: "selfprune", description_key: "sp_des", parameters: Some("sp_parameters"), outgoing: true, need_admin: true },
    CommandSpec { name: "yourprune", description_key: "yp_des", parameters: Some("sp_parameters"), outgoing: true, need_admin: true },
    CommandSpec { name: "del", description_key: "del_des", parameters: None, outgoing: true, need_admin: true },
];

/// Python flushes when the pending list reaches exactly this size.
pub const BATCH: usize = 100;

// ------------------------------------------------------------- trait/store

/// One message reduced to what the collectors read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PruneMsg {
    pub id: i64,
    /// `msg.reply_to_message.id`, if it replies to something.
    pub reply_to_id: Option<i64>,
    /// `msg.from_user.id`; `None` for channel/service posts.
    pub from_user_id: Option<i64>,
    /// `msg.from_user.is_self` (false when `from_user_id` is None).
    pub from_is_self: bool,
}

/// Where `-prune` reads from: discussion replies for forum topics,
/// plain chat history otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistorySource {
    ChatHistory,
    DiscussionReplies { topic_id: i64 },
}

/// Local trait for the Telegram calls prune makes. Synchronous by
/// design (pure-logic crate); the transport adapts its async
/// client. Iterators must yield in Python's order and honour
/// `limit` like pyrogram (`None` = unbounded, `search_messages`
/// default).
pub trait PruneStore {
    fn history(
        &mut self,
        chat_id: i64,
        source: HistorySource,
        limit: Option<i64>,
    ) -> Vec<PruneMsg>;
    /// `search_messages(chat_id, from_user=…, min_id=…)`;
    /// `from_user: None` means `"me"`.
    fn search(
        &mut self,
        chat_id: i64,
        from_user: Option<i64>,
        min_id: i64,
    ) -> Vec<PruneMsg>;
    fn delete_messages(&mut self, chat_id: i64, ids: &[i64]);
    /// `message.delete()` on the command message. `Err` mirrors a
    /// Python exception (yourprune suppresses it, selfprune does
    /// not — it propagates and aborts the handler).
    fn delete_command(&mut self) -> Result<(), String>;
    /// `send_prune_notify` → new message id.
    fn send_message(
        &mut self,
        chat_id: i64,
        text: &str,
        message_thread_id: Option<i64>,
    ) -> i64;
    fn delete_sent(&mut self, chat_id: i64, message_id: i64);
    /// `target.delete()` for `-del`; errors are suppressed by the
    /// caller exactly as Python's `contextlib.suppress(Exception)`.
    fn delete_target(&mut self, chat_id: i64, message_id: i64) -> Result<(), String>;
    fn log(&mut self, text: &str);
    fn sleep_secs(&mut self, secs: u64);
}

// ------------------------------------------------------------------ prune

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrunePlan {
    /// `message.id - reply.id + 1` history limit.
    pub limit: i64,
    pub source: HistorySource,
}

/// `-prune` gate: no reply → edit `not_reply`, nothing else.
pub fn plan_prune(
    lang: Lang,
    command_id: i64,
    reply_id: Option<i64>,
    topic_id: Option<i64>,
) -> Result<PrunePlan, Action> {
    let Some(reply_id) = reply_id else {
        return Err(Action::Edit(lang.get("not_reply").to_string()));
    };
    Ok(PrunePlan {
        limit: command_id - reply_id + 1,
        source: match topic_id {
            Some(topic_id) => HistorySource::DiscussionReplies { topic_id },
            None => HistorySource::ChatHistory,
        },
    })
}

/// Streaming `-prune` collector. Feed history newest-first;
/// `feed` returns a batch to delete immediately when Python
/// would. Quirk preserved: the flush check is `len == 100` after
/// appending both the message and its reply target, so a step
/// from 99 → 101 skips the flush and the batch keeps growing
/// until the final flush.
#[derive(Debug, Clone)]
pub struct PruneCollector {
    reply_id: i64,
    pending: Vec<i64>,
    pub count: i64,
    done: bool,
}

impl PruneCollector {
    pub fn new(reply_id: i64) -> Self {
        PruneCollector { reply_id, pending: Vec::new(), count: 0, done: false }
    }

    /// Returns `Some(batch)` to delete now. Once a message older
    /// than the reply target is seen, Python `break`s — later
    /// feeds are ignored.
    pub fn feed(&mut self, msg: PruneMsg) -> Option<Vec<i64>> {
        if self.done {
            return None;
        }
        if msg.id < self.reply_id {
            self.done = true;
            return None;
        }
        self.pending.push(msg.id);
        self.count += 1;
        if let Some(reply_to) = msg.reply_to_id {
            self.pending.push(reply_to);
        }
        if self.pending.len() == BATCH {
            Some(std::mem::take(&mut self.pending))
        } else {
            None
        }
    }

    pub fn is_done(&self) -> bool {
        self.done
    }

    /// Final flush (`if messages: delete_messages(...)`).
    pub fn finish(&mut self) -> Option<Vec<i64>> {
        if self.pending.is_empty() {
            None
        } else {
            Some(std::mem::take(&mut self.pending))
        }
    }
}

/// `f"{prune_hint1} {count} {prune_hint2}"` — note the spaces
/// around count here, unlike self/yourprune's log line.
pub fn prune_log_text(lang: Lang, count: i64) -> String {
    format!("{} {} {}", lang.get("prune_hint1"), count, lang.get("prune_hint2"))
}

/// `send_prune_notify` text:
/// `f"{spn_deleted} {count_buffer} / {count} {prune_hint2}"`.
pub fn prune_notify_text(lang: Lang, count_buffer: i64, count: i64) -> String {
    format!(
        "{} {} / {} {}",
        lang.get("spn_deleted"),
        count_buffer,
        count,
        lang.get("prune_hint2")
    )
}

/// Full `-prune` flow. Returns the actions performed, in order
/// (the store has already executed them; the list is for the
/// transport's bookkeeping/tests). The notification is sent,
/// slept on for 1s, then deleted — no error suppression here
/// (unlike self/yourprune).
pub fn run_prune(
    store: &mut dyn PruneStore,
    lang: Lang,
    chat_id: i64,
    command_id: i64,
    reply_id: Option<i64>,
    topic_id: Option<i64>,
    message_thread_id: Option<i64>,
) -> Vec<Action> {
    let plan = match plan_prune(lang, command_id, reply_id, topic_id) {
        Ok(plan) => plan,
        Err(action) => return vec![action],
    };
    let reply_id = reply_id.expect("plan implies reply");
    let mut actions = Vec::new();
    let mut collector = PruneCollector::new(reply_id);
    for msg in store.history(chat_id, plan.source, Some(plan.limit)) {
        if collector.is_done() {
            break;
        }
        if let Some(batch) = collector.feed(msg) {
            store.delete_messages(chat_id, &batch);
            actions.push(Action::DeleteMessages { chat_id, ids: batch });
        }
    }
    if let Some(batch) = collector.finish() {
        store.delete_messages(chat_id, &batch);
        actions.push(Action::DeleteMessages { chat_id, ids: batch });
    }
    let count = collector.count;
    let log_text = prune_log_text(lang, count);
    store.log(&log_text);
    actions.push(Action::Log(log_text));
    let notify = prune_notify_text(lang, count, count);
    let sent = store.send_message(chat_id, &notify, message_thread_id);
    actions.push(Action::SendMessage { chat_id, text: notify, message_thread_id });
    store.sleep_secs(1);
    actions.push(Action::SleepSecs(1));
    store.delete_sent(chat_id, sent);
    actions.push(Action::DeleteSentMessage { chat_id, message_id: sent });
    actions
}

// -------------------------------------------------------------- selfprune

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelfPrunePlan {
    pub count: i64,
    /// Reply target id when deriving count from a reply, else 0
    /// (Python `offset = 0`, also the `min_id` for search).
    pub offset: i64,
    /// Python deletes the command message right after parsing an
    /// explicit count (before scanning).
    pub delete_command_first: bool,
}

/// `-selfprune` argument logic, exactly:
/// - `len(parameter) != 1` and no reply → `arg_error` edit.
/// - `len(parameter) != 1` with reply → `offset = reply.id`
///   (still parses `parameter[0]` as count if any parameter is
///   present, e.g. two params + reply uses the first).
/// - parameter present → `count = int(parameter[0])`, delete
///   command; `ValueError` → `arg_error` edit.
/// - no parameter → `count = message.id - offset`.
pub fn plan_selfprune(
    lang: Lang,
    params: &[String],
    command_id: i64,
    reply_id: Option<i64>,
) -> Result<SelfPrunePlan, Action> {
    let mut offset = 0;
    if params.len() != 1 {
        match reply_id {
            None => return Err(Action::Edit(lang.get("arg_error").to_string())),
            Some(id) => offset = id,
        }
    }
    if let Some(first) = params.first() {
        match py_int(first) {
            Some(count) => Ok(SelfPrunePlan { count, offset, delete_command_first: true }),
            None => Err(Action::Edit(lang.get("arg_error").to_string())),
        }
    } else {
        Ok(SelfPrunePlan { count: command_id - offset, offset, delete_command_first: false })
    }
}

/// Two-phase `-selfprune`/`-yourprune` collector: phase 1 scans
/// the newest 100 history messages, phase 2 scans
/// `search_messages` results. Python does not dedupe between
/// phases — an id found in both is deleted (listed) twice.
/// `target_user: None` = self (`from_user.is_self`), `Some(id)` =
/// yourprune's replied-to user.
#[derive(Debug, Clone)]
pub struct FilteredPruneCollector {
    pub count: i64,
    pub offset: i64,
    target_user: Option<i64>,
    pending: Vec<i64>,
    pub count_buffer: i64,
    phase1_done: bool,
    phase2_done: bool,
}

impl FilteredPruneCollector {
    pub fn new(count: i64, offset: i64, target_user: Option<i64>) -> Self {
        FilteredPruneCollector {
            count,
            offset,
            target_user,
            pending: Vec::new(),
            count_buffer: 0,
            phase1_done: false,
            phase2_done: false,
        }
    }

    fn matches(&self, msg: &PruneMsg) -> bool {
        match self.target_user {
            None => msg.from_user_id.is_some() && msg.from_is_self,
            Some(id) => msg.from_user_id == Some(id),
        }
    }

    /// Phase 1 feed (history, limit 100). Break conditions, in
    /// Python order: quota reached at loop top; offset message
    /// reached after processing it.
    pub fn feed_history(&mut self, msg: PruneMsg) -> Option<Vec<i64>> {
        if self.phase1_done {
            return None;
        }
        if self.count_buffer == self.count {
            self.phase1_done = true;
            return None;
        }
        let mut batch = None;
        if self.matches(&msg) {
            self.pending.push(msg.id);
            self.count_buffer += 1;
            if self.pending.len() == BATCH {
                batch = Some(std::mem::take(&mut self.pending));
            }
        }
        if self.offset != 0 && msg.id == self.offset {
            self.phase1_done = true;
        }
        batch
    }

    /// Phase 2 feed (search results; every result counts — the
    /// search itself filtered by author). Selfprune breaks on the
    /// offset message after counting it; yourprune has no offset
    /// (0) so that check never fires there.
    pub fn feed_search(&mut self, msg: PruneMsg) -> Option<Vec<i64>> {
        if self.phase2_done {
            return None;
        }
        if self.count_buffer == self.count {
            self.phase2_done = true;
            return None;
        }
        self.pending.push(msg.id);
        self.count_buffer += 1;
        let batch = if self.pending.len() == BATCH {
            Some(std::mem::take(&mut self.pending))
        } else {
            None
        };
        if self.offset != 0 && msg.id == self.offset {
            self.phase2_done = true;
        }
        batch
    }

    pub fn finish(&mut self) -> Option<Vec<i64>> {
        if self.pending.is_empty() {
            None
        } else {
            Some(std::mem::take(&mut self.pending))
        }
    }
}

/// `f"{prune_hint1}{sp_hint} {count_buffer} / {count} {prune_hint2}"`
/// (no space between hint1 and sp/yp hint — Python quirk).
pub fn filtered_prune_log_text(
    lang: Lang,
    hint_key: &'static str,
    count_buffer: i64,
    count: i64,
) -> String {
    format!(
        "{}{} {} / {} {}",
        lang.get("prune_hint1"),
        lang.get(hint_key),
        count_buffer,
        count,
        lang.get("prune_hint2")
    )
}

fn run_filtered(
    store: &mut dyn PruneStore,
    lang: Lang,
    chat_id: i64,
    message_thread_id: Option<i64>,
    hint_key: &'static str,
    collector: &mut FilteredPruneCollector,
    search_from_user: Option<i64>,
    actions: &mut Vec<Action>,
) {
    for msg in store.history(chat_id, HistorySource::ChatHistory, Some(100)) {
        if let Some(batch) = collector.feed_history(msg) {
            store.delete_messages(chat_id, &batch);
            actions.push(Action::DeleteMessages { chat_id, ids: batch });
        }
    }
    for msg in store.search(chat_id, search_from_user, collector.offset) {
        if let Some(batch) = collector.feed_search(msg) {
            store.delete_messages(chat_id, &batch);
            actions.push(Action::DeleteMessages { chat_id, ids: batch });
        }
    }
    if let Some(batch) = collector.finish() {
        store.delete_messages(chat_id, &batch);
        actions.push(Action::DeleteMessages { chat_id, ids: batch });
    }
    let log_text =
        filtered_prune_log_text(lang, hint_key, collector.count_buffer, collector.count);
    store.log(&log_text);
    actions.push(Action::Log(log_text));
    // with contextlib.suppress(ValueError): notify, sleep 1, delete.
    // The store trait cannot raise ValueError; transport maps its
    // equivalent failure to skipping this block.
    let notify = prune_notify_text(lang, collector.count_buffer, collector.count);
    let sent = store.send_message(chat_id, &notify, message_thread_id);
    actions.push(Action::SendMessage { chat_id, text: notify, message_thread_id });
    store.sleep_secs(1);
    actions.push(Action::SleepSecs(1));
    store.delete_sent(chat_id, sent);
    actions.push(Action::DeleteSentMessage { chat_id, message_id: sent });
}

/// Full `-selfprune` flow. If deleting the command message fails,
/// Python propagates the exception and the handler aborts —
/// modelled as returning the actions so far plus the error.
pub fn run_selfprune(
    store: &mut dyn PruneStore,
    lang: Lang,
    chat_id: i64,
    params: &[String],
    command_id: i64,
    reply_id: Option<i64>,
    message_thread_id: Option<i64>,
) -> Result<Vec<Action>, String> {
    let plan = match plan_selfprune(lang, params, command_id, reply_id) {
        Ok(plan) => plan,
        Err(action) => return Ok(vec![action]),
    };
    let mut actions = Vec::new();
    if plan.delete_command_first {
        store.delete_command()?;
        actions.push(Action::DeleteCommand);
    }
    let mut collector = FilteredPruneCollector::new(plan.count, plan.offset, None);
    run_filtered(
        store, lang, chat_id, message_thread_id, "sp_hint",
        &mut collector, None, &mut actions,
    );
    Ok(actions)
}

// -------------------------------------------------------------- yourprune

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct YourPrunePlan {
    pub count: i64,
    pub target_user_id: i64,
}

/// `-yourprune` gates, in Python order: no reply → `not_reply`;
/// reply without `from_user` → `not_reply`; `len(parameter) != 1`
/// → `arg_error`; non-integer count → `arg_error`. On success the
/// command message is deleted, with any exception from that
/// delete suppressed (`except Exception: pass`).
pub fn plan_yourprune(
    lang: Lang,
    params: &[String],
    reply_from_user_id: Option<Option<i64>>,
) -> Result<YourPrunePlan, Action> {
    let target_user_id = match reply_from_user_id {
        None => return Err(Action::Edit(lang.get("not_reply").to_string())),
        Some(None) => return Err(Action::Edit(lang.get("not_reply").to_string())),
        Some(Some(id)) => id,
    };
    if params.len() != 1 {
        return Err(Action::Edit(lang.get("arg_error").to_string()));
    }
    match py_int(&params[0]) {
        Some(count) => Ok(YourPrunePlan { count, target_user_id }),
        None => Err(Action::Edit(lang.get("arg_error").to_string())),
    }
}

/// Full `-yourprune` flow (command-delete errors suppressed).
pub fn run_yourprune(
    store: &mut dyn PruneStore,
    lang: Lang,
    chat_id: i64,
    params: &[String],
    reply_from_user_id: Option<Option<i64>>,
    message_thread_id: Option<i64>,
) -> Vec<Action> {
    let plan = match plan_yourprune(lang, params, reply_from_user_id) {
        Ok(plan) => plan,
        Err(action) => return vec![action],
    };
    let mut actions = Vec::new();
    let _ = store.delete_command(); // suppressed, as in Python
    actions.push(Action::DeleteCommand);
    let mut collector =
        FilteredPruneCollector::new(plan.count, 0, Some(plan.target_user_id));
    run_filtered(
        store, lang, chat_id, message_thread_id, "yp_hint",
        &mut collector, Some(plan.target_user_id), &mut actions,
    );
    actions
}

// -------------------------------------------------------------------- del

/// `-del`: with a reply, delete target (errors suppressed), delete
/// command, log; without, just delete the command silently.
pub fn run_del(
    store: &mut dyn PruneStore,
    lang: Lang,
    chat_id: i64,
    reply_id: Option<i64>,
) -> Vec<Action> {
    let mut actions = Vec::new();
    if let Some(target_id) = reply_id {
        let _ = store.delete_target(chat_id, target_id);
        actions.push(Action::DeleteMessage { chat_id, message_id: target_id });
        let _ = store.delete_command();
        actions.push(Action::DeleteCommand);
        let text = lang.get("del_notification").to_string();
        store.log(&text);
        actions.push(Action::Log(text));
    } else {
        let _ = store.delete_command();
        actions.push(Action::DeleteCommand);
    }
    actions
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(id: i64) -> PruneMsg {
        PruneMsg { id, reply_to_id: None, from_user_id: Some(1), from_is_self: true }
    }

    #[derive(Default)]
    struct MockStore {
        history: Vec<PruneMsg>,
        search: Vec<PruneMsg>,
        deleted: Vec<Vec<i64>>,
        logs: Vec<String>,
        command_delete_fails: bool,
        next_sent: i64,
    }

    impl PruneStore for MockStore {
        fn history(&mut self, _c: i64, _s: HistorySource, limit: Option<i64>) -> Vec<PruneMsg> {
            let n = limit.map(|l| l.max(0) as usize).unwrap_or(usize::MAX);
            self.history.iter().take(n).copied().collect()
        }
        fn search(&mut self, _c: i64, _u: Option<i64>, _m: i64) -> Vec<PruneMsg> {
            self.search.clone()
        }
        fn delete_messages(&mut self, _c: i64, ids: &[i64]) {
            self.deleted.push(ids.to_vec());
        }
        fn delete_command(&mut self) -> Result<(), String> {
            if self.command_delete_fails {
                Err("boom".into())
            } else {
                Ok(())
            }
        }
        fn send_message(&mut self, _c: i64, _t: &str, _th: Option<i64>) -> i64 {
            self.next_sent += 1;
            9000 + self.next_sent
        }
        fn delete_sent(&mut self, _c: i64, _m: i64) {}
        fn delete_target(&mut self, _c: i64, _m: i64) -> Result<(), String> {
            Ok(())
        }
        fn log(&mut self, text: &str) {
            self.logs.push(text.to_string());
        }
        fn sleep_secs(&mut self, _s: u64) {}
    }

    #[test]
    fn prune_plan_and_collector() {
        let lang = Lang::zh_cn();
        assert_eq!(
            plan_prune(lang, 10, None, None),
            Err(Action::Edit("出错了呜呜呜 ~ 您好像没有回复一条消息。".into()))
        );
        assert_eq!(
            plan_prune(lang, 110, Some(100), Some(7)).unwrap(),
            PrunePlan { limit: 11, source: HistorySource::DiscussionReplies { topic_id: 7 } }
        );
        let mut c = PruneCollector::new(100);
        assert_eq!(c.feed(msg(102)), None);
        assert_eq!(
            c.feed(PruneMsg { reply_to_id: Some(50), ..msg(101) }),
            None
        );
        assert_eq!(c.feed(msg(100)), None);
        assert_eq!(c.feed(msg(99)), None); // break
        assert!(c.is_done());
        assert_eq!(c.count, 3);
        // Reply target 50 is included even though < reply_id.
        assert_eq!(c.finish(), Some(vec![102, 101, 50, 100]));
    }

    #[test]
    fn prune_batch_flush_quirk() {
        // 99 pending, then a message with a reply target jumps to
        // 101: ==100 check missed, no flush until finish.
        let mut c = PruneCollector::new(1);
        for id in (3..=101).rev() {
            assert_eq!(c.feed(msg(id)), None);
        }
        assert_eq!(
            c.feed(PruneMsg { reply_to_id: Some(1), ..msg(2) }),
            None
        );
        assert_eq!(c.finish().unwrap().len(), 101);
        // Exactly 100 without reply targets flushes mid-stream.
        let mut c = PruneCollector::new(1);
        let mut flushed = None;
        for id in (1..=100).rev() {
            flushed = c.feed(msg(id)).or(flushed);
        }
        assert_eq!(flushed.unwrap().len(), 100);
        assert_eq!(c.finish(), None);
    }

    #[test]
    fn run_prune_flow() {
        let mut store = MockStore {
            history: vec![msg(105), msg(104), msg(103)],
            ..Default::default()
        };
        let actions = run_prune(&mut store, Lang::zh_cn(), -1, 105, Some(103), None, None);
        assert_eq!(store.deleted, vec![vec![105, 104, 103]]);
        assert_eq!(store.logs, vec!["批量删除了 3 条消息。"]);
        assert!(actions.contains(&Action::SendMessage {
            chat_id: -1,
            text: "删除了 3 / 3 条消息。".into(),
            message_thread_id: None,
        }));
        assert_eq!(actions.last(), Some(&Action::DeleteSentMessage { chat_id: -1, message_id: 9001 }));
    }

    #[test]
    fn selfprune_plans() {
        let lang = Lang::zh_cn();
        let p = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // No params, no reply → arg_error.
        assert!(plan_selfprune(lang, &p(&[]), 100, None).is_err());
        // Explicit count.
        assert_eq!(
            plan_selfprune(lang, &p(&["5"]), 100, None).unwrap(),
            SelfPrunePlan { count: 5, offset: 0, delete_command_first: true }
        );
        // Reply-derived count.
        assert_eq!(
            plan_selfprune(lang, &p(&[]), 100, Some(90)).unwrap(),
            SelfPrunePlan { count: 10, offset: 90, delete_command_first: false }
        );
        // Two params + reply: offset set, count from first param.
        assert_eq!(
            plan_selfprune(lang, &p(&["3", "x"]), 100, Some(90)).unwrap(),
            SelfPrunePlan { count: 3, offset: 90, delete_command_first: true }
        );
        // Non-integer.
        assert!(plan_selfprune(lang, &p(&["abc"]), 100, None).is_err());
    }

    #[test]
    fn selfprune_two_phase_no_dedupe() {
        let mut store = MockStore {
            history: vec![
                msg(100),
                PruneMsg { from_user_id: Some(2), from_is_self: false, ..msg(99) },
                msg(98),
            ],
            // Search re-yields 98: Python deletes it twice.
            search: vec![msg(98), msg(97)],
            ..Default::default()
        };
        let actions = run_selfprune(
            &mut store, Lang::zh_cn(), -1, &["4".to_string()], 100, None, None,
        )
        .unwrap();
        assert_eq!(store.deleted, vec![vec![100, 98, 98, 97]]);
        assert_eq!(store.logs, vec!["批量删除了自行发送的 4 / 4 条消息。"]);
        assert_eq!(actions[0], Action::DeleteCommand);
    }

    #[test]
    fn selfprune_offset_break_and_command_delete_error() {
        // Offset message stops phase 1 and phase 2 after counting.
        let mut c = FilteredPruneCollector::new(10, 98, None);
        c.feed_history(msg(100));
        c.feed_history(msg(99));
        c.feed_history(msg(98));
        c.feed_history(msg(97)); // ignored, phase done
        c.feed_search(msg(98));
        c.feed_search(msg(96)); // ignored
        assert_eq!(c.count_buffer, 4);
        assert_eq!(c.finish(), Some(vec![100, 99, 98, 98]));

        let mut store = MockStore { command_delete_fails: true, ..Default::default() };
        assert!(run_selfprune(
            &mut store, Lang::zh_cn(), -1, &["1".to_string()], 100, None, None
        )
        .is_err());
    }

    #[test]
    fn yourprune_gates_and_flow() {
        let lang = Lang::zh_cn();
        let p = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            plan_yourprune(lang, &p(&["5"]), None),
            Err(Action::Edit(lang.get("not_reply").into()))
        );
        assert_eq!(
            plan_yourprune(lang, &p(&["5"]), Some(None)),
            Err(Action::Edit(lang.get("not_reply").into()))
        );
        assert_eq!(
            plan_yourprune(lang, &p(&[]), Some(Some(7))),
            Err(Action::Edit(lang.get("arg_error").into()))
        );
        assert!(plan_yourprune(lang, &p(&["x"]), Some(Some(7))).is_err());

        let mut store = MockStore {
            history: vec![
                PruneMsg { from_user_id: Some(7), from_is_self: false, ..msg(50) },
                msg(49),
            ],
            search: vec![PruneMsg { from_user_id: Some(7), from_is_self: false, ..msg(48) }],
            command_delete_fails: true, // suppressed for yourprune
            ..Default::default()
        };
        run_yourprune(&mut store, lang, -1, &p(&["2"]), Some(Some(7)), None);
        assert_eq!(store.deleted, vec![vec![50, 48]]);
        assert_eq!(store.logs, vec!["批量删除了回复用户所发送的 2 / 2 条消息。"]);
    }

    #[test]
    fn del_flow() {
        let mut store = MockStore::default();
        let actions = run_del(&mut store, Lang::zh_cn(), -1, Some(42));
        assert_eq!(
            actions,
            vec![
                Action::DeleteMessage { chat_id: -1, message_id: 42 },
                Action::DeleteCommand,
                Action::Log("删除了一条消息。".into()),
            ]
        );
        let actions = run_del(&mut store, Lang::zh_cn(), -1, None);
        assert_eq!(actions, vec![Action::DeleteCommand]);
    }
}
