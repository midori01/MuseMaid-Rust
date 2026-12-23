use anyhow::Result;
use grammers_client::peer::{Peer, User};

use crate::context::Ctx;

const FORCE_THRESHOLD: usize = 10_000;
const UNKNOWN: &str = "Cannot query! Have you set a profile photo? Can I see your profile photo?";

/// Accounts live in the DC that stores their profile photo.
fn user_dc(user: &User) -> Option<i32> {
    user.photo().map(|photo| photo.dc_id)
}

fn peer_dc(peer: &Peer) -> Option<i32> {
    match peer {
        Peer::User(user) => user_dc(user),
        Peer::Group(group) => group.photo().map(|photo| photo.dc_id),
        Peer::Channel(channel) => channel.photo().map(|photo| photo.dc_id),
        Peer::Community(community) => community.photo().map(|photo| photo.dc_id),
    }
}

pub async fn run(ctx: &Ctx) -> Result<()> {
    ctx.edit("Please wait...").await?;
    if let Some(reply) = &ctx.reply {
        return ctx.edit(&location("Your", reply.sender().and_then(peer_dc))).await;
    }
    if ctx.chat_id > 0 {
        return ctx.edit(&location("Their", peer_dc(&ctx.client().resolve_peer(ctx.peer).await?))).await;
    }
    let mut members = ctx.client().iter_participants(ctx.peer);
    let total = members.total().await?;
    if total >= FORCE_THRESHOLD && ctx.args != "force" {
        return ctx
            .edit(&format!(
                "S-so many people... I-I-I'll break...\n\n\
                 If you really insist on running it, you can use the command {}dc force",
                ctx.app.prefix
            ))
            .await;
    }
    let mut counts = Counts::default();
    for _ in 1..FORCE_THRESHOLD {
        match members.next().await? {
            Some(member) => counts.add(&member.user),
            None => break,
        }
    }
    ctx.edit(&counts.report(total >= FORCE_THRESHOLD)).await
}

fn location(whose: &str, dc: Option<i32>) -> String {
    dc.map_or_else(|| UNKNOWN.into(), |dc| format!("{whose} location: DC{dc}"))
}

#[derive(Default)]
struct Counts {
    dcs: [u32; 5],
    unknown: u32,
    bots: u32,
    deleted: u32,
}

impl Counts {
    fn add(&mut self, user: &User) {
        let slot = if user.is_bot() {
            &mut self.bots
        } else if user.deleted() {
            &mut self.deleted
        } else {
            let dc = user_dc(user).and_then(|dc| usize::try_from(dc - 1).ok());
            match dc.and_then(|dc| self.dcs.get_mut(dc)) {
                Some(slot) => slot,
                None => &mut self.unknown,
            }
        };
        *slot += 1;
    }

    fn report(&self, truncated: bool) -> String {
        let users = (self.dcs.iter().sum::<u32>() + self.unknown).max(1);
        let mut text = String::from("DC:\n");
        for (i, count) in self.dcs.iter().enumerate() {
            let share = f64::from(*count) / f64::from(users) * 100.0;
            text += &format!("> DC{} users: **{count}** share: **{share:.2}%**\n", i + 1);
        }
        text += &format!("> Users whose DC could not be determined: **{}**\n", self.unknown);
        text += &format!(
            "> Automatically filtered out **{}** bots and **{}** deleted accounts",
            self.bots, self.deleted
        );
        if truncated {
            text += "\n\n**Note: due to Telegram limits we can only iterate over the first 10k members, \
                     so this data is incomplete**";
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report() {
        let text = Counts { dcs: [1, 0, 0, 0, 1], unknown: 1, bots: 2, deleted: 3 }.report(false);
        assert!(text.starts_with("DC:\n> DC1 users: **1** share: **33.33%**\n"), "{text}");
        assert!(text.ends_with("**1**\n> Automatically filtered out **2** bots and **3** deleted accounts"), "{text}");
        assert!(Counts::default().report(true).contains("share: **0.00%**"));
    }
}
