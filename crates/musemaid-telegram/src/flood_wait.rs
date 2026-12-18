//! FloodWait / slow-mode retry policy for the grammers sender pool.
//!
//! Telegram answers rate-limited calls with RPC error 420
//! (`FLOOD_WAIT_<secs>`, `FLOOD_PREMIUM_WAIT_<secs>`,
//! `SLOWMODE_WAIT_<secs>`): the same call succeeds if it is simply
//! re-issued after the given number of seconds. grammers ships an
//! `AutoSleep` retry policy, but its default (one retry, waits up
//! to 60s, silent) is a poor fit here:
//!
//! - Bulk commands (`-dme`, `-prune`, …) issue many calls in a
//!   row and can be flooded more than once in a single run; a
//!   single retry still leaves the command half-done.
//! - A wait above 60s failed the command outright even though
//!   waiting it out is exactly what the user wants from an
//!   unattended userbot.
//! - Nothing was logged, so a command that appeared to hang for a
//!   minute (or failed after a silent sleep) left no trace.
//!
//! This policy replaces the default at the `SenderPool` level, so
//! every invoke path is covered uniformly — transport actions,
//! handlers calling `Transport::client()` directly, background
//! jobs, iterators, and the login flow — with no per-call-site
//! retry loops to keep in sync (and no double-retrying).
//!
//! Bounds, so a pathological flood cannot park a request forever:
//! at most [`MAX_FLOOD_RETRIES`] retries per request, a single
//! wait of at most [`MAX_SINGLE_WAIT_SECS`], and at most
//! [`MAX_TOTAL_WAIT_SECS`] slept across all retries of one
//! request. A wait beyond the caps propagates to the caller
//! unchanged (callers such as autochangename already back off on
//! long floods themselves); the give-up is logged either way.
//!
//! Only the known wait errors above are retried. In particular
//! `PEER_FLOOD` (also 420, but with no wait value) is *not*
//! retried: it is a spam restriction, not a timer, and re-issuing
//! the call only makes it worse. Unknown 420s likewise propagate.
//!
//! I/O errors keep grammers' default behaviour (one retry after
//! 1s, for a transient disconnect). That is deliberately not
//! extended: an I/O failure may mean the request reached Telegram
//! but the response was lost, so extra retries of a send risk
//! duplicate messages. A FloodWait, by contrast, guarantees the
//! request was rejected and not executed, so retrying it is safe
//! even for non-idempotent calls.

use std::time::Duration;

/// Maximum FloodWait retries for a single request (the initial
/// attempt plus this many re-issues).
pub const MAX_FLOOD_RETRIES: u32 = 5;
/// Longest single FloodWait that is slept through, in seconds.
/// Longer waits propagate to the caller.
pub const MAX_SINGLE_WAIT_SECS: u64 = 300;
/// Longest cumulative sleep across all retries of one request.
pub const MAX_TOTAL_WAIT_SECS: u64 = 600;
/// Added to Telegram's stated wait before retrying, so the retry
/// does not land a hair before the limit lifts (clock skew /
/// boundary rounding) and immediately flood again.
pub const WAIT_BUFFER_SECS: u64 = 1;

/// RPC error names (value already stripped by grammers, e.g.
/// `FLOOD_WAIT_31` arrives as name `FLOOD_WAIT`, value `31`) that
/// mean "retry after `value` seconds".
const WAIT_ERROR_NAMES: [&str; 3] =
    ["FLOOD_WAIT", "FLOOD_PREMIUM_WAIT", "SLOWMODE_WAIT"];

/// What to do with one failed request. Pure decision, split out
/// from the grammers adapter so it is unit-testable without a
/// network or a sender pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FloodDecision {
    /// Sleep `delay`, then re-issue the request. `wait_secs` is
    /// Telegram's stated wait (`delay` adds the buffer).
    Retry { wait_secs: u64, delay: Duration },
    /// A wait error, but the retry budget for this request is
    /// spent; propagate the error.
    RetriesExhausted { wait_secs: u64 },
    /// A wait error longer than [`MAX_SINGLE_WAIT_SECS`];
    /// propagate instead of parking the request.
    WaitTooLong { wait_secs: u64 },
    /// Sleeping would exceed [`MAX_TOTAL_WAIT_SECS`] for this
    /// request; propagate the error.
    TotalWaitExceeded { wait_secs: u64 },
    /// Not a (known) wait error; propagate the error.
    NotWaitError,
}

/// Decide whether a failed RPC should be retried after a
/// FloodWait-style delay.
///
/// `fail_count` is how many times this request has failed so far
/// (1 on the first failure); `slept_so_far` is the cumulative
/// retry delay already slept for it.
pub fn flood_decision(
    code: i32,
    name: &str,
    value: Option<u32>,
    fail_count: u32,
    slept_so_far: Duration,
) -> FloodDecision {
    if code != 420 || !WAIT_ERROR_NAMES.contains(&name) {
        return FloodDecision::NotWaitError;
    }
    let Some(wait_secs) = value.map(u64::from) else {
        // A wait error without a duration gives us nothing safe
        // to sleep for (this is also what keeps PEER_FLOOD-like
        // restrictions out, should one ever share these names).
        return FloodDecision::NotWaitError;
    };
    if wait_secs > MAX_SINGLE_WAIT_SECS {
        return FloodDecision::WaitTooLong { wait_secs };
    }
    if fail_count > MAX_FLOOD_RETRIES {
        return FloodDecision::RetriesExhausted { wait_secs };
    }
    let delay = Duration::from_secs(wait_secs + WAIT_BUFFER_SECS);
    if slept_so_far + delay > Duration::from_secs(MAX_TOTAL_WAIT_SECS) {
        return FloodDecision::TotalWaitExceeded { wait_secs };
    }
    FloodDecision::Retry { wait_secs, delay }
}

#[cfg(feature = "grammers")]
mod policy {
    use super::{flood_decision, FloodDecision, MAX_FLOOD_RETRIES};
    use std::ops::ControlFlow;
    use std::time::Duration;

    use grammers_client::sender::{
        InvocationError, RetryContext, RetryPolicy,
    };

    /// [`RetryPolicy`] implementing the module-level FloodWait
    /// handling. Install via [`boxed_policy`] in
    /// `ConnectionParams::retry_policy`.
    pub struct FloodWaitRetryPolicy;

    impl RetryPolicy for FloodWaitRetryPolicy {
        fn should_retry(
            &self,
            ctx: &RetryContext,
        ) -> ControlFlow<(), Duration> {
            match &ctx.error {
                InvocationError::Rpc(error) => {
                    match flood_decision(
                        error.code,
                        &error.name,
                        error.value,
                        ctx.fail_count.get(),
                        ctx.slept_so_far,
                    ) {
                        FloodDecision::Retry { wait_secs, delay } => {
                            eprintln!(
                                "musemaid: {} wait {wait_secs}s; \
                                 retrying in {}s (attempt {}/{}, \
                                 slept {}s so far)",
                                error.name,
                                delay.as_secs(),
                                ctx.fail_count,
                                MAX_FLOOD_RETRIES,
                                ctx.slept_so_far.as_secs(),
                            );
                            ControlFlow::Continue(delay)
                        }
                        FloodDecision::WaitTooLong { wait_secs } => {
                            eprintln!(
                                "musemaid: {} wait {wait_secs}s exceeds \
                                 the {}s cap; not retrying",
                                error.name,
                                super::MAX_SINGLE_WAIT_SECS,
                            );
                            ControlFlow::Break(())
                        }
                        FloodDecision::RetriesExhausted { wait_secs } => {
                            eprintln!(
                                "musemaid: {} wait {wait_secs}s; giving \
                                 up after {MAX_FLOOD_RETRIES} retries",
                                error.name,
                            );
                            ControlFlow::Break(())
                        }
                        FloodDecision::TotalWaitExceeded { wait_secs } => {
                            eprintln!(
                                "musemaid: {} wait {wait_secs}s would \
                                 exceed the {}s total-wait cap (slept \
                                 {}s); not retrying",
                                error.name,
                                super::MAX_TOTAL_WAIT_SECS,
                                ctx.slept_so_far.as_secs(),
                            );
                            ControlFlow::Break(())
                        }
                        FloodDecision::NotWaitError => {
                            ControlFlow::Break(())
                        }
                    }
                }
                // Preserve grammers' default: one retry after 1s
                // for a transient I/O failure (see module docs
                // for why this is not extended).
                InvocationError::Io(_) if ctx.fail_count.get() == 1 => {
                    ControlFlow::Continue(Duration::from_secs(1))
                }
                _ => ControlFlow::Break(()),
            }
        }
    }

    /// The policy as `ConnectionParams::retry_policy` wants it.
    pub fn boxed_policy() -> Box<dyn RetryPolicy> {
        Box::new(FloodWaitRetryPolicy)
    }
}

#[cfg(feature = "grammers")]
pub use policy::{boxed_policy, FloodWaitRetryPolicy};

#[cfg(test)]
mod tests {
    use super::*;

    fn decide(
        code: i32,
        name: &str,
        value: Option<u32>,
        fail_count: u32,
        slept_secs: u64,
    ) -> FloodDecision {
        flood_decision(
            code,
            name,
            value,
            fail_count,
            Duration::from_secs(slept_secs),
        )
    }

    #[test]
    fn retries_known_wait_errors_with_buffer() {
        for name in ["FLOOD_WAIT", "FLOOD_PREMIUM_WAIT", "SLOWMODE_WAIT"] {
            assert_eq!(
                decide(420, name, Some(31), 1, 0),
                FloodDecision::Retry {
                    wait_secs: 31,
                    delay: Duration::from_secs(31 + WAIT_BUFFER_SECS),
                },
                "{name}"
            );
        }
        // A zero wait still retries (after just the buffer).
        assert_eq!(
            decide(420, "FLOOD_WAIT", Some(0), 1, 0),
            FloodDecision::Retry {
                wait_secs: 0,
                delay: Duration::from_secs(WAIT_BUFFER_SECS),
            }
        );
    }

    #[test]
    fn ignores_non_wait_errors() {
        // PEER_FLOOD: 420 but a spam restriction, not a timer.
        assert_eq!(
            decide(420, "PEER_FLOOD", None, 1, 0),
            FloodDecision::NotWaitError
        );
        // Unknown 420 with a value: not on the allowlist.
        assert_eq!(
            decide(420, "TAKEOUT_INIT_DELAY", Some(30), 1, 0),
            FloodDecision::NotWaitError
        );
        // Wait name without a duration: nothing safe to sleep.
        assert_eq!(
            decide(420, "FLOOD_WAIT", None, 1, 0),
            FloodDecision::NotWaitError
        );
        // Right name, wrong code.
        assert_eq!(
            decide(400, "FLOOD_WAIT", Some(30), 1, 0),
            FloodDecision::NotWaitError
        );
        // Ordinary errors.
        assert_eq!(
            decide(400, "MESSAGE_NOT_MODIFIED", None, 1, 0),
            FloodDecision::NotWaitError
        );
    }

    #[test]
    fn single_wait_cap_is_inclusive() {
        assert!(matches!(
            decide(420, "FLOOD_WAIT", Some(MAX_SINGLE_WAIT_SECS as u32), 1, 0),
            FloodDecision::Retry { .. }
        ));
        assert_eq!(
            decide(
                420,
                "FLOOD_WAIT",
                Some(MAX_SINGLE_WAIT_SECS as u32 + 1),
                1,
                0
            ),
            FloodDecision::WaitTooLong {
                wait_secs: MAX_SINGLE_WAIT_SECS + 1
            }
        );
        // Hour-long profile floods propagate to the caller
        // (autochangename backs off on its own schedule).
        assert_eq!(
            decide(420, "FLOOD_WAIT", Some(3600), 1, 0),
            FloodDecision::WaitTooLong { wait_secs: 3600 }
        );
    }

    #[test]
    fn retry_budget_is_bounded() {
        assert!(matches!(
            decide(420, "FLOOD_WAIT", Some(5), MAX_FLOOD_RETRIES, 0),
            FloodDecision::Retry { .. }
        ));
        assert_eq!(
            decide(420, "FLOOD_WAIT", Some(5), MAX_FLOOD_RETRIES + 1, 0),
            FloodDecision::RetriesExhausted { wait_secs: 5 }
        );
    }

    #[test]
    fn total_wait_cap_is_bounded() {
        // Slept 590s; another 9s wait (+1 buffer) fits exactly.
        assert!(matches!(
            decide(420, "FLOOD_WAIT", Some(9), 2, 590),
            FloodDecision::Retry { .. }
        ));
        // 10s wait (+1 buffer) would exceed the 600s total.
        assert_eq!(
            decide(420, "FLOOD_WAIT", Some(10), 2, 590),
            FloodDecision::TotalWaitExceeded { wait_secs: 10 }
        );
    }

    #[cfg(feature = "grammers")]
    #[test]
    fn policy_adapter_maps_decisions() {
        use grammers_client::sender::{
            InvocationError, RetryContext, RetryPolicy, RpcError,
        };
        use std::num::NonZeroU32;
        use std::ops::ControlFlow;

        let policy = FloodWaitRetryPolicy;
        let ctx = |error, fail_count, slept_secs| RetryContext {
            fail_count: NonZeroU32::new(fail_count).unwrap(),
            slept_so_far: Duration::from_secs(slept_secs),
            error,
        };
        let rpc = |code, name: &str, value| {
            InvocationError::Rpc(RpcError {
                code,
                name: name.to_string(),
                value,
                caused_by: None,
            })
        };

        assert_eq!(
            policy.should_retry(&ctx(rpc(420, "FLOOD_WAIT", Some(30)), 1, 0)),
            ControlFlow::Continue(Duration::from_secs(31))
        );
        assert_eq!(
            policy.should_retry(&ctx(rpc(420, "FLOOD_WAIT", Some(3600)), 1, 0)),
            ControlFlow::Break(())
        );
        assert_eq!(
            policy.should_retry(&ctx(rpc(420, "PEER_FLOOD", None), 1, 0)),
            ControlFlow::Break(())
        );
        assert_eq!(
            policy.should_retry(&ctx(rpc(400, "MESSAGE_EMPTY", None), 1, 0)),
            ControlFlow::Break(())
        );
        // I/O: one 1s retry (grammers default), then give up.
        let io = || {
            InvocationError::Io(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "reset",
            ))
        };
        assert_eq!(
            policy.should_retry(&ctx(io(), 1, 0)),
            ControlFlow::Continue(Duration::from_secs(1))
        );
        assert_eq!(
            policy.should_retry(&ctx(io(), 2, 1)),
            ControlFlow::Break(())
        );
    }
}
