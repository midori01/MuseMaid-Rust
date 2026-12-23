use anyhow::{ensure, Result};

use crate::context::Ctx;
use crate::markdown::{escape, escape_code};
use crate::state::{Policy, State, DEFAULT_GROUP};
use crate::telegram::peer_ref;

/// Outcome text; `Notice` disappears after a few seconds.
#[derive(Debug, PartialEq)]
enum Reply {
    Done(String),
    Notice(&'static str),
}

pub async fn run(ctx: &Ctx) -> Result<()> {
    let words = ctx.words();
    if words == ["list"] {
        return list(ctx).await;
    }
    let replied = ctx.reply.as_ref().and_then(|reply| reply.sender_id()).and_then(|id| id.bot_api_dialog_id());
    // Never fall back from a user to the whole chat.
    ensure!(ctx.reply_id.is_none() || replied.is_some(), "cannot tell who sent the replied message");
    let target = replied.unwrap_or(ctx.chat_id);
    let reply = {
        let mut state = ctx.app.state();
        let reply = change(&mut state, target, &words)?;
        state.save()?;
        reply
    };
    match reply {
        Reply::Done(text) => ctx.edit(&text).await,
        Reply::Notice(text) => ctx.edit_delete(text).await,
    }
}

fn change(state: &mut State, target: i64, words: &[&str]) -> Result<Reply> {
    let listed = state.sudo.contains(&target);
    let done = |text: &str| Ok(Reply::Done(text.into()));
    let subject = target.to_string();
    match *words {
        ["on"] if state.sudo_enabled => Ok(Reply::Notice("Sudo Mode is already on.")),
        ["off"] if !state.sudo_enabled => Ok(Reply::Notice("Sudo Mode is not on.")),
        [switch @ ("on" | "off")] => {
            state.sudo_enabled = switch == "on";
            let mut text = format!("__Sudo Mode {switch} successfully.__");
            if state.sudo.is_empty() {
                text += "\n**Please note: You haven't added a Sudo administrator yet.**";
            }
            Ok(Reply::Done(text))
        }
        ["add"] if listed => Ok(Reply::Notice("__Already in the Sudo Administrators list.__")),
        ["add"] => {
            state.sudo.push(target);
            state.join(target, DEFAULT_GROUP);
            done(if target > 0 {
                "__Successfully added this user to the Sudo Administrators list.__"
            } else {
                "__Successfully added this chat to Sudo admin list.__"
            })
        }
        ["glist", group] => {
            let lines: Vec<String> = state.policies_of(group).map(|p| format!("  • `{}`", permission(p))).collect();
            if lines.is_empty() {
                return Ok(Reply::Notice("This permission group has no permissions."));
            }
            let title = format!("**{} Group have the following permissions:**", escape(group));
            Ok(Reply::Done(format!("{title}\n\n{}", lines.join("\n"))))
        }
        ["remove"] | ["gaddu" | "gdelu" | "uaddp" | "udelp", _] | ["gaddp" | "gdelp" | "grename", _, _] if !listed => {
            Ok(Reply::Notice("__This user does not exist in the Sudo Administrators list.__"))
        }
        ["remove"] => {
            state.sudo.retain(|id| *id != target);
            state.roles.retain(|(id, _)| *id != subject);
            state.policies.retain(|policy| policy.subject != subject);
            done(if target > 0 {
                "__Successful removal of this user from the Sudo administrator list.__"
            } else {
                "__Successfully removed this chat from Sudo admin list__"
            })
        }
        ["gaddu", group] => {
            state.join(target, group);
            done("Add this user to this permission group successfully.")
        }
        ["gdelu", group] => {
            state.leave(target, group);
            done("Successfully removed this user from this permission group.")
        }
        ["uaddp", permission] => {
            state.grant(&subject, permission)?;
            done("This permission was added to this user.")
        }
        ["udelp", permission] => {
            state.revoke(&subject, permission)?;
            done("Successfully removed this permission from this user.")
        }
        ["gaddp", group, permission] => {
            state.grant(group, permission)?;
            done("Successfully added this permission to this permission group.")
        }
        ["gdelp", group, permission] => {
            state.revoke(group, permission)?;
            done("Successfully removed this permission from this permission group.")
        }
        ["grename", old, new] => {
            state.rename_group(old, new);
            done("Successfully renamed this permission group.")
        }
        _ => Ok(Reply::Notice("Invalid argument.")),
    }
}

fn permission(policy: &Policy) -> String {
    escape_code(&policy.permission())
}

async fn list(ctx: &Ctx) -> Result<()> {
    let ids = ctx.app.state().sudo.clone();
    if ids.is_empty() {
        return ctx.edit_delete("__You haven't added any users to the Sudo admin list yet.__").await;
    }
    let mut text = String::from("**Sudo Administrator List:**\n\n");
    for id in ids {
        let peer = match peer_ref(&ctx.app.session, id).await {
            Some(peer) => ctx.client().resolve_peer(peer).await.ok(),
            None => None,
        };
        let name = peer.and_then(|peer| peer.name().map(escape));
        let name = match name {
            Some(name) if id > 0 => format!("[{name}](tg://user?id={id})"),
            Some(name) => format!("{name} (`{id}`)"),
            None => format!("`{id}`"),
        };
        let state = ctx.app.state();
        let subject = id.to_string();
        text += &format!("• {name} - {}\n", escape(&state.groups(&subject).join(" ")));
        for policy in state.policies_of(&subject) {
            text += &format!("    • `{}`\n", permission(policy));
        }
    }
    ctx.edit(&text).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn administration() {
        let mut state = State::default();
        let mut run = |line: &str| change(&mut state, 5, &line.split(' ').collect::<Vec<_>>()).unwrap();
        let missing = Reply::Notice("__This user does not exist in the Sudo Administrators list.__");
        assert_eq!(run("off"), Reply::Notice("Sudo Mode is not on."));
        assert_eq!(run("uaddp plugins.dc"), missing);
        assert_eq!(run("remove"), missing);
        for line in ["on", "add", "uaddp plugins.dc", "gaddp ops system", "gaddp ops -system.sh", "gaddu ops"] {
            assert!(matches!(run(line), Reply::Done(_)), "{line}");
        }
        assert_eq!(run("gaddu"), Reply::Notice("Invalid argument."));
        let Reply::Done(text) = run("glist ops") else { panic!() };
        assert!(text.ends_with("  • `system`\n  • `-system.sh`"), "{text}");
        assert!(state.authorizes(5, 0, "plugins.dc") && state.authorizes(5, 0, "system.del"));
        assert!(!state.authorizes(5, 0, "system.sh"));

        change(&mut state, 5, &["remove"]).unwrap();
        change(&mut state, 5, &["add"]).unwrap();
        assert!(!state.authorizes(5, 0, "plugins.dc") && !state.authorizes(5, 0, "system.del"));
    }
}
