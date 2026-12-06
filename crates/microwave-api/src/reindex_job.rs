//! Durable post-migration search reindex.
//!
//! Migrations write a marker instead of talking to the search backend. This
//! module consumes it on startup, retries while a remote backend is
//! unavailable, verifies the indexed counts, and records the completed id so a
//! restart does not repeat the work.

use crate::AppState;
use microwave_search::{reindex, Purge, ReindexReport, SearchError};
use microwave_store::search_job::{
    clear_pending, SearchReindexRequest, SEARCH_REINDEX_LAST_KEY, SEARCH_REINDEX_PENDING_KEY,
};
use microwave_store::MetadataStore;
use std::time::Duration;
use tokio::task::JoinHandle;

/// Give up after this many failed attempts; the marker stays for an operator.
const MAX_ATTEMPTS: u32 = 10;
/// Longest wait between attempts.
const MAX_BACKOFF: Duration = Duration::from_hours(1);

/// What one pass over the pending marker did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the job outcomes are a closed set; callers must handle every one"
)]
pub enum JobOutcome {
    /// No pending request.
    Idle,
    /// The index was rebuilt and verified, or the request was already done.
    Completed,
    /// A retryable failure; wait before trying again.
    Retry(Duration),
    /// A permanent failure or exhausted attempts; the marker is kept.
    Failed,
}

/// Start the reindex worker for a remote search backend.
///
/// Returns `None` for the embedded backend: it reads the relational store
/// directly, so there is no external index to rebuild. Any pending marker is
/// left in place in case the deployment later switches to a remote backend.
pub fn spawn(state: AppState) -> Option<JoinHandle<()>> {
    if state.search.name() == "embedded" {
        return None;
    }
    Some(tokio::spawn(async move {
        loop {
            match run_once(&state).await {
                JobOutcome::Idle | JobOutcome::Completed | JobOutcome::Failed => break,
                JobOutcome::Retry(delay) => tokio::time::sleep(delay).await,
            }
        }
    }))
}

/// Process the pending marker once.
///
/// Exposed for tests and for a future manual wake-up path.
pub async fn run_once(state: &AppState) -> JobOutcome {
    let pending = match state.store.get_kv(SEARCH_REINDEX_PENDING_KEY).await {
        Ok(Some(value)) => value,
        Ok(None) => return JobOutcome::Idle,
        Err(error) => {
            tracing::error!(%error, "failed to read the search reindex marker");
            return JobOutcome::Failed;
        }
    };
    let request = match SearchReindexRequest::decode(&pending) {
        Ok(request) => request,
        Err(error) => {
            tracing::error!(%error, "search reindex marker is malformed");
            return JobOutcome::Failed;
        }
    };

    if let Ok(Some(last)) = state.store.get_kv(SEARCH_REINDEX_LAST_KEY).await {
        if last == request.id {
            clear_marker(state, &request.id).await;
            return JobOutcome::Completed;
        }
    }

    match reindex(&*state.search, &*state.store, None, Purge::Skipped).await {
        Ok(report) => match verify_counts(state, &report).await {
            Ok(()) => {
                tracing::info!(
                    organizations = report.organizations,
                    documents = report.acknowledged_documents,
                    "search reindex finished"
                );
                clear_marker(state, &request.id).await;
                JobOutcome::Completed
            }
            Err(message) => {
                tracing::error!(%message, "search reindex count check failed");
                record_failure(state, &request, message).await;
                JobOutcome::Failed
            }
        },
        Err(error) => {
            let message = error.to_string();
            if is_permanent(&error) || request.attempts.saturating_add(1) >= MAX_ATTEMPTS {
                tracing::error!(
                    attempts = request.attempts.saturating_add(1),
                    %message,
                    "search reindex stopped"
                );
                record_failure(state, &request, message).await;
                return JobOutcome::Failed;
            }
            let next = request.with_failure(message.clone());
            if let Err(error) = state
                .store
                .set_kv(SEARCH_REINDEX_PENDING_KEY, &next.encode())
                .await
            {
                tracing::error!(%error, "failed to update the search reindex marker");
                return JobOutcome::Failed;
            }
            let delay = backoff(next.attempts);
            tracing::warn!(
                attempt = next.attempts,
                max_attempts = MAX_ATTEMPTS,
                retry_in_seconds = delay.as_secs(),
                %message,
                "search reindex will retry"
            );
            JobOutcome::Retry(delay)
        }
    }
}

async fn clear_marker(state: &AppState, request_id: &str) {
    if let Err(error) = state
        .store
        .set_kv(SEARCH_REINDEX_LAST_KEY, request_id)
        .await
    {
        tracing::error!(%error, "failed to record the last search reindex");
    }
    if let Err(error) = state.store.remove_kv(SEARCH_REINDEX_PENDING_KEY).await {
        tracing::error!(%error, "failed to clear the search reindex marker");
    }
}

async fn record_failure(state: &AppState, request: &SearchReindexRequest, message: String) {
    let failed = request.with_failure(message);
    if let Err(error) = state
        .store
        .set_kv(SEARCH_REINDEX_PENDING_KEY, &failed.encode())
        .await
    {
        tracing::error!(%error, "failed to record the search reindex failure");
    }
}

fn backoff(attempts: u32) -> Duration {
    let exponent = attempts.saturating_sub(1).min(7);
    let seconds = 30u64.saturating_mul(1u64 << exponent);
    Duration::from_secs(seconds.min(MAX_BACKOFF.as_secs()))
}

fn is_permanent(error: &SearchError) -> bool {
    match error {
        SearchError::Configuration(_) | SearchError::BadRequest => true,
        SearchError::Backend { status, .. } => {
            (400..500).contains(status) && *status != 408 && *status != 429
        }
        _ => false,
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct StoreCounts {
    organizations: usize,
    nodes: usize,
    roles: usize,
    environments: usize,
    clients: usize,
    data_bags: usize,
    data_bag_items: usize,
}

async fn verify_counts(state: &AppState, report: &ReindexReport) -> Result<(), String> {
    let counts = store_counts(&*state.store)
        .await
        .map_err(|error| format!("count check failed: {error}"))?;
    let expected = StoreCounts {
        organizations: report.organizations,
        nodes: report.nodes,
        roles: report.roles,
        environments: report.environments,
        clients: report.clients,
        data_bags: report.data_bags,
        data_bag_items: report.data_bag_items,
    };
    if counts == expected {
        Ok(())
    } else {
        Err(format!(
            "store counts {counts:?} do not match reindex report {expected:?}"
        ))
    }
}

async fn store_counts(
    store: &dyn MetadataStore,
) -> Result<StoreCounts, microwave_store::StoreError> {
    let organizations = store.list_orgs().await?;
    let mut counts = StoreCounts {
        organizations: organizations.len(),
        ..StoreCounts::default()
    };
    for org in &organizations {
        counts.nodes += store.list_nodes(&org.id).await?.len();
        counts.roles += store.list_roles(&org.id).await?.len();
        counts.environments += store.list_environments(&org.id).await?.len();
        counts.clients += store.list_clients(&org.id).await?.len();
        let bags = store.list_data_bags(&org.id).await?;
        counts.data_bags += bags.len();
        for bag in bags {
            counts.data_bag_items += store.list_data_bag_items(&org.id, &bag.name).await?.len();
        }
    }
    Ok(counts)
}

/// Clear a pending marker after a successful manual `microwave-ctl reindex`.
///
/// # Errors
///
/// Returns the store error when the marker cannot be cleared.
pub async fn clear_after_manual_reindex(
    store: &dyn MetadataStore,
) -> Result<(), microwave_store::StoreError> {
    clear_pending(store).await
}

#[cfg(test)]
mod tests {
    use super::{backoff, is_permanent};
    use microwave_search::SearchError;
    use std::time::Duration;

    #[test]
    fn backoff_grows_and_is_capped() {
        assert_eq!(backoff(1), Duration::from_secs(30));
        assert_eq!(backoff(2), Duration::from_secs(60));
        assert_eq!(backoff(8), Duration::from_secs(3600));
        assert_eq!(backoff(20), Duration::from_secs(3600));
    }

    #[test]
    fn client_errors_are_permanent_but_rate_limits_are_not() {
        assert!(is_permanent(&SearchError::BadRequest));
        assert!(is_permanent(&SearchError::Configuration("bad".into())));
        assert!(is_permanent(&SearchError::Backend {
            status: 404,
            url: "u".into()
        }));
        assert!(!is_permanent(&SearchError::Backend {
            status: 429,
            url: "u".into()
        }));
        assert!(!is_permanent(&SearchError::Backend {
            status: 503,
            url: "u".into()
        }));
    }
}
