use anyhow::Result;

use super::{Command, COMMANDS};
use crate::context::Ctx;
use crate::markdown::{escape, escape_code};

pub async fn help(ctx: &Ctx) -> Result<()> {
    let visible: Vec<&Command> = {
        let state = ctx.app.state();
        let may_see = |c: &&Command| ctx.is_self || state.authorizes(ctx.sender_id, ctx.chat_id, &c.permission());
        COMMANDS.iter().filter(may_see).collect()
    };
    if ctx.args.is_empty() {
        return ctx.edit_without_preview(&list(&visible, &ctx.app.prefix)).await;
    }
    let text = match visible.iter().find(|command| command.name == ctx.args) {
        Some(command) => format!(
            "**Usage:** `{}{} {}`\n**Required Permission:** `{}`\n{}",
            escape_code(&ctx.app.prefix),
            command.name,
            command.parameters,
            command.permission(),
            escape(command.description)
        ),
        None if super::find(&ctx.args).is_some() => {
            "Sorry, you don't have permission to view help information for this command.".into()
        }
        None => "Invalid argument.".into(),
    };
    ctx.edit(&text).await
}

fn list(commands: &[&Command], prefix: &str) -> String {
    let mut text = format!("📖 **MuseMaid-Rust Commands ({})**\n", commands.len());
    let groups = [("🧩 Plugins", "plugins"), ("📦 Modules", "modules"), ("🛠 System", "system")];
    for (title, root) in groups {
        let members: Vec<_> = commands.iter().filter(|command| command.root.starts_with(root)).collect();
        if members.is_empty() {
            continue;
        }
        text += &format!("\n**{title}**\n");
        for command in members {
            let mut summary: String = command.description.chars().take(72).collect();
            if summary.len() < command.description.len() {
                summary.push('…');
            }
            text += &format!("`{}{}` — {}\n", escape_code(prefix), command.name, escape(&summary));
        }
    }
    text + &format!("\n**Issue \"{}help <command>\" to view help for a specific command.**", escape(prefix))
}

pub async fn alias(ctx: &Ctx) -> Result<()> {
    let text = {
        let mut state = ctx.app.state();
        match ctx.words()[..] {
            ["list"] if state.aliases.is_empty() => "You have not redirected any original commands.".into(),
            ["list"] => {
                let lines = state.aliases.iter().map(|(command, name)| {
                    format!("`{}` > `{}`", escape_code(command), escape_code(name))
                });
                format!("The following is a list of redirect commands:\n\n{}", lines.collect::<Vec<_>>().join("\n"))
            }
            ["del", command] if !state.aliases.iter().any(|(aliased, _)| aliased == command) => {
                "Something went wrong, woooo~ The original command is not redirected.".into()
            }
            ["del", command] => {
                state.aliases.retain(|(aliased, _)| aliased != command);
                state.save()?;
                "Redirection removed.".into()
            }
            ["set", command, _] if super::find(command).is_none() => {
                format!("There is no command `{}`.", escape_code(command))
            }
            ["set", command, name] => {
                // Typed names are lowered before the lookup.
                let name = name.to_ascii_lowercase();
                if super::find(&name).is_some() || state.alias(&name).is_some_and(|aliased| aliased != command) {
                    "Something went wrong, woooo~ The new name is already taken.".into()
                } else {
                    state.aliases.retain(|(aliased, _)| aliased != command);
                    state.aliases.push((command.into(), name));
                    state.save()?;
                    "Redirection saved.".into()
                }
            }
            _ => String::from("Invalid argument."),
        }
    };
    ctx.edit(&text).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_groups_every_command() {
        let text = list(&COMMANDS.iter().collect::<Vec<_>>(), "-");
        for command in COMMANDS {
            assert!(text.contains(&format!("`-{}` — ", command.name)), "{}", command.name);
        }
        assert!(crate::markdown::parse(&text).0.encode_utf16().count() < 4096);
    }

    #[test]
    fn command_table_is_sorted() {
        assert!(COMMANDS.windows(2).all(|pair| pair[0].name < pair[1].name));
    }
}
