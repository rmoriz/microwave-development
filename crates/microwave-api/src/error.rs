//! Re-exports the shared API error type.
//!
//! The type lives in `microwave-api-types` so the search engine and the MCP
//! tools can use it without depending on the full HTTP API crate.
pub(crate) use microwave_api_types::object_store_failure;
pub use microwave_api_types::ApiError;

/// Temporary bridge until `From<SearchError>` moves with the search crate.
pub(crate) fn search_error_to_api(error: crate::search::SearchError) -> ApiError {
    match error {
        crate::search::SearchError::BadRequest => ApiError::bad_request("invalid query"),
        other => {
            tracing::error!(error = %other, "search backend error");
            ApiError::internal()
        }
    }
}
