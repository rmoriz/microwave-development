//! Authentication, request observation, compression and header normalization
//! middleware.
use crate::error::ApiError;
use crate::landing;
use axum::body::{Body, HttpBody};
use axum::extract::connect_info::ConnectInfo;
use axum::http::header::{
    ACCEPT_ENCODING, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE,
    VARY,
};
use axum::http::uri::Authority;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use flate2::write::{GzEncoder, ZlibEncoder};
use flate2::Compression;
use microwave_metrics::{metrics_route, organization_label};
use microwave_store::ActorType;
use serde_json::json;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Instant;
use uuid::Uuid;

/// Lowest Chef API version this server accepts in `X-Ops-Server-API-Version`.
pub const MIN_API_VERSION: u8 = 0;
/// Highest Chef API version this server accepts in
/// `X-Ops-Server-API-Version`.
pub const MAX_API_VERSION: u8 = 2;
/// Minimum Chef client major version accepted by the API front end, matching
/// `min_version` in `nginx/habitat/config/dispatch.lua`.
pub const MIN_CHEF_VERSION: u32 = 10;

/// Upstream `oc_chef_wm`'s `max_request_size` default. Request bodies larger
/// than this are rejected with `413` before any JSON parsing happens.
pub const MAX_REQUEST_SIZE: usize = 2_000_000;
/// Alias of [`MAX_REQUEST_SIZE`] for callers that name the body rather than
/// the whole request.
pub const MAX_REQUEST_BODY: usize = MAX_REQUEST_SIZE;

/// Request-scoped identifier propagated to handlers and echoed on the response.
#[derive(Clone, Debug)]
pub struct RequestId(pub String);

/// Marker that prevents the request-scoped middleware from logging twice when
/// [`authenticate`] re-enters [`crate::router`] to rewrite a path.
#[derive(Clone, Copy, Debug)]
pub struct RequestContextApplied;

/// The matched route template, carried from the request into the response so
/// [`observe_request`] can label the histogram without the object names.
#[derive(Clone, Debug)]
pub(crate) struct RouteTemplate(pub(crate) String);

/// Capture the matched route template and carry it to the response.
///
/// The template has to be read before `next` runs: [`authenticate`] answers a
/// number of requests (including the plain `401`) without ever reaching a
/// handler, and the request is consumed on the way. `Router::layer` only runs
/// once a route has been selected, so this layer must sit outside
/// [`authenticate`] to see it. Paths without a template (the fallback,
/// `/version`, the landing page) keep their `404`/`401`/`200` and are
/// normalized by [`observe_request`] instead.
pub async fn record_route(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let template = request
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map(|path| RouteTemplate(path.as_str().to_string()));
    let mut response = next.run(request).await;
    if let Some(template) = template {
        response.extensions_mut().insert(template);
    }
    response
}

/// Access log, request histogram and request-id middleware.
///
/// The id is preserved when the client supplies a valid token and generated
/// otherwise. Forwarded headers are normalized here, before handlers build
/// absolute URLs, and are dropped entirely unless the direct peer is listed in
/// `server.trusted_proxies`.
///
/// Every request that gets this far also lands in the latency histogram, with
/// the route template the [`record_route`] layer left on the response and the
/// normalized path as the fallback, plus the organization from the path.
pub async fn observe_request(
    axum::extract::State(state): axum::extract::State<crate::AppState>,
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if request
        .extensions()
        .get::<RequestContextApplied>()
        .is_some()
    {
        return next.run(request).await;
    }

    let request_id = request_id(&request);
    if let Ok(value) = HeaderValue::from_str(&request_id) {
        request.headers_mut().insert("x-request-id", value);
    }
    request
        .extensions_mut()
        .insert(RequestId(request_id.clone()));
    request.extensions_mut().insert(RequestContextApplied);
    sanitize_forwarded_headers(&mut request, &state);

    let method = request.method().clone();
    let path = request.uri().path().to_string();
    let started = Instant::now();
    let mut response = next.run(request).await;
    let elapsed = started.elapsed();
    let normalized = metrics_route(&path);
    let route = response
        .extensions()
        .get::<RouteTemplate>()
        .map_or(normalized.as_str(), |template| template.0.as_str());
    let org = organization_label(&path);
    state.metrics.record_http(
        route,
        method.as_str(),
        &org,
        response.status().as_u16(),
        elapsed,
    );
    let latency_ms = elapsed.as_secs_f64() * 1000.0;

    if let Ok(value) = HeaderValue::from_str(&request_id) {
        response.headers_mut().insert("x-request-id", value);
    }
    tracing::info!(
        method = %method,
        path = %path,
        status = response.status().as_u16(),
        latency_ms,
        request_id = %request_id,
        "http request"
    );
    response
}

fn request_id(request: &axum::extract::Request) -> String {
    request
        .headers()
        .get("x-request-id")
        .and_then(|value| value.to_str().ok())
        .filter(|value| valid_request_id(value))
        .map_or_else(|| Uuid::new_v4().to_string(), ToString::to_string)
}

/// Visible ASCII without whitespace, bounded to keep logs and response headers
/// small. Generated UUIDs and common proxy ids both satisfy this.
fn valid_request_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 200
        && value.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}

fn sanitize_forwarded_headers(request: &mut axum::extract::Request, state: &crate::AppState) {
    if !peer_is_trusted(request, &state.config.server.trusted_proxies) {
        request.headers_mut().remove("x-forwarded-host");
        request.headers_mut().remove("x-forwarded-proto");
        return;
    }

    let forwarded_host = first_header_value(request.headers(), "x-forwarded-host")
        .and_then(valid_forwarded_host)
        .map(ToString::to_string);
    match forwarded_host {
        Some(host) => {
            if let Ok(value) = HeaderValue::from_str(&host) {
                request.headers_mut().insert("x-forwarded-host", value);
            }
        }
        None => {
            request.headers_mut().remove("x-forwarded-host");
        }
    }

    let forwarded_proto = first_header_value(request.headers(), "x-forwarded-proto")
        .filter(|value| value.eq_ignore_ascii_case("http") || value.eq_ignore_ascii_case("https"))
        .map(str::to_ascii_lowercase);
    match forwarded_proto {
        Some(proto) => {
            if let Ok(value) = HeaderValue::from_str(&proto) {
                request.headers_mut().insert("x-forwarded-proto", value);
            }
        }
        None => {
            request.headers_mut().remove("x-forwarded-proto");
        }
    }
}

/// Return the first comma-separated list member, trimmed and non-empty.
pub(crate) fn first_header_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)?
        .to_str()
        .ok()?
        .split(',')
        .next()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn valid_forwarded_host(value: &str) -> Option<&str> {
    if value.bytes().any(|byte| !(0x21..=0x7e).contains(&byte)) {
        return None;
    }
    let authority: Authority = value.parse().ok()?;
    // A proxy must not be able to inject userinfo into generated URLs.
    (!authority.as_str().contains('@')).then_some(value)
}

fn peer_is_trusted(request: &axum::extract::Request, trusted: &[String]) -> bool {
    if trusted.is_empty() {
        return false;
    }
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|connect_info| connect_info.0)
        .or_else(|| request.extensions().get::<SocketAddr>().copied());
    let Some(peer) = peer else {
        return false;
    };
    trusted
        .iter()
        .map(|entry| entry.trim())
        .filter(|entry| !entry.is_empty())
        .any(|entry| proxy_matches(peer, entry))
}

pub(crate) fn proxy_matches(peer: SocketAddr, entry: &str) -> bool {
    if let Ok(address) = entry.parse::<SocketAddr>() {
        return address == peer;
    }
    if let Ok(address) = entry.parse::<IpAddr>() {
        return address == peer.ip();
    }
    let Some((network, prefix)) = entry.split_once('/') else {
        return false;
    };
    let (Ok(network), Ok(prefix)) = (
        network.trim().parse::<IpAddr>(),
        prefix.trim().parse::<u8>(),
    ) else {
        return false;
    };
    match (network, peer.ip()) {
        (IpAddr::V4(network), IpAddr::V4(peer)) => ipv4_matches(network, peer, prefix),
        (IpAddr::V6(network), IpAddr::V6(peer)) => ipv6_matches(network, peer, prefix),
        _ => false,
    }
}

fn ipv4_matches(network: Ipv4Addr, peer: Ipv4Addr, prefix: u8) -> bool {
    if prefix > 32 {
        return false;
    }
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(prefix))
    };
    (u32::from(network) & mask) == (u32::from(peer) & mask)
}

fn ipv6_matches(network: Ipv6Addr, peer: Ipv6Addr, prefix: u8) -> bool {
    if prefix > 128 {
        return false;
    }
    let mask = if prefix == 0 {
        0
    } else {
        u128::MAX << (128 - u32::from(prefix))
    };
    (u128::from(network) & mask) == (u128::from(peer) & mask)
}

/// Compress JSON/text responses when the client accepts gzip or deflate.
///
/// Already-encoded, partial, and streaming bodies are left untouched. Bodies
/// below [`MIN_COMPRESS_SIZE`] are not worth the framing overhead.
pub async fn compress_response(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let method = request.method().clone();
    let accept_encoding = request
        .headers()
        .get(ACCEPT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .map(ToString::to_string);
    let response = next.run(request).await;
    compress(response, &method, accept_encoding.as_deref()).await
}

/// Responses smaller than this many bytes are not compressed, matching the
/// threshold where gzip stops paying for its own header.
pub const MIN_COMPRESS_SIZE: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResponseEncoding {
    Gzip,
    Deflate,
}

async fn compress(
    mut response: Response,
    method: &Method,
    accept_encoding: Option<&str>,
) -> Response {
    if !compression_candidate(method, &response) {
        return response;
    }
    append_vary(response.headers_mut());
    let Some(encoding) = accept_encoding.and_then(preferred_encoding) else {
        return response;
    };
    let Some(length) = response.body().size_hint().exact() else {
        // Streaming bodies have no known end; buffering them would defeat the
        // point of streaming and could exhaust memory.
        return response;
    };
    if length < u64::try_from(MIN_COMPRESS_SIZE).expect("a usize fits into a u64") {
        return response;
    }

    let (mut parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(
        body,
        usize::try_from(length).expect("the body length is a usize"),
    )
    .await
    else {
        return ApiError::internal().into_response();
    };
    let Ok(encoded) = tokio::task::spawn_blocking(move || encode_body(&bytes, encoding)).await
    else {
        return ApiError::internal().into_response();
    };
    let Ok(encoded) = encoded else {
        return ApiError::internal().into_response();
    };

    parts.headers.remove(CONTENT_LENGTH);
    parts.headers.insert(
        CONTENT_ENCODING,
        HeaderValue::from_static(match encoding {
            ResponseEncoding::Gzip => "gzip",
            ResponseEncoding::Deflate => "deflate",
        }),
    );
    Response::from_parts(parts, Body::from(encoded))
}

fn compression_candidate(method: &Method, response: &Response) -> bool {
    if method == Method::HEAD
        || response.status().is_informational()
        || matches!(
            response.status(),
            StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED | StatusCode::PARTIAL_CONTENT
        )
    {
        return false;
    }
    let headers = response.headers();
    if headers.contains_key(CONTENT_ENCODING) || headers.contains_key(CONTENT_RANGE) {
        return false;
    }
    if headers
        .get(CACHE_CONTROL)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().contains("no-transform"))
    {
        return false;
    }
    headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(is_compressible_content_type)
}

fn is_compressible_content_type(value: &str) -> bool {
    let essence = value
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    essence == "application/json"
        || essence.ends_with("+json")
        || essence == "application/xml"
        || essence.ends_with("+xml")
        || essence == "application/javascript"
        || (essence.starts_with("text/") && essence != "text/event-stream")
}

fn append_vary(headers: &mut HeaderMap) {
    let already_present = headers
        .get(VARY)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(',')
                .any(|entry| entry.trim().eq_ignore_ascii_case("accept-encoding"))
        });
    if already_present {
        return;
    }
    let value = match headers.get(VARY).and_then(|value| value.to_str().ok()) {
        Some(existing) if !existing.trim().is_empty() => {
            format!("{existing}, Accept-Encoding")
        }
        _ => "Accept-Encoding".to_string(),
    };
    if let Ok(value) = HeaderValue::from_str(&value) {
        headers.insert(VARY, value);
    }
}

fn preferred_encoding(value: &str) -> Option<ResponseEncoding> {
    let mut gzip = None;
    let mut deflate = None;
    let mut wildcard = None;
    for item in value.split(',') {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        let mut pieces = item.split(';');
        let coding = pieces.next().unwrap_or_default().trim();
        let quality = pieces
            .find_map(|parameter| {
                let (name, value) = parameter.trim().split_once('=')?;
                name.trim()
                    .eq_ignore_ascii_case("q")
                    .then(|| value.trim().parse::<f32>().ok())
                    .flatten()
            })
            .unwrap_or(1.0);
        if !(0.0..=1.0).contains(&quality) {
            continue;
        }
        match coding.to_ascii_lowercase().as_str() {
            "gzip" | "x-gzip" => gzip = Some(quality),
            "deflate" => deflate = Some(quality),
            "*" => wildcard = Some(quality),
            _ => {}
        }
    }
    let gzip = gzip.or(wildcard).unwrap_or(0.0);
    let deflate = deflate.or(wildcard).unwrap_or(0.0);
    if gzip > 0.0 && gzip >= deflate {
        Some(ResponseEncoding::Gzip)
    } else if deflate > 0.0 {
        Some(ResponseEncoding::Deflate)
    } else {
        None
    }
}

fn encode_body(bytes: &[u8], encoding: ResponseEncoding) -> std::io::Result<Vec<u8>> {
    match encoding {
        ResponseEncoding::Gzip => {
            let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(bytes)?;
            encoder.finish()
        }
        ResponseEncoding::Deflate => {
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(bytes)?;
            encoder.finish()
        }
    }
}

/// Authenticate the signed Chef request and reject it when the signature, the
/// actor or the API version does not check out.
pub async fn authenticate(
    axum::extract::State(state): axum::extract::State<crate::AppState>,
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    // `Router::layer` runs after axum has selected a route, so rewriting the
    // URI here cannot change which handler was chosen. When a rewrite is
    // needed, re-enter the router once with the new path. The marker also
    // prevents recursion and keeps request metrics counted once.
    if let Some(original) = request.extensions().get::<OriginalRequestPath>().cloned() {
        // A prior pass already removed a trailing slash. The default-org
        // rewrite may still be needed, so do not skip routing entirely.
        let routed_path = routing_path(&original.0, state.config.server.default_orgname.as_deref());
        if routed_path != request.uri().path() {
            if let Some(uri) = rewrite_uri_path(request.uri(), &routed_path) {
                *request.uri_mut() = uri;
            }
            let response =
                match tower::ServiceExt::oneshot(crate::router(state.clone()), request).await {
                    Ok(response) => response,
                    Err(error) => match error {},
                };
            return response;
        }
        return authenticate_request(state, request, next).await;
    }

    state.metrics.record_request();

    // Clients sign the URI they sent, so keep that path and only rewrite the
    // request the router dispatches.
    let signed_path = request.uri().path().to_string();
    let routed_path = routing_path(&signed_path, state.config.server.default_orgname.as_deref());
    if routed_path != signed_path {
        if let Some(uri) = rewrite_uri_path(request.uri(), &routed_path) {
            *request.uri_mut() = uri;
        }
        request
            .extensions_mut()
            .insert(OriginalRequestPath(signed_path));

        let response = match tower::ServiceExt::oneshot(crate::router(state.clone()), request).await
        {
            Ok(response) => response,
            Err(error) => match error {},
        };
        state.metrics.record_response(response.status());
        return response;
    }

    let response = authenticate_request(state.clone(), request, next).await;
    state.metrics.record_response(response.status());
    response
}

/// The path the client signed, before [`routing_path`] rewrote it.
#[derive(Clone, Debug)]
pub(crate) struct OriginalRequestPath(pub(crate) String);

/// Top-level compatibility endpoints upstream nginx maps to `default_orgname`.
const DEFAULT_ORG_ENDPOINTS: [&str; 12] = [
    "search",
    "nodes",
    "cookbooks",
    "data",
    "roles",
    "sandboxes",
    "environments",
    "clients",
    "principals",
    "groups",
    "containers",
    "required_recipe",
];

/// Compute the path used for routing.
///
/// A single trailing slash is removed (matching upstream's `p_maybe_sep`), and
/// top-level compatibility endpoints are prefixed with the configured default
/// organization. The original path remains available for signature
/// verification.
fn routing_path(path: &str, default_orgname: Option<&str>) -> String {
    let path = without_one_trailing_slash(path);
    match default_orgname {
        Some(orgname) if is_default_org_endpoint(path) => {
            format!("/organizations/{orgname}{path}")
        }
        _ => path.to_string(),
    }
}

/// Strip exactly one trailing slash, leaving `/` and double slashes alone.
fn without_one_trailing_slash(path: &str) -> &str {
    if path.len() > 1 && path.ends_with('/') && !path.ends_with("//") {
        &path[..path.len() - 1]
    } else {
        path
    }
}

/// Normalize one trailing slash before axum selects a route.
///
/// This wrapper runs before route matching, so path parameters are extracted
/// from the normalized URI; doing it after matching leaves stale captures for
/// wildcard routes such as compliance profiles.
pub(crate) fn normalize_trailing_slash(request: &mut axum::extract::Request) {
    let signed_path = request.uri().path().to_string();
    let routed_path = without_one_trailing_slash(&signed_path);
    if routed_path != signed_path {
        if let Some(uri) = rewrite_uri_path(request.uri(), routed_path) {
            *request.uri_mut() = uri;
        }
        request
            .extensions_mut()
            .insert(OriginalRequestPath(signed_path));
    }
}

/// True for `/nodes`, `/nodes/...`, `/search`, and the other upstream
/// default-org compatibility endpoints.
fn is_default_org_endpoint(path: &str) -> bool {
    path.strip_prefix('/')
        .and_then(|rest| rest.split('/').next())
        .is_some_and(|endpoint| DEFAULT_ORG_ENDPOINTS.contains(&endpoint))
}

/// Replace only the path portion of a URI, preserving its query and any
/// scheme/authority from HTTP/2 request targets.
fn rewrite_uri_path(uri: &axum::http::Uri, path: &str) -> Option<axum::http::Uri> {
    let path_and_query = match uri.query() {
        Some(query) => format!("{path}?{query}"),
        None => path.to_string(),
    };
    let mut parts = uri.clone().into_parts();
    parts.path_and_query = Some(path_and_query.parse().ok()?);
    axum::http::Uri::from_parts(parts).ok()
}

/// Give handlers a `Host` header for HTTP/2 requests.
///
/// HTTP/2 clients send `:authority` instead of a `Host` header. Hyper exposes
/// it as the request URI authority, while code that builds absolute URLs reads
/// `Host`/`X-Forwarded-Host`. Inserting the authority keeps URL generation
/// correct without changing HTTP/1.1 or proxy precedence.
pub async fn ensure_host_header(
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    use axum::http::header::HOST;

    if !request.headers().contains_key(HOST) && !request.headers().contains_key("x-forwarded-host")
    {
        if let Some(authority) = request.uri().authority() {
            if let Ok(value) = HeaderValue::from_str(authority.as_str()) {
                request.headers_mut().insert(HOST, value);
            }
        }
    }
    next.run(request).await
}

async fn authenticate_request(
    state: crate::AppState,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let path = request.uri().path().to_string();
    let mut response = authenticate_path(&path, state, request, next).await;
    // The same path may answer the page or the JSON API depending on the client
    // headers, so a shared cache has to key on them for the API branch as well
    // as for the page. Paths with their own upstream `location` never serve the
    // page and keep their own `Vary` handling.
    if !is_nginx_only_path(&path) {
        response
            .headers_mut()
            .insert(VARY, HeaderValue::from_static(landing::VARY_VALUE));
    }
    response
}

/// How one of the pre-authentication gates wants a request answered.
enum PreAuth {
    /// Fall through to signature verification.
    Continue,
    /// Run the router without authenticating, e.g. so it can answer `405` or
    /// `404` for a compatibility surface.
    Route,
    /// Answer with this response, which already carries the version header.
    Answer(Response),
}

/// Run the router for a request that bypasses authentication, stamping the
/// negotiated API version on the response.
async fn run_with_version(
    request: axum::extract::Request,
    next: axum::middleware::Next,
    version: &str,
) -> Response {
    with_version_header(next.run(request).await, version, version)
}

/// Answer while a credential rotation is pending or the server is draining.
///
/// Both checks run before authentication so an unauthenticated request cannot
/// mutate the store, and health probes stay reachable.
async fn maintenance_gate(path: &str, state: &crate::AppState, version: &str) -> Option<Response> {
    if is_maintenance_exempt(path) {
        return None;
    }
    // `.exists()` is false on a permission or I/O error, which keeps a broken
    // data directory from taking down every request.
    let marker = std::path::Path::new(&state.config.paths.data_dir)
        .join(microwave_config::CREDENTIAL_ROTATION_MARKER);
    if marker.exists() {
        return Some(with_version_header(
            ApiError::service_unavailable(
                "Server credentials must be rotated. Run 'microwave-ctl rotate-shared-secrets'.",
            )
            .into_response(),
            version,
            version,
        ));
    }
    match state.store.maintenance_enabled().await {
        Ok(true) => Some(with_version_header(
            ApiError::service_unavailable("Server is in maintenance mode.").into_response(),
            version,
            version,
        )),
        Ok(false) => None,
        Err(error) => {
            tracing::error!(error = %error, "failed to read maintenance state");
            Some(with_version_header(
                ApiError::from(error).into_response(),
                version,
                version,
            ))
        }
    }
}

/// The nginx-owned compatibility surfaces, which decide before the signature is
/// verified whether a request is answered by the router or by a fixed response.
async fn compatibility_gate(
    path: &str,
    state: &crate::AppState,
    request: &mut axum::extract::Request,
    api_version: u8,
    version: &str,
) -> PreAuth {
    // Internal compatibility resources authenticate before their handlers run,
    // but webmachine still answers an unsupported method with 405 first. Let
    // those requests through to the router so the `Allow` header is generated
    // there without requiring a valid signature.
    if internal_allowed_methods(path)
        .is_some_and(|allowed| !allowed.contains(&request.method().as_str()))
    {
        return PreAuth::Route;
    }

    // The org-scoped user key resources are read-only. Upstream reports 405
    // before attempting authentication, so a request with an unsupported
    // method must not fail signature verification first.
    if is_org_user_keys_path(path)
        && request.method() != axum::http::Method::GET
        && request.method() != axum::http::Method::HEAD
    {
        return PreAuth::Route;
    }

    // The credential endpoints only accept POST. Upstream reports 405 before
    // attempting to authenticate an unsupported method, so let the router
    // produce the method-not-allowed response.
    if (path == "/authenticate_user" || path == "/system_recovery")
        && request.method() != axum::http::Method::POST
    {
        return PreAuth::Route;
    }

    // Optional compatibility surfaces are defined by nginx upstream rather
    // than by the signed API. Match their pre-auth semantics: a disabled
    // required recipe is always 404 for every method, a non-GET is 405 before
    // authentication, and data collector requests may authenticate with the
    // configured shared token instead of a Chef signature.
    if is_required_recipe_path(path) {
        let enabled = state.config.required_recipe.enabled;
        let method = request.method();
        // Axum's `get()` also serves HEAD. Treat HEAD like GET for the auth
        // gate so it cannot bypass signature verification.
        let is_read = method == axum::http::Method::GET || method == axum::http::Method::HEAD;
        if !enabled || !is_read {
            return PreAuth::Route;
        }
        if !has_signing_headers(request.headers()) {
            return PreAuth::Answer(with_version_header(
                ApiError::bad_request("Invalid request").into_response(),
                version,
                version,
            ));
        }
    }

    if is_controls_path(path) {
        // Upstream `oc_chef_wm_controls` halts in `service_available/2`, so it
        // answers 410 before authentication or organization resolution.
        return PreAuth::Route;
    }

    if is_mcp_path(path) {
        return PreAuth::Route;
    }

    if is_data_collector_path(path) {
        let enabled = state.config.data_collector.is_enabled();
        // Upstream rejects non-POST before authentication. Do the same while
        // the route is enabled, even when the caller forgot the token.
        if !enabled || request.method() != axum::http::Method::POST {
            return PreAuth::Route;
        }
        if let Some(token) = crate::data_collector::validated_token(state, request.headers()).await
        {
            request
                .extensions_mut()
                .insert(crate::data_collector::CollectorToken(token));
            return PreAuth::Route;
        }
        // A token-only request with a bad token is unauthenticated, not a
        // malformed signed request. Signed requests continue to signature
        // verification so a bad token never blocks a valid signature.
        if !has_signing_headers(request.headers()) {
            return PreAuth::Answer(with_version_header(
                ApiError::unauthorized().into_response(),
                version,
                version,
            ));
        }
    }

    if is_compliance_proxy_path(path) {
        let enabled = state.config.compliance_proxy.is_configured();
        let method = request.method();
        // The proxy is GET-only upstream. A disabled proxy is absent from the
        // router, so bypass authentication and let the fallback return 404 for
        // every method and auth state.
        let is_read = method == axum::http::Method::GET || method == axum::http::Method::HEAD;
        if !enabled || !is_read {
            return PreAuth::Route;
        }
    }

    if is_principal_path(path) {
        // The principal resource is unauthenticated upstream but still needs
        // the negotiated API version to choose the v0 vs v1+ response shape.
        request
            .extensions_mut()
            .insert(crate::state::ApiVersion(api_version));
        return PreAuth::Route;
    }

    // Paths with their own upstream nginx `location` never reach `location /`,
    // so they bypass signature authentication. The compatibility surfaces among
    // them that still read the authenticated principal (validation, required
    // recipe, data collector, compliance proxy) fall through to the signed path
    // below.
    if is_unauthenticated_path(path) {
        return PreAuth::Route;
    }

    PreAuth::Continue
}

async fn authenticate_path(
    path: &str,
    state: crate::AppState,
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let requested_version = match parse_api_version(request.headers()) {
        Ok(version) => version,
        Err(value) => return version_error(&value),
    };
    let version = requested_version.to_string();

    // A browser sends no client-version header and no signature. Upstream nginx
    // answers those requests from `location /` with the static `index.html`
    // instead of handing them to erchef's `401`.
    if serves_landing_page(path, request.headers()) {
        let mut response = landing::page();
        // `location /` serves the file directly, so `HEAD` is not answered by
        // a handler that strips the body.
        if request.method() == Method::HEAD {
            *response.body_mut() = Body::empty();
        }
        return response;
    }

    if let Some(client) = client_version(request.headers()) {
        if !chef_version_supported(client, MIN_CHEF_VERSION) {
            return with_version_header(chef_version_error(client), &version, &version);
        }
    }

    // nginx answers the landing page and its assets from static `location`
    // blocks before `location /`, so they never reach erchef: they bypass
    // maintenance mode and signature authentication alike. The page is exactly
    // what an operator wants to see during a drain.
    if is_static_asset_path(path) {
        return run_with_version(request, next, &version).await;
    }

    if let Some(response) = maintenance_gate(path, &state, &version).await {
        return response;
    }

    match compatibility_gate(path, &state, &mut request, requested_version, &version).await {
        PreAuth::Continue => {}
        PreAuth::Route => return run_with_version(request, next, &version).await,
        PreAuth::Answer(response) => return response,
    }

    // Upstream `dispatch.lua` stops with `401` as soon as a client version
    // marker arrives without `X-Ops-Userid`, before it resolves a route.
    if client_version(request.headers()).is_some()
        && !request.headers().contains_key("x-ops-userid")
    {
        return with_version_header(ApiError::unauthorized().into_response(), &version, &version);
    }

    match authenticate_signed(state, request, requested_version, next).await {
        Ok(response) => with_version_header(response, &version, &version),
        Err(error) => with_version_header(error.into_response(), &version, &version),
    }
}

/// Read the request body and apply the payload limits before any signature
/// work.
async fn signed_body(
    parts: &axum::http::request::Parts,
    body: Body,
) -> Result<axum::body::Bytes, ApiError> {
    let body_bytes = axum::body::to_bytes(body, MAX_REQUEST_SIZE)
        .await
        .map_err(|_| ApiError::payload_too_large("JSON must be no more than 2000000 bytes."))?;
    if matches!(parts.method.as_str(), "POST" | "PUT") && body_bytes.len() > MAX_REQUEST_BODY {
        return Err(ApiError::payload_too_large(format!(
            "JSON must be no more than {MAX_REQUEST_BODY} bytes."
        )));
    }
    if parts.method == axum::http::Method::POST {
        crate::users::validate_credentials_request(parts.uri.path(), &body_bytes)?;
    }
    Ok(body_bytes)
}

/// Parse the signing headers and reject a request signed outside the configured
/// clock-skew window.
fn signed_auth_headers(
    headers: &HeaderMap,
    max_skew: u64,
) -> Result<microwave_crypto::AuthHeaders, ApiError> {
    let sign = required_header(headers, "x-ops-sign")?;
    let user_id = required_header(headers, "x-ops-userid")?;
    let timestamp = required_header(headers, "x-ops-timestamp")?;
    let content_hash = required_header(headers, "x-ops-content-hash")?;
    let authorization = authorization_lines(headers)?;
    let signature = microwave_crypto::decode_signature(&authorization)
        .map_err(|_| authentication_failure(&user_id))?;
    let version = microwave_crypto::parse_sign_header(&sign)
        .map_err(|_| ApiError::bad_request("Failed to authenticate"))?;

    // Upstream rejects stale and future-signed requests with 401. Accept a
    // configurable symmetric window around the server clock.
    let signed_at = chrono::DateTime::parse_from_rfc3339(&timestamp)
        .map_err(|_| authentication_failure(&user_id))?;
    let skew = chrono::Utc::now()
        .signed_duration_since(signed_at.with_timezone(&chrono::Utc))
        .num_seconds()
        .unsigned_abs();
    if skew > max_skew {
        return Err(authentication_failure(&user_id));
    }

    Ok(microwave_crypto::AuthHeaders {
        version,
        user_id,
        timestamp,
        content_hash,
        signature,
    })
}

/// The organization named by the request path, if the path is org-scoped.
async fn resolve_signed_org(
    state: &crate::AppState,
    path: &str,
) -> Result<Option<microwave_store::Org>, ApiError> {
    match organization_name_from_path(path) {
        Some(name) => Ok(Some(
            state
                .store
                .find_org(&name)
                .await
                .map_err(ApiError::from)?
                .ok_or_else(|| ApiError::not_found(format!("organization {name} not found")))?,
        )),
        None => Ok(None),
    }
}

/// Verify the signature against every usable key of the candidate principals.
async fn authenticated_principal(
    state: &crate::AppState,
    org: Option<&microwave_store::Org>,
    principals: Vec<microwave_store::Principal>,
    headers: &HeaderMap,
    auth_headers: &microwave_crypto::AuthHeaders,
    canonical: &microwave_crypto::CanonicalRequest<'_>,
) -> Result<Option<(microwave_store::Principal, String)>, ApiError> {
    let mut authenticated = None;
    'principals: for principal in principals {
        let keys = state
            .store
            .find_principal_keys(&principal)
            .await
            .map_err(ApiError::from)?;
        for key in keys {
            // Expired keys still appear in the keys API but may not be used to
            // sign requests.
            if key.expired {
                continue;
            }
            if microwave_crypto::verify_request(&key.public_key, auth_headers, canonical).is_ok() {
                authenticated = Some((principal, key.key_name));
                break 'principals;
            }
        }
    }

    // Web requests may be signed with the dedicated WebUI key while naming the
    // user to impersonate. When `auth.webui_key` is enabled only that key is
    // accepted; otherwise the platform superuser key keeps working.
    if authenticated.is_none()
        && headers
            .get("x-ops-request-source")
            .and_then(|value| value.to_str().ok())
            == Some("web")
    {
        let user_id = auth_headers.user_id.as_str();
        if state.config.auth.webui_key {
            let Some(webui_key) = state.webui_key.as_deref() else {
                tracing::error!(
                    "auth.webui_key is enabled but no WebUI public key is loaded; refusing web impersonation"
                );
                return Err(authentication_failure(user_id));
            };
            return impersonated_principal_with_key(
                state,
                org,
                user_id,
                auth_headers,
                canonical,
                webui_key,
                "webui",
            )
            .await;
        }
        return impersonated_principal(state, org, user_id, auth_headers, canonical).await;
    }

    Ok(authenticated)
}

/// Reject a user principal that is not a member of the request's organization.
async fn require_org_membership(
    state: &crate::AppState,
    org: Option<&microwave_store::Org>,
    principal: &microwave_store::Principal,
    user_id: &str,
) -> Result<(), ApiError> {
    let Some(org) = org else {
        return Ok(());
    };
    if principal.actor_type == ActorType::User
        && principal.name != state.config.auth.superuser_name
        && !state
            .store
            .is_user_in_org(&org.id, &principal.actor_id)
            .await
            .map_err(ApiError::from)?
    {
        return Err(ApiError::forbidden_with(format!(
            "'{user_id}' not associated with organization '{}'",
            org.name
        )));
    }
    Ok(())
}

/// Capture the mutation notification for a request, resolving the invited
/// username when the path names an invitation.
async fn capture_action(
    state: &crate::AppState,
    parts: &axum::http::request::Parts,
    path: &str,
    body_bytes: &axum::body::Bytes,
    principal: &microwave_store::Principal,
    org: Option<&microwave_store::Org>,
) -> Option<crate::actions::RequestMeta> {
    if !state.actions.is_enabled() || !crate::actions::is_candidate(parts.method.as_str(), path) {
        return None;
    }
    let mut meta = crate::actions::RequestMeta::capture(
        &parts.method,
        path,
        &parts.headers,
        body_bytes,
        principal,
        org,
    )?;
    if let Some(username) =
        crate::actions::resolve_invitation_username(state.store.as_ref(), path).await
    {
        meta.set_resolved_username(username);
    }
    Some(meta)
}

async fn authenticate_signed(
    state: crate::AppState,
    request: axum::extract::Request,
    api_version: u8,
    next: axum::middleware::Next,
) -> Result<Response, ApiError> {
    let (parts, body) = request.into_parts();
    let body_bytes = signed_body(&parts, body).await?;

    let headers = &parts.headers;
    let auth_headers = signed_auth_headers(headers, state.config.auth.skew_seconds)?;
    let user_id = auth_headers.user_id.clone();

    let path = parts.uri.path().to_string();
    let signed_path = parts
        .extensions
        .get::<OriginalRequestPath>()
        .map_or_else(|| path.clone(), |original| original.0.clone());
    let method = parts.method.as_str().to_string();
    // `chef_wm_validate` signs the path below `/validate/`, not the validation
    // URL itself. The body is still the body that was actually sent:
    // `chef_authn` hashes it and rejects a mismatched `X-Ops-Content-Hash`.
    //
    // Routing may have rewritten `path` (default-org prefix or a trailing
    // slash), but the canonical request always uses the URI the client signed.
    let validated_path = validate_signed_path(&signed_path);
    let canonical_path = validated_path.as_deref().unwrap_or(signed_path.as_str());
    let org = resolve_signed_org(&state, &path).await?;

    let principals = state
        .store
        .find_principals(org.as_ref().map(|org| org.id.as_str()), &user_id)
        .await
        .map_err(ApiError::from)?;
    if principals.is_empty() {
        return Err(authentication_failure(&user_id));
    }

    let api_version_string = api_version.to_string();
    let canonical = microwave_crypto::CanonicalRequest {
        method: &method,
        path: canonical_path,
        body: &body_bytes,
        user_id: &user_id,
        timestamp: &auth_headers.timestamp,
        api_version: Some(&api_version_string),
        version: auth_headers.version,
    };

    let (principal, key_name) = authenticated_principal(
        &state,
        org.as_ref(),
        principals,
        headers,
        &auth_headers,
        &canonical,
    )
    .await?
    .ok_or_else(|| authentication_failure(&user_id))?;
    require_org_membership(&state, org.as_ref(), &principal, &user_id).await?;
    let action_meta =
        capture_action(&state, &parts, &path, &body_bytes, &principal, org.as_ref()).await;
    let mut request = axum::extract::Request::from_parts(parts, axum::body::Body::from(body_bytes));
    let log = crate::limits::layer::RejectionLog::of(&request);
    let (_org_permit, _principal_permit) =
        match crate::limits::layer::check_org_principal(&state, &log, org.as_ref(), &principal)
            .await
        {
            Ok(permits) => permits,
            Err(response) => return Ok(response),
        };
    request
        .extensions_mut()
        .insert(crate::state::ApiVersion(api_version));
    request.extensions_mut().insert(crate::state::AuthContext {
        is_superuser: principal.actor_type == ActorType::User
            && principal.name == state.config.auth.superuser_name,
        principal,
        org,
        key_name: Some(key_name),
    });

    let response = next.run(request).await;
    if let Some(meta) = action_meta {
        state.actions.notify(meta, response.status()).await;
    }
    Ok(response)
}

/// Authenticate a webui-signed impersonation request. The request names the
/// user to become in `X-Ops-Userid`; the signature must verify with the
/// platform superuser's key.
async fn impersonated_principal(
    state: &crate::AppState,
    org: Option<&microwave_store::Org>,
    user_id: &str,
    auth_headers: &microwave_crypto::AuthHeaders,
    canonical: &microwave_crypto::CanonicalRequest<'_>,
) -> Result<Option<(microwave_store::Principal, String)>, ApiError> {
    let Some(superuser) = state
        .store
        .find_user(&state.config.auth.superuser_name)
        .await
        .map_err(ApiError::from)?
    else {
        return Ok(None);
    };
    let keys = state
        .store
        .find_actor_keys(&superuser.id, ActorType::User)
        .await
        .map_err(ApiError::from)?;
    for key in keys {
        if key.expired {
            continue;
        }
        let impersonated = impersonated_principal_with_key(
            state,
            org,
            user_id,
            auth_headers,
            canonical,
            &key.public_key,
            &key.key_name,
        )
        .await?;
        if impersonated.is_some() {
            return Ok(impersonated);
        }
    }
    Ok(None)
}

/// Verify `verification_key` and, on success, build the impersonated principal
/// for `user_id`, reporting `key_name` as the authenticating key.
async fn impersonated_principal_with_key(
    state: &crate::AppState,
    org: Option<&microwave_store::Org>,
    user_id: &str,
    auth_headers: &microwave_crypto::AuthHeaders,
    canonical: &microwave_crypto::CanonicalRequest<'_>,
    verification_key: &str,
    key_name: &str,
) -> Result<Option<(microwave_store::Principal, String)>, ApiError> {
    if microwave_crypto::verify_request(verification_key, auth_headers, canonical).is_err() {
        return Ok(None);
    }
    let Some(user) = state
        .store
        .find_user(user_id)
        .await
        .map_err(ApiError::from)?
    else {
        return Ok(None);
    };
    let principal = microwave_store::Principal {
        actor_id: user.id,
        authz_id: user.authz_id,
        name: user.username,
        actor_type: ActorType::User,
        org_id: org.map(|org| org.id.clone()),
    };
    Ok(Some((principal, key_name.to_string())))
}

fn parse_api_version(headers: &HeaderMap) -> Result<u8, String> {
    match headers.get("x-ops-server-api-version") {
        None => Ok(0),
        Some(value) => {
            let value = value.to_str().map_err(|_| "invalid".to_string())?;
            let version: i16 = value.trim().parse().map_err(|_| value.trim().to_string())?;
            if (i16::from(MIN_API_VERSION)..=i16::from(MAX_API_VERSION)).contains(&version) {
                Ok(u8::try_from(version).expect("the version passed the MIN..=MAX check"))
            } else {
                Err(value.trim().to_string())
            }
        }
    }
}

fn authentication_failure(user_id: &str) -> ApiError {
    ApiError::unauthorized_with(format!(
        "Failed to authenticate as '{user_id}'. Ensure that your node_name and client key are correct."
    ))
}

/// A missing or empty required signing header is a malformed request, not a
/// failed verification: upstream rejects the shape with `400` before the
/// signature is ever looked at. A missing signature line stays `401`, because
/// it takes the place of the signed value itself.
fn required_header(headers: &HeaderMap, name: &str) -> Result<String, ApiError> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
        .ok_or_else(|| ApiError::bad_request("Failed to authenticate"))
}

fn authorization_lines(headers: &HeaderMap) -> Result<Vec<&str>, ApiError> {
    let mut lines = Vec::new();
    for (name, value) in headers {
        let name = name.as_str();
        if let Some(index) = name.strip_prefix("x-ops-authorization-") {
            let index: usize = index.parse().map_err(|_| ApiError::unauthorized())?;
            let value = value.to_str().map_err(|_| ApiError::unauthorized())?;
            lines.push((index, value));
        }
    }
    lines.sort_by_key(|(index, _)| *index);
    Ok(lines.into_iter().map(|(_, value)| value).collect())
}

/// Liveness and metrics endpoints remain available while the API is drained
/// for maintenance, and so does the version manifest nginx answers itself.
fn is_maintenance_exempt(path: &str) -> bool {
    path == "/_status" || path == "/_stats" || path == "/version"
}

/// `/organizations/:org/users/:user/keys` exposes only GET handlers.
fn is_org_user_keys_path(path: &str) -> bool {
    let mut parts = path.trim_matches('/').split('/');
    parts.next() == Some("organizations")
        && parts.next().is_some_and(|part| !part.is_empty())
        && parts.next() == Some("users")
        && parts.next().is_some_and(|part| !part.is_empty())
        && parts.next() == Some("keys")
}

/// `/organizations/:org/data-collector` (exact, no trailing slash).
fn is_data_collector_path(path: &str) -> bool {
    let mut parts = path.trim_matches('/').split('/');
    parts.next() == Some("organizations")
        && parts.next().is_some_and(|part| !part.is_empty())
        && parts.next() == Some("data-collector")
        && parts.next().is_none()
}

/// `/organizations/:org/controls` (exact, no trailing slash).
fn is_controls_path(path: &str) -> bool {
    let mut parts = path.trim_matches('/').split('/');
    parts.next() == Some("organizations")
        && parts.next().is_some_and(|part| !part.is_empty())
        && parts.next() == Some("controls")
        && parts.next().is_none()
}

/// `/organizations/:org/mcp`.
///
/// The bypass runs whenever the path has that shape. Leading and trailing
/// slashes are trimmed for matching, so both `/organizations/acme/mcp/` and
/// `/organizations/acme/mcp` are bypassed; the route itself is mounted only
/// when `mcp.enabled`, so a disabled endpoint falls through to the router's
/// 404 instead of the signed-request middleware.
fn is_mcp_path(path: &str) -> bool {
    let mut parts = path.trim_matches('/').split('/');
    parts.next() == Some("organizations")
        && parts.next().is_some_and(|part| !part.is_empty())
        && parts.next() == Some("mcp")
        && parts.next().is_none()
}

/// `/organizations/:org/validate/<signed path>`.
///
/// Returns the path the request signature covers, or `None` when the request
/// is not a validation request. `chef_wm_validate` turns the wildcard match
/// back into an absolute path before handing it to signature verification.
fn validate_signed_path(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/organizations/")?;
    let (_org, rest) = rest.split_once('/')?;
    let rest = rest.strip_prefix("validate/")?;
    if rest.is_empty() {
        return None;
    }
    Some(format!("/{rest}"))
}

/// Methods accepted by internal resources that must answer 405 before
/// authentication.
///
/// Upstream resolves method dispatch before `is_authorized/2`, so an
/// unsupported method never verifies the signature. The gate only covers
/// routes that are actually unauthenticated-internal or read-only; ordinary
/// mutating routes that happen to share a path shape still authenticate
/// normally.
///
/// `HEAD` accompanies GET because axum routes it to the GET handler. The
/// router strips it from the generated `Allow` header.
fn internal_allowed_methods(path: &str) -> Option<&'static [&'static str]> {
    if validate_signed_path(path).is_some() {
        return Some(&["GET", "HEAD", "POST", "PUT", "DELETE"]);
    }
    if is_node_identifiers_path(path) || is_role_environment_path(path) {
        return Some(&["GET", "HEAD"]);
    }
    None
}

/// `/organizations/:org/nodes/:name/_identifiers`.
///
/// Only nodes are an upstream internal route. A broader `_identifiers` match
/// would bypass authentication for real mutating routes such as
/// `/data/:bag/_identifiers` or `/cookbooks/:cookbook/_identifiers`.
fn is_node_identifiers_path(path: &str) -> bool {
    let mut parts = path.trim_matches('/').split('/');
    parts.next() == Some("organizations")
        && parts.next().is_some_and(|part| !part.is_empty())
        && parts.next() == Some("nodes")
        && parts.next().is_some_and(|part| !part.is_empty())
        && parts.next() == Some("_identifiers")
        && parts.next().is_none()
}

/// The read-only role/environment run-list resources:
///
/// * `/organizations/:org/roles/:role/environments`
/// * `/organizations/:org/roles/:role/environments/:environment`
/// * `/organizations/:org/environments/:environment/roles/:role`
fn is_role_environment_path(path: &str) -> bool {
    let mut parts = path.trim_matches('/').split('/');
    if parts.next() != Some("organizations") {
        return false;
    }
    if parts.next().is_none_or(str::is_empty) {
        return false;
    }
    let (Some(third), Some(fourth), Some(fifth)) = (parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let sixth = parts.next();
    if parts.next().is_some() || fourth.is_empty() {
        return false;
    }
    if third == "roles" && fifth == "environments" {
        return sixth.is_none_or(|part| !part.is_empty());
    }
    third == "environments" && fifth == "roles" && sixth.is_some_and(|part| !part.is_empty())
}

/// `/organizations/:org/owners/:owner/compliance[/...]` and the legacy
/// `/compliance/organizations/:org/owners/:owner/compliance[/...]` spelling.
fn is_compliance_proxy_path(path: &str) -> bool {
    let parts: Vec<&str> = path
        .trim_matches('/')
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    let parts = if parts.first() == Some(&"compliance") {
        &parts[1..]
    } else {
        &parts[..]
    };
    parts.len() >= 5
        && parts.first() == Some(&"organizations")
        && parts.get(1).is_some_and(|part| !part.is_empty())
        && parts.get(2) == Some(&"owners")
        && parts.get(3).is_some_and(|part| !part.is_empty())
        && parts.get(4) == Some(&"compliance")
}

/// `/organizations/:org/required_recipe` (exact, no trailing slash).
fn is_required_recipe_path(path: &str) -> bool {
    let mut parts = path.trim_matches('/').split('/');
    parts.next() == Some("organizations")
        && parts.next().is_some_and(|part| !part.is_empty())
        && parts.next() == Some("required_recipe")
        && parts.next().is_none()
}

fn has_signing_headers(headers: &HeaderMap) -> bool {
    [
        "x-ops-sign",
        "x-ops-userid",
        "x-ops-timestamp",
        "x-ops-content-hash",
    ]
    .iter()
    .all(|name| headers.contains_key(*name))
        && headers
            .keys()
            .any(|name| name.as_str().starts_with("x-ops-authorization-"))
}

/// The client version headers, `X-Chef-Version` first.
fn client_version(headers: &HeaderMap) -> Option<&str> {
    ["x-chef-version", "x-cinc-version"]
        .iter()
        .find_map(|name| headers.get(*name).and_then(|value| value.to_str().ok()))
}

/// The landing page's static surface, answered by a dedicated nginx `location`.
pub(crate) fn is_static_asset_path(path: &str) -> bool {
    path == "/index.html"
        || path == "/favicon.svg"
        || path == "/css"
        || path.starts_with("/css/")
        || path == "/fonts"
        || path.starts_with("/fonts/")
}

/// Paths upstream answers from their own nginx `location`, before
/// `location /` can serve `index.html`.
fn is_nginx_only_path(path: &str) -> bool {
    is_static_asset_path(path)
        || path == "/version"
        || path == "/_status"
        || path == "/_stats"
        || path == "/server_api_version"
        || path == "/id"
        || path.starts_with("/id/")
        || path.starts_with("/bookshelf/")
        || validate_signed_path(path).is_some()
        || is_required_recipe_path(path)
        || is_data_collector_path(path)
        || is_mcp_path(path)
        || is_compliance_proxy_path(path)
}

/// `is_nginx_only_path` members that answer without any authenticated
/// principal.
///
/// The rest of them still verify a signature, because their handlers read the
/// authenticated principal or the nginx-owned token is only one part of the
/// gate.
fn is_unauthenticated_path(path: &str) -> bool {
    is_nginx_only_path(path)
        && validate_signed_path(path).is_none()
        && !is_required_recipe_path(path)
        && !is_data_collector_path(path)
        && !is_compliance_proxy_path(path)
}

/// Any `X-Ops-*` header marks a Chef client, even an incomplete signature.
fn has_api_headers(headers: &HeaderMap) -> bool {
    headers
        .keys()
        .any(|name| name.as_str().starts_with("x-ops-"))
}

/// No client marker and no signature header, on a path `location /` owns.
pub(crate) fn serves_landing_page(path: &str, headers: &HeaderMap) -> bool {
    client_version(headers).is_none() && !has_api_headers(headers) && !is_nginx_only_path(path)
}

fn organization_name_from_path(path: &str) -> Option<String> {
    let mut parts = path.trim_matches('/').split('/');
    let first = parts.next()?;
    if first == "compliance" {
        // The legacy chef-gate spelling is
        // `/compliance/organizations/:org/...`.
        if parts.next() != Some("organizations") {
            return None;
        }
    } else if first != "organizations" {
        return None;
    }
    parts
        .next()
        .filter(|part| !part.is_empty())
        .map(ToString::to_string)
}

/// Upstream's principal endpoint has no authentication (`auth_info` returns
/// `authorized`), so it must work for unassociated users and even for requests
/// whose signature cannot be verified.
fn is_principal_path(path: &str) -> bool {
    let mut parts = path.trim_matches('/').split('/');
    parts.next() == Some("organizations")
        && parts.next().is_some_and(|part| !part.is_empty())
        && parts.next() == Some("principals")
        && match parts.next() {
            None => true,
            Some(name) => !name.is_empty() && parts.next().is_none(),
        }
}

/// Match `routes.is_client_version_valid/2`: a version is accepted when its
/// major component is at or above the minimum, or when it is the legacy
/// `0.10.x` series.
fn chef_version_supported(version: &str, min_major: u32) -> bool {
    let mut parts = version.split('.');
    let Some(major) = parts.next().and_then(|part| part.parse::<u32>().ok()) else {
        return false;
    };
    let Some(minor) = parts.next().and_then(|part| part.parse::<u32>().ok()) else {
        return false;
    };
    // The upstream parser requires a third dot-delimited component.
    if parts.next().is_none() {
        return false;
    }
    major >= min_major || (major == 0 && minor == 10)
}

fn chef_version_error(version: &str) -> Response {
    let body = json!({
        "error": format!(
            "400 - Bad Request: Chef Client version {MIN_CHEF_VERSION} or higher required. Your version of Chef is {version}."
        )
    });
    (StatusCode::BAD_REQUEST, axum::Json(body)).into_response()
}

fn version_error(requested: &str) -> Response {
    let body = json!({
        "error": "invalid-x-ops-server-api-version",
        "message": format!("Specified version {requested} not supported"),
        "min_version": MIN_API_VERSION,
        "max_version": MAX_API_VERSION,
    });
    with_version_header(
        (StatusCode::NOT_ACCEPTABLE, axum::Json(body)).into_response(),
        requested,
        "-1",
    )
}

fn with_version_header(
    mut response: Response,
    requested: &str,
    response_version: &str,
) -> Response {
    let header = format!(
        r#"{{"min_version":"{MIN_API_VERSION}","max_version":"{MAX_API_VERSION}","request_version":"{requested}","response_version":"{response_version}"}}"#
    );
    if let Ok(value) = HeaderValue::from_str(&header) {
        response
            .headers_mut()
            .insert("x-ops-server-api-version", value);
    }
    normalize_allow_header(&mut response);
    response
}

/// Axum appends `HEAD` to `GET` routes and joins methods with commas. Erchef
/// lists only the methods declared by the webmachine resource, separated by
/// `", "`, so align the `Allow` header used by 405 responses.
pub(crate) fn normalize_allow_header(response: &mut Response) {
    let Some(value) = response.headers().get(axum::http::header::ALLOW) else {
        return;
    };
    let Ok(value) = value.to_str() else {
        return;
    };
    let methods: Vec<&str> = value
        .split(',')
        .map(str::trim)
        .filter(|method| !method.is_empty() && !method.eq_ignore_ascii_case("HEAD"))
        .collect();
    if let Ok(value) = HeaderValue::from_str(&methods.join(", ")) {
        response
            .headers_mut()
            .insert(axum::http::header::ALLOW, value);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        compression_candidate, first_header_value, is_compliance_proxy_path,
        is_compressible_content_type, organization_name_from_path, preferred_encoding,
        proxy_matches, valid_request_id, ResponseEncoding,
    };
    use axum::body::Body;
    use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
    use axum::response::Response;
    use std::net::SocketAddr;

    #[test]
    fn request_ids_are_bounded_visible_ascii() {
        assert!(valid_request_id("request-123"));
        assert!(valid_request_id("a1b2c3d4-e5f6-7890-abcd-ef1234567890"));
        assert!(!valid_request_id(""));
        assert!(!valid_request_id("has space"));
        assert!(!valid_request_id("tab\there"));
        assert!(!valid_request_id(&"a".repeat(201)));
    }

    #[test]
    fn forwarded_values_use_only_the_first_member() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-host",
            HeaderValue::from_static(" first.example , second.example "),
        );
        assert_eq!(
            first_header_value(&headers, "x-forwarded-host"),
            Some("first.example")
        );

        headers.insert(
            "x-forwarded-host",
            HeaderValue::from_static(", second.example"),
        );
        assert_eq!(first_header_value(&headers, "x-forwarded-host"), None);
    }

    #[test]
    fn proxy_matching_accepts_ips_cidrs_and_socket_addresses() {
        let peer = SocketAddr::from(([10, 1, 2, 3], 9000));
        assert!(proxy_matches(peer, "10.1.2.3"));
        assert!(proxy_matches(peer, "10.0.0.0/8"));
        assert!(proxy_matches(peer, "10.1.2.3:9000"));
        assert!(!proxy_matches(peer, "10.2.0.0/16"));
        assert!(!proxy_matches(peer, "not-an-address"));

        let peer = SocketAddr::from(([0xfd00, 0, 0, 0, 0, 0, 0, 1], 9000));
        assert!(proxy_matches(peer, "fd00::/8"));
        assert!(proxy_matches(peer, "fd00::1"));
        assert!(!proxy_matches(peer, "fe80::/10"));
    }

    #[test]
    fn encoding_negotiation_prefers_gzip_and_respects_zero_quality() {
        assert_eq!(preferred_encoding("gzip"), Some(ResponseEncoding::Gzip));
        assert_eq!(
            preferred_encoding("deflate"),
            Some(ResponseEncoding::Deflate)
        );
        assert_eq!(
            preferred_encoding("deflate, gzip;q=0.5"),
            Some(ResponseEncoding::Deflate)
        );
        assert_eq!(
            preferred_encoding("gzip;q=0.5, deflate;q=0.8"),
            Some(ResponseEncoding::Deflate)
        );
        assert_eq!(
            preferred_encoding("gzip;q=0, deflate;q=1"),
            Some(ResponseEncoding::Deflate)
        );
        assert_eq!(preferred_encoding("gzip;q=0, br"), None);
        assert_eq!(preferred_encoding("br"), None);
        assert_eq!(preferred_encoding("*"), Some(ResponseEncoding::Gzip));
        assert_eq!(preferred_encoding("identity"), None);
    }

    #[test]
    fn only_json_and_text_content_types_are_candidates() {
        assert!(is_compressible_content_type("application/json"));
        assert!(is_compressible_content_type(
            "application/json; charset=utf-8"
        ));
        assert!(is_compressible_content_type("application/vnd.api+json"));
        assert!(is_compressible_content_type("text/plain"));
        assert!(is_compressible_content_type("text/html; charset=utf-8"));
        assert!(!is_compressible_content_type("application/octet-stream"));
        assert!(!is_compressible_content_type("text/event-stream"));
        assert!(!is_compressible_content_type("image/png"));
    }

    #[test]
    fn already_encoded_partial_and_head_responses_are_skipped() {
        let mut response = Response::new(Body::from("{}"));
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        assert!(compression_candidate(&Method::GET, &response));

        response
            .headers_mut()
            .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        assert!(!compression_candidate(&Method::GET, &response));

        let mut response = Response::new(Body::from("{}"));
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        *response.status_mut() = StatusCode::PARTIAL_CONTENT;
        assert!(!compression_candidate(&Method::GET, &response));

        let mut response = Response::new(Body::from("{}"));
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        assert!(!compression_candidate(&Method::HEAD, &response));
    }

    #[test]
    fn extracts_the_organization_from_standard_and_legacy_compliance_paths() {
        assert_eq!(
            organization_name_from_path("/organizations/acme/nodes").as_deref(),
            Some("acme")
        );
        assert_eq!(
            organization_name_from_path("/compliance/organizations/acme/owners/foo/compliance")
                .as_deref(),
            Some("acme")
        );
        assert_eq!(organization_name_from_path("/users/alice"), None);
        assert_eq!(organization_name_from_path("/compliance/owners/acme"), None);
    }

    #[test]
    fn recognizes_both_compliance_proxy_spellings() {
        assert!(is_compliance_proxy_path(
            "/organizations/acme/owners/foo/compliance"
        ));
        assert!(is_compliance_proxy_path(
            "/compliance/organizations/acme/owners/foo/compliance/profile"
        ));
        assert!(!is_compliance_proxy_path(
            "/organizations/acme/owners/foo/nodes"
        ));
    }
}
