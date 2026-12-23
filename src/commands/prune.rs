use std::collections::HashSet;
use std::time::Duration;

use anyhow::Result;
use grammers_client::tl;
use grammers_session::types::{PeerId, PeerKind, PeerRef};

use crate::context::Ctx;
use crate::markdown;
use crate::telegram::messages;

/// Most messages one search may return.
const SEARCH_LIMIT: usize = 10_000;

/// Delete everything from the replied message on.
pub async fn range(ctx: &Ctx) -> Result<()> {
    let Some(reply) = ctx.needs_reply().await? else { return Ok(()) };
    let ids: Vec<i32> = ctx.history(usize::MAX, reply.id()).await?.iter().map(|message| message.id()).collect();
    ctx.delete(&ids).await?;
    report(ctx, "", ids.len(), ids.len()).await
}

/// `-selfprune`, `-dme`: the account's own messages, by count or back to the
/// replied one.
pub async fn own(ctx: &Ctx) -> Result<()> {
    let (count, min_id) = match (ctx.words().as_slice(), ctx.reply_id) {
        ([], Some(reply)) => (SEARCH_LIMIT, reply),
        ([count], _) => match count.parse() {
            Ok(count) => (count, 0),
            Err(_) => return ctx.edit("Invalid argument.").await,
        },
        _ => return ctx.edit("Invalid argument.").await,
    };
    let from = PeerId::self_user().to_ambient_ref();
    delete_from(ctx, from, ctx.app.self_id, count, min_id, "self-sent").await
}

/// `-yourprune`: messages of the replied user.
pub async fn theirs(ctx: &Ctx) -> Result<()> {
    let Some(reply) = ctx.needs_reply().await? else { return Ok(()) };
    let Ok(count) = ctx.args.parse() else {
        return ctx.edit("Invalid argument.").await;
    };
    let sender = reply.sender_ref().await.ok().flatten().filter(|peer| peer.id.kind() == PeerKind::User);
    let Some(from) = sender else {
        return ctx.edit("The sender of this message is not a user.").await;
    };
    let user_id = from.id.bare_id().unwrap_or_default();
    delete_from(ctx, from, user_id, count, 0, " of this user").await
}

async fn delete_from(ctx: &Ctx, from: PeerRef, user_id: i64, count: usize, min_id: i32, whose: &str) -> Result<()> {
    // Removed first so that it does not count.
    if let Err(e) = ctx.delete(&[ctx.msg.id()]).await {
        eprintln!("musemaid: cannot delete the command: {e:#}");
    }
    let mut seen = HashSet::from([ctx.msg.id()]);
    let mut ids = Vec::new();
    // The search index lags behind, so the newest messages come from history.
    for message in ctx.history(100, min_id).await? {
        let sent_by_them = message.sender_id().is_some_and(|id| id.bot_api_dialog_id() == Some(user_id));
        let ours = user_id == ctx.app.self_id && message.outgoing();
        if (sent_by_them || ours) && seen.insert(message.id()) {
            ids.push(message.id());
        }
    }
    let mut offset_id = 0;
    while ids.len() < count.min(SEARCH_LIMIT) {
        let page = messages(ctx.client().invoke(&search(ctx, from, min_id, offset_id)).await?);
        let Some(last) = page.last() else { break };
        offset_id = last.id;
        ids.extend(page.iter().map(|message| message.id).filter(|id| seen.insert(*id)));
    }
    ids.truncate(count);
    ctx.delete(&ids).await?;
    let wanted = if min_id > 0 { ids.len() } else { count };
    report(ctx, whose, ids.len(), wanted).await
}

fn search(ctx: &Ctx, from: PeerRef, min_id: i32, offset_id: i32) -> tl::functions::messages::Search {
    tl::functions::messages::Search {
        peer: ctx.peer.into(),
        q: String::new(),
        from_id: Some(from.into()),
        saved_peer_id: None,
        saved_reaction: None,
        top_msg_id: ctx.topic,
        filter: tl::enums::MessagesFilter::InputMessagesFilterEmpty,
        min_date: 0,
        max_date: 0,
        offset_id,
        add_offset: 0,
        limit: 100,
        max_id: ctx.msg.id(),
        // Exclusive.
        min_id: min_id.saturating_sub(1),
        hash: 0,
    }
}

async fn report(ctx: &Ctx, whose: &str, deleted: usize, wanted: usize) -> Result<()> {
    let space = if whose.is_empty() || whose.starts_with(' ') { "" } else { " " };
    ctx.app.log(&format!("Deleted in bulk{space}{whose} {deleted} / {wanted} messages.")).await?;
    let notice = ctx.send(markdown::message(&format!("deleted {deleted} / {wanted} messages."))).await?;
    tokio::time::sleep(Duration::from_secs(1)).await;
    ctx.delete(&[notice.id()]).await
}

pub async fn del(ctx: &Ctx) -> Result<()> {
    let Some(reply) = ctx.needs_reply().await? else { return Ok(()) };
    ctx.delete(&[reply.id()]).await?;
    ctx.delete(&[ctx.msg.id()]).await?;
    ctx.app.log("A message was deleted.").await
}
