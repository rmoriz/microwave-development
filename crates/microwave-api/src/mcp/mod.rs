//! Experimental per-organization Streamable HTTP MCP endpoint.
//!
//! The endpoint authenticates with a per-organization bearer token (or the
//! operator-managed `mcp` secret) and then delegates the JSON-RPC request to
//! `rmcp`'s streamable HTTP service. The tools themselves live in
//! `microwave-mcp`; this module owns the axum route and the request limits.

pub use microwave_mcp::{auth, context, McpApi, McpContext, McpServer};

use crate::AppState;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::header::{HeaderValue, WWW_AUTHENTICATE};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::Router;
use std::sync::Arc;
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
    let api: Arc<dyn McpApi> = Arc::new(state.clone());
    let ctx = match microwave_mcp::auth::authenticate(api, &organization, &headers).await {
        Ok(ctx) => ctx,
        Err(error) => {
            let mut response = error.into_response();
            if response.status() == StatusCode::UNAUTHORIZED {
                response
                    .headers_mut()
                    .insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
            }
            return response;
        }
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
    let service = microwave_mcp::server::service(ctx, &state.config);
    let response = service
        .oneshot(request)
        .await
        .expect("rmcp service is infallible")
        .map(Body::new);
    crate::limits::layer::hold_until_body_ends(response, vec![org_permit, principal_permit])
}
