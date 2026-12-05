//! Forwarding and local storage for `POST /organizations/:org/data-collector`.
//!
//! The route is enabled when `data_collector['root_url']` is configured or when
//! `data_collector.store` keeps payloads locally. A request is accepted either
//! with the configured shared `x-data-collector-token` or with normal Chef
//! signed authentication. `run_converge` payloads can be stored on this server
//! and are, when forwarding is enabled, also sent verbatim to the configured
//! Automate/data collector URL with a bounded timeout.

use crate::{ApiError, AppState};
use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use std::time::Duration;
use subtle::ConstantTimeEq;

/// Upper bound for an upstream data-collector response. Automate returns short
/// acknowledgements; this prevents a misbehaving upstream from exhausting the
/// server's memory.
const MAX_RESPONSE_BYTES: usize = 1_048_576;

/// Largest accepted data-collector request body. A converged run with many
/// resources is forwarded verbatim, so the default 2 MiB cap is too small.
const MAX_REQUEST_BYTES: usize = 16 * 1_048_576;

/// The token used both to authenticate inbound requests and to authenticate
/// the forwarded request. Configuration wins, then the `data_collector.token`
/// secret populated by `microwave-ctl set-secret data_collector token`.
pub(crate) async fn configured_token(state: &AppState) -> Option<String> {
    if let Some(token) = state
        .config
        .data_collector
        .token
        .as_deref()
        .map(str::trim)
        .filter(|token| !token.is_empty())
    {
        return Some(token.to_string());
    }
    match state.store.get_secret("data_collector", "token").await {
        Ok(secret) => secret
            .map(|token| token.trim().to_string())
            .filter(|token| !token.is_empty()),
        Err(error) => {
            // Without a log this is indistinguishable from "no token
            // configured": requests get 401 and forwards carry no token.
            tracing::warn!(%error, "failed to read the data_collector token secret");
            None
        }
    }
}

/// The collector token the middleware validated for this request.
///
/// Carrying it in the request extensions keeps the forwarding handler from
/// reading the secret store a second time.
#[derive(Clone)]
pub(crate) struct CollectorToken(pub String);

/// The configured token when the request presents it, `None` otherwise.
///
/// The comparison is constant-time because the token is a bearer credential.
pub(crate) async fn validated_token(state: &AppState, headers: &HeaderMap) -> Option<String> {
    let expected = configured_token(state).await?;
    let provided = headers
        .get("x-data-collector-token")
        .and_then(|value| value.to_str().ok())?;
    bool::from(expected.as_bytes().ct_eq(provided.as_bytes())).then_some(expected)
}

/// Build the router for the data-collector forwarding endpoint, with its
/// raised body limit.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/organizations/{organization}/data-collector",
            post(forward),
        )
        // `run_converge` payloads with many resources routinely exceed axum's
        // 2 MiB default, which rejected valid reports before the handler ran.
        .layer(axum::extract::DefaultBodyLimit::max(MAX_REQUEST_BYTES))
}

async fn forward(
    State(state): State<AppState>,
    Path(organization): Path<String>,
    headers: HeaderMap,
    token: Option<axum::Extension<CollectorToken>>,
    body: Bytes,
) -> Response {
    let collector = &state.config.data_collector;
    let storing = collector.stores_locally();
    let forwarding = collector.is_configured() && collector.forwards();

    // Parsed once for both branches. A parse error stays fatal for local
    // storage only; forwarding relays the body verbatim as before. The counter
    // is recorded after the run is accepted, not when it is merely parsed.
    let prepared = crate::report_ingest::prepare_node_run(&body);
    // Kept separately for the forward-only counter: the run itself is consumed
    // by the storing branch below.
    let converge_status = match &prepared {
        Ok(Some(run)) => Some(run.status.clone()),
        _ => None,
    };

    if storing {
        let org = match state.store.find_org(&organization).await {
            Ok(Some(org)) => org,
            Ok(None) => return ApiError::not_found("not found").into_response(),
            Err(error) => {
                tracing::warn!(%error, org = %organization, "failed to resolve data collector organization");
                return ApiError::internal().into_response();
            }
        };

        match prepared {
            Ok(Some(run)) => {
                let new_run = microwave_store::NewNodeRun {
                    node_name: &run.node_name,
                    run_id: &run.run_id,
                    status: &run.status,
                    start_time: Some(&run.start_time),
                    end_time: run.end_time.as_deref(),
                    resource_count: run.resource_count,
                    updated_resource_count: run.updated_resource_count,
                    error_count: run.error_count,
                    report: &run.report,
                };
                if let Err(error) = state
                    .store
                    .store_node_run(&org.id, new_run, collector.keep_runs)
                    .await
                {
                    tracing::warn!(%error, org = %org.name, "failed to store node run");
                    return ApiError::internal().into_response();
                }
                // The resolved org name, not the raw path segment, so a case
                // variant cannot split one org into several series.
                state.metrics.record_converge(&org.name, &run.status);
            }
            Ok(None) => {}
            Err(error) => return error.into_response(),
        }
    }

    if forwarding {
        let response = forward_upstream(&state, headers, token, body).await;
        if !storing && response.status().is_success() {
            if let Some(status) = &converge_status {
                state.metrics.record_converge(&organization, status);
            }
        }
        response
    } else {
        (StatusCode::OK, axum::Json(serde_json::json!({}))).into_response()
    }
}

async fn forward_upstream(
    state: &AppState,
    headers: HeaderMap,
    token: Option<axum::Extension<CollectorToken>>,
    body: Bytes,
) -> Response {
    let Some(root_url) = state
        .config
        .data_collector
        .root_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
    else {
        return ApiError::not_found("not found").into_response();
    };

    let timeout = Duration::from_millis(state.config.data_collector.timeout.max(1));
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .cloned()
        .unwrap_or_else(|| HeaderValue::from_static("application/json"));
    let mut request = state
        .http_client
        .post(root_url)
        .timeout(timeout)
        .header(header::CONTENT_TYPE, content_type)
        // Upstream nginx always sends the auth version to the external
        // collector and replaces any client-supplied token header with the
        // server-side one when configured.
        .header("x-data-collector-auth", "version=1.0")
        .body(body);

    // The token middleware already resolved it for a token-authenticated
    // request; a signed request falls back to one lookup.
    let forwarded_token = match token {
        Some(axum::Extension(token)) => Some(token.0),
        None => configured_token(state).await,
    };
    if let Some(token) = forwarded_token {
        request = request.header("x-data-collector-token", token);
    }

    let mut upstream = match request.send().await {
        Ok(response) => response,
        Err(error) if error.is_timeout() => {
            tracing::warn!(%error, url = root_url, "data collector request timed out");
            return ApiError::gateway_timeout("data collector request timed out").into_response();
        }
        Err(error) => {
            tracing::warn!(%error, url = root_url, "data collector request failed");
            return ApiError::bad_gateway("data collector request failed").into_response();
        }
    };

    let status =
        StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut body = Vec::new();
    loop {
        match upstream.chunk().await {
            Ok(Some(chunk)) => {
                if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
                    tracing::warn!(url = root_url, "data collector response exceeded size cap");
                    return ApiError::bad_gateway("data collector response too large")
                        .into_response();
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(error) if error.is_timeout() => {
                tracing::warn!(%error, url = root_url, "data collector response timed out");
                return ApiError::gateway_timeout("data collector response timed out")
                    .into_response();
            }
            Err(error) => {
                tracing::warn!(%error, url = root_url, "failed to read data collector response");
                return ApiError::bad_gateway("failed to read data collector response")
                    .into_response();
            }
        }
    }

    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    // The redirect policy is disabled, so a 3xx is only useful with its
    // Location; ETag/Last-Modified and caching headers must survive too.
    for (name, value) in upstream.headers() {
        if crate::compliance_proxy::is_hop_by_hop_header(name) || *name == header::CONTENT_LENGTH {
            continue;
        }
        response.headers_mut().append(name, value.clone());
    }
    response
}
