//! `-reload`: port of `musemaid/modules/reload.py` +
//! `musemaid/common/reload.py`.
//!
//! Python `reload_all()`: run reload-pre hooks, clear the read
//! context, drop all dispatcher handlers and scheduler jobs, cancel
//! listeners, `importlib.reload` config + the modules package,
//! clear help/permissions/hooks, reload every built-in module
//! (errors logged, module kept), reload/import every plugin
//! (errors logged, plugin *removed* from `plugin_list`), rescan
//! local plugins, save the version map, run load-success hooks.
//! Plus a cron job clearing `read_context` daily at 04:00.
//!
//! What ports: the registry bookkeeping and step ordering, modelled
//! as [`ReloadState`] + [`reload_plan`] / [`apply_reload_results`]
//! so the wiring phase (and tests) can drive it deterministically.
//!
//! What does not port: hot-reloading code. A compiled Rust binary
//! cannot `importlib.reload` itself. Alternatives, in order of
//! preference:
//! 1. Restart the process (what `-restart` already does; systemd /
//!    the supervisor brings it back with the new binary/config).
//!    This is the honest equivalent for built-in modules.
//! 2. Rebuild the command registry from compiled-in plugins after
//!    re-reading config — feasible, and [`ReloadState`] models it,
//!    but it only picks up config/alias changes, not new code.
//! 3. Dynamically loaded plugins (`.so` via `libloading`, or WASM
//!    via `wasmtime`): real hot-reload + a real `-apt`, at the cost
//!    of an unstable ABI or a sandboxed plugin API. Decision needed
//!    before `-apt install` can ever execute what it downloads.

use super::not_wired;
use musemaid_core::markdown::escape as md_escape;
use musemaid_core::plugin::{CommandContext, PluginOutcome};
use std::collections::{BTreeMap, BTreeSet};

/// Hour of the daily `read_context.clear()` cron job.
pub const CLEAR_READ_CONTEXT_HOUR: u32 = 4;

/// In-memory registries Python keeps in `musemaid.static` /
/// `musemaid.modules`, reduced to names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReloadState {
    /// Built-in module names (`module_list`), sorted.
    pub modules: Vec<String>,
    /// Loaded plugin names (`plugin_list`), sorted.
    pub plugins: Vec<String>,
    /// Command -> help text (`help_messages`).
    pub help: BTreeMap<String, String>,
    /// Commands with permissions registered (`all_permissions`).
    pub permissions: BTreeSet<String>,
    /// Hook kind -> handler names (`hook_functions`).
    pub hooks: BTreeMap<String, Vec<String>>,
    /// Keys in the read-context cache (`read_context`).
    pub read_context: BTreeSet<String>,
    /// Scheduler job ids currently registered.
    pub jobs: BTreeSet<String>,
    /// Dispatcher handlers currently registered (count only;
    /// Python removes all of them).
    pub handlers: usize,
}

impl ReloadState {
    pub fn clear_read_context(&mut self) {
        self.read_context.clear();
    }
}

/// One step of `reload_all()` / `load_all()`, in Python's order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReloadStep {
    /// `HookRunner.reload_pre_exec()`
    ReloadPreHooks,
    ClearReadContext,
    RemoveAllHandlers,
    RemoveAllJobs,
    CancelAllListeners,
    ReloadConfig,
    ReloadModulesPackage,
    ClearHelp,
    ClearPermissions,
    ClearHooks,
    ReloadModule(String),
    /// Import if new, reload if already in `sys.modules`.
    ReloadPlugin(String),
    RescanLocalPlugins,
    SaveVersionMap,
    /// `HookRunner.load_success_exec()`
    LoadSuccessHooks,
    /// `HookRunner.startup()` (load_all only).
    StartupHooks,
}

/// The full step sequence for `-reload`.
pub fn reload_plan(state: &ReloadState) -> Vec<ReloadStep> {
    let mut steps = vec![
        ReloadStep::ReloadPreHooks,
        ReloadStep::ClearReadContext,
        ReloadStep::RemoveAllHandlers,
        ReloadStep::RemoveAllJobs,
        ReloadStep::CancelAllListeners,
        ReloadStep::ReloadConfig,
        ReloadStep::ReloadModulesPackage,
        ReloadStep::ClearHelp,
        ReloadStep::ClearPermissions,
        ReloadStep::ClearHooks,
    ];
    steps.extend(state.modules.iter().cloned().map(ReloadStep::ReloadModule));
    steps.extend(state.plugins.iter().cloned().map(ReloadStep::ReloadPlugin));
    steps.push(ReloadStep::RescanLocalPlugins);
    steps.push(ReloadStep::SaveVersionMap);
    steps.push(ReloadStep::LoadSuccessHooks);
    steps
}

/// The step sequence for initial load (`load_all`): no clearing,
/// startup hooks at the end, no version-map save.
pub fn load_plan(state: &ReloadState) -> Vec<ReloadStep> {
    let mut steps: Vec<ReloadStep> = state
        .modules
        .iter()
        .cloned()
        .map(ReloadStep::ReloadModule)
        .collect();
    steps.extend(state.plugins.iter().cloned().map(ReloadStep::ReloadPlugin));
    steps.push(ReloadStep::RescanLocalPlugins);
    steps.push(ReloadStep::LoadSuccessHooks);
    steps.push(ReloadStep::StartupHooks);
    steps
}

/// Outcome of attempting to (re)load one module/plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadResult {
    pub name: String,
    pub ok: bool,
    /// `type(exception): exception` as Python logs it.
    pub error: Option<String>,
}

impl LoadResult {
    pub fn ok(name: &str) -> Self {
        Self {
            name: name.to_string(),
            ok: true,
            error: None,
        }
    }
    pub fn err(name: &str, error: &str) -> Self {
        Self {
            name: name.to_string(),
            ok: false,
            error: Some(error.to_string()),
        }
    }
}

/// Apply reload results to the state the way Python does:
/// registries are cleared first, failed *modules* stay in
/// `module_list`, failed *plugins* are removed from `plugin_list`.
/// Returns the log lines Python would emit
/// (`模块 {name} 错误: ...` via lang keys module/error).
pub fn apply_reload_results(
    en: bool,
    state: &mut ReloadState,
    module_results: &[LoadResult],
    plugin_results: &[LoadResult],
) -> Vec<String> {
    state.clear_read_context();
    state.handlers = 0;
    state.jobs.clear();
    state.help.clear();
    state.permissions.clear();
    for handlers in state.hooks.values_mut() {
        handlers.clear();
    }
    // zh template is the pre-existing text (byte-identical); en
    // uses lang("module")/lang("error") from en.yml.
    let log_line = |result: &LoadResult| {
        if en {
            format!(
                "module {} loading error: {}",
                md_escape(&result.name),
                md_escape(result.error.as_deref().unwrap_or(""))
            )
        } else {
            format!(
                "模块 {} 错误: {}",
                md_escape(&result.name),
                md_escape(result.error.as_deref().unwrap_or(""))
            )
        }
    };
    let mut logs = Vec::new();
    for result in module_results {
        if !result.ok {
            logs.push(log_line(result));
            // Module stays registered (Python only logs).
        }
    }
    for result in plugin_results {
        if !result.ok {
            logs.push(log_line(result));
            state.plugins.retain(|p| p != &result.name);
        }
    }
    logs
}

/// Whether the 04:00 cron should clear the read context at `hour`
/// (local time; scheduler wiring is a later phase).
pub fn should_clear_read_context(hour: u32) -> bool {
    hour == CLEAR_READ_CONTEXT_HOUR
}

/// Seconds from `secs_since_midnight` until the next 04:00 clear.
pub fn secs_until_clear(secs_since_midnight: u32) -> u32 {
    let target = CLEAR_READ_CONTEXT_HOUR * 3600;
    if secs_since_midnight < target {
        target - secs_since_midnight
    } else {
        86_400 - secs_since_midnight + target
    }
}

/// `lang("reload_ok")`, edited after a successful reload.
pub fn reload_ok_text(en: bool) -> &'static str {
    if en {
        "Successfully reloaded."
    } else {
        "重新加载内置模块和插件成功。"
    }
}

pub fn handle_reload(_ctx: &CommandContext, _en: bool) -> PluginOutcome {
    not_wired("reload")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> ReloadState {
        ReloadState {
            modules: vec!["backup".into(), "system".into()],
            plugins: vec!["dc".into(), "ip".into()],
            help: [("dc".into(), "help".into())].into_iter().collect(),
            permissions: ["dc".into()].into_iter().collect(),
            hooks: [("startup".into(), vec!["h1".into()])].into_iter().collect(),
            read_context: ["chat1".into()].into_iter().collect(),
            jobs: ["reload.clear_read_context".into()].into_iter().collect(),
            handlers: 42,
        }
    }

    #[test]
    fn reload_plan_order_matches_python() {
        let plan = reload_plan(&state());
        assert_eq!(plan.first(), Some(&ReloadStep::ReloadPreHooks));
        assert_eq!(plan.last(), Some(&ReloadStep::LoadSuccessHooks));
        let pos = |s: &ReloadStep| plan.iter().position(|x| x == s).unwrap();
        assert!(pos(&ReloadStep::ClearReadContext) < pos(&ReloadStep::RemoveAllHandlers));
        assert!(pos(&ReloadStep::ClearHooks) < pos(&ReloadStep::ReloadModule("backup".into())));
        assert!(
            pos(&ReloadStep::ReloadModule("system".into()))
                < pos(&ReloadStep::ReloadPlugin("dc".into()))
        );
        assert!(pos(&ReloadStep::ReloadPlugin("ip".into())) < pos(&ReloadStep::RescanLocalPlugins));
        assert_eq!(plan.len(), 10 + 2 + 2 + 3);
    }

    #[test]
    fn load_plan_has_startup_and_no_clearing() {
        let plan = load_plan(&state());
        assert_eq!(plan.last(), Some(&ReloadStep::StartupHooks));
        assert!(!plan.contains(&ReloadStep::ClearReadContext));
        assert!(!plan.contains(&ReloadStep::SaveVersionMap));
    }

    #[test]
    fn failed_plugin_removed_failed_module_kept() {
        let mut s = state();
        let logs = apply_reload_results(
            false,
            &mut s,
            &[LoadResult::ok("backup"), LoadResult::err("system", "ImportError: x")],
            &[LoadResult::ok("dc"), LoadResult::err("ip", "SyntaxError: y")],
        );
        assert_eq!(s.modules, ["backup", "system"]); // kept
        assert_eq!(s.plugins, ["dc"]); // ip removed
        assert_eq!(logs.len(), 2);
        assert!(logs[0].contains("system"));
        assert!(s.help.is_empty() && s.permissions.is_empty());
        assert!(s.read_context.is_empty() && s.jobs.is_empty());
        assert_eq!(s.handlers, 0);
        assert!(s.hooks["startup"].is_empty());
    }

    #[test]
    fn reload_texts_en() {
        let mut s = state();
        let logs = apply_reload_results(
            true,
            &mut s,
            &[LoadResult::err("system", "ImportError: x")],
            &[LoadResult::err("ip", "SyntaxError: y")],
        );
        assert_eq!(logs[0], "module system loading error: ImportError: x");
        assert_eq!(logs[1], "module ip loading error: SyntaxError: y");
        assert_eq!(reload_ok_text(true), "Successfully reloaded.");
        assert_eq!(reload_ok_text(false), "重新加载内置模块和插件成功。");
    }

    #[test]
    fn clear_context_schedule() {
        assert!(should_clear_read_context(4));
        assert!(!should_clear_read_context(5));
        assert_eq!(secs_until_clear(0), 4 * 3600);
        assert_eq!(secs_until_clear(4 * 3600), 86_400);
        assert_eq!(secs_until_clear(23 * 3600), 5 * 3600);
    }
}
