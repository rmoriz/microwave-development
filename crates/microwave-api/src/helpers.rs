//! Shared handler helpers: authorization checks, URL building and request
//! parsing.
use crate::{ApiError, AppState, AuthContext};
use axum::http::{header, HeaderMap, HeaderValue};
use microwave_store::{Org, Permission};
use serde_json::Value;
use std::fmt::Write as _;

/// The organization the request is scoped to.
///
/// # Errors
///
/// Returns `400 Bad Request` when the request carries no organization, which is
/// the case for the global `/users` and `/organizations` routes.
pub fn organization(auth: &AuthContext) -> Result<&Org, ApiError> {
    auth.org
        .as_ref()
        .ok_or_else(|| ApiError::bad_request("organization is required"))
}

/// The absolute base URL of this server for the current request.
///
/// Trusted `X-Forwarded-Host`/`X-Forwarded-Proto` headers win over the `Host`
/// header and the listener configuration, so absolute links stay correct behind
/// a reverse proxy.
pub fn base_url(headers: &HeaderMap, state: &AppState) -> String {
    // Forwarded headers are single-valued at this point: the HTTP edge
    // normalizes trusted proxies and removes them from untrusted peers. Still
    // take the first list member so direct helper callers never produce a
    // malformed URL from a comma-separated proxy chain.
    let host = first_forwarded(headers, "x-forwarded-host")
        .and_then(valid_host)
        .or_else(|| {
            headers
                .get("host")
                .and_then(|value| value.to_str().ok())
                .map(str::trim)
                .and_then(valid_host)
        })
        .unwrap_or(state.config.server.bind.as_str());
    // A reverse proxy that terminates TLS advertises the original scheme.
    // Without that header, follow the listener's own configuration so URLs
    // returned by the native TLS listener are https.
    let proto = first_forwarded(headers, "x-forwarded-proto")
        .filter(|value| value.eq_ignore_ascii_case("http") || value.eq_ignore_ascii_case("https"))
        .map_or_else(
            || {
                if state.config.server.tls.is_enabled() {
                    "https".to_string()
                } else {
                    "http".to_string()
                }
            },
            str::to_ascii_lowercase,
        );
    format!("{proto}://{host}")
}

fn first_forwarded<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)?
        .to_str()
        .ok()?
        .split(',')
        .next()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn valid_host(value: &str) -> Option<&str> {
    if value.bytes().any(|byte| !(0x21..=0x7e).contains(&byte)) {
        return None;
    }
    let authority: axum::http::uri::Authority = value.parse().ok()?;
    (!authority.as_str().contains('@')).then_some(value)
}

/// Build the `Location` header for a 201 response.
///
/// Upstream's `create_from_json/3` sets `Location` to the absolute URI of the
/// newly created (or renamed) resource. Handlers must keep their JSON body
/// unchanged and only attach this header.
///
/// # Errors
///
/// Returns `500 Internal Server Error` when the encoded URI is not a valid
/// header value.
pub fn location_headers(uri: &str) -> Result<HeaderMap, ApiError> {
    // RFC 7231 defines `Location` as a URI-reference, i.e. ASCII. Data bag
    // names may contain Unicode, so percent-encode anything outside the URI
    // character set instead of emitting raw UTF-8 for strict clients.
    let value =
        HeaderValue::from_str(&encode_uri_reference(uri)).map_err(|_| ApiError::internal())?;
    let mut headers = HeaderMap::new();
    headers.insert(header::LOCATION, value);
    Ok(headers)
}

/// Percent-encode every byte a URI reference cannot carry unencoded.
fn encode_uri_reference(uri: &str) -> String {
    let mut encoded = String::with_capacity(uri.len());
    for byte in uri.bytes() {
        // `%` is kept so an already-encoded value is not double-encoded.
        let allowed = byte.is_ascii_graphic()
            && !matches!(
                byte,
                b'"' | b'<' | b'>' | b'\\' | b'^' | b'`' | b'{' | b'|' | b'}'
            );
        if allowed {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

/// The `authz_id` of the named organization container.
///
/// # Errors
///
/// Returns `404 Not Found` when the container does not exist, or the store
/// error wrapped as `500`.
pub async fn container_authz(
    state: &AppState,
    org: &Org,
    container_name: &str,
) -> Result<String, ApiError> {
    Ok(state
        .store
        .find_container(&org.id, container_name)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found(format!("container {container_name}")))?
        .authz_id)
}

/// Require `permission` on the given authorization object.
///
/// The configured superuser bypasses the check.
///
/// # Errors
///
/// Returns `403 Forbidden` when the principal lacks the permission, or the
/// store error wrapped as `500`.
pub async fn require_permission(
    state: &AppState,
    auth: &AuthContext,
    target_authz_id: &str,
    permission: Permission,
) -> Result<(), ApiError> {
    if is_superuser(auth) {
        return Ok(());
    }
    if state
        .store
        .check_permission(&auth.principal.authz_id, target_authz_id, permission)
        .await
        .map_err(ApiError::from)?
    {
        Ok(())
    } else {
        Err(ApiError::forbidden_with(format!(
            "missing {} permission",
            permission.as_str()
        )))
    }
}

/// Whether the request authenticated as the configured platform superuser.
pub fn is_superuser(auth: &AuthContext) -> bool {
    auth.is_superuser
}

/// Whether `username` is the configured bootstrap superuser.
///
/// The comparison is exact: usernames are case-sensitive and unique, so a
/// lookalike account with different casing is an ordinary user.
pub fn is_configured_superuser(state: &AppState, username: &str) -> bool {
    username == state.config.auth.superuser_name
}

/// Require a permission on one of the global containers.
///
/// Upstream authorizes `GET/POST /users` and `GET/POST /organizations` through
/// the `users` and `organizations` containers; the superuser bypasses the
/// check like it does everywhere else.
///
/// # Errors
///
/// Returns `500` when the global container row is missing (a bootstrap that did
/// not complete) and otherwise what [`require_permission`] returns.
pub async fn require_global_container_permission(
    state: &AppState,
    auth: &AuthContext,
    container: &str,
    permission: Permission,
) -> Result<(), ApiError> {
    if is_superuser(auth) {
        return Ok(());
    }
    let container = state
        .store
        .find_global_container(container)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| {
            // The row is created by the bootstrap; log it instead of turning a
            // broken installation into an unexplained 500.
            tracing::error!(
                container,
                "global container is missing; the bootstrap did not complete"
            );
            ApiError::internal()
        })?;
    require_permission(state, auth, &container.authz_id, permission).await
}

/// Require the configured platform superuser.
///
/// # Errors
///
/// Returns `403 Forbidden` for every other principal.
pub fn require_superuser(auth: &AuthContext) -> Result<(), ApiError> {
    if is_superuser(auth) {
        Ok(())
    } else {
        Err(ApiError::forbidden())
    }
}

/// Validate a `public_key` member. A missing or JSON null value means "no key
/// was supplied"; every other value must be a valid PEM public key.
///
/// # Errors
///
/// Returns `400 Bad Request` when `public_key` is neither absent nor a valid
/// PEM public key.
pub fn parse_public_key(body: &Value) -> Result<Option<String>, ApiError> {
    match body.get("public_key") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => {
            if value.trim().is_empty() {
                return Err(ApiError::bad_request("Field 'public_key' is invalid"));
            }
            microwave_crypto::parse_public_key_pem(value.trim())
                .map_err(|_| ApiError::bad_request("Field 'public_key' is invalid"))?;
            Ok(Some(value.clone()))
        }
        Some(_) => Err(ApiError::bad_request("Field 'public_key' is invalid")),
    }
}

#[cfg(test)]
mod tests {
    use super::base_url;
    use crate::AppState;
    use axum::http::{HeaderMap, HeaderValue};
    use microwave_config::Config;
    use microwave_objectstore::{LocalObjectStore, ObjectStore};
    use microwave_store::SqliteStore;
    use std::sync::Arc;

    fn plain_state() -> AppState {
        state_from(Config::default())
    }

    fn tls_state() -> AppState {
        let mut config = Config::default();
        config.server.tls.cert_path = Some("/tmp/tls.crt".into());
        config.server.tls.key_path = Some("/tmp/tls.key".into());
        state_from(config)
    }

    fn state_from(config: Config) -> AppState {
        let store = Arc::new(SqliteStore::open_in_memory().unwrap());
        let object_store: Arc<dyn ObjectStore + Send + Sync> = Arc::new(LocalObjectStore::new(
            std::env::temp_dir().join("mw-helpers-test"),
            "secret",
            "http://0.0.0.0:8000",
        ));
        AppState::from_sqlite(store, Arc::new(config), object_store).unwrap()
    }

    fn headers(host: Option<&str>, proto: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(host) = host {
            headers.insert("host", HeaderValue::from_str(host).unwrap());
        }
        if let Some(proto) = proto {
            headers.insert("x-forwarded-proto", HeaderValue::from_str(proto).unwrap());
        }
        headers
    }

    #[test]
    fn base_url_uses_https_for_a_native_tls_listener() {
        assert_eq!(
            base_url(&headers(Some("chef.example.com"), None), &tls_state()),
            "https://chef.example.com"
        );
    }

    #[test]
    fn base_url_falls_back_to_the_configured_bind() {
        assert_eq!(
            base_url(&headers(None, None), &tls_state()),
            "https://0.0.0.0:8000"
        );
        assert_eq!(
            base_url(&headers(None, None), &plain_state()),
            "http://0.0.0.0:8000"
        );
    }

    #[test]
    fn forwarded_proto_still_wins_behind_a_proxy() {
        assert_eq!(
            base_url(
                &headers(Some("chef.example.com"), Some("http")),
                &tls_state()
            ),
            "http://chef.example.com"
        );
        assert_eq!(
            base_url(
                &headers(Some("chef.example.com"), Some("https")),
                &plain_state()
            ),
            "https://chef.example.com"
        );
    }

    #[test]
    fn forwarded_host_still_wins() {
        let mut headers = headers(Some("internal:8000"), None);
        headers.insert(
            "x-forwarded-host",
            HeaderValue::from_static("chef.example.com"),
        );
        assert_eq!(base_url(&headers, &tls_state()), "https://chef.example.com");
    }
}

#[cfg(test)]
mod header_tests {
    use super::{encode_uri_reference, location_headers};

    #[test]
    fn location_percent_encodes_unicode_and_keeps_existing_escapes() {
        let headers = location_headers("http://chef.example/data/ünicode%20name").unwrap();
        assert_eq!(
            headers.get("location").unwrap().to_str().unwrap(),
            "http://chef.example/data/%C3%BCnicode%20name"
        );
    }

    #[test]
    fn ascii_paths_and_queries_are_unchanged() {
        assert_eq!(
            encode_uri_reference("http://chef.example/organizations/acme/nodes/web1"),
            "http://chef.example/organizations/acme/nodes/web1"
        );
        assert_eq!(
            encode_uri_reference("http://chef.example/a?b=c&d=e"),
            "http://chef.example/a?b=c&d=e"
        );
    }
}
