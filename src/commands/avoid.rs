use anyhow::Result;

use crate::context::Ctx;

pub async fn ghost(ctx: &Ctx) -> Result<()> {
    toggle(ctx, "ghosted").await
}

pub async fn deny(ctx: &Ctx) -> Result<()> {
    toggle(ctx, "denied").await
}

async fn toggle(ctx: &Ctx, kind: &str) -> Result<()> {
    let key = format!("{kind}.chat_id.{}", ctx.chat_id);
    let set = ctx.app.state().avoid.contains(&key);
    let enable = match ctx.args.as_str() {
        "true" | "false" if ctx.chat_id == ctx.app.self_id => {
            return ctx.edit("Unable to set flag on self.").await;
        }
        "true" => true,
        "false" if set => false,
        "false" | "status" => {
            return ctx.edit(&format!("Current chat is {}{kind}.", if set { "" } else { "not " })).await;
        }
        _ => return ctx.edit("Oops ~ Invalid argument.").await,
    };
    {
        let mut state = ctx.app.state();
        if enable {
            state.avoid.insert(key);
        } else {
            state.avoid.remove(&key);
        }
        state.save()?;
    }
    ctx.delete_answer().await?;
    let change = if enable { "added to" } else { "removed from" };
    ctx.app.log(&format!("ChatID {} {change} {kind} chats.", ctx.chat_id)).await
}
