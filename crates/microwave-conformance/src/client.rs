//! Signed Chef HTTP client, response wrapper and redacted request trace.

use crate::HarnessError;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use chrono::{SecondsFormat, Utc};
use microwave_crypto::{sign_request, CanonicalRequest, SignVersion};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, ACCEPT, CONTENT_TYPE};
use serde_json::Value;
use std::io::Write as _;
use std::sync::{Arc, Mutex};
use std::time::Instant;

const MAX_TRACE_BODY_CHARS: usize = 4096;
const SIGNATURE_CHUNK_BYTES: usize = 60;

/// Per-client protocol settings sent alongside every signed request.
#[derive(Debug, Clone)]
pub struct SigningOptions {
    /// Signature protocol version (`X-Ops-Sign`).
    pub version: SignVersion,
    /// Chef client version sent as `X-Chef-Version`.
    pub chef_version: String,
    /// Server API version sent as `X-Ops-Server-API-Version`.
    pub api_version: String,
}

impl Default for SigningOptions {
    fn default() -> Self {
        Self {
            version: SignVersion::V1_3,
            chef_version: String::from("18.10.17"),
            api_version: String::from("0"),
        }
    }
}

/// A received HTTP response with its status, headers and raw body.
#[derive(Debug)]
pub struct HttpResponse {
    /// Numeric HTTP status code.
    pub status: u16,
    /// Response headers as received.
    pub headers: HeaderMap,
    /// Raw response body bytes.
    pub body: Vec<u8>,
}

impl HttpResponse {
    /// Parses the response body as JSON.
    ///
    /// # Errors
    ///
    /// Returns [`HarnessError::Protocol`] when the body is not valid JSON.
    pub fn json(&self) -> Result<Value, HarnessError> {
        serde_json::from_slice(&self.body).map_err(|error| {
            HarnessError::Protocol(format!(
                "response body is not valid JSON: {error}; body: {}",
                truncate_chars(&String::from_utf8_lossy(&self.body), 512)
            ))
        })
    }

    /// Decodes the response body as UTF-8 text.
    ///
    /// # Errors
    ///
    /// Returns [`HarnessError::Protocol`] when the body is not valid UTF-8.
    pub fn text(&self) -> Result<String, HarnessError> {
        String::from_utf8(self.body.clone()).map_err(|error| {
            HarnessError::Protocol(format!("response body is not valid UTF-8: {error}"))
        })
    }

    /// Panics unless the response status equals `expected`.
    ///
    /// # Panics
    ///
    /// Panics with the actual status and a body snippet when the status
    /// differs from `expected`.
    #[expect(
        clippy::return_self_not_must_use,
        reason = "assert_status is called for its panic side effect and callers may ignore the returned response"
    )]
    pub fn assert_status(self, expected: u16) -> Self {
        assert_eq!(
            self.status,
            expected,
            "unexpected HTTP status {} (expected {}); body: {}",
            self.status,
            expected,
            truncate_chars(&String::from_utf8_lossy(&self.body), 1024)
        );
        self
    }
}

/// A signed Chef HTTP client bound to one base URL, user and private key.
///
/// Every request is signed with `microwave_crypto::sign_request` and appended
/// to the shared `http.jsonl` trace without signing headers or secrets.
#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    base_url: String,
    user_id: String,
    private_key_pem: String,
    signing: SigningOptions,
    trace: Arc<Mutex<std::fs::File>>,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("http", &self.http)
            .field("base_url", &self.base_url)
            .field("user_id", &self.user_id)
            .field("private_key_pem", &"[redacted]")
            .field("signing", &self.signing)
            .field("trace", &self.trace)
            .finish()
    }
}

struct PreparedRequest {
    method: reqwest::Method,
    method_name: String,
    path: String,
    url: String,
    headers: HeaderMap,
}

impl Client {
    pub(crate) fn new(
        base_url: &str,
        user_id: String,
        private_key_pem: String,
        signing: SigningOptions,
        trace: Arc<Mutex<std::fs::File>>,
    ) -> Self {
        let mut builder = reqwest::Client::builder();
        if is_loopback_url(base_url) {
            builder = builder.no_proxy();
        }
        let http = builder.build().unwrap_or_else(|_| reqwest::Client::new());
        Self {
            http,
            base_url: base_url.trim_end_matches('/').to_string(),
            user_id,
            private_key_pem,
            signing,
            trace,
        }
    }

    /// Sends a signed request with an optional raw body.
    ///
    /// # Errors
    ///
    /// Returns [`HarnessError::Config`] for an invalid method or header value,
    /// [`HarnessError::Crypto`] when signing fails, and [`HarnessError::Http`]
    /// when the request cannot be sent or the body cannot be read.
    pub async fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
    ) -> Result<HttpResponse, HarnessError> {
        let prepared = self.prepare(method, path, body)?;
        let started = Instant::now();
        let response = self.request_builder(&prepared, body).send().await?;
        let status = response.status().as_u16();
        let response_headers = response.headers().clone();
        let response_body = response.bytes().await?.to_vec();
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        self.record_trace(
            &prepared.method_name,
            &prepared.path,
            status,
            duration_ms,
            body,
            &response_body,
        );

        Ok(HttpResponse {
            status,
            headers: response_headers,
            body: response_body,
        })
    }

    /// Opens a signed `GET` and returns the response before reading its body.
    ///
    /// The caller reads the body incrementally with
    /// [`reqwest::Response::chunk`], for example for an SSE stream. The trace
    /// records the response head with `"[streaming]"` as its body.
    ///
    /// # Errors
    ///
    /// Returns [`HarnessError::Config`] for an invalid path or [`HarnessError::Crypto`]
    /// when signing fails, and [`HarnessError::Http`] when the request cannot be
    /// sent.
    pub async fn get_stream(&self, path: &str) -> Result<reqwest::Response, HarnessError> {
        self.get_stream_with_headers(path, &[]).await
    }

    /// Opens a signed `GET` with extra unsigned request headers and returns the
    /// response before reading its body.
    ///
    /// Extra headers are appended after the signed Chef headers, for example
    /// `Last-Event-ID` for an SSE resume. The response body is not buffered;
    /// read it incrementally with [`reqwest::Response::chunk`].
    ///
    /// # Errors
    ///
    /// Returns [`HarnessError::Config`] for an invalid path or extra header
    /// name/value, [`HarnessError::Crypto`] when signing fails, and
    /// [`HarnessError::Http`] when the request cannot be sent.
    pub async fn get_stream_with_headers(
        &self,
        path: &str,
        headers: &[(&str, &str)],
    ) -> Result<reqwest::Response, HarnessError> {
        let prepared = self.prepare("GET", path, None)?;
        let mut builder = self.request_builder(&prepared, None);
        for (name, value) in headers {
            let name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|error| HarnessError::Config(format!("invalid header name: {error}")))?;
            let value = HeaderValue::from_str(value)
                .map_err(|error| HarnessError::Config(format!("invalid header value: {error}")))?;
            builder = builder.header(name, value);
        }
        let started = Instant::now();
        let response = builder.send().await?;
        let status = response.status().as_u16();
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        self.record_trace(
            &prepared.method_name,
            &prepared.path,
            status,
            duration_ms,
            None,
            b"[streaming]",
        );

        Ok(response)
    }

    fn prepare(
        &self,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
    ) -> Result<PreparedRequest, HarnessError> {
        let method = reqwest::Method::from_bytes(method.trim().to_ascii_uppercase().as_bytes())
            .map_err(|error| HarnessError::Config(format!("invalid HTTP method: {error}")))?;
        let path = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("/{path}")
        };
        let sign_path = path.split('?').next().unwrap_or(&path);
        let body_bytes = body.unwrap_or_default();
        let timestamp = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);

        let auth = sign_request(
            &self.private_key_pem,
            &CanonicalRequest {
                method: method.as_str(),
                path: sign_path,
                body: body_bytes,
                user_id: &self.user_id,
                timestamp: &timestamp,
                api_version: Some(&self.signing.api_version),
                version: self.signing.version,
            },
        )?;

        let headers = self.build_headers(&auth, &timestamp)?;
        let url = format!("{}{}", self.base_url, path);
        let method_name = method.as_str().to_ascii_uppercase();
        Ok(PreparedRequest {
            method,
            method_name,
            path,
            url,
            headers,
        })
    }

    fn request_builder(
        &self,
        prepared: &PreparedRequest,
        body: Option<&[u8]>,
    ) -> reqwest::RequestBuilder {
        let mut builder = self.http.request(prepared.method.clone(), &prepared.url);
        for (name, value) in &prepared.headers {
            builder = builder.header(name, value);
        }
        if let Some(bytes) = body {
            builder = builder.body(bytes.to_vec());
        }
        builder
    }

    /// Sends a signed `GET` request.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::request`].
    pub async fn get(&self, path: &str) -> Result<HttpResponse, HarnessError> {
        self.request("GET", path, None).await
    }

    /// Sends a signed `POST` with a JSON body.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::request`], plus
    /// [`HarnessError::Protocol`] if the JSON body cannot be serialized.
    pub async fn post_json(&self, path: &str, body: &Value) -> Result<HttpResponse, HarnessError> {
        self.send_json("POST", path, body).await
    }

    /// Sends a signed `PUT` with a JSON body.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::post_json`].
    pub async fn put_json(&self, path: &str, body: &Value) -> Result<HttpResponse, HarnessError> {
        self.send_json("PUT", path, body).await
    }

    /// Sends a signed `DELETE` request.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::request`].
    pub async fn delete(&self, path: &str) -> Result<HttpResponse, HarnessError> {
        self.request("DELETE", path, None).await
    }

    async fn send_json(
        &self,
        method: &str,
        path: &str,
        body: &Value,
    ) -> Result<HttpResponse, HarnessError> {
        let encoded = serde_json::to_vec(body).map_err(|error| {
            HarnessError::Protocol(format!("failed to serialize JSON body: {error}"))
        })?;
        self.request(method, path, Some(&encoded)).await
    }

    fn build_headers(
        &self,
        auth: &microwave_crypto::AuthHeaders,
        timestamp: &str,
    ) -> Result<HeaderMap, HarnessError> {
        let mut headers = HeaderMap::new();
        let mut insert = |name: HeaderName, value: &str| -> Result<(), HarnessError> {
            let header_value = HeaderValue::from_str(value).map_err(|error| {
                HarnessError::Config(format!("invalid header value for {name}: {error}"))
            })?;
            headers.insert(name, header_value);
            Ok(())
        };

        insert(CONTENT_TYPE, "application/json")?;
        insert(ACCEPT, "application/json")?;
        insert(
            HeaderName::from_static("x-chef-version"),
            &self.signing.chef_version,
        )?;
        insert(
            HeaderName::from_static("x-ops-server-api-version"),
            &self.signing.api_version,
        )?;
        insert(
            HeaderName::from_static("x-ops-sign"),
            sign_header(self.signing.version),
        )?;
        insert(HeaderName::from_static("x-ops-userid"), &self.user_id)?;
        insert(HeaderName::from_static("x-ops-timestamp"), timestamp)?;
        insert(
            HeaderName::from_static("x-ops-content-hash"),
            &auth.content_hash,
        )?;

        let encoded = STANDARD.encode(&auth.signature);
        for (index, chunk) in encoded.as_bytes().chunks(SIGNATURE_CHUNK_BYTES).enumerate() {
            let chunk = std::str::from_utf8(chunk).map_err(|error| {
                HarnessError::Protocol(format!("signature is not ASCII: {error}"))
            })?;
            let name =
                HeaderName::from_bytes(format!("x-ops-authorization-{}", index + 1).as_bytes())
                    .map_err(|error| {
                        HarnessError::Config(format!("invalid header name: {error}"))
                    })?;
            insert(name, chunk)?;
        }
        Ok(headers)
    }

    fn record_trace(
        &self,
        method: &str,
        path: &str,
        status: u16,
        duration_ms: u64,
        request_body: Option<&[u8]>,
        response_body: &[u8],
    ) {
        let request_value = request_body.map_or(Value::String(String::new()), trace_body);
        let entry = serde_json::json!({
            "method": method,
            "path": path,
            "status": status,
            "duration_ms": duration_ms,
            "request_body": request_value,
            "response_body": trace_body(response_body),
        });
        let line = entry.to_string();
        let mut file = match self.trace.lock() {
            Ok(file) => file,
            Err(poisoned) => poisoned.into_inner(),
        };
        let _ = writeln!(file, "{line}");
    }
}

fn sign_header(version: SignVersion) -> &'static str {
    match version {
        SignVersion::V1_0 => "algorithm=sha1;version=1.0;",
        SignVersion::V1_1 => "algorithm=sha1;version=1.1;",
        SignVersion::V1_3 => "algorithm=sha256;version=1.3;",
    }
}

fn is_loopback_url(base_url: &str) -> bool {
    let authority = base_url
        .split_once("://")
        .map_or(base_url, |(_, rest)| rest);
    let authority = authority.split(['/', '?', '#']).next().unwrap_or(authority);
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(rest) = authority.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else {
        authority.split(':').next().unwrap_or(authority)
    };
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

fn trace_body(bytes: &[u8]) -> Value {
    let text = String::from_utf8_lossy(bytes);
    if let Ok(mut value) = serde_json::from_str::<Value>(&text) {
        redact_value(&mut value);
        let serialized = value.to_string();
        if serialized.chars().count() <= MAX_TRACE_BODY_CHARS {
            return value;
        }
        return Value::String(truncate_chars(&serialized, MAX_TRACE_BODY_CHARS));
    }
    Value::String(truncate_chars(&text, MAX_TRACE_BODY_CHARS))
}

fn redact_value(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                if is_sensitive_key(key) {
                    *child = Value::String(String::from("[redacted]"));
                } else {
                    redact_value(child);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_value(item);
            }
        }
        _ => {}
    }
}

fn is_sensitive_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    ["password", "private_key", "secret", "authorization"]
        .iter()
        .any(|part| lower.contains(part))
}

fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    text.chars().take(limit).collect()
}

#[cfg(test)]
mod tests {
    use super::{trace_body, Client, SigningOptions};
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    #[test]
    fn trace_body_redacts_sensitive_keys_recursively() {
        let input = json!({
            "name": "acme",
            "password": "v1",
            "PassWord": "v2",
            "nested": {
                "private_key": "v3",
                "private_key_pem": "v4",
                "authorization": "Bearer v5",
                "keep": 42,
            },
            "list": [
                {"client_secret": "v6"},
                {"secret": "v7"},
                {"visible": true},
                ["plain", {"api_password": "v8"}],
            ],
        });
        let traced = trace_body(input.to_string().as_bytes());

        assert_eq!(traced["name"], "acme");
        assert_eq!(traced["password"], "[redacted]");
        assert_eq!(traced["PassWord"], "[redacted]");
        assert_eq!(traced["nested"]["private_key"], "[redacted]");
        assert_eq!(traced["nested"]["private_key_pem"], "[redacted]");
        assert_eq!(traced["nested"]["authorization"], "[redacted]");
        assert_eq!(traced["nested"]["keep"], 42);
        assert_eq!(traced["list"][0]["client_secret"], "[redacted]");
        assert_eq!(traced["list"][1]["secret"], "[redacted]");
        assert_eq!(traced["list"][2]["visible"], true);
        assert_eq!(traced["list"][3][0], "plain");
        assert_eq!(traced["list"][3][1]["api_password"], "[redacted]");
    }

    #[test]
    fn trace_body_truncates_long_bodies_to_4096_chars() {
        let raw = vec![b'a'; 5000];
        let traced = trace_body(&raw);
        let text = traced.as_str().expect("non-JSON body becomes a string");
        assert_eq!(text.chars().count(), 4096);

        let json_body = json!({"blob": "b".repeat(5000)});
        let traced = trace_body(json_body.to_string().as_bytes());
        let text = traced
            .as_str()
            .expect("oversized JSON is serialized as a truncated string");
        assert_eq!(text.chars().count(), 4096);
    }

    #[test]
    fn debug_redacts_private_key() {
        let trace = Arc::new(Mutex::new(tempfile::tempfile().unwrap()));
        let fake_key = "fake-key-material-do-not-show";
        let client = Client::new(
            "http://127.0.0.1:1",
            "pivotal".to_string(),
            fake_key.to_string(),
            SigningOptions::default(),
            trace,
        );
        let debug = format!("{client:?}");
        assert!(!debug.contains(fake_key), "debug: {debug}");
        assert!(debug.contains("[redacted]"), "debug: {debug}");
    }
}
