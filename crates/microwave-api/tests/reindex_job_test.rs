//! Durable post-migration search reindex behavior.
mod support;

use async_trait::async_trait;
use microwave_api::reindex_job::{run_once, JobOutcome};
use microwave_api::search::{
    IndexOutcome, SearchBackend, SearchDocument, SearchError, SearchHits, SearchRequest,
};
use microwave_store::search_job::{
    SearchReindexRequest, SEARCH_REINDEX_LAST_KEY, SEARCH_REINDEX_PENDING_KEY,
};
use std::sync::Arc;

#[derive(Clone, Copy)]
enum Failure {
    None,
    Transient,
    Permanent,
}

#[derive(Clone, Copy)]
struct FakeBackend(Failure);

#[async_trait]
impl SearchBackend for FakeBackend {
    fn name(&self) -> &'static str {
        "opensearch"
    }

    async fn health_check(&self) -> Result<(), SearchError> {
        Ok(())
    }

    async fn search(&self, _request: &SearchRequest) -> Result<SearchHits, SearchError> {
        Ok(SearchHits {
            total: 0,
            ids: Vec::new(),
        })
    }

    async fn index(&self, _document: &SearchDocument) -> Result<IndexOutcome, SearchError> {
        match self.0 {
            Failure::None => Ok(IndexOutcome { acknowledged: 1 }),
            Failure::Transient => Err(SearchError::Backend {
                status: 503,
                url: "https://search.example.test/chef".into(),
            }),
            Failure::Permanent => Err(SearchError::Backend {
                status: 400,
                url: "https://search.example.test/chef".into(),
            }),
        }
    }

    async fn delete(&self, _org_id: &str, _id: &str) -> Result<(), SearchError> {
        Ok(())
    }

    async fn delete_index(&self, _org_id: &str) -> Result<(), SearchError> {
        Ok(())
    }
}

fn pending(state: &microwave_api::AppState) -> Option<String> {
    state
        .sqlite()
        .get_kv(SEARCH_REINDEX_PENDING_KEY)
        .expect("the marker read runs")
}

fn last(state: &microwave_api::AppState) -> Option<String> {
    state
        .sqlite()
        .get_kv(SEARCH_REINDEX_LAST_KEY)
        .expect("the last-id read runs")
}

async fn fixture(failure: Failure) -> (microwave_api::AppState, String) {
    let mut state = support::state_with_pivotal();
    support::add_org(&state, "acme").await;
    state.search = Arc::new(FakeBackend(failure));
    let request = SearchReindexRequest::new("import");
    state
        .sqlite()
        .set_kv(SEARCH_REINDEX_PENDING_KEY, &request.encode())
        .expect("the marker write runs");
    (state, request.id)
}

#[tokio::test]
async fn without_a_marker_the_job_is_idle() {
    let state = support::state_with_pivotal();
    assert_eq!(run_once(&state).await, JobOutcome::Idle);
}

#[tokio::test]
async fn a_successful_reindex_clears_the_marker_and_records_the_id() {
    let (state, id) = fixture(Failure::None).await;

    assert_eq!(run_once(&state).await, JobOutcome::Completed);
    assert_eq!(pending(&state), None);
    assert_eq!(last(&state).as_deref(), Some(id.as_str()));
}

#[tokio::test]
async fn a_transient_failure_keeps_the_marker_and_schedules_a_retry() {
    let (state, _) = fixture(Failure::Transient).await;

    assert!(matches!(run_once(&state).await, JobOutcome::Retry(_)));
    let value = pending(&state).expect("the marker stays");
    let request = SearchReindexRequest::decode(&value).unwrap();
    assert_eq!(request.attempts, 1);
    assert!(request.last_error.is_some());
    assert!(matches!(run_once(&state).await, JobOutcome::Retry(_)));
}

#[tokio::test]
async fn a_permanent_failure_stops_the_job() {
    let (state, _) = fixture(Failure::Permanent).await;

    assert_eq!(run_once(&state).await, JobOutcome::Failed);
    assert!(pending(&state).is_some());
    let value = pending(&state).unwrap();
    assert_eq!(SearchReindexRequest::decode(&value).unwrap().attempts, 1);
}

#[tokio::test]
async fn a_completed_request_is_not_repeated() {
    let (state, id) = fixture(Failure::None).await;
    state
        .sqlite()
        .set_kv(SEARCH_REINDEX_LAST_KEY, &id)
        .expect("the last-id write runs");

    assert_eq!(run_once(&state).await, JobOutcome::Completed);
    assert_eq!(pending(&state), None);
}
