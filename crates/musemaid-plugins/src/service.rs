//! `service` plugin: show `systemctl status` details for a unit.
//! Port of plugins/service.py (`is_plugin=False`, description
//! "Show service details.").
//!
//! Python runs, via `musemaid.utils.execute` (login shell,
//! stdout+stderr concatenated and stripped):
//!
//! ```text
//! systemctl --no-pager status {service_name} | grep -E 'Active|PID|Tasks|Memory|CPU' | grep -v 'grep'
//! ```
//!
//! The service name is interpolated into the shell command exactly
//! as in Python — this is an owner-only command in both versions,
//! and changing that would break parity for unit names with shell
//! metacharacters; the executor therefore sits behind the local
//! [`ServiceBackend`] trait and the transport must keep it
//! owner-only. All parsing/formatting below is pure.
//!
//! i18n: service.py's strings are already English, so the zh
//! text is byte-identical to the English text; the `<name>_text(en)`
//! selectors and trailing `en: bool` parameters still follow the
//! plugin-wide convention. The scaffold [`ServicePlugin::handle`]
//! defaults to English.

use musemaid_core::markdown::{escape as md_escape, escape_code as md_escape_code};
use musemaid_core::plugin::{BoxFuture, CommandContext, Plugin, PluginOutcome};
use std::sync::Arc;

pub const DESCRIPTION: &str = "Show service details.";
pub const PARAMETERS: &str = "";

pub fn description_text(en: bool) -> &'static str {
    let _ = en;
    DESCRIPTION
}

pub fn parameters_text(en: bool) -> &'static str {
    let _ = en;
    PARAMETERS
}
pub const IS_PLUGIN: bool = false;
pub const DEFAULT_SERVICE: &str = "musemaid";

/// `args = message.arguments.strip().split()`;
/// `service_name = args[0] if args else "musemaid"`.
/// Extra arguments are ignored, as in Python.
pub fn parse_service_name(raw_args: &str) -> String {
    let name = raw_args.split_whitespace().next().unwrap_or(DEFAULT_SERVICE);
    // Unit-name allowlist: this string reaches a shell pipeline.
    if !name.is_empty()
        && name.len() <= 128
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '@' | '-'))
    {
        name.to_string()
    } else {
        DEFAULT_SERVICE.to_string()
    }
}

/// The exact shell pipeline Python passes to `execute(...)`.
pub fn status_command(service_name: &str) -> String {
    format!(
        "systemctl --no-pager status {service_name} | \
         grep -E 'Active|PID|Tasks|Memory|CPU' | grep -v 'grep'"
    )
}

/// Python `str.capitalize()`: first character titlecased, the rest
/// lowercased ("myService" -> "Myservice", "PAGEMAID" ->
/// "Musemaid"). Approximation: Rust `to_uppercase` for the first
/// char instead of Python titlecase (differs only for digraphs
/// like ǳ) and full Unicode lowercase for the rest.
pub fn capitalize_python(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        None => String::new(),
        Some(first) => first
            .to_uppercase()
            .chain(chars.flat_map(|c| c.to_lowercase()))
            .collect(),
    }
}

/// `f"An error occurred while fetching service details: {str(e)}"`.
pub fn format_execute_error(error: &str, en: bool) -> String {
    let _ = en;
    format!("An error occurred while fetching service details: {}", md_escape(error))
}

/// Render the command output exactly as service.py does, including
/// the not-found / inactive short-circuits (checked in that order,
/// as substrings of the whole output) and the Active-line rewrite:
///
/// ```python
/// for i, line in enumerate(lines):
///     line = line.strip()
///     if 'Active:' in line:
///         line = line.replace('Active:', '').replace('ago', '').strip()
///         before_since, _, after_since = line.partition('since')
///         if after_since:
///             since_time, _, uptime_info = after_since.partition(';')
///             lines[i] = f"{before_since.strip()}\nStarted: {since_time.strip()}\nUptime: {uptime_info.strip()}"
///     else:
///         lines[i] = line
/// ```
///
/// Quirks kept: an Active line without "since" keeps its original
/// unstripped text; every "ago" substring is removed; a missing
/// ";" leaves "Uptime: " (trailing space, eaten by the final
/// `result.strip()` if it ends the output). `splitlines`
/// differences (Python also splits on \v, \f, \x1c-\x1e, \x85,
/// \u2028) are not reproduced — systemctl output is \n-only.
pub fn render_service_details(service_name: &str, result: &str, en: bool) -> String {
    let _ = en;
    if result.contains("not be found") {
        return format!("Service '{}' could not be found.", md_escape(service_name));
    }
    if result.contains("inactive") {
        return format!("Service '{}' is inactive (dead).", md_escape(service_name));
    }

    let mut lines: Vec<String> = result.lines().map(str::to_string).collect();
    for i in 0..lines.len() {
        let line = lines[i].trim().to_string();
        if line.contains("Active:") {
            let line = line.replace("Active:", "").replace("ago", "");
            let line = line.trim();
            if let Some((before_since, after_since)) = line.split_once("since") {
                if !after_since.is_empty() {
                    let (since_time, uptime_info) = match after_since.split_once(';') {
                        Some((t, u)) => (t, u),
                        None => (after_since, ""),
                    };
                    lines[i] = format!(
                        "{}\nStarted: {}\nUptime: {}",
                        before_since.trim(),
                        since_time.trim(),
                        uptime_info.trim()
                    );
                }
            }
            // No "since" (or empty after it): lines[i] unchanged.
        } else {
            lines[i] = line;
        }
    }

    let result = lines.join("\n");
    format!(
        "**{} Service Details**\n```\n{}\n```",
        md_escape(&capitalize_python(service_name)),
        md_escape_code(result.trim())
    )
}

/// Shell execution (`musemaid.utils.execute`): run the command,
/// return stdout+stderr stripped. Errors are the exception text
/// Python would interpolate.
pub trait ServiceBackend: Send + Sync {
    fn execute(&self, command: String) -> BoxFuture<'_, Result<String, String>>;
}

/// Full service flow: parse name, execute, render. Never fails —
/// Python catches execute exceptions into the error text.
pub async fn run_service(
    backend: &dyn ServiceBackend,
    raw_args: &str,
    en: bool,
) -> PluginOutcome {
    let service_name = parse_service_name(raw_args);
    match backend.execute(status_command(&service_name)).await {
        Ok(result) => {
            PluginOutcome::Edit(render_service_details(&service_name, &result, en))
        }
        Err(e) => PluginOutcome::Edit(format_execute_error(&e, en)),
    }
}

/// Plugin wiring. Without a backend, edits to a "not wired" notice
/// like the dc/ip stubs; with one, runs the full flow.
pub struct ServicePlugin {
    backend: Option<Arc<dyn ServiceBackend>>,
}

impl ServicePlugin {
    pub fn new() -> Self {
        Self { backend: None }
    }

    pub fn with_backend(backend: Arc<dyn ServiceBackend>) -> Self {
        Self { backend: Some(backend) }
    }
}

impl Default for ServicePlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for ServicePlugin {
    fn name(&self) -> &'static str {
        "service"
    }

    fn description(&self) -> &'static str {
        description_text(true)
    }

    fn handle<'a>(&'a self, ctx: &'a CommandContext) -> BoxFuture<'a, PluginOutcome> {
        Box::pin(async move {
            match &self.backend {
                Some(backend) => run_service(backend.as_ref(), &ctx.command.raw_args, true).await,
                None => PluginOutcome::Edit(
                    "service: not wired yet (MuseMaid-Rust Phase 1 scaffold)".to_string(),
                ),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use musemaid_core::command::parse_command;
    use std::future::Future;
    use std::sync::Mutex;
    use std::task::{Context, Poll, Wake};

    struct NoopWaker;
    impl Wake for NoopWaker {
        fn wake(self: Arc<Self>) {}
    }

    fn block_on<F: Future>(fut: F) -> F::Output {
        let mut fut = Box::pin(fut);
        let waker = Arc::new(NoopWaker).into();
        let mut cx = Context::from_waker(&waker);
        loop {
            match fut.as_mut().poll(&mut cx) {
                Poll::Ready(v) => return v,
                Poll::Pending => std::thread::yield_now(),
            }
        }
    }

    const ACTIVE_OUTPUT: &str = "   Active: active (running) since Thu 2026-12-17 10:00:00 JST; 6h ago\n\
        Main PID: 1234 (python)\n\
           Tasks: 12 (limit: 4915)\n\
          Memory: 128.0M\n\
             CPU: 3min 20.5s";

    #[test]
    fn parse_name_and_command() {
        assert_eq!(parse_service_name(""), "musemaid");
        assert_eq!(parse_service_name("  "), "musemaid");
        assert_eq!(parse_service_name("nginx"), "nginx");
        assert_eq!(parse_service_name(" nginx extra args"), "nginx");
        assert_eq!(
            status_command("musemaid"),
            "systemctl --no-pager status musemaid | grep -E 'Active|PID|Tasks|Memory|CPU' | grep -v 'grep'"
        );
    }

    #[test]
    fn capitalize_matches_python() {
        assert_eq!(capitalize_python("musemaid"), "Musemaid");
        assert_eq!(capitalize_python("myService"), "Myservice");
        assert_eq!(capitalize_python("NGINX"), "Nginx");
        assert_eq!(capitalize_python(""), "");
        assert_eq!(capitalize_python("a"), "A");
    }

    #[test]
    fn render_active_service() {
        let out = render_service_details("musemaid", ACTIVE_OUTPUT, false);
        assert_eq!(
            out,
            "**Musemaid Service Details**\n\
             ```\n\
             active (running)\n\
             Started: Thu 2026-12-17 10:00:00 JST\n\
             Uptime: 6h\n\
             Main PID: 1234 (python)\n\
             Tasks: 12 (limit: 4915)\n\
             Memory: 128.0M\n\
             CPU: 3min 20.5s\n\
             ```"
        );
    }

    #[test]
    fn render_not_found_and_inactive() {
        assert_eq!(
            render_service_details(
                "nope",
                "Unit nope.service could not be found.",
                false
            ),
            "Service 'nope' could not be found."
        );
        assert_eq!(
            render_service_details(
                "nginx",
                "Active: inactive (dead) since Thu 2026-12-17 09:00:00 JST; 7h ago",
                false
            ),
            "Service 'nginx' is inactive (dead)."
        );
        // Not-found wins when both substrings appear (Python order).
        assert_eq!(
            render_service_details("x", "not be found ... inactive", false),
            "Service 'x' could not be found."
        );
    }

    #[test]
    fn render_quirks() {
        // Empty output (grep matched nothing): empty code block.
        assert_eq!(
            render_service_details("musemaid", "", false),
            "**Musemaid Service Details**\n```\n\n```"
        );
        // Active without "since": original unstripped line kept
        // (visible when it is not first; the final result.strip()
        // would eat leading spaces of the first line).
        let out = render_service_details("svc", "Main PID: 1\n   Active: failed", false);
        assert!(out.contains("Main PID: 1\n   Active: failed"), "{out}");
        // No ";" after since: "Uptime: " with trailing space, eaten
        // by the final result.strip() when it is the last line...
        let out =
            render_service_details("svc", "Active: active (running) since Thu 2026-12-17", false);
        assert!(out.contains("Uptime:\n```"), "{out:?}");
        // ...but preserved mid-output.
        let out = render_service_details(
            "svc",
            "Active: active (running) since Thu 2026-12-17\nMain PID: 1",
            false,
        );
        assert!(out.contains("Uptime: \nMain PID: 1"), "{out:?}");
    }

    struct Mock {
        commands: Mutex<Vec<String>>,
        result: Result<String, String>,
    }

    impl ServiceBackend for Mock {
        fn execute(&self, command: String) -> BoxFuture<'_, Result<String, String>> {
            self.commands.lock().unwrap().push(command);
            let result = self.result.clone();
            Box::pin(async move { result })
        }
    }

    #[test]
    fn run_service_flow_and_error() {
        let mock = Mock {
            commands: Mutex::new(Vec::new()),
            result: Ok(ACTIVE_OUTPUT.to_string()),
        };
        let out = block_on(run_service(&mock, "", false));
        assert!(matches!(&out, PluginOutcome::Edit(t) if t.starts_with("**Musemaid")));
        assert_eq!(
            *mock.commands.lock().unwrap(),
            vec![status_command("musemaid")]
        );

        let mock = Mock {
            commands: Mutex::new(Vec::new()),
            result: Err("no shell".to_string()),
        };
        assert_eq!(
            block_on(run_service(&mock, "nginx", false)),
            PluginOutcome::Edit(
                "An error occurred while fetching service details: no shell".into()
            )
        );
    }

    #[test]
    fn plugin_without_backend_not_wired() {
        let plugin = ServicePlugin::new();
        let ctx = CommandContext {
            chat_id: -1001,
            message_id: 1,
            sender_id: 7,
            reply_to_message_id: None,
            command: parse_command("-service nginx", "-").unwrap(),
        };
        assert!(matches!(
            block_on(plugin.handle(&ctx)),
            PluginOutcome::Edit(t) if t.contains("not wired")
        ));
        assert_eq!(plugin.name(), "service");
        assert_eq!(plugin.description(), "Show service details.");
    }

    #[test]
    fn english_output_matches_zh() {
        // service.py is already English: en output == zh output.
        assert_eq!(
            render_service_details("musemaid", ACTIVE_OUTPUT, true),
            render_service_details("musemaid", ACTIVE_OUTPUT, false)
        );
        assert_eq!(
            render_service_details("nope", "Unit nope.service could not be found.", true),
            "Service 'nope' could not be found."
        );
        assert_eq!(
            format_execute_error("no shell", true),
            "An error occurred while fetching service details: no shell"
        );
        assert_eq!(description_text(true), "Show service details.");
        assert_eq!(description_text(false), DESCRIPTION);
        let mock = Mock {
            commands: Mutex::new(Vec::new()),
            result: Err("no shell".to_string()),
        };
        assert_eq!(
            block_on(run_service(&mock, "nginx", true)),
            PluginOutcome::Edit(
                "An error occurred while fetching service details: no shell".into()
            )
        );
    }
}
