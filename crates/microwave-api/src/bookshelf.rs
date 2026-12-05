//! `Bookshelf` object storage: checksum lookups, uploads and downloads.
use crate::error::object_store_failure;
use crate::{ApiError, AppState};
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use chrono::{DateTime, Utc};
use microwave_objectstore::{
    bookshelf_token_expiry_valid, bookshelf_token_matches_at, checksum_md5_base64, md5_hex,
    unix_timestamp, ObjectMetadata, ObjectStoreError, DEFAULT_PRESIGN_EXPIRY_SECONDS,
};
use serde::Deserialize;
use std::sync::Arc;
use std::time::SystemTime;

/// Upload cap matching the upstream nginx `client_max_body_size 250m`.
///
/// The `ObjectStore` trait takes a byte slice, so the upload body is buffered
/// in memory and a single request can occupy up to this much RAM. The explicit
/// limit keeps that bound tight instead of inheriting axum's 2 MiB default;
/// larger requests are rejected with `413 Payload Too Large` before the
/// handler runs. Streaming the body into the local store would require a
/// file-based object-store API, which this layer does not expose yet.
pub const MAX_UPLOAD_BYTES: usize = 250 * 1024 * 1024;

/// Cache freshness for blob responses. Upstream emits the presigned URL's
/// expiry as `Cache-Control: max-age=...`; local tokens default to the same
/// lifetime, so the default presign lifetime is used here.
pub const CACHE_CONTROL_MAX_AGE: u64 = DEFAULT_PRESIGN_EXPIRY_SECONDS;

#[derive(Debug, Deserialize)]
pub(crate) struct TokenQuery {
    token: Option<String>,
    exp: Option<u64>,
}

/// Validate a local bookshelf token.
///
/// A missing or temporally invalid `exp` is a `403`; a well-formed token with a
/// bad signature remains a `401`, matching the historical behavior.
pub(crate) fn authorized(
    state: &AppState,
    method: &str,
    organization: &str,
    checksum: &str,
    query: &TokenQuery,
) -> Result<(), ApiError> {
    let Some(token) = query.token.as_deref() else {
        return Err(ApiError::forbidden());
    };
    let Some(expires_at) = query.exp else {
        return Err(ApiError::forbidden());
    };
    let now = unix_timestamp();
    if !bookshelf_token_expiry_valid(expires_at, now) {
        return Err(ApiError::forbidden());
    }

    // The reloader swaps this handle together with the local store, so a
    // rotated secret is honored without a restart.
    let secret = state.local_bookshelf_secret.load();
    if bookshelf_token_matches_at(
        secret.as_str(),
        method,
        organization,
        checksum,
        expires_at,
        token,
        now,
    ) {
        Ok(())
    } else {
        Err(ApiError::unauthorized())
    }
}

/// Build the bookshelf routes with the upstream upload cap.
pub fn routes(state: AppState) -> Router<AppState> {
    routes_with_limit(MAX_UPLOAD_BYTES, state)
}

/// Build the bookshelf routes with an explicit upload cap.
///
/// Exposed so tests can exercise the body-limit behavior without sending a
/// quarter-gigabyte request.
pub fn routes_with_limit(limit: usize, state: AppState) -> Router<AppState> {
    Router::new()
        .route(
            "/bookshelf/organizations/{organization}/checksums/{checksum}",
            get(download).put(upload).head(head).delete(delete_object),
        )
        .layer(axum::extract::DefaultBodyLimit::max(limit))
        .route_layer(axum::middleware::from_fn_with_state(
            state,
            crate::limits::layer::bookshelf_org_gate,
        ))
}

async fn download(
    State(state): State<AppState>,
    Path((organization, checksum)): Path<(String, String)>,
    Query(query): Query<TokenQuery>,
    request_headers: HeaderMap,
) -> Result<Response, ApiError> {
    authorized(&state, "GET", &organization, &checksum, &query)?;

    // The object-store trait returns a complete `Vec<u8>`, so the download is
    // buffered. Range requests slice the same buffer through `Bytes` instead
    // of copying the requested window, which keeps peak memory at one object
    // rather than one object plus the response body.
    // The trait is synchronous (std::fs in the local backend, blocking ureq in
    // the S3 backend), so the read must not run on a runtime worker.
    let (read, metadata) = {
        let state = state.clone();
        let organization = organization.clone();
        let checksum = checksum.clone();
        tokio::task::spawn_blocking(move || {
            let read = state.object_store.get(&organization, &checksum);
            let metadata = if read.is_ok() {
                object_metadata(&state, &organization, &checksum)
            } else {
                Ok(None)
            };
            (read, metadata)
        })
        .await
        .map_err(|_| ApiError::internal())?
    };
    let data = match read {
        Ok(data) => Bytes::from(data),
        Err(ObjectStoreError::NotFound) => return Err(ApiError::not_found("checksum not found")),
        Err(error) => {
            return Err(object_store_failure(
                &organization,
                "get",
                error,
                "blob download failed",
            ))
        }
    };
    // A metadata failure must not discard the bytes that were already read (on
    // the S3 backend it is a second network round trip). Serve the blob
    // without Last-Modified instead of answering 500.
    let metadata = match metadata {
        Ok(metadata) => metadata,
        Err(error) => {
            tracing::warn!(%error, "failed to read object metadata; continuing without it");
            None
        }
    };
    let headers = object_headers(&checksum, metadata);
    let total = u64::try_from(data.len()).expect("a usize fits into a u64");

    if let Some(range) = request_headers.get(header::RANGE) {
        let parsed = range
            .to_str()
            .ok()
            .and_then(|value| parse_range(value, total).ok());
        return Ok(match parsed {
            Some((start, end)) => partial_content(headers, &data, total, start, end),
            None => range_not_satisfiable(total),
        });
    }

    let mut headers = headers;
    headers.insert(header::CONTENT_LENGTH, content_length(total));
    Ok((headers, data).into_response())
}

async fn head(
    State(state): State<AppState>,
    Path((organization, checksum)): Path<(String, String)>,
    Query(query): Query<TokenQuery>,
) -> Result<Response, ApiError> {
    authorized(&state, "GET", &organization, &checksum, &query)?;
    let metadata = {
        let state = state.clone();
        let organization = organization.clone();
        let checksum = checksum.clone();
        tokio::task::spawn_blocking(move || object_metadata(&state, &organization, &checksum))
            .await
            .map_err(|_| ApiError::internal())?
    }
    .map_err(|error| {
        object_store_failure(&organization, "metadata", error, "object metadata failed")
    })?;
    let Some(metadata) = metadata else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    // A backend that cannot report metadata falls back to a zero length, which
    // would advertise an empty object. Size it with a single read.
    let metadata = if metadata.len == 0 {
        let state = state.clone();
        let organization = organization.clone();
        let checksum = checksum.clone();
        match tokio::task::spawn_blocking(move || state.object_store.get(&organization, &checksum))
            .await
            .map_err(|_| ApiError::internal())?
        {
            Ok(data) => ObjectMetadata {
                len: u64::try_from(data.len()).expect("a usize fits into a u64"),
                modified: metadata.modified,
            },
            Err(ObjectStoreError::NotFound) => return Ok(StatusCode::NOT_FOUND.into_response()),
            Err(_) => return Err(ApiError::internal()),
        }
    } else {
        metadata
    };
    let mut headers = object_headers(&checksum, Some(metadata));
    headers.insert(header::CONTENT_LENGTH, content_length(metadata.len));
    Ok((headers, StatusCode::OK).into_response())
}

async fn upload(
    State(state): State<AppState>,
    Path((organization, checksum)): Path<(String, String)>,
    Query(query): Query<TokenQuery>,
    body: Bytes,
) -> Result<Response, ApiError> {
    authorized(&state, "PUT", &organization, &checksum, &query)?;
    if md5_hex(&body) != checksum {
        return Ok(StatusCode::NOT_ACCEPTABLE.into_response());
    }
    let written = {
        let store = Arc::clone(&state.object_store);
        let organization = organization.clone();
        let checksum = checksum.clone();
        tokio::task::spawn_blocking(move || store.put(&organization, &checksum, &body))
            .await
            .map_err(|_| ApiError::internal())?
    };
    match written {
        Ok(()) => {
            let mut headers = HeaderMap::new();
            if let Some(etag) = etag_value(&checksum) {
                headers.insert(header::ETAG, etag);
            }
            Ok((headers, StatusCode::OK).into_response())
        }
        Err(ObjectStoreError::ChecksumMismatch) => Ok(StatusCode::NOT_ACCEPTABLE.into_response()),
        Err(_) => Err(ApiError::internal()),
    }
}

async fn delete_object(
    State(state): State<AppState>,
    Path((organization, checksum)): Path<(String, String)>,
    Query(query): Query<TokenQuery>,
) -> Result<Response, ApiError> {
    authorized(&state, "DELETE", &organization, &checksum, &query)?;
    let removed = {
        let store = Arc::clone(&state.object_store);
        let organization = organization.clone();
        let checksum = checksum.clone();
        tokio::task::spawn_blocking(move || store.delete(&organization, &checksum))
            .await
            .map_err(|_| ApiError::internal())?
    };
    removed.map_err(|_| ApiError::internal())?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Fetch metadata, falling back to a plain existence check for backends that
/// cannot report it. `None` means the object is absent.
///
/// A backend error other than `NotFound` (an organization without a bucket in
/// particular) is returned as `Err` so the caller can answer `500` instead of
/// pretending the blob is gone.
fn object_metadata(
    state: &AppState,
    organization: &str,
    checksum: &str,
) -> Result<Option<ObjectMetadata>, ObjectStoreError> {
    match state.object_store.metadata(organization, checksum) {
        Ok(Some(metadata)) => Ok(Some(metadata)),
        Ok(None) => {
            if state.object_store.exists(organization, checksum) {
                Ok(Some(ObjectMetadata::default()))
            } else {
                Ok(None)
            }
        }
        Err(ObjectStoreError::NotFound) => Ok(None),
        Err(error) => Err(error),
    }
}

fn object_headers(checksum: &str, metadata: Option<ObjectMetadata>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Some(etag) = etag_value(checksum) {
        headers.insert(header::ETAG, etag);
    }
    if let Some(modified) = metadata.and_then(|metadata| metadata.modified) {
        if let Ok(value) = HeaderValue::from_str(&http_date(modified)) {
            headers.insert(header::LAST_MODIFIED, value);
        }
    }
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_str(&format!("max-age={CACHE_CONTROL_MAX_AGE}"))
            .expect("constant cache-control value is a valid header"),
    );
    headers
}

/// Parse a single `Range` header value against a representation of `len`
/// bytes.
///
/// Returns the inclusive `(start, end)` pair. Multi-range requests and
/// malformed or unsatisfiable ranges return `Err(())`, which the handler maps
/// to `416` with `Content-Range: bytes */len`.
fn parse_range(value: &str, len: u64) -> Result<(u64, u64), ()> {
    let spec = value.trim().strip_prefix("bytes=").ok_or(())?;
    if spec.contains(',') || len == 0 {
        return Err(());
    }
    let (start_text, end_text) = spec.split_once('-').ok_or(())?;

    if start_text.is_empty() {
        // Suffix range: `bytes=-N` returns the final N bytes. A suffix larger
        // than the object is clamped to the whole object.
        let suffix: u64 = end_text.parse().map_err(|_| ())?;
        if suffix == 0 {
            return Err(());
        }
        return Ok((len.saturating_sub(suffix), len - 1));
    }

    let start: u64 = start_text.parse().map_err(|_| ())?;
    if start >= len {
        return Err(());
    }
    let end = if end_text.is_empty() {
        len - 1
    } else {
        end_text.parse::<u64>().map_err(|_| ())?.min(len - 1)
    };
    if end < start {
        return Err(());
    }
    Ok((start, end))
}

fn partial_content(
    mut headers: HeaderMap,
    data: &Bytes,
    total: u64,
    start: u64,
    end: u64,
) -> Response {
    let length = end - start + 1;
    headers.insert(header::CONTENT_LENGTH, content_length(length));
    headers.insert(
        header::CONTENT_RANGE,
        HeaderValue::from_str(&format!("bytes {start}-{end}/{total}"))
            .expect("content-range is a valid header"),
    );
    let start = usize::try_from(start).expect("the range start is bounded by the body length");
    let end = usize::try_from(end).expect("the range end is bounded by the body length");
    let body = data.slice(start..=end);
    (StatusCode::PARTIAL_CONTENT, headers, body).into_response()
}

fn range_not_satisfiable(total: u64) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    headers.insert(
        header::CONTENT_RANGE,
        HeaderValue::from_str(&format!("bytes */{total}"))
            .expect("content-range is a valid header"),
    );
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
    (StatusCode::RANGE_NOT_SATISFIABLE, headers).into_response()
}

fn content_length(value: u64) -> HeaderValue {
    HeaderValue::from_str(&value.to_string()).expect("decimal length is a valid header")
}

/// S3-style quoted `ETag` built from the checksum's MD5 digest.
fn etag_value(checksum: &str) -> Option<HeaderValue> {
    let digest = checksum_md5_base64(checksum)?;
    HeaderValue::from_str(&format!("\"{digest}\"")).ok()
}

fn http_date(time: SystemTime) -> String {
    let time: DateTime<Utc> = time.into();
    time.format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

/// The checksums listed in a sandbox upload request body.
///
/// # Errors
///
/// Returns `400 Bad Request` when `checksums` is missing, empty, not an object,
/// maps a checksum to a non-null value, or names something that is not a
/// lowercase MD5 hex digest.
pub fn checksums_from_body(body: &serde_json::Value) -> Result<Vec<String>, ApiError> {
    let checksums = body
        .get("checksums")
        .ok_or_else(|| ApiError::bad_request("Field 'checksums' missing"))?
        .as_object()
        .ok_or_else(|| ApiError::bad_request("Bad checksums!"))?;
    if checksums.is_empty() {
        return Err(ApiError::bad_request("Bad checksums!"));
    }
    let mut result = Vec::with_capacity(checksums.len());
    for (checksum, value) in checksums {
        if !value.is_null() || !is_md5_hex(checksum) {
            return Err(ApiError::bad_request("Bad checksums!"));
        }
        result.push(checksum.clone());
    }
    Ok(result)
}

fn is_md5_hex(value: &str) -> bool {
    // Lowercase only: the upload path compares the client's checksum with the
    // lowercase hex it computes, so an uppercase key could never be fulfilled.
    value.len() == 32
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// The sandbox `checksums` document: one entry per checksum, with a presigned
/// `PUT` URL when the blob still has to be uploaded.
///
/// # Errors
///
/// Returns the object-store error when a presigned URL cannot be produced.
pub fn checksum_map(
    checks: Vec<microwave_store::SandboxCheck>,
    state: &AppState,
    org_id: &str,
) -> Result<serde_json::Value, ObjectStoreError> {
    let mut map = serde_json::Map::new();
    for check in checks {
        let entry = if check.needs_upload {
            serde_json::json!({
                "needs_upload": true,
                "url": state
                    .object_store
                    .presigned_url("PUT", org_id, &check.checksum)?,
            })
        } else {
            serde_json::json!({ "needs_upload": false })
        };
        map.insert(check.checksum, entry);
    }
    Ok(serde_json::Value::Object(map))
}

#[cfg(test)]
mod tests {
    use super::{authorized, TokenQuery};
    use crate::AppState;
    use microwave_config::Config;
    use microwave_metrics::Metrics;
    use microwave_objectstore::{bookshelf_token, unix_timestamp, LocalObjectStore, ObjectStore};
    use microwave_store::SqliteStore;
    use std::sync::Arc;

    fn state(secret: &str) -> AppState {
        let mut config = Config::default();
        config.object_store.secret = Some(secret.to_string());
        let store = Arc::new(SqliteStore::open_in_memory().unwrap());
        let object_store: Arc<dyn ObjectStore + Send + Sync> =
            Arc::new(LocalObjectStore::new("/nonexistent", secret, "http://test"));
        AppState::with_metrics(
            store,
            Arc::new(config),
            object_store,
            Arc::new(Metrics::new()),
        )
        .unwrap()
    }

    /// The verifier reads the shared handle, so a reload that stores a rotated
    /// secret takes effect without rebuilding the application state.
    #[test]
    fn authorized_follows_the_shared_secret_handle() {
        let checksum = "0123456789abcdef0123456789abcdef";
        let state = state("old-secret");
        let expires_at = unix_timestamp() + 60;
        let query = |token: String| TokenQuery {
            token: Some(token),
            exp: Some(expires_at),
        };
        let old = bookshelf_token("old-secret", "GET", "acme", checksum, expires_at);
        assert!(authorized(&state, "GET", "acme", checksum, &query(old.clone())).is_ok());

        state
            .local_bookshelf_secret
            .store(Arc::new("rotated-secret".to_string()));

        assert!(authorized(&state, "GET", "acme", checksum, &query(old)).is_err());
        let new = bookshelf_token("rotated-secret", "GET", "acme", checksum, expires_at);
        assert!(authorized(&state, "GET", "acme", checksum, &query(new)).is_ok());
    }
}
