//! `McpApi` implementation backed by the HTTP API's object operations.
use async_trait::async_trait;
use http::StatusCode;
use microwave_api_types::{ApiError, AuthContext};
use microwave_config::Config;
use microwave_mcp::McpApi;
use microwave_metrics::Metrics;
use microwave_objectstore::ObjectStore;
use microwave_store::{MetadataStore, Org, StoredCookbookVersion, StoredNode, StoredObject};
use serde_json::Value;
use std::sync::Arc;

#[async_trait]
impl McpApi for crate::AppState {
    fn store(&self) -> &Arc<dyn MetadataStore> {
        &self.store
    }

    fn object_store(&self) -> &Arc<dyn ObjectStore + Send + Sync> {
        &self.object_store
    }

    fn metrics(&self) -> &Arc<Metrics> {
        &self.metrics
    }

    fn config(&self) -> &Config {
        &self.config
    }

    async fn create_node(
        &self,
        auth: &AuthContext,
        org: &Org,
        body: &mut Value,
    ) -> Result<StoredNode, ApiError> {
        crate::nodes::create_node_object(self, auth, org, body).await
    }

    async fn update_node(
        &self,
        auth: &AuthContext,
        org: &Org,
        name: &str,
        body: &mut Value,
    ) -> Result<StoredNode, ApiError> {
        crate::nodes::update_node_object(self, auth, org, name, body).await
    }

    async fn delete_node(
        &self,
        auth: &AuthContext,
        org: &Org,
        name: &str,
    ) -> Result<StoredNode, ApiError> {
        crate::nodes::delete_node_object(self, auth, org, name).await
    }

    async fn create_environment(
        &self,
        auth: &AuthContext,
        org: &Org,
        body: &mut Value,
    ) -> Result<StoredObject, ApiError> {
        crate::environments::create_environment_object(self, auth, org, body).await
    }

    async fn update_environment(
        &self,
        auth: &AuthContext,
        org: &Org,
        name: &str,
        body: &mut Value,
    ) -> Result<(StoredObject, bool), ApiError> {
        crate::environments::update_environment_object(self, auth, org, name, body).await
    }

    async fn delete_environment(
        &self,
        auth: &AuthContext,
        org: &Org,
        name: &str,
    ) -> Result<StoredObject, ApiError> {
        crate::environments::delete_environment_object(self, auth, org, name).await
    }

    async fn put_cookbook_version(
        &self,
        auth: &AuthContext,
        org: &Org,
        name: &str,
        version: &str,
        manifest: &Value,
        api_version: u8,
        force: bool,
    ) -> Result<(StatusCode, Value), ApiError> {
        let overwrite = if force {
            crate::cookbooks::Overwrite::Allowed
        } else {
            crate::cookbooks::Overwrite::Rejected
        };
        crate::cookbooks::put_cookbook_version_object(
            self,
            auth,
            org,
            name,
            version,
            manifest,
            api_version,
            overwrite,
        )
        .await
    }

    async fn delete_cookbook_version(
        &self,
        auth: &AuthContext,
        org: &Org,
        name: &str,
        version: &str,
        api_version: u8,
    ) -> Result<Value, ApiError> {
        crate::cookbooks::delete_cookbook_version_object(
            self,
            auth,
            org,
            name,
            version,
            api_version,
        )
        .await
    }

    async fn resolve_cookbook_version(
        &self,
        org: &Org,
        name: &str,
        version: &str,
    ) -> Result<Option<StoredCookbookVersion>, ApiError> {
        crate::cookbooks::resolve_version(self, org, name, version).await
    }

    fn render_manifest(
        &self,
        manifest: &str,
        api_version: u8,
        org_id: &str,
    ) -> Result<Value, ApiError> {
        crate::cookbooks::render_manifest(manifest, api_version, Some(self), org_id)
    }
}
