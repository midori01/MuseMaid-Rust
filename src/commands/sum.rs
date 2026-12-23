//! `-sum`: a Muse hook writes the summary. We leave requests in a directory
//! that it watches and wait for its answer; an inline bot posts the result.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use chrono::DateTime;
use grammers_client::media::Media;
use grammers_client::message::Message;
use grammers_client::peer::Peer;
use grammers_client::tl;
use serde_json::{json, Value};
use tokio::time::{sleep, Instant};

use crate::context::Ctx;
use crate::util::{env_nonempty, home_path, now_unix, unique_id, write_private};

const USAGE: &str = "Usage: `-sum [n] [zh|en|ja]`, e.g. `-sum 200`, `-sum en`, `-sum 200 ja` (default zh)";
const TIMEOUT: Duration = Duration::from_secs(420);
const IMAGE: &str = r#"<p><img src="tg://photo?id=brief"/></p>"#;

pub async fn run(ctx: &Ctx) -> Result<()> {
    let arguments = parse_arguments(&ctx.args);
    let lang = arguments.map_or(Lang::Zh, |(_, lang)| lang);
    let exchange = Exchange::open();
    // Without the token there is no bot and most likely no hook.
    ensure!(exchange.path("bot_token").exists(), lang.unavailable());
    if ctx.public_sum {
        return for_member(ctx, &exchange, arguments, lang).await;
    }
    let Some((count, lang)) = arguments else { return ctx.edit(USAGE).await };
    let deadline = Instant::now() + TIMEOUT;
    let request = Request::collect(ctx, count, lang).await?;
    ctx.edit(&lang.waiting(request.count)).await?;
    let (summary, _files) = exchange.summarize(&request, deadline).await?;
    let image = exchange.image(&request.id, deadline).await;
    deliver(ctx, &exchange, &request.id, &summary, image.is_some()).await
}

/// Someone from a public group asked, so the bot does all the talking.
async fn for_member(ctx: &Ctx, exchange: &Exchange, arguments: Option<(usize, Lang)>, lang: Lang) -> Result<()> {
    let config = &ctx.app.config;
    let send = |text: &str| json!({"kind": "send_text", "reply_to_message_id": ctx.msg.id(), "text": text});
    let admission =
        limiter().admit(ctx.sender_id, now_unix(), config.sum_public_cooldown_secs, config.sum_public_user_cooldown_secs);
    let turn = match admission {
        Ok(()) => Turn,
        Err(rejection) => {
            eprintln!("musemaid: public -sum by {} rejected: {rejection:?}", ctx.sender_id);
            if limiter().told.insert(ctx.sender_id) {
                exchange.bot(ctx.chat_id, send(&lang.rejected(rejection))).await?;
            }
            return Ok(());
        }
    };
    let Some((count, lang)) = arguments else {
        exchange.bot(ctx.chat_id, send(USAGE)).await?;
        return Ok(());
    };
    let waiting = exchange.bot(ctx.chat_id, send(lang.accepted())).await.unwrap_or_else(|e| {
        eprintln!("musemaid: public -sum: {e:#}");
        None
    });
    let result = async {
        let deadline = Instant::now() + TIMEOUT;
        let request = Request::collect(ctx, count.min(config.sum_public_max_n as usize), lang).await?;
        let (summary, _files) = exchange.summarize(&request, deadline).await?;
        drop(turn);
        let image = exchange.image(&request.id, deadline).await;
        let html = rich_html(&summary).map(|html| if image.is_some() { html + IMAGE } else { html });
        let job = json!({
            "kind": "send_rich",
            "reply_to_message_id": ctx.msg.id(),
            "rich_html": html,
            "text": summary,
            "photo_path": image.as_ref().map(|image| image.0.to_string_lossy()),
        });
        exchange.bot(ctx.chat_id, job).await
    }
    .await;
    if let Some(id) = waiting {
        let job = match &result {
            Ok(_) => json!({"kind": "delete", "message_id": id}),
            Err(e) => json!({"kind": "edit_text", "message_id": id, "text": e.to_string()}),
        };
        exchange.bot(ctx.chat_id, job).await?;
    }
    result.map(|_| ())
}

/// Accounts without Premium cannot send rich messages themselves, but they can
/// send the bot's inline results.
async fn deliver(ctx: &Ctx, exchange: &Exchange, id: &str, summary: &str, has_image: bool) -> Result<()> {
    if let Some(html) = rich_html(summary) {
        let page = File(exchange.path(&format!("{id}.rich.html")));
        write_private(&page.0, (html.clone() + if has_image { IMAGE } else { "" }).as_bytes())?;
        match send_inline(ctx, exchange, id).await {
            Ok(()) => return ctx.delete_answer().await,
            Err(e) => eprintln!("musemaid: sum: inline bot: {e:#}"),
        }
        match ctx.edit_rich(&html).await {
            Ok(()) => return Ok(()),
            Err(e) => eprintln!("musemaid: sum: rich message: {e:#}"),
        }
    }
    let text = summary.replace("**>", ">").replace("||", "");
    ctx.edit(&text.chars().take(4000).collect::<String>()).await
}

async fn send_inline(ctx: &Ctx, exchange: &Exchange, query: &str) -> Result<()> {
    let name = std::fs::read_to_string(exchange.path("bot_username")).context("bot_username")?;
    let bot = ctx.client().resolve_username(name.trim()).await?.context("no such bot")?;
    let bot = bot.to_ref().await.ok().flatten().context("no reference to the bot")?;
    let query = tl::functions::messages::GetInlineBotResults {
        bot: bot.into(),
        peer: ctx.peer.into(),
        geo_point: None,
        query: query.into(),
        offset: String::new(),
    };
    let mut attempts = 5;
    let (query_id, id) = loop {
        let answer = ctx.client().invoke(&query).await.map(|tl::enums::messages::BotResults::Results(answer)| answer);
        attempts -= 1;
        match answer {
            Ok(answer) => match answer.results.first() {
                Some(result) => break (answer.query_id, result.id().to_string()),
                None if attempts == 0 => bail!("no inline result"),
                None => {}
            },
            Err(e) if attempts == 0 => return Err(e.into()),
            Err(_) => {}
        }
        sleep(Duration::from_secs(2)).await;
    };
    let request = tl::functions::messages::SendInlineBotResult {
        silent: false,
        background: false,
        clear_draft: false,
        hide_via: false,
        peer: ctx.peer.into(),
        reply_to: ctx.reply_to_topic(),
        random_id: unique_id() as i64,
        query_id,
        id,
        schedule_date: None,
        send_as: None,
        quick_reply_shortcut: None,
        allow_paid_stars: None,
    };
    ctx.client().invoke(&request).await?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Lang {
    Zh,
    En,
    Ja,
}

impl Lang {
    fn parse(code: &str) -> Option<Self> {
        match code {
            "zh" => Some(Self::Zh),
            "en" => Some(Self::En),
            "ja" => Some(Self::Ja),
            _ => None,
        }
    }

    fn pick<'a>(self, zh: &'a str, en: &'a str, ja: &'a str) -> &'a str {
        match self {
            Self::Zh => zh,
            Self::En => en,
            Self::Ja => ja,
        }
    }

    fn waiting(self, count: usize) -> String {
        match self {
            Self::Zh => format!("⏳ 正在总结最近 {count} 条消息并生成速报图…"),
            Self::En => format!("⏳ Summarizing the last {count} messages and generating the brief image…"),
            Self::Ja => format!("⏳ 直近 {count} 件のメッセージを要約し、速報画像を生成中…"),
        }
    }

    fn accepted(self) -> &'static str {
        self.pick(
            "⏳ 收到，正在总结并生成速报图…",
            "⏳ Got it — summarizing and generating the brief image…",
            "⏳ 受け付けました。要約と速報画像を生成中…",
        )
    }

    fn rejected(self, rejection: Rejection) -> String {
        let Rejection::Wait(secs) = rejection else {
            let text = self.pick(
                "⏳ 正在生成上一份总结，请稍后再试。",
                "⏳ A summary is already being generated; please try again shortly.",
                "⏳ 前回の要約を生成中です。少し待ってから再試行してください。",
            );
            return text.into();
        };
        match self {
            Self::Zh => format!("⏳ 冷却中，还剩 {secs} 秒后再试。"),
            Self::En => format!("⏳ Cooling down; please try again in {secs}s."),
            Self::Ja => format!("⏳ クールダウン中です。あと {secs} 秒で再試行できます。"),
        }
    }

    fn no_messages(self) -> &'static str {
        self.pick("没有可总结的消息。", "No messages to summarize.", "要約できるメッセージがありません。")
    }

    fn empty(self) -> &'static str {
        self.pick(
            "总结失败：结果为空。",
            "Summary failed: empty result.",
            "要約に失敗しました：結果が空です。",
        )
    }

    fn unavailable(self) -> &'static str {
        self.pick(
            "总结不可用：-sum 需要 Muse hook + 子代理后端和 inline bot，当前未配置。",
            "Summary unavailable: -sum requires the Muse hook + subagent backend and inline bot, which are not configured.",
            "要約は利用できません：-sum には Muse hook + サブエージェント backend と inline bot が必要です（未設定）。",
        )
    }

    fn timed_out(self) -> &'static str {
        self.pick(
            "总结超时（小八没在规定时间内回结果），稍后再试。",
            "Summary timed out. Please try again later.",
            "要約がタイムアウトしました。しばらくしてから再試行してください。",
        )
    }
}

fn parse_arguments(text: &str) -> Option<(usize, Lang)> {
    let (mut count, mut lang) = (None, None);
    for word in text.split_whitespace() {
        if let Some(parsed) = Lang::parse(&word.to_ascii_lowercase()) {
            if lang.replace(parsed).is_some() {
                return None;
            }
        } else if count.replace(word.parse::<usize>().ok()?).is_some() {
            return None;
        }
    }
    Some((count.unwrap_or(100).clamp(1, 1000), lang.unwrap_or(Lang::Zh)))
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Rejection {
    Running,
    /// Seconds left.
    Wait(u64),
}

/// Limits for members: one summary at a time, with cooldowns.
#[derive(Default)]
struct Limiter {
    running: bool,
    last: Option<i64>,
    last_by_user: HashMap<i64, i64>,
    /// Users who got a rejection notice since the last admission.
    told: HashSet<i64>,
}

impl Limiter {
    fn admit(&mut self, user: i64, now: i64, cooldown: u64, user_cooldown: u64) -> Result<(), Rejection> {
        if self.running {
            return Err(Rejection::Running);
        }
        let left = |last: Option<&i64>, cooldown: u64| last.map_or(0, |last| last + cooldown as i64 - now);
        let left = left(self.last.as_ref(), cooldown).max(left(self.last_by_user.get(&user), user_cooldown));
        if left > 0 {
            return Err(Rejection::Wait(left as u64));
        }
        self.running = true;
        self.last = Some(now);
        self.last_by_user.retain(|_, last| now - *last < user_cooldown as i64);
        self.last_by_user.insert(user, now);
        self.told.clear();
        Ok(())
    }
}

fn limiter() -> MutexGuard<'static, Limiter> {
    static LIMITER: LazyLock<Mutex<Limiter>> = LazyLock::new(Mutex::default);
    LIMITER.lock().expect("sum limiter lock")
}

/// An admitted summary in progress.
struct Turn;

impl Drop for Turn {
    fn drop(&mut self) {
        limiter().running = false;
    }
}

/// Removed on drop.
struct File(PathBuf);

impl Drop for File {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The directory shared with the hook and the bot.
struct Exchange(PathBuf);

impl Exchange {
    fn open() -> Self {
        let dir = env_nonempty("MUSEMAID_SUM_DIR").map(PathBuf::from);
        Self(dir.unwrap_or_else(|| home_path("musemaid-deploy/data/sum")))
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    /// The files are returned as well: the picture is drawn from them.
    async fn summarize(&self, request: &Request, deadline: Instant) -> Result<(String, [File; 2])> {
        let question = File(self.path(&format!("{}.request.json", request.id)));
        let answer = File(self.path(&format!("{}.result.json", request.id)));
        write_private(&question.0, request.json.to_string().as_bytes())?;
        ensure!(appears(&answer.0, deadline, Duration::from_secs(2)).await, request.lang.timed_out());
        let content: Value = serde_json::from_slice(&std::fs::read(&answer.0)?).unwrap_or_default();
        let summary = content["summary"].as_str().unwrap_or_default().trim();
        ensure!(!summary.is_empty(), request.lang.empty());
        Ok((summary.into(), [question, answer]))
    }

    /// The picture is drawn in parallel and may take longer than the text.
    async fn image(&self, id: &str, deadline: Instant) -> Option<File> {
        let image = File(self.path(&format!("{id}.jpg")));
        appears(&image.0, deadline, Duration::from_secs(2)).await.then_some(image)
    }

    /// Have the bot do something in a chat; returns the message id.
    async fn bot(&self, chat_id: i64, mut job: Value) -> Result<Option<i64>> {
        job["chat_id"] = chat_id.into();
        let id = new_id();
        let job_file = File(self.path(&format!("bot_outbox/{id}.json")));
        let answer = File(self.path(&format!("bot_outbox/{id}.ack.json")));
        write_private(&job_file.0, job.to_string().as_bytes())?;
        // Longer than the bot's own timeouts, so that nothing is reported twice.
        let limit = Duration::from_secs(if job["kind"] == "send_rich" { 180 } else { 60 });
        let answered = appears(&answer.0, Instant::now() + limit, Duration::from_millis(200)).await;
        ensure!(answered, "no answer from the bot (is sum-inline running and the bot in the group?)");
        let answer: Value = serde_json::from_slice(&std::fs::read(&answer.0)?)?;
        ensure!(answer["ok"] == true, "bot: {}", answer["error"].as_str().unwrap_or("failed"));
        Ok(answer["message_id"].as_i64())
    }
}

async fn appears(path: &Path, deadline: Instant, interval: Duration) -> bool {
    while !path.exists() {
        if Instant::now() >= deadline {
            return false;
        }
        sleep(interval).await;
    }
    true
}

/// The hook and the bot expect 12 hex digits.
fn new_id() -> String {
    format!("{:012x}", unique_id() & 0xFFFF_FFFF_FFFF)
}

struct Request {
    id: String,
    lang: Lang,
    count: usize,
    json: Value,
}

impl Request {
    async fn collect(ctx: &Ctx, count: usize, lang: Lang) -> Result<Self> {
        // Some messages have nothing to summarize.
        let mut messages = ctx.history(count * 2 + 50, 0).await?;
        messages.retain(|message| message.id() < ctx.msg.id());
        let lines = messages.iter().filter_map(|message| Some((message, line(message, ctx.chat_id)?)));
        let mut lines: Vec<(&Message, String)> = lines.take(count).collect();
        lines.reverse();
        let (Some((first, _)), Some((last, _))) = (lines.first(), lines.last()) else { bail!(lang.no_messages()) };

        let mut senders: Vec<(String, usize)> = Vec::new();
        for (message, _) in &lines {
            let name = sender_name(message);
            match senders.iter_mut().find(|(known, _)| *known == name) {
                Some((_, count)) => *count += 1,
                None => senders.push((name, 1)),
            }
        }
        senders.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
        senders.truncate(10);
        let senders: Vec<Value> = senders.iter().map(|(name, count)| json!({"name": name, "count": count})).collect();

        let id = new_id();
        let transcript: Vec<&str> = lines.iter().map(|(_, line)| line.as_str()).collect();
        let json = json!({
            "id": id,
            "chat_id": ctx.chat_id,
            "chat_title": ctx.msg.peer().and_then(Peer::name).unwrap_or_default(),
            // The hook tells private chats by "PRIVATE".
            "chat_type": match ctx.msg.peer() {
                Some(Peer::User(user)) if user.is_bot() => "ChatType.BOT",
                Some(Peer::User(_)) | None => "ChatType.PRIVATE",
                Some(Peer::Group(group)) if group.is_megagroup() => "ChatType.SUPERGROUP",
                Some(Peer::Group(_)) => "ChatType.GROUP",
                Some(Peer::Channel(_)) => "ChatType.CHANNEL",
                Some(_) => "ChatType.OTHER",
            },
            "time_jst": format_jst(now_unix()),
            "message_id": ctx.msg.id(),
            "count": lines.len(),
            "lang": lang.pick("zh", "en", "ja"),
            "stats": {
                "total": lines.len(),
                "top_senders": senders,
                "time_range": {"start": format_jst(first.date().as_second()), "end": format_jst(last.date().as_second())},
            },
            "transcript": transcript.join("\n"),
            "requested_at": now_unix(),
        });
        Ok(Self { id, lang, count: lines.len(), json })
    }
}

fn format_jst(unix: i64) -> String {
    let time = DateTime::from_timestamp(unix + 9 * 3600, 0).unwrap_or_default();
    time.format("%Y-%m-%d %H:%M").to_string()
}

fn sender_name(message: &Message) -> String {
    let Some(sender) = message.sender() else { return "系统".into() };
    let name = match sender {
        Peer::User(user) => user.full_name(),
        chat => chat.name().unwrap_or_default().into(),
    };
    match sender.username() {
        _ if !name.trim().is_empty() => name.trim().into(),
        Some(username) => format!("@{username}"),
        None => sender.id().bot_api_dialog_id().unwrap_or_default().to_string(),
    }
}

/// "sender: [media] text [link: url]"; None for service and empty messages.
fn line(message: &Message, chat_id: i64) -> Option<String> {
    if message.action().is_some() {
        return None;
    }
    let media = message.media().as_ref().and_then(media_label).unwrap_or_default();
    let body = format!("{media} {}", message.text().trim());
    let body = Some(body.trim()).filter(|body| !body.is_empty())?;
    Some(format!("{}: {body}{}", sender_name(message), link(chat_id, message.id())))
}

fn media_label(media: &Media) -> Option<&'static str> {
    Some(match media {
        Media::Photo(_) => "[图片]",
        Media::Sticker(_) => "[贴纸]",
        Media::Contact(_) => "[联系人]",
        Media::Poll(_) => "[投票]",
        Media::Geo(_) | Media::GeoLive(_) | Media::Venue(_) => "[位置]",
        Media::Document(document) if document.is_animated() => "[动图]",
        Media::Document(document) => match document.mime_type().unwrap_or_default() {
            // Voice messages are the only ones sent as Ogg.
            "audio/ogg" => "[语音]",
            mime if mime.starts_with("audio/") => "[音频]",
            mime if mime.starts_with("video/") => "[视频]",
            _ => "[文件]",
        },
        _ => return None,
    })
}

/// Only supergroup and channel messages have links.
fn link(chat_id: i64, message_id: i32) -> String {
    let channel = chat_id.to_string().strip_prefix("-100").map(str::to_string);
    channel.filter(|id| id.len() >= 10).map_or_else(String::new, |id| format!(" [link: https://t.me/c/{id}/{message_id}]"))
}

/// Convert the summary's collapsible quotes into sections of a rich message.
/// They start with `**>`, continue with `>` and end with `||`.
fn rich_html(summary: &str) -> Option<String> {
    fn close(html: &mut String, open: &mut Vec<&str>, keep: usize) {
        while open.len() > keep {
            html.extend(open.pop());
        }
    }
    let summary: String = summary.chars().take(6000).collect();
    let mut html = String::new();
    let mut open = Vec::new();
    for line in summary.lines().map(str::trim) {
        let ends = line.ends_with("||");
        let line = line.trim_end_matches('|').trim_end();
        if let Some(title) = line.strip_prefix("**>") {
            close(&mut html, &mut open, 0);
            html += &format!("<details><summary>{}</summary>", inline_html(title.trim()));
            open.push("</details>");
        } else if let Some(text) = line.strip_prefix('>').map(str::trim) {
            if let Some(item) = text.strip_prefix(['•', '-', '·']) {
                if open.last() != Some(&"</ul>") {
                    html += "<ul>";
                    open.push("</ul>");
                }
                html += &format!("<li>{}</li>", inline_html(item.trim()));
            } else if !text.is_empty() {
                close(&mut html, &mut open, 1);
                html += &format!("<p>{}</p>", inline_html(text));
            }
        } else if !line.is_empty() {
            close(&mut html, &mut open, 0);
            html += &format!("<p>{}</p>", inline_html(line));
        }
        if ends {
            close(&mut html, &mut open, 0);
        }
    }
    close(&mut html, &mut open, 0);
    html.contains("<details>").then_some(html)
}

/// Bold text and links.
fn inline_html(mut text: &str) -> String {
    let mut html = String::new();
    while let Some(start) = text.find(['*', '[']) {
        let (before, rest) = text.split_at(start);
        html += &escape_html(before);
        let bold = rest.strip_prefix("**").and_then(|rest| rest.split_once("**"));
        if let Some((bold, after)) = bold.filter(|(bold, _)| !bold.is_empty()) {
            html += &format!("<b>{}</b>", escape_html(bold));
            text = after;
        } else if let Some((label, url, after)) = markdown_link(rest) {
            html += &format!("<a href=\"{}\">{}</a>", escape_html(url), escape_html(label));
            text = after;
        } else {
            html += &rest[..1];
            text = &rest[1..];
        }
    }
    html + &escape_html(text)
}

/// `[label](url)` and what follows it.
fn markdown_link(text: &str) -> Option<(&str, &str, &str)> {
    let (label, rest) = text.strip_prefix('[')?.split_once("](")?;
    let (url, after) = rest.split_once(')')?;
    let valid = (url.starts_with("https://") || url.starts_with("http://")) && !url.contains(char::is_whitespace);
    (valid && !label.is_empty() && !label.contains(']')).then_some((label, url, after))
}

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::TempPath;

    #[test]
    fn arguments() {
        assert_eq!(parse_arguments(""), Some((100, Lang::Zh)));
        assert_eq!(parse_arguments("JA 5000"), Some((1000, Lang::Ja)));
        assert_eq!(parse_arguments("0"), Some((1, Lang::Zh)));
        for bad in ["5 6", "en ja", "-5", "fr"] {
            assert_eq!(parse_arguments(bad), None, "{bad}");
        }
    }

    #[test]
    fn cooldowns() {
        let mut limiter = Limiter::default();
        assert_eq!(limiter.admit(1, 1000, 300, 900), Ok(()));
        assert_eq!(limiter.admit(2, 1000, 300, 900), Err(Rejection::Running));
        limiter.running = false;
        assert_eq!(limiter.admit(2, 1100, 300, 900), Err(Rejection::Wait(200)));
        assert!(limiter.told.insert(2));
        assert_eq!(limiter.admit(1, 1300, 300, 900), Err(Rejection::Wait(600)));
        assert_eq!(limiter.admit(2, 1300, 300, 900), Ok(()));
        assert!(limiter.told.is_empty());
        limiter.running = false;
        assert_eq!(limiter.admit(1, 1900, 300, 900), Ok(()));
    }

    #[test]
    fn links() {
        assert_eq!(link(-1001234567890, 5), " [link: https://t.me/c/1234567890/5]");
        assert_eq!(link(-100123, 5), "");
        assert_eq!(link(1001234567890, 5), "");
    }

    #[test]
    fn rich_messages() {
        let summary = "📊 **Title**\nchat · now\n\n**> 📌 **One**\n> a <b> [图片] [src](https://t.me/c/1/2)||\n\n\
                       **> **Two**\n> • x\n> • y\n> z||\nend";
        assert_eq!(
            rich_html(summary).unwrap(),
            "<p>📊 <b>Title</b></p><p>chat · now</p>\
             <details><summary>📌 <b>One</b></summary>\
             <p>a &lt;b&gt; [图片] <a href=\"https://t.me/c/1/2\">src</a></p></details>\
             <details><summary><b>Two</b></summary><ul><li>x</li><li>y</li></ul><p>z</p></details><p>end</p>"
        );
        assert_eq!(rich_html("plain **text**"), None);
        assert_eq!(inline_html("[x](javascript:a) 2*3"), "[x](javascript:a) 2*3");
    }

    #[tokio::test]
    async fn exchange_files() {
        let dir = TempPath::new("");
        let exchange = Exchange(dir.to_path_buf());
        let request = Request { id: new_id(), lang: Lang::En, count: 1, json: json!({"transcript": "a"}) };
        let result = exchange.path(&format!("{}.result.json", request.id));
        let hook = async {
            assert!(appears(&exchange.path(&format!("{}.request.json", request.id)), Instant::now() + TIMEOUT, Duration::from_millis(5)).await);
            std::fs::write(&result, r#"{"summary": " done "}"#).unwrap();
        };
        let (summary, ()) = tokio::join!(exchange.summarize(&request, Instant::now() + TIMEOUT), hook);
        let (summary, files) = summary.unwrap();
        assert_eq!((summary.as_str(), files.iter().filter(|file| file.0.exists()).count()), ("done", 2));
        drop(files);
        assert_eq!(std::fs::read_dir(&*dir).unwrap().count(), 0);
        let error = exchange.summarize(&request, Instant::now()).await.err().unwrap();
        assert_eq!(error.to_string(), Lang::En.timed_out());
    }
}
