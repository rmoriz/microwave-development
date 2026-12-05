//! Shared context and operations for the MCP tool surface.

pub mod api;
pub mod auth;
pub mod context;

pub use api::McpApi;
pub use context::McpContext;
