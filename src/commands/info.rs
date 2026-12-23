use anyhow::Result;
use grammers_client::message::Message;
use grammers_client::peer::Peer;
use grammers_client::tl;

use crate::context::Ctx;
use crate::markdown::{escape, escape_code};
use crate::telegram::{peer_ref, reply_ids};
use crate::util::unique_id;

pub async fn id(ctx: &Ctx) -> Result<()> {
    let mut text = format!("Message ID: `{}`\n\n**Chat**\nid: `{}`", ctx.msg.id(), ctx.chat_id);
    match ctx.msg.peer() {
        Some(user @ Peer::User(_)) => text += &names(user),
        Some(chat) => {
            text += &names(chat);
            text += &format!("\nprotected: `{}`", is_protected(chat));
        }
        None => {}
    }
    if let Some(topic) = ctx.topic {
        text += &format!("\ntopic ID: `{topic}`");
    }
    if let Some(reply) = &ctx.reply {
        text += &format!("\n\nThe following is the information of the reply message\nMessage ID: `{}`", reply.id());
        text += &sender(reply);
        text += &forward(ctx, reply).await;
    }
    ctx.edit(&text).await
}

fn is_protected(chat: &Peer) -> bool {
    match chat {
        Peer::Group(group) => match &group.raw {
            tl::enums::Chat::Chat(chat) => chat.noforwards,
            tl::enums::Chat::Channel(chat) => chat.noforwards,
            _ => false,
        },
        Peer::Channel(channel) => channel.raw.noforwards,
        _ => false,
    }
}

/// Everything known about a peer except its id.
fn names(peer: &Peer) -> String {
    let mut text = String::new();
    let mut code = |label: &str, value: Option<&str>| {
        if let Some(value) = value {
            text += &format!("\n{label}: `{}`", escape_code(value));
        }
    };
    if let Peer::User(user) = peer {
        if user.is_bot() {
            code("is_bot", Some("Yes"));
        }
        code("first_name", user.first_name());
        code("last_name", user.last_name());
        code("dc", user.photo().map(|photo| photo.dc_id.to_string()).as_deref());
        if user.deleted() {
            text += "\n**deleted account**";
        }
    } else {
        code("title", peer.name());
    }
    if let Some(username) = peer.username() {
        text += &format!("\nusername: @{}", escape(username));
    }
    text
}

fn described(title: &str, id: i64, peer: Option<&Peer>) -> String {
    format!("\n\n**{title}**\nid: `{id}`{}", peer.map(names).unwrap_or_default())
}

fn sender(message: &Message) -> String {
    let Some(id) = message.sender_id().and_then(|id| id.bot_api_dialog_id()) else {
        return String::new();
    };
    described(if id > 0 { "User" } else { "Chat" }, id, message.sender())
}

async fn forward(ctx: &Ctx, message: &Message) -> String {
    let Some(tl::enums::MessageFwdHeader::Header(header)) = message.forward_header() else {
        return String::new();
    };
    let mut text = String::new();
    if let Some(id) = header.from_id.map(grammers_session::types::PeerId::from) {
        let id = id.bot_api_dialog_id().unwrap_or_default();
        let peer = match peer_ref(&ctx.app.session, id).await {
            Some(peer) => ctx.client().resolve_peer(peer).await.ok(),
            None => None,
        };
        text = described(if id > 0 { "Forward From User" } else { "Forward From Channel" }, id, peer.as_ref());
    } else if let Some(name) = &header.from_name {
        text = format!("\n\n**Forward From User**\nsender_name: `{}`", escape_code(name));
    }
    if let Some(id) = header.channel_post {
        text += &format!("\nmessage_id: `{id}`");
    }
    if let Some(author) = &header.post_author {
        text += &format!("\npost_author: `{}`", escape_code(author));
    }
    text
}

/// `-log` removes the command afterwards, `-uslog` confirms.
pub async fn log(ctx: &Ctx) -> Result<()> {
    save_to_log(ctx, true).await
}

pub async fn uslog(ctx: &Ctx) -> Result<()> {
    save_to_log(ctx, false).await
}

async fn save_to_log(ctx: &Ctx, silent: bool) -> Result<()> {
    let Some(log_chat) = ctx.app.log_chat else {
        return ctx.edit("Something went wrong, woooo~ Logging has been disabled.").await;
    };
    if let Some(reply) = ctx.reply_id {
        ctx.client().forward_messages(log_chat, &[reply], ctx.peer).await?;
    } else if !ctx.args.is_empty() {
        ctx.app.log(&ctx.args).await?;
    } else {
        return ctx.edit("Invalid argument.").await;
    }
    if silent {
        ctx.delete_answer().await
    } else {
        ctx.edit("Logged.").await
    }
}

/// Forward the replied message to the same place n times.
pub async fn repeat(ctx: &Ctx) -> Result<()> {
    const MAX: usize = 100;
    let Some(reply) = ctx.needs_reply().await? else { return Ok(()) };
    let count: usize = match ctx.args.as_str() {
        "" => 1,
        count => match count.parse() {
            Ok(count) if count <= MAX => count,
            Ok(_) => return ctx.edit(&format!("oh oh something went wrong... at most {MAX} times")).await,
            Err(_) => return ctx.edit("Invalid argument.").await,
        },
    };
    ctx.delete_answer().await?;
    let mut request = tl::functions::messages::ForwardMessages {
        silent: false,
        background: false,
        with_my_score: false,
        drop_author: false,
        drop_media_captions: false,
        noforwards: false,
        allow_paid_floodskip: false,
        from_ephemeral: false,
        from_peer: ctx.peer.into(),
        id: vec![reply.id()],
        random_id: Vec::new(),
        to_peer: ctx.peer.into(),
        top_msg_id: reply_ids(reply.reply_header().as_ref()).1,
        reply_to: None,
        schedule_date: None,
        schedule_repeat_period: None,
        send_as: None,
        quick_reply_shortcut: None,
        effect: None,
        video_timestamp: None,
        allow_paid_stars: None,
        suggested_post: None,
    };
    for _ in 0..count {
        request.random_id = vec![unique_id() as i64];
        ctx.client().invoke(&request).await?;
    }
    Ok(())
}
