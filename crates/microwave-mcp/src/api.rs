//! The operations the MCP tools need from the HTTP API.
//!
//! The trait keeps `microwave-mcp` independent of `AppState` and of the
//! handler modules, while `microwave-api` implements it by delegating to the
//! existing functions.
use async_trait::async_trait;
use http::StatusCode;
use microwave_api_types::{ApiError, AuthContext};
use microwave_config::Config;
use microwave_metrics::Metrics;
use microwave_objectstore::ObjectStore;
use microwave_store::{MetadataStore, Org, StoredCookbookVersion, StoredNode, StoredObject};
use serde_json::Value;
use std::sync::Arc;

/// The stateful operations behind the MCP tools.
#[async_trait]
pub trait McpApi: Send + Sync {
    /// Backend-neutral metadata store.
    fn store(&self) -> &Arc<dyn MetadataStore>;
    /// Object store used for cookbook blobs.
    fn object_store(&self) -> &Arc<dyn ObjectStore + Send + Sync>;
    /// Process-local metrics registry.
    fn metrics(&self) -> &Arc<Metrics>;
    /// Live server configuration.
    fn config(&self) -> &Config;

    /// Create a node through the shared HTTP object path.
    async fn create_node(
        &self,
        auth: &AuthContext,
        org: &Org,
        body: &mut Value,
    ) -> Result<StoredNode, ApiError>;
    /// Update a node through the shared HTTP object path.
    async fn update_node(
        &self,
        auth: &AuthContext,
        org: &Org,
        name: &str,
        body: &mut Value,
    ) -> Result<StoredNode, ApiError>;
    /// Delete a node through the shared HTTP object path.
    async fn delete_node(
        &self,
        auth: &AuthContext,
        org: &Org,
        name: &str,
    ) -> Result<StoredNode, ApiError>;

    /// Create an environment through the shared HTTP object path.
    async fn create_environment(
        &self,
        auth: &AuthContext,
        org: &Org,
        body: &mut Value,
    ) -> Result<StoredObject, ApiError>;
    /// Update an environment; the flag reports whether the name changed.
    async fn update_environment(
        &self,
        auth: &AuthContext,
        org: &Org,
        name: &str,
        body: &mut Value,
    ) -> Result<(StoredObject, bool), ApiError>;
    /// Delete an environment through the shared HTTP object path.
    async fn delete_environment(
        &self,
        auth: &AuthContext,
        org: &Org,
        name: &str,
    ) -> Result<StoredObject, ApiError>;

    /// Store one cookbook version manifest.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors the HTTP object function the API implements"
    )]
    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "the HTTP object function also takes the force flag; an enum here would only be mapped back at the call boundary"
    )]
    async fn put_cookbook_version(
        &self,
        auth: &AuthContext,
        org: &Org,
        name: &str,
        version: &str,
        manifest: &Value,
        api_version: u8,
        force: bool,
    ) -> Result<(StatusCode, Value), ApiError>;

    /// Delete one cookbook version and return its rendered manifest.
    async fn delete_cookbook_version(
        &self,
        auth: &AuthContext,
        org: &Org,
        name: &str,
        version: &str,
        api_version: u8,
    ) -> Result<Value, ApiError>;

    /// Resolve a cookbook version, including `_latest`.
    async fn resolve_cookbook_version(
        &self,
        org: &Org,
        name: &str,
        version: &str,
    ) -> Result<Option<StoredCookbookVersion>, ApiError>;

    /// Render a stored manifest with download URLs.
    ///
    /// # Errors
    ///
    /// Returns `500` when the manifest is not valid JSON or a download URL
    /// cannot be built.
    fn render_manifest(
        &self,
        manifest: &str,
        api_version: u8,
        org_id: &str,
    ) -> Result<Value, ApiError>;
}
