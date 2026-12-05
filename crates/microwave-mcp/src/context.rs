//! Per-call authentication and limits for the MCP surface.
use crate::McpApi;
use microwave_api_types::{ApiError, AuthContext};
use microwave_store::{Org, Permission, Principal};
use std::sync::Arc;

/// Per-request authentication and configuration resolved for one MCP call.
#[derive(Clone)]
pub struct McpContext {
    /// API operations the tool handlers run against.
    pub api: Arc<dyn McpApi>,
    /// Organization the call is scoped to.
    pub org: Org,
    /// The user or client that authenticated the call.
    pub principal: Principal,
    /// Whether the principal is the configured platform superuser.
    pub is_superuser: bool,
    /// Whether the write tools are enabled for this server.
    pub writes: bool,
    /// Upper bound for `limit` on any list tool.
    pub max_results: usize,
    /// Upper bound for one tool result, in bytes.
    pub max_result_bytes: usize,
    /// Upper bound for one uploaded cookbook blob, in bytes.
    pub max_upload_bytes: usize,
}

impl std::fmt::Debug for McpContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpContext")
            .field("org", &self.org.name)
            .field("principal", &self.principal.name)
            .field("writes", &self.writes)
            .finish_non_exhaustive()
    }
}

impl McpContext {
    /// The HTTP-API context matching this call's principal and organization.
    pub fn auth_context(&self) -> AuthContext {
        AuthContext {
            principal: self.principal.clone(),
            org: Some(self.org.clone()),
            key_name: None,
            is_superuser: self.is_superuser,
        }
    }

    /// `limit` clamped to `1..=max_results`, defaulting to `max_results`.
    pub fn clamped_limit(&self, limit: Option<u32>) -> usize {
        limit
            .map_or(self.max_results, |value| {
                usize::try_from(value).unwrap_or(self.max_results)
            })
            .clamp(1, self.max_results)
    }

    /// Whether the authenticated principal may read the object behind
    /// `authz_id`. Superusers bypass ACL checks like the HTTP API does.
    ///
    /// # Errors
    ///
    /// Returns the store error wrapped as `500` when the permission check
    /// itself fails.
    pub async fn can_read(&self, authz_id: &str) -> Result<bool, ApiError> {
        if self.is_superuser {
            return Ok(true);
        }
        self.api
            .store()
            .check_permission(&self.principal.authz_id, authz_id, Permission::Read)
            .await
            .map_err(ApiError::from)
    }

    /// The subset of `authz_ids` the principal may read, in one store query.
    ///
    /// # Errors
    ///
    /// Returns the store error wrapped as `500` when the permission check
    /// itself fails.
    pub async fn can_read_many(
        &self,
        authz_ids: &[String],
    ) -> Result<std::collections::HashSet<String>, ApiError> {
        if self.is_superuser {
            return Ok(authz_ids.iter().cloned().collect());
        }
        self.api
            .store()
            .check_permissions(&self.principal.authz_id, authz_ids, Permission::Read)
            .await
            .map_err(ApiError::from)
    }

    /// Whether the authenticated principal may read the node named
    /// `node_name`. Runs and converge errors have no ACL of their own, so they
    /// inherit the node's: superusers can read every run, other principals only
    /// when the node still exists and is readable.
    ///
    /// # Errors
    ///
    /// Returns the store error wrapped as `500` when the node lookup fails.
    pub async fn node_readable(&self, node_name: &str) -> Result<bool, ApiError> {
        if self.is_superuser {
            return Ok(true);
        }
        let Some(node) = self
            .api
            .store()
            .find_node(&self.org.id, node_name)
            .await
            .map_err(ApiError::from)?
        else {
            return Ok(false);
        };
        self.can_read(&node.authz_id).await
    }

    /// Fail with the API's forbidden error unless the principal may read
    /// `authz_id`.
    ///
    /// # Errors
    ///
    /// Returns `403 Forbidden` when the principal lacks read permission, or the
    /// store error wrapped as `500`.
    pub async fn require_read(&self, authz_id: &str) -> Result<(), ApiError> {
        if self.can_read(authz_id).await? {
            Ok(())
        } else {
            Err(ApiError::forbidden_with("missing read permission"))
        }
    }
}
