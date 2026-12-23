use std::ops::ControlFlow;
use std::time::Duration;

use grammers_client::sender::{InvocationError, RetryContext, RetryPolicy};

const MAX_RETRIES: u32 = 5;
const MAX_SINGLE_WAIT: u64 = 300;
const MAX_TOTAL_WAIT: u64 = 600;

/// Waits out rate limits. Telegram has not executed a request it answered
/// with a wait, so repeating it cannot send twice; an I/O error gives no such
/// guarantee and is retried once only.
pub struct FloodWait;

impl RetryPolicy for FloodWait {
    fn should_retry(&self, ctx: &RetryContext) -> ControlFlow<(), Duration> {
        let failures = ctx.fail_count.get();
        let error = match &ctx.error {
            InvocationError::Rpc(error) => error,
            InvocationError::Io(_) if failures == 1 => return ControlFlow::Continue(Duration::from_secs(1)),
            _ => return ControlFlow::Break(()),
        };
        let Some(wait) = wait_seconds(error.code, &error.name, error.value) else {
            return ControlFlow::Break(());
        };
        let slept = ctx.slept_so_far.as_secs();
        if !within_limits(wait, failures, slept) {
            eprintln!("musemaid: {} {wait}s: giving up after {failures} attempts, {slept}s slept", error.name);
            return ControlFlow::Break(());
        }
        eprintln!("musemaid: {} {wait}s: waiting (attempt {failures}/{MAX_RETRIES})", error.name);
        ControlFlow::Continue(Duration::from_secs(wait + 1))
    }
}

/// `PEER_FLOOD` is also a 420, but a spam restriction rather than a timer.
fn wait_seconds(code: i32, name: &str, value: Option<u32>) -> Option<u64> {
    let timed = matches!(name, "FLOOD_WAIT" | "FLOOD_PREMIUM_WAIT" | "SLOWMODE_WAIT");
    value.filter(|_| code == 420 && timed).map(u64::from)
}

fn within_limits(wait: u64, failures: u32, slept: u64) -> bool {
    wait <= MAX_SINGLE_WAIT && failures <= MAX_RETRIES && slept + wait < MAX_TOTAL_WAIT
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_timed_waits_are_retried() {
        assert_eq!(wait_seconds(420, "FLOOD_WAIT", Some(31)), Some(31));
        assert_eq!(wait_seconds(420, "SLOWMODE_WAIT", Some(5)), Some(5));
        assert_eq!(wait_seconds(420, "PEER_FLOOD", None), None);
        assert_eq!(wait_seconds(400, "FLOOD_WAIT", Some(31)), None);
    }

    #[test]
    fn waits_are_bounded() {
        assert!(within_limits(300, 5, 0));
        assert!(!within_limits(301, 1, 0));
        assert!(!within_limits(1, 6, 0));
        assert!(within_limits(299, 2, 300) && !within_limits(300, 2, 300));
    }
}
