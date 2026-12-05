//! Timing decorator for [`SearchBackend`].
//!
//! Wraps a backend so search, index, and health calls land in the search
//! histogram without every call site knowing about metrics.

use super::{IndexOutcome, SearchBackend, SearchDocument, SearchError, SearchHits, SearchRequest};
use async_trait::async_trait;
use microwave_metrics::Metrics;
use std::sync::Arc;
use std::time::Instant;

/// How a recorded backend call ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    /// The call succeeded.
    Ok,
    /// The call returned an error.
    Error,
}

impl Outcome {
    /// The outcome of `result`.
    fn of<T, E>(result: &Result<T, E>) -> Self {
        if result.is_ok() {
            Self::Ok
        } else {
            Self::Error
        }
    }

    /// The histogram label for this outcome.
    fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Error => "error",
        }
    }
}

/// Records every backend call against the search histogram.
pub struct TimedSearch {
    inner: Arc<dyn SearchBackend>,
    metrics: Arc<Metrics>,
    /// Cached from the inner backend, which reports the configured kind.
    backend: &'static str,
}

impl std::fmt::Debug for TimedSearch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TimedSearch")
            .field("backend", &self.backend)
            .finish_non_exhaustive()
    }
}

impl TimedSearch {
    /// Wrap `inner` so its calls are recorded in `metrics`.
    pub fn new(inner: Arc<dyn SearchBackend>, metrics: Arc<Metrics>) -> Self {
        let backend = inner.name();
        Self {
            inner,
            metrics,
            backend,
        }
    }

    fn record(&self, started: Instant, outcome: Outcome) {
        self.metrics
            .record_search_request(self.backend, outcome.as_str(), started.elapsed());
    }
}

#[async_trait]
impl SearchBackend for TimedSearch {
    /// The real backend name, so `/_status` keeps naming the configured one.
    fn name(&self) -> &'static str {
        self.inner.name()
    }

    async fn health_check(&self) -> Result<(), SearchError> {
        let started = Instant::now();
        let result = self.inner.health_check().await;
        self.record(started, Outcome::of(&result));
        result
    }

    async fn search(&self, request: &SearchRequest) -> Result<SearchHits, SearchError> {
        let started = Instant::now();
        let result = self.inner.search(request).await;
        self.record(started, Outcome::of(&result));
        result
    }

    async fn index(&self, document: &SearchDocument) -> Result<IndexOutcome, SearchError> {
        let started = Instant::now();
        let result = self.inner.index(document).await;
        self.record(started, Outcome::of(&result));
        result
    }

    async fn index_many(&self, documents: &[SearchDocument]) -> Result<usize, SearchError> {
        let started = Instant::now();
        let result = self.inner.index_many(documents).await;
        self.record(started, Outcome::of(&result));
        result
    }

    async fn refresh(&self) -> Result<(), SearchError> {
        let started = Instant::now();
        let result = self.inner.refresh().await;
        self.record(started, Outcome::of(&result));
        result
    }

    fn supports_purge(&self) -> bool {
        self.inner.supports_purge()
    }

    async fn delete(&self, org_id: &str, id: &str) -> Result<(), SearchError> {
        let started = Instant::now();
        let result = self.inner.delete(org_id, id).await;
        self.record(started, Outcome::of(&result));
        result
    }

    async fn delete_index(&self, org_id: &str) -> Result<(), SearchError> {
        let started = Instant::now();
        let result = self.inner.delete_index(org_id).await;
        self.record(started, Outcome::of(&result));
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::{EmbeddedSearch, IndexKind, SearchQuery};

    /// An empty store is enough: the embedded backend answers from the store.
    /// The guard stays with the caller so the directory outlives the store.
    fn store() -> (tempfile::TempDir, Arc<dyn microwave_store::MetadataStore>) {
        let dir = tempfile::tempdir().unwrap();
        let store = microwave_store::SqliteStore::open(&dir.path().join("metrics.db")).unwrap();
        (dir, Arc::new(store))
    }

    fn request() -> SearchRequest {
        SearchRequest {
            org_id: "acme".into(),
            kind: IndexKind::Node,
            query: SearchQuery::MatchAll,
            start: 0,
            rows: 10,
            actor_authz_id: None,
        }
    }

    /// A backend whose only interesting answer is an error.
    struct FailingSearch;

    #[async_trait::async_trait]
    impl SearchBackend for FailingSearch {
        fn name(&self) -> &'static str {
            "failing"
        }

        async fn search(&self, _request: &SearchRequest) -> Result<SearchHits, SearchError> {
            Err(SearchError::BadRequest)
        }

        async fn index(&self, _document: &SearchDocument) -> Result<IndexOutcome, SearchError> {
            Err(SearchError::BadRequest)
        }

        async fn delete(&self, _org_id: &str, _id: &str) -> Result<(), SearchError> {
            Err(SearchError::BadRequest)
        }

        async fn delete_index(&self, _org_id: &str) -> Result<(), SearchError> {
            Err(SearchError::BadRequest)
        }
    }

    #[tokio::test]
    async fn searches_record_backend_and_outcome() {
        let metrics = Arc::new(Metrics::new());
        let (_dir, store) = store();
        let backend = TimedSearch::new(Arc::new(EmbeddedSearch::new(store)), Arc::clone(&metrics));
        let _ = backend.search(&request()).await;
        let entry = &metrics.search_series()[0];
        assert_eq!(entry.backend, "embedded");
        assert_eq!(entry.outcome, "ok");
    }

    #[tokio::test]
    async fn a_failed_search_records_an_error_outcome() {
        let metrics = Arc::new(Metrics::new());
        let backend = TimedSearch::new(Arc::new(FailingSearch), Arc::clone(&metrics));
        let _ = backend.search(&request()).await;
        assert_eq!(metrics.search_series()[0].outcome, "error");
    }

    #[tokio::test]
    async fn health_check_reaches_the_inner_default() {
        let metrics = Arc::new(Metrics::new());
        let (_dir, store) = store();
        let backend = TimedSearch::new(Arc::new(EmbeddedSearch::new(store)), Arc::clone(&metrics));
        backend.health_check().await.unwrap();
        let entry = &metrics.search_series()[0];
        assert_eq!(entry.backend, "embedded");
        assert_eq!(entry.outcome, "ok");
    }

    #[test]
    fn name_reports_the_inner_backend() {
        let metrics = Arc::new(Metrics::new());
        let (_dir, store) = store();
        let backend = TimedSearch::new(Arc::new(EmbeddedSearch::new(store)), metrics);
        assert_eq!(backend.name(), "embedded");
        assert!(!backend.supports_purge());
    }
}
