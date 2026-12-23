use anyhow::{bail, ensure, Context, Result};
use grammers_client::message::InputMessage;

use super::status::hostname;
use crate::context::Ctx;
use crate::markdown::{escape, escape_code};
use crate::util::{env_nonempty, home_path, run, shell, TempPath};

const MAX_OUTPUT: usize = 3000;

pub async fn sh(ctx: &Ctx) -> Result<()> {
    if ctx.args.is_empty() {
        return ctx.edit("Invalid argument.").await;
    }
    let output = clean_output(&shell(&ctx.args).await?);
    let user = env_nonempty("USER").unwrap_or_else(|| "musemaid".into());
    ctx.edit_without_preview(&format_result(&user, &hostname(), &ctx.args, &output)).await
}

fn format_result(user: &str, host: &str, command: &str, output: &str) -> String {
    let shown: String = output.chars().take(MAX_OUTPUT).collect();
    let note = if shown.len() < output.len() { "\n(output too long, truncated)" } else { "" };
    let prompt = format!("`{}`@{} ~\n> `#` {}", escape_code(user), escape(host), escape(command));
    format!("{prompt}\n\n```\n{}\n```{note}", escape_code(&shown))
}

/// Strip ANSI escapes and curl's progress meter.
fn clean_output(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                Some('[') => {
                    chars.find(|c| ('@'..='~').contains(c));
                }
                Some(']') => {
                    chars.find(|c| *c == '\u{7}');
                }
                _ => {}
            },
            '\r' => {}
            c => out.push(c),
        }
    }
    let is_progress = |line: &&str| {
        let line = line.trim();
        line.starts_with("% Total") || line.starts_with("Dload") || line.contains("--:--:--")
    };
    out.lines().filter(|line| !is_progress(line)).collect::<Vec<_>>().join("\n").trim().into()
}

pub async fn restart(ctx: &Ctx) -> Result<()> {
    ctx.restart("MuseMaid-Rust restarts.").await;
    Ok(())
}

pub async fn send_log(ctx: &Ctx) -> Result<()> {
    let args = ["-u", "musemaid.service", "-n", "1000", "--no-pager"];
    let log = run(30, "journalctl", &args).await?;
    let file = ctx.app.upload("musemaid.log.txt", &log).await?;
    ctx.send(InputMessage::new().document(file)).await?;
    ctx.delete_answer().await
}

/// Back up the state, but never the session, config or bot token.
pub async fn backup(ctx: &Ctx) -> Result<()> {
    let log_chat = ctx.app.log_chat.context("no log chat is configured to send the backup to")?;
    let data = home_path("musemaid-deploy/data");
    let files = ["musemaid-state.txt", "sum/bot_username"];
    let mut args = vec!["-czf", "-", "-C", data.to_str().context("bad home path")?];
    args.extend(files.into_iter().filter(|file| data.join(file).is_file()));
    ensure!(args.len() > 4, "nothing to back up in {}", data.display());
    let archive = run(30, "tar", &args).await?;
    let file = ctx.app.upload("musemaid_backup.tar.gz", &archive).await?;
    let message = InputMessage::new().text("MuseMaid-Rust backup").document(file);
    ctx.client().send_message(log_chat, message).await?;
    ctx.edit("Backup complete! It has been sent to the log channel.").await
}

pub async fn service(ctx: &Ctx) -> Result<()> {
    let name = ctx.words().first().copied().unwrap_or("musemaid");
    let valid = |c: char| c.is_ascii_alphanumeric() || "_.@-".contains(c);
    if name.starts_with('-') || !name.chars().all(valid) {
        bail!("invalid service name");
    }
    // `status` fails for stopped services but still describes them.
    let output = shell(&format!("systemctl --no-pager status {name}")).await?;
    ctx.edit(&service_details(name, &output)).await
}

fn service_details(name: &str, output: &str) -> String {
    let name = escape(name);
    if output.contains("could not be found") {
        return format!("Service '{name}' could not be found.");
    }
    let wanted = ["Active:", "Main PID:", "Tasks:", "Memory:", "CPU:"];
    let lines: Vec<&str> =
        output.lines().map(str::trim).filter(|line| wanted.iter().any(|field| line.starts_with(field))).collect();
    let details = if lines.is_empty() { output.trim().into() } else { lines.join("\n") };
    format!("**{name} Service Details**\n```\n{}\n```", escape_code(&details))
}

/// Directory of the running binaries.
pub fn install_dir() -> Result<std::path::PathBuf> {
    Ok(std::env::current_exe()?.parent().context("no directory")?.into())
}

/// A temporary directory of our own.
pub fn temp_dir() -> Result<TempPath> {
    let dir = TempPath::new("");
    std::fs::create_dir(&*dir)?;
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_is_cleaned() {
        let text = "\u{1b}[31mred\u{1b}[0m\r\n  % Total    % Received\n 100 1 --:--:-- 0\nend\u{1b}]0;t\u{7}\n";
        assert_eq!(clean_output(text), "red\nend");
    }

    #[test]
    fn result_is_escaped_and_truncated() {
        let text = format_result("u", "h", "echo **a**", &"`".repeat(MAX_OUTPUT + 1));
        let (plain, entities) = crate::markdown::parse(&text);
        assert!(plain.starts_with("u@h ~\n# echo **a**\n") || plain.contains("echo **a**"), "{plain}");
        assert_eq!(plain.matches('`').count(), MAX_OUTPUT);
        assert!(plain.ends_with("(output too long, truncated)") && !entities.is_empty());
    }

    #[test]
    fn services() {
        let output = "● x.service - X\n     Active: active (running) since Mon; 2h ago\n   Main PID: 5 (x)\nJan 01 log\n";
        assert_eq!(
            service_details("x", output),
            "**x Service Details**\n```\nActive: active (running) since Mon; 2h ago\nMain PID: 5 (x)\n```"
        );
        assert!(service_details("y", "Unit y.service could not be found.").ends_with("could not be found."));
    }
}
