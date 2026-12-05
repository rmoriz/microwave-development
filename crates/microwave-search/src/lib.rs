//! Chef search query parsing, document expansion and pluggable backends.
//!
//! The crate is deliberately stateless: callers pass the metadata store and
//! the selected [`SearchBackend`], so the HTTP layer can keep application
//! state to itself.

pub mod backend;
pub mod expand;
pub mod index;
pub mod opensearch;
pub mod query;
pub mod reindex;
pub mod timed;

pub use backend::{
    build_search_backend, EmbeddedSearch, IndexKind, IndexOutcome, SearchBackend, SearchDocument,
    SearchError, SearchHits, SearchRequest,
};
pub use opensearch::{OpenSearchBackend, SearchProvider};
pub use query::Query as SearchQuery;
pub use reindex::{reindex, Purge, ReindexReport};
pub use timed::TimedSearch;

use microwave_api_types::ApiError;

impl From<SearchError> for ApiError {
    fn from(error: SearchError) -> Self {
        match error {
            SearchError::BadRequest => Self::bad_request("invalid query"),
            other => {
                tracing::error!(error = %other, "search backend error");
                Self::internal()
            }
        }
    }
}
