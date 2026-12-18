//! `-sh` / `-restart` / `-eval` / `-send_log`: port of
//! `musemaid/modules/system.py` + `musemaid/common/system.py`
//! (`run_eval`, `paste_pb`, `process_exit`) and the `execute`
//! helper from `musemaid/utils/_eval.py`.
//!
//! Ported: shell command wrapping (`$SHELL -l -c '<quoted>'` with
//! `shlex.quote`), synchronous shell execution via
//! `std::process`, output disposition (inline code block vs paste
//! service vs attached log file at the 3072-char boundary),
//! prompt/result formatting, restart exit-message bookkeeping,
//! eval dev-mode gate + result formatting, paste payload
//! construction, send_log planning.
//!
//! Gaps / infeasible:
//! - `-eval` executes Python in-process. There is no Python
//!   interpreter in the Rust binary; options are an embedded
//!   scripting language (rhai/mlua — different language, not
//!   parity), shelling out to `python3 -c` (no access to the bot
//!   object, which is the point of eval), or dropping it. The
//!   formatting/gating logic is ported so any of those can reuse it.
//! - Async execution with timeout/cancellation needs tokio in the
//!   wiring phase; [`run_shell`] blocks.
//! - GBK fallback decoding of command output (Python tries UTF-8,
//!   then GBK) is not ported; lossy UTF-8 is used.
//! - Uploading `output.log` / the log file needs Telegram media
//!   capability; paste upload needs HTTP.

use super::{arg_error, not_wired};
use musemaid_core::markdown::{
    escape as md_escape, escape_code as md_escape_code,
    escape_url as md_escape_url,
};
use musemaid_core::plugin::{CommandContext, PluginOutcome};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Output longer than this (in chars, Python `len(str)`) is pasted
/// or attached instead of edited inline.
pub const INLINE_LIMIT: usize = 3072;
pub const LOG_FILE: &str = "data/musemaid.log.txt";
pub const DEV_FLAG_FILE: &str = "data/dev";

// ---------------------------------------------------------------------
// Shell execution (utils/_eval.py execute)
// ---------------------------------------------------------------------

/// `shlex.quote`: single-quote, escaping embedded single quotes as
/// `'"'"'`. Empty string becomes `''`.
pub fn shlex_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || "@%_+=:,./-".contains(c))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

/// The command line Python hands to `create_subprocess_shell`:
/// the user's login shell if known, else the raw command.
pub fn shell_command_line(command: &str, user_shell: Option<&str>) -> String {
    match user_shell {
        Some(shell) if !shell.is_empty() => {
            format!("{shell} -l -c {}", shlex_quote(command))
        }
        _ => command.to_string(),
    }
}

/// Run `command` through `sh -c`, returning
/// `stdout.strip() + stderr.strip()` (Python `execute(pass_error=True)`
/// concatenation, no separator). Blocking; see module docs.
pub fn run_shell(command: &str) -> std::io::Result<String> {
    let output = Command::new("sh")
        .arg("-c")
        .arg(command)
        .stdin(Stdio::null())
        .output()?;
    Ok(combine_output(
        &String::from_utf8_lossy(&output.stdout),
        &String::from_utf8_lossy(&output.stderr),
        true,
    ))
}

pub fn combine_output(stdout: &str, stderr: &str, pass_error: bool) -> String {
    if pass_error {
        format!("{}{}", stdout.trim(), stderr.trim())
    } else {
        stdout.trim().to_string()
    }
}

// ---------------------------------------------------------------------
// -sh formatting / disposition
// ---------------------------------------------------------------------

/// First edit: `` `user`@host ~\n> `$` command ``.
pub fn sh_prompt(user: &str, hostname: &str, command: &str) -> String {
    format!(
        "`{}`@{} ~\n> `$` {}",
        md_escape_code(user),
        md_escape(hostname),
        md_escape(command)
    )
}

/// Final edit header: same but with `#`.
pub fn sh_result_header(user: &str, hostname: &str, command: &str) -> String {
    format!(
        "`{}`@{} ~\n> `#` {}",
        md_escape_code(user),
        md_escape(hostname),
        md_escape(command)
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputDisposition {
    /// Empty result: Python returns without editing again.
    NoEdit,
    /// Edit with a fenced code block.
    InlineCode,
    /// Too long + paste enabled: upload, edit with the URL.
    Paste,
    /// Too long without paste (or paste failed): attach output.log.
    AttachLog,
}

pub fn sh_disposition(result: &str, use_pb: bool) -> OutputDisposition {
    if result.is_empty() {
        OutputDisposition::NoEdit
    } else if result.chars().count() > INLINE_LIMIT {
        if use_pb {
            OutputDisposition::Paste
        } else {
            OutputDisposition::AttachLog
        }
    } else {
        OutputDisposition::InlineCode
    }
}

/// Strip ANSI escape sequences and curl progress-meter noise
/// (stderr lines like `% Total ...` / `100  107  100 ...`).
pub fn strip_ansi_and_progress(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            match chars.next() {
                Some('[') => {
                    for n in chars.by_ref() {
                        if ('@'..='~').contains(&n) { break; }
                    }
                }
                Some(']') => {
                    for n in chars.by_ref() {
                        if n == '\u{7}' { break; }
                    }
                }
                _ => {}
            }
        } else if c != '\r' {
            out.push(c);
        }
    }
    out.lines()
        .filter(|line| {
            let t = line.trim();
            !(t.starts_with("% Total")
                || t.starts_with("Dload")
                || (t.contains("--:--:--") && t.chars().filter(|c| c.is_ascii_digit()).count() >= 2))
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

/// Final `-sh` edit text for the inline and paste cases.
/// `paste_url` is the fars.ee `location` header value.
pub fn format_sh_result(
    user: &str,
    hostname: &str,
    command: &str,
    result: &str,
    paste_url: Option<&str>,
) -> Option<String> {
    let header = sh_result_header(user, hostname, command);
    match paste_url {
        Some(url) => Some(format!("{header}\n\n[Result too long, view here]({}/bash)", md_escape_url(url))),
        None => Some(format!("{header}\n\n```\n{}\n```", md_escape_code(&strip_ansi_and_progress(result)))),
    }
}

// ---------------------------------------------------------------------
// paste_pb (common/system.py)
// ---------------------------------------------------------------------

pub const PASTE_URL: &str = "https://fars.ee";

/// Form fields for the paste POST: `c`, plus `p=1` if private,
/// plus `sunset` seconds if non-zero. Defaults: private, 3600.
pub fn paste_form(content: &str, private: bool, sunset: u64) -> Vec<(&'static str, String)> {
    let mut form = vec![("c", content.to_string())];
    if private {
        form.push(("p", "1".to_string()));
    }
    if sunset != 0 {
        form.push(("sunset", sunset.to_string()));
    }
    form
}

/// Python returns the `location` header, or `None` on HTTP error.
pub fn paste_result(is_error: bool, location: Option<&str>) -> Option<String> {
    if is_error {
        None
    } else {
        location.map(str::to_string)
    }
}

// ---------------------------------------------------------------------
// -restart / process_exit
// ---------------------------------------------------------------------

/// Python: `if not message.text[0].isalpha()` — with a `-`/`,`
/// prefix this is always true; it guards against the command being
/// triggered by a plain word. Takes the first char of the raw text.
pub fn restart_allowed(first_char: char) -> bool {
    !first_char.is_alphabetic()
}

/// sqlite `exit_msg` record written on shutdown, read on startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitMessage {
    pub chat_id: i64,
    pub message_id: i64,
}

impl ExitMessage {
    /// Python checks `data and cid and mid` (both non-zero).
    pub fn is_actionable(&self) -> bool {
        self.chat_id != 0 && self.message_id != 0
    }
}

/// Startup hook edit: original text (only if from self) plus the
/// restart-complete line.
pub fn restart_complete_text(en: bool, original: Option<&str>) -> String {
    if en {
        format!(
            "{}\n\n> MuseMaid-Rust has been restarted.",
            original.unwrap_or("")
        )
    } else {
        format!(
            "{}\n\n> MuseMaid-Rust 重启完成。",
            original.unwrap_or("")
        )
    }
}

// ---------------------------------------------------------------------
// -eval
// ---------------------------------------------------------------------

/// Dev gate: `data/dev` file must exist.
pub fn eval_allowed(dev_flag_exists: bool) -> bool {
    dev_flag_exists
}

pub fn eval_dev_flag_exists(base: &Path) -> bool {
    base.join(DEV_FLAG_FILE).exists()
}

/// `html.escape` (quote=True default escapes quotes too).
pub fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            c => out.push(c),
        }
    }
    out
}

/// The `code_result` template. `result_html` is the already-wrapped
/// result (`<code>...</code>`, paste URL, or `...` placeholder);
/// `elapsed_secs` is rounded to 5 decimals like Python
/// `round(stop - start, 5)` then formatted by the lang string
/// `耗时 {} 秒`.
pub fn format_eval_result(
    en: bool,
    code: &str,
    result_html: Option<&str>,
    elapsed_secs: f64,
) -> String {
    let elapsed = (elapsed_secs * 100_000.0).round() / 100_000.0;
    if en {
        format!(
            "<b>💻 Code:</b>\n<pre language=\"python\">{}</pre>\n\n<b>✨ Result:</b>\n{}\n\n<b>Completed in {}s.</b>",
            html_escape(code),
            result_html.unwrap_or("..."),
            format_elapsed(elapsed),
        )
    } else {
        format!(
            "<b>💻 代码：</b>\n<pre language=\"python\">{}</pre>\n\n<b>✨ 运行结果：</b>\n{}\n\n<b>耗时 {} 秒</b>",
            html_escape(code),
            result_html.unwrap_or("..."),
            format_elapsed(elapsed),
        )
    }
}

fn format_elapsed(v: f64) -> String {
    // Python str(round(x, 5)): 0.1 -> "0.1", 1.0 -> "1.0".
    if v == v.trunc() {
        format!("{v:.1}")
    } else {
        let s = format!("{v:.5}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

/// Eval output disposition: same 3072 boundary; unlike `-sh` the
/// message is always edited, and the log is attached *in addition*
/// when the result could not be shown inline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvalDisposition {
    InlineCode,
    Paste,
    /// Edit with `...` placeholder + attach output.log.
    PlaceholderAndAttach,
}

pub fn eval_disposition(output: &str, use_pb: bool, paste_ok: bool) -> EvalDisposition {
    if output.chars().count() <= INLINE_LIMIT {
        EvalDisposition::InlineCode
    } else if use_pb && paste_ok {
        EvalDisposition::Paste
    } else {
        EvalDisposition::PlaceholderAndAttach
    }
}

/// `run_eval` result selection: exception traceback wins, then
/// stderr, then stdout, else `"Success"`.
pub fn eval_output(stdout: &str, stderr: &str, traceback: Option<&str>) -> String {
    if let Some(tb) = traceback {
        tb.to_string()
    } else if !stderr.is_empty() {
        stderr.to_string()
    } else if !stdout.is_empty() {
        stdout.to_string()
    } else {
        "Success".to_string()
    }
}

// ---------------------------------------------------------------------
// -send_log
// ---------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendLogPlan {
    pub file: PathBuf,
    pub thumb: PathBuf,
    pub caption: &'static str,
}

/// `None` = log file missing, edit `send_log_not_found`.
pub fn send_log_plan(en: bool, log_exists: bool) -> Option<SendLogPlan> {
    if !log_exists {
        return None;
    }
    Some(SendLogPlan {
        file: PathBuf::from(LOG_FILE),
        thumb: PathBuf::from("musemaid/assets/logo.jpg"),
        caption: if en {
            "Log file of MuseMaid-Rust."
        } else {
            "MuseMaid-Rust 日志文件"
        },
    })
}

// ---------------------------------------------------------------------
// Handlers (validation only; see module docs)
// ---------------------------------------------------------------------

pub fn handle_sh(ctx: &CommandContext, en: bool) -> PluginOutcome {
    if ctx.command.raw_args.is_empty() {
        return PluginOutcome::Edit(arg_error(en).into());
    }
    not_wired("sh")
}

pub fn handle_restart(ctx: &CommandContext, _en: bool) -> PluginOutcome {
    let first = ctx.command.prefix.chars().next().unwrap_or('-');
    if !restart_allowed(first) {
        return PluginOutcome::None;
    }
    not_wired("restart")
}

pub fn handle_eval(ctx: &CommandContext, en: bool) -> PluginOutcome {
    // Python raises AssertionError -> eval_need_dev when the dev
    // flag is missing OR no code was given.
    if !eval_dev_flag_exists(Path::new(".")) || ctx.command.raw_args.is_empty() {
        return PluginOutcome::Edit(
            if en {
                "**Please note: This command can directly operate your account** This command is only for developers. If you know what you are doing, please manually configure the `dev` item in the Redis database to any value or create the `dev` file in the `data` folder."
            } else {
                "**请注意：此命令可以直接操作您的账户** 此命令仅适用于开发者，如果您知道您在做什么的话，请手动在 Redis 数据库配置 dev 项为任意值或者在 data 文件夹下创建 dev 文件。"
            }
            .into(),
        );
    }
    not_wired("eval")
}

pub fn handle_send_log(_ctx: &CommandContext, en: bool) -> PluginOutcome {
    if send_log_plan(en, Path::new(LOG_FILE).exists()).is_none() {
        return PluginOutcome::Edit(
            if en {
                "The log file does not exist."
            } else {
                "日志文件不存在。"
            }
            .into(),
        );
    }
    not_wired("send_log")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_ansi_and_curl_progress() {
        let raw = "\u{1b}[39mhello\u{1b}[0m\n% Total    % Received\n  0     0 --:--:-- --:--:-- --:--:--     0\nworld";
        assert_eq!(strip_ansi_and_progress(raw), "hello\nworld");
        let f = format_sh_result("root", "htch", "ls", "\u{1b}[31mred", None).unwrap();
        assert!(f.contains("```\nred\n```"), "{f}");
    }

    #[test]
    fn shlex_quote_matches_python() {
        assert_eq!(shlex_quote(""), "''");
        assert_eq!(shlex_quote("ls -la"), "'ls -la'");
        assert_eq!(shlex_quote("echo"), "echo");
        assert_eq!(shlex_quote("/usr/bin/python3"), "/usr/bin/python3");
        assert_eq!(shlex_quote("it's"), "'it'\"'\"'s'");
        assert_eq!(
            shell_command_line("ls -la", Some("/bin/zsh")),
            "/bin/zsh -l -c 'ls -la'"
        );
        assert_eq!(shell_command_line("ls", None), "ls");
    }

    #[test]
    fn run_shell_combines_stdout_stderr() {
        // Real execution, local only: echo is harmless.
        let out = run_shell("echo hello; echo oops >&2").unwrap();
        assert_eq!(out, "hellooops"); // no separator, Python quirk
        assert_eq!(combine_output(" a \n", " b \n", false), "a");
    }

    #[test]
    fn sh_disposition_boundary() {
        assert_eq!(sh_disposition("", true), OutputDisposition::NoEdit);
        assert_eq!(sh_disposition("ok", false), OutputDisposition::InlineCode);
        let long = "x".repeat(INLINE_LIMIT + 1);
        assert_eq!(sh_disposition(&long, true), OutputDisposition::Paste);
        assert_eq!(sh_disposition(&long, false), OutputDisposition::AttachLog);
        let exact = "x".repeat(INLINE_LIMIT);
        assert_eq!(sh_disposition(&exact, false), OutputDisposition::InlineCode);
        // Char count, not bytes: 3072 CJK chars are inline.
        let cjk = "字".repeat(INLINE_LIMIT);
        assert_eq!(sh_disposition(&cjk, false), OutputDisposition::InlineCode);
    }

    #[test]
    fn sh_formatting() {
        assert_eq!(sh_prompt("midori", "kix1", "ls"), "`midori`@kix1 ~\n> `$` ls");
        assert_eq!(
            format_sh_result("u", "h", "ls", "file", None).unwrap(),
            "`u`@h ~\n> `#` ls\n\n```\nfile\n```"
        );
        // Command echo and output cannot break out of the
        // header / fenced block.
        assert_eq!(
            sh_prompt("u`x", "h", "echo **hi** --help"),
            "`u\\`x`@h ~\n> `$` echo \\*\\*hi\\*\\* -\\-help"
        );
        assert_eq!(
            format_sh_result("u", "h", "ls", "a```b", None).unwrap(),
            "`u`@h ~\n> `#` ls\n\n```\na\\`\\`\\`b\n```"
        );
        assert_eq!(
            format_sh_result("u", "h", "ls", "long", Some("https://fars.ee/abc")).unwrap(),
            "`u`@h ~\n> `#` ls\n\n[Result too long, view here](https://fars.ee/abc/bash)"
        );
    }

    #[test]
    fn paste_payload() {
        assert_eq!(
            paste_form("body", true, 3600),
            vec![
                ("c", "body".to_string()),
                ("p", "1".to_string()),
                ("sunset", "3600".to_string())
            ]
        );
        assert_eq!(paste_form("body", false, 0), vec![("c", "body".to_string())]);
        assert_eq!(paste_result(false, Some("https://fars.ee/x")).unwrap(), "https://fars.ee/x");
        assert_eq!(paste_result(true, Some("https://fars.ee/x")), None);
    }

    #[test]
    fn restart_logic() {
        assert!(restart_allowed('-'));
        assert!(restart_allowed(','));
        assert!(!restart_allowed('r'));
        assert!(ExitMessage { chat_id: 1, message_id: 2 }.is_actionable());
        assert!(!ExitMessage { chat_id: 0, message_id: 2 }.is_actionable());
        assert_eq!(
            restart_complete_text(false, Some("-restart")),
            "-restart\n\n> MuseMaid-Rust 重启完成。"
        );
        assert!(restart_complete_text(false, None).starts_with("\n\n>"));
        assert_eq!(
            restart_complete_text(true, Some("-restart")),
            "-restart\n\n> MuseMaid-Rust has been restarted."
        );
    }

    #[test]
    fn eval_formatting_and_gate() {
        assert!(eval_allowed(true));
        assert!(!eval_allowed(false));
        assert_eq!(html_escape("<a href=\"x\">&'</a>"), "&lt;a href=&quot;x&quot;&gt;&amp;&#x27;&lt;/a&gt;");
        let text = format_eval_result(false, "1+1", Some("<code>2</code>"), 0.123456);
        assert!(text.contains("<pre language=\"python\">1+1</pre>"));
        assert!(text.contains("<code>2</code>"));
        assert!(text.contains("耗时 0.12346 秒"));
        assert!(format_eval_result(false, "x", None, 1.0).contains("\n...\n"));
        let en_text = format_eval_result(true, "1+1", Some("<code>2</code>"), 0.5);
        assert!(en_text.contains("<b>💻 Code:</b>"), "{en_text}");
        assert!(en_text.contains("<b>✨ Result:</b>"), "{en_text}");
        assert!(en_text.contains("<b>Completed in 0.5s.</b>"), "{en_text}");
        assert_eq!(eval_output("out", "err", Some("tb")), "tb");
        assert_eq!(eval_output("out", "err", None), "err");
        assert_eq!(eval_output("out", "", None), "out");
        assert_eq!(eval_output("", "", None), "Success");
        let long = "x".repeat(INLINE_LIMIT + 1);
        assert_eq!(eval_disposition(&long, true, true), EvalDisposition::Paste);
        assert_eq!(
            eval_disposition(&long, true, false),
            EvalDisposition::PlaceholderAndAttach
        );
        assert_eq!(eval_disposition("ok", false, false), EvalDisposition::InlineCode);
    }

    #[test]
    fn send_log_plan_logic() {
        assert_eq!(send_log_plan(false, false), None);
        let plan = send_log_plan(false, true).unwrap();
        assert_eq!(plan.file, PathBuf::from("data/musemaid.log.txt"));
        assert_eq!(plan.caption, "MuseMaid-Rust 日志文件");
        assert_eq!(
            send_log_plan(true, true).unwrap().caption,
            "Log file of MuseMaid-Rust."
        );
    }
}
