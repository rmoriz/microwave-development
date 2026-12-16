//! HTTP API for Microwave Server.

pub mod acls;
pub mod actions;
pub mod bookshelf;
pub mod chef_json;
pub mod clients;
pub mod compliance_proxy;
pub mod containers;
pub mod converge_stream;
pub mod cookbook_artifacts;
mod cookbook_scan;
pub mod cookbooks;
pub mod data_bags;
pub mod data_collector;
pub mod depsolver;
pub mod environments;
pub mod error;
pub mod groups;
pub mod health;
pub mod helpers;
pub mod internal_api;
pub mod keys;
pub mod landing;
pub mod limits;
pub mod mcp;
mod mcp_api;
pub mod membership;
pub mod middleware;
pub mod nodes;
pub mod organizations;
pub mod policies;
pub mod reindex_job;
mod report_ingest;
pub mod required_recipe;
pub mod roles;
pub mod sandboxes;
pub mod search;
pub mod state;
pub mod users;

use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use microwave_config::OtelConfig;
use microwave_crypto::KeygenStatus;
use microwave_metrics::{
    DependencyState, HistogramSeries, HttpSeries, KeygenGauges, LATENCY_BUCKETS_SECONDS,
};
use microwave_store::PoolStats;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fmt::Write as _;
use subtle::ConstantTimeEq;

pub use error::ApiError;
pub use microwave_metrics::{Metrics, MetricsSnapshot};
pub use microwave_oauth as oauth;
pub use state::{ApiVersion, AppState, AuthContext, StateError};

/// Build the complete HTTP router, including the middleware stack and the
/// outer router that normalizes trailing slashes and `Allow` headers.
pub fn router(state: AppState) -> Router {
    let inner = Router::new()
        .route("/_status", get(status))
        .route("/_stats", get(stats))
        // The landing assets are mounted inside, next to the auth middleware
        // rather than on the outer router, so they match the trailing-slash
        // normalization that runs in front of this router. They pass the
        // middleware through unauthenticated (see `authenticate_request`).
        // The bare `/css` and `/fonts` spellings (what `/css/` normalizes to)
        // answer 404 with the header block instead of the JSON API fallback.
        // The catch-all routes do the same for nested names, so only the
        // embedded names resolve and everything else keeps the static answer.
        // An unsupported method on a static path is a plain-text 405 with the
        // header block, not the JSON API answer.
        .route(
            "/index.html",
            get(|| async { landing::page() }).fallback(|| async { landing::method_not_allowed() }),
        )
        .route(
            "/favicon.svg",
            get(|| async { landing::favicon() })
                .fallback(|| async { landing::method_not_allowed() }),
        )
        .route(
            "/css",
            get(|| async { landing::not_found() })
                .fallback(|| async { landing::method_not_allowed() }),
        )
        .route(
            "/css/{*file}",
            get(stylesheet_handler).fallback(|| async { landing::method_not_allowed() }),
        )
        .route(
            "/fonts",
            get(|| async { landing::not_found() })
                .fallback(|| async { landing::method_not_allowed() }),
        )
        .route(
            "/fonts/{*file}",
            get(font_handler).fallback(|| async { landing::method_not_allowed() }),
        )
        // `/version` is answered by nginx upstream. The outer router owns the
        // exact spelling; this copy lets `/version/` reach the handler after
        // the trailing slash has been normalized away.
        .route("/version", get(version))
        .route("/server_api_version", get(server_api_version))
        .route("/license", get(license))
        .merge(users::routes())
        .merge(acls::routes())
        .merge(organizations::routes())
        .merge(membership::routes())
        .merge(clients::routes())
        .merge(groups::routes())
        .merge(containers::routes())
        .merge(keys::routes())
        .merge(nodes::routes())
        .merge(policies::routes())
        .merge(environments::routes())
        .merge(roles::routes())
        .merge(data_bags::routes())
        .merge(search::routes())
        .merge(bookshelf::routes(state.clone()))
        .merge(sandboxes::routes())
        .merge(cookbooks::routes())
        .merge(cookbook_artifacts::routes())
        .merge(depsolver::routes())
        .merge(internal_api::routes())
        .merge(oauth::routes());

    let inner = merge_optional_routes(inner, &state);

    let request_state = state.clone();
    let limits_state = state.clone();
    let inner = inner
        .fallback(not_found)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            middleware::authenticate,
        ))
        // Captures the matched route template for the request histogram. It
        // wraps `authenticate` (later layers wrap earlier ones), so the `401`
        // that auth answers without reaching a handler still carries its
        // template.
        .layer(axum::middleware::from_fn(middleware::record_route))
        // HTTP/2 carries the request authority in the URI rather than a
        // `Host` header. Normalize it before handlers generate absolute URLs.
        .layer(axum::middleware::from_fn(middleware::ensure_host_header))
        .with_state(state);

    // Axum adds the `Allow` header for method-not-allowed responses in its
    // top-level `RouteFuture`, after all route middleware has run. Wrapping the
    // whole router lets us rewrite it to the upstream spacing and drop `HEAD`.
    //
    // `/version` is served by nginx upstream, outside erchef authentication,
    // so it is mounted on the outer router and bypasses the signed-request
    // middleware (see `chef_http_lb_common`'s unauthenticated `location
    // /version`).
    Router::new()
        .route("/version", get(version))
        .fallback_service(tower::service_fn(move |mut request| {
            let inner = inner.clone();
            async move {
                middleware::normalize_trailing_slash(&mut request);
                let mut response = match tower::ServiceExt::oneshot(inner, request).await {
                    Ok(response) => response,
                    Err(error) => match error {},
                };
                middleware::normalize_allow_header(&mut response);
                Ok::<_, std::convert::Infallible>(response)
            }
        }))
        // Compression sits inside the request context so the access log also
        // covers the encoding work, but both wrap `/version` and the fallback.
        .layer(axum::middleware::from_fn(middleware::compress_response))
        .layer(axum::middleware::from_fn_with_state(
            limits_state,
            limits::admission,
        ))
        .layer(axum::middleware::from_fn_with_state(
            request_state,
            middleware::observe_request,
        ))
}

/// Merge the optional API surfaces; when disabled they stay absent from the
/// router so the fallback produces upstream's 404 for every method.
fn merge_optional_routes(mut inner: Router<AppState>, state: &AppState) -> Router<AppState> {
    if state.config.data_collector.is_enabled() {
        inner = inner.merge(data_collector::routes());
    }
    if state.config.converge_stream.enabled {
        inner = inner.merge(converge_stream::routes());
    }
    if state.config.compliance_proxy.is_configured() {
        inner = inner.merge(compliance_proxy::routes());
    }
    if state.config.required_recipe.enabled {
        inner = inner.merge(required_recipe::routes());
    }
    if state.config.mcp.enabled {
        inner = inner.merge(mcp::routes());
    }
    inner
}

async fn stylesheet_handler(Path(file): Path<String>) -> Response {
    landing::stylesheet(&file).unwrap_or_else(landing::not_found)
}

async fn font_handler(Path(file): Path<String>) -> Response {
    landing::font(&file).unwrap_or_else(landing::not_found)
}

async fn status(State(state): State<AppState>) -> (StatusCode, Json<Value>) {
    let keygen = state.keygen.status();
    let dependencies = state
        .health
        .snapshot(&state.store, &state.search, &state.object_store)
        .await;
    let healthy = dependencies.healthy();
    // Upstream `chef_wm_status` halts with HTTP 500 when any dependency probe
    // fails while still returning the same JSON document. Healthy responses
    // stay 200.
    let status = if healthy {
        StatusCode::OK
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    };
    (
        status,
        Json(json!({
            "status": if healthy { "pong" } else { "fail" },
            "upstreams": dependencies.upstreams(),
            "upstream_details": dependencies.details(),
            "keygen": keygen_json(&keygen),
            "indexing": { "mode": state.search.name() }
        })),
    )
}

#[derive(serde::Deserialize)]
struct StatsQuery {
    format: Option<String>,
}

/// The `keygen` document shared by `/_status` and `/_stats`.
fn keygen_json(status: &KeygenStatus) -> Value {
    json!({
        "status": if status.worker_healthy { "ok" } else { "degraded" },
        "cached": status.cached,
        "capacity": status.capacity,
        "workers": status.workers,
        "worker_healthy": status.worker_healthy,
        "worker_failures": status.worker_failures,
        "warm_up_failures": status.warm_up_failures,
        "generated_on_demand": status.generated_on_demand,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatsFormat {
    Json,
    Text,
}

async fn stats(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<StatsQuery>,
) -> Result<Response, ApiError> {
    // Upstream nginx guards `/_stats` with HTTP Basic auth (`auth_basic
    // "Chef Server Admin Stats"`) while `/_status` stays public. The check runs
    // before content negotiation so unauthenticated callers learn nothing about
    // the requested representation.
    if !stats_authorized(&state, &headers) {
        return Ok(stats_unauthorized());
    }

    // Mirrors `chef_wm_stats`: `format=json` serves JSON, `format=text` serves
    // the Prometheus text exposition, and no `format` negotiates on `Accept`.
    // `format=prometheus` is Microwave's existing alias for the same text form.
    // Upstream advertises no content type for any other value, which surfaces
    // as HTTP 406 Not Acceptable.
    let format = match query.format.as_deref() {
        Some("json") => StatsFormat::Json,
        Some("text" | "prometheus") => StatsFormat::Text,
        Some(_) => return Err(stats_not_acceptable()),
        None => {
            if headers
                .get(header::ACCEPT)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.contains("text/plain"))
            {
                StatsFormat::Text
            } else {
                StatsFormat::Json
            }
        }
    };

    let pool = state.store.pool_stats().await;
    let maintenance = state
        .store
        .maintenance_enabled()
        .await
        .map_err(ApiError::from)?;
    let node_count = state.store.count_nodes().await.map_err(ApiError::from)?;
    let keygen = state.keygen.status();
    let dependencies: Vec<DependencyState> = state
        .dependency_states()
        .await
        .into_iter()
        .map(|(name, up)| DependencyState { name, up })
        .collect();

    // Publish the fresh values before rendering: the text view, the JSON view
    // and the OTLP callbacks then read one set of numbers per scrape.
    state.metrics.set_maintenance(maintenance);
    state.metrics.set_nodes(node_count);
    state
        .metrics
        .set_pool(pool.map(|pool| microwave_metrics::PoolGauges {
            idle: pool.idle,
            in_use: pool.in_use,
            max: pool.max,
        }));
    state.metrics.set_keygen(KeygenGauges {
        cached: keygen.cached,
        capacity: keygen.capacity,
        workers: keygen.workers,
        worker_failures: keygen.worker_failures,
        warm_up_failures: keygen.warm_up_failures,
        generated_on_demand: keygen.generated_on_demand,
        worker_healthy: keygen.worker_healthy,
    });
    state.metrics.set_dependencies(dependencies);

    let snapshot = state.metrics.snapshot();
    let node_count = state.metrics.nodes();
    let pool = state.metrics.pool().map(|pool| PoolStats {
        idle: pool.idle,
        in_use: pool.in_use,
        max: pool.max,
    });

    if format == StatsFormat::Text {
        return Ok((
            [(
                axum::http::header::CONTENT_TYPE,
                "text/plain; version=0.0.4; charset=utf-8",
            )],
            stats_text(&state, &snapshot),
        )
            .into_response());
    }

    Ok(Json(stats_json(
        &state.metrics,
        &state.config.otel,
        &snapshot,
        node_count,
        pool,
        &keygen,
    ))
    .into_response())
}

/// Render the `format=text` body of `/_stats`: the Prometheus text exposition.
///
/// The maintenance flag, node count and pool gauges are read back from the
/// registry that [`stats`] has just refreshed, so one scrape reports one set of
/// numbers.
fn stats_text(state: &AppState, snapshot: &MetricsSnapshot) -> String {
    let maintenance = state.metrics.maintenance();
    let node_count = state.metrics.nodes();
    let pool = state.metrics.pool().map(|pool| PoolStats {
        idle: pool.idle,
        in_use: pool.in_use,
        max: pool.max,
    });

    let mut body = String::new();
    body.push_str(
        "# HELP microwave_server_requests_total Total HTTP requests received.\n\
         # TYPE microwave_server_requests_total counter\n",
    );
    let _ = writeln!(
        body,
        "microwave_server_requests_total {}",
        snapshot.total_requests
    );
    body.push_str(
        "# HELP microwave_server_responses_total HTTP responses by status class.\n\
         # TYPE microwave_server_responses_total counter\n",
    );
    let _ = writeln!(
        body,
        "microwave_server_responses_total{{class=\"2xx\"}} {}",
        snapshot.responses_2xx
    );
    let _ = writeln!(
        body,
        "microwave_server_responses_total{{class=\"4xx\"}} {}",
        snapshot.responses_4xx
    );
    let _ = writeln!(
        body,
        "microwave_server_responses_total{{class=\"5xx\"}} {}",
        snapshot.responses_5xx
    );
    body.push_str(
        "# HELP microwave_server_authentication_failures_total Requests rejected with 401.\n\
         # TYPE microwave_server_authentication_failures_total counter\n",
    );
    let _ = writeln!(
        body,
        "microwave_server_authentication_failures_total {}",
        snapshot.authentication_failures
    );
    body.push_str(
        "# HELP microwave_server_uptime_seconds Seconds since process start.\n\
         # TYPE microwave_server_uptime_seconds gauge\n",
    );
    let _ = writeln!(
        body,
        "microwave_server_uptime_seconds {}",
        snapshot.uptime_seconds
    );
    body.push_str(
        "# HELP microwave_server_maintenance Maintenance mode enabled (1) or disabled (0).\n\
         # TYPE microwave_server_maintenance gauge\n",
    );
    let _ = writeln!(
        body,
        "microwave_server_maintenance {}",
        u8::from(maintenance)
    );
    body.push_str(
        "# HELP microwave_server_nodes Number of nodes in the metadata store.\n\
         # TYPE microwave_server_nodes gauge\n",
    );
    let _ = writeln!(body, "microwave_server_nodes {node_count}");
    push_limit_metrics(&mut body, &state.metrics);
    push_http_histograms(&mut body, state.metrics.http_series());
    push_build_info(&mut body, state.search.name());
    push_dependency_gauges(&mut body, &state.metrics.dependencies());
    push_keygen_gauges(&mut body, &state.metrics.keygen());
    push_pool_gauges(&mut body, pool);
    body
}

/// Escape a label value for the Prometheus text exposition.
fn escape_label(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

/// Render one label set for the request histogram, in the fixed order route,
/// method, org, status. `le` is appended by the caller.
fn http_labels(entry: &HttpSeries) -> String {
    format!(
        "route=\"{}\",method=\"{}\",org=\"{}\",status=\"{}\"",
        escape_label(&entry.route),
        escape_label(&entry.method),
        escape_label(&entry.org),
        entry.status
    )
}

/// Merge series that render the same label set, so every label set is printed
/// exactly once even if the registry ever hands out a duplicate.
fn collapse_http_series(series: Vec<HttpSeries>) -> Vec<(String, HttpSeries)> {
    let mut positions: HashMap<String, usize> = HashMap::new();
    let mut merged: Vec<(String, HttpSeries)> = Vec::new();
    for entry in series {
        let labels = http_labels(&entry);
        if let Some(&position) = positions.get(&labels) {
            let existing = &mut merged[position].1;
            existing.count += entry.count;
            existing.sum += entry.sum;
            // A short bucket vector must not lose slots to the zip.
            existing
                .buckets
                .resize(LATENCY_BUCKETS_SECONDS.len() + 1, 0);
            for (slot, count) in existing.buckets.iter_mut().zip(entry.buckets) {
                *slot += count;
            }
        } else {
            positions.insert(labels.clone(), merged.len());
            merged.push((labels, entry));
        }
    }
    merged
}

const REQUEST_DURATION: &str = "microwave_server_request_duration_seconds";

/// Append the request-limit counters and in-flight gauge.
fn push_limit_metrics(body: &mut String, metrics: &Metrics) {
    body.push_str(
        "# HELP microwave_server_limits_total Request limit decisions.\n\
         # TYPE microwave_server_limits_total counter\n",
    );
    for entry in metrics.limit_series() {
        let _ = writeln!(
            body,
            "microwave_server_limits_total{{scope=\"{}\",org=\"{}\",outcome=\"{}\"}} {}",
            escape_label(&entry.scope),
            escape_label(&entry.org),
            escape_label(&entry.outcome),
            entry.count
        );
    }
    body.push_str(
        "# HELP microwave_server_limits_in_flight Requests holding a limit slot.\n\
         # TYPE microwave_server_limits_in_flight gauge\n",
    );
    for (scope, value) in metrics.limits_in_flight() {
        let _ = writeln!(
            body,
            "microwave_server_limits_in_flight{{scope=\"{}\"}} {value}",
            escape_label(scope)
        );
    }
}

/// Append the request duration histogram, one `_bucket`/`_sum`/`_count` group
/// per label set, with `le` last and `+Inf` before `_sum`.
fn push_http_histograms(body: &mut String, series: Vec<HttpSeries>) {
    body.push_str(
        "# HELP microwave_server_request_duration_seconds HTTP request duration in seconds.\n\
         # TYPE microwave_server_request_duration_seconds histogram\n",
    );
    for (labels, entry) in collapse_http_series(series) {
        let buckets = entry.bucket_counts();
        debug_assert_eq!(
            buckets.len(),
            LATENCY_BUCKETS_SECONDS.len() + 1,
            "a histogram series carries one count per boundary plus `+Inf`"
        );
        for (index, bound) in LATENCY_BUCKETS_SECONDS.iter().enumerate() {
            let _ = writeln!(
                body,
                "{REQUEST_DURATION}_bucket{{{labels},le=\"{bound}\"}} {}",
                buckets.get(index).copied().unwrap_or_default()
            );
        }
        let _ = writeln!(
            body,
            "{REQUEST_DURATION}_bucket{{{labels},le=\"+Inf\"}} {}",
            buckets
                .get(LATENCY_BUCKETS_SECONDS.len())
                .copied()
                .unwrap_or_default()
        );
        let _ = writeln!(body, "{REQUEST_DURATION}_sum{{{labels}}} {}", entry.sum());
        let _ = writeln!(
            body,
            "{REQUEST_DURATION}_count{{{labels}}} {}",
            entry.count()
        );
    }
}

/// Append the `build_info` gauge, which is always 1 and carries the version and
/// the active indexing mode.
fn push_build_info(body: &mut String, indexing_mode: &str) {
    body.push_str(
        "# HELP microwave_server_build_info Build information.\n\
         # TYPE microwave_server_build_info gauge\n",
    );
    let _ = writeln!(
        body,
        "microwave_server_build_info{{service_version=\"{}\",indexing_mode=\"{}\"}} 1",
        env!("CARGO_PKG_VERSION"),
        escape_label(indexing_mode)
    );
}

/// Append one `dependency_up` sample per dependency probe. The raw probe name
/// stays the `dependency` label; `state` mirrors it as `up`/`down`.
fn push_dependency_gauges(body: &mut String, dependencies: &[DependencyState]) {
    body.push_str(
        "# HELP microwave_server_dependency_up Dependency probes, 1 when up.\n\
         # TYPE microwave_server_dependency_up gauge\n",
    );
    for probe in dependencies {
        let _ = writeln!(
            body,
            "microwave_server_dependency_up{{dependency=\"{}\",state=\"{}\"}} {}",
            escape_label(probe.name),
            if probe.up { "up" } else { "down" },
            u8::from(probe.up)
        );
    }
}

/// Append the keygen cache gauges.
fn push_keygen_gauges(body: &mut String, keygen: &KeygenGauges) {
    for (name, help, value) in [
        (
            "capacity",
            "Configured maximum cached keypairs.",
            u64::try_from(keygen.capacity).expect("a usize fits into a u64"),
        ),
        (
            "cached",
            "Keypairs waiting in the cache.",
            u64::try_from(keygen.cached).expect("a usize fits into a u64"),
        ),
        (
            "workers",
            "Background keygen workers that started.",
            u64::try_from(keygen.workers).expect("a usize fits into a u64"),
        ),
        (
            "worker_failures",
            "Cumulative background keygen failures.",
            keygen.worker_failures,
        ),
        (
            "warm_up_failures",
            "Cumulative keygen warm-up failures.",
            keygen.warm_up_failures,
        ),
        (
            "generated_on_demand",
            "Keypairs generated on demand.",
            keygen.generated_on_demand,
        ),
        (
            "worker_healthy",
            "Keygen worker healthy (1) or not (0).",
            u64::from(keygen.worker_healthy),
        ),
    ] {
        let _ = write!(
            body,
            "# HELP microwave_server_keygen_{name} {help}\n\
             # TYPE microwave_server_keygen_{name} gauge\n\
             microwave_server_keygen_{name} {value}\n"
        );
    }
}

/// Append the PostgreSQL pool gauges to a Prometheus text exposition body, if
/// the backend has a pool.
fn push_pool_gauges(body: &mut String, pool: Option<PoolStats>) {
    let Some(pool) = pool else {
        return;
    };
    body.push_str(
        "# HELP microwave_server_db_pool_connections Database pool connections by state.\n\
         # TYPE microwave_server_db_pool_connections gauge\n",
    );
    let _ = writeln!(
        body,
        "microwave_server_db_pool_connections{{state=\"idle\"}} {}",
        pool.idle
    );
    let _ = writeln!(
        body,
        "microwave_server_db_pool_connections{{state=\"in_use\"}} {}",
        pool.in_use
    );
    body.push_str(
        "# HELP microwave_server_db_pool_connections_max Configured pool size.\n\
         # TYPE microwave_server_db_pool_connections_max gauge\n",
    );
    let _ = writeln!(
        body,
        "microwave_server_db_pool_connections_max {}",
        pool.max
    );
}

/// Render the pool gauges as the JSON `db_pool` document, if the backend has a
/// pool.
fn pool_gauges_json(pool: Option<PoolStats>) -> Option<Value> {
    pool.map(|pool| {
        json!({
            "idle": pool.idle,
            "in_use": pool.in_use,
            "max": pool.max,
        })
    })
}

/// The stable `/_stats` key for a dependency probe, if the probe maps onto one.
fn upstream_key(probe: &str) -> Option<&'static str> {
    match probe {
        "chef_sql" => Some("database"),
        "chef_index" | "chef_opensearch" | "chef_elasticsearch" => Some("search"),
        "bookshelf" => Some("bookshelf"),
        _ => None,
    }
}

/// The stable `upstreams` document: one key per dependency class, with the
/// probe status (`pong`/`fail`) as value and `"unknown"` when no probe ran.
fn upstreams_json(dependencies: &[DependencyState]) -> Map<String, Value> {
    ["database", "search", "bookshelf"]
        .into_iter()
        .map(|key| {
            let status = dependencies
                .iter()
                .find(|probe| upstream_key(probe.name) == Some(key))
                .map_or("unknown", |probe| if probe.up { "pong" } else { "fail" });
            (key.to_string(), json!(status))
        })
        .collect()
}

/// The endpoint as it may be printed: the `user:pass@` userinfo is dropped.
///
/// The authority ends at the first of `/`, `?` or `#`, so an `@` inside the
/// query does not get mistaken for userinfo.
fn endpoint_without_credentials(endpoint: &str) -> String {
    let Some((scheme, rest)) = endpoint.split_once("://") else {
        return endpoint.to_string();
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let Some(at) = rest[..authority_end].rfind('@') else {
        return endpoint.to_string();
    };
    format!("{scheme}://{}", &rest[at + 1..])
}

/// Build the `/_stats` JSON document, with `db_pool` only when the backend has
/// a pool.
///
/// The maintenance flag is read from `metrics`, where the caller has just
/// published the value from the store.
fn stats_json(
    metrics: &Metrics,
    otel: &OtelConfig,
    snapshot: &MetricsSnapshot,
    node_count: u64,
    pool: Option<PoolStats>,
    keygen: &KeygenStatus,
) -> Value {
    let limits_in_flight: Map<String, Value> = metrics
        .limits_in_flight()
        .into_iter()
        .map(|(scope, value)| (scope.to_string(), json!(value)))
        .collect();
    let limit_totals: Vec<Value> = metrics
        .limit_series()
        .into_iter()
        .map(|entry| {
            json!({
                "scope": entry.scope,
                "org": entry.org,
                "outcome": entry.outcome,
                "count": entry.count,
            })
        })
        .collect();
    let mut body = json!({
        "uptime_seconds": snapshot.uptime_seconds,
        "requests": {
            "total": snapshot.total_requests,
            "responses": {
                "2xx": snapshot.responses_2xx,
                "4xx": snapshot.responses_4xx,
                "5xx": snapshot.responses_5xx,
            },
            "authentication_failures": snapshot.authentication_failures,
        },
        "maintenance": metrics.maintenance(),
        "nodes": node_count,
        "otel": {
            "enabled": otel.enabled,
            // `null` while export is off, even if an endpoint is configured.
            "endpoint": match (otel.enabled, otel.endpoint.as_deref()) {
                (true, Some(endpoint)) => json!(endpoint_without_credentials(endpoint)),
                _ => Value::Null,
            },
            "last_export_error": metrics.export_error(),
        },
        "keygen": keygen_json(keygen),
        "limits": {
            "in_flight": limits_in_flight,
            "totals": limit_totals,
        },
        "upstreams": upstreams_json(&metrics.dependencies()),
    });
    if let Some(db_pool) = pool_gauges_json(pool) {
        body["db_pool"] = db_pool;
    }
    body
}

fn stats_not_acceptable() -> ApiError {
    ApiError::not_acceptable()
}

/// Validate the optional Basic credentials configured for `/_stats`.
///
/// Returns `true` when authentication is disabled. Comparisons are
/// constant-time so malformed credentials do not leak the expected secret.
fn stats_authorized(state: &AppState, headers: &HeaderMap) -> bool {
    let Some((expected_username, expected_password)) = state.config.stats.credentials() else {
        return true;
    };
    let Some(value) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let Some((scheme, encoded)) = value.split_once(' ') else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("basic") {
        return false;
    }
    let Ok(decoded) = STANDARD.decode(encoded.trim()) else {
        return false;
    };
    let Ok(decoded) = String::from_utf8(decoded) else {
        return false;
    };
    let Some((username, password)) = decoded.split_once(':') else {
        return false;
    };
    bool::from(expected_username.as_bytes().ct_eq(username.as_bytes()))
        && bool::from(expected_password.as_bytes().ct_eq(password.as_bytes()))
}

fn stats_unauthorized() -> Response {
    let mut response = (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": ["Unauthorized"] })),
    )
        .into_response();
    response.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static("Basic realm=\"Chef-Server\""),
    );
    response
}

/// Version manifest served at `GET /version`.
///
/// Upstream nginx serves `version-manifest.txt` as plain text on the load
/// balancer (outside erchef authentication). Microwave emits the same
/// `Key: value` shape with its own package version so operators and tooling get
/// a stable, machine-readable version string.
async fn version() -> Response {
    let version = env!("CARGO_PKG_VERSION");
    let manifest = format!(
        "Package: microwave-server/{version}\n\
         Habitat: microwave-server/{version}\n\
         Member: microwave-server\n"
    );
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        )],
        manifest,
    )
        .into_response()
}

async fn server_api_version() -> Json<Value> {
    Json(json!({
        "min_api_version": middleware::MIN_API_VERSION,
        "max_api_version": middleware::MAX_API_VERSION
    }))
}

async fn license(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let node_license = state.config.license.node_license;
    let node_count = state.store.count_nodes().await.map_err(ApiError::from)?;
    Ok(Json(json!({
        "limit_exceeded": node_count > node_license,
        "node_license": node_license,
        "node_count": node_count,
        "upgrade_url": state.config.license.upgrade_url
    })))
}

async fn not_found() -> ApiError {
    ApiError::not_found("not found")
}

#[cfg(test)]
mod tests {
    use super::*;

    const POOL: PoolStats = PoolStats {
        idle: 1,
        in_use: 2,
        max: 3,
    };

    fn snapshot() -> MetricsSnapshot {
        Metrics::new().snapshot()
    }

    fn keygen() -> KeygenStatus {
        KeygenStatus {
            cached: 1,
            capacity: 2,
            workers: 3,
            worker_healthy: true,
            worker_failures: 4,
            warm_up_failures: 5,
            generated_on_demand: 6,
        }
    }

    #[test]
    fn keygen_json_keeps_the_shared_shape() {
        let body = keygen_json(&keygen());
        assert_eq!(body["status"], "ok");
        assert_eq!(body["cached"], 1);
        assert_eq!(body["capacity"], 2);
        assert_eq!(body["workers"], 3);
        assert_eq!(body["worker_healthy"], true);
        assert_eq!(body["worker_failures"], 4);
        assert_eq!(body["warm_up_failures"], 5);
        assert_eq!(body["generated_on_demand"], 6);

        let degraded = KeygenStatus {
            worker_healthy: false,
            ..keygen()
        };
        assert_eq!(keygen_json(&degraded)["status"], "degraded");
    }

    #[test]
    fn pool_gauges_keep_their_shape_and_order() {
        let mut body = String::new();
        push_pool_gauges(&mut body, Some(POOL));

        let idle = body
            .find("microwave_server_db_pool_connections{state=\"idle\"} 1\n")
            .expect("idle sample");
        let in_use = body
            .find("microwave_server_db_pool_connections{state=\"in_use\"} 2\n")
            .expect("in_use sample");
        let max = body
            .find("microwave_server_db_pool_connections_max 3\n")
            .expect("max sample");
        assert!(idle < in_use, "idle must precede in_use");
        assert!(in_use < max, "in_use must precede max");
        assert!(body.contains(
            "# HELP microwave_server_db_pool_connections Database pool connections by state.\n\
             # TYPE microwave_server_db_pool_connections gauge\n"
        ));
        assert!(body.contains(
            "# HELP microwave_server_db_pool_connections_max Configured pool size.\n\
             # TYPE microwave_server_db_pool_connections_max gauge\n"
        ));
    }

    #[test]
    fn pool_gauges_append_after_the_node_count() {
        let mut body = String::from(
            "# HELP microwave_server_nodes Number of nodes in the metadata store.\n\
             # TYPE microwave_server_nodes gauge\n\
             microwave_server_nodes 0\n",
        );
        push_pool_gauges(&mut body, Some(POOL));

        let nodes = body.find("microwave_server_nodes 0\n").expect("nodes line");
        let pool = body
            .find("microwave_server_db_pool_connections{state=\"idle\"}")
            .expect("pool block");
        assert!(nodes < pool, "the pool block must follow the node count");
    }

    #[test]
    fn pool_gauges_leave_the_body_alone_without_a_pool() {
        let body = "microwave_server_nodes 0\n";
        let mut with_none = body.to_string();
        push_pool_gauges(&mut with_none, None);
        assert_eq!(with_none, body);
    }

    #[test]
    fn pool_gauges_json_serialises_every_field() {
        assert_eq!(
            serde_json::to_string(&pool_gauges_json(Some(POOL)).unwrap()).unwrap(),
            r#"{"idle":1,"in_use":2,"max":3}"#
        );
        assert!(pool_gauges_json(None).is_none());
    }

    #[test]
    fn limit_metrics_render_totals_and_in_flight() {
        let metrics = Metrics::new();
        metrics.record_limit("org", "acme", "rejected");
        metrics.adjust_limits_in_flight("org", 1);

        let mut body = String::new();
        push_limit_metrics(&mut body, &metrics);
        assert!(body.contains(
            "microwave_server_limits_total{scope=\"org\",org=\"acme\",outcome=\"rejected\"} 1\n"
        ));
        assert!(body.contains("microwave_server_limits_in_flight{scope=\"org\"} 1\n"));
    }

    #[test]
    fn limit_metrics_appear_in_stats_json() {
        let metrics = Metrics::new();
        let otel = OtelConfig::default();
        metrics.record_limit("org", "acme", "rejected");
        metrics.adjust_limits_in_flight("org", 2);

        let value = stats_json(&metrics, &otel, &snapshot(), 0, None, &keygen());
        assert_eq!(value["limits"]["in_flight"]["org"], 2);
        assert_eq!(value["limits"]["totals"][0]["scope"], "org");
        assert_eq!(value["limits"]["totals"][0]["org"], "acme");
        assert_eq!(value["limits"]["totals"][0]["outcome"], "rejected");
        assert_eq!(value["limits"]["totals"][0]["count"], 1);
    }

    #[test]
    fn stats_json_attaches_the_pool_only_when_present() {
        let metrics = Metrics::new();
        let otel = OtelConfig::default();
        let with_pool = stats_json(&metrics, &otel, &snapshot(), 0, Some(POOL), &keygen());
        assert_eq!(with_pool["db_pool"]["idle"], 1);
        assert_eq!(with_pool["db_pool"]["in_use"], 2);
        assert_eq!(with_pool["db_pool"]["max"], 3);
        assert_eq!(with_pool["nodes"], 0);

        let without_pool = stats_json(&metrics, &otel, &snapshot(), 0, None, &keygen());
        assert!(without_pool.get("db_pool").is_none());
    }

    #[test]
    fn endpoint_credentials_are_dropped() {
        assert_eq!(
            endpoint_without_credentials("https://user:pass@collector:4318"),
            "https://collector:4318"
        );
        assert_eq!(
            endpoint_without_credentials("http://collector:4318"),
            "http://collector:4318"
        );
        // An `@` inside the query is not userinfo: the authority ends at `?`.
        assert_eq!(
            endpoint_without_credentials("http://collector:4318?x=a@b"),
            "http://collector:4318?x=a@b"
        );
        assert_eq!(
            endpoint_without_credentials("https://user:pass@collector:4318/v1/metrics"),
            "https://collector:4318/v1/metrics"
        );
        assert_eq!(
            endpoint_without_credentials("http://collector:4318#frag@ment"),
            "http://collector:4318#frag@ment"
        );
    }

    #[test]
    fn label_values_are_escaped() {
        for (value, expected) in [
            ("plain", "plain"),
            ("quo\"te", "quo\\\"te"),
            ("back\\slash", "back\\\\slash"),
            ("new\nline", "new\\nline"),
            ("carriage\rreturn", "carriage\\rreturn"),
            ("\\\"\r\n", "\\\\\\\"\\r\\n"),
        ] {
            assert_eq!(escape_label(value), expected, "escaping {value:?}");
        }
    }

    /// The registry caps duplicates today; the renderer must merge them anyway.
    #[test]
    fn collapse_merges_identical_label_sets() {
        let series = |count: u64, sum: f64, first: u64, last: u64| HttpSeries {
            route: "/nodes".into(),
            method: "GET".into(),
            org: "acme".into(),
            status: 200,
            count,
            sum,
            buckets: (0..=LATENCY_BUCKETS_SECONDS.len())
                .map(|index| match index {
                    0 => first,
                    _ if index == LATENCY_BUCKETS_SECONDS.len() => last,
                    _ => 0,
                })
                .collect(),
        };
        let merged = collapse_http_series(vec![series(1, 0.001, 1, 1), series(2, 0.004, 3, 2)]);

        assert_eq!(merged.len(), 1, "one label set survives");
        let (labels, entry) = &merged[0];
        assert_eq!(
            labels,
            "route=\"/nodes\",method=\"GET\",org=\"acme\",status=\"200\""
        );
        assert_eq!(entry.count, 3);
        assert!((entry.sum - 0.005).abs() < 1e-12);
        assert_eq!(entry.buckets[0], 4);
        assert_eq!(entry.buckets[LATENCY_BUCKETS_SECONDS.len()], 3);
        assert_eq!(entry.buckets.len(), LATENCY_BUCKETS_SECONDS.len() + 1);
    }

    /// A short bucket vector must neither panic nor be silently truncated.
    #[test]
    fn collapse_pads_short_bucket_vectors() {
        let series = |buckets: Vec<u64>| HttpSeries {
            route: "/nodes".into(),
            method: "GET".into(),
            org: "acme".into(),
            status: 200,
            count: 1,
            sum: 0.001,
            buckets,
        };
        let merged = collapse_http_series(vec![series(vec![1, 2]), series(vec![3])]);
        assert_eq!(merged[0].1.buckets.len(), LATENCY_BUCKETS_SECONDS.len() + 1);
        assert_eq!(merged[0].1.buckets[0], 4);
        assert_eq!(merged[0].1.buckets[1], 2);
        assert_eq!(merged[0].1.buckets[2], 0);
    }

    #[test]
    fn the_otel_document_hides_credentials_and_off_endpoints() {
        let metrics = Metrics::new();
        let mut otel = OtelConfig {
            enabled: true,
            endpoint: Some("https://user:pass@collector:4318".into()),
            ..OtelConfig::default()
        };
        let enabled = stats_json(&metrics, &otel, &snapshot(), 0, None, &keygen());
        assert_eq!(enabled["otel"]["enabled"], true);
        assert_eq!(enabled["otel"]["endpoint"], "https://collector:4318");

        otel.enabled = false;
        let disabled = stats_json(&metrics, &otel, &snapshot(), 0, None, &keygen());
        assert_eq!(disabled["otel"]["enabled"], false);
        assert!(disabled["otel"]["endpoint"].is_null());
    }

    #[test]
    fn upstreams_use_the_stable_keys() {
        let dependencies = [
            DependencyState {
                name: "chef_sql",
                up: true,
            },
            DependencyState {
                name: "chef_opensearch",
                up: false,
            },
        ];
        let upstreams = upstreams_json(&dependencies);
        assert_eq!(upstreams["database"], "pong");
        assert_eq!(upstreams["search"], "fail");
        assert_eq!(upstreams["bookshelf"], "unknown");
    }
}
