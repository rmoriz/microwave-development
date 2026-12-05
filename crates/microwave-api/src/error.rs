//! Re-exports the shared API error type.
//!
//! The type lives in `microwave-api-types` so the search engine and the MCP
//! tools can use it without depending on the full HTTP API crate.
pub(crate) use microwave_api_types::object_store_failure;
pub use microwave_api_types::ApiError;
