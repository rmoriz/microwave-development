use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;

/// An OAuth2-style error response.
///
/// Serializes to `{"error": ..., "error_description": ...}` with the given HTTP
/// status, as RFC 6749 section 5.2 expects.
#[derive(Debug)]
pub struct OAuthError {
    /// HTTP status the error is rendered with.
    pub status: StatusCode,
    /// Short machine-readable error code, for example `invalid_grant`.
    pub error: &'static str,
    /// Human-readable detail; omitted from the body when `None`.
    pub description: Option<String>,
}

impl OAuthError {
    /// Build an error with an explicit status and code.
    pub fn new(status: StatusCode, error: &'static str, description: impl Into<String>) -> Self {
        Self {
            status,
            error,
            description: Some(description.into()),
        }
    }

    /// Malformed request: `400 invalid_request`.
    pub fn invalid_request(description: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_request", description)
    }

    /// Client authentication failed or is missing: `401 invalid_client`.
    pub fn invalid_client(description: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "invalid_client", description)
    }

    /// Code, refresh token or grant is unusable: `400 invalid_grant`.
    pub fn invalid_grant(description: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_grant", description)
    }

    /// No usable session or token: `401 unauthorized`.
    pub fn unauthorized(description: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", description)
    }

    /// Authenticated but not allowed: `403 forbidden`.
    pub fn forbidden(description: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, "forbidden", description)
    }

    /// Unknown resource: `404 not_found`.
    pub fn not_found(description: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", description)
    }

    /// Unexpected server-side failure: `500 server_error`. The description is
    /// deliberately generic so internal details never reach the client.
    pub fn internal() -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "internal server error",
        )
    }
}

impl IntoResponse for OAuthError {
    fn into_response(self) -> Response {
        let mut body = json!({ "error": self.error });
        if let Some(description) = self.description {
            body["error_description"] = json!(description);
        }
        (self.status, axum::Json(body)).into_response()
    }
}

impl From<microwave_store::StoreError> for OAuthError {
    fn from(error: microwave_store::StoreError) -> Self {
        match error {
            microwave_store::StoreError::Conflict(message)
            | microwave_store::StoreError::Invalid(message) => Self::invalid_request(message),
            microwave_store::StoreError::NotFound(message) => Self::not_found(message),
            microwave_store::StoreError::Forbidden(message) => Self::forbidden(message),
            other => {
                tracing::error!(error = %other, "identity store error");
                Self::internal()
            }
        }
    }
}
