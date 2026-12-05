//! Shared API error, authentication context and stateless validation helpers.
//!
//! This crate is the bottom of the API stack: it carries the types the HTTP
//! API, the search engine and the MCP tools all need, and it never depends on
//! application state or a router.

mod auth;
pub mod cookbook;
pub mod error;

pub use auth::{ApiVersion, AuthContext};
pub use error::{object_store_failure, ApiError};
