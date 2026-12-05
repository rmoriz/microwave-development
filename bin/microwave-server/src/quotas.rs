//! Resolve the configured per-organization quotas against the organization
//! table.
//!
//! An entry names an organization; the store keys its policy by organization
//! id, so the names are looked up once at startup and on every reload. An
//! unknown name only warns and leaves the entry inactive. When quotas are
//! disabled the organization table is not read at all, so the unknown-name
//! warning only appears on an enabled install.

use microwave_config::Config;
use microwave_store::{MetadataStore, QuotaPolicy, StoreError};
use std::collections::BTreeMap;

pub(crate) async fn resolve(
    config: &Config,
    store: &dyn MetadataStore,
) -> Result<QuotaPolicy, StoreError> {
    let mut policy = QuotaPolicy::default();
    if !config.quotas.enabled || config.quotas.organizations.is_empty() {
        return Ok(policy);
    }
    let ids: BTreeMap<String, String> = store
        .list_orgs()
        .await
        .map_err(|error| {
            tracing::error!(%error, "failed to read organizations for the quota policy");
            error
        })?
        .into_iter()
        .map(|org| (org.name, org.id))
        .collect();
    for (name, quotas) in &config.quotas.organizations {
        if let Some(id) = ids.get(name) {
            policy.set_org(id, Some(quotas.clone()));
        } else {
            tracing::warn!(
                organization = %name,
                "quotas.organizations names an unknown organization; its entry stays inactive"
            );
        }
    }
    Ok(policy)
}
