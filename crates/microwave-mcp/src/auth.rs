//! Bearer-token authentication for the MCP endpoint.
use crate::context::McpContext;
use crate::McpApi;
use http::{header, HeaderMap};
use microwave_api_types::ApiError;
use microwave_store::ActorType;
use std::sync::Arc;
use subtle::ConstantTimeEq;

/// Resolve the organization, bearer token, and principal for an MCP request.
///
/// # Errors
///
/// Returns `404`, `401` or `500` for an unknown organization, a missing or
/// wrong bearer token, or a store failure.
pub async fn authenticate(
    api: Arc<dyn McpApi>,
    organization: &str,
    headers: &HeaderMap,
) -> Result<McpContext, ApiError> {
    let Some(org) = api
        .store()
        .find_org(organization)
        .await
        .map_err(|error| internal(&error))?
    else {
        return Err(ApiError::not_found("not found"));
    };

    let Some(entry) = api.config().mcp.organizations.get(&org.name) else {
        return Err(ApiError::not_found("not found"));
    };

    let configured = match entry.token.as_deref().and_then(non_empty) {
        Some(token) => Some(token.to_string()),
        None => api
            .store()
            .get_secret("mcp", &org.name)
            .await
            .map_err(|error| internal(&error))?
            .as_deref()
            .and_then(non_empty)
            .map(ToString::to_string),
    };
    let Some(expected) = configured else {
        tracing::warn!(
            organization = %org.name,
            "mcp endpoint is configured without a token"
        );
        return Err(unauthorized());
    };

    let Some(provided) = bearer_token(headers) else {
        return Err(unauthorized());
    };
    if !bool::from(expected.as_bytes().ct_eq(provided.as_bytes())) {
        return Err(unauthorized());
    }

    let name = entry
        .principal
        .as_deref()
        .and_then(non_empty)
        .unwrap_or(&api.config().auth.superuser_name);
    let Some(principal) = api
        .store()
        .find_principals(Some(&org.id), name)
        .await
        .map_err(|error| internal(&error))?
        .into_iter()
        .find(|principal| principal.actor_type == ActorType::User)
    else {
        tracing::error!(
            organization = %org.name,
            principal = %name,
            "mcp principal does not exist"
        );
        return Err(ApiError::internal());
    };

    let is_superuser = name == api.config().auth.superuser_name;
    if !is_superuser {
        match api
            .store()
            .is_user_in_org(&org.id, &principal.actor_id)
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                tracing::error!(
                    organization = %org.name,
                    principal = %name,
                    "mcp principal is not a member of the organization"
                );
                return Err(ApiError::internal());
            }
            Err(error) => {
                tracing::error!(
                    organization = %org.name,
                    principal = %name,
                    %error,
                    "failed to check mcp principal membership"
                );
                return Err(ApiError::internal());
            }
        }
    }

    let writes = entry.writes;
    let max_results = api.config().mcp.max_results;
    let max_result_bytes = api.config().mcp.max_result_bytes;
    let max_upload_bytes = api.config().mcp.max_upload_bytes;
    Ok(McpContext {
        api,
        org,
        principal,
        is_superuser,
        writes,
        max_results,
        max_result_bytes,
        max_upload_bytes,
    })
}

fn non_empty(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty()).then_some(value)
}

/// Extract a non-empty bearer token using a case-insensitive scheme match.
fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    non_empty(token)
}

fn unauthorized() -> ApiError {
    ApiError::unauthorized_with("Failed to authenticate")
}

fn internal(error: &microwave_store::StoreError) -> ApiError {
    tracing::error!(%error, "mcp authentication store error");
    ApiError::internal()
}
