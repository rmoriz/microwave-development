//! MCP JSON-RPC client over Streamable HTTP for the conformance harness.

use crate::client::HttpResponse;
use crate::HarnessError;
use reqwest::header::{HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};

const BODY_SNIPPET_CHARS: usize = 512;

/// MCP JSON-RPC client bound to one organization's Streamable HTTP endpoint.
///
/// The client sends a static bearer token and does not sign requests with Chef
/// credentials; the MCP route bypasses the signed-request middleware. Every
/// call is stateless, so there is no session to initialize before use.
pub struct McpClient {
    http: reqwest::Client,
    url: String,
    token: String,
    next_id: AtomicU64,
}

impl std::fmt::Debug for McpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpClient")
            .field("http", &self.http)
            .field("url", &self.url)
            .field("token", &"[redacted]")
            .field("next_id", &self.next_id)
            .finish()
    }
}

impl McpClient {
    /// Builds a client for `{base_url}/organizations/{org}/mcp` that
    /// authenticates with `Authorization: Bearer <token>`.
    ///
    /// An empty token omits the `Authorization` header, which is useful for
    /// asserting the endpoint's unauthenticated response.
    #[must_use]
    pub fn new(base_url: &str, org: &str, token: &str) -> Self {
        let http = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let base = base_url.trim_end_matches('/');
        Self {
            http,
            url: format!("{base}/organizations/{org}/mcp"),
            token: token.to_string(),
            next_id: AtomicU64::new(1),
        }
    }

    /// Sends one raw JSON-RPC body to the MCP endpoint and returns the HTTP
    /// response without interpreting its status or payload.
    ///
    /// # Errors
    ///
    /// Returns [`HarnessError::Protocol`] when the body cannot be serialized,
    /// [`HarnessError::Config`] when the bearer token is not a valid header
    /// value, and [`HarnessError::Http`] when the request cannot be sent or the
    /// response body cannot be read.
    pub async fn post_raw(&self, body: &Value) -> Result<HttpResponse, HarnessError> {
        let encoded = serde_json::to_vec(body).map_err(|error| {
            HarnessError::Protocol(format!("failed to serialize MCP request body: {error}"))
        })?;
        let mut request = self
            .http
            .post(&self.url)
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream")
            .body(encoded);
        if !self.token.is_empty() {
            let value =
                HeaderValue::from_str(&format!("Bearer {}", self.token)).map_err(|error| {
                    HarnessError::Config(format!("invalid MCP bearer token header: {error}"))
                })?;
            request = request.header(AUTHORIZATION, value);
        }

        let response = request.send().await?;
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let body = response.bytes().await?.to_vec();
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }

    /// Sends one JSON-RPC request with a fresh id and returns its `result`
    /// field.
    ///
    /// # Errors
    ///
    /// Returns the same transport errors as [`Self::post_raw`],
    /// [`HarnessError::Protocol`] when the endpoint does not answer `200`, when
    /// the body is neither JSON nor an SSE data event, or when the JSON-RPC
    /// response carries an `error` object or lacks `result`.
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, HarnessError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let body = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let response = self.post_raw(&body).await?;
        if response.status != 200 {
            let snippet =
                truncate_chars(&String::from_utf8_lossy(&response.body), BODY_SNIPPET_CHARS);
            return Err(HarnessError::Protocol(format!(
                "MCP {method} returned HTTP {}: {snippet}",
                response.status
            )));
        }
        let value = parse_body(&response.body)?;
        parse_rpc_response(&value)
    }

    /// Performs the MCP `initialize` handshake with protocol version
    /// `2025-03-26` and returns the server's initialize result.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::request`].
    pub async fn initialize(&self) -> Result<Value, HarnessError> {
        self.request(
            "initialize",
            json!({
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "microwave-conformance", "version": "0.1" }
            }),
        )
        .await
    }

    /// Calls `tools/list` and returns the tool descriptors.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::request`], plus
    /// [`HarnessError::Protocol`] when the result has no `tools` array.
    pub async fn list_tools(&self) -> Result<Vec<Value>, HarnessError> {
        let result = self.request("tools/list", json!({})).await?;
        result
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .ok_or_else(|| {
                HarnessError::Protocol(format!(
                    "tools/list result is missing a tools array: {}",
                    truncate_chars(&result.to_string(), BODY_SNIPPET_CHARS)
                ))
            })
    }

    /// Calls `tools/call` for `name` with `arguments` and returns the tool
    /// result object.
    ///
    /// A tool-level failure is still a successful JSON-RPC result with
    /// `isError: true`; callers inspect that flag through the returned value.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::request`], plus
    /// [`HarnessError::Protocol`] when the result is not a JSON object.
    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, HarnessError> {
        let result = self
            .request(
                "tools/call",
                json!({ "name": name, "arguments": arguments }),
            )
            .await?;
        if result.is_object() {
            Ok(result)
        } else {
            Err(HarnessError::Protocol(format!(
                "tools/call {name} result is not an object: {}",
                truncate_chars(&result.to_string(), BODY_SNIPPET_CHARS)
            )))
        }
    }
}

fn parse_body(body: &[u8]) -> Result<Value, HarnessError> {
    let text = std::str::from_utf8(body).map_err(|error| {
        HarnessError::Protocol(format!("MCP response body is not valid UTF-8: {error}"))
    })?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(HarnessError::Protocol(String::from(
            "MCP response body is empty",
        )));
    }
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return serde_json::from_str(trimmed).map_err(|error| {
            HarnessError::Protocol(format!(
                "MCP response body is not valid JSON: {error}; body: {}",
                truncate_chars(trimmed, BODY_SNIPPET_CHARS)
            ))
        });
    }
    parse_sse(trimmed)
}

fn parse_sse(text: &str) -> Result<Value, HarnessError> {
    let mut current: Vec<String> = Vec::new();
    let mut last_payload: Option<String> = None;
    for raw_line in text.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.is_empty() {
            if !current.is_empty() {
                last_payload = Some(current.join("\n"));
                current.clear();
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("data:") {
            let value = rest.strip_prefix(' ').unwrap_or(rest);
            current.push(value.to_string());
        }
    }
    if !current.is_empty() {
        last_payload = Some(current.join("\n"));
    }

    let payload = last_payload.ok_or_else(|| {
        HarnessError::Protocol(format!(
            "MCP response body is neither JSON nor an SSE data event: {}",
            truncate_chars(text, BODY_SNIPPET_CHARS)
        ))
    })?;
    serde_json::from_str(&payload).map_err(|error| {
        HarnessError::Protocol(format!(
            "MCP SSE data is not valid JSON: {error}; data: {}",
            truncate_chars(&payload, BODY_SNIPPET_CHARS)
        ))
    })
}

fn parse_rpc_response(value: &Value) -> Result<Value, HarnessError> {
    if let Some(error) = value.get("error") {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .map_or_else(|| error.to_string(), str::to_string);
        let detail = match error.get("code").and_then(Value::as_i64) {
            Some(code) => format!("JSON-RPC error {code}: {message}"),
            None => format!("JSON-RPC error: {message}"),
        };
        return Err(HarnessError::Protocol(detail));
    }
    value.get("result").cloned().ok_or_else(|| {
        HarnessError::Protocol(format!(
            "JSON-RPC response is missing result: {}",
            truncate_chars(&value.to_string(), BODY_SNIPPET_CHARS)
        ))
    })
}

fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    text.chars().take(limit).collect()
}

#[cfg(test)]
mod tests {
    use super::{parse_body, parse_rpc_response, McpClient};
    use crate::HarnessError;
    use serde_json::json;

    #[test]
    fn debug_redacts_bearer_token() {
        let client = McpClient::new("http://127.0.0.1:1", "acme", "secret-token-value");
        let debug = format!("{client:?}");
        assert!(!debug.contains("secret-token-value"), "debug: {debug}");
        assert!(debug.contains("[redacted]"), "debug: {debug}");
    }

    #[test]
    fn parses_json_response_body_to_value() {
        let body = br#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#;
        let value = parse_body(body).unwrap();
        assert_eq!(value["jsonrpc"], "2.0");
        assert_eq!(value["id"], 1);
        assert_eq!(value["result"]["ok"], true);
    }

    #[test]
    fn extracts_data_json_from_sse_body() {
        let body =
            b"event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"tools\":[]}}\n\n";
        let value = parse_body(body).unwrap();
        assert_eq!(value["jsonrpc"], "2.0");
        assert_eq!(value["result"]["tools"], json!([]));
    }

    #[test]
    fn jsonrpc_error_maps_to_protocol_with_message() {
        let value = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "error": { "code": -32601, "message": "Method not found" }
        });
        let error = parse_rpc_response(&value).expect_err("error object must fail");
        let HarnessError::Protocol(message) = error else {
            panic!("expected HarnessError::Protocol, got {error:?}");
        };
        assert!(message.contains("Method not found"), "message: {message}");
    }

    #[test]
    fn rpc_result_returns_the_result_field() {
        let value = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": { "tools": [{ "name": "list_nodes" }] }
        });
        let result = parse_rpc_response(&value).unwrap();
        assert_eq!(result["tools"][0]["name"], "list_nodes");
    }
}
