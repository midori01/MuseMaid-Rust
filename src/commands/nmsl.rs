use std::time::Duration;

use anyhow::Result;
use grammers_client::peer::Peer;
use grammers_client::tl;
use grammers_session::types::PeerKind;

use crate::context::Ctx;
use crate::markdown::escape;

pub async fn run(ctx: &Ctx) -> Result<()> {
    if ctx.chat_id > 0 {
        return Ok(());
    }
    let target = match &ctx.reply {
        Some(reply) => reply.sender_ref().await.ok().flatten().filter(|peer| peer.id.kind() == PeerKind::User),
        None => None,
    };
    let (Some(target), Some(reply)) = (target, &ctx.reply) else {
        ctx.edit("You must reply to the target message").await?;
        tokio::time::sleep(Duration::from_secs(10)).await;
        return ctx.delete_answer().await;
    };
    match ctx.client().set_banned_rights(ctx.peer, target).view_messages(false).await {
        Err(e) if e.is("CHAT_ADMIN_REQUIRED") => return ctx.edit("Insufficient permission to ban the user").await,
        result => result?,
    }
    let history = tl::functions::channels::DeleteParticipantHistory { channel: ctx.peer.into(), participant: target.into() };
    let deleted = ctx.client().invoke(&history).await;

    let id = target.id.bare_id().unwrap_or_default();
    let user = match reply.sender().and_then(Peer::name) {
        Some(name) => format!("[{}](tg://user?id={id})", escape(name)),
        None => id.to_string(),
    };
    let title = escape(ctx.msg.peer().and_then(Peer::name).unwrap_or("None"));
    let mut text = format!("User {user} (`{id}`) has been banned from group {title} (`{}`).", ctx.chat_id);
    if let Err(e) = deleted {
        text += &format!("\nTheir messages could not be deleted: {}", escape(&e.to_string()));
    }
    ctx.edit(&text).await
}
