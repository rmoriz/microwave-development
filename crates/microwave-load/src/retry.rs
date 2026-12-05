//! Retry policy for the converge requests.
//!
//! `chef-client` retries a converge five times with an exponential backoff.
//! The same budget applies here: `200ms * 2^attempt` plus ±20 % jitter, on
//! `503`, `502`, `504`, `429` and transport errors. Every other `4xx` is
//! final, because a `403` or `412` will not turn green by waiting.
//!
//! A `429` `retry-after` is deliberately ignored in favour of the fixed
//! backoff: the load test compares runs against each other, and a server that
//! answers with wildly different header values would make the retry timing a
//! second variable. The fixed schedule keeps every run comparable.

use crate::LoadError;
use reqwest::StatusCode;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Retries after the first attempt, like `http_retry_count 5`.
pub const MAX_RETRIES: u32 = 5;

/// Base of the exponential backoff.
const BASE_DELAY: Duration = Duration::from_millis(200);

/// Body the server writes when the dependency solver is saturated.
const SOLVER_OVERLOADED: &[u8] = b"Dependency solver overloaded";

/// Body the server writes when a request limit rejects the request.
const LIMIT_OVERLOADED: &[u8] = b"Server is overloaded";

/// How many retries one request needed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RetryCount(pub u32);

impl std::fmt::Display for RetryCount {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

/// How many `503` responses reported an overloaded dependency solver.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SolverOverloaded(pub u32);

impl std::fmt::Display for SolverOverloaded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

/// How many `503` responses came from a request limit rather than the solver.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LimitOverloaded(pub u32);

impl std::fmt::Display for LimitOverloaded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

/// A finished attempt: status and body, retried by [`execute`] or returned.
#[derive(Debug)]
pub struct Attempt {
    /// The status the attempt produced.
    pub status: StatusCode,
    /// The response body, intact for the solver/limit marker checks.
    pub body: Vec<u8>,
}

/// Whether `status` is worth another attempt.
pub fn should_retry(status: StatusCode) -> bool {
    matches!(status.as_u16(), 429 | 502 | 503 | 504)
}

/// Delay before retry number `attempt` (zero based).
///
/// # Panics
///
/// Never in practice: the nominal delay is capped at `200 ms * 2^8`, whose
/// nanoseconds fit a `u64`.
pub fn backoff(attempt: u32) -> Duration {
    let nominal = BASE_DELAY.saturating_mul(1u32 << attempt.min(8));
    let nanos = nominal.as_nanos();
    let spread = nanos / 5;
    if spread == 0 {
        return nominal;
    }
    // Clock nanos are enough entropy for a ±20 % spread and keep the crate
    // free of a random-number dependency.
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos())
        .unwrap_or_default();
    let offset = u128::from(seed) % (spread * 2 + 1);
    let delay = u64::try_from(nanos - spread + offset)
        .expect("the nominal delay is bounded by 200 ms * 2^8");
    Duration::from_nanos(delay)
}

/// Whether a `503` body names the solver.
pub fn is_solver_overload(body: &[u8]) -> bool {
    body.windows(SOLVER_OVERLOADED.len())
        .any(|window| window == SOLVER_OVERLOADED)
}

/// Whether a `503` body names a request limit.
pub fn is_limit_overload(body: &[u8]) -> bool {
    body.windows(LIMIT_OVERLOADED.len())
        .any(|window| window == LIMIT_OVERLOADED)
}

/// Run `attempt` until it yields a final status, retrying the policy statuses
/// and transport errors.
///
/// Returns the last attempt together with the number of retries, solver
/// overloads and limit overloads seen. A transport error that survives the
/// whole budget is returned as an error that carries every counter.
///
/// # Errors
///
/// The [`LoadError`] of the last attempt when every attempt of the budget was a
/// transport error; it comes back as [`LoadError::Transport`] with the counters
/// filled in.
pub async fn execute<F, Fut>(
    mut attempt: F,
) -> Result<(Attempt, RetryCount, SolverOverloaded, LimitOverloaded), LoadError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Attempt, LoadError>>,
{
    let mut retries = RetryCount::default();
    let mut solver = SolverOverloaded::default();
    let mut limit = LimitOverloaded::default();

    for index in 0..=MAX_RETRIES {
        let last = index == MAX_RETRIES;
        match attempt().await {
            Ok(result) => {
                if result.status == StatusCode::SERVICE_UNAVAILABLE {
                    if is_solver_overload(&result.body) {
                        solver.0 += 1;
                    } else if is_limit_overload(&result.body) {
                        limit.0 += 1;
                    }
                }
                if last || !should_retry(result.status) {
                    return Ok((result, retries, solver, limit));
                }
            }
            Err(error) => {
                if last {
                    return Err(error.counted(retries, solver, limit));
                }
            }
        }
        tokio::time::sleep(backoff(index)).await;
        retries.0 += 1;
    }

    unreachable!("the final iteration returns")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_transient_statuses_only() {
        for status in [429, 502, 503, 504] {
            assert!(
                should_retry(StatusCode::from_u16(status).unwrap()),
                "{status}"
            );
        }
        for status in [200, 403, 412, 500] {
            assert!(
                !should_retry(StatusCode::from_u16(status).unwrap()),
                "{status}"
            );
        }
    }

    #[test]
    fn backoff_doubles_within_twenty_percent() {
        for (attempt, nominal) in [200u64, 400, 800, 1_600, 3_200].into_iter().enumerate() {
            let attempt = u32::try_from(attempt).expect("five attempts");
            let delay = u64::try_from(backoff(attempt).as_millis()).expect("a delay in ms");
            assert!(
                (nominal * 4 / 5..=nominal * 6 / 5).contains(&delay),
                "{delay}ms is not within ±20 % of {nominal}ms"
            );
        }
    }

    #[test]
    fn solver_overload_needs_the_marker_in_the_body() {
        assert!(is_solver_overload(b"Dependency solver overloaded"));
        assert!(is_solver_overload(
            b"{\"error\":\"Dependency solver overloaded\"}"
        ));
        assert!(!is_solver_overload(b"busy"));
    }

    #[test]
    fn limit_overload_needs_the_marker_in_the_body() {
        assert!(is_limit_overload(
            b"{\"error\":[\"Server is overloaded. Retry later.\"]}"
        ));
        assert!(!is_limit_overload(b"busy"));
        assert!(!is_limit_overload(b"Dependency solver overloaded"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_limit_503_counts_as_limit_not_solver() {
        let calls = std::sync::atomic::AtomicU32::new(0);
        let (attempt, retries, solver, limit) = execute(|| {
            let call = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move {
                if call == 0 {
                    Ok(Attempt {
                        status: StatusCode::SERVICE_UNAVAILABLE,
                        body: LIMIT_OVERLOADED.to_vec(),
                    })
                } else {
                    Ok(Attempt {
                        status: StatusCode::OK,
                        body: Vec::new(),
                    })
                }
            }
        })
        .await
        .unwrap();

        assert_eq!(attempt.status, StatusCode::OK);
        assert_eq!(retries.0, 1);
        assert_eq!(solver.0, 0);
        assert_eq!(limit.0, 1);
    }
}
