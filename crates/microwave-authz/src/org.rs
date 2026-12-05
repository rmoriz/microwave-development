use microwave_config::OrgQuotas;
use microwave_store::{
    AuthzRepository, Container, Group, IdentityRepository, ObjectRepository, Org, Permission,
    QuotaRepository, StoreError,
};

/// Containers every organization gets, in creation order. Each name is also
/// the ACL target that object-level defaults inherit from.
pub const DEFAULT_CONTAINERS: [&str; 12] = [
    "clients",
    "containers",
    "cookbooks",
    "data",
    "environments",
    "groups",
    "nodes",
    "roles",
    "sandboxes",
    "policies",
    "policy_groups",
    "cookbook_artifacts",
];

/// Groups every organization gets, in creation order. The names match the
/// upstream Chef server's default groups; `admins` additionally receives grant
/// rights on the rest of them.
pub const DEFAULT_GROUPS: [&str; 5] = [
    "admins",
    "billing-admins",
    "clients",
    "users",
    "public_key_read_access",
];

/// Create an organization and apply the default container, group and ACL
/// policy. The organization row is removed again if any policy step fails.
///
/// `quotas` is applied before the policy runs; `None` leaves the organization
/// unquota'd.
///
/// # Errors
///
/// Returns [`StoreError::Conflict`] when an organization called `name` already
/// exists, and any [`StoreError`] from a container, group, membership or ACL
/// step of the default policy. A policy failure rolls the organization back, so
/// nothing is left behind.
pub async fn create_organization<S>(
    store: &S,
    name: &str,
    full_name: &str,
    creator_user_id: &str,
    creator_authz_id: &str,
    quotas: Option<OrgQuotas>,
) -> Result<Org, StoreError>
where
    S: IdentityRepository + AuthzRepository + ObjectRepository + QuotaRepository + ?Sized,
{
    let org = store.create_org(name, full_name).await?;
    store.set_org_quotas(&org.id, quotas);

    if let Err(error) = apply_default_policy(store, &org, creator_user_id, creator_authz_id).await {
        store.set_org_quotas(&org.id, None);
        let _ = store.delete_org(&org.id).await;
        return Err(error);
    }

    Ok(org)
}

async fn apply_default_policy<S>(
    store: &S,
    org: &Org,
    creator_user_id: &str,
    creator_authz_id: &str,
) -> Result<(), StoreError>
where
    S: IdentityRepository + AuthzRepository + ObjectRepository + ?Sized,
{
    let mut containers = Vec::with_capacity(DEFAULT_CONTAINERS.len());
    for name in DEFAULT_CONTAINERS {
        containers.push(store.create_container_for_org(&org.id, name).await?);
    }

    let mut groups = Vec::with_capacity(DEFAULT_GROUPS.len());
    for name in DEFAULT_GROUPS {
        groups.push(store.create_group_for_org(&org.id, name).await?);
    }

    // Upstream creates a global `<org>_read_access_group` and makes the org's
    // admins and users groups members of it. It is rendered as
    // `::<org>_read_access_group` in ACL responses.
    let read_access_group = store
        .ensure_global_group(&format!("{}_read_access_group", org.name))
        .await?;
    // Keep the global server-admins group available even on servers where the
    // superuser was created by an older bootstrap path.
    store.ensure_global_group("server-admins").await?;
    // The global containers authorize user and organization creation.
    store.ensure_global_container("users").await?;
    store.ensure_global_container("organizations").await?;

    store.associate_user_org(&org.id, creator_user_id).await?;

    let admins = group(&groups, "admins")?;
    let users = group(&groups, "users")?;
    let clients = group(&groups, "clients")?;
    let public_key_read_access = group(&groups, "public_key_read_access")?;

    store
        .add_group_member(&admins.authz_id, creator_authz_id)
        .await?;
    store
        .add_group_member(&users.authz_id, creator_authz_id)
        .await?;
    store
        .add_group_child(&read_access_group.authz_id, &admins.authz_id)
        .await?;
    store
        .add_group_child(&read_access_group.authz_id, &users.authz_id)
        .await?;
    store
        .add_group_child(&public_key_read_access.authz_id, &users.authz_id)
        .await?;
    store
        .add_group_child(&public_key_read_access.authz_id, &clients.authz_id)
        .await?;

    grant_creator_and_admin_access(
        store,
        org,
        &containers,
        &groups,
        &read_access_group,
        creator_authz_id,
    )
    .await?;

    grant_user_access(store, org, &containers, &groups).await?;

    grant_client_access(store, &containers, &groups).await?;

    grant_billing_admin_access(store, &groups, creator_authz_id).await?;

    create_default_environment(store, org, &groups, creator_authz_id).await?;

    Ok(())
}

/// Grants for the creator and the admins group: everything on the objects the
/// policy just created, plus full control of the organization itself.
async fn grant_creator_and_admin_access<S>(
    store: &S,
    org: &Org,
    containers: &[Container],
    groups: &[Group],
    read_access_group: &Group,
    creator_authz_id: &str,
) -> Result<(), StoreError>
where
    S: AuthzRepository + ?Sized,
{
    let admins = group(groups, "admins")?;

    // The creator gets every permission on every object created by the policy.
    for container in containers {
        grant(
            store,
            &container.authz_id,
            &Permission::ALL,
            Some(creator_authz_id),
            None,
        )
        .await?;
        grant(
            store,
            &container.authz_id,
            &Permission::ALL,
            None,
            Some(&admins.authz_id),
        )
        .await?;
    }
    for group in groups {
        grant(
            store,
            &group.authz_id,
            &Permission::ALL,
            Some(creator_authz_id),
            None,
        )
        .await?;
    }
    grant(
        store,
        &read_access_group.authz_id,
        &Permission::ALL,
        Some(creator_authz_id),
        None,
    )
    .await?;
    for name in ["admins", "clients", "users"] {
        grant(
            store,
            &group(groups, name)?.authz_id,
            &Permission::ALL,
            None,
            Some(&admins.authz_id),
        )
        .await?;
    }
    grant(
        store,
        &group(groups, "public_key_read_access")?.authz_id,
        &[Permission::Read, Permission::Update],
        None,
        Some(&admins.authz_id),
    )
    .await?;
    grant(
        store,
        &org.authz_id,
        &Permission::ALL,
        Some(creator_authz_id),
        None,
    )
    .await?;
    grant(
        store,
        &org.authz_id,
        &Permission::ALL,
        None,
        Some(&admins.authz_id),
    )
    .await?;

    Ok(())
}

/// Grants for the users group: content containers are fully writable, while
/// clients, containers, groups and the organization stay read-only.
async fn grant_user_access<S>(
    store: &S,
    org: &Org,
    containers: &[Container],
    groups: &[Group],
) -> Result<(), StoreError>
where
    S: AuthzRepository + ?Sized,
{
    let users = group(groups, "users")?;

    // Normal users can manage cookbooks, data, nodes, roles, environments and policies.
    let users_manage = [
        "cookbooks",
        "data",
        "nodes",
        "roles",
        "environments",
        "policies",
        "policy_groups",
        "cookbook_artifacts",
    ];
    for name in users_manage {
        grant(
            store,
            &container(containers, name)?.authz_id,
            &[
                Permission::Create,
                Permission::Read,
                Permission::Update,
                Permission::Delete,
            ],
            None,
            Some(&users.authz_id),
        )
        .await?;
    }
    grant(
        store,
        &container(containers, "clients")?.authz_id,
        &[Permission::Read, Permission::Delete],
        None,
        Some(&users.authz_id),
    )
    .await?;
    grant(
        store,
        &container(containers, "sandboxes")?.authz_id,
        &[Permission::Create],
        None,
        Some(&users.authz_id),
    )
    .await?;
    for name in ["groups", "containers"] {
        grant(
            store,
            &container(containers, name)?.authz_id,
            &[Permission::Read],
            None,
            Some(&users.authz_id),
        )
        .await?;
    }
    grant(
        store,
        &org.authz_id,
        &[Permission::Read],
        None,
        Some(&users.authz_id),
    )
    .await?;

    Ok(())
}

/// Grants for the clients group. Clients create their node and inherit the
/// creator grant from that, so the container needs read and create only.
/// `data` is read-only as upstream: bag writes come from ACEs on the bag
/// objects themselves, which the goiardi importer seeds and an admin can set by
/// hand.
async fn grant_client_access<S>(
    store: &S,
    containers: &[Container],
    groups: &[Group],
) -> Result<(), StoreError>
where
    S: AuthzRepository + ?Sized,
{
    let clients = group(groups, "clients")?;

    grant(
        store,
        &container(containers, "nodes")?.authz_id,
        &[Permission::Read, Permission::Create],
        None,
        Some(&clients.authz_id),
    )
    .await?;
    grant(
        store,
        &container(containers, "data")?.authz_id,
        &[Permission::Read],
        None,
        Some(&clients.authz_id),
    )
    .await?;
    for name in [
        "policies",
        "policy_groups",
        "cookbook_artifacts",
        "cookbooks",
        "environments",
        "roles",
    ] {
        grant(
            store,
            &container(containers, name)?.authz_id,
            &[Permission::Read],
            None,
            Some(&clients.authz_id),
        )
        .await?;
    }

    Ok(())
}

/// Billing admins can read and update the billing-admins group; the creator
/// keeps the same pair of permissions on it.
async fn grant_billing_admin_access<S>(
    store: &S,
    groups: &[Group],
    creator_authz_id: &str,
) -> Result<(), StoreError>
where
    S: AuthzRepository + ?Sized,
{
    let billing_admins = group(groups, "billing-admins")?;
    grant(
        store,
        &billing_admins.authz_id,
        &[Permission::Read, Permission::Update],
        Some(creator_authz_id),
        None,
    )
    .await?;
    grant(
        store,
        &billing_admins.authz_id,
        &[Permission::Read, Permission::Update],
        None,
        Some(&billing_admins.authz_id),
    )
    .await?;

    Ok(())
}

/// Create the `_default` environment and hand it the same actors as the
/// environments container.
///
/// It must run after every container ACL: object ACLs are copied from their
/// container at creation time, so creating it earlier leaves clients without
/// the read grant they need for a converge.
async fn create_default_environment<S>(
    store: &S,
    org: &Org,
    groups: &[Group],
    creator_authz_id: &str,
) -> Result<(), StoreError>
where
    S: ObjectRepository + AuthzRepository + ?Sized,
{
    let admins = group(groups, "admins")?;
    let users = group(groups, "users")?;
    let clients = group(groups, "clients")?;

    let default_environment = store.create_environment(
        &org.id,
        "_default",
        r#"{"name":"_default","description":"The default Chef environment","json_class":"Chef::Environment","chef_type":"environment","cookbook_versions":{},"default_attributes":{},"override_attributes":{}}"#,
        creator_authz_id,
    ).await?;
    grant(
        store,
        &default_environment.authz_id,
        &Permission::ALL,
        None,
        Some(&admins.authz_id),
    )
    .await?;
    grant(
        store,
        &default_environment.authz_id,
        &[
            Permission::Create,
            Permission::Read,
            Permission::Update,
            Permission::Delete,
        ],
        None,
        Some(&users.authz_id),
    )
    .await?;
    grant(
        store,
        &default_environment.authz_id,
        &[Permission::Read],
        None,
        Some(&clients.authz_id),
    )
    .await?;

    Ok(())
}

async fn grant<S>(
    store: &S,
    target_authz_id: &str,
    permissions: &[Permission],
    actor_authz_id: Option<&str>,
    group_authz_id: Option<&str>,
) -> Result<(), StoreError>
where
    S: AuthzRepository + ?Sized,
{
    for permission in permissions {
        store
            .set_acl(target_authz_id, *permission, actor_authz_id, group_authz_id)
            .await?;
    }
    Ok(())
}

fn container<'a>(containers: &'a [Container], name: &str) -> Result<&'a Container, StoreError> {
    containers
        .iter()
        .find(|container| container.name == name)
        .ok_or_else(|| StoreError::NotFound(format!("container {name}")))
}

fn group<'a>(groups: &'a [Group], name: &str) -> Result<&'a Group, StoreError> {
    groups
        .iter()
        .find(|group| group.name == name)
        .ok_or_else(|| StoreError::NotFound(format!("group {name}")))
}
