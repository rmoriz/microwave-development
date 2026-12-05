//! `AppState`-aware wrappers around the search engine's indexing hooks.
//!
//! The engine takes the store and backend it uses; the HTTP handlers keep
//! calling these names so the write paths do not need to know that.
use crate::AppState;
use microwave_search::IndexKind;
use microwave_store::{Client, Org, StoredDataBagItem, StoredNode, StoredObject};

pub(crate) use microwave_search::index::{load_entries_by_ids, unknown_index, SearchEntry};

/// Best-effort index update for a node.
pub(crate) async fn index_node(state: &AppState, org: &Org, node: &StoredNode) {
    microwave_search::index::index_node(&*state.search, org, node).await;
}

/// Best-effort index update for a role, environment or data-bag item.
pub(crate) async fn index_object(
    state: &AppState,
    org: &Org,
    kind: IndexKind,
    object: &StoredObject,
) {
    microwave_search::index::index_object(&*state.search, org, kind, object).await;
}

/// Best-effort index update for a client.
pub(crate) async fn index_client(state: &AppState, org: &Org, client: &Client) {
    microwave_search::index::index_client(&*state.store, &*state.search, org, client).await;
}

/// Best-effort index update for a data bag item.
pub(crate) async fn index_data_bag_item(state: &AppState, org: &Org, item: &StoredDataBagItem) {
    microwave_search::index::index_data_bag_item(&*state.search, org, item).await;
}

/// Best-effort removal of one document from an organization's index.
pub(crate) async fn delete_document(state: &AppState, org_id: &str, id: &str) {
    microwave_search::index::delete_document(&*state.search, org_id, id).await;
}

/// Best-effort removal of every document for an organization.
pub(crate) async fn delete_organization(state: &AppState, org_id: &str) {
    microwave_search::index::delete_organization(&*state.search, org_id).await;
}
