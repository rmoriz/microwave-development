//! Experimental per-organization Streamable HTTP MCP endpoint.
//!
//! The endpoint authenticates with a per-organization bearer token (or the
//! operator-managed `mcp` secret) and then delegates the JSON-RPC request to
//! `rmcp`'s streamable HTTP service.

pub mod auth;
pub mod context;
pub mod cookbook_upload;
pub mod tools;

use crate::AppState;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::any;
use axum::Router;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use std::sync::Arc;
use tools::McpServer;
use tower::ServiceExt;

/// Build the router for the organization MCP endpoint.
pub fn routes() -> Router<AppState> {
    Router::new().route("/organizations/{organization}/mcp", any(handle))
}

async fn handle(
    State(state): State<AppState>,
    Path(organization): Path<String>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Response {
    let ctx = match auth::authenticate(&state, &organization, &headers).await {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };
    // Org and principal stay bounded even on the MCP surface. The permits are
    // moved into the response body below, so they cover the whole call and not
    // just the time until the head exists.
    let log = crate::limits::layer::RejectionLog::of(&request);
    let (org_permit, principal_permit) = match crate::limits::layer::check_org_principal(
        &state,
        &log,
        Some(&ctx.org),
        &ctx.principal,
    )
    .await
    {
        Ok(permits) => permits,
        Err(response) => return response,
    };
    let config = server_config(&state);
    let service: StreamableHttpService<McpServer, LocalSessionManager> = StreamableHttpService::new(
        move || Ok(McpServer::new(ctx.clone())),
        Arc::default(),
        config,
    );
    let response = service
        .oneshot(request)
        .await
        .expect("rmcp service is infallible")
        .map(Body::new);
    crate::limits::layer::hold_until_body_ends(response, vec![org_permit, principal_permit])
}

fn server_config(state: &AppState) -> StreamableHttpServerConfig {
    let mut config = StreamableHttpServerConfig::default()
        .with_json_response(true)
        .with_legacy_session_mode(false)
        .with_sse_keep_alive(None)
        .with_max_request_body_bytes(
            state.config.mcp.max_upload_bytes.saturating_mul(4) / 3 + 1024 * 1024,
        );

    let hosts = state
        .config
        .mcp
        .effective_allowed_hosts(state.config.server.public_url.as_deref());
    if !hosts.is_empty() {
        config = config.with_allowed_hosts(hosts);
    }
    if !state.config.mcp.allowed_origins.is_empty() {
        config = config.with_allowed_origins(state.config.mcp.allowed_origins.clone());
    }
    config
}
