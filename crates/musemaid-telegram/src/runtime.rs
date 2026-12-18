//! Transport runtime: grammers updates -> command dispatch ->
//! handler execution -> result actions.
//!
//! Semantics mirror Python MuseMaid's `listener.py`:
//! - Own messages trigger commands with the configured prefix
//!   (`~` for Rust; the Python instance uses `-`, so dual-run does
//!   not double-trigger).
//! - Sudo users trigger with the sudo prefix. Python uses `/`;
//!   the default here is also `~` so the still-running Python
//!   instance does not also answer sudo commands during dual-run.
//!   Set `--sudo-prefix /` after cutover for Python parity.
//! - `need_admin` does not gate the owner; it only changes the
//!   sudo permission name (`plugins_root.*` / `system.*` instead
//!   of `plugins.*` / `modules.*`), exactly like
//!   `get_permission_name` in Python.
//! - Via-bot and forwarded messages never trigger commands.
//! - Edited messages re-trigger (Python registers an
//!   EditedMessageHandler unless `ignore_edited`), with an
//!   in-flight `(chat, message)` dedup set like `read_context`.
//!
//! This module never logs in: it requires an already-authorized
//! session file (created by the `login` binary, distinct from the
//! Pyrogram session) and fails with instructions otherwise.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use grammers_client::media::Media;
use grammers_client::message::{InputMessage, InputRichMessage, Message};
use grammers_client::peer::Peer;
use grammers_client::sender::{ConnectionParams, UpdatesConfiguration};
use grammers_client::tl;
use grammers_client::update::Update;
use grammers_client::{Client, SenderPool};
use grammers_session::storages::SqliteSession;
use grammers_session::types::{PeerId, PeerKind, PeerRef};

use musemaid_core::command::parse_command;
use musemaid_core::plugin::{BoxFuture, CommandContext, Plugin, PluginOutcome};
use musemaid_core::{Config, ParsedCommand, ProxyKind};

use crate::login::check_session_path;
use crate::proxy_bridge::{start_bridge, BridgeHandle, UpstreamProxy};

/// Default Rust command prefix (Python instance: `-`).
pub const DEFAULT_PREFIX: &str = "-";
/// Default session file; deliberately not `musemaid.session`.
pub const DEFAULT_SESSION_PATH: &str = "musemaid.session";
/// Muse VM egress proxy (HTTP CONNECT) used when no proxy is
/// configured but the environment points at it.
pub const EGRESS_PROXY_ADDR: &str = "hatch-egress-proxy:3128";

// ------------------------------------------------------------------
// Command metadata / registry
// ------------------------------------------------------------------

/// Listener metadata for one command, mirroring the Python
/// `@listener(...)` decorator arguments that affect dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandMeta {
    pub name: &'static str,
    pub description: String,
    pub parameters: String,
    /// Python `need_admin`: sudo permission root only (see module
    /// docs); the owner is never gated.
    pub need_admin: bool,
    /// Python `is_plugin` (false for built-in modules).
    pub is_plugin: bool,
    pub groups_only: bool,
    pub privates_only: bool,
    /// Cut/stub command: still answers with a removal notice,
    /// but excluded from -help listings.
    pub hidden: bool,
}

impl CommandMeta {
    pub fn new(name: &'static str, description: impl Into<String>) -> Self {
        Self {
            name,
            description: description.into(),
            parameters: String::new(),
            need_admin: false,
            is_plugin: true,
            groups_only: false,
            privates_only: false,
            hidden: false,
        }
    }

    pub fn parameters(mut self, parameters: impl Into<String>) -> Self {
        self.parameters = parameters.into();
        self
    }

    pub fn need_admin(mut self, need_admin: bool) -> Self {
        self.need_admin = need_admin;
        self
    }

    /// Built-in module (`is_plugin=False` in Python).
    pub fn builtin(mut self) -> Self {
        self.is_plugin = false;
        self
    }

    pub fn groups_only(mut self, groups_only: bool) -> Self {
        self.groups_only = groups_only;
        self
    }

    pub fn privates_only(mut self, privates_only: bool) -> Self {
        self.privates_only = privates_only;
        self
    }

    pub fn hidden(mut self) -> Self {
        self.hidden = true;
        self
    }

    /// Python `get_permission_name(is_plugin, need_admin, command)`.
    pub fn permission_name(&self) -> String {
        permission_name(self.is_plugin, self.need_admin, self.name)
    }
}

/// Python `musemaid.utils.listener.get_permission_name`.
pub fn permission_name(is_plugin: bool, need_admin: bool, command: &str) -> String {
    match (is_plugin, need_admin) {
        (true, true) => format!("plugins_root.{command}"),
        (true, false) => format!("plugins.{command}"),
        (false, true) => format!("system.{command}"),
        (false, false) => format!("modules.{command}"),
    }
}

/// One command invocation: everything a handler may need about the
/// triggering message, pre-resolved by the transport so handlers
/// do not each re-fetch the reply / sender.
#[derive(Debug, Clone)]
pub struct Invocation {
    /// Bot-API style chat id (negative for groups/channels).
    pub chat_id: i64,
    pub chat_peer: PeerRef,
    pub chat_kind: ChatKind,
    pub chat_title: Option<String>,
    pub chat_username: Option<String>,
    /// Chat has protected content (`noforwards`); best-effort —
    /// grammers does not surface it on every peer type.
    pub chat_protected: bool,
    pub message_id: i32,
    /// Bot-API style sender id (user id, or chat id for
    /// sender_chat / anonymous admin).
    pub sender_id: i64,
    pub sender_peer: Option<PeerRef>,
    pub sender_first_name: Option<String>,
    pub sender_last_name: Option<String>,
    pub sender_username: Option<String>,
    pub sender_is_bot: bool,
    pub is_group_chat: bool,
    /// Triggered by the account owner.
    pub is_self: bool,
    /// Triggered by a sudo user/chat (not the owner).
    pub via_sudo: bool,
    /// Admitted only by public-sum allowlist (caps apply).
    pub public_sum: bool,
    pub self_id: i64,
    pub reply_to_message_id: Option<i32>,
    pub reply: Option<ReplySnapshot>,
    /// Forum topic id of the command message, if any.
    pub thread_id: Option<i32>,
    pub command: ParsedCommand,
    /// Prefix that matched (`~` own / sudo prefix).
    pub prefix: String,
}

impl Invocation {
    pub fn is_private(&self) -> bool {
        self.chat_id > 0
    }

    /// Transport-agnostic context for `musemaid-core` plugins.
    pub fn to_core_context(&self) -> CommandContext {
        CommandContext {
            chat_id: self.chat_id,
            message_id: self.message_id as i64,
            sender_id: self.sender_id,
            reply_to_message_id: self.reply_to_message_id.map(|id| id as i64),
            command: self.command.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatKind {
    Private,
    Bot,
    Group,
    Supergroup,
    Channel,
    Other,
}

/// The replied-to message, reduced to what handlers read.
#[derive(Debug, Clone)]
pub struct ReplySnapshot {
    pub message_id: i32,
    pub sender_id: Option<i64>,
    pub sender_peer: Option<PeerRef>,
    /// Sender is a chat (anonymous admin / channel post), not a user.
    pub sender_is_chat: bool,
    pub sender_first_name: Option<String>,
    pub sender_last_name: Option<String>,
    pub sender_username: Option<String>,
    pub sender_is_bot: bool,
    pub sender_dc: Option<u8>,
    pub sender_chat_title: Option<String>,
    pub text: String,
    /// `(offset, length)` in UTF-16 code units, Telegram order.
    pub entities: Vec<(usize, usize)>,
    pub media: Option<MediaSnapshot>,
    pub forward: Option<ForwardSnapshot>,
    pub thread_id: Option<i32>,
    pub date_unix: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaSnapshot {
    Photo,
    Document {
        mime_type: Option<String>,
        file_name: Option<String>,
        is_animated: bool,
    },
    Sticker,
    Contact,
    Poll,
    Geo,
    Dice,
    Venue,
    WebPage,
    Other,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ForwardSnapshot {
    pub from_user_id: Option<i64>,
    pub from_chat_id: Option<i64>,
    pub from_chat_title: Option<String>,
    pub from_chat_username: Option<String>,
    pub sender_name: Option<String>,
    pub from_message_id: Option<i32>,
}

// ------------------------------------------------------------------
// Result actions
// ------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseMode {
    Markdown,
    Html,
    Plain,
}

/// Side effects a handler asks the transport to perform, in order.
/// `Edit*` targets the command message; when the command came
/// from a sudo user the message is not ours to edit, so edits
/// become replies instead (Python `edit_delete` does the same;
/// plain `message.edit` would simply fail there).
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Edit(String),
    EditMode {
        text: String,
        parse_mode: ParseMode,
        link_preview: bool,
    },
    /// Edit with pre-built entities (sum fallback path).
    EditEntities {
        text: String,
        entities: Vec<tl::enums::MessageEntity>,
    },
    /// Rich-message edit from HTML (sum rich path). Direct TL
    /// invoke: grammers' `edit_message` drops `rich_message`.
    EditRichHtml(String),
    /// Python `edit_delete`: edit, wait, delete (own messages);
    /// for sudo, reply then delete the reply.
    EditDelete(String),
    /// Send a new message in the command chat.
    Reply(String),
    Send {
        chat_id: i64,
        text: String,
        reply_to_message_id: Option<i32>,
        /// Forum topic / message thread to send into (Python
        /// `message_thread_id`); `None` or `Some(1)` (General)
        /// sends as a plain supergroup message.
        message_thread_id: Option<i32>,
    },
    /// Delete the command message (no-op for sudo commands).
    DeleteCommand,
    DeleteMessages {
        chat_id: i64,
        ids: Vec<i32>,
    },
    /// Delete a message sent earlier in this action list
    /// (`message_id == 0` = the most recent send; prune notify).
    DeleteSentMessage {
        chat_id: i64,
        message_id: i32,
    },
    SendPhoto {
        chat_id: i64,
        photo_path: PathBuf,
        caption: String,
        reply_to_message_id: Option<i32>,
    },
    SendDocument {
        chat_id: i64,
        file_path: PathBuf,
        caption: String,
        reply_to_message_id: Option<i32>,
    },
    /// Query an inline bot and send its first result into the
    /// command chat (sum rich delivery via the inline bot).
    /// grammers' `InlineResult::send` has no reply-to, so the
    /// result is sent unthreaded.
    InlineResult {
        bot_username: String,
        query: String,
    },
    Forward {
        from_chat_id: i64,
        message_id: i32,
        to_chat_id: i64,
        /// Forum topic to forward into (`top_msg_id`).
        message_thread_id: Option<i32>,
    },
    ForwardToLog {
        message_id: i32,
    },
    /// Copy a message (text + media) within/between chats.
    Copy {
        from_chat_id: i64,
        message_id: i32,
        to_chat_id: i64,
        /// Forum topic to copy into.
        message_thread_id: Option<i32>,
    },
    /// `log(text)` to the configured log chat; no-op when unset.
    Log(String),
    MarkRead {
        chat_id: i64,
    },
    SleepSecs(u64),
    RemoveFile(PathBuf),
    /// Registry reload request; the Rust binary has no hot reload
    /// (user decision), so this only logs. `-reload` itself is
    /// stubbed in the binary with a restart hint.
    ReloadAll,
    /// Exit the process after the preceding actions flush
    /// (`-restart`; a supervisor is expected to relaunch).
    RestartProcess,
}

impl Action {
    pub fn edit(text: impl Into<String>) -> Self {
        Action::Edit(text.into())
    }
}

/// Pending `-restart` completion edit, persisted before exit and
/// consumed on the next startup. Mirrors Python `process_exit`:
/// the shutdown hook stores `exit_msg {cid, mid}` in sqlite; the
/// startup hook fetches that message and edits it to
/// `original + "\n\n> MuseMaid-Rust 重启完成。"`, then deletes
/// the record. The original text is stored too so the edit still
/// works when the message cannot be fetched after restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestartPending {
    pub chat_id: i64,
    pub message_id: i32,
    pub text: String,
    /// Completion line language (user's ~lang setting).
    pub en: bool,
}

impl RestartPending {
    /// File format: `chat_id message_id en|zh\n<original text>`.
    /// Two-field records (pre-i18n) parse as zh.
    pub fn serialize(&self) -> String {
        format!(
            "{} {} {}\n{}",
            self.chat_id,
            self.message_id,
            if self.en { "en" } else { "zh" },
            self.text
        )
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let (head, text) = raw.split_once('\n')?;
        let mut parts = head.split_whitespace();
        let chat_id: i64 = parts.next()?.parse().ok()?;
        let message_id: i32 = parts.next()?.parse().ok()?;
        if chat_id == 0 || message_id == 0 {
            return None;
        }
        let en = parts.next() == Some("en");
        Some(Self { chat_id, message_id, text: text.to_string(), en })
    }
}

/// Python startup-hook edit text (`restart_complete` lang line).
pub fn restart_complete_text(original: &str) -> String {
    restart_complete_text_lang(original, false)
}

pub fn restart_complete_text_lang(original: &str, en: bool) -> String {
    // `-update` edits its message to "Updated to vX. Restarting…"
    // before exiting; the final confirmation replaces the
    // in-progress suffix instead of appending below it, so the
    // message does not read as still restarting forever.
    for suffix in ["Restarting…", "Restarting..."] {
        if let Some(head) = original.trim_end().strip_suffix(suffix) {
            return format!(
                "{}{}",
                head,
                if en { "Restart complete." } else { "重启完成。" }
            );
        }
    }
    if en {
        format!("{original}\n\n> MuseMaid-Rust has been restarted.")
    } else {
        format!("{original}\n\n> MuseMaid-Rust 重启完成。")
    }
}

/// Write the pending record atomically (tmp + rename) so a crash
/// mid-write cannot leave a half record for the next startup.
pub fn write_restart_pending(
    path: &std::path::Path,
    pending: &RestartPending,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, pending.serialize())?;
    std::fs::rename(&tmp, path)
}

/// Read and delete the pending record (Python deletes `exit_msg`
/// after the startup edit attempt, success or failure).
pub fn take_restart_pending(path: &std::path::Path) -> Option<RestartPending> {
    let raw = std::fs::read_to_string(path).ok()?;
    let _ = std::fs::remove_file(path);
    RestartPending::parse(&raw)
}

/// Read the pending record without deleting it. Startup keeps
/// the record until the completion edit actually succeeds, so a
/// transient Telegram failure right after restart does not lose
/// the final confirmation.
pub fn read_restart_pending(
    path: &std::path::Path,
) -> Option<(String, RestartPending)> {
    let raw = std::fs::read_to_string(path).ok()?;
    let pending = RestartPending::parse(&raw)?;
    Some((raw, pending))
}

/// A command handler. Receives the invocation plus a [`Transport`]
/// for direct Telegram calls (history fetch, participants, …)
/// that do not fit the action list; returns actions to execute.
pub trait CommandHandler: Send + Sync {
    fn handle<'a>(
        &'a self,
        inv: &'a Invocation,
        transport: &'a Transport,
    ) -> BoxFuture<'a, Vec<Action>>;
}

/// Adapter: run a `musemaid-core` [`Plugin`] and map its outcome.
/// `Edit`/`Reply`/`None` are all the core outcome can express;
/// handlers needing photo/inline/delete implement
/// [`CommandHandler`] directly.
pub struct PluginAdapter(pub Arc<dyn Plugin>);

impl CommandHandler for PluginAdapter {
    fn handle<'a>(
        &'a self,
        inv: &'a Invocation,
        _transport: &'a Transport,
    ) -> BoxFuture<'a, Vec<Action>> {
        let plugin = Arc::clone(&self.0);
        let ctx = inv.to_core_context();
        Box::pin(async move {
            match plugin.handle(&ctx).await {
                PluginOutcome::Edit(text) => vec![Action::Edit(text)],
                PluginOutcome::Reply(text) => vec![Action::Reply(text)],
                PluginOutcome::None => Vec::new(),
            }
        })
    }
}

/// Closure handler for adapters defined in the binary.
pub struct FnHandler<F>(pub F);

impl<F> CommandHandler for FnHandler<F>
where
    F: for<'a> Fn(&'a Invocation, &'a Transport) -> BoxFuture<'a, Vec<Action>>
        + Send
        + Sync,
{
    fn handle<'a>(
        &'a self,
        inv: &'a Invocation,
        transport: &'a Transport,
    ) -> BoxFuture<'a, Vec<Action>> {
        (self.0)(inv, transport)
    }
}

pub struct CommandEntry {
    pub meta: CommandMeta,
    pub handler: Arc<dyn CommandHandler>,
}

/// Command registry for the transport. Duplicate registration
/// panics, like `musemaid_core::Registry` — a startup programming
/// error, not something to shadow silently.
#[derive(Default)]
pub struct CommandRegistry {
    entries: HashMap<&'static str, Arc<CommandEntry>>,
}

impl CommandRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, meta: CommandMeta, handler: Arc<dyn CommandHandler>) {
        let name = meta.name;
        assert!(
            self.entries
                .insert(name, Arc::new(CommandEntry { meta, handler }))
                .is_none(),
            "duplicate command registered: {name}"
        );
    }

    pub fn register_plugin(&mut self, meta: CommandMeta, plugin: Arc<dyn Plugin>) {
        self.register(meta, Arc::new(PluginAdapter(plugin)));
    }

    pub fn get(&self, name: &str) -> Option<Arc<CommandEntry>> {
        self.entries.get(name).map(Arc::clone)
    }

    pub fn contains(&self, name: &str) -> bool {
        self.entries.contains_key(name)
    }

    /// All entries, sorted by command name (help output).
    pub fn entries(&self) -> Vec<Arc<CommandEntry>> {
        let mut entries: Vec<Arc<CommandEntry>> =
            self.entries.values().map(Arc::clone).collect();
        entries.sort_by(|a, b| a.meta.name.cmp(b.meta.name));
        entries
    }

    pub fn command_names(&self) -> Vec<&'static str> {
        self.entries().iter().map(|e| e.meta.name).collect()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

// ------------------------------------------------------------------
// Sudo authorization
// ------------------------------------------------------------------

/// Sudo gate, implemented by the binary over the builtins
/// permission engine (`builtins_a::sudo::PermissionEngine` +
/// store). Mirrors Python `sudo_filter`: sudo mode must be on,
/// and the sender (else the chat) must be in the sudo list and
/// hold `permission`.
pub trait SudoAuthorizer: Send + Sync {
    fn authorize(&self, sender_id: i64, chat_id: i64, permission: &str) -> bool;
}

/// No sudo users at all (owner-only operation).
pub struct NoSudo;

impl SudoAuthorizer for NoSudo {
    fn authorize(&self, _sender_id: i64, _chat_id: i64, _permission: &str) -> bool {
        false
    }
}

// ------------------------------------------------------------------
// Dispatch gate (pure, unit-tested)
// ------------------------------------------------------------------

/// Message facts the gate needs, decoupled from grammers types.
#[derive(Debug, Clone, Copy)]
pub struct MessageFacts<'a> {
    pub text: &'a str,
    pub chat_id: i64,
    pub chat_title: Option<&'a str>,
    pub sender_id: i64,
    pub sender_is_bot: bool,
    pub is_group_chat: bool,
    pub is_self: bool,
    pub via_bot: bool,
    pub forwarded: bool,
    pub edited: bool,
}

/// Chats where any non-bot member may trigger `-sum` (and only
/// `-sum`), without sudo. From config `sum_public_chat_ids` /
/// `sum_public_chat_titles`; empty = feature off. The summary
/// is still produced and posted by the owner account (inline
/// bot stays owner-only), so members gain no other access.
#[derive(Debug, Clone, Default)]
pub struct PublicSumPolicy {
    pub chat_ids: Vec<i64>,
    pub chat_titles: Vec<String>,
    /// Title allowlist not yet resolved against the dialog list
    /// (warm-up still running concurrently with the update
    /// loop). Title matching stays off until warm-up resolves
    /// it, so an ambiguous title cannot admit a same-titled
    /// group during the warm-up window; pinned `chat_ids`
    /// match immediately regardless.
    pub titles_pending: bool,
}

impl PublicSumPolicy {
    fn allows(&self, facts: &MessageFacts<'_>, command_name: &str) -> bool {
        command_name == "sum"
            && facts.chat_id < 0
            && facts.is_group_chat
            && facts.sender_id > 0
            && !facts.sender_is_bot
            && !facts.edited
            && (self.chat_ids.contains(&facts.chat_id)
                || (!self.titles_pending
                    && facts
                        .chat_title
                        .map_or(false, |t| self.chat_titles.iter().any(|x| x == t))))
    }
}

/// Loose `-sum` shape check for diagnostics only (never gates
/// execution): trimmed text, either command prefix, then
/// case-insensitive `sum` as a whole word. Catches triggers the
/// strict gate would drop (leading space, `-SUM`, sudo prefix)
/// so a missed trigger always leaves a log line.
pub fn looks_like_sum(text: &str, prefix: &str, sudo_prefix: &str) -> bool {
    let text = text.trim_start();
    let rest = [prefix, sudo_prefix]
        .iter()
        .filter(|p| !p.is_empty())
        .find_map(|p| text.strip_prefix(p));
    let Some(rest) = rest else { return false };
    let rest = rest.trim_start();
    if !rest.as_bytes().get(..3).map_or(false, |b| b.eq_ignore_ascii_case(b"sum")) {
        return false;
    }
    // Whole word: `-summary` is some other command, not a
    // missed `-sum`.
    rest[3..]
        .chars()
        .next()
        .map_or(true, |c| !(c.is_ascii_alphanumeric() || c == '_'))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateDecision {
    Run {
        command: ParsedCommand,
        via_sudo: bool,
        /// Non-owner admitted only by the public-sum allowlist
        /// (not sudo): handler applies caps + rate limits.
        public_sum: bool,
    },
    Ignore(&'static str),
}

/// Decide whether a message triggers a command, and which.
/// `resolve_alias` maps an alias to its target command name
/// (Python `alias_command`); the parsed command name is rewritten
/// to the target before lookup, arguments untouched.
pub fn gate(
    facts: &MessageFacts<'_>,
    prefix: &str,
    sudo_prefix: &str,
    registry: &CommandRegistry,
    authorizer: &dyn SudoAuthorizer,
    resolve_alias: &dyn Fn(&str) -> Option<String>,
    public_sum: &PublicSumPolicy,
) -> GateDecision {
    if facts.via_bot {
        return GateDecision::Ignore("via_bot");
    }
    if facts.forwarded {
        return GateDecision::Ignore("forwarded");
    }
    let (mut command, via_sudo) = if facts.is_self {
        match parse_command(facts.text, prefix) {
            Some(cmd) => (cmd, false),
            None => return GateDecision::Ignore("not_a_command"),
        }
    } else {
        match parse_command(facts.text, sudo_prefix) {
            Some(cmd) => (cmd, true),
            None => return GateDecision::Ignore("not_a_command"),
        }
    };
    if let Some(target) = resolve_alias(&command.name) {
        command.name = target;
    }
    let Some(entry) = registry.get(&command.name) else {
        return GateDecision::Ignore("unknown_command");
    };
    let is_group = facts.chat_id < 0;
    if entry.meta.groups_only && !is_group {
        return GateDecision::Ignore("groups_only");
    }
    if entry.meta.privates_only && is_group {
        return GateDecision::Ignore("privates_only");
    }
    let public = via_sudo && public_sum.allows(facts, &command.name);
    if via_sudo
        && !public
        && !authorizer.authorize(
            facts.sender_id,
            facts.chat_id,
            &entry.meta.permission_name(),
        )
    {
        return GateDecision::Ignore("sudo_not_authorized");
    }
    // Sudo-authorized users are not public even in allowlisted
    // chats: no cap/cooldown for them.
    let public_sum = public
        && !authorizer.authorize(
            facts.sender_id,
            facts.chat_id,
            &entry.meta.permission_name(),
        );
    GateDecision::Run {
        command,
        via_sudo,
        public_sum,
    }
}

// ------------------------------------------------------------------
// Transport handle + action executor
// ------------------------------------------------------------------

/// Direct Telegram access for handlers and the executor.
/// Cheap to clone (grammers `Client` is a handle).
#[derive(Clone)]
pub struct Transport {
    client: Client,
    log_chat: Option<PeerRef>,
    pub self_id: i64,
    /// Where `Action::RestartProcess` persists the pending
    /// completion edit; `None` disables it.
    restart_state_path: Option<PathBuf>,
    /// Language for the restart completion line.
    restart_en: bool,
}

impl Transport {
    pub fn new(client: Client, log_chat: Option<PeerRef>, self_id: i64) -> Self {
        Self { client, log_chat, self_id, restart_state_path: None, restart_en: false }
    }

    pub fn with_restart_state_path(mut self, path: Option<PathBuf>) -> Self {
        self.restart_state_path = path;
        self
    }

    pub fn with_restart_en(mut self, en: bool) -> Self {
        self.restart_en = en;
        self
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    pub fn log_chat(&self) -> Option<PeerRef> {
        self.log_chat
    }

    /// Resolve a bot-API chat id to a peer reference. Only works
    /// for peers in the session cache (dialogs are warmed at
    /// startup; command chats are always cached). The command
    /// chat itself should use `Invocation::chat_peer` directly.
    pub async fn peer_ref(&self, chat_id: i64) -> Option<PeerRef> {
        let peer_id = PeerId::from_bot_api_dialog_id(chat_id)?;
        // Ambient ref (no access hash): Telegram accepts it for
        // peers the account already interacts with; handlers that
        // need a hashed ref resolve via username / dialogs.
        Some(peer_id.to_ambient_ref())
    }

    async fn input_message(&self, text: &str, mode: ParseMode, link_preview: bool) -> InputMessage {
        let msg = match mode {
            ParseMode::Markdown => markdown_input(text),
            ParseMode::Html => html_input(text),
            ParseMode::Plain => InputMessage::new().text(text),
        };
        msg.link_preview(link_preview)
    }

    /// Edit the command message, or reply to it when it is not
    /// ours (sudo). Returns the sent message id in the reply case.
    pub async fn edit_or_reply(
        &self,
        inv: &Invocation,
        text: &str,
        mode: ParseMode,
        link_preview: bool,
    ) -> Result<Option<i32>, String> {
        let input = self.input_message(text, mode, link_preview).await;
        if inv.is_self {
            self.client
                .edit_message(inv.chat_peer, inv.message_id, input)
                .await
                .map(|()| None)
                .map_err(|e| e.to_string())
        } else {
            let sent = self
                .client
                .send_message(inv.chat_peer, input.reply_to(Some(inv.message_id)))
                .await
                .map_err(|e| e.to_string())?;
            Ok(Some(sent.id()))
        }
    }

    /// Rich-message edit of the command message (direct TL;
    /// grammers' `edit_message` drops `rich_message`). For sudo
    /// commands, sends a rich reply instead.
    pub async fn edit_rich_html(
        &self,
        inv: &Invocation,
        html: &str,
    ) -> Result<(), String> {
        if inv.is_self {
            self.client
                .invoke(&tl::functions::messages::EditMessage {
                    no_webpage: false,
                    invert_media: false,
                    peer: inv.chat_peer.into(),
                    id: inv.message_id,
                    message: None,
                    media: None,
                    reply_markup: None,
                    entities: None,
                    schedule_date: None,
                    schedule_repeat_period: None,
                    quick_reply_shortcut_id: None,
                    rich_message: Some(
                        InputRichMessage::html(html.to_string()).raw,
                    ),
                })
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        } else {
            self.send_rich_html(inv.chat_peer, html, Some(inv.message_id))
                .await
                .map(|_| ())
        }
    }

    /// Edit one of our own messages by id (e.g. the public-sum
    /// waiting reply, which is not the command message).
    pub async fn edit_message_id(
        &self,
        peer: PeerRef,
        message_id: i32,
        text: &str,
    ) -> Result<(), String> {
        self.client
            .edit_message(peer, message_id, markdown_input(text))
            .await
            .map_err(|e| e.to_string())
    }

    pub async fn send_rich_html(
        &self,
        peer: PeerRef,
        html: &str,
        reply_to: Option<i32>,
    ) -> Result<i32, String> {
        let sent = self
            .client
            .send_message(
                peer,
                InputMessage::new()
                    .rich_message(InputRichMessage::html(html.to_string()))
                    .reply_to(reply_to),
            )
            .await
            .map_err(|e| e.to_string())?;
        Ok(sent.id())
    }

    pub async fn send_text(
        &self,
        peer: PeerRef,
        text: &str,
        reply_to: Option<i32>,
    ) -> Result<i32, String> {
        let sent = self
            .client
            .send_message(
                peer,
                markdown_input(text).reply_to(reply_to),
            )
            .await
            .map_err(|e| e.to_string())?;
        Ok(sent.id())
    }

    /// `send_text` into a forum topic / message thread (Python
    /// `send_message(..., message_thread_id=…)`; prune notify).
    /// Sending into a topic is a reply to the topic root, and
    /// replying within one additionally needs `top_msg_id` —
    /// grammers' `InputMessage::reply_to` cannot express the
    /// latter, so that combination goes through raw TL.
    pub async fn send_text_in_thread(
        &self,
        peer: PeerRef,
        text: &str,
        reply_to: Option<i32>,
        message_thread_id: Option<i32>,
    ) -> Result<i32, String> {
        let thread = message_thread_id.filter(|id| *id != 1);
        match (reply_to, thread) {
            (Some(reply), Some(topic)) if reply != topic => {
                let (plain, entities) = parse_markdown(text);
                let random_id = generate_random_id();
                let updates = self
                    .client
                    .invoke(&tl::functions::messages::SendMessage {
                        no_webpage: true,
                        silent: false,
                        background: false,
                        clear_draft: false,
                        noforwards: false,
                        update_stickersets_order: false,
                        invert_media: false,
                        allow_paid_floodskip: false,
                        peer: peer.into(),
                        reply_to: input_reply_to(reply_to, message_thread_id),
                        message: plain,
                        random_id,
                        reply_markup: None,
                        entities: (!entities.is_empty()).then_some(entities),
                        schedule_date: None,
                        schedule_repeat_period: None,
                        send_as: None,
                        quick_reply_shortcut: None,
                        effect: None,
                        allow_paid_stars: None,
                        suggested_post: None,
                        rich_message: None,
                    })
                    .await
                    .map_err(|e| e.to_string())?;
                sent_message_id(&updates, random_id)
                    .ok_or_else(|| "sent message id not in updates".to_string())
            }
            // No explicit reply: replying to the topic root is
            // how a message lands in the topic. General (1) and
            // no thread send as a plain supergroup message.
            _ => self.send_text(peer, text, reply_to.or(thread)).await,
        }
    }

    /// Forward one message, into a forum topic when given
    /// (Python `forward(..., message_thread_id=…)`; grammers'
    /// `forward_messages` always sends `top_msg_id: None`).
    pub async fn forward_in_thread(
        &self,
        to: PeerRef,
        message_id: i32,
        from: PeerRef,
        message_thread_id: Option<i32>,
    ) -> Result<(), String> {
        let Some(topic) = message_thread_id.filter(|id| *id != 1) else {
            return self
                .client
                .forward_messages(to, &[message_id], from)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string());
        };
        self.client
            .invoke(&tl::functions::messages::ForwardMessages {
                silent: false,
                background: false,
                with_my_score: false,
                drop_author: false,
                drop_media_captions: false,
                noforwards: false,
                allow_paid_floodskip: false,
                from_ephemeral: false,
                from_peer: from.into(),
                id: vec![message_id],
                random_id: vec![generate_random_id()],
                to_peer: to.into(),
                top_msg_id: Some(topic),
                reply_to: None,
                schedule_date: None,
                schedule_repeat_period: None,
                send_as: None,
                quick_reply_shortcut: None,
                effect: None,
                video_timestamp: None,
                allow_paid_stars: None,
                suggested_post: None,
            })
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    pub async fn delete(&self, peer: PeerRef, ids: &[i32]) -> Result<(), String> {
        if ids.is_empty() {
            return Ok(());
        }
        // Telegram caps delete batches at 100.
        for chunk in ids.chunks(100) {
            self.client
                .delete_messages(peer, chunk)
                .await
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub async fn send_photo(
        &self,
        peer: PeerRef,
        path: &std::path::Path,
        caption: &str,
        reply_to: Option<i32>,
    ) -> Result<i32, String> {
        let uploaded = self
            .client
            .upload_file(path)
            .await
            .map_err(|e| e.to_string())?;
        let sent = self
            .client
            .send_message(
                peer,
                markdown_input(caption)
                    .photo(uploaded)
                    .reply_to(reply_to),
            )
            .await
            .map_err(|e| e.to_string())?;
        Ok(sent.id())
    }

    pub async fn send_document(
        &self,
        peer: PeerRef,
        path: &std::path::Path,
        caption: &str,
        reply_to: Option<i32>,
    ) -> Result<i32, String> {
        let uploaded = self
            .client
            .upload_file(path)
            .await
            .map_err(|e| e.to_string())?;
        let sent = self
            .client
            .send_message(
                peer,
                markdown_input(caption)
                    .document(uploaded)
                    .reply_to(reply_to),
            )
            .await
            .map_err(|e| e.to_string())?;
        Ok(sent.id())
    }

    /// Inline-bot query -> send first result into `peer`.
    /// Retries like Python sum (5 attempts, 2s apart) because the
    /// inline bot may need a moment to see the request file.
    pub async fn send_inline_result(
        &self,
        bot_username: &str,
        query: &str,
        peer: PeerRef,
        attempts: u32,
    ) -> Result<(), String> {
        let bot = self
            .client
            .resolve_username(bot_username)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("inline bot @{bot_username} not found"))?;
        let bot_ref = bot
            .to_ref()
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("inline bot @{bot_username} has no peer ref"))?;
        let mut last_err = String::from("no inline results");
        for attempt in 0..attempts.max(1) {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            let mut iter = self.client.inline_query(bot_ref, query).peer(peer);
            match iter.next().await {
                Ok(Some(result)) => {
                    return result.send(peer).await.map_err(|e| e.to_string());
                }
                Ok(None) => last_err = "no inline results".to_string(),
                Err(e) => last_err = e.to_string(),
            }
        }
        Err(last_err)
    }

    pub async fn log(&self, text: &str) {
        if let Some(peer) = self.log_chat {
            if let Err(e) = self.send_text(peer, text, None).await {
                eprintln!("musemaid: log send failed: {e}");
            }
        }
    }
}

/// Execute handler actions in order. Individual failures are
/// logged and execution continues (Python suppresses most
/// transport errors per call site; a hard abort would lose the
/// remaining cleanup actions like file removal).
pub async fn execute_actions(
    transport: &Transport,
    inv: &Invocation,
    actions: Vec<Action>,
) {
    let mut last_sent: Option<i32> = None;
    let mut last_edit_text: Option<String> = None;
    for action in actions {
        let result: Result<(), String> = async {
            match action {
                Action::Edit(text) => {
                    last_edit_text = Some(text.clone());
                    transport
                        .edit_or_reply(inv, &text, ParseMode::Markdown, true)
                        .await
                        .map(|sent| last_sent = sent.or(last_sent))
                }
                Action::EditMode { text, parse_mode, link_preview } => {
                    last_edit_text = Some(text.clone());
                    transport
                        .edit_or_reply(inv, &text, parse_mode, link_preview)
                        .await
                        .map(|sent| last_sent = sent.or(last_sent))
                }
                Action::EditEntities { text, entities } => {
                    let input = InputMessage::new().text(&text).fmt_entities(entities);
                    if inv.is_self {
                        transport
                            .client
                            .edit_message(inv.chat_peer, inv.message_id, input)
                            .await
                            .map_err(|e| e.to_string())
                    } else {
                        let sent = transport
                            .client
                            .send_message(
                                inv.chat_peer,
                                input.reply_to(Some(inv.message_id)),
                            )
                            .await
                            .map_err(|e| e.to_string())?;
                        last_sent = Some(sent.id());
                        Ok(())
                    }
                }
                Action::EditRichHtml(html) => {
                    transport.edit_rich_html(inv, &html).await
                }
                Action::EditDelete(text) => {
                    let sent = transport
                        .edit_or_reply(inv, &text, ParseMode::Markdown, true)
                        .await?;
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    if inv.is_self {
                        transport.delete(inv.chat_peer, &[inv.message_id]).await
                    } else if let Some(id) = sent {
                        transport.delete(inv.chat_peer, &[id]).await
                    } else {
                        Ok(())
                    }
                }
                Action::Reply(text) => transport
                    .send_text(inv.chat_peer, &text, Some(inv.message_id))
                    .await
                    .map(|id| last_sent = Some(id)),
                Action::Send {
                    chat_id,
                    text,
                    reply_to_message_id,
                    message_thread_id,
                } => {
                    let peer = if chat_id == inv.chat_id {
                        inv.chat_peer
                    } else {
                        transport
                            .peer_ref(chat_id)
                            .await
                            .ok_or_else(|| format!("unknown chat {chat_id}"))?
                    };
                    transport
                        .send_text_in_thread(
                            peer,
                            &text,
                            reply_to_message_id,
                            message_thread_id,
                        )
                        .await
                        .map(|id| last_sent = Some(id))
                }
                Action::DeleteCommand => {
                    if inv.is_self {
                        transport.delete(inv.chat_peer, &[inv.message_id]).await
                    } else {
                        Ok(()) // sudo's message is not ours to delete
                    }
                }
                Action::DeleteMessages { chat_id, ids } => {
                    let peer = if chat_id == inv.chat_id {
                        inv.chat_peer
                    } else {
                        transport
                            .peer_ref(chat_id)
                            .await
                            .ok_or_else(|| format!("unknown chat {chat_id}"))?
                    };
                    transport.delete(peer, &ids).await
                }
                Action::DeleteSentMessage { chat_id, message_id } => {
                    let id = if message_id == 0 {
                        last_sent.ok_or("no sent message to delete")?
                    } else {
                        message_id
                    };
                    let peer = if chat_id == inv.chat_id {
                        inv.chat_peer
                    } else {
                        transport
                            .peer_ref(chat_id)
                            .await
                            .ok_or_else(|| format!("unknown chat {chat_id}"))?
                    };
                    transport.delete(peer, &[id]).await
                }
                Action::SendPhoto { chat_id, photo_path, caption, reply_to_message_id } => {
                    let peer = if chat_id == inv.chat_id {
                        inv.chat_peer
                    } else {
                        transport
                            .peer_ref(chat_id)
                            .await
                            .ok_or_else(|| format!("unknown chat {chat_id}"))?
                    };
                    transport
                        .send_photo(peer, &photo_path, &caption, reply_to_message_id)
                        .await
                        .map(|id| last_sent = Some(id))
                }
                Action::SendDocument { chat_id, file_path, caption, reply_to_message_id } => {
                    let peer = if chat_id == inv.chat_id {
                        inv.chat_peer
                    } else {
                        transport
                            .peer_ref(chat_id)
                            .await
                            .ok_or_else(|| format!("unknown chat {chat_id}"))?
                    };
                    transport
                        .send_document(peer, &file_path, &caption, reply_to_message_id)
                        .await
                        .map(|id| last_sent = Some(id))
                }
                Action::InlineResult { bot_username, query } => {
                    transport
                        .send_inline_result(&bot_username, &query, inv.chat_peer, 5)
                        .await
                }
                Action::Forward {
                    from_chat_id,
                    message_id,
                    to_chat_id,
                    message_thread_id,
                } => {
                    let from = if from_chat_id == inv.chat_id {
                        inv.chat_peer
                    } else {
                        transport
                            .peer_ref(from_chat_id)
                            .await
                            .ok_or_else(|| format!("unknown chat {from_chat_id}"))?
                    };
                    let to = if to_chat_id == inv.chat_id {
                        inv.chat_peer
                    } else {
                        transport
                            .peer_ref(to_chat_id)
                            .await
                            .ok_or_else(|| format!("unknown chat {to_chat_id}"))?
                    };
                    transport
                        .forward_in_thread(to, message_id, from, message_thread_id)
                        .await
                }
                Action::ForwardToLog { message_id } => {
                    match transport.log_chat {
                        Some(peer) => transport
                            .client
                            .forward_messages(peer, &[message_id], inv.chat_peer)
                            .await
                            .map(|_| ())
                            .map_err(|e| e.to_string()),
                        None => Ok(()),
                    }
                }
                Action::Copy {
                    from_chat_id,
                    message_id,
                    to_chat_id,
                    message_thread_id,
                } => {
                    let from = if from_chat_id == inv.chat_id {
                        inv.chat_peer
                    } else {
                        transport
                            .peer_ref(from_chat_id)
                            .await
                            .ok_or_else(|| format!("unknown chat {from_chat_id}"))?
                    };
                    let to = if to_chat_id == inv.chat_id {
                        inv.chat_peer
                    } else {
                        transport
                            .peer_ref(to_chat_id)
                            .await
                            .ok_or_else(|| format!("unknown chat {to_chat_id}"))?
                    };
                    let msgs = transport
                        .client
                        .get_messages_by_id(from, &[message_id])
                        .await
                        .map_err(|e| e.to_string())?;
                    let msg = msgs
                        .into_iter()
                        .next()
                        .flatten()
                        .ok_or("copy source message not found")?;
                    let mut input = InputMessage::new().text(msg.text());
                    if let Some(media) = msg.media() {
                        input = input.copy_media(&media);
                    }
                    if let Some(entities) = msg.fmt_entities() {
                        input = input.fmt_entities(entities.clone());
                    }
                    // Into a topic by replying to its root
                    // (General topic 1 sends plain).
                    let input = input.reply_to(
                        message_thread_id.filter(|id| *id != 1),
                    );
                    let sent = transport
                        .client
                        .send_message(to, input)
                        .await
                        .map_err(|e| e.to_string())?;
                    last_sent = Some(sent.id());
                    Ok(())
                }
                Action::Log(text) => {
                    transport.log(&text).await;
                    Ok(())
                }
                Action::MarkRead { chat_id } => {
                    let peer = if chat_id == inv.chat_id {
                        inv.chat_peer
                    } else {
                        transport
                            .peer_ref(chat_id)
                            .await
                            .ok_or_else(|| format!("unknown chat {chat_id}"))?
                    };
                    transport
                        .client
                        .mark_as_read(peer)
                        .await
                        .map_err(|e| e.to_string())
                }
                Action::SleepSecs(secs) => {
                    tokio::time::sleep(Duration::from_secs(secs)).await;
                    Ok(())
                }
                Action::RemoveFile(path) => {
                    let _ = std::fs::remove_file(path);
                    Ok(())
                }
                Action::ReloadAll => {
                    eprintln!("musemaid: reload requested; hot reload is cut, restart the process");
                    Ok(())
                }
                Action::RestartProcess => {
                    // Persist the pending completion edit first
                    // (Python shutdown hook `exit_msg`); the next
                    // startup edits this message to the
                    // restart-complete text. For sudo commands the
                    // edit became our reply, so target that.
                    if let Some(path) = &transport.restart_state_path {
                        let message_id = if inv.is_self {
                            inv.message_id
                        } else {
                            last_sent.unwrap_or(inv.message_id)
                        };
                        let pending = RestartPending {
                            chat_id: inv.chat_id,
                            message_id,
                            text: last_edit_text.clone().unwrap_or_else(|| {
                                if transport.restart_en {
                                    "MuseMaid-Rust restarts.".into()
                                } else {
                                    "MuseMaid-Rust 重新启动。".into()
                                }
                            }),
                            en: transport.restart_en,
                        };
                        match write_restart_pending(path, &pending) {
                            Ok(()) => eprintln!(
                                "musemaid: restart pending edit saved (chat {} msg {})",
                                pending.chat_id, pending.message_id
                            ),
                            Err(e) => eprintln!(
                                "musemaid: cannot save restart pending edit: {e}"
                            ),
                        }
                    }
                    eprintln!("musemaid: restart requested, exiting");
                    std::process::exit(0);
                }
            }
        }
        .await;
        if let Err(e) = result {
            // MESSAGE_NOT_MODIFIED etc. are routine (Python
            // suppresses them in the listener); log and continue.
            eprintln!(
                "musemaid: action failed for ~{} in chat {}: {e}",
                inv.command.name, inv.chat_id
            );
        }
    }
}

// ------------------------------------------------------------------
// Runtime options / hooks
// ------------------------------------------------------------------

/// What to do with an incoming (non-command) message; the binary
/// maps builtins `avoid::on_incoming` onto this.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IncomingDecision {
    pub mark_read: bool,
    pub delete_message: bool,
}

/// Long-running background work (e.g. autochangename) started
/// after login, stopped on shutdown.
pub trait BackgroundJob: Send + Sync {
    fn name(&self) -> &'static str;
    fn run<'a>(
        &'a self,
        transport: Transport,
        shutdown: Arc<std::sync::atomic::AtomicBool>,
    ) -> BoxFuture<'a, ()>;
}

pub struct RuntimeOptions {
    pub config: Config,
    /// Rust session file (never the Pyrogram one).
    pub session_path: PathBuf,
    /// Own-command prefix; `None` = config prefix (default `~`).
    pub prefix: Option<String>,
    /// Sudo-command prefix; default `~` (see module docs).
    pub sudo_prefix: String,
    /// Explicit `socks5://…` proxy URL; overrides config/env.
    pub proxy_url: Option<String>,
    /// Warm the session peer cache via iter_dialogs at startup
    /// (grammers needs cached peers to resolve update gaps).
    pub warm_dialogs: bool,
    /// File holding the pending `-restart` completion edit
    /// (written before exit, consumed on startup). `None`
    /// disables the completion edit.
    pub restart_state_path: Option<PathBuf>,
    /// Restart completion line in English (~lang en).
    pub restart_en: bool,
}

impl RuntimeOptions {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            session_path: PathBuf::from(DEFAULT_SESSION_PATH),
            prefix: None,
            sudo_prefix: DEFAULT_PREFIX.to_string(),
            proxy_url: None,
            warm_dialogs: true,
            restart_state_path: None,
            restart_en: false,
        }
    }

    pub fn prefix(&self) -> &str {
        self.prefix.as_deref().unwrap_or(&self.config.prefix)
    }
}

#[derive(Debug)]
pub enum RuntimeError {
    MissingCredentials,
    SessionPath(String),
    NotAuthorized(PathBuf),
    Failed(String),
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingCredentials => {
                write!(f, "api_id/api_hash not configured (config file or MUSEMAID_API_ID/MUSEMAID_API_HASH)")
            }
            Self::SessionPath(m) => write!(f, "{m}"),
            Self::NotAuthorized(p) => write!(
                f,
                "session {} is not authorized; run the login binary first \
                 (cargo run -p musemaid --features login --bin login -- --session {})",
                p.display(),
                p.display()
            ),
            Self::Failed(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for RuntimeError {}

/// Blocking entry point for the `musemaid` binary: build a tokio
/// runtime and run the update loop until Ctrl-C.
pub fn run_blocking(
    options: RuntimeOptions,
    registry: CommandRegistry,
    authorizer: Arc<dyn SudoAuthorizer>,
    resolve_alias: Arc<dyn Fn(&str) -> Option<String> + Send + Sync>,
    on_incoming: Arc<dyn Fn(i64) -> IncomingDecision + Send + Sync>,
    background_jobs: Vec<Arc<dyn BackgroundJob>>,
) -> Result<(), RuntimeError> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| RuntimeError::Failed(e.to_string()))?;
    rt.block_on(run(
        options,
        registry,
        authorizer,
        resolve_alias,
        on_incoming,
        background_jobs,
    ))
}

/// Resolve the grammers proxy URL, starting the SOCKS5->HTTP
/// CONNECT bridge when egress needs it:
/// explicit URL > config SOCKS5 > config HTTP CONNECT (bridged)
/// > proxy env (bridged; Muse VM `hatch-egress-proxy:3128`)
/// > direct.
async fn resolve_proxy(
    options: &RuntimeOptions,
) -> Result<(Option<String>, Option<BridgeHandle>), RuntimeError> {
    if let Some(url) = &options.proxy_url {
        return Ok((Some(url.clone()), None));
    }
    if let Some(proxy) = &options.config.proxy {
        match proxy.kind {
            ProxyKind::Socks5 => {
                let auth = match (&proxy.username, &proxy.password) {
                    (Some(u), Some(p)) => format!("{u}:{p}@"),
                    (Some(u), None) => format!("{u}@"),
                    _ => String::new(),
                };
                return Ok((
                    Some(format!("socks5://{auth}{}:{}", proxy.addr, proxy.port)),
                    None,
                ));
            }
            ProxyKind::HttpConnect => {
                let upstream = match (&proxy.username, &proxy.password) {
                    (Some(u), Some(p)) => UpstreamProxy::with_auth(
                        format!("{}:{}", proxy.addr, proxy.port),
                        u.clone(),
                        p.clone(),
                    ),
                    _ => UpstreamProxy::new(format!("{}:{}", proxy.addr, proxy.port)),
                };
                let bridge = start_bridge("127.0.0.1:0", upstream)
                    .await
                    .map_err(|e| RuntimeError::Failed(format!("proxy bridge: {e}")))?;
                let url = format!("socks5://{}", bridge.socks5_endpoint());
                return Ok((Some(url), Some(bridge)));
            }
        }
    }
    if let Some(upstream) = UpstreamProxy::from_env() {
        let bridge = start_bridge("127.0.0.1:0", upstream)
            .await
            .map_err(|e| RuntimeError::Failed(format!("proxy bridge: {e}")))?;
        let url = format!("socks5://{}", bridge.socks5_endpoint());
        return Ok((Some(url), Some(bridge)));
    }
    Ok((None, None))
}

async fn run(
    options: RuntimeOptions,
    registry: CommandRegistry,
    authorizer: Arc<dyn SudoAuthorizer>,
    resolve_alias: Arc<dyn Fn(&str) -> Option<String> + Send + Sync>,
    on_incoming: Arc<dyn Fn(i64) -> IncomingDecision + Send + Sync>,
    background_jobs: Vec<Arc<dyn BackgroundJob>>,
) -> Result<(), RuntimeError> {
    let api_id = options
        .config
        .api_id
        .ok_or(RuntimeError::MissingCredentials)?;
    if options.config.api_hash.is_none() {
        return Err(RuntimeError::MissingCredentials);
    }
    check_session_path(&options.session_path)
        .map_err(|e| RuntimeError::SessionPath(e.to_string()))?;
    if let Some(parent) = options.session_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| RuntimeError::Failed(e.to_string()))?;
        }
    }
    let session = Arc::new(
        SqliteSession::open(&options.session_path)
            .await
            .map_err(|e| RuntimeError::Failed(format!("cannot open session file: {e}")))?,
    );
    restrict_permissions(&options.session_path);

    let (proxy_url, bridge) = resolve_proxy(&options).await?;
    if proxy_url.is_some() {
        eprintln!("musemaid: egress via proxy (bridge: {})", bridge.is_some());
    }
    let params = ConnectionParams {
        device_model: "MuseMaid-Rust".to_string(),
        system_version: std::env::consts::OS.to_string(),
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        proxy_url,
        // Default is 100: during startup warm-up / reconnect
        // bursts the socket queue fills faster than the update
        // loop drains it and grammers drops updates silently
        // (a live public -sum was lost this way, 2026-12-18).
        // 10000 absorbs minutes of burst; each queued update is
        // small and the loop drains continuously.
        updates_channel_capacity: NonZeroUsize::new(10_000).unwrap(),
        // FloodWait/slow-mode retry (see flood_wait module):
        // replaces grammers' silent one-retry/60s default so
        // bulk commands ride out repeated floods, bounded by
        // per-wait/total caps, with every retry logged.
        retry_policy: crate::flood_wait::boxed_policy(),
        ..Default::default()
    };
    let pool = SenderPool::with_configuration(Arc::clone(&session), api_id as i32, params);
    let handle = pool.handle.clone();
    let client = Client::new(pool.handle.clone());
    let pool_task = tokio::spawn(pool.runner.run());

    let result = run_loop(
        &options,
        &client,
        &session,
        pool.updates,
        registry,
        authorizer,
        resolve_alias,
        on_incoming,
        background_jobs,
    )
    .await;

    handle.thin.quit();
    let _ = pool_task.await;
    if let Some(bridge) = bridge {
        bridge.shutdown();
    }
    restrict_permissions(&options.session_path);
    result
}

fn restrict_permissions(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

#[allow(clippy::too_many_arguments)]
async fn run_loop(
    options: &RuntimeOptions,
    client: &Client,
    session: &Arc<SqliteSession>,
    updates_rx: tokio::sync::mpsc::Receiver<grammers_session::updates::UpdatesLike>,
    registry: CommandRegistry,
    authorizer: Arc<dyn SudoAuthorizer>,
    resolve_alias: Arc<dyn Fn(&str) -> Option<String> + Send + Sync>,
    on_incoming: Arc<dyn Fn(i64) -> IncomingDecision + Send + Sync>,
    background_jobs: Vec<Arc<dyn BackgroundJob>>,
) -> Result<(), RuntimeError> {
    match client.is_authorized().await {
        Ok(true) => {}
        Ok(false) => {
            return Err(RuntimeError::NotAuthorized(options.session_path.clone()));
        }
        Err(e) => {
            return Err(RuntimeError::Failed(format!(
                "cannot reach Telegram / check authorization: {e}"
            )));
        }
    }
    let me = client
        .get_me()
        .await
        .map_err(|e| RuntimeError::Failed(format!("get_me: {e}")))?;
    let self_id = me.id().bare_id().unwrap_or_default();
    eprintln!(
        "musemaid: logged in as {} (id {self_id}), prefix {:?}, {} commands",
        me.first_name().unwrap_or("?"),
        options.prefix(),
        registry.len()
    );

    // Log chat peer: prefer the session-cached ref (access hash),
    // fall back to ambient.
    let log_chat = match options.config.log_chat_id {
        Some(id) => match PeerId::from_bot_api_dialog_id(id) {
            Some(peer_id) => {
                use grammers_session::Session as _;
                match session.peer_ref(peer_id).await {
                    Ok(Some(peer_ref)) => Some(peer_ref),
                    _ => Some(peer_id.to_ambient_ref()),
                }
            }
            None => None,
        },
        None => None,
    };
    let transport = Transport::new(client.clone(), log_chat, self_id)
        .with_restart_state_path(options.restart_state_path.clone())
        .with_restart_en(options.restart_en);

    // Consume a pending `-restart`/`-update` completion edit
    // left by the previous process. Spawned so a slow edit (or
    // its retries) never gates the update loop.
    if let Some(path) = &options.restart_state_path {
        tokio::spawn(consume_restart_pending(
            client.clone(),
            Arc::clone(session),
            path.clone(),
        ));
    }

    // Public -sum policy is shared with the dialog warm-up
    // task: pinned chat_ids admit immediately, title resolution
    // updates the policy when warm-up finishes.
    let public_sum = Arc::new(RwLock::new(PublicSumPolicy {
        chat_ids: options.config.sum_public_chat_ids.clone(),
        chat_titles: options.config.sum_public_chat_titles.clone(),
        titles_pending: options.warm_dialogs
            && !options.config.sum_public_chat_titles.is_empty(),
    }));
    {
        let policy = public_sum.read().unwrap();
        eprintln!(
            "musemaid: public -sum chats {:?} titles {:?} titles_pending {}",
            policy.chat_ids, policy.chat_titles, policy.titles_pending
        );
    }

    let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut job_tasks = tokio::task::JoinSet::new();
    for job in &background_jobs {
        let job = Arc::clone(job);
        let transport = transport.clone();
        let shutdown = Arc::clone(&shutdown);
        eprintln!("musemaid: background job {} started", job.name());
        job_tasks.spawn(async move { job.run(transport, shutdown).await });
    }

    let registry = Arc::new(registry);
    let in_flight: Arc<Mutex<HashSet<(i64, i32)>>> = Arc::new(Mutex::new(HashSet::new()));
    // Start consuming live updates BEFORE warming dialogs.
    // Warm-up (iter_dialogs over hundreds of dialogs) takes
    // ~a minute and advances session channel pts; while it ran
    // first, live updates queued in the socket mpsc, overflowed
    // it, or were skipped by pts — silently (2026-12-18: a
    // public -sum 3 minutes after restart never arrived).
    //
    // catch_up: false for the same reason: grammers catch-up
    // serially runs getChannelDifference for every channel
    // before consuming the live socket queue, blocking live
    // commands for minutes after every restart. This is an
    // interactive command bot, not a sync client: commands sent
    // while it was down are stale by definition, and the 300s
    // freshness guard in handle_message would discard replayed
    // ones anyway. Trade-off accepted: downtime commands are
    // not replayed.
    let mut updates = client
        .stream_updates(updates_rx, UpdatesConfiguration { catch_up: false })
        .await
        .map_err(|e| RuntimeError::Failed(format!("stream_updates: {e}")))?;
    eprintln!(
        "musemaid: update stream started at unix {} (catch_up=false)",
        unix_now()
    );
    let prefix = options.prefix().to_string();
    let sudo_prefix = options.sudo_prefix.clone();
    let mut handler_tasks = tokio::task::JoinSet::new();

    // Warm the peer cache concurrently with the update loop;
    // it must never gate live command handling again.
    let warm_task = if options.warm_dialogs {
        let client = client.clone();
        let public_sum = Arc::clone(&public_sum);
        Some(tokio::spawn(async move {
            warm_dialogs(client, public_sum).await;
        }))
    } else {
        None
    };
    let mut first_update_logged = false;

    // Pump the update stream in its own task; NEVER select!
    // against `updates.next()` directly. grammers' next() is
    // not cancellation-safe: it first advances the message-box
    // pts/seq for a whole batch, then awaits build_peer_map
    // (session DB writes) before returning the first update.
    // Cancelling it in that window (our old 200ms signal-poll
    // select did, whenever peer-map building ran long — e.g.
    // while dialog warm-up contended for the session DB)
    // silently drops the entire batch with pts already
    // advanced, so it never re-arrives. That ate public -sum
    // triggers on 2026-12-18 three times. Channel recv, by
    // contrast, is cancellation-safe.
    let (update_tx, mut update_rx) =
        tokio::sync::mpsc::channel::<Result<Update, String>>(1024);
    let pump_task = tokio::spawn(async move {
        loop {
            let item = updates.next().await.map_err(|e| e.to_string());
            let failed = item.is_err();
            if update_tx.send(item).await.is_err() {
                break;
            }
            if failed {
                // Brief pause so a persistent stream error
                // cannot spin; the receiver logs it.
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
        updates
    });

    install_signal_handlers();
    loop {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(200)) => { if !signal_received() { continue; }
                eprintln!("musemaid: signal received, shutting down");
                break;
            }
            update = update_rx.recv() => {
                let update = match update {
                    Some(Ok(u)) => u,
                    Some(Err(e)) => {
                        eprintln!("musemaid: update stream error: {e}");
                        continue;
                    }
                    None => {
                        eprintln!("musemaid: update pump ended");
                        break;
                    }
                };
                if !first_update_logged {
                    first_update_logged = true;
                    eprintln!(
                        "musemaid: first update received at unix {}",
                        unix_now()
                    );
                }
                let (message, edited) = match update {
                    Update::NewMessage(m) => (m.into_inner(), false),
                    Update::MessageEdited(m) => (m.into_inner(), true),
                    _ => continue,
                };
                let transport = transport.clone();
                let registry = Arc::clone(&registry);
                let authorizer = Arc::clone(&authorizer);
                let resolve_alias = Arc::clone(&resolve_alias);
                let on_incoming = Arc::clone(&on_incoming);
                let in_flight = Arc::clone(&in_flight);
                let prefix = prefix.clone();
                let sudo_prefix = sudo_prefix.clone();
                let public_sum = Arc::clone(&public_sum);
                handler_tasks.spawn(async move {
                    handle_message(
                        message, edited, self_id, &prefix, &sudo_prefix,
                        &registry, authorizer.as_ref(), resolve_alias.as_ref(),
                        on_incoming.as_ref(), &transport, &in_flight,
                        public_sum.as_ref(),
                    ).await;
                });
            }
            Some(res) = handler_tasks.join_next(), if !handler_tasks.is_empty() => {
                if let Err(e) = res {
                    eprintln!("musemaid: handler task failed: {e}");
                }
            }
        }
    }

    shutdown.store(true, std::sync::atomic::Ordering::Relaxed);
    // Closing the receiver makes the pump's next send fail and
    // hand the stream back for state sync; bound the wait so a
    // pump blocked in next() cannot hang shutdown.
    drop(update_rx);
    match tokio::time::timeout(Duration::from_secs(5), pump_task).await {
        Ok(Ok(updates)) => {
            if let Err(e) = updates.sync_update_state().await {
                eprintln!("musemaid: sync_update_state failed: {e}");
            }
        }
        Ok(Err(e)) => eprintln!("musemaid: update pump failed: {e}"),
        Err(_) => eprintln!("musemaid: update pump did not stop in 5s; abandoning state sync"),
    }
    while let Some(res) = handler_tasks.join_next().await {
        if let Err(e) = res {
            eprintln!("musemaid: handler task failed: {e}");
        }
    }
    job_tasks.abort_all();
    if let Some(warm_task) = warm_task {
        warm_task.abort();
    }
    Ok(())
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Warm the session peer cache via iter_dialogs and resolve the
/// public -sum title allowlist into chat ids. Runs concurrently
/// with the update loop (spawned by run_loop); pinned chat_ids
/// already work before this finishes, title matching turns on
/// only once resolution completes here.
async fn warm_dialogs(client: Client, public_sum: Arc<RwLock<PublicSumPolicy>>) {
    let titles: Vec<String> = public_sum.read().unwrap().chat_titles.clone();
    let mut dialogs = client.iter_dialogs();
    let mut count = 0usize;
    let mut title_matches: Vec<(String, i64)> = Vec::new();
    loop {
        match dialogs.next().await {
            Ok(Some(dialog)) => {
                count += 1;
                if let Peer::Group(group) = dialog.peer() {
                    if let Some(title) = group.title() {
                        if titles.iter().any(|t| t == title) {
                            if let Some(id) = group.id().bot_api_dialog_id() {
                                title_matches.push((title.to_string(), id));
                            }
                        }
                    }
                }
            }
            Ok(None) => break,
            Err(e) => {
                eprintln!("musemaid: dialog warm-up stopped after {count}: {e}");
                break;
            }
        }
    }
    eprintln!("musemaid: warmed peer cache from {count} dialogs");
    // Title allowlist is bootstrap only: resolve to ids at
    // startup, then titles stop matching (a later rename must
    // not grant access). Ambiguous titles fail closed.
    if titles.is_empty() {
        return;
    }
    let mut policy = public_sum.write().unwrap();
    policy.titles_pending = false;
    match title_matches.len() {
        0 => eprintln!(
            "musemaid: public -sum title(s) {:?} not found in dialogs; title matching stays on",
            policy.chat_titles
        ),
        1 => {
            let (title, id) = &title_matches[0];
            eprintln!("musemaid: public -sum chat {title:?} id {id}");
            if !policy.chat_ids.contains(id) {
                policy.chat_ids.push(*id);
            }
            policy.chat_titles.clear();
        }
        n => {
            eprintln!(
                "musemaid: public -sum title matched {n} groups {title_matches:?}; refusing title allowlist, pin sum_public_chat_ids"
            );
            policy.chat_titles.clear();
        }
    }
    eprintln!(
        "musemaid: public -sum chats {:?} titles {:?} (after warm-up)",
        policy.chat_ids, policy.chat_titles
    );
}

/// Startup half of `-restart`: resolve the chat peer (session
/// cache first for the access hash, ambient fallback), fetch the
/// message for its current text (Python uses it when from self),
/// and edit it to the restart-complete text.
async fn complete_restart_edit(
    client: &Client,
    session: &Arc<SqliteSession>,
    pending: &RestartPending,
) -> bool {
    let Some(peer_id) = PeerId::from_bot_api_dialog_id(pending.chat_id) else {
        eprintln!("musemaid: restart pending: bad chat id {}", pending.chat_id);
        // Unactionable record: report done so it is cleared.
        return true;
    };
    let peer = {
        use grammers_session::Session as _;
        match session.peer_ref(peer_id).await {
            Ok(Some(peer_ref)) => peer_ref,
            _ => peer_id.to_ambient_ref(),
        }
    };
    let original = match client
        .get_messages_by_id(peer, &[pending.message_id])
        .await
    {
        Ok(msgs) => msgs
            .into_iter()
            .next()
            .flatten()
            .filter(|m| m.outgoing() && !m.text().is_empty())
            .map(|m| m.text().to_string())
            .unwrap_or_else(|| pending.text.clone()),
        Err(e) => {
            eprintln!("musemaid: restart pending: fetch failed ({e}), using stored text");
            pending.text.clone()
        }
    };
    let text = restart_complete_text_lang(&original, pending.en);
    match client
        .edit_message(peer, pending.message_id, markdown_input(&text))
        .await
    {
        Ok(()) => {
            eprintln!(
                "musemaid: restart complete edit done (chat {} msg {})",
                pending.chat_id, pending.message_id
            );
            true
        }
        Err(e) => {
            // MESSAGE_NOT_MODIFIED means the final text is
            // already there (e.g. a previous attempt landed but
            // its response was lost); treat as done.
            if e.to_string().contains("MESSAGE_NOT_MODIFIED") {
                return true;
            }
            eprintln!("musemaid: restart complete edit failed: {e}");
            false
        }
    }
}

/// Startup consumer for the pending restart/update completion
/// edit. This must run on every startup: writing the pending
/// record before exit is only half the flow. Retries with
/// backoff (peer cache may still be warming) and deletes the
/// record only after the edit succeeds, and only if the file
/// still holds the same record (a newer restart may have
/// replaced it meanwhile).
async fn consume_restart_pending(
    client: Client,
    session: Arc<SqliteSession>,
    path: PathBuf,
) {
    let Some((raw, pending)) = read_restart_pending(&path) else {
        return;
    };
    eprintln!(
        "musemaid: restart pending edit found (chat {} msg {})",
        pending.chat_id, pending.message_id
    );
    for delay_secs in [0u64, 2, 5, 10, 15, 30, 30, 30] {
        if delay_secs > 0 {
            tokio::time::sleep(Duration::from_secs(delay_secs)).await;
        }
        if complete_restart_edit(&client, &session, &pending).await {
            if std::fs::read_to_string(&path).is_ok_and(|cur| cur == raw) {
                let _ = std::fs::remove_file(&path);
            }
            return;
        }
    }
    eprintln!(
        "musemaid: restart complete edit still failing; keeping {} for next startup",
        path.display()
    );
}

#[allow(clippy::too_many_arguments)]
async fn handle_message(
    message: Message,
    edited: bool,
    self_id: i64,
    prefix: &str,
    sudo_prefix: &str,
    registry: &CommandRegistry,
    authorizer: &dyn SudoAuthorizer,
    resolve_alias: &(dyn Fn(&str) -> Option<String> + Send + Sync),
    on_incoming: &(dyn Fn(i64) -> IncomingDecision + Send + Sync),
    transport: &Transport,
    in_flight: &Mutex<HashSet<(i64, i32)>>,
    public_sum: &RwLock<PublicSumPolicy>,
) {
    let chat_id = message
        .peer_id()
        .bot_api_dialog_id()
        .unwrap_or_default();
    // Never synthesize sender from chat: anonymous/channel posts
    // must not inherit chat-level sudo.
    let sender_id = message
        .sender_id()
        .and_then(|id| id.bot_api_dialog_id())
        .unwrap_or(0);
    let is_self = message.outgoing()
        || message
            .sender_id()
            .and_then(|id| id.bare_id())
            .is_some_and(|id| id == self_id);
    let msg_date = message.date().as_second();
    let now = unix_now();
    let age_secs = now - msg_date;
    let sum_shaped = looks_like_sum(message.text(), prefix, sudo_prefix);
    if sum_shaped {
        // Every -sum-shaped message that reaches us leaves a
        // trace, whatever the gate/freshness/limiter decides
        // later; absence of this line means the update itself
        // never arrived (stream/queue problem), not a policy
        // rejection. Text truncated: args are short, abuse
        // need not fill the journal.
        let text: String = message.text().chars().take(200).collect();
        eprintln!(
            "musemaid: -sum seen chat {chat_id} msg {} sender {sender_id} \
             date {msg_date} age_secs {age_secs} edited {edited} self {is_self} text {text:?}",
            message.id()
        );
    }
    // Snapshot the policy: warm-up may update it concurrently;
    // one consistent view per message is enough.
    let public_sum = public_sum.read().unwrap().clone();
    if !edited && public_sum.chat_ids.contains(&chat_id) {
        // Delivery proof for the public-sum group: if a -sum
        // is missing here, the update never arrived; if it is
        // here but no trigger followed, the gate/limiter did it.
        let text: String = message.text().chars().take(80).collect();
        eprintln!(
            "musemaid: public-sum chat message msg {} sender {sender_id} age_secs {age_secs} text {text:?}",
            message.id()
        );
    }

    // Ghost/deny incoming handling (not for own or edited msgs).
    if !edited && !is_self {
        let decision = on_incoming(chat_id);
        if decision.mark_read || decision.delete_message {
            if let Some(peer) = peer_ref_of(&message).await {
                if decision.mark_read {
                    let _ = transport.client.mark_as_read(peer).await;
                }
                if decision.delete_message {
                    let _ = transport.delete(peer, &[message.id()]).await;
                }
            }
        }
    }

    let (chat_kind0, chat_title, _) = chat_facts(message.peer());
    // A pinned public-sum chat id is operator-verified as a
    // group; don't let a missing/odd peer object in the update
    // (peer() == None) silently veto the trigger.
    let is_group_chat = matches!(chat_kind0, ChatKind::Group | ChatKind::Supergroup)
        || public_sum.chat_ids.contains(&chat_id);
    let sender_is_bot = matches!(message.sender(), Some(Peer::User(u)) if u.is_bot());
    let facts = MessageFacts {
        text: message.text(),
        chat_id,
        chat_title: chat_title.as_deref(),
        sender_id,
        sender_is_bot,
        is_group_chat,
        is_self,
        via_bot: message.via_bot_id().is_some(),
        forwarded: message.forward_header().is_some(),
        edited,
    };
    let (command, via_sudo, public_sum_flag) = match gate(
        &facts,
        prefix,
        sudo_prefix,
        registry,
        authorizer,
        resolve_alias,
        &public_sum,
    ) {
        GateDecision::Run {
            command,
            via_sudo,
            public_sum,
        } => (command, via_sudo, public_sum),
        GateDecision::Ignore(reason) => {
            // Diagnose missed public -sum triggers: log any
            // sum-shaped command that the gate dropped.
            if sum_shaped {
                eprintln!(
                    "musemaid: -sum ignored ({reason}) chat {chat_id} msg {} kind {chat_kind0:?} \
                     title {:?} sender {sender_id} bot {sender_is_bot} self {is_self} \
                     edited {edited} via_bot {} forwarded {} age_secs {age_secs} text {:?}",
                    message.id(),
                    chat_title.as_deref().unwrap_or("?"),
                    facts.via_bot,
                    facts.forwarded,
                    facts.text,
                );
            }
            return;
        }
    };
    let Some(entry) = registry.get(&command.name) else {
        return;
    };
    if command.name == "sum" {
        eprintln!(
            "musemaid: -sum gate run chat {chat_id} msg {} ({:?}) sender {sender_id} \
             via_sudo {via_sudo} public_sum {public_sum_flag} self {is_self} age_secs {age_secs}",
            message.id(),
            chat_title.as_deref().unwrap_or("?")
        );
    }

    // Freshness: never execute stale commands replayed after
    // downtime (catch-up is off, but reconnects can still
    // deliver old updates).
    if !edited && msg_date < now - 300 {
        eprintln!(
            "musemaid: command dropped (stale) name {} chat {chat_id} msg {} \
             sender {sender_id} date {msg_date} age_secs {age_secs}",
            command.name,
            message.id()
        );
        return;
    }
    // One execution per message, ever (in-process): own result
    // edits must not re-trigger as new commands.
    {
        let mut guard = in_flight.lock().unwrap();
        if guard.len() > 10000 { guard.clear(); }
        if !guard.insert((chat_id, message.id())) {
            eprintln!(
                "musemaid: command dropped (duplicate) name {} chat {chat_id} msg {} \
                 sender {sender_id} edited {edited} age_secs {age_secs}",
                command.name,
                message.id()
            );
            return;
        }
    }
    let result = dispatch(
        &message, command, via_sudo, public_sum_flag, is_self, self_id, sender_id,
        chat_id, &entry, transport,
    )
    .await;
    if let Err(e) = result {
        eprintln!("musemaid: dispatch failed in chat {chat_id}: {e}");
    }
}

#[allow(clippy::too_many_arguments)]
async fn dispatch(
    message: &Message,
    command: ParsedCommand,
    via_sudo: bool,
    public_sum: bool,
    is_self: bool,
    self_id: i64,
    sender_id: i64,
    chat_id: i64,
    entry: &CommandEntry,
    transport: &Transport,
) -> Result<(), String> {
    let chat_peer = peer_ref_of(message)
        .await
        .ok_or_else(|| "cannot resolve chat peer".to_string())?;
    let (chat_kind, chat_title, chat_username) = chat_facts(message.peer());
    let (sender_first, sender_last, sender_username, sender_is_bot, sender_peer) =
        match message.sender() {
            Some(Peer::User(user)) => (
                user.first_name().map(str::to_string),
                user.last_name().map(str::to_string),
                user.username().map(str::to_string),
                user.is_bot(),
                user.to_ref().await.ok().flatten(),
            ),
            Some(peer) => (
                peer.name().map(str::to_string),
                None,
                peer.username().map(str::to_string),
                false,
                peer.to_ref().await.ok().flatten(),
            ),
            None => (None, None, None, false, None),
        };
    let reply = match reply_to_message_id_of(message) {
        Some(_) => match transport.client.get_reply_to_message(message).await {
            Ok(Some(reply_msg)) => Some(reply_snapshot(&reply_msg).await),
            Ok(None) => None,
            Err(e) => {
                eprintln!("musemaid: fetch reply failed: {e}");
                None
            }
        },
        None => None,
    };
    let inv = Invocation {
        chat_id,
        chat_peer,
        chat_kind,
        chat_title,
        chat_username,
        chat_protected: false,
        message_id: message.id(),
        sender_id,
        sender_peer,
        sender_first_name: sender_first,
        sender_last_name: sender_last,
        sender_username,
        sender_is_bot,
        is_group_chat: matches!(chat_kind, ChatKind::Group | ChatKind::Supergroup),
        is_self,
        via_sudo,
        public_sum,
        self_id,
        reply_to_message_id: reply_to_message_id_of(message),
        reply,
        thread_id: thread_id_of(message),
        prefix: command.prefix.clone(),
        command,
    };
    let actions = entry.handler.handle(&inv, transport).await;
    execute_actions(transport, &inv, actions).await;
    Ok(())
}

async fn peer_ref_of(message: &Message) -> Option<PeerRef> {
    if let Some(peer) = message.peer() {
        if let Ok(Some(peer_ref)) = peer.to_ref().await {
            return Some(peer_ref);
        }
    }
    Some(message.peer_id().to_ambient_ref())
}

fn chat_facts(peer: Option<&Peer>) -> (ChatKind, Option<String>, Option<String>) {
    match peer {
        Some(Peer::User(user)) => (
            if user.is_bot() { ChatKind::Bot } else { ChatKind::Private },
            user.first_name().map(str::to_string),
            user.username().map(str::to_string),
        ),
        Some(Peer::Group(group)) => (
            if group.is_megagroup() {
                ChatKind::Supergroup
            } else {
                ChatKind::Group
            },
            group.title().map(str::to_string),
            group.username().map(str::to_string),
        ),
        Some(Peer::Channel(channel)) => (
            ChatKind::Channel,
            Some(channel.title().to_string()),
            channel.username().map(str::to_string),
        ),
        _ => (ChatKind::Other, None, None),
    }
}

fn thread_id_of(message: &Message) -> Option<i32> {
    match message.reply_header() {
        Some(tl::enums::MessageReplyHeader::Header(header)) => thread_id_from_header(
            header.forum_topic,
            header.reply_to_msg_id,
            header.reply_to_top_id,
        ),
        _ => None,
    }
}

/// Forum topic / thread id from a reply header. Topic messages
/// normally carry `reply_to_top_id`; a top-level topic message
/// may only carry `forum_topic` with `reply_to_msg_id` set to
/// the topic root, so fall back to that (Telegram Desktop's
/// TopicRootFromMessage does the same). General-topic messages
/// carry neither and stay `None`.
fn thread_id_from_header(
    forum_topic: bool,
    reply_to_msg_id: Option<i32>,
    reply_to_top_id: Option<i32>,
) -> Option<i32> {
    reply_to_top_id.or(if forum_topic { reply_to_msg_id } else { None })
}

/// Direct reply target from a reply header. A top-level forum
/// topic message's header points at the topic root; that is
/// topic membership, not a reply — treating it as one makes
/// `-prune` without a reply target the whole topic (and adds
/// the topic root to the delete list). Pyrogram normalizes
/// `reply_to_message_id` the same way.
fn reply_to_from_header(
    forum_topic: bool,
    reply_to_msg_id: Option<i32>,
    reply_to_top_id: Option<i32>,
) -> Option<i32> {
    if forum_topic
        && reply_to_msg_id.is_some()
        && reply_to_msg_id
            == thread_id_from_header(forum_topic, reply_to_msg_id, reply_to_top_id)
    {
        None
    } else {
        reply_to_msg_id
    }
}

/// Normalized direct-reply target of a message (see
/// `reply_to_from_header`); grammers' `reply_to_message_id`
/// returns the raw header value, topic root included.
pub fn reply_to_message_id_of(message: &Message) -> Option<i32> {
    match message.reply_header() {
        Some(tl::enums::MessageReplyHeader::Header(header)) => reply_to_from_header(
            header.forum_topic,
            header.reply_to_msg_id,
            header.reply_to_top_id,
        ),
        _ => message.reply_to_message_id(),
    }
}

/// `inputReplyToMessage` for a send: into a topic by replying
/// to its root; replying to a message inside a topic also sets
/// `top_msg_id`, except for the General topic (id 1) and when
/// the replied-to message is the topic root itself
/// (core.telegram.org/api/forum).
fn input_reply_to(
    reply_to: Option<i32>,
    message_thread_id: Option<i32>,
) -> Option<tl::enums::InputReplyTo> {
    let thread = message_thread_id.filter(|id| *id != 1);
    let (reply_to_msg_id, top_msg_id) = match (reply_to, thread) {
        (Some(reply), Some(topic)) if reply != topic => (reply, Some(topic)),
        (Some(reply), _) => (reply, None),
        (None, Some(topic)) => (topic, None),
        (None, None) => return None,
    };
    Some(
        tl::types::InputReplyToMessage {
            reply_to_msg_id,
            top_msg_id,
            reply_to_peer_id: None,
            quote_text: None,
            quote_entities: None,
            quote_offset: None,
            monoforum_peer_id: None,
            todo_item_id: None,
            poll_option: None,
            quote_rich: None,
        }
        .into(),
    )
}

/// Unique-enough `random_id` for raw TL sends (grammers keeps
/// its generator crate-private): nanosecond clock plus a
/// process-wide counter so same-nanosecond sends still differ.
fn generate_random_id() -> i64 {
    use std::sync::atomic::{AtomicI64, Ordering};
    static COUNTER: AtomicI64 = AtomicI64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or_default();
    nanos ^ COUNTER.fetch_add(1, Ordering::Relaxed).wrapping_mul(0x9E37_79B9_7F4A_7C15u64 as i64)
}

/// Id of the message a raw TL send created, from its updates.
fn sent_message_id(updates: &tl::enums::Updates, random_id: i64) -> Option<i32> {
    match updates {
        tl::enums::Updates::UpdateShortSentMessage(sent) => Some(sent.id),
        tl::enums::Updates::Updates(updates) => updates
            .updates
            .iter()
            .find_map(|update| match update {
                tl::enums::Update::MessageId(u) if u.random_id == random_id => Some(u.id),
                _ => None,
            })
            .or_else(|| {
                updates.updates.iter().find_map(|update| {
                    let message = match update {
                        tl::enums::Update::NewMessage(u) => &u.message,
                        tl::enums::Update::NewChannelMessage(u) => &u.message,
                        _ => return None,
                    };
                    Some(match message {
                        tl::enums::Message::Message(m) => m.id,
                        tl::enums::Message::Service(m) => m.id,
                        tl::enums::Message::Empty(m) => m.id,
                    })
                })
            }),
        _ => None,
    }
}

async fn reply_snapshot(message: &Message) -> ReplySnapshot {
    let (sender_id, sender_is_chat, first, last, username, is_bot, dc, chat_title, peer_ref) =
        match message.sender() {
            Some(Peer::User(user)) => (
                user.id().bare_id(),
                false,
                user.first_name().map(str::to_string),
                user.last_name().map(str::to_string),
                user.username().map(str::to_string),
                user.is_bot(),
                user.photo().map(|p| p.dc_id as u8),
                None,
                user.to_ref().await.ok().flatten(),
            ),
            Some(peer) => (
                peer.id().bot_api_dialog_id(),
                true,
                None,
                None,
                peer.username().map(str::to_string),
                false,
                None,
                peer.name().map(str::to_string),
                peer.to_ref().await.ok().flatten(),
            ),
            None => (
                message.sender_id().and_then(|id| id.bot_api_dialog_id()),
                message
                    .sender_id()
                    .is_some_and(|id| id.kind() != PeerKind::User),
                None,
                None,
                None,
                false,
                None,
                None,
                None,
            ),
        };
    let entities = message
        .fmt_entities()
        .map(|entities| {
            entities
                .iter()
                .map(|e| entity_span(e))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    ReplySnapshot {
        message_id: message.id(),
        sender_id,
        sender_peer: peer_ref,
        sender_is_chat,
        sender_first_name: first,
        sender_last_name: last,
        sender_username: username,
        sender_is_bot: is_bot,
        sender_dc: dc,
        sender_chat_title: chat_title,
        text: message.text().to_string(),
        entities,
        media: message.media().map(|m| media_snapshot(&m)),
        forward: message.forward_header().map(|h| forward_snapshot(&h)),
        thread_id: thread_id_of(message),
        date_unix: message.date().as_second(),
    }
}

fn entity_span(entity: &tl::enums::MessageEntity) -> (usize, usize) {
    use tl::enums::MessageEntity as E;
    let (offset, length) = match entity {
        E::Unknown(e) => (e.offset, e.length),
        E::Mention(e) => (e.offset, e.length),
        E::Hashtag(e) => (e.offset, e.length),
        E::BotCommand(e) => (e.offset, e.length),
        E::Url(e) => (e.offset, e.length),
        E::Email(e) => (e.offset, e.length),
        E::Bold(e) => (e.offset, e.length),
        E::Italic(e) => (e.offset, e.length),
        E::Code(e) => (e.offset, e.length),
        E::Pre(e) => (e.offset, e.length),
        E::TextUrl(e) => (e.offset, e.length),
        E::MentionName(e) => (e.offset, e.length),
        E::InputMessageEntityMentionName(e) => (e.offset, e.length),
        E::Phone(e) => (e.offset, e.length),
        E::Cashtag(e) => (e.offset, e.length),
        E::Underline(e) => (e.offset, e.length),
        E::Strike(e) => (e.offset, e.length),
        E::BankCard(e) => (e.offset, e.length),
        E::Spoiler(e) => (e.offset, e.length),
        E::CustomEmoji(e) => (e.offset, e.length),
        E::Blockquote(e) => (e.offset, e.length),
        _ => (0, 0),
    };
    (offset.max(0) as usize, length.max(0) as usize)
}

fn media_snapshot(media: &Media) -> MediaSnapshot {
    match media {
        Media::Photo(_) => MediaSnapshot::Photo,
        Media::Document(doc) => MediaSnapshot::Document {
            mime_type: doc.mime_type().map(str::to_string),
            file_name: doc.name().map(str::to_string),
            is_animated: doc.is_animated(),
        },
        Media::Sticker(_) => MediaSnapshot::Sticker,
        Media::Contact(_) => MediaSnapshot::Contact,
        Media::Poll(_) => MediaSnapshot::Poll,
        Media::Geo(_) => MediaSnapshot::Geo,
        Media::Dice(_) => MediaSnapshot::Dice,
        Media::Venue(_) => MediaSnapshot::Venue,
        Media::WebPage(_) => MediaSnapshot::WebPage,
        _ => MediaSnapshot::Other,
    }
}

fn forward_snapshot(header: &tl::enums::MessageFwdHeader) -> ForwardSnapshot {
    let tl::enums::MessageFwdHeader::Header(h) = header;
    let (from_user_id, from_chat_id) = match &h.from_id {
        Some(tl::enums::Peer::User(u)) => (Some(u.user_id), None),
        Some(tl::enums::Peer::Chat(c)) => (None, Some(-c.chat_id)),
        Some(tl::enums::Peer::Channel(c)) => {
            (None, Some(-1_000_000_000_000 - c.channel_id))
        }
        None => (None, None),
    };
    ForwardSnapshot {
        from_user_id,
        from_chat_id,
        from_chat_title: None,
        from_chat_username: None,
        sender_name: h.from_name.clone(),
        from_message_id: h.channel_post,
    }
}

// ------------------------------------------------------------------
// Markdown / HTML -> entities
//
// grammers' `markdown`/`html` InputMessage builders are behind
// cargo features this crate does not enable, so parse the subset
// MuseMaid output uses (pyrogram markdown: **bold**, __italic__,
// --strike--, `code`, ```pre```, [text](url), ||spoiler||) into
// text + entities with UTF-16 offsets, like Telegram expects.
// ------------------------------------------------------------------

fn utf16_len(s: &str) -> i32 {
    s.chars().map(|c| c.len_utf16() as i32).sum()
}

pub fn markdown_input(text: &str) -> InputMessage {
    let (plain, entities) = parse_markdown(text);
    InputMessage::new().text(plain).fmt_entities(entities)
}

pub fn html_input(text: &str) -> InputMessage {
    let (plain, entities) = parse_html(text);
    InputMessage::new().text(plain).fmt_entities(entities)
}

/// Drop C0/C1 control chars (ESC from ANSI-colored shell output
/// etc.) except \n/\t. Telegram sanitizes messages containing
/// them and formatting entities get lost (-sh output rendered
/// as plain text with auto-detected links).
fn strip_controls(s: &str) -> String {
    s.chars()
        .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
        .collect()
}

/// Characters a `\` can escape in plain markdown text. Must stay
/// in sync with `musemaid_core::markdown::escape`.
const MD_ESCAPABLE: &[char] = &['\\', '`', '*', '_', '-', '|', '[', ']', '(', ')'];

/// Resolve `\`-escapes of [`MD_ESCAPABLE`] characters; a backslash
/// before anything else stays literal (paths, `\n`, regexes).
fn unescape_markdown(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(&next) = chars.peek() {
                if MD_ESCAPABLE.contains(&next) {
                    out.push(next);
                    chars.next();
                    continue;
                }
            }
        }
        out.push(c);
    }
    out
}

/// Resolve `` \` `` inside code/pre content (the only escape
/// `musemaid_core::markdown::escape_code` produces); every other
/// backslash stays literal so shell output round-trips.
fn unescape_code(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && chars.peek() == Some(&'`') {
            out.push('`');
            chars.next();
        } else {
            out.push(c);
        }
    }
    out
}

/// Byte index of the next unescaped `` ` `` at or after `from`
/// (`` \` `` is content, not a delimiter), if any.
fn find_code_close(text: &str, from: usize) -> Option<usize> {
    let mut i = from;
    while i < text.len() {
        if text[i..].starts_with("\\`") {
            i += 2;
        } else if text[i..].starts_with('`') {
            return Some(i);
        } else {
            i += text[i..].chars().next().unwrap().len_utf8();
        }
    }
    None
}

/// Byte index of the next unescaped ``` fence at or after `from`.
fn find_pre_close(text: &str, from: usize) -> Option<usize> {
    let mut i = from;
    while i < text.len() {
        if text[i..].starts_with("\\`") {
            i += 2;
        } else if text[i..].starts_with("```") {
            return Some(i);
        } else {
            i += text[i..].chars().next().unwrap().len_utf8();
        }
    }
    None
}

/// Find a closing emphasis marker whose content is non-empty and
/// does not end in whitespace (flanking rule). Without it, plain
/// text like `--help --version`, `a || b || c` or `2 ** 3 ** 4`
/// would be eaten as strike/spoiler/bold. Returns the byte index
/// of the closing marker within `rest` (which starts just after
/// the opening marker).
fn find_emphasis_close(rest: &str, marker: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(rel) = rest[from..].find(marker) {
        let end = from + rel;
        let inner = &rest[..end];
        if !inner.is_empty()
            && !inner.chars().last().unwrap().is_whitespace()
        {
            return Some(end);
        }
        from = end + marker.len();
    }
    None
}

fn parse_markdown(text: &str) -> (String, Vec<tl::enums::MessageEntity>) {
    let mut out = String::new();
    let mut entities = Vec::new();
    // Byte offset into `text` (entity offsets/lengths are UTF-16
    // units into `out`, computed separately). Mixing char and
    // byte indices here used to skip text after multibyte spans.
    let mut i = 0;
    while i < text.len() {
        let rest = &text[i..];
        // \-escape: literal marker character, never formatting.
        if rest.starts_with('\\') {
            if let Some(next) = rest[1..].chars().next() {
                if MD_ESCAPABLE.contains(&next) {
                    out.push(next);
                    i += 1 + next.len_utf8();
                    continue;
                }
            }
        }
        // ```pre``` (optional language line)
        if rest.starts_with("```") {
            if let Some(close) = find_pre_close(rest, 3) {
                let inner = &rest[3..close];
                let (lang, body) = match inner.split_once('\n') {
                    Some((first, body))
                        if !first.contains(' ') && first.len() <= 20 =>
                    {
                        (first.to_string(), body)
                    }
                    _ => (String::new(), inner),
                };
                // Telegram trims trailing whitespace from the
                // message text; a Pre entity extending into the
                // trimmed tail is out of bounds and the server
                // silently drops it (-sh rendered plain). Trim
                // the body's trailing newlines so offset+length
                // stays inside the stored text.
                let body = unescape_code(&strip_controls(body));
                let body = body.trim_end_matches('\n').to_string();
                let offset = utf16_len(&out);
                let length = utf16_len(&body);
                out += &body;
                if length > 0 {
                    entities.push(tl::enums::MessageEntity::Pre(
                        tl::types::MessageEntityPre { offset, length, language: lang },
                    ));
                }
                i += close + 3;
                continue;
            }
        }
        // [text](url); label and url may contain \-escapes
        // (musemaid_core::markdown::escape / escape_url), which
        // must not terminate either part early.
        if rest.starts_with('[') {
            if let Some((label_raw, url_raw, consumed)) = scan_link(rest) {
                let label = strip_controls(&unescape_markdown(label_raw));
                let url = unescape_markdown(url_raw);
                if !label.is_empty()
                    && !url.is_empty()
                    && !url.chars().any(|c| c.is_whitespace() || c.is_control())
                {
                    let offset = utf16_len(&out);
                    let length = utf16_len(&label);
                    out += &label;
                    entities.push(tl::enums::MessageEntity::TextUrl(
                        tl::types::MessageEntityTextUrl {
                            offset,
                            length,
                            url,
                        },
                    ));
                    i += consumed;
                    continue;
                }
            }
        }
        // ***bold-italic*** (dc's ***Note*** line)
        if rest.starts_with("***")
            && rest[3..].chars().next().is_some_and(|c| !c.is_whitespace())
        {
            if let Some(end) = find_emphasis_close(&rest[3..], "***") {
                let inner = &rest[3..3 + end];
                let (plain, mut inner_entities) = parse_markdown(inner);
                let offset = utf16_len(&out);
                for entity in &mut inner_entities {
                    shift_entity(entity, offset);
                }
                entities.extend(inner_entities);
                out += &plain;
                let length = utf16_len(&plain);
                if length > 0 {
                    entities.push(tl::enums::MessageEntity::Bold(
                        tl::types::MessageEntityBold { offset, length },
                    ));
                    entities.push(tl::enums::MessageEntity::Italic(
                        tl::types::MessageEntityItalic { offset, length },
                    ));
                }
                i += 3 + end + 3;
                continue;
            }
        }
        // **bold** __italic__ --strike-- ||spoiler||
        let mut matched = false;
        for (marker, kind) in
            [("**", 0u8), ("__", 1), ("--", 2), ("||", 3)]
        {
            if rest.starts_with(marker)
                && rest[2..]
                    .chars()
                    .next()
                    .is_some_and(|c| !c.is_whitespace())
            {
                if let Some(end) = find_emphasis_close(&rest[2..], marker) {
                    let inner = &rest[2..2 + end];
                    let (plain, mut inner_entities) =
                        parse_markdown(inner);
                    let offset = utf16_len(&out);
                    for entity in &mut inner_entities {
                        shift_entity(entity, offset);
                    }
                    entities.extend(inner_entities);
                    out += &plain;
                    let length = utf16_len(&plain);
                    if length > 0 {
                        entities.push(match kind {
                            0 => tl::enums::MessageEntity::Bold(
                                tl::types::MessageEntityBold { offset, length },
                            ),
                            1 => tl::enums::MessageEntity::Italic(
                                tl::types::MessageEntityItalic { offset, length },
                            ),
                            2 => tl::enums::MessageEntity::Strike(
                                tl::types::MessageEntityStrike { offset, length },
                            ),
                            _ => tl::enums::MessageEntity::Spoiler(
                                tl::types::MessageEntitySpoiler { offset, length },
                            ),
                        });
                    }
                    i += 2 + end + 2;
                    matched = true;
                    break;
                }
            }
        }
        if matched {
            continue;
        }
        // `code` (content may contain \` escapes)
        if rest.starts_with('`') && !rest.starts_with("```") {
            if let Some(close) = find_code_close(rest, 1) {
                if close > 1 {
                    let inner =
                        unescape_code(&strip_controls(&rest[1..close]));
                    let offset = utf16_len(&out);
                    let length = utf16_len(&inner);
                    out += &inner;
                    if length > 0 {
                        entities.push(tl::enums::MessageEntity::Code(
                            tl::types::MessageEntityCode { offset, length },
                        ));
                    }
                    i += close + 1;
                    continue;
                }
            }
        }
        let c = rest.chars().next().unwrap();
        if c == '\n' || c == '\t' || !c.is_control() {
            out.push(c);
        }
        i += c.len_utf8();
    }
    (out, entities)
}

/// Scan `[label](url)` at the start of `rest`, honouring
/// `\`-escapes in both parts. Returns (label, url, bytes consumed).
fn scan_link(rest: &str) -> Option<(&str, &str, usize)> {
    debug_assert!(rest.starts_with('['));
    let mut i = 1;
    let label_end = loop {
        if i >= rest.len() {
            return None;
        }
        if rest[i..].starts_with("](") {
            break i;
        }
        if rest[i..].starts_with('\\')
            && rest[i + 1..]
                .chars()
                .next()
                .is_some_and(|c| MD_ESCAPABLE.contains(&c))
        {
            i += 1 + rest[i + 1..].chars().next().unwrap().len_utf8();
        } else {
            i += rest[i..].chars().next().unwrap().len_utf8();
        }
    };
    let url_start = label_end + 2;
    let mut j = url_start;
    loop {
        if j >= rest.len() {
            return None;
        }
        if rest[j..].starts_with(')') {
            return Some((
                &rest[1..label_end],
                &rest[url_start..j],
                j + 1,
            ));
        }
        if rest[j..].starts_with('\\')
            && rest[j + 1..]
                .chars()
                .next()
                .is_some_and(|c| MD_ESCAPABLE.contains(&c))
        {
            j += 1 + rest[j + 1..].chars().next().unwrap().len_utf8();
        } else {
            j += rest[j..].chars().next().unwrap().len_utf8();
        }
    }
}

fn shift_entity(entity: &mut tl::enums::MessageEntity, by: i32) {
    use tl::enums::MessageEntity as E;
    match entity {
        E::Bold(e) => e.offset += by,
        E::Italic(e) => e.offset += by,
        E::Strike(e) => e.offset += by,
        E::Spoiler(e) => e.offset += by,
        E::Code(e) => e.offset += by,
        E::Pre(e) => e.offset += by,
        E::TextUrl(e) => e.offset += by,
        E::Underline(e) => e.offset += by,
        _ => {}
    }
}

/// Decode the HTML entities MuseMaid producers emit
/// (`html.escape` output: &amp; &lt; &gt; &quot; &#x27;) plus
/// &apos; and numeric &#NN; / &#xHH; forms. Single pass, so
/// `&amp;lt;` decodes to `&lt;`, not `<`. Unknown entities stay
/// literal.
fn decode_html_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out += &rest[..amp];
        rest = &rest[amp..];
        let Some(semi) = rest.find(';').filter(|&n| n <= 10) else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let entity = &rest[1..semi];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => entity
                .strip_prefix("#x")
                .or_else(|| entity.strip_prefix("#X"))
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                .or_else(|| {
                    entity
                        .strip_prefix('#')
                        .and_then(|dec| dec.parse::<u32>().ok())
                })
                .and_then(char::from_u32),
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &rest[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out += rest;
    out
}

/// Minimal HTML: <b> <i> <u> <s> <code> <pre> <a href="..">, with
/// entity unescaping (see [`decode_html_entities`]). Unknown tags
/// are dropped; a `<` that does not start a tag (`a < b`, `<3`)
/// stays literal instead of eating text up to the next `>`.
fn parse_html(text: &str) -> (String, Vec<tl::enums::MessageEntity>) {
    let mut out = String::new();
    let mut entities = Vec::new();
    let mut stack: Vec<(String, i32, Option<String>)> = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        // A tag is `<` + optional `/` + ASCII letter ... `>`.
        let tag_body = rest.strip_prefix('<').and_then(|r| {
            let name_start = r.strip_prefix('/').unwrap_or(r);
            name_start
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic())
                .then(|| r.find('>').map(|end| &r[..end]))
                .flatten()
        });
        if let Some(tag) = tag_body {
            rest = &rest[tag.len() + 2..];
            if let Some(name) = tag.strip_prefix('/') {
                let name = name.trim().to_ascii_lowercase();
                if let Some(pos) =
                    stack.iter().rposition(|(n, _, _)| *n == name)
                {
                    let (_, offset, href) = stack.remove(pos);
                    let length = utf16_len(&out) - offset;
                    if length > 0 {
                        let entity = match name.as_str() {
                            "b" | "strong" => Some(tl::enums::MessageEntity::Bold(
                                tl::types::MessageEntityBold { offset, length },
                            )),
                            "i" | "em" => Some(tl::enums::MessageEntity::Italic(
                                tl::types::MessageEntityItalic { offset, length },
                            )),
                            "u" => Some(tl::enums::MessageEntity::Underline(
                                tl::types::MessageEntityUnderline { offset, length },
                            )),
                            "s" | "del" => Some(tl::enums::MessageEntity::Strike(
                                tl::types::MessageEntityStrike { offset, length },
                            )),
                            "code" => Some(tl::enums::MessageEntity::Code(
                                tl::types::MessageEntityCode { offset, length },
                            )),
                            "pre" => Some(tl::enums::MessageEntity::Pre(
                                tl::types::MessageEntityPre {
                                    offset,
                                    length,
                                    language: String::new(),
                                },
                            )),
                            "a" => href.map(|url| {
                                tl::enums::MessageEntity::TextUrl(
                                    tl::types::MessageEntityTextUrl {
                                        offset,
                                        length,
                                        url,
                                    },
                                )
                            }),
                            _ => None,
                        };
                        if let Some(entity) = entity {
                            entities.push(entity);
                        }
                    }
                }
            } else {
                let name = tag
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_end_matches('/')
                    .to_ascii_lowercase();
                let href = if name == "a" {
                    tag.split("href=")
                        .nth(1)
                        .map(|v| {
                            decode_html_entities(
                                v.trim()
                                    .trim_matches(|c| c == '"' || c == '\'')
                                    .split(|c| c == '"' || c == '\'' || c == ' ')
                                    .next()
                                    .unwrap_or(""),
                            )
                        })
                        .filter(|v| !v.is_empty())
                } else {
                    None
                };
                if name == "br" {
                    out.push('\n');
                } else if !tag.ends_with('/') {
                    stack.push((name, utf16_len(&out), href));
                }
            }
            continue;
        }
        // Text chunk up to the next tag.
        let end = if rest.starts_with('<') {
            rest[1..].find('<').map(|n| n + 1).unwrap_or(rest.len())
        } else {
            rest.find('<').unwrap_or(rest.len())
        };
        let chunk = &rest[..end];
        out += &decode_html_entities(chunk);
        rest = &rest[chunk.len()..];
    }
    (out, entities)
}

// SIGINT/SIGTERM without tokio's `signal` feature (not enabled in
// this crate's Cargo.toml): a tiny extern handler flipping a flag
// the update loop polls.
static SIGNAL_RECEIVED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

extern "C" fn on_signal(_signum: i32) {
    SIGNAL_RECEIVED.store(true, std::sync::atomic::Ordering::Relaxed);
}

fn install_signal_handlers() {
    #[cfg(unix)]
    unsafe {
        extern "C" {
            fn signal(signum: i32, handler: usize) -> usize;
        }
        signal(2, on_signal as *const () as usize); // SIGINT
        signal(15, on_signal as *const () as usize); // SIGTERM
    }
}

fn signal_received() -> bool {
    SIGNAL_RECEIVED.load(std::sync::atomic::Ordering::Relaxed)
}


#[cfg(test)]
mod tests {
    use super::*;

    struct EchoHandler;
    impl CommandHandler for EchoHandler {
        fn handle<'a>(
            &'a self,
            inv: &'a Invocation,
            _transport: &'a Transport,
        ) -> BoxFuture<'a, Vec<Action>> {
            let text = inv.command.raw_args.clone();
            Box::pin(async move { vec![Action::Edit(text)] })
        }
    }

    fn registry() -> CommandRegistry {
        let mut r = CommandRegistry::new();
        r.register(CommandMeta::new("dc", "dc"), Arc::new(EchoHandler));
        r.register(CommandMeta::new("sum", "sum"), Arc::new(EchoHandler));
        r.register(
            CommandMeta::new("sh", "shell").need_admin(true).builtin(),
            Arc::new(EchoHandler),
        );
        r.register(
            CommandMeta::new("nmsl", "").need_admin(true).groups_only(true),
            Arc::new(EchoHandler),
        );
        r
    }

    struct AllowList(Vec<i64>);
    impl SudoAuthorizer for AllowList {
        fn authorize(&self, sender_id: i64, chat_id: i64, _permission: &str) -> bool {
            self.0.contains(&sender_id) || self.0.contains(&chat_id)
        }
    }

    fn facts<'a>(text: &'a str, is_self: bool) -> MessageFacts<'a> {
        MessageFacts {
            text,
            chat_id: -1001,
            chat_title: Some("Group"),
            sender_id: if is_self { 42 } else { 7 },
            sender_is_bot: false,
            is_group_chat: true,
            is_self,
            via_bot: false,
            forwarded: false,
            edited: false,
        }
    }

    fn no_alias(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn own_dash_command_runs_tilde_does_not() {
        let r = registry();
        let auth = AllowList(vec![]);
        match gate(&facts("-dc", true), "-", "-", &r, &auth, &no_alias, &PublicSumPolicy::default()) {
            GateDecision::Run { command, via_sudo, .. } => {
                assert_eq!(command.name, "dc");
                assert!(!via_sudo);
            }
            other => panic!("expected Run, got {other:?}"),
        }
        // Old `~` prefix no longer triggers.
        assert_eq!(
            gate(&facts("~dc", true), "-", "-", &r, &auth, &no_alias, &PublicSumPolicy::default()),
            GateDecision::Ignore("not_a_command")
        );
        assert_eq!(
            gate(&facts("-nope", true), "-", "-", &r, &auth, &no_alias, &PublicSumPolicy::default()),
            GateDecision::Ignore("unknown_command")
        );
    }

    #[test]
    fn sudo_requires_authorization_and_permission_name() {
        let r = registry();
        let nobody = AllowList(vec![]);
        assert_eq!(
            gate(&facts("-dc", false), "-", "-", &r, &nobody, &no_alias, &PublicSumPolicy::default()),
            GateDecision::Ignore("sudo_not_authorized")
        );
        let sudo = AllowList(vec![7]);
        match gate(&facts("-sh ls", false), "-", "-", &r, &sudo, &no_alias, &PublicSumPolicy::default()) {
            GateDecision::Run { via_sudo, .. } => assert!(via_sudo),
            other => panic!("expected Run, got {other:?}"),
        }
        // need_admin changes only the permission root.
        assert_eq!(permission_name(true, true, "dme"), "plugins_root.dme");
        assert_eq!(permission_name(true, false, "dc"), "plugins.dc");
        assert_eq!(permission_name(false, true, "sh"), "system.sh");
        assert_eq!(permission_name(false, false, "help"), "modules.help");
    }

    #[test]
    fn public_sum_only_in_allowlisted_group() {
        let r = registry();
        let nobody = AllowList(vec![]);
        let policy = PublicSumPolicy {
            chat_ids: vec![-1001],
            chat_titles: vec![],
            ..Default::default()
        };
        // Member -sum in allowlisted group runs without sudo.
        match gate(&facts("-sum 50", false), "-", "-", &r, &nobody, &no_alias, &policy) {
            GateDecision::Run { command, via_sudo, .. } => {
                assert_eq!(command.name, "sum");
                assert!(via_sudo);
            }
            other => panic!("expected Run, got {other:?}"),
        }
        // Other commands stay sudo-gated in the same group.
        assert_eq!(
            gate(&facts("-dc", false), "-", "-", &r, &nobody, &no_alias, &policy),
            GateDecision::Ignore("sudo_not_authorized")
        );
        // Same command in another group: denied.
        let mut other_chat = facts("-sum", false);
        other_chat.chat_id = -2002;
        assert_eq!(
            gate(&other_chat, "-", "-", &r, &nobody, &no_alias, &policy),
            GateDecision::Ignore("sudo_not_authorized")
        );
        // Title allowlist works; bots and edits do not.
        let by_title = PublicSumPolicy {
            chat_ids: vec![],
            chat_titles: vec!["Group".into()],
            ..Default::default()
        };
        assert!(matches!(
            gate(&facts("-sum", false), "-", "-", &r, &nobody, &no_alias, &by_title),
            GateDecision::Run { .. }
        ));
        let mut bot = facts("-sum", false);
        bot.sender_is_bot = true;
        assert_eq!(
            gate(&bot, "-", "-", &r, &nobody, &no_alias, &policy),
            GateDecision::Ignore("sudo_not_authorized")
        );
        let mut edited = facts("-sum", false);
        edited.edited = true;
        assert_eq!(
            gate(&edited, "-", "-", &r, &nobody, &no_alias, &policy),
            GateDecision::Ignore("sudo_not_authorized")
        );
        // Anonymous admin / send-as-channel: sender_id <= 0.
        let mut anon = facts("-sum", false);
        anon.sender_id = -1001;
        assert_eq!(
            gate(&anon, "-", "-", &r, &nobody, &no_alias, &policy),
            GateDecision::Ignore("sudo_not_authorized")
        );
        // Channel with matching title is not a group chat.
        let mut channel = facts("-sum", false);
        channel.is_group_chat = false;
        assert_eq!(
            gate(&channel, "-", "-", &r, &nobody, &no_alias, &by_title),
            GateDecision::Ignore("sudo_not_authorized")
        );
        // Private chat never public.
        let mut private = facts("-sum", false);
        private.chat_id = 7;
        assert_eq!(
            gate(&private, "-", "-", &r, &nobody, &no_alias, &policy),
            GateDecision::Ignore("sudo_not_authorized")
        );
    }

    #[test]
    fn via_bot_forwarded_and_groups_only_are_ignored() {
        let r = registry();
        let auth = AllowList(vec![7]);
        let mut f = facts("-dc", true);
        f.via_bot = true;
        assert_eq!(
            gate(&f, "-", "-", &r, &auth, &no_alias, &PublicSumPolicy::default()),
            GateDecision::Ignore("via_bot")
        );
        f.via_bot = false;
        f.forwarded = true;
        assert_eq!(
            gate(&f, "-", "-", &r, &auth, &no_alias, &PublicSumPolicy::default()),
            GateDecision::Ignore("forwarded")
        );
        let mut private = facts("-nmsl", true);
        private.chat_id = 42;
        assert_eq!(
            gate(&private, "-", "-", &r, &auth, &no_alias, &PublicSumPolicy::default()),
            GateDecision::Ignore("groups_only")
        );
    }

    #[test]
    fn alias_rewrites_command_name() {
        let r = registry();
        let auth = AllowList(vec![]);
        let alias = |name: &str| (name == "d").then(|| "dc".to_string());
        match gate(&facts("-d force", true), "-", "-", &r, &auth, &alias, &PublicSumPolicy::default()) {
            GateDecision::Run { command, .. } => {
                assert_eq!(command.name, "dc");
                assert_eq!(command.raw_args, "force");
            }
            other => panic!("expected Run, got {other:?}"),
        }
    }

    #[test]
    fn sh_markdown_pre_entity_and_control_strip() {
        // -sh output shape: header with inline code + fenced body.
        // ANSI ESC bytes in the body must not survive (they made
        // Telegram drop formatting) and the Pre entity must cover
        // exactly the body.
        let text = "`root`@htch-runtime ~\n> `#` curl ip-api.com\n\n```\n\u{1b}[39m{\n  \"query\": \"87.81.226.63\"\n}\n```";
        let (plain, entities) = parse_markdown(text);
        assert!(!plain.contains('\u{1b}'), "ESC leaked: {plain:?}");
        assert!(plain.contains("[39m{"));
        let pre: Vec<_> = entities
            .iter()
            .filter_map(|e| match e {
                tl::enums::MessageEntity::Pre(pre) => Some(pre),
                _ => None,
            })
            .collect();
        assert_eq!(pre.len(), 1);
        // Trailing newline trimmed: Telegram trims message tail
        // whitespace and drops out-of-bounds Pre entities.
        let body = "[39m{\n  \"query\": \"87.81.226.63\"\n}";
        assert_eq!(pre[0].offset, utf16_len("root@htch-runtime ~\n> # curl ip-api.com\n\n"));
        assert_eq!(pre[0].length, utf16_len(body));
        assert!(plain.ends_with(body));
        // Inline code entities for user and `#`.
        assert_eq!(
            entities
                .iter()
                .filter(|e| matches!(e, tl::enums::MessageEntity::Code(_)))
                .count(),
            2
        );
        // Multibyte body + trailing text: byte/char index mixup
        // used to eat the tail.
        let (plain, entities) =
            parse_markdown("```\n中文输出\n```\n尾巴 **粗**");
        assert_eq!(plain, "中文输出\n尾巴 粗");
        assert!(entities
            .iter()
            .any(|e| matches!(e, tl::enums::MessageEntity::Pre(_))));
        assert!(entities
            .iter()
            .any(|e| matches!(e, tl::enums::MessageEntity::Bold(_))));
        // -sh ls / regression: Pre must end exactly at text end.
        let (plain, entities) = parse_markdown(
            "`root`@htch-runtime ~\n> `#` ls /\n\n```\nbin\nvar\n```",
        );
        let pre = entities
            .iter()
            .find_map(|e| match e {
                tl::enums::MessageEntity::Pre(pre) => Some(pre),
                _ => None,
            })
            .expect("pre entity");
        assert_eq!(pre.offset + pre.length, utf16_len(&plain));
        assert!(plain.ends_with("bin\nvar"));
    }


    #[test]
    fn markdown_escapes_render_verbatim() {
        // Escaped markers (musemaid_core::markdown::escape output)
        // produce no entities and lose only the backslashes.
        let (plain, entities) =
            parse_markdown(r"a\*\*b \_\_c\-\- \|\|d\|\| \`e\` \[f\]\(g\) \\h");
        assert_eq!(plain, "a**b __c-- ||d|| `e` [f](g) \\h");
        assert!(entities.is_empty(), "{entities:?}");
        // Backslash before a non-marker stays literal.
        let (plain, _) = parse_markdown(r"C:\Users\nobody");
        assert_eq!(plain, r"C:\Users\nobody");
        // Escaped name inside intended formatting / link label:
        // the formatting applies, the name cannot break out.
        let (plain, entities) =
            parse_markdown(r"**a\*\*b** [x\]y](tg://user?id=1)");
        assert_eq!(plain, "a**b x]y");
        assert!(entities
            .iter()
            .any(|e| matches!(e, tl::enums::MessageEntity::Bold(_))));
        let url = entities.iter().find_map(|e| match e {
            tl::enums::MessageEntity::TextUrl(u) => Some(u.url.clone()),
            _ => None,
        });
        assert_eq!(url.as_deref(), Some("tg://user?id=1"));
        // Escaped ) inside a URL does not end the link.
        let (plain, entities) =
            parse_markdown(r"[x](https://example.com/a\)b)");
        assert_eq!(plain, "x");
        let url = entities.iter().find_map(|e| match e {
            tl::enums::MessageEntity::TextUrl(u) => Some(u.url.clone()),
            _ => None,
        });
        assert_eq!(url.as_deref(), Some("https://example.com/a)b"));
    }

    #[test]
    fn markdown_plain_text_is_not_eaten_as_formatting() {
        // CLI flags, shell operators and spaced math stay literal
        // (flanking rules), with no entities.
        for text in [
            "run --help --version now",
            "cmd || fallback || other",
            "2 ** 3 ** 4",
            "a __ b __ c",
            "[not a link] and [x](has space)",
        ] {
            let (plain, entities) = parse_markdown(text);
            assert_eq!(plain, text, "{text}");
            assert!(entities.is_empty(), "{text}: {entities:?}");
        }
        // Intended formatting still works, incl. ***bold-italic***.
        let (plain, entities) =
            parse_markdown("**b** __i__ --s-- ||sp|| ***both***");
        assert_eq!(plain, "b i s sp both");
        assert_eq!(entities.len(), 6, "{entities:?}");
    }

    #[test]
    fn markdown_code_and_pre_escapes_round_trip() {
        // \` inside code/pre is a literal backtick; other
        // backslashes survive (escape_code output round-trips).
        let (plain, entities) =
            parse_markdown("`a\\`b \\\\d` and ```\nx\\`\\`\\`y\n```");
        assert_eq!(plain, "a`b \\\\d and x```y");
        assert!(entities
            .iter()
            .any(|e| matches!(e, tl::enums::MessageEntity::Code(_))));
        assert!(entities
            .iter()
            .any(|e| matches!(e, tl::enums::MessageEntity::Pre(_))));
    }

    #[test]
    fn html_entities_and_stray_angle_brackets() {
        // html.escape output (incl. &#x27;) decodes back; href
        // entities decode too; stray `<` stays literal.
        let (plain, entities) = parse_html(
            "<b>a &lt;b&gt; &amp; &#x27;c&#x27;</b> \
             <a href=\"https://example.com/?a=1&amp;b=2\">x</a> \
             1 < 2 and <3",
        );
        assert_eq!(plain, "a <b> & 'c' x 1 < 2 and <3");
        let url = entities.iter().find_map(|e| match e {
            tl::enums::MessageEntity::TextUrl(u) => Some(u.url.clone()),
            _ => None,
        });
        assert_eq!(url.as_deref(), Some("https://example.com/?a=1&b=2"));
        // &amp;lt; is the literal text &lt;, not <.
        let (plain, _) = parse_html("&amp;lt;");
        assert_eq!(plain, "&lt;");
    }

    #[test]
    fn thread_id_from_reply_header() {
        // Normal topic message: top id present.
        assert_eq!(thread_id_from_header(true, Some(50), Some(7)), Some(7));
        // Top-level topic message: only forum_topic + root id.
        assert_eq!(thread_id_from_header(true, Some(7), None), Some(7));
        // Plain reply in a non-forum chat is not a thread.
        assert_eq!(thread_id_from_header(false, Some(50), None), None);
        // Comment thread outside a forum.
        assert_eq!(thread_id_from_header(false, Some(50), Some(42)), Some(42));
        // General topic / no header fields.
        assert_eq!(thread_id_from_header(false, None, None), None);
    }

    #[test]
    fn reply_to_from_reply_header() {
        // Top-level topic message: header points at topic root,
        // which is membership, not a reply.
        assert_eq!(reply_to_from_header(true, Some(7), Some(7)), None);
        assert_eq!(reply_to_from_header(true, Some(7), None), None);
        // Real reply inside a topic.
        assert_eq!(reply_to_from_header(true, Some(50), Some(7)), Some(50));
        // Plain reply / comment thread outside a forum.
        assert_eq!(reply_to_from_header(false, Some(50), None), Some(50));
        assert_eq!(reply_to_from_header(false, Some(42), Some(42)), Some(42));
        assert_eq!(reply_to_from_header(true, None, Some(7)), None);
    }

    #[test]
    fn input_reply_to_thread_mapping() {
        let fields = |reply_to, thread| match input_reply_to(reply_to, thread) {
            Some(tl::enums::InputReplyTo::Message(m)) => {
                Some((m.reply_to_msg_id, m.top_msg_id))
            }
            _ => None,
        };
        // Into a topic: reply to the topic root, no top_msg_id.
        assert_eq!(fields(None, Some(7)), Some((7, None)));
        // Replying within a topic: top_msg_id carries the topic.
        assert_eq!(fields(Some(50), Some(7)), Some((50, Some(7))));
        // Replying to the topic root itself: no top_msg_id.
        assert_eq!(fields(Some(7), Some(7)), Some((7, None)));
        // General topic sends/replies as a plain supergroup.
        assert_eq!(fields(None, Some(1)), None);
        assert_eq!(fields(Some(50), Some(1)), Some((50, None)));
        // No thread at all.
        assert_eq!(fields(None, None), None);
        assert_eq!(fields(Some(50), None), Some((50, None)));
    }

    #[test]
    fn restart_pending_roundtrip_and_complete_text() {
        let pending = RestartPending {
            chat_id: -1001234567890,
            message_id: 4242,
            text: "MuseMaid-Rust 重新启动。".into(),
            en: false,
        };
        assert_eq!(RestartPending::parse(&pending.serialize()), Some(pending.clone()));
        // Pre-i18n two-field record parses as zh; en roundtrips.
        assert_eq!(
            RestartPending::parse("-1001234567890 4242\nMuseMaid-Rust 重新启动。"),
            Some(pending.clone())
        );
        let en_pending = RestartPending { en: true, ..pending.clone() };
        assert_eq!(RestartPending::parse(&en_pending.serialize()), Some(en_pending));
        assert_eq!(
            restart_complete_text_lang("MuseMaid-Rust restarts.", true),
            "MuseMaid-Rust restarts.\n\n> MuseMaid-Rust has been restarted."
        );
        // Multi-line original text survives verbatim.
        let multi = RestartPending { text: "line1\nline2".into(), ..pending.clone() };
        assert_eq!(RestartPending::parse(&multi.serialize()), Some(multi));
        // Garbage / zero ids are not actionable (Python `cid and mid`).
        assert_eq!(RestartPending::parse(""), None);
        assert_eq!(RestartPending::parse("0 5\ntext"), None);
        assert_eq!(RestartPending::parse("123 0\ntext"), None);
        assert_eq!(RestartPending::parse("nope\ntext"), None);
        assert_eq!(
            restart_complete_text("MuseMaid-Rust 重新启动。"),
            "MuseMaid-Rust 重新启动。\n\n> MuseMaid-Rust 重启完成。"
        );
        // `-update` final confirmation replaces the in-progress
        // suffix; old-format pending records (written by the
        // pre-fix binary) parse and complete the same way.
        let update_pending = RestartPending::parse(
            "-1001579547146 583775 en\nUpdated to v0.1.6. Restarting…",
        )
        .unwrap();
        assert_eq!(
            restart_complete_text_lang(&update_pending.text, update_pending.en),
            "Updated to v0.1.6. Restart complete."
        );
    }

    #[test]
    fn restart_pending_file_write_take_clears() {
        let dir = std::env::temp_dir().join(format!(
            "musemaid-restart-test-{}",
            std::process::id()
        ));
        let path = dir.join("state.txt.restart-pending");
        let pending = RestartPending {
            chat_id: 123456789,
            message_id: 7,
            text: "MuseMaid-Rust 重新启动。".into(),
            en: true,
        };
        write_restart_pending(&path, &pending).unwrap();
        assert_eq!(take_restart_pending(&path), Some(pending));
        // Consumed: second take finds nothing, file is gone.
        assert_eq!(take_restart_pending(&path), None);
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[should_panic(expected = "duplicate command")]
    fn duplicate_registration_panics() {
        let mut r = registry();
        r.register(CommandMeta::new("dc", "again"), Arc::new(EchoHandler));
    }

    #[test]
    fn looks_like_sum_loose_match() {
        assert!(looks_like_sum("-sum", "-", "-"));
        assert!(looks_like_sum("  -sum 50 zh", "-", "-"));
        assert!(looks_like_sum("-SUM", "-", "-"));
        assert!(looks_like_sum("/Sum 10", "-", "/"));
        assert!(looks_like_sum("-sum@somebot", "-", "-"));
        assert!(!looks_like_sum("-summary", "-", "-"));
        assert!(!looks_like_sum("-sumx", "-", "-"));
        assert!(!looks_like_sum("sum", "-", "-"));
        assert!(!looks_like_sum("-dc", "-", "-"));
        assert!(!looks_like_sum("", "-", "-"));
        assert!(!looks_like_sum("-s\u{fc}m", "-", "-"));
    }

    #[test]
    fn public_sum_title_pending_until_warm_resolves() {
        let r = registry();
        let nobody = AllowList(vec![]);
        // Warm-up still running: title match off (ambiguous
        // title must not admit yet), pinned id already on.
        let pending = PublicSumPolicy {
            chat_ids: vec![-1001],
            chat_titles: vec!["Group".into()],
            titles_pending: true,
        };
        let mut by_title_chat = facts("-sum", false);
        by_title_chat.chat_id = -2002;
        assert_eq!(
            gate(&by_title_chat, "-", "-", &r, &nobody, &no_alias, &pending),
            GateDecision::Ignore("sudo_not_authorized")
        );
        assert!(matches!(
            gate(&facts("-sum", false), "-", "-", &r, &nobody, &no_alias, &pending),
            GateDecision::Run { public_sum: true, .. }
        ));
    }
}
