//! Build the rmcp streamable HTTP service for one authenticated call.
use crate::context::McpContext;
use crate::tools::McpServer;
use microwave_config::Config;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use std::sync::Arc;

/// Build the service that serves one authenticated MCP call.
pub fn service(
    ctx: McpContext,
    config: &Config,
) -> StreamableHttpService<McpServer, LocalSessionManager> {
    StreamableHttpService::new(
        move || Ok(McpServer::new(ctx.clone())),
        Arc::default(),
        server_config(config),
    )
}

fn server_config(config: &Config) -> StreamableHttpServerConfig {
    let mut server = StreamableHttpServerConfig::default()
        .with_json_response(true)
        .with_legacy_session_mode(false)
        .with_sse_keep_alive(None)
        .with_max_request_body_bytes(
            config.mcp.max_upload_bytes.saturating_mul(4) / 3 + 1024 * 1024,
        );

    let hosts = config
        .mcp
        .effective_allowed_hosts(config.server.public_url.as_deref());
    if !hosts.is_empty() {
        server = server.with_allowed_hosts(hosts);
    }
    if !config.mcp.allowed_origins.is_empty() {
        server = server.with_allowed_origins(config.mcp.allowed_origins.clone());
    }
    server
}
