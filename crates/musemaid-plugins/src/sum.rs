//! `sum` plugin: summarize recent chat messages.
//! Port of plugins/sum.py: transcript formatting, sender/link
//! shaping, stats, worker-markdown → rich-HTML / entity
//! conversion, delivery fallback order, the request-file JSON,
//! and (Phase 3) the real file-IPC backend.
//!
//! Backend protocol, identical to Python: write
//! `<sum_dir>/<id>.request.json` atomically (tmp + rename), edit
//! the command to the waiting message, poll
//! `<id>.result.json` every [`POLL_SECS`] until
//! [`TIMEOUT_SECS`], delete request+result, deliver the summary,
//! then wait for the parallel brief image `<id>.jpg` until the
//! same deadline and send it. Default `sum_dir` is
//! `~/musemaid-deploy/data/sum` (override `MUSEMAID_SUM_DIR`) — the hook
//! worker and the inline bot inline handler read from there, so
//! the Rust plugin interoperates with the existing Muse hook
//! unchanged. Rich delivery writes `<id>.rich.html` for the
//! inline bot and reads the bot username from
//! `<sum_dir>/bot_username`, exactly like Python; the bot token
//! is never touched here.
//!
//! Transport gaps (precisely what musemaid-core/`musemaid-telegram` must
//! add): chat-history fetch (`get_chat_history` with
//! [`fetch_limit`], yielding [`SumMessage`]s plus chat
//! title/type/username), progress edit then final delivery as a
//! sequence, inline-bot result send
//! (`InlineBotResult { bot_username, query, attempts,
//! retry_secs, delete_command_on_success }` — query is the
//! request id, the bot answers only the owner), rich edit/send
//! (`EditRich { html }`, `SendRich { html,
//! delete_command_on_success }`), markdown-parse-mode edit
//! (`EditMarkdown(String)`; also the usage message), command
//! deletion, and photo send for the brief image. See
//! [`SumTransportAction`] / [`SumBackend::delivery_actions`].
//! [`SumPlugin::handle`] therefore answers usage errors and
//! reports the history-fetch gap; the full flow is
//! [`SumBackend::submit`] → waiting edit →
//! [`SumBackend::poll_result`] → delivery actions →
//! [`SumBackend::wait_brief_image`].
//!
//! Note: sum.py's `USAGE` string differs from
//! [`crate::sum_args::SUM_USAGE`] (which came from an earlier
//! draft); the one here is the live plugin's, with the Rust
//! `~` prefix.

use crate::speednext::format_timestamp_utc;
use crate::sum_args::{parse_sum_args, SumLang};
use musemaid_core::plugin::{BoxFuture, CommandContext, Plugin, PluginOutcome};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const COMMAND: &str = "sum";
pub const DESCRIPTION: &str =
    "总结最近 n 条聊天记录（默认 100，上限 1000），用法 -sum [n] [zh|en|ja]";
pub const USAGE: &str =
    "Usage: `-sum [n] [zh|en|ja]`, e.g. `-sum 200`, `-sum en`, `-sum 200 ja` (default zh)";
/// Worker result deadline; also bounds the brief-image wait.
pub const TIMEOUT_SECS: u64 = 420;
pub const POLL_SECS: u64 = 2;
/// Inline-bot result polling: 5 attempts, 2s apart.
pub const INLINE_ATTEMPTS: u32 = 5;
pub const INLINE_RETRY_SECS: u64 = 2;
/// Rich conversion input cap: `summary[:6000]` (chars).
pub const RICH_INPUT_MAX_CHARS: usize = 6000;
/// Markdown fallback cap: `summary[:4000]` (chars).
pub const MARKDOWN_MAX_CHARS: usize = 4000;

/// Rate limiter for public (non-owner) `-sum` in allowlisted
/// groups. One public summary at a time, plus global and
/// per-user cooldowns between accepted requests, so group
/// members cannot burn the summary backend or spam the group.
/// Owner requests never touch this. Rejected requests get one
/// short bot feedback per user per cooldown episode (see
/// [`PublicSumLimiter::claim_feedback`]), so the requester is
/// not left guessing, without opening a spam vector.
#[derive(Debug, Default)]
pub struct PublicSumLimiter {
    running: bool,
    last_global_unix: Option<i64>,
    last_by_user: HashMap<i64, i64>,
    /// sender -> accepted-start unix of the episode they were
    /// already sent rejection feedback for.
    feedback_episode_by_user: HashMap<i64, i64>,
}

/// Why a public `-sum` was rejected by the limiter. Logged by
/// the handler: a silently dropped trigger is indistinguishable
/// from a lost update, which cost a debugging round on
/// 2026-12-18.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicSumRejection {
    /// Another public summary is already running.
    Running,
    /// Sender id 0 (anonymous / unresolved sender).
    InvalidSender,
    GlobalCooldown { remaining_secs: u64 },
    UserCooldown { remaining_secs: u64 },
}

impl std::fmt::Display for PublicSumRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Running => write!(f, "already_running"),
            Self::InvalidSender => write!(f, "invalid_sender"),
            Self::GlobalCooldown { remaining_secs } => {
                write!(f, "global_cooldown remaining_secs={remaining_secs}")
            }
            Self::UserCooldown { remaining_secs } => {
                write!(f, "user_cooldown remaining_secs={remaining_secs}")
            }
        }
    }
}

impl PublicSumLimiter {
    /// Try to start a public summary at `now_unix`. On success
    /// the caller must call [`Self::finish`] when done (any
    /// outcome); cooldowns count from the accepted start.
    pub fn try_acquire(
        &mut self,
        sender_id: i64,
        now_unix: i64,
        global_cooldown_secs: u64,
        user_cooldown_secs: u64,
    ) -> Result<(), PublicSumRejection> {
        if self.running {
            return Err(PublicSumRejection::Running);
        }
        if sender_id == 0 {
            return Err(PublicSumRejection::InvalidSender);
        }
        let remaining = |last: Option<i64>, secs: u64| -> Option<u64> {
            let elapsed = now_unix.saturating_sub(last?);
            (elapsed < secs as i64).then(|| (secs as i64 - elapsed).max(0) as u64)
        };
        if let Some(remaining_secs) = remaining(self.last_global_unix, global_cooldown_secs) {
            return Err(PublicSumRejection::GlobalCooldown { remaining_secs });
        }
        if let Some(remaining_secs) = remaining(
            self.last_by_user.get(&sender_id).copied(),
            user_cooldown_secs,
        ) {
            return Err(PublicSumRejection::UserCooldown { remaining_secs });
        }
        self.running = true;
        self.last_global_unix = Some(now_unix);
        self.last_by_user.insert(sender_id, now_unix);
        // Bound memory: drop entries older than a day.
        self.last_by_user.retain(|_, t| now_unix - *t < 86_400);
        Ok(())
    }

    pub fn finish(&mut self) {
        self.running = false;
    }

    /// Claim the one rejection-feedback slot for `sender_id` in
    /// the current cooldown episode. Returns true exactly once
    /// per user per episode: an episode is identified by the
    /// accepted start that caused the rejection (the running /
    /// global-cooldown start, or the sender's own last accepted
    /// start for per-user cooldown), so busy-then-cooldown in
    /// the same episode still yields a single message, and the
    /// next accepted summary re-arms feedback for everyone.
    pub fn claim_feedback(
        &mut self,
        sender_id: i64,
        rejection: PublicSumRejection,
    ) -> bool {
        let episode = match rejection {
            PublicSumRejection::Running
            | PublicSumRejection::GlobalCooldown { .. } => self.last_global_unix,
            PublicSumRejection::UserCooldown { .. } => {
                self.last_by_user.get(&sender_id).copied()
            }
            PublicSumRejection::InvalidSender => None,
        };
        let Some(episode) = episode else {
            return false;
        };
        if self.feedback_episode_by_user.get(&sender_id) == Some(&episode) {
            return false;
        }
        self.feedback_episode_by_user.insert(sender_id, episode);
        // Bound memory like last_by_user.
        self.feedback_episode_by_user
            .retain(|_, t| episode - *t < 86_400);
        true
    }
}

/// RAII release for an acquired public-sum slot: frees the
/// limiter on drop, including early returns and panics.
pub struct PublicSumGuard {
    limiter: Arc<Mutex<PublicSumLimiter>>,
    active: bool,
}

impl PublicSumGuard {
    pub fn acquire(
        limiter: &Arc<Mutex<PublicSumLimiter>>,
        sender_id: i64,
        now_unix: i64,
        global_cooldown_secs: u64,
        user_cooldown_secs: u64,
    ) -> Result<Self, PublicSumRejection> {
        limiter.lock().unwrap().try_acquire(
            sender_id,
            now_unix,
            global_cooldown_secs,
            user_cooldown_secs,
        )?;
        Ok(Self {
            limiter: Arc::clone(limiter),
            active: true,
        })
    }
}

impl Drop for PublicSumGuard {
    fn drop(&mut self) {
        if self.active {
            self.limiter.lock().unwrap().finish();
        }
    }
}

pub fn waiting_message(lang: SumLang, count: usize) -> String {
    let template = match lang {
        SumLang::Zh => "⏳ 正在总结最近 {count} 条消息并生成速报图…",
        SumLang::En => {
            "⏳ Summarizing the last {count} messages and generating the brief image…"
        }
        SumLang::Ja => "⏳ 直近 {count} 件のメッセージを要約し、速報画像を生成中…",
    };
    template.replace("{count}", &count.to_string())
}

/// Immediate acknowledgement for public (group-member) -sum,
/// sent by the bot before history is fetched, so the requester
/// sees feedback right away. No count yet at that point.
pub fn public_waiting_message(lang: SumLang) -> &'static str {
    match lang {
        SumLang::Zh => "⏳ 收到，正在总结并生成速报图…",
        SumLang::En => "⏳ Got it — summarizing and generating the brief image…",
        SumLang::Ja => "⏳ 受け付けました。要約と速報画像を生成中…",
    }
}

/// Short bot feedback when a public `-sum` is rejected by the
/// limiter, so the requester knows it was seen. `None` for an
/// unresolved sender (nothing sensible to reply to).
pub fn public_rejection_message(
    lang: SumLang,
    rejection: PublicSumRejection,
) -> Option<String> {
    let remaining = match rejection {
        PublicSumRejection::Running => {
            return Some(
                match lang {
                    SumLang::Zh => "⏳ 正在生成上一份总结，请稍后再试。",
                    SumLang::En => {
                        "⏳ A summary is already being generated; please try again shortly."
                    }
                    SumLang::Ja => "⏳ 前回の要約を生成中です。少し待ってから再試行してください。",
                }
                .to_string(),
            );
        }
        PublicSumRejection::GlobalCooldown { remaining_secs }
        | PublicSumRejection::UserCooldown { remaining_secs } => remaining_secs,
        PublicSumRejection::InvalidSender => return None,
    };
    Some(match lang {
        SumLang::Zh => format!("⏳ 冷却中，还剩 {remaining} 秒后再试。"),
        SumLang::En => {
            format!("⏳ Cooling down; please try again in {remaining}s.")
        }
        SumLang::Ja => {
            format!("⏳ クールダウン中です。あと {remaining} 秒で再試行できます。")
        }
    })
}

pub fn no_messages_message(lang: SumLang) -> &'static str {
    match lang {
        SumLang::Zh => "没有可总结的消息。",
        SumLang::En => "No messages to summarize.",
        SumLang::Ja => "要約できるメッセージがありません。",
    }
}

pub fn empty_result_message(lang: SumLang) -> &'static str {
    match lang {
        SumLang::Zh => "总结失败：结果为空。",
        SumLang::En => "Summary failed: empty result.",
        SumLang::Ja => "要約に失敗しました：結果が空です。",
    }
}

/// -sum needs the Muse hook + subagent backend and the inline
/// bot; without them (no bot_token in the sum dir) fail fast
/// instead of hanging until the 420s timeout.
pub fn backend_unavailable_message(lang: SumLang) -> &'static str {
    match lang {
        SumLang::Zh => "总结不可用：-sum 需要 Muse hook + 子代理后端和 inline bot，当前未配置。",
        SumLang::En => "Summary unavailable: -sum requires the Muse hook + subagent backend and inline bot, which are not configured.",
        SumLang::Ja => "要約は利用できません：-sum には Muse hook + サブエージェント backend と inline bot が必要です（未設定）。",
    }
}

pub fn timeout_message(lang: SumLang) -> &'static str {
    match lang {
        SumLang::Zh => "总结超时（小八没在规定时间内回结果），稍后再试。",
        SumLang::En => "Summary timed out. Please try again later.",
        SumLang::Ja => "要約がタイムアウトしました。しばらくしてから再試行してください。",
    }
}

// --- Transcript formatting ------------------------------------------

/// Media kinds in `MEDIA_LABELS` priority order: the first kind
/// present on a message wins its label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Photo,
    Video,
    Voice,
    Audio,
    Document,
    Sticker,
    Animation,
    VideoNote,
    Poll,
    Location,
    Contact,
}

pub const MEDIA_LABELS: [(MediaKind, &str); 11] = [
    (MediaKind::Photo, "[图片]"),
    (MediaKind::Video, "[视频]"),
    (MediaKind::Voice, "[语音]"),
    (MediaKind::Audio, "[音频]"),
    (MediaKind::Document, "[文件]"),
    (MediaKind::Sticker, "[贴纸]"),
    (MediaKind::Animation, "[动图]"),
    (MediaKind::VideoNote, "[视频消息]"),
    (MediaKind::Poll, "[投票]"),
    (MediaKind::Location, "[位置]"),
    (MediaKind::Contact, "[联系人]"),
];

pub fn media_label(present: &[MediaKind]) -> Option<&'static str> {
    MEDIA_LABELS
        .iter()
        .find(|(kind, _)| present.contains(kind))
        .map(|(_, label)| *label)
}

/// Who sent a message, as `_sender_name` reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sender {
    User {
        first_name: Option<String>,
        last_name: Option<String>,
        username: Option<String>,
        id: i64,
    },
    Chat {
        title: Option<String>,
        id: i64,
    },
    System,
}

pub fn sender_name(sender: &Sender) -> String {
    match sender {
        Sender::User {
            first_name,
            last_name,
            username,
            id,
        } => {
            let name = [first_name, last_name]
                .into_iter()
                .flatten()
                .filter(|p| !p.is_empty())
                .cloned()
                .collect::<Vec<_>>()
                .join(" ");
            if !name.is_empty() {
                name
            } else if let Some(username) = username.as_deref().filter(|u| !u.is_empty()) {
                format!("@{username}")
            } else {
                id.to_string()
            }
        }
        Sender::Chat { title, id } => title
            .clone()
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| id.to_string()),
        Sender::System => "系统".to_string(),
    }
}

/// `t.me/c/<id without -100>/<msg>` for supergroups/channels,
/// `t.me/<username>/<msg>` for public groups, else `None`.
pub fn msg_link(chat_id: i64, chat_username: Option<&str>, msg_id: i64) -> Option<String> {
    if chat_id < -1_000_000_000_000 {
        // str(chat_id)[4:] strips "-100".
        Some(format!("https://t.me/c/{}/{msg_id}", &chat_id.to_string()[4..]))
    } else if chat_id < 0 {
        chat_username
            .filter(|u| !u.is_empty())
            .map(|u| format!("https://t.me/{u}/{msg_id}"))
    } else {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SumMessage {
    pub id: i64,
    pub sender: Sender,
    pub service: bool,
    pub text: Option<String>,
    pub caption: Option<String>,
    pub media: Vec<MediaKind>,
    /// Unix seconds (UTC); Python treats naive dates as UTC.
    pub date_unix: Option<i64>,
}

/// One transcript line, or `None` for service/empty messages:
/// `"<sender>: [media] text [link: <url>]"`.
pub fn format_msg(msg: &SumMessage, link: Option<&str>) -> Option<String> {
    if msg.service {
        return None;
    }
    let text = msg
        .text
        .as_deref()
        .filter(|t| !t.is_empty())
        .or(msg.caption.as_deref())
        .unwrap_or("")
        .trim();
    let media = media_label(&msg.media);
    if text.is_empty() && media.is_none() {
        return None;
    }
    let body = match media {
        Some(label) => format!("{label} {text}").trim().to_string(),
        None => text.to_string(),
    };
    let suffix = link.map(|l| format!(" [link: {l}]")).unwrap_or_default();
    Some(format!("{}: {body}{suffix}", sender_name(&msg.sender)))
}

/// History over-fetch so filtered service messages don't shrink
/// the count below n: `limit=n * 2 + 50`.
pub fn fetch_limit(n: u32) -> u32 {
    n * 2 + 50
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transcript {
    /// Chronological (oldest first) formatted lines.
    pub lines: Vec<String>,
    /// Sender names aligned with `lines`.
    pub senders: Vec<String>,
    /// Dates (unix secs) of included messages, chronological.
    pub dates_unix: Vec<i64>,
}

impl Transcript {
    pub fn text(&self) -> String {
        self.lines.join("\n")
    }
}

/// Collect up to `n` summarizable messages from a newest-first
/// history stream, skipping the command message itself.
pub fn collect_transcript(
    newest_first: &[SumMessage],
    command_msg_id: i64,
    chat_id: i64,
    chat_username: Option<&str>,
    n: usize,
) -> Transcript {
    let mut lines = Vec::new();
    let mut senders = Vec::new();
    let mut dates = Vec::new();
    for msg in newest_first {
        if msg.id == command_msg_id {
            continue;
        }
        let link = msg_link(chat_id, chat_username, msg.id);
        if let Some(line) = format_msg(msg, link.as_deref()) {
            lines.push(line);
            senders.push(sender_name(&msg.sender));
            if let Some(date) = msg.date_unix {
                dates.push(date);
            }
        }
        if lines.len() >= n {
            break;
        }
    }
    lines.reverse();
    senders.reverse();
    dates.reverse();
    Transcript {
        lines,
        senders,
        dates_unix: dates,
    }
}

// --- Stats ------------------------------------------------------------

/// `%Y-%m-%d %H:%M` in JST (UTC+9) from a Unix timestamp.
pub fn format_jst(unix_secs: i64) -> String {
    format_timestamp_utc(unix_secs + 9 * 3600)[..16].to_string()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SumStats {
    pub total: usize,
    /// `Counter(senders).most_common(10)`: count desc, ties in
    /// first-seen order.
    pub top_senders: Vec<(String, usize)>,
    pub time_range_start: Option<String>,
    pub time_range_end: Option<String>,
}

pub fn compute_stats(transcript: &Transcript) -> SumStats {
    let mut counts: Vec<(String, usize)> = Vec::new();
    for name in &transcript.senders {
        match counts.iter_mut().find(|(n, _)| n == name) {
            Some((_, c)) => *c += 1,
            None => counts.push((name.clone(), 1)),
        }
    }
    // Stable sort by count desc keeps first-seen order on ties.
    counts.sort_by(|a, b| b.1.cmp(&a.1));
    counts.truncate(10);
    SumStats {
        total: transcript.lines.len(),
        top_senders: counts,
        time_range_start: transcript.dates_unix.first().map(|d| format_jst(*d)),
        time_range_end: transcript.dates_unix.last().map(|d| format_jst(*d)),
    }
}

// --- Request file JSON ------------------------------------------------

/// `uuid4().hex[:12]`: 12 lowercase hex chars.
pub fn is_valid_req_id(id: &str) -> bool {
    id.len() == 12 && id.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SumRequest {
    pub id: String,
    pub chat_id: i64,
    pub chat_title: String,
    pub chat_type: String,
    /// `%Y-%m-%d %H:%M` JST at request time.
    pub time_jst: String,
    pub message_id: i64,
    pub count: usize,
    pub lang: SumLang,
    pub stats: SumStats,
    pub transcript: String,
    pub requested_at_unix: i64,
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

impl SumRequest {
    /// `json.dump(request, ensure_ascii=False)` with Python's
    /// default separators and the dict's insertion key order.
    pub fn to_json(&self) -> String {
        let top: Vec<String> = self
            .stats
            .top_senders
            .iter()
            .map(|(name, count)| {
                format!(
                    "{{\"name\": {}, \"count\": {count}}}",
                    json_escape(name)
                )
            })
            .collect();
        let opt = |v: &Option<String>| match v {
            Some(s) => json_escape(s),
            None => "null".to_string(),
        };
        format!(
            "{{\"id\": {}, \"chat_id\": {}, \"chat_title\": {}, \"chat_type\": {}, \
             \"time_jst\": {}, \"message_id\": {}, \"count\": {}, \"lang\": {}, \
             \"stats\": {{\"total\": {}, \"top_senders\": [{}], \
             \"time_range\": {{\"start\": {}, \"end\": {}}}}}, \
             \"transcript\": {}, \"requested_at\": {}}}",
            json_escape(&self.id),
            self.chat_id,
            json_escape(&self.chat_title),
            json_escape(&self.chat_type),
            json_escape(&self.time_jst),
            self.message_id,
            self.count,
            json_escape(self.lang.code()),
            self.stats.total,
            top.join(", "),
            opt(&self.stats.time_range_start),
            opt(&self.stats.time_range_end),
            json_escape(&self.transcript),
            self.requested_at_unix,
        )
    }
}

/// Extract `"summary"` from a result file's JSON, stripped.
/// Python: `(result.get("summary") or "").strip()`, any parse
/// error → empty. Minimal string-field extraction (the file is
/// written by our own hook worker).
pub fn parse_result_summary(content: &str) -> String {
    serde_json::from_str::<serde_json::Value>(content)
        .ok()
        .and_then(|v| v.get("summary").and_then(|s| s.as_str()).map(|s| s.trim().to_string()))
        .unwrap_or_default()
}

// --- Inline markdown scanning -----------------------------------------
//
// Python: _INLINE_RE = \*\*(.+?)\*\*|\[([^\]]+)\]\((https?://[^)\s]+)\)

#[derive(Debug, Clone, PartialEq, Eq)]
enum Inline {
    Bold(String),
    Link { text: String, url: String },
}

/// Find the leftmost inline match at or after byte `from`.
/// Returns (start, end, inline) byte offsets. Bold wins ties at
/// the same position (regex alternation order).
fn find_inline(line: &str, from: usize) -> Option<(usize, usize, Inline)> {
    let bytes = line.as_bytes();
    let mut i = from;
    while i < bytes.len() {
        if bytes[i] == b'*' && line[i..].starts_with("**") {
            // Content .+? : closing ** at j >= i+3, earliest wins.
            let mut j = i + 3;
            while j + 1 < bytes.len() + 1 && j + 2 <= bytes.len() {
                if &bytes[j..j + 2] == b"**" {
                    return Some((i, j + 2, Inline::Bold(line[i + 2..j].to_string())));
                }
                j += 1;
            }
        }
        if bytes[i] == b'[' {
            if let Some(m) = match_link(line, i) {
                return Some(m);
            }
        }
        i += 1;
    }
    None
}

fn match_link(line: &str, i: usize) -> Option<(usize, usize, Inline)> {
    let rest = &line[i + 1..];
    let close = rest.find(']')?;
    if close == 0 {
        return None;
    }
    let text = &rest[..close];
    let after = &rest[close + 1..];
    let after = after.strip_prefix('(')?;
    let end_paren = after.find(')')?;
    let url = &after[..end_paren];
    let scheme_len = if url.starts_with("https://") {
        8
    } else if url.starts_with("http://") {
        7
    } else {
        return None;
    };
    // [^)\s]+ after the scheme; url contains no ')' by construction.
    if url.len() <= scheme_len || url.chars().any(char::is_whitespace) {
        return None;
    }
    let total = 1 + close + 1 + 1 + end_paren + 1;
    Some((
        i,
        i + total,
        Inline::Link {
            text: text.to_string(),
            url: url.to_string(),
        },
    ))
}

/// Python `html.escape(s)` (quote=True): & < > " '.
pub fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            c => out.push(c),
        }
    }
    out
}

fn inline_html(line: &str) -> String {
    let mut out = String::new();
    let mut pos = 0;
    while let Some((start, end, inline)) = find_inline(line, pos) {
        out.push_str(&html_escape(&line[pos..start]));
        match inline {
            Inline::Bold(text) => {
                out.push_str(&format!("<b>{}</b>", html_escape(&text)));
            }
            Inline::Link { text, url } => {
                out.push_str(&format!(
                    "<a href=\"{}\">{}</a>",
                    html_escape(&url),
                    html_escape(&text)
                ));
            }
        }
        pos = end;
    }
    out.push_str(&html_escape(&line[pos..]));
    out
}

/// Worker format (`**> header ... ||` sections) → rich-message
/// HTML with `<details>` collapsible sections. `None` when no
/// section found. Port of `summary_to_rich_html`.
pub fn summary_to_rich_html(summary: &str) -> Option<String> {
    let mut header: Vec<String> = Vec::new();
    let mut sections: Vec<(String, Vec<String>)> = Vec::new();
    let mut cur: Option<usize> = None;
    for raw in summary.split('\n') {
        let line = raw.trim_end();
        if let Some(body) = line.strip_prefix("**>") {
            let title = body.trim_start().trim_end_matches('|').trim().to_string();
            sections.push((title, Vec::new()));
            cur = Some(sections.len() - 1);
            continue;
        }
        if line.starts_with('>') {
            let body = line.strip_prefix("> ").unwrap_or(&line[1..]);
            let end = body.trim_end().ends_with("||");
            let body = if end {
                body.trim_end().strip_suffix("||").unwrap_or(body).trim_end()
            } else {
                body
            };
            if let Some(idx) = cur {
                if !body.trim().is_empty() {
                    sections[idx].1.push(body.trim().to_string());
                }
            }
            if end {
                cur = None;
            }
            continue;
        }
        if !line.trim().is_empty() {
            header.push(line.trim().to_string());
        }
    }
    if sections.is_empty() {
        return None;
    }
    let mut parts: Vec<String> = header
        .iter()
        .map(|h| format!("<p>{}</p>", inline_html(h)))
        .collect();
    for (title, lines) in &sections {
        let mut body_parts: Vec<String> = Vec::new();
        let mut items: Vec<String> = Vec::new();
        let flush_items = |body_parts: &mut Vec<String>, items: &mut Vec<String>| {
            if !items.is_empty() {
                body_parts.push(format!(
                    "<ul>{}</ul>",
                    items
                        .iter()
                        .map(|i| format!("<li>{i}</li>"))
                        .collect::<Vec<_>>()
                        .join("")
                ));
                items.clear();
            }
        };
        for ln in lines {
            let bullet = ["• ", "- ", "· "]
                .iter()
                .find_map(|p| ln.strip_prefix(p));
            match bullet {
                Some(rest) => items.push(inline_html(rest.trim())),
                None => {
                    flush_items(&mut body_parts, &mut items);
                    body_parts.push(format!("<p>{}</p>", inline_html(ln)));
                }
            }
        }
        flush_items(&mut body_parts, &mut items);
        parts.push(format!(
            "<details><summary>{}</summary>{}</details>",
            inline_html(title),
            body_parts.join("")
        ));
    }
    Some(parts.join(""))
}

// --- Entities conversion ----------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SumEntityKind {
    Bold,
    TextLink,
    /// Blockquote with expandable=True (raw collapsed=True).
    BlockquoteExpandable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SumEntity {
    pub kind: SumEntityKind,
    /// UTF-16 code-unit offset/length, as Telegram entities use.
    pub offset: usize,
    pub length: usize,
    pub url: Option<String>,
}

pub fn u16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn render_inline(line: &str, base_offset: usize, entities: &mut Vec<SumEntity>) -> String {
    let mut out = String::new();
    let mut pos = 0;
    let mut offset = base_offset;
    while let Some((start, end, inline)) = find_inline(line, pos) {
        let plain = &line[pos..start];
        out.push_str(plain);
        offset += u16_len(plain);
        let (text, kind, url) = match inline {
            Inline::Bold(text) => (text, SumEntityKind::Bold, None),
            Inline::Link { text, url } => (text, SumEntityKind::TextLink, Some(url)),
        };
        entities.push(SumEntity {
            kind,
            offset,
            length: u16_len(&text),
            url,
        });
        offset += u16_len(&text);
        out.push_str(&text);
        pos = end;
    }
    out.push_str(&line[pos..]);
    out
}

/// Worker markdown → plain text + explicit entities with
/// collapsed blockquotes. `None` if no expandable quote found.
/// Port of `summary_to_entities`; entity order matches Python
/// (inline entities as encountered, blockquote at section flush).
#[allow(unused_assignments)] // flush_quote! resets state Python-style
pub fn summary_to_entities(summary: &str) -> Option<(String, Vec<SumEntity>)> {
    let mut out_lines: Vec<String> = Vec::new();
    let mut entities: Vec<SumEntity> = Vec::new();
    let mut offset = 0usize;
    let mut quote_start: Option<usize> = None;
    let mut quote_end: Option<usize> = None;
    let mut found_quote = false;

    macro_rules! flush_quote {
        () => {
            if let (Some(start), Some(end)) = (quote_start, quote_end) {
                if end > start {
                    entities.push(SumEntity {
                        kind: SumEntityKind::BlockquoteExpandable,
                        offset: start,
                        length: end - start,
                        url: None,
                    });
                    found_quote = true;
                }
            }
            quote_start = None;
            quote_end = None;
        };
    }

    for raw in summary.split('\n') {
        let mut line = raw.trim_end().to_string();
        let mut in_quote = false;
        if line.starts_with("**>") {
            flush_quote!();
            line = if let Some(rest) = line.strip_prefix("**> ") {
                rest.trim_start().to_string()
            } else {
                line[3..].to_string()
            };
            in_quote = true;
            quote_start = Some(offset);
        } else if line.starts_with('>') {
            line = line
                .strip_prefix("> ")
                .map(str::to_string)
                .unwrap_or_else(|| line[1..].to_string());
            in_quote = true;
            if quote_start.is_none() {
                quote_start = Some(offset);
            }
        }
        let mut end_quote = false;
        if in_quote && line.ends_with("||") {
            line = line[..line.len() - 2].trim_end().to_string();
            end_quote = true;
        }
        let rendered = render_inline(&line, offset, &mut entities);
        if in_quote {
            quote_end = Some(offset + u16_len(&rendered));
        }
        offset += u16_len(&rendered) + 1;
        out_lines.push(rendered);
        if end_quote || !in_quote {
            flush_quote!();
        }
    }
    flush_quote!();
    if !found_quote {
        return None;
    }
    Some((out_lines.join("\n").trim_matches('\n').to_string(), entities))
}

// --- Delivery decision --------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryStep {
    /// Via the inline bot inline result (non-Premium workaround);
    /// on success the command message is deleted.
    InlineRich,
    /// Direct `edit_message_text(rich_message=...)`.
    EditRich,
    /// Direct `send_rich_message(...)`, then delete command.
    SendRich,
    /// `context.edit(summary[:4000], parse_mode=MARKDOWN)`.
    MarkdownEdit,
}

/// Ordered fallback chain of `_deliver_summary`: try each step
/// until one succeeds. Without rich HTML it is markdown only.
pub fn delivery_plan(rich_html: Option<&str>) -> Vec<DeliveryStep> {
    match rich_html {
        Some(_) => vec![
            DeliveryStep::InlineRich,
            DeliveryStep::EditRich,
            DeliveryStep::SendRich,
            DeliveryStep::MarkdownEdit,
        ],
        None => vec![DeliveryStep::MarkdownEdit],
    }
}

/// Python `s[:n]` on str: first `n` chars.
pub fn truncate_chars(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

/// Full delivery preparation: (rich HTML from `summary[:6000]`,
/// ordered steps, markdown fallback text `summary[:4000]`).
pub fn prepare_delivery(summary: &str) -> (Option<String>, Vec<DeliveryStep>, &str) {
    let rich = summary_to_rich_html(truncate_chars(summary, RICH_INPUT_MAX_CHARS));
    let plan = delivery_plan(rich.as_deref());
    (rich, plan, truncate_chars(summary, MARKDOWN_MAX_CHARS))
}

// --- Backend ----------------------------------------------------------

/// One transport step of summary delivery, in
/// [`delivery_plan`] order. The transport tries each step until
/// one succeeds (Python `_deliver_summary`), then sends the
/// brief image when it appears. `InlineRich` is the
/// the inline bot path: query the bot inline with the request
/// id (it reads `<id>.rich.html`, owner-only), send the first
/// result, delete the command message; retry
/// [`INLINE_ATTEMPTS`] times [`INLINE_RETRY_SECS`] apart while
/// no results come back. After the inline step (success or
/// failure) the transport must call
/// [`SumBackend::finish_delivery`] to remove the rich file,
/// mirroring Python's `finally`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SumTransportAction {
    InlineRich {
        bot_username: String,
        /// Inline query = request id.
        query: String,
        attempts: u32,
        retry_secs: u64,
        delete_command_on_success: bool,
    },
    /// `edit_message_text(rich_message=InputRichMessage(html))`.
    EditRich { html: String },
    /// `send_rich_message(...)`, then delete the command.
    SendRich {
        html: String,
        delete_command_on_success: bool,
    },
    /// `context.edit(summary[:4000], parse_mode=MARKDOWN)`.
    EditMarkdown(String),
}

/// Prepared delivery: ordered actions plus the files the inline
/// bot needs. Build via [`SumBackend::prepare_delivery`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SumDelivery {
    pub req_id: String,
    pub rich_html: Option<String>,
    pub actions: Vec<SumTransportAction>,
}

/// Outcome of polling for the worker result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SumPollOutcome {
    /// Non-empty summary; request+result files already removed.
    Summary(String),
    /// Result file arrived but summary empty/unparseable;
    /// files already removed. Edit [`empty_result_message`].
    Empty,
    /// Deadline passed; request + brief image removed. Edit
    /// [`timeout_message`].
    Timeout,
}


/// One Bot-API delivery job for public `-sum`: the summary must
/// be posted by the bot itself, not the owner account, so the
/// handler writes jobs to `<sum_dir>/bot_outbox/<id>.json` and
/// `sum_inline_bot.py` executes them via Bot API and writes
/// `<id>.ack.json` (`{ok, message_id, error}`). Owner-triggered
/// `-sum` never uses this; it keeps the inline-result flow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotJob {
    /// send_rich | send_text | edit_text | delete | send_photo
    pub kind: &'static str,
    pub chat_id: i64,
    pub reply_to_message_id: Option<i64>,
    pub message_id: Option<i64>,
    pub rich_html: Option<String>,
    pub text: Option<String>,
    pub photo_path: Option<String>,
}

impl BotJob {
    pub fn send_text(chat_id: i64, reply_to: Option<i64>, text: String) -> Self {
        Self { kind: "send_text", chat_id, reply_to_message_id: reply_to, message_id: None, rich_html: None, text: Some(text), photo_path: None }
    }
    pub fn send_rich(chat_id: i64, reply_to: Option<i64>, rich_html: String, fallback_text: String) -> Self {
        Self { kind: "send_rich", chat_id, reply_to_message_id: reply_to, message_id: None, rich_html: Some(rich_html), text: Some(fallback_text), photo_path: None }
    }
    /// Rich summary with the brief image embedded in the same
    /// message (rich_html references tg://photo?id=brief).
    pub fn send_rich_with_photo(chat_id: i64, reply_to: Option<i64>, rich_html: String, fallback_text: String, photo_path: String) -> Self {
        Self { kind: "send_rich", chat_id, reply_to_message_id: reply_to, message_id: None, rich_html: Some(rich_html), text: Some(fallback_text), photo_path: Some(photo_path) }
    }
    pub fn edit_text(chat_id: i64, message_id: i64, text: String) -> Self {
        Self { kind: "edit_text", chat_id, reply_to_message_id: None, message_id: Some(message_id), rich_html: None, text: Some(text), photo_path: None }
    }
    pub fn delete(chat_id: i64, message_id: i64) -> Self {
        Self { kind: "delete", chat_id, reply_to_message_id: None, message_id: Some(message_id), rich_html: None, text: None, photo_path: None }
    }
    pub fn send_photo(chat_id: i64, photo_path: String) -> Self {
        Self { kind: "send_photo", chat_id, reply_to_message_id: None, message_id: None, rich_html: None, text: None, photo_path: Some(photo_path) }
    }
    fn to_json(&self) -> String {
        serde_json::json!({
            "kind": self.kind,
            "chat_id": self.chat_id,
            "reply_to_message_id": self.reply_to_message_id,
            "message_id": self.message_id,
            "rich_html": self.rich_html,
            "text": self.text,
            "photo_path": self.photo_path,
        })
        .to_string()
    }
}

/// File-IPC backend for the Muse hook worker. Defaults match
/// Python; tests shrink the durations and use a temp dir (never
/// the real `~/musemaid-deploy/data/sum`, which would trigger the
/// live hook).
#[derive(Debug, Clone)]
pub struct SumBackend {
    pub sum_dir: PathBuf,
    pub timeout: Duration,
    pub poll_interval: Duration,
}

impl Default for SumBackend {
    fn default() -> Self {
        Self {
            sum_dir: crate::env_or_home("MUSEMAID_SUM_DIR", "musemaid-deploy/data/sum"),
            timeout: Duration::from_secs(TIMEOUT_SECS),
            poll_interval: Duration::from_secs(POLL_SECS),
        }
    }
}

impl SumBackend {
    pub fn new(sum_dir: PathBuf) -> Self {
        Self {
            sum_dir,
            ..Self::default()
        }
    }

    pub fn request_path(&self, req_id: &str) -> PathBuf {
        self.sum_dir.join(format!("{req_id}.request.json"))
    }
    pub fn result_path(&self, req_id: &str) -> PathBuf {
        self.sum_dir.join(format!("{req_id}.result.json"))
    }
    pub fn rich_html_path(&self, req_id: &str) -> PathBuf {
        self.sum_dir.join(format!("{req_id}.rich.html"))
    }
    pub fn brief_image_path(&self, req_id: &str) -> PathBuf {
        self.sum_dir.join(format!("{req_id}.jpg"))
    }

    /// `uuid4().hex[:12]`-shaped id: 12 lowercase hex chars,
    /// mixed from time/pid/counter (splitmix64). Retries while a
    /// request file with the id already exists.
    pub fn fresh_req_id(&self) -> String {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        loop {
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
            let id = format!("{:012x}", z & 0xFFFF_FFFF_FFFF);
            if !self.request_path(&id).exists() {
                return id;
            }
        }
    }

    /// Write the request file atomically (tmp + rename, as
    /// Python). Caller then edits the command to
    /// [`waiting_message`] and calls [`poll_result`] with the
    /// returned deadline — the same deadline bounds the brief
    /// image wait.
    pub fn submit(&self, request: &SumRequest) -> std::io::Result<Instant> {
        std::fs::create_dir_all(&self.sum_dir)?;
        let req_path = self.request_path(&request.id);
        let tmp_path = self.sum_dir.join(format!("{}.request.json.tmp", request.id));
        std::fs::write(&tmp_path, request.to_json())?;
        std::fs::rename(&tmp_path, &req_path)?;
        Ok(Instant::now() + self.timeout)
    }

    /// Poll for `<id>.result.json` until `deadline`, with
    /// Python's exact cleanup: on result, remove result+request;
    /// on timeout, remove request+brief image.
    pub fn poll_result(&self, req_id: &str, deadline: Instant) -> SumPollOutcome {
        let result_path = self.result_path(req_id);
        loop {
            if result_path.exists() {
                let summary = std::fs::read_to_string(&result_path)
                    .map(|content| parse_result_summary(&content))
                    .unwrap_or_default();
                let _ = std::fs::remove_file(&result_path);
                let _ = std::fs::remove_file(self.request_path(req_id));
                return if summary.is_empty() {
                    SumPollOutcome::Empty
                } else {
                    SumPollOutcome::Summary(summary)
                };
            }
            if Instant::now() >= deadline {
                let _ = std::fs::remove_file(self.request_path(req_id));
                let _ = std::fs::remove_file(self.brief_image_path(req_id));
                return SumPollOutcome::Timeout;
            }
            std::thread::sleep(self.poll_interval);
        }
    }

    /// Bot username from `<sum_dir>/bot_username` (written by the
    /// inline-bot setup; Python reads it per delivery).
    pub fn bot_username(&self) -> Option<String> {
        let name = std::fs::read_to_string(self.sum_dir.join("bot_username")).ok()?;
        let name = name.trim().to_string();
        (!name.is_empty()).then_some(name)
    }

    /// Append to `<sum_dir>/sum.log`, Python `_log` format
    /// (`<isoformat> <msg>`; local time on the VM is JST).
    pub fn log(&self, msg: &str) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let stamp = format_timestamp_utc(now + 9 * 3600).replace(' ', "T");
        let line = format!("{stamp} {msg}\n");
        let path = self.sum_dir.join("sum.log");
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            use std::io::Write;
            let _ = file.write_all(line.as_bytes());
        }
    }

    /// Prepare delivery of a finished summary: convert to rich
    /// HTML, write `<id>.rich.html` for the inline bot (when
    /// rich conversion succeeded), and build the ordered
    /// transport actions. When the bot username file is missing
    /// the inline step is dropped (Python would raise reading it
    /// and fall through to edit-rich — same net order).
    pub fn prepare_delivery(&self, req_id: &str, summary: &str) -> SumDelivery {
        let (rich_html, steps, markdown) = prepare_delivery(summary);
        if let Some(html) = &rich_html {
            self.log(&format!(
                "rich_html len={} head={:?}",
                html.len(),
                truncate_chars(html, 200)
            ));
            let _ = std::fs::write(self.rich_html_path(req_id), html);
        } else {
            self.log("rich_html conversion returned None");
        }
        let bot_username = self.bot_username();
        let mut actions = Vec::new();
        for step in steps {
            match step {
                DeliveryStep::InlineRich => {
                    if let Some(bot_username) = &bot_username {
                        actions.push(SumTransportAction::InlineRich {
                            bot_username: bot_username.clone(),
                            query: req_id.to_string(),
                            attempts: INLINE_ATTEMPTS,
                            retry_secs: INLINE_RETRY_SECS,
                            delete_command_on_success: true,
                        });
                    }
                }
                DeliveryStep::EditRich => actions.push(SumTransportAction::EditRich {
                    html: rich_html.clone().unwrap_or_default(),
                }),
                DeliveryStep::SendRich => actions.push(SumTransportAction::SendRich {
                    html: rich_html.clone().unwrap_or_default(),
                    delete_command_on_success: true,
                }),
                DeliveryStep::MarkdownEdit => actions.push(
                    SumTransportAction::EditMarkdown(markdown.to_string()),
                ),
            }
        }
        SumDelivery {
            req_id: req_id.to_string(),
            rich_html,
            actions,
        }
    }

    /// Remove `<id>.rich.html` after the inline step (Python's
    /// `finally` around the inline attempt).
    pub fn finish_delivery(&self, delivery: &SumDelivery) {
        let _ = std::fs::remove_file(self.rich_html_path(&delivery.req_id));
    }

    pub fn bot_outbox_dir(&self) -> PathBuf {
        self.sum_dir.join("bot_outbox")
    }

    /// Submit a bot delivery job and wait for its ack
    /// (blocking; call via spawn_blocking). Returns the sent
    /// message id when the Bot API provides one.
    pub fn run_bot_job(&self, job: &BotJob, timeout: Duration) -> Result<Option<i64>, String> {
        let dir = self.bot_outbox_dir();
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let id = self.fresh_req_id();
        let tmp = dir.join(format!("{id}.json.tmp"));
        std::fs::write(&tmp, job.to_json()).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, dir.join(format!("{id}.json"))).map_err(|e| e.to_string())?;
        let ack_path = dir.join(format!("{id}.ack.json"));
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(content) = std::fs::read_to_string(&ack_path) {
                let _ = std::fs::remove_file(&ack_path);
                let v: serde_json::Value =
                    serde_json::from_str(&content).unwrap_or(serde_json::Value::Null);
                if v.get("ok").and_then(|x| x.as_bool()) == Some(true) {
                    return Ok(v.get("message_id").and_then(|x| x.as_i64()));
                }
                return Err(v
                    .get("error")
                    .and_then(|x| x.as_str())
                    .unwrap_or("bot job failed")
                    .to_string());
            }
            if Instant::now() >= deadline {
                let _ = std::fs::remove_file(dir.join(format!("{id}.json")));
                return Err("bot job ack timeout (is sum-inline running and the bot in the group?)".into());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// Wait for the parallel brief image `<id>.jpg` until
    /// `deadline` (the submit deadline). On `Some(path)` the
    /// transport sends it as a photo and then calls
    /// [`cleanup_brief_image`] regardless of send success.
    pub fn wait_brief_image(&self, req_id: &str, deadline: Instant) -> Option<PathBuf> {
        let path = self.brief_image_path(req_id);
        loop {
            if path.exists() {
                return Some(path);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(self.poll_interval);
        }
    }

    pub fn cleanup_brief_image(&self, path: &Path) {
        let _ = std::fs::remove_file(path);
    }
}

/// History fetch is the one step with no backend here: it needs
/// the Telegram transport (see module docs).
pub const MSG_TRANSPORT_NOT_WIRED: &str =
    "sum: chat history fetch not wired yet (transport)";

/// Plugin descriptor with the file-IPC backend. Usage errors
/// are answered directly; a valid request needs history from
/// the transport, which then drives [`SumBackend`].
pub struct SumPlugin {
    backend: SumBackend,
}

impl Default for SumPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl SumPlugin {
    pub fn new() -> Self {
        Self {
            backend: SumBackend::default(),
        }
    }
    pub fn with_backend(backend: SumBackend) -> Self {
        Self { backend }
    }
    pub fn backend(&self) -> &SumBackend {
        &self.backend
    }
}

impl Plugin for SumPlugin {
    fn name(&self) -> &'static str {
        COMMAND
    }
    fn description(&self) -> &'static str {
        DESCRIPTION
    }
    fn handle<'a>(&'a self, ctx: &'a CommandContext) -> BoxFuture<'a, PluginOutcome> {
        let outcome = match parse_sum_args(&ctx.command.raw_args) {
            None => PluginOutcome::Edit(USAGE.to_string()),
            Some(_) => PluginOutcome::Edit(MSG_TRANSPORT_NOT_WIRED.to_string()),
        };
        Box::pin(async move { outcome })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(first: &str, last: Option<&str>) -> Sender {
        Sender::User {
            first_name: Some(first.to_string()),
            last_name: last.map(str::to_string),
            username: Some("midori".into()),
            id: 42,
        }
    }

    fn msg(id: i64, sender: Sender, text: Option<&str>) -> SumMessage {
        SumMessage {
            id,
            sender,
            service: false,
            text: text.map(str::to_string),
            caption: None,
            media: vec![],
            date_unix: None,
        }
    }

    #[test]
    fn sum_sender_names() {
        assert_eq!(sender_name(&user("阿", Some("绿"))), "阿 绿");
        assert_eq!(sender_name(&user("阿绿", None)), "阿绿");
        assert_eq!(
            sender_name(&Sender::User {
                first_name: None,
                last_name: None,
                username: Some("midori".into()),
                id: 42,
            }),
            "@midori"
        );
        assert_eq!(
            sender_name(&Sender::User {
                first_name: None,
                last_name: None,
                username: None,
                id: 42,
            }),
            "42"
        );
        assert_eq!(
            sender_name(&Sender::Chat { title: Some("群名".into()), id: -100 }),
            "群名"
        );
        assert_eq!(sender_name(&Sender::Chat { title: None, id: -100 }), "-100");
        assert_eq!(sender_name(&Sender::System), "系统");
    }

    #[test]
    fn sum_links_and_format() {
        assert_eq!(
            msg_link(-1001234567890, None, 42).as_deref(),
            Some("https://t.me/c/1234567890/42")
        );
        assert_eq!(
            msg_link(-100123, Some("grp"), 42).as_deref(),
            Some("https://t.me/grp/42")
        );
        assert_eq!(msg_link(123, Some("grp"), 42), None);
        assert_eq!(msg_link(-100123, None, 42), None);

        let mut m = msg(42, user("阿", Some("绿")), Some(" 你好 "));
        m.media = vec![MediaKind::Video, MediaKind::Photo];
        assert_eq!(
            format_msg(&m, Some("https://t.me/c/123/42")).as_deref(),
            Some("阿 绿: [图片] 你好 [link: https://t.me/c/123/42]")
        );
        // Caption fallback, media-only, service/empty skipped.
        let mut cap = msg(1, user("甲", None), None);
        cap.caption = Some("说明".into());
        assert_eq!(format_msg(&cap, None).as_deref(), Some("甲: 说明"));
        let mut photo_only = msg(2, user("甲", None), None);
        photo_only.media = vec![MediaKind::Sticker];
        assert_eq!(format_msg(&photo_only, None).as_deref(), Some("甲: [贴纸]"));
        let mut svc = msg(3, user("甲", None), Some("joined"));
        svc.service = true;
        assert_eq!(format_msg(&svc, None), None);
        assert_eq!(format_msg(&msg(4, user("甲", None), Some("  ")), None), None);
    }

    #[test]
    fn sum_collect_and_stats() {
        assert_eq!(fetch_limit(100), 250);
        let mut newest = vec![
            msg(10, user("命令", None), Some(",sum")),
            msg(9, user("乙", None), Some("第三")),
            msg(8, user("甲", None), Some("第二")),
            msg(7, user("甲", None), Some("第一")),
        ];
        newest[1].date_unix = Some(1_767_225_600 + 3600);
        newest[3].date_unix = Some(1_767_225_600);
        let t = collect_transcript(&newest, 10, 123, None, 100);
        assert_eq!(t.lines, vec!["甲: 第一", "甲: 第二", "乙: 第三"]);
        assert_eq!(t.text(), "甲: 第一\n甲: 第二\n乙: 第三");
        let stats = compute_stats(&t);
        assert_eq!(stats.total, 3);
        assert_eq!(
            stats.top_senders,
            vec![("甲".to_string(), 2), ("乙".to_string(), 1)]
        );
        // 2026-01-01 00:00 UTC = 09:00 JST.
        assert_eq!(stats.time_range_start.as_deref(), Some("2026-01-01 09:00"));
        assert_eq!(stats.time_range_end.as_deref(), Some("2026-01-01 10:00"));
        // n caps collection.
        let t2 = collect_transcript(&newest, 10, 123, None, 2);
        assert_eq!(t2.lines, vec!["甲: 第二", "乙: 第三"]);
        assert_eq!(format_jst(0), "1970-01-01 09:00");
    }

    const SAMPLE: &str = "**群聊总结** 共 3 条\n**> 话题一\n> • **阿绿** 说了 [链接](https://example.com) 好\n> - 第二点 <b>&\n> 结尾 ||\n**> 话题二\n> 普通行 ||";

    #[test]
    fn sum_rich_html_exact() {
        // Expected output produced by the Python function.
        assert_eq!(
            summary_to_rich_html(SAMPLE).as_deref(),
            Some(
                "<p><b>群聊总结</b> 共 3 条</p>\
                 <details><summary>话题一</summary>\
                 <ul><li><b>阿绿</b> 说了 <a href=\"https://example.com\">链接</a> 好</li>\
                 <li>第二点 &lt;b&gt;&amp;</li></ul><p>结尾</p></details>\
                 <details><summary>话题二</summary><p>普通行</p></details>"
            )
        );
        assert_eq!(summary_to_rich_html("没有小节\n只有标题"), None);
        assert_eq!(
            summary_to_rich_html("标题\n**> **加粗标题** ||\n> 内容 ||").as_deref(),
            Some("<p>标题</p><details><summary><b>加粗标题</b></summary><p>内容</p></details>")
        );
        assert_eq!(html_escape("a\"b'c<d>&"), "a&quot;b&#x27;c&lt;d&gt;&amp;");
    }

    #[test]
    fn sum_entities_exact() {
        // Expected text/entities produced by the Python function.
        let (text, entities) = summary_to_entities(SAMPLE).unwrap();
        assert_eq!(
            text,
            "群聊总结 共 3 条\n话题一\n• 阿绿 说了 链接 好\n- 第二点 <b>&\n结尾\n话题二\n普通行"
        );
        assert_eq!(
            entities,
            vec![
                SumEntity { kind: SumEntityKind::Bold, offset: 0, length: 4, url: None },
                SumEntity { kind: SumEntityKind::Bold, offset: 17, length: 2, url: None },
                SumEntity {
                    kind: SumEntityKind::TextLink,
                    offset: 23,
                    length: 2,
                    url: Some("https://example.com".into()),
                },
                SumEntity {
                    kind: SumEntityKind::BlockquoteExpandable,
                    offset: 11,
                    length: 30,
                    url: None,
                },
                SumEntity {
                    kind: SumEntityKind::BlockquoteExpandable,
                    offset: 42,
                    length: 7,
                    url: None,
                },
            ]
        );
        assert_eq!(summary_to_entities("没有引用"), None);
        // UTF-16 offsets: emoji counts 2.
        assert_eq!(u16_len("a😀b"), 4);
    }

    #[test]
    fn sum_delivery_plan_and_truncation() {
        assert_eq!(
            delivery_plan(Some("<details/>")),
            vec![
                DeliveryStep::InlineRich,
                DeliveryStep::EditRich,
                DeliveryStep::SendRich,
                DeliveryStep::MarkdownEdit,
            ]
        );
        assert_eq!(delivery_plan(None), vec![DeliveryStep::MarkdownEdit]);
        let (rich, plan, md) = prepare_delivery(SAMPLE);
        assert!(rich.is_some());
        assert_eq!(plan.len(), 4);
        assert_eq!(md, SAMPLE);
        let (_, plan2, _) = prepare_delivery("plain");
        assert_eq!(plan2, vec![DeliveryStep::MarkdownEdit]);
        assert_eq!(truncate_chars("abcdef", 3), "abc");
        assert_eq!(truncate_chars("阿绿😀x", 3), "阿绿😀");
        assert_eq!(truncate_chars("ab", 5), "ab");
    }

    #[test]
    fn sum_messages_and_request_json() {
        assert_eq!(
            waiting_message(SumLang::Zh, 100),
            "⏳ 正在总结最近 100 条消息并生成速报图…"
        );
        assert_eq!(
            waiting_message(SumLang::En, 5),
            "⏳ Summarizing the last 5 messages and generating the brief image…"
        );
        assert_eq!(
            public_waiting_message(SumLang::Zh),
            "⏳ 收到，正在总结并生成速报图…"
        );
        assert!(public_waiting_message(SumLang::En).starts_with("⏳ Got it"));
        assert_eq!(no_messages_message(SumLang::Ja), "要約できるメッセージがありません。");
        assert_eq!(empty_result_message(SumLang::Zh), "总结失败：结果为空。");
        assert_eq!(
            timeout_message(SumLang::Zh),
            "总结超时（小八没在规定时间内回结果），稍后再试。"
        );
        assert!(is_valid_req_id("0123456789ab"));
        assert!(!is_valid_req_id("0123456789AB"));
        assert!(!is_valid_req_id("short"));

        let req = SumRequest {
            id: "0123456789ab".into(),
            chat_id: -100123,
            chat_title: "群\"名".into(),
            chat_type: "ChatType.SUPERGROUP".into(),
            time_jst: "2026-12-17 16:00".into(),
            message_id: 10,
            count: 2,
            lang: SumLang::Zh,
            stats: SumStats {
                total: 2,
                top_senders: vec![("甲".into(), 2)],
                time_range_start: Some("2026-12-17 15:00".into()),
                time_range_end: None,
            },
            transcript: "甲: 你好\n甲: 世界".into(),
            requested_at_unix: 1_797_000_000,
        };
        assert_eq!(
            req.to_json(),
            "{\"id\": \"0123456789ab\", \"chat_id\": -100123, \
             \"chat_title\": \"群\\\"名\", \"chat_type\": \"ChatType.SUPERGROUP\", \
             \"time_jst\": \"2026-12-17 16:00\", \"message_id\": 10, \"count\": 2, \
             \"lang\": \"zh\", \"stats\": {\"total\": 2, \
             \"top_senders\": [{\"name\": \"甲\", \"count\": 2}], \
             \"time_range\": {\"start\": \"2026-12-17 15:00\", \"end\": null}}, \
             \"transcript\": \"甲: 你好\\n甲: 世界\", \"requested_at\": 1797000000}"
        );
        assert_eq!(
            parse_result_summary("{\"summary\": \"  结果\\n第二行 \"}"),
            "结果\n第二行"
        );
        assert_eq!(parse_result_summary("{}"), "");
        assert_eq!(parse_result_summary("not json"), "");
        assert_eq!(parse_result_summary("{\"summary\": null}"), "");
    }

    #[test]
    fn public_sum_limiter() {
        let mut l = PublicSumLimiter::default();
        assert!(l.try_acquire(7, 1000, 300, 900).is_ok());
        // Concurrent public request rejected.
        assert_eq!(
            l.try_acquire(8, 1001, 300, 900),
            Err(PublicSumRejection::Running)
        );
        l.finish();
        // Global cooldown: 1000+300-1200 = 100s remaining.
        assert_eq!(
            l.try_acquire(8, 1200, 300, 900),
            Err(PublicSumRejection::GlobalCooldown { remaining_secs: 100 })
        );
        // Global cooled, other user ok.
        assert!(l.try_acquire(8, 1300, 300, 900).is_ok());
        l.finish();
        // First user still in per-user cooldown at 1600
        // (<1000+900): 300s remaining. Global (1300+300) cooled.
        assert_eq!(
            l.try_acquire(7, 1600, 300, 900),
            Err(PublicSumRejection::UserCooldown { remaining_secs: 300 })
        );
        assert!(l.try_acquire(7, 1900, 300, 900).is_ok());
        l.finish();
        assert_eq!(
            l.try_acquire(0, 9999, 300, 900),
            Err(PublicSumRejection::InvalidSender)
        );
    }

    #[test]
    fn public_sum_feedback_once_per_episode() {
        let mut l = PublicSumLimiter::default();
        assert!(l.try_acquire(7, 1000, 300, 900).is_ok());
        // Busy: first feedback for user 8, repeats suppressed,
        // other users still get their own.
        assert!(l.claim_feedback(8, PublicSumRejection::Running));
        assert!(!l.claim_feedback(8, PublicSumRejection::Running));
        assert!(l.claim_feedback(9, PublicSumRejection::Running));
        l.finish();
        // Same episode cooling down: no second message.
        assert!(!l.claim_feedback(
            8,
            PublicSumRejection::GlobalCooldown { remaining_secs: 100 }
        ));
        // Next accepted summary re-arms feedback.
        assert!(l.try_acquire(9, 1300, 300, 900).is_ok());
        assert!(l.claim_feedback(8, PublicSumRejection::Running));
        l.finish();
        // Per-user cooldown feedback once per own episode.
        assert!(l.claim_feedback(
            7,
            PublicSumRejection::UserCooldown { remaining_secs: 300 }
        ));
        assert!(!l.claim_feedback(
            7,
            PublicSumRejection::UserCooldown { remaining_secs: 200 }
        ));
        assert!(!l.claim_feedback(0, PublicSumRejection::InvalidSender));
        // Message wording carries the remaining seconds.
        let msg = public_rejection_message(
            SumLang::Zh,
            PublicSumRejection::GlobalCooldown { remaining_secs: 42 },
        )
        .unwrap();
        assert!(msg.contains("42"), "{msg}");
        assert!(public_rejection_message(
            SumLang::En,
            PublicSumRejection::Running
        )
        .is_some());
        assert!(public_rejection_message(
            SumLang::Zh,
            PublicSumRejection::InvalidSender
        )
        .is_none());
    }

    #[test]
    fn bot_job_roundtrip() {
        let (backend, dir) = test_backend("botjob");
        let job = BotJob::send_rich(-1001, Some(5), "<p>x</p>".into(), "x".into());
        // Simulate the python handler acking after seeing the job.
        let outbox = backend.bot_outbox_dir();
        let handle = std::thread::spawn(move || {
            for _ in 0..100 {
                if let Ok(entries) = std::fs::read_dir(&outbox) {
                    for e in entries.flatten() {
                        let name = e.file_name().to_string_lossy().to_string();
                        if name.ends_with(".json") && !name.ends_with(".ack.json") {
                            let content = std::fs::read_to_string(e.path()).unwrap();
                            assert!(content.contains("\"kind\":\"send_rich\""));
                            assert!(content.contains("\"chat_id\":-1001"));
                            let id = name.trim_end_matches(".json");
                            std::fs::write(
                                outbox.join(format!("{id}.ack.json")),
                                "{\"ok\":true,\"message_id\":42}",
                            )
                            .unwrap();
                            return;
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            panic!("job never appeared");
        });
        let mid = backend
            .run_bot_job(&job, Duration::from_secs(5))
            .unwrap();
        assert_eq!(mid, Some(42));
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- Backend tests (temp dir only; never the live sum dir) ------

    fn test_backend(name: &str) -> (SumBackend, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "musemaid-sum-test-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let backend = SumBackend {
            sum_dir: dir.clone(),
            timeout: Duration::from_millis(500),
            poll_interval: Duration::from_millis(10),
        };
        (backend, dir)
    }

    fn sample_request(id: &str) -> SumRequest {
        SumRequest {
            id: id.to_string(),
            chat_id: -100123,
            chat_title: "群名".into(),
            chat_type: "ChatType.SUPERGROUP".into(),
            time_jst: "2026-12-17 16:00".into(),
            message_id: 10,
            count: 2,
            lang: SumLang::Zh,
            stats: SumStats {
                total: 2,
                top_senders: vec![("甲".into(), 2)],
                time_range_start: None,
                time_range_end: None,
            },
            transcript: "甲: 你好".into(),
            requested_at_unix: 1_797_000_000,
        }
    }

    #[test]
    fn sum_backend_submit_poll_summary() {
        let (backend, dir) = test_backend("poll");
        let id = backend.fresh_req_id();
        assert!(is_valid_req_id(&id), "{id}");
        assert_ne!(id, backend.fresh_req_id());

        let request = sample_request(&id);
        let deadline = backend.submit(&request).unwrap();
        // Atomic write: request present with exact JSON, no tmp.
        assert_eq!(
            std::fs::read_to_string(backend.request_path(&id)).unwrap(),
            request.to_json()
        );
        assert!(!dir.join(format!("{id}.request.json.tmp")).exists());

        std::fs::write(
            backend.result_path(&id),
            "{\"summary\": \"  **群聊总结** 共 2 条  \"}",
        )
        .unwrap();
        assert_eq!(
            backend.poll_result(&id, deadline),
            SumPollOutcome::Summary("**群聊总结** 共 2 条".into())
        );
        // Request+result removed, as Python does.
        assert!(!backend.request_path(&id).exists());
        assert!(!backend.result_path(&id).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sum_backend_empty_and_timeout_cleanup() {
        let (backend, dir) = test_backend("empty");
        let id = backend.fresh_req_id();
        let deadline = backend.submit(&sample_request(&id)).unwrap();
        std::fs::write(backend.result_path(&id), "{\"summary\": \"\"}").unwrap();
        assert_eq!(backend.poll_result(&id, deadline), SumPollOutcome::Empty);
        assert!(!backend.request_path(&id).exists());

        // Timeout removes request + brief image.
        let id2 = backend.fresh_req_id();
        let deadline = backend.submit(&sample_request(&id2)).unwrap();
        std::fs::write(backend.brief_image_path(&id2), b"jpg").unwrap();
        assert_eq!(
            backend.poll_result(&id2, Instant::now()),
            SumPollOutcome::Timeout
        );
        let _ = deadline;
        assert!(!backend.request_path(&id2).exists());
        assert!(!backend.brief_image_path(&id2).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sum_backend_prepare_delivery_actions() {
        let (backend, dir) = test_backend("deliver");
        std::fs::write(dir.join("bot_username"), "example_sum_bot\n").unwrap();
        assert_eq!(backend.bot_username().as_deref(), Some("example_sum_bot"));

        let id = "0123456789ab";
        let delivery = backend.prepare_delivery(id, SAMPLE);
        assert!(delivery.rich_html.is_some());
        // Rich file written for the inline bot, byte-identical to
        // the conversion.
        assert_eq!(
            std::fs::read_to_string(backend.rich_html_path(id)).unwrap(),
            delivery.rich_html.clone().unwrap()
        );
        assert_eq!(
            delivery.actions,
            vec![
                SumTransportAction::InlineRich {
                    bot_username: "example_sum_bot".into(),
                    query: id.into(),
                    attempts: INLINE_ATTEMPTS,
                    retry_secs: INLINE_RETRY_SECS,
                    delete_command_on_success: true,
                },
                SumTransportAction::EditRich {
                    html: delivery.rich_html.clone().unwrap(),
                },
                SumTransportAction::SendRich {
                    html: delivery.rich_html.clone().unwrap(),
                    delete_command_on_success: true,
                },
                SumTransportAction::EditMarkdown(SAMPLE.into()),
            ]
        );
        backend.finish_delivery(&delivery);
        assert!(!backend.rich_html_path(id).exists());
        // Log line appended.
        let log = std::fs::read_to_string(dir.join("sum.log")).unwrap();
        assert!(log.contains("rich_html len="), "{log}");

        // No bot_username file: inline step dropped, order kept.
        std::fs::remove_file(dir.join("bot_username")).unwrap();
        let delivery = backend.prepare_delivery(id, SAMPLE);
        assert_eq!(delivery.actions.len(), 3);
        assert!(matches!(
            delivery.actions[0],
            SumTransportAction::EditRich { .. }
        ));
        backend.finish_delivery(&delivery);

        // No sections: markdown only, no rich file.
        let delivery = backend.prepare_delivery(id, "plain summary");
        assert_eq!(
            delivery.actions,
            vec![SumTransportAction::EditMarkdown("plain summary".into())]
        );
        assert!(!backend.rich_html_path(id).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sum_backend_brief_image_wait() {
        let (backend, dir) = test_backend("image");
        let id = "0123456789ab";
        // Absent until deadline.
        assert_eq!(
            backend.wait_brief_image(id, Instant::now() + Duration::from_millis(50)),
            None
        );
        std::fs::write(backend.brief_image_path(id), b"jpg").unwrap();
        let path = backend
            .wait_brief_image(id, Instant::now() + Duration::from_secs(1))
            .unwrap();
        assert_eq!(path, backend.brief_image_path(id));
        backend.cleanup_brief_image(&path);
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
