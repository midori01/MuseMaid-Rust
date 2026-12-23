use anyhow::Result;
use grammers_client::media::Media;
use grammers_client::peer::{Peer, User};
use grammers_client::tl;
use grammers_session::types::{PeerId, PeerRef};

use crate::context::Ctx;
use crate::markdown::{self, escape, escape_code};
use crate::telegram::peer_ref;
use crate::util::TempPath;

/// The user named by an id or username argument.
pub async fn find_user(ctx: &Ctx, name: &str) -> Option<PeerRef> {
    if let Ok(id) = name.parse() {
        return peer_ref(&ctx.app.session, id).await;
    }
    let peer = ctx.client().resolve_username(name.trim_start_matches('@')).await.ok()??;
    peer.to_ref().await.ok()?
}

pub async fn profile(ctx: &Ctx) -> Result<()> {
    ctx.edit("Generating user profile summary . . .").await?;
    let peer = match (&ctx.reply, ctx.words().as_slice()) {
        (Some(reply), []) => reply.sender_ref().await.ok().flatten(),
        (None, []) => Some(PeerId::self_user().to_ambient_ref()),
        (_, [name]) => find_user(ctx, name).await,
        _ => return ctx.edit("Oops ~Invalid argument.").await,
    };
    let user = match peer {
        Some(peer) if peer.id == PeerId::self_user() => ctx.client().get_me().await.ok(),
        Some(peer) => match ctx.client().resolve_peer(peer).await {
            Ok(Peer::User(user)) => Some(user),
            _ => None,
        },
        None => None,
    };
    let Some((user, caption)) = user.and_then(|user| caption(&user).map(|caption| (user, caption))) else {
        return ctx.edit("Oops ~The specified user does not exist.").await;
    };

    if let Ok(Some(peer)) = user.to_ref().await {
        if let Ok(Some(photo)) = ctx.client().iter_profile_photos(peer).next().await {
            let path = TempPath::new(".jpg");
            ctx.client().download_media(&Media::Photo(photo), &*path).await?;
            let photo = ctx.client().upload_file(&*path).await?;
            let mut message = markdown::message(&caption).photo(photo);
            if ctx.reply_id.is_some() {
                message = message.reply_to(ctx.reply_id);
                ctx.client().send_message(ctx.peer, message).await?;
            } else {
                ctx.send(message).await?;
            }
            return ctx.delete_answer().await;
        }
    }
    ctx.edit(&caption).await
}

/// `None` for a deleted account.
fn caption(user: &User) -> Option<String> {
    let clean = |name: &str| escape(&name.replace('\u{2060}', ""));
    let optional = |name: Option<String>| name.unwrap_or_else(|| "Not set.".into());
    let yes_no = |yes| if yes { "Yes" } else { "No" };
    let id = user.id().bare_id()?;
    let first = clean(user.first_name().filter(|name| !name.is_empty())?);
    Some(format!(
        "**Profile:** \nUsername: {} \nID: {id} \nFirst name: {first} \nLast name: {} \nVerified: {} \nRestricted: {} \n\
         Type: {} \n[{first}](tg://user?id={id})",
        optional(user.username().map(|name| format!("@{}", escape(name)))),
        optional(user.last_name().map(clean)),
        yes_no(user.verified()),
        yes_no(user.restricted()),
        if user.is_bot() { "Bot" } else { "User" },
    ))
}

pub async fn block(ctx: &Ctx) -> Result<()> {
    set_blocked(ctx, true).await
}

pub async fn unblock(ctx: &Ctx) -> Result<()> {
    set_blocked(ctx, false).await
}

async fn set_blocked(ctx: &Ctx, block: bool) -> Result<()> {
    ctx.edit("Processing . . .").await?;
    let (name, peer) = match (&ctx.reply, ctx.words().as_slice()) {
        (_, [name]) => (name.to_string(), find_user(ctx, name).await),
        (Some(reply), []) => {
            let id = reply.sender_id().and_then(|id| id.bot_api_dialog_id()).unwrap_or_default();
            (id.to_string(), reply.sender_ref().await.ok().flatten())
        }
        _ => return ctx.edit("Oops ~Invalid argument.").await,
    };
    let Some(peer) = peer else {
        return ctx.edit("Oops ~The specified user does not exist.").await;
    };
    let id = peer.into();
    let changed = if block {
        ctx.client().invoke(&tl::functions::contacts::Block { my_stories_from: false, id }).await?
    } else {
        ctx.client().invoke(&tl::functions::contacts::Unblock { my_stories_from: false, id }).await?
    };
    let name = escape_code(&name);
    ctx.edit(&match (block, changed) {
        (true, true) => format!("Success block `{name}`"),
        (true, false) => format!("`{name}` is already in the blacklist."),
        (false, true) => format!("Success unblock `{name}`"),
        (false, false) => format!("`{name}` isn't in a blacklist."),
    })
    .await
}
