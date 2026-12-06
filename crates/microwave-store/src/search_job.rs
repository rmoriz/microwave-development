//! Durable request to rebuild the remote search index after a migration.
//!
//! Imports write a marker instead of talking to the search backend. The server
//! consumes it when it starts, retries while the backend is unavailable, and
//! records the last completed request so a restart does not repeat it.

use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

/// Key holding the pending reindex request.
pub const SEARCH_REINDEX_PENDING_KEY: &str = "search:reindex:pending";
/// Key holding the id of the last completed request.
pub const SEARCH_REINDEX_LAST_KEY: &str = "search:reindex:last";

/// One durable request to rebuild the search index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchReindexRequest {
    /// Unique id of this request. The server compares it with the last
    /// completed request before doing any work.
    pub id: String,
    /// RFC 3339 UTC timestamp of when the import asked for the rebuild.
    pub requested_at: String,
    /// Why the rebuild was requested, for logs and operators.
    pub reason: String,
    /// Attempts already made by the server.
    #[serde(default)]
    pub attempts: u32,
    /// Last retryable failure, kept for operators.
    #[serde(default)]
    pub last_error: Option<String>,
}

impl SearchReindexRequest {
    /// A fresh request for `reason`.
    #[must_use]
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            requested_at: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
            reason: reason.into(),
            attempts: 0,
            last_error: None,
        }
    }

    /// Serialize the request for the `kvpair` value.
    ///
    /// # Panics
    ///
    /// Panics only if a previous version wrote a non-serializable request;
    /// every field is a string, integer or option, so this cannot fail.
    #[must_use]
    pub fn encode(&self) -> String {
        serde_json::to_string(self).expect("search reindex request is serializable")
    }

    /// Parse a `kvpair` value.
    ///
    /// # Errors
    ///
    /// Returns the JSON error for a malformed or older marker.
    pub fn decode(value: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(value)
    }

    /// A copy with one more attempt and the latest error.
    #[must_use]
    pub fn with_failure(&self, error: impl Into<String>) -> Self {
        let mut next = self.clone();
        next.attempts = next.attempts.saturating_add(1);
        next.last_error = Some(error.into());
        next
    }
}

/// Clear the pending request, recording its id as the last completed one.
///
/// # Errors
///
/// Returns [`microwave_store::StoreError`] when the key-value store fails.
pub async fn clear_pending(store: &dyn crate::MetadataStore) -> Result<(), crate::StoreError> {
    if let Some(value) = store.get_kv(SEARCH_REINDEX_PENDING_KEY).await? {
        if let Ok(request) = SearchReindexRequest::decode(&value) {
            store.set_kv(SEARCH_REINDEX_LAST_KEY, &request.id).await?;
        }
    }
    store.remove_kv(SEARCH_REINDEX_PENDING_KEY).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::SearchReindexRequest;

    #[test]
    fn a_request_round_trips_through_the_marker_value() {
        let request = SearchReindexRequest::new("import");
        let decoded = SearchReindexRequest::decode(&request.encode()).unwrap();
        assert_eq!(decoded, request);
    }

    #[test]
    fn a_failure_increments_attempts_and_keeps_the_id() {
        let request = SearchReindexRequest::new("import");
        let failed = request.with_failure("connection refused");
        assert_eq!(failed.id, request.id);
        assert_eq!(failed.attempts, 1);
        assert_eq!(failed.last_error.as_deref(), Some("connection refused"));
    }
}
