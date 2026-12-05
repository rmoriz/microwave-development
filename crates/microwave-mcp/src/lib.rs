//! Shared context, authentication and rmcp service for the MCP surface.

pub mod api;
pub mod auth;
pub mod context;
mod cookbook_upload;
pub mod server;
mod tools;

pub use api::McpApi;
pub use context::McpContext;
pub use server::service;
pub use tools::McpServer;
