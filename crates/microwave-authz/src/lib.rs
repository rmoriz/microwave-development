//! Authorization and ACL semantics for Microwave Server.

use microwave_store::{AuthzRepository, StoreError};

/// Default container, group and ACL policy for a new organization.
pub mod org;

pub use microwave_store::Permission;
pub use org::{create_organization, DEFAULT_CONTAINERS, DEFAULT_GROUPS};

/// Check whether an actor has a permission on a target.
///
/// A missing target or an actor that was never granted the permission both
/// deny; only a store failure surfaces as an error.
///
/// # Errors
///
/// Returns [`StoreError`] when the ACL lookup itself fails, for example on a
/// database error.
pub async fn check<S>(
    store: &S,
    actor_authz_id: &str,
    target_authz_id: &str,
    permission: Permission,
) -> Result<bool, StoreError>
where
    S: AuthzRepository + ?Sized,
{
    store
        .check_permission(actor_authz_id, target_authz_id, permission)
        .await
}

/// Reject a group edge that would create a cycle.
///
/// # Errors
///
/// Returns [`StoreError::Invalid`] when the child would become its own ancestor
/// (including the self-edge), and [`StoreError::Sqlite`] when the store cannot
/// walk the group graph.
pub async fn ensure_acyclic<S>(
    store: &S,
    parent_group_authz_id: &str,
    child_group_authz_id: &str,
) -> Result<(), StoreError>
where
    S: AuthzRepository + ?Sized,
{
    store
        .ensure_acyclic(parent_group_authz_id, child_group_authz_id)
        .await
}
