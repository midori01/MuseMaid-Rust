//! `-update`: port of `musemaid/modules/update.py` +
//! `musemaid/common/update.py`.
//!
//! Python: any argument at all (`-update true`, `-update debug`,
//! `-update anything`) means force. Then, ignoring every failure:
//! `git fetch --all`; force ? `git reset --hard origin/master`
//! : `git diff --quiet || git stash`; `git pull --all`;
//! `pip install --upgrade -r requirements.txt
//! --break-system-packages`; `git stash pop || true`. Edit
//! "更新成功。" and `exit(0)` (supervisor restarts it).
//!
//! Ported: argument semantics, the exact command sequence, and
//! update-*check* logic (rev comparison / ahead-behind parsing)
//! that Python's current implementation does not even do — it
//! blindly pulls. The check helpers exist so the Rust version can
//! report "already up to date" instead of always restarting.
//!
//! Rust reality: `git pull` + `pip install` does not update a
//! compiled binary. The equivalent flow is pull, `cargo build
//! --release`, atomically replace the binary, restart — or ship
//! release binaries and download/verify/swap. [`rust_update_plan`]
//! models that; actually executing it (and `exit(0)`) is wiring.

use super::not_wired;
use musemaid_core::plugin::{CommandContext, PluginOutcome};

/// Python: `update_function(len(message.parameter) > 0)` — the
/// parameter text (`<true/debug>`) is never inspected.
pub fn parse_force(args: &[String]) -> bool {
    !args.is_empty()
}

/// The exact shell commands Python runs, in order. `python_exe` is
/// `sys.executable`.
pub fn python_update_commands(force: bool, python_exe: &str) -> Vec<String> {
    let mut cmds = vec!["git fetch --all".to_string()];
    if force {
        cmds.push("git reset --hard origin/master".to_string());
    } else {
        cmds.push("git diff --quiet || git stash".to_string());
    }
    cmds.push("git pull --all".to_string());
    cmds.push(format!(
        "{python_exe} -m pip install --upgrade -r requirements.txt --break-system-packages"
    ));
    cmds.push("git stash pop || true".to_string());
    cmds
}

/// One step of the Rust-native update flow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RustUpdateStep {
    Fetch,
    /// Force: discard local changes (`git reset --hard origin/master`).
    ResetHard,
    /// Non-force: stash local changes if the tree is dirty.
    StashIfDirty,
    Pull,
    /// `cargo build --release` (replaces the pip step).
    BuildRelease,
    /// Atomically replace the running binary with the new build.
    SwapBinary,
    /// Restore stashed changes (`git stash pop || true`).
    StashPop,
    /// Edit "更新成功。" then exit(0) for the supervisor.
    ReportAndExit,
}

pub fn rust_update_plan(force: bool) -> Vec<RustUpdateStep> {
    let mut steps = vec![RustUpdateStep::Fetch];
    steps.push(if force {
        RustUpdateStep::ResetHard
    } else {
        RustUpdateStep::StashIfDirty
    });
    steps.extend([
        RustUpdateStep::Pull,
        RustUpdateStep::BuildRelease,
        RustUpdateStep::SwapBinary,
        RustUpdateStep::StashPop,
        RustUpdateStep::ReportAndExit,
    ]);
    steps
}

// ---------------------------------------------------------------------
// Update check (not in current Python; needed for a sane -update)
// ---------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateCheck {
    UpToDate,
    /// Remote has commits we do not.
    Behind { commits: u64 },
    /// We have local commits the remote does not.
    Ahead { commits: u64 },
    Diverged { ahead: u64, behind: u64 },
}

impl UpdateCheck {
    pub fn needs_update(&self) -> bool {
        matches!(
            self,
            UpdateCheck::Behind { .. } | UpdateCheck::Diverged { .. }
        )
    }
}

/// Parse `git rev-list --left-right --count HEAD...@{upstream}`
/// output (`"<ahead>\t<behind>"`).
pub fn parse_ahead_behind(output: &str) -> Option<UpdateCheck> {
    let mut parts = output.split_whitespace();
    let ahead: u64 = parts.next()?.parse().ok()?;
    let behind: u64 = parts.next()?.parse().ok()?;
    Some(match (ahead, behind) {
        (0, 0) => UpdateCheck::UpToDate,
        (0, b) => UpdateCheck::Behind { commits: b },
        (a, 0) => UpdateCheck::Ahead { commits: a },
        (a, b) => UpdateCheck::Diverged {
            ahead: a,
            behind: b,
        },
    })
}

/// Compare local/remote HEAD hashes (`git rev-parse HEAD` vs
/// `git rev-parse origin/master`); whitespace-trimmed, exact match.
pub fn revs_up_to_date(local: &str, remote: &str) -> bool {
    let (l, r) = (local.trim(), remote.trim());
    !l.is_empty() && l == r
}

/// Whether `git status --porcelain` output means a dirty tree
/// (the condition under which Python stashes).
pub fn tree_dirty(porcelain: &str) -> bool {
    porcelain.lines().any(|l| !l.trim().is_empty())
}

/// `lang("update_success")`, edited before exit(0).
pub fn update_success_text(en: bool) -> &'static str {
    if en { "Update successfully." } else { "更新成功。" }
}

pub fn handle_update(_ctx: &CommandContext, _en: bool) -> PluginOutcome {
    not_wired("update")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn any_argument_means_force() {
        assert!(!parse_force(&[]));
        assert!(parse_force(&["true".into()]));
        assert!(parse_force(&["debug".into()]));
        assert!(parse_force(&["anything".into()]));
    }

    #[test]
    fn python_command_sequence() {
        assert_eq!(
            python_update_commands(false, "/usr/bin/python3"),
            vec![
                "git fetch --all",
                "git diff --quiet || git stash",
                "git pull --all",
                "/usr/bin/python3 -m pip install --upgrade -r requirements.txt --break-system-packages",
                "git stash pop || true",
            ]
        );
        let force = python_update_commands(true, "python");
        assert_eq!(force[1], "git reset --hard origin/master");
        assert_eq!(force.len(), 5);
    }

    #[test]
    fn rust_plan_replaces_pip_with_build_and_swap() {
        let plan = rust_update_plan(false);
        assert!(plan.contains(&RustUpdateStep::BuildRelease));
        assert!(plan.contains(&RustUpdateStep::SwapBinary));
        assert_eq!(plan.last(), Some(&RustUpdateStep::ReportAndExit));
        assert!(rust_update_plan(true).contains(&RustUpdateStep::ResetHard));
        assert!(!rust_update_plan(true).contains(&RustUpdateStep::StashIfDirty));
    }

    #[test]
    fn ahead_behind_parsing() {
        assert_eq!(parse_ahead_behind("0\t0\n"), Some(UpdateCheck::UpToDate));
        assert_eq!(
            parse_ahead_behind("0 3"),
            Some(UpdateCheck::Behind { commits: 3 })
        );
        assert_eq!(
            parse_ahead_behind("2 0"),
            Some(UpdateCheck::Ahead { commits: 2 })
        );
        assert_eq!(
            parse_ahead_behind("2 3"),
            Some(UpdateCheck::Diverged {
                ahead: 2,
                behind: 3
            })
        );
        assert_eq!(parse_ahead_behind("garbage"), None);
        assert!(UpdateCheck::Behind { commits: 1 }.needs_update());
        assert!(!UpdateCheck::UpToDate.needs_update());
        assert!(!UpdateCheck::Ahead { commits: 1 }.needs_update());
    }

    #[test]
    fn update_success_en() {
        assert_eq!(update_success_text(true), "Update successfully.");
        assert_eq!(update_success_text(false), "更新成功。");
    }

    #[test]
    fn rev_and_dirty_checks() {
        assert!(revs_up_to_date("abc123\n", "abc123"));
        assert!(!revs_up_to_date("abc", "def"));
        assert!(!revs_up_to_date("", ""));
        assert!(!tree_dirty(""));
        assert!(tree_dirty(" M musemaid/modules/system.py\n"));
    }
}
