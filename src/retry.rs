use crate::dlm_error::DlmError;
use std::future::Future;
use std::time::Duration;

/// Wait used as-is for the first `FIXED_RETRIES` attempts, then multiplied by
/// `2^k` on each subsequent attempt.
const BASE_WAIT: Duration = Duration::from_millis(500);

/// Retries that use the fixed `BASE_WAIT` before exponential backoff kicks
/// in. Lets short transient failures recover quickly without immediately
/// stretching out delays.
const FIXED_RETRIES: u32 = 3;

/// Upper bound on a single retry's wait — without this, large `--retry`
/// values produce absurd delays (2^N grows fast).
const MAX_WAIT: Duration = Duration::from_secs(10 * 60);

/// Builds a "polite" retry schedule: `BASE_WAIT` for the first
/// `FIXED_RETRIES` retries, then `BASE_WAIT * 2^k` for each subsequent
/// retry, capped at `MAX_WAIT`. Yields exactly `max_retries` durations —
/// one is consumed per retry, so the action is called at most
/// `1 + max_retries` times unless the schedule starts over.
///
/// With the defaults (500ms / 3 fixed / 10-min cap) and `max_retries = 10`
/// the schedule is:
/// 500ms, 500ms, 500ms, 1s, 2s, 4s, 8s, 16s, 32s, 64s.
fn retry_strategy(max_retries: u32) -> FixedThenExponential {
    FixedThenExponential {
        max: max_retries,
        fixed: FIXED_RETRIES,
        base: BASE_WAIT,
        cap: MAX_WAIT,
        next_index: 0,
    }
}

struct FixedThenExponential {
    max: u32,
    fixed: u32,
    base: Duration,
    cap: Duration,
    next_index: u32,
}

impl Iterator for FixedThenExponential {
    type Item = Duration;

    fn next(&mut self) -> Option<Duration> {
        if self.next_index >= self.max {
            return None;
        }
        let i = self.next_index;
        self.next_index += 1;

        let wait = if i < self.fixed {
            self.base
        } else {
            let exp = i - self.fixed + 1;
            let factor = 2u32.checked_pow(exp).unwrap_or(u32::MAX);
            self.base.saturating_mul(factor)
        };

        Some(wait.min(self.cap))
    }
}

/// The retries left to one link.
pub struct RetryBudget {
    max_retries: u32,
    schedule: FixedThenExponential,
}

impl RetryBudget {
    pub fn new(max_retries: u32) -> Self {
        Self {
            max_retries,
            schedule: retry_strategy(max_retries),
        }
    }

    /// How long to wait before trying again after `e`, or `None` to give up.
    ///
    /// `progressed` tells that the failed attempt got further than the ones
    /// before it. The schedule then starts over: a long download over a flaky
    /// connection may be cut any number of times as long as it moves forward.
    /// Overshooting the announced size does not count: a file growing on the
    /// server would get further each time and be retried forever.
    pub fn next_delay(&mut self, e: &DlmError, progressed: bool) -> Option<Duration> {
        if !is_retryable_error(e) {
            return None;
        }
        let overshot = matches!(
            e,
            DlmError::IncompleteDownload { expected, actual } if actual > expected
        );
        if progressed && !overshot {
            self.schedule = retry_strategy(self.max_retries);
        }
        self.schedule.next()
    }
}

/// Runs `action` until it succeeds, sleeping for as long as `next_delay` says
/// after each error. Returns the error once `next_delay` gives up on it.
pub async fn with_retries<T, E, A, Fut, D>(mut action: A, mut next_delay: D) -> Result<T, E>
where
    A: FnMut() -> Fut,
    Fut: Future<Output = Result<T, E>>,
    D: FnMut(&E) -> Option<Duration>,
{
    loop {
        match action().await {
            Ok(v) => return Ok(v),
            Err(e) => match next_delay(&e) {
                Some(delay) => tokio::time::sleep(delay).await,
                None => return Err(e),
            },
        }
    }
}

const fn is_retryable_error(e: &DlmError) -> bool {
    matches!(
        e,
        DlmError::ConnectError { .. }
            | DlmError::ConnectionTimeout
            | DlmError::ResponseTimeout
            | DlmError::ResponseBodyError { .. }
            | DlmError::DeadLineElapsedTimeout
            | DlmError::IncompleteDownload { .. }
            | DlmError::ResponseStatusNotSuccess {
                status_code: 429 | 500..=599
            }
    )
}

#[cfg(test)]
mod retry_tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn retry_strategy_default_schedule() {
        let mut s = retry_strategy(10);
        // 3 fixed at 500ms, then doubling from 1s.
        assert_eq!(s.next(), Some(Duration::from_millis(500)));
        assert_eq!(s.next(), Some(Duration::from_millis(500)));
        assert_eq!(s.next(), Some(Duration::from_millis(500)));
        assert_eq!(s.next(), Some(Duration::from_secs(1)));
        assert_eq!(s.next(), Some(Duration::from_secs(2)));
        assert_eq!(s.next(), Some(Duration::from_secs(4)));
        assert_eq!(s.next(), Some(Duration::from_secs(8)));
        assert_eq!(s.next(), Some(Duration::from_secs(16)));
        assert_eq!(s.next(), Some(Duration::from_secs(32)));
        assert_eq!(s.next(), Some(Duration::from_secs(64)));
        assert_eq!(s.next(), None);
    }

    #[test]
    fn retry_strategy_zero_attempts_yields_nothing() {
        assert_eq!(retry_strategy(0).next(), None);
    }

    #[test]
    fn retry_strategy_below_fixed_count_only_yields_fixed() {
        let s: Vec<_> = retry_strategy(2).collect();
        assert_eq!(
            s,
            vec![Duration::from_millis(500), Duration::from_millis(500)]
        );
    }

    #[test]
    fn retry_strategy_caps_at_max_wait() {
        let s: Vec<_> = retry_strategy(20).collect();
        assert_eq!(s.len(), 20);
        assert!(s.iter().all(|d| *d <= MAX_WAIT));
        assert_eq!(*s.last().unwrap(), MAX_WAIT);
    }

    #[test]
    fn retry_strategy_handles_huge_attempts_without_overflow() {
        // 2^32 would overflow u32::pow; saturating_mul + checked_pow keep us sane.
        let s: Vec<_> = retry_strategy(64).collect();
        assert_eq!(s.len(), 64);
        assert_eq!(*s.last().unwrap(), MAX_WAIT);
    }

    #[test]
    fn budget_runs_out_without_progress() {
        let mut budget = RetryBudget::new(2);
        assert!(
            budget
                .next_delay(&DlmError::ConnectionTimeout, false)
                .is_some()
        );
        assert!(
            budget
                .next_delay(&DlmError::ConnectionTimeout, false)
                .is_some()
        );
        assert_eq!(budget.next_delay(&DlmError::ConnectionTimeout, false), None);
    }

    #[test]
    fn budget_starts_over_on_progress() {
        let mut budget = RetryBudget::new(5);
        for _ in 0..5 {
            budget.next_delay(&DlmError::ConnectionTimeout, false);
        }
        assert_eq!(
            budget.next_delay(&DlmError::ConnectionTimeout, true),
            Some(BASE_WAIT),
            "the wait goes back to its shortest as well"
        );
    }

    #[test]
    fn overshooting_does_not_renew_the_budget() {
        let overshot = DlmError::IncompleteDownload {
            expected: 100,
            actual: 200,
        };
        let mut budget = RetryBudget::new(1);
        assert!(budget.next_delay(&overshot, true).is_some());
        assert_eq!(budget.next_delay(&overshot, true), None);
    }

    #[test]
    fn no_retry_when_disabled_or_pointless() {
        let mut none = RetryBudget::new(0);
        assert_eq!(none.next_delay(&DlmError::ConnectionTimeout, true), None);

        let not_found = DlmError::ResponseStatusNotSuccess { status_code: 404 };
        assert_eq!(RetryBudget::new(5).next_delay(&not_found, true), None);

        let untrusted = DlmError::UntrustedCertificate {
            cause: "UnknownIssuer".to_string(),
        };
        assert_eq!(RetryBudget::new(5).next_delay(&untrusted, true), None);
    }

    /// Run an action failing `failures` times with `delays` retries allowed.
    /// Returns its result and how many times it was called.
    async fn run(failures: u32, delays: usize) -> (Result<u32, u32>, u32) {
        let calls = Cell::new(0u32);
        let mut delays = std::iter::repeat_n(Duration::ZERO, delays);
        let result = with_retries(
            || {
                let n = calls.get();
                calls.set(n + 1);
                async move { if n < failures { Err(n) } else { Ok(n) } }
            },
            |_| delays.next(),
        )
        .await;
        (result, calls.get())
    }

    #[tokio::test]
    async fn with_retries_stops_at_the_first_success() {
        assert_eq!(run(0, 5).await, (Ok(0), 1));
        assert_eq!(run(2, 5).await, (Ok(2), 3));
    }

    #[tokio::test]
    async fn with_retries_returns_the_last_error_when_giving_up() {
        assert_eq!(run(9, 0).await, (Err(0), 1));
        assert_eq!(run(9, 2).await, (Err(2), 3));
    }
}
