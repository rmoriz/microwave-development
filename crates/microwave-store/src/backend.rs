//! Backend-neutral metadata store contract.
//!
//! `AppState` holds `Arc<dyn MetadataStore>`, so the same API handlers, OAuth
//! surface, embedded search, authorization policy, and bootstrap run against
//! SQLite or PostgreSQL. The contract is split into one repository trait per
//! domain:
//!
//! * [`IdentityRepository`] — orgs, users, clients, actor keys, principals.
//! * [`AuthzRepository`] — authz entities, groups, containers, ACLs and the
//!   recursive permission check.
//! * [`ObjectRepository`] — nodes, roles, environments, data bags and items.
//! * [`SandboxRepository`] — sandbox uploads and checksum commits.
//! * [`CookbookRepository`] — cookbook versions and their checksums.
//! * [`ArtifactRepository`] — cookbook artifacts and their versions.
//! * [`PolicyRepository`] — policyfiles, revisions and group associations.
//! * [`MembershipRepository`] — org memberships and invitations.
//! * [`OAuthRepository`] — OAuth applications, grants, tokens, sessions and
//!   password-reset tokens.
//! * [`KvRepository`] — the raw key/value table and maintenance flag.
//! * [`SecretsRepository`] — operator-managed secrets stored in the KV table.
//! * [`ReportRepository`] — persisted Chef `run_converge` node runs.
//!
//! [`MetadataStore`] is a blanket supertrait, so a backend only implements the
//! repository traits. Code that is generic over one domain accepts
//! `S: SomeRepository + ?Sized` so it also works with `&dyn MetadataStore`.
//!
//! The legacy migration helpers are still intentionally **not** part of this
//! contract; see the `microwave-store-postgres` README for the migration
//! checklist.

use crate::artifacts::{StoredCookbookArtifact, StoredCookbookArtifactVersion};
use crate::authz::{Acl, AclEntry, Container, GlobalContainer, Group, GroupMembers, Permission};
use crate::cookbooks::{Frozen, StoredCookbookVersion};
use crate::identity::{
    ActorKey, ActorType, Admin, Client, Org, Principal, RecoveryAuthentication, User, UserPatch,
    UserProfile, Validator,
};
use crate::maintenance::MaintenanceMode;
use crate::membership::Invitation;
use crate::oauth::{
    Confidential, OAuthAccessGrant, OAuthAccessToken, OAuthApplication, RefreshToken,
};
use crate::objects::{NewNode, StoredDataBagItem, StoredNode, StoredObject};
use crate::policies::{
    StoredPolicy, StoredPolicyGroup, StoredPolicyGroupAssociation, StoredPolicyRevision,
};
use crate::quotas::{QuotaKind, QuotaPolicy};
use crate::sandboxes::SandboxCheck;
use crate::sqlite::StoreError;
use async_trait::async_trait;
use microwave_config::OrgQuotas;
use microwave_metrics::Metrics;
use std::sync::Arc;

/// Identity and key material.
///
/// Organizations, users, clients, actor keys and the principal lookup used by
/// authentication. An implementation must keep the `users` and `clients` rows
/// in step with their `authz_entities` rows: an actor without an authz entity
/// cannot be authorized, and an authz entity without an actor can never be
/// cleaned up.
#[async_trait]
#[expect(
    clippy::too_many_arguments,
    reason = "the trait keeps Chef Server's create/update field lists so API \
              callers and the PostgreSQL backend stay interchangeable"
)]
pub trait IdentityRepository: Send + Sync {
    /// Create an organization together with its authz actor.
    ///
    /// # Errors
    /// Returns [`StoreError::Conflict`] when the name is already taken and
    /// [`StoreError::Sqlite`] when the insert fails.
    async fn create_org(&self, name: &str, full_name: &str) -> Result<Org, StoreError>;

    /// Replace the full name of an existing organization.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the organization does not exist
    /// and [`StoreError::Sqlite`] when the write fails.
    async fn update_org(&self, name: &str, full_name: &str) -> Result<Org, StoreError>;

    /// Look an organization up by its URL name, or `None` when unknown.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_org(&self, name: &str) -> Result<Option<Org>, StoreError>;

    /// Look an organization up by its generated id, or `None` when unknown.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_org_by_id(&self, id: &str) -> Result<Option<Org>, StoreError>;

    /// List every organization ordered by name.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_orgs(&self) -> Result<Vec<Org>, StoreError>;

    /// Create a user with the legacy signature.
    ///
    /// The profile defaults to the username in every name field, so callers
    /// that only know a name still produce a complete user document.
    ///
    /// # Errors
    /// Returns [`StoreError::Conflict`] when the username or email is taken and
    /// [`StoreError::Sqlite`] when the insert or the inherited ACL grant fails.
    async fn create_user(
        &self,
        username: &str,
        email: &str,
        hash_type: &str,
        password_hash: &str,
        password_salt: &str,
        admin: Admin,
    ) -> Result<User, StoreError>;

    /// Create a user and persist the optional profile fields.
    ///
    /// # Errors
    /// Returns [`StoreError::Conflict`] when the username or email is taken and
    /// [`StoreError::Sqlite`] when the insert or the inherited ACL grant fails.
    async fn create_user_with_profile(
        &self,
        username: &str,
        email: Option<&str>,
        hash_type: &str,
        password_hash: &str,
        password_salt: &str,
        admin: Admin,
        profile: &UserProfile,
    ) -> Result<User, StoreError>;

    /// Look a user up by username, or `None` when unknown.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_user(&self, username: &str) -> Result<Option<User>, StoreError>;

    /// Look a user up by id, or `None` when unknown.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_user_by_id(&self, id: &str) -> Result<Option<User>, StoreError>;

    /// List every user ordered by username.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_users(&self) -> Result<Vec<User>, StoreError>;

    /// List users, optionally filtered by case-insensitive email and exact
    /// external authentication uid.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_users_filtered(
        &self,
        email: Option<&str>,
        external_authentication_uid: Option<&str>,
    ) -> Result<Vec<User>, StoreError>;

    /// Update the fields the legacy PUT exposes; `None` keeps a field as is.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the user does not exist,
    /// [`StoreError::Conflict`] when the email is taken and
    /// [`StoreError::Sqlite`] when the write fails.
    async fn update_user(
        &self,
        username: &str,
        email: Option<&str>,
        password: Option<(&str, &str, &str)>,
        admin: Option<bool>,
    ) -> Result<User, StoreError>;

    /// Create a user with its profile, ACL, recovery flag and default key in
    /// one transaction.
    ///
    /// # Errors
    /// Returns [`StoreError::Conflict`] when the username or email is taken and
    /// [`StoreError::Sqlite`] when any part of the transaction fails; a failure
    /// must leave no account behind.
    async fn create_user_provisioned(
        &self,
        spec: &crate::NewUserProvision<'_>,
    ) -> Result<User, StoreError>;

    /// Apply a validated partial update, including optional renames.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the user does not exist and
    /// [`StoreError::Conflict`] when the new username or email is taken.
    async fn update_user_patch(
        &self,
        username: &str,
        patch: &UserPatch,
    ) -> Result<User, StoreError>;

    /// Replace the password hash only when the stored hash is still `expected`.
    ///
    /// Used by the legacy-hash upgrade after a successful login: a concurrent
    /// password change must not be overwritten by a rehash of the old one.
    ///
    /// Returns `false` when another writer changed the hash meanwhile.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the write fails.
    async fn update_user_password_if_unchanged(
        &self,
        username: &str,
        expected_hash: &str,
        password: (&str, &str, &str),
    ) -> Result<bool, StoreError>;

    /// True when both users belong to at least one common organization.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn users_share_org(
        &self,
        left_user_id: &str,
        right_user_id: &str,
    ) -> Result<bool, StoreError>;

    /// Enable or disable password-based system recovery for a user.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the user does not exist and
    /// [`StoreError::Sqlite`] when the write fails.
    async fn set_recovery_authentication_enabled(
        &self,
        username: &str,
        enabled: RecoveryAuthentication,
    ) -> Result<(), StoreError>;

    /// Delete a user, its actor keys and its authz entity.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the user does not exist and
    /// [`StoreError::Sqlite`] when the transaction fails.
    async fn delete_user(&self, username: &str) -> Result<(), StoreError>;

    /// Create a client, its authz actor and nothing else.
    ///
    /// # Errors
    /// Returns [`StoreError::Conflict`] when the name is taken in that
    /// organization and [`StoreError::Sqlite`] when the transaction fails.
    async fn create_client(
        &self,
        org_id: &str,
        name: &str,
        validator: Validator,
        admin: Admin,
    ) -> Result<Client, StoreError>;

    /// Create a client and give it the same ACL template as the org's
    /// `clients` container.
    ///
    /// `creator_authz_id` receives every permission on the new client; when it
    /// is `None` the client itself does.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the `clients` container is missing
    /// and [`StoreError::Conflict`] when the client name is taken.
    async fn create_client_with_acl(
        &self,
        org_id: &str,
        name: &str,
        validator: Validator,
        admin: Admin,
        creator_authz_id: Option<&str>,
    ) -> Result<Client, StoreError>;

    /// Create a client with its ACL, default key and group memberships in one
    /// transaction, so a crash cannot leave a partially provisioned client.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the `clients` container is missing
    /// and [`StoreError::Conflict`] when the client name is taken.
    async fn create_client_provisioned(
        &self,
        org_id: &str,
        name: &str,
        validator: Validator,
        admin: Admin,
        creator_authz_id: Option<&str>,
        public_key: Option<&str>,
    ) -> Result<Client, StoreError>;

    /// Rename a client and replace the flags that were supplied.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the client does not exist and
    /// [`StoreError::Conflict`] when the new name is taken.
    async fn update_client(
        &self,
        org_id: &str,
        name: &str,
        new_name: &str,
        validator: Option<bool>,
        admin: Option<bool>,
    ) -> Result<Client, StoreError>;

    /// Look a client up by name inside one organization.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_client(&self, org_id: &str, name: &str) -> Result<Option<Client>, StoreError>;

    /// List the clients of one organization ordered by name.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_clients(&self, org_id: &str) -> Result<Vec<Client>, StoreError>;

    /// Load only the clients whose ids are in `ids`; an empty list returns an
    /// empty vector without querying.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_clients_by_ids(
        &self,
        org_id: &str,
        ids: &[String],
    ) -> Result<Vec<Client>, StoreError>;

    /// Delete a client, its actor keys and its authz entity.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the client does not exist and
    /// [`StoreError::Sqlite`] when the transaction fails.
    async fn delete_client(&self, org_id: &str, name: &str) -> Result<(), StoreError>;

    /// Add a public key that never expires.
    ///
    /// # Errors
    /// Returns [`StoreError::Conflict`] when the key name is taken for that
    /// actor and [`StoreError::Sqlite`] when the insert fails.
    async fn add_actor_key(
        &self,
        actor_id: &str,
        actor_type: ActorType,
        key_name: &str,
        public_key: &str,
    ) -> Result<(), StoreError>;

    /// Replace the actor's `default` key, creating it when it does not exist.
    ///
    /// Replacing resets the lifetime to `infinity`, because the Chef API has no
    /// way to set an expiry through client or user PUTs.
    ///
    /// # Errors
    /// Returns [`StoreError::Invalid`] for an empty key and
    /// [`StoreError::Sqlite`] when the write fails.
    async fn update_or_create_default_key(
        &self,
        actor_id: &str,
        actor_type: ActorType,
        public_key: &str,
    ) -> Result<ActorKey, StoreError>;

    /// Create a key for an actor with an explicit expiry.
    ///
    /// `expires_at` is either `"infinity"` or an RFC 3339 timestamp; anything
    /// else is rejected so the read path never has to guess.
    ///
    /// # Errors
    /// Returns [`StoreError::Invalid`] for an empty key name or public key and
    /// for an unparseable expiry, or [`StoreError::Conflict`] when the key name
    /// is already used by that actor.
    async fn create_actor_key(
        &self,
        actor_id: &str,
        actor_type: ActorType,
        key_name: &str,
        public_key: &str,
        expires_at: &str,
    ) -> Result<ActorKey, StoreError>;

    /// Look one key up, or `None` when the actor has no such key.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_actor_key(
        &self,
        actor_id: &str,
        actor_type: ActorType,
        key_name: &str,
    ) -> Result<Option<ActorKey>, StoreError>;

    /// Update a key; omitted fields are preserved.
    ///
    /// Renaming the `default` key is rejected because it is the canonical key
    /// for the actor.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the key does not exist,
    /// [`StoreError::Invalid`] for an empty name, public key or expiry and for a
    /// rename of the `default` key, or [`StoreError::Conflict`] when the new
    /// name is taken.
    async fn update_actor_key(
        &self,
        actor_id: &str,
        actor_type: ActorType,
        key_name: &str,
        new_key_name: Option<&str>,
        public_key: Option<&str>,
        expires_at: Option<&str>,
    ) -> Result<ActorKey, StoreError>;

    /// Delete one key of an actor.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the key does not exist and
    /// [`StoreError::Sqlite`] when the write fails.
    async fn delete_actor_key(
        &self,
        actor_id: &str,
        actor_type: ActorType,
        key_name: &str,
    ) -> Result<(), StoreError>;

    /// Every key of an actor, expired ones included. Same as
    /// [`Self::list_actor_keys`]; kept for the Chef client API.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_actor_keys(
        &self,
        actor_id: &str,
        actor_type: ActorType,
    ) -> Result<Vec<ActorKey>, StoreError>;

    /// Every key of an actor ordered by key name, expired ones included and
    /// each carrying its computed `expired` flag.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_actor_keys(
        &self,
        actor_id: &str,
        actor_type: ActorType,
    ) -> Result<Vec<ActorKey>, StoreError>;

    /// Actors that answer to `name`: the org's client of that name and the
    /// user of that name, in that order.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when either lookup fails.
    async fn find_principals(
        &self,
        org_id: Option<&str>,
        name: &str,
    ) -> Result<Vec<Principal>, StoreError>;

    /// Every key of one principal.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_principal_keys(&self, principal: &Principal)
        -> Result<Vec<ActorKey>, StoreError>;
}

/// Authorization graph and ACL evaluation.
///
/// Implements Chef Server's object model: every protected thing is a row in
/// `authz_entities`, permissions are granted to actors and groups, and groups
/// may contain other groups. Implementations must reject group cycles and must
/// resolve group names in the `name`, `org::name` and `::name` syntax.
#[async_trait]
pub trait AuthzRepository: Send + Sync {
    /// Create a bare authz entity of type `actor` and return its authz id.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the insert fails.
    async fn create_actor(&self) -> Result<String, StoreError>;

    /// Create a bare authz entity of type `object` and return its authz id.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the insert fails.
    async fn create_object(&self) -> Result<String, StoreError>;

    /// Create a bare authz entity of type `group` and return its authz id.
    ///
    /// The name is not stored here; the `groups` row owns it.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the insert fails.
    async fn create_group(&self, name: &str) -> Result<String, StoreError>;

    /// Create a bare authz entity of type `container` and return its authz id.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the insert fails.
    async fn create_container(&self) -> Result<String, StoreError>;

    /// Create an organization container without an inherited ACL.
    ///
    /// # Errors
    /// Returns [`StoreError::Conflict`] when the container name already exists
    /// in that organization and [`StoreError::Sqlite`] on any other failure.
    async fn create_container_for_org(
        &self,
        org_id: &str,
        name: &str,
    ) -> Result<Container, StoreError>;

    /// Create an organization container and grant the creator every permission
    /// on it. Containers do not inherit their parent container's ACL.
    ///
    /// # Errors
    /// Returns [`StoreError::Conflict`] when the container name already exists
    /// in that organization and [`StoreError::Sqlite`] on any other failure.
    async fn create_container_for_org_with_acl(
        &self,
        org_id: &str,
        name: &str,
        creator_authz_id: &str,
    ) -> Result<Container, StoreError>;

    /// Create an organization group without an inherited ACL.
    ///
    /// # Errors
    /// Returns [`StoreError::Conflict`] when the group name already exists in
    /// that organization and [`StoreError::Sqlite`] on any other failure.
    async fn create_group_for_org(&self, org_id: &str, name: &str) -> Result<Group, StoreError>;

    /// Create an organization group that inherits the org's `groups` container
    /// ACL and then grants the creating actor all permissions on it.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the `groups` container is missing
    /// and [`StoreError::Conflict`] when the group name already exists.
    async fn create_group_for_org_with_acl(
        &self,
        org_id: &str,
        name: &str,
        creator_authz_id: &str,
    ) -> Result<Group, StoreError>;

    /// Look an organization group up by name.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_group(&self, org_id: &str, name: &str) -> Result<Option<Group>, StoreError>;

    /// Look an organization container up by name.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_container(
        &self,
        org_id: &str,
        name: &str,
    ) -> Result<Option<Container>, StoreError>;

    /// List an organization's groups ordered by name.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_groups(&self, org_id: &str) -> Result<Vec<Group>, StoreError>;

    /// List an organization's containers ordered by name.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_containers(&self, org_id: &str) -> Result<Vec<Container>, StoreError>;

    /// Rename a group, keeping its authz id and ACL.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the group does not exist and
    /// [`StoreError::Conflict`] when the new name is taken.
    async fn rename_group(
        &self,
        org_id: &str,
        name: &str,
        new_name: &str,
    ) -> Result<Group, StoreError>;

    /// Delete a group's authz entity, which drops its memberships and grants.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the group does not exist and
    /// [`StoreError::Sqlite`] when the delete fails.
    async fn delete_group(&self, org_id: &str, name: &str) -> Result<(), StoreError>;

    /// Delete a container's authz entity, which drops its grants.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the container does not exist and
    /// [`StoreError::Sqlite`] when the delete fails.
    async fn delete_container(&self, org_id: &str, name: &str) -> Result<(), StoreError>;

    /// List a group's direct members in the three buckets the Chef API exposes:
    /// usernames, client names and group names.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when a query fails.
    async fn list_group_members(
        &self,
        org_id: &str,
        group_authz_id: &str,
    ) -> Result<GroupMembers, StoreError>;

    /// Replace the members of each bucket that was supplied; `None` keeps that
    /// bucket untouched, matching the upstream PATCH-like PUT semantics.
    ///
    /// # Errors
    /// Returns [`StoreError::Invalid`] when a name does not resolve in the
    /// organization, when a group would contain itself or when the change would
    /// create a cycle, and [`StoreError::Sqlite`] when the write fails.
    async fn replace_group_members(
        &self,
        org_id: &str,
        group_authz_id: &str,
        users: Option<&[String]>,
        clients: Option<&[String]>,
        groups: Option<&[String]>,
    ) -> Result<(), StoreError>;

    /// Add one actor to a group. Adding an existing member is a no-op.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the insert fails, for example when
    /// either authz id does not exist.
    async fn add_group_member(
        &self,
        group_authz_id: &str,
        actor_authz_id: &str,
    ) -> Result<(), StoreError>;

    /// Remove one actor from a group. Removing a non-member is a no-op.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the delete fails.
    async fn remove_group_member(
        &self,
        group_authz_id: &str,
        actor_authz_id: &str,
    ) -> Result<(), StoreError>;

    /// Make `parent_group_authz_id` contain `child_group_authz_id`.
    ///
    /// The cycle check and the insert share one immediate transaction so two
    /// concurrent calls cannot each validate against the old graph.
    ///
    /// # Errors
    /// Returns [`StoreError::Invalid`] for a self-reference or a cycle and
    /// [`StoreError::Sqlite`] when the transaction fails.
    async fn add_group_child(
        &self,
        parent_group_authz_id: &str,
        child_group_authz_id: &str,
    ) -> Result<(), StoreError>;

    /// Reject the edge when the child already reaches the parent.
    ///
    /// Read-only: the check runs in a transaction that is rolled back.
    ///
    /// # Errors
    /// Returns [`StoreError::Invalid`] for a self-reference or a cycle and
    /// [`StoreError::Sqlite`] when the query fails.
    async fn ensure_acyclic(
        &self,
        parent_group_authz_id: &str,
        child_group_authz_id: &str,
    ) -> Result<(), StoreError>;

    /// Grant one permission on a target to an actor, a group, or both.
    /// Granting what is already granted is a no-op.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when an insert fails, for example when a
    /// referenced authz id does not exist.
    async fn set_acl(
        &self,
        target_authz_id: &str,
        permission: Permission,
        actor_authz_id: Option<&str>,
        group_authz_id: Option<&str>,
    ) -> Result<(), StoreError>;

    /// Read the full ACL of a target. Every permission is present, even when
    /// its ACE is empty; actors are ordered clients first, then users.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the target is unknown and
    /// [`StoreError::Sqlite`] when a query fails.
    async fn get_acl(&self, target_authz_id: &str) -> Result<Acl, StoreError>;

    /// Read the full ACL of a target with users and clients kept separate.
    ///
    /// Group names are scoped relative to the target's organization: local
    /// groups are unqualified, foreign ones are `org::name` and global ones are
    /// `::name`.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the target is unknown and
    /// [`StoreError::Sqlite`] when a query fails.
    async fn get_acl_entries(&self, target_authz_id: &str) -> Result<Vec<AclEntry>, StoreError>;

    /// Replace one permission's ACE from a combined actor-name list.
    ///
    /// Names are resolved in the target's organization; a name that is both a
    /// user and a client of that organization is rejected as ambiguous.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the target is unknown and
    /// [`StoreError::Invalid`] when a name does not resolve; nothing is changed
    /// in that case.
    async fn set_acl_for_permission(
        &self,
        target_authz_id: &str,
        permission: Permission,
        actors: &[String],
        groups: &[String],
    ) -> Result<(), StoreError>;

    /// Replace one permission's ACE from explicit `users` and `clients` lists.
    ///
    /// Unlike the legacy actor form this never treats a shared name as
    /// ambiguous, because the caller named each actor's type.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the target is unknown and
    /// [`StoreError::Invalid`] when a user or client does not resolve, or when
    /// clients are named for a target without an organization.
    async fn set_acl_for_permission_split(
        &self,
        target_authz_id: &str,
        permission: Permission,
        users: &[String],
        clients: &[String],
        groups: &[String],
    ) -> Result<(), StoreError>;

    /// Grant every permission on a target to one actor.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the transaction fails.
    async fn grant_actor_all(
        &self,
        target_authz_id: &str,
        actor_authz_id: &str,
    ) -> Result<(), StoreError>;

    /// Find or create a group that is not scoped to an organization.
    ///
    /// A concurrent creator wins the unique name; the loser returns the winner
    /// instead of surfacing a conflict. A new group grants itself every
    /// permission.
    ///
    /// # Errors
    /// Returns [`StoreError::Conflict`] only when the winner vanished between
    /// the insert and the read, and [`StoreError::Sqlite`] on failure.
    async fn ensure_global_group(&self, name: &str) -> Result<Group, StoreError>;

    /// Look a global group up by name.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_global_group(&self, name: &str) -> Result<Option<Group>, StoreError>;

    /// List every global group ordered by name.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_global_groups(&self) -> Result<Vec<Group>, StoreError>;

    /// Remove a global group and every ACL/membership row that references its
    /// authz entity. Missing groups are a no-op so cleanup stays idempotent.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the transaction fails.
    async fn delete_global_group(&self, name: &str) -> Result<(), StoreError>;

    /// Find or create a container that is not scoped to an organization.
    ///
    /// Creating the `users` container seeds `::server-admins`
    /// create/read/update/delete on it, matching the upstream bootstrap;
    /// `organizations` gets no group grant.
    ///
    /// # Errors
    /// Returns [`StoreError::Conflict`] only when a concurrent creator's row
    /// vanished before the read, and [`StoreError::Sqlite`] on failure.
    async fn ensure_global_container(&self, name: &str) -> Result<GlobalContainer, StoreError>;

    /// Look a global container up by name.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_global_container(
        &self,
        name: &str,
    ) -> Result<Option<GlobalContainer>, StoreError>;

    /// List every global container ordered by name.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_global_containers(&self) -> Result<Vec<GlobalContainer>, StoreError>;

    /// Remove every ACE that names `group_authz_id` on `target_authz_id`.
    ///
    /// Used to keep the bootstrap superuser account unmanageable by the
    /// `server-admins` group. Missing rows are a no-op.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the delete fails.
    async fn revoke_group_acl(
        &self,
        target_authz_id: &str,
        group_authz_id: &str,
    ) -> Result<(), StoreError>;

    /// Count authorization entities that no organization, user, client,
    /// group, container, or stored object references.
    ///
    /// ACL and group-membership rows alone do not keep an entity alive: a
    /// grant whose underlying actor or object is gone is exactly what
    /// `cleanup-bifrost` removes. Callers that only want a report should use
    /// this estimate instead of [`Self::delete_orphan_authz_entities`].
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn count_orphan_authz_entities(&self) -> Result<u64, StoreError>;

    /// Delete authorization entities that no organization, user, client,
    /// group, container, or stored object references, along with any ACL and
    /// group-membership rows that still point at them.
    ///
    /// Returns the number of entities removed. Returns `0` when a previous run
    /// already cleaned the database, so repeated runs are safe.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the transaction fails; nothing is
    /// removed in that case.
    async fn delete_orphan_authz_entities(&self) -> Result<u64, StoreError>;

    /// Repair records written before object ACLs were inherited at creation.
    ///
    /// Only targets with no ACE at all are touched: each gets its container's
    /// actor and group ACEs and, for users and non-validator clients, every
    /// permission on itself. Returns the number of repaired targets.
    ///
    /// # Errors
    /// Returns [`StoreError::Invalid`] naming the first record that cannot be
    /// repaired and [`StoreError::Sqlite`] when a query fails. Batches before
    /// the failing one stay repaired; the pass is idempotent, so it can be
    /// retried.
    async fn backfill_inherited_acls(&self) -> Result<u64, StoreError>;

    /// True when the actor holds `permission` on the target, either directly or
    /// through a group it is a member of at any depth.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn check_permission(
        &self,
        actor_authz_id: &str,
        target_authz_id: &str,
        permission: Permission,
    ) -> Result<bool, StoreError>;

    /// The subset of `target_authz_ids` the actor may access with `permission`.
    ///
    /// One query instead of one per target; used by ACL-filtered listings.
    /// Targets the actor cannot access are simply absent from the result.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when a query fails.
    async fn check_permissions(
        &self,
        actor_authz_id: &str,
        target_authz_ids: &[String],
        permission: Permission,
    ) -> Result<std::collections::HashSet<String>, StoreError>;

    /// Resolve an ACL URL object type and name to its authz id.
    ///
    /// Supported types mirror the `/_acl` route table; an unknown type returns
    /// `None` rather than an error.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_acl_target(
        &self,
        org_id: &str,
        object_type: &str,
        name: &str,
    ) -> Result<Option<String>, StoreError>;

    /// Add a user to an organization and grant the org's read-access group
    /// `read` on the user. Adding an existing member is a no-op.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the transaction fails or the user id
    /// is unknown.
    async fn associate_user_org(&self, org_id: &str, user_id: &str) -> Result<(), StoreError>;

    /// Delete an organization and every row that belongs to it.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the transaction fails; the delete is
    /// atomic, so a failure leaves the organization intact.
    async fn delete_org(&self, org_id: &str) -> Result<(), StoreError>;
}

/// Nodes, roles, environments, data bags and data bag items.
///
/// These are the Chef objects a client reads and writes during a converge, so
/// the implementations own the object body, the environment it is pinned to,
/// and the authz entity that guards the ACL.
#[async_trait]
pub trait ObjectRepository: Send + Sync {
    /// Create a node and its authz entity with the container's inherited ACL.
    ///
    /// # Errors
    /// Returns [`StoreError::Conflict`] when the node name is taken in that
    /// organization and [`StoreError::Sqlite`] on any other failure.
    async fn create_node(&self, org_id: &str, node: NewNode<'_>) -> Result<StoredNode, StoreError>;

    /// Look a node up by name inside one organization.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_node(&self, org_id: &str, name: &str) -> Result<Option<StoredNode>, StoreError>;

    /// List the nodes of one organization ordered by name.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_nodes(&self, org_id: &str) -> Result<Vec<StoredNode>, StoreError>;

    /// Load only the nodes whose ids are in `ids`; an empty list returns an
    /// empty vector without querying.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_nodes_by_ids(
        &self,
        org_id: &str,
        ids: &[String],
    ) -> Result<Vec<StoredNode>, StoreError>;

    /// List the node names of one organization without loading their bodies.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_node_names(&self, org_id: &str) -> Result<Vec<String>, StoreError>;

    /// Count all nodes across every organization.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn count_nodes(&self) -> Result<u64, StoreError>;

    /// List the nodes of one organization that are pinned to an environment.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_nodes_in_environment(
        &self,
        org_id: &str,
        environment: &str,
    ) -> Result<Vec<StoredNode>, StoreError>;

    /// Replace a node's body, environment and policy pin.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the node does not exist and
    /// [`StoreError::Sqlite`] when the write fails.
    async fn update_node(
        &self,
        org_id: &str,
        name: &str,
        body: &str,
        environment: &str,
        policy_name: Option<&str>,
        policy_group: Option<&str>,
    ) -> Result<StoredNode, StoreError>;

    /// Delete a node and its authz entity.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the node does not exist and
    /// [`StoreError::Sqlite`] when the delete fails.
    async fn delete_node(&self, org_id: &str, name: &str) -> Result<(), StoreError>;

    /// Create an environment with its authz entity and inherited ACL.
    ///
    /// # Errors
    /// Returns [`StoreError::Conflict`] when the name is taken in that
    /// organization and [`StoreError::Sqlite`] on any other failure.
    async fn create_environment(
        &self,
        org_id: &str,
        name: &str,
        body: &str,
        creator_authz_id: &str,
    ) -> Result<StoredObject, StoreError>;

    /// Look an environment up by name inside one organization.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_environment(
        &self,
        org_id: &str,
        name: &str,
    ) -> Result<Option<StoredObject>, StoreError>;

    /// List the environments of one organization ordered by name.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_environments(&self, org_id: &str) -> Result<Vec<StoredObject>, StoreError>;

    /// Load only the environments whose ids are in `ids`.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_environments_by_ids(
        &self,
        org_id: &str,
        ids: &[String],
    ) -> Result<Vec<StoredObject>, StoreError>;

    /// List the environment names of one organization without their bodies.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_environment_names(&self, org_id: &str) -> Result<Vec<String>, StoreError>;

    /// Replace an environment's body.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the environment does not exist and
    /// [`StoreError::Sqlite`] when the write fails.
    async fn update_environment(
        &self,
        org_id: &str,
        name: &str,
        body: &str,
    ) -> Result<StoredObject, StoreError>;

    /// Delete an environment and its authz entity.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the environment does not exist and
    /// [`StoreError::Sqlite`] when the delete fails.
    async fn delete_environment(&self, org_id: &str, name: &str) -> Result<(), StoreError>;

    /// Create a role with its authz entity and inherited ACL.
    ///
    /// # Errors
    /// Returns [`StoreError::Conflict`] when the name is taken in that
    /// organization and [`StoreError::Sqlite`] on any other failure.
    async fn create_role(
        &self,
        org_id: &str,
        name: &str,
        body: &str,
        creator_authz_id: &str,
    ) -> Result<StoredObject, StoreError>;

    /// Look a role up by name inside one organization.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_role(&self, org_id: &str, name: &str)
        -> Result<Option<StoredObject>, StoreError>;

    /// List the roles of one organization ordered by name.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_roles(&self, org_id: &str) -> Result<Vec<StoredObject>, StoreError>;

    /// Load only the roles whose ids are in `ids`.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_roles_by_ids(
        &self,
        org_id: &str,
        ids: &[String],
    ) -> Result<Vec<StoredObject>, StoreError>;

    /// List the role names of one organization without their bodies.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_role_names(&self, org_id: &str) -> Result<Vec<String>, StoreError>;

    /// Replace a role's body.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the role does not exist and
    /// [`StoreError::Sqlite`] when the write fails.
    async fn update_role(
        &self,
        org_id: &str,
        name: &str,
        body: &str,
    ) -> Result<StoredObject, StoreError>;

    /// Delete a role and its authz entity.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the role does not exist and
    /// [`StoreError::Sqlite`] when the delete fails.
    async fn delete_role(&self, org_id: &str, name: &str) -> Result<(), StoreError>;

    /// Create an empty data bag with its authz entity and inherited ACL.
    ///
    /// # Errors
    /// Returns [`StoreError::Conflict`] when the name is taken in that
    /// organization and [`StoreError::Sqlite`] on any other failure.
    async fn create_data_bag(
        &self,
        org_id: &str,
        name: &str,
        creator_authz_id: &str,
    ) -> Result<StoredObject, StoreError>;

    /// Look a data bag up by name inside one organization.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_data_bag(
        &self,
        org_id: &str,
        name: &str,
    ) -> Result<Option<StoredObject>, StoreError>;

    /// List the data bags of one organization ordered by name.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_data_bags(&self, org_id: &str) -> Result<Vec<StoredObject>, StoreError>;

    /// List the data bag names of one organization.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_data_bag_names(&self, org_id: &str) -> Result<Vec<String>, StoreError>;

    /// Delete a data bag and return the ids of the items it cascaded away.
    ///
    /// The caller de-indexes exactly those ids; listing them before the delete
    /// would miss an item created in between.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the data bag does not exist and
    /// [`StoreError::Sqlite`] when the transaction fails.
    async fn delete_data_bag(&self, org_id: &str, name: &str) -> Result<Vec<String>, StoreError>;

    /// Create an item inside an existing data bag.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the data bag does not exist,
    /// [`StoreError::Conflict`] when the item name is already used in it, and
    /// [`StoreError::Sqlite`] on any other failure.
    async fn create_data_bag_item(
        &self,
        org_id: &str,
        data_bag_name: &str,
        item_name: &str,
        body: &str,
    ) -> Result<StoredDataBagItem, StoreError>;

    /// Look one data bag item up by name.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_data_bag_item(
        &self,
        org_id: &str,
        data_bag_name: &str,
        item_name: &str,
    ) -> Result<Option<StoredDataBagItem>, StoreError>;

    /// List the items of one data bag ordered by name.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_data_bag_items(
        &self,
        org_id: &str,
        data_bag_name: &str,
    ) -> Result<Vec<StoredDataBagItem>, StoreError>;

    /// Load only the data bag items whose ids are in `ids`.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_data_bag_items_by_ids(
        &self,
        org_id: &str,
        data_bag_name: &str,
        ids: &[String],
    ) -> Result<Vec<StoredDataBagItem>, StoreError>;

    /// Replace the body of one data bag item.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the item does not exist and
    /// [`StoreError::Sqlite`] when the write fails.
    async fn update_data_bag_item(
        &self,
        org_id: &str,
        data_bag_name: &str,
        item_name: &str,
        body: &str,
    ) -> Result<StoredDataBagItem, StoreError>;

    /// Delete one data bag item.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the item does not exist and
    /// [`StoreError::Sqlite`] when the delete fails.
    async fn delete_data_bag_item(
        &self,
        org_id: &str,
        data_bag_name: &str,
        item_name: &str,
    ) -> Result<(), StoreError>;
}

/// Sandbox and checksum tracking.
///
/// A cookbook upload first creates a sandbox, then uploads each missing
/// checksum, then commits the sandbox. The commit is what makes the checksums
/// count as present for later uploads.
#[async_trait]
pub trait SandboxRepository: Send + Sync {
    /// Create a sandbox and report, per requested checksum, whether it is
    /// already known. Returns the sandbox id and one check per input.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the transaction fails.
    async fn create_sandbox(
        &self,
        org_id: &str,
        checksums: &[String],
    ) -> Result<(String, Vec<SandboxCheck>), StoreError>;

    /// The checksums one sandbox still expects, for the upload listing.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn sandbox_checksums(
        &self,
        org_id: &str,
        sandbox_id: &str,
    ) -> Result<Vec<String>, StoreError>;

    /// True when the sandbox exists in that organization.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn sandbox_exists(&self, org_id: &str, sandbox_id: &str) -> Result<bool, StoreError>;

    /// The sandbox's creation timestamp, or `None` when it does not exist.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn sandbox_created_at(
        &self,
        org_id: &str,
        sandbox_id: &str,
    ) -> Result<Option<String>, StoreError>;

    /// Mark a sandbox committed so its checksums count as uploaded.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the write fails.
    async fn commit_sandbox(&self, org_id: &str, sandbox_id: &str) -> Result<(), StoreError>;

    /// True when the checksum is known, either committed or uploaded into a
    /// sandbox.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn checksum_exists(&self, org_id: &str, checksum: &str) -> Result<bool, StoreError>;

    /// Every committed checksum for an organization, ordered by checksum.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_checksums(&self, org_id: &str) -> Result<Vec<String>, StoreError>;

    /// The subset of `checksums` that is already known.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn existing_checksums(
        &self,
        org_id: &str,
        checksums: &[String],
    ) -> Result<Vec<String>, StoreError>;

    /// Insert checksum rows that do not exist yet. Repeating the call is a no-op.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the transaction fails.
    async fn ensure_checksums(&self, org_id: &str, checksums: &[String]) -> Result<(), StoreError>;

    /// Delete checksum rows for `checksums` that no stored cookbook version
    /// and no stored cookbook artifact version references, returning the
    /// removed checksums.
    ///
    /// Callers delete the object-store blob for every returned checksum.
    /// Checksums that are still referenced are kept, row and blob alike.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the transaction fails.
    async fn release_unreferenced_checksums(
        &self,
        org_id: &str,
        checksums: &[String],
    ) -> Result<Vec<String>, StoreError>;

    /// The checksum's own id/name when it is known, else `None`.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_checksum(
        &self,
        org_id: &str,
        checksum: &str,
    ) -> Result<Option<String>, StoreError>;
}

/// Cookbook versions and their checksums.
#[async_trait]
pub trait CookbookRepository: Send + Sync {
    /// Create a cookbook and one version of it, and link the version's
    /// checksums.
    ///
    /// # Errors
    /// Returns [`StoreError::Conflict`] when that name and version already
    /// exist and [`StoreError::Sqlite`] when the transaction fails.
    #[expect(
        clippy::too_many_arguments,
        reason = "one call carries the whole Chef cookbook-version payload"
    )]
    async fn create_cookbook_version(
        &self,
        org_id: &str,
        name: &str,
        version: &str,
        manifest: &str,
        checksums: &[String],
        frozen: Frozen,
        creator_authz_id: &str,
    ) -> Result<StoredCookbookVersion, StoreError>;

    /// Look one cookbook version up by name and version string.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_cookbook_version(
        &self,
        org_id: &str,
        name: &str,
        version: &str,
    ) -> Result<Option<StoredCookbookVersion>, StoreError>;

    /// List every cookbook version of one organization.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_cookbook_versions(
        &self,
        org_id: &str,
    ) -> Result<Vec<StoredCookbookVersion>, StoreError>;

    /// Replace a version's manifest, checksum links and frozen flag.
    ///
    /// Returns the updated version and the checksums that are no longer
    /// referenced and may be de-indexed.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the version does not exist and
    /// [`StoreError::Sqlite`] when the transaction fails.
    #[expect(
        clippy::too_many_arguments,
        reason = "one call carries the whole Chef cookbook-version payload"
    )]
    async fn update_cookbook_version(
        &self,
        org_id: &str,
        name: &str,
        version: &str,
        manifest: &str,
        checksums: &[String],
        frozen: Frozen,
        updater_authz_id: &str,
    ) -> Result<(StoredCookbookVersion, Vec<String>), StoreError>;

    /// Delete one cookbook version, returning it and the checksums that became
    /// unreferenced.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the version does not exist and
    /// [`StoreError::Sqlite`] when the transaction fails.
    async fn delete_cookbook_version(
        &self,
        org_id: &str,
        name: &str,
        version: &str,
    ) -> Result<(StoredCookbookVersion, Vec<String>), StoreError>;
}

/// Policyfiles, revisions, groups and group/revision associations.
#[async_trait]
pub trait PolicyRepository: Send + Sync {
    /// Create a policy and one revision of it.
    ///
    /// # Errors
    /// Returns [`StoreError::Conflict`] when the revision id already exists and
    /// [`StoreError::Sqlite`] when the transaction fails.
    async fn create_policy_revision(
        &self,
        org_id: &str,
        name: &str,
        revision_id: &str,
        body: &str,
        creator_authz_id: &str,
    ) -> Result<StoredPolicyRevision, StoreError>;

    /// Look a policy up, including its revisions.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_policy(
        &self,
        org_id: &str,
        name: &str,
    ) -> Result<Option<StoredPolicy>, StoreError>;

    /// List the policies of one organization.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_policies(&self, org_id: &str) -> Result<Vec<StoredPolicy>, StoreError>;

    /// Look one revision of a policy up.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_policy_revision(
        &self,
        org_id: &str,
        name: &str,
        revision_id: &str,
    ) -> Result<Option<StoredPolicyRevision>, StoreError>;

    /// List the revisions of one policy, newest first.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_policy_revisions(
        &self,
        org_id: &str,
        name: &str,
    ) -> Result<Vec<StoredPolicyRevision>, StoreError>;

    /// List every revision of every policy in one organization, which backs the
    /// bulk endpoint the Chef API exposes.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_all_policy_revisions(
        &self,
        org_id: &str,
    ) -> Result<Vec<StoredPolicyRevision>, StoreError>;

    /// List `(policy name, revision id)` pairs for one organization.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_policy_revision_refs(
        &self,
        org_id: &str,
    ) -> Result<Vec<(String, String)>, StoreError>;

    /// Delete a policy and every revision of it.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the policy does not exist and
    /// [`StoreError::Sqlite`] when the transaction fails.
    async fn delete_policy(&self, org_id: &str, name: &str) -> Result<(), StoreError>;

    /// Delete one revision of a policy.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the revision does not exist and
    /// [`StoreError::Sqlite`] when the delete fails.
    async fn delete_policy_revision(
        &self,
        org_id: &str,
        name: &str,
        revision_id: &str,
    ) -> Result<(), StoreError>;

    /// Create a policy group with its authz entity and inherited ACL.
    ///
    /// # Errors
    /// Returns [`StoreError::Conflict`] when the name is taken in that
    /// organization and [`StoreError::Sqlite`] on any other failure.
    async fn create_policy_group(
        &self,
        org_id: &str,
        name: &str,
        body: &str,
        creator_authz_id: &str,
    ) -> Result<StoredPolicyGroup, StoreError>;

    /// Look a policy group up by name.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_policy_group(
        &self,
        org_id: &str,
        name: &str,
    ) -> Result<Option<StoredPolicyGroup>, StoreError>;

    /// List the policy groups of one organization.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_policy_groups(&self, org_id: &str) -> Result<Vec<StoredPolicyGroup>, StoreError>;

    /// Delete a policy group and its associations.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the policy group does not exist and
    /// [`StoreError::Sqlite`] when the transaction fails.
    async fn delete_policy_group(&self, org_id: &str, name: &str) -> Result<(), StoreError>;

    /// Point a policy group at a policy revision, creating the group when it
    /// does not exist yet.
    ///
    /// Returns the association and whether the revision was created by this
    /// call.
    ///
    /// # Errors
    /// Returns [`StoreError::Conflict`] when the revision body differs from the
    /// stored one and [`StoreError::Sqlite`] when the transaction fails.
    #[expect(
        clippy::too_many_arguments,
        reason = "one call carries the association, the revision and the group body"
    )]
    async fn associate_policy_revision(
        &self,
        org_id: &str,
        group_name: &str,
        policy_name: &str,
        revision_id: &str,
        body: &str,
        group_body: &str,
        creator_authz_id: &str,
    ) -> Result<(StoredPolicyGroupAssociation, bool), StoreError>;

    /// Look one group/revision association up.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_policy_group_association(
        &self,
        org_id: &str,
        group_name: &str,
        policy_name: &str,
    ) -> Result<Option<StoredPolicyGroupAssociation>, StoreError>;

    /// List the revision associations of one policy group.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_policy_group_associations(
        &self,
        org_id: &str,
        group_name: &str,
    ) -> Result<Vec<StoredPolicyGroupAssociation>, StoreError>;

    /// List the policy groups pinned to one revision.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_policy_groups_for_revision(
        &self,
        org_id: &str,
        policy_name: &str,
        revision_id: &str,
    ) -> Result<Vec<String>, StoreError>;

    /// Remove one group/revision association.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the association does not exist and
    /// [`StoreError::Sqlite`] when the delete fails.
    async fn delete_policy_group_association(
        &self,
        org_id: &str,
        group_name: &str,
        policy_name: &str,
    ) -> Result<(), StoreError>;
}

/// Cookbook artifacts and their versions.
#[async_trait]
pub trait ArtifactRepository: Send + Sync {
    /// List the cookbook artifacts of one organization.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_cookbook_artifacts(
        &self,
        org_id: &str,
    ) -> Result<Vec<StoredCookbookArtifact>, StoreError>;

    /// Look a cookbook artifact up by name, including its versions.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_cookbook_artifact(
        &self,
        org_id: &str,
        name: &str,
    ) -> Result<Option<StoredCookbookArtifact>, StoreError>;

    /// Look one artifact version up by its identifier.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_cookbook_artifact_version(
        &self,
        org_id: &str,
        name: &str,
        identifier: &str,
    ) -> Result<Option<StoredCookbookArtifactVersion>, StoreError>;

    /// Create an artifact and one version of it, linking its checksums.
    ///
    /// # Errors
    /// Returns [`StoreError::Conflict`] when that name and identifier already
    /// exist and [`StoreError::Sqlite`] when the transaction fails.
    async fn create_cookbook_artifact_version(
        &self,
        org_id: &str,
        name: &str,
        identifier: &str,
        manifest: &str,
        checksums: &[String],
        creator_authz_id: &str,
    ) -> Result<StoredCookbookArtifactVersion, StoreError>;

    /// Delete one artifact version, returning it and the checksums that became
    /// unreferenced.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the version does not exist and
    /// [`StoreError::Sqlite`] when the transaction fails.
    async fn delete_cookbook_artifact_version(
        &self,
        org_id: &str,
        name: &str,
        identifier: &str,
    ) -> Result<(StoredCookbookArtifactVersion, Vec<String>), StoreError>;
}

/// Organization memberships and invitations.
#[async_trait]
pub trait MembershipRepository: Send + Sync {
    /// List the users that belong to one organization.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_org_users(&self, org_id: &str) -> Result<Vec<User>, StoreError>;

    /// True when the user is associated with the organization.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn is_user_in_org(&self, org_id: &str, user_id: &str) -> Result<bool, StoreError>;

    /// Associate a user with an organization. Repeating the call is a no-op.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the transaction fails.
    async fn add_user_to_org(&self, org_id: &str, user_id: &str) -> Result<(), StoreError>;

    /// Remove a user from an organization and drop the org's read grant on it.
    ///
    /// `username` names the user in error messages so the caller does not have
    /// to resolve it again.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the transaction fails.
    async fn remove_user_from_org(
        &self,
        org_id: &str,
        user_id: &str,
        username: &str,
    ) -> Result<(), StoreError>;

    /// List the organizations one user belongs to.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_user_orgs(&self, user_id: &str) -> Result<Vec<Org>, StoreError>;

    /// True when the actor is a direct or transitive member of the group.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn user_in_group(
        &self,
        group_authz_id: &str,
        actor_authz_id: &str,
    ) -> Result<bool, StoreError>;

    /// True when the actor is an admin of at least one organization the user
    /// belongs to.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn is_org_admin_for_user(
        &self,
        actor_authz_id: &str,
        user_id: &str,
    ) -> Result<bool, StoreError>;

    /// Invite a user to an organization.
    ///
    /// # Errors
    /// Returns [`StoreError::Conflict`] when an invitation for that user and
    /// organization already exists and [`StoreError::Sqlite`] on failure.
    async fn create_invitation(
        &self,
        org_id: &str,
        user_id: &str,
        last_updated_by: &str,
    ) -> Result<Invitation, StoreError>;

    /// Look an invitation up by id.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_invitation(&self, id: &str) -> Result<Option<Invitation>, StoreError>;

    /// List the invitations issued by one organization.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_org_invitations(&self, org_id: &str) -> Result<Vec<Invitation>, StoreError>;

    /// List the invitations addressed to one user.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_user_invitations(&self, user_id: &str) -> Result<Vec<Invitation>, StoreError>;

    /// Count the invitations addressed to one user, for quota checks.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn count_user_invitations(&self, user_id: &str) -> Result<usize, StoreError>;

    /// Delete one invitation.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the invitation does not exist and
    /// [`StoreError::Sqlite`] when the delete fails.
    async fn delete_invitation(&self, id: &str) -> Result<(), StoreError>;

    /// Accept an invitation: add the user to the organization and delete the
    /// invitation in one transaction.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the invitation does not exist and
    /// [`StoreError::Sqlite`] when the transaction fails.
    async fn accept_invitation(&self, id: &str) -> Result<Invitation, StoreError>;

    /// Reject an invitation, deleting it.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the invitation does not exist and
    /// [`StoreError::Sqlite`] when the delete fails.
    async fn reject_invitation(&self, id: &str) -> Result<Invitation, StoreError>;
}

/// OAuth applications, grants, tokens, browser sessions and password resets.
///
/// Secret material is stored hashed where the protocol allows it; the
/// implementations must make the consuming operations (code exchange, refresh
/// rotation, reset redemption) atomic so a token cannot be spent twice.
#[async_trait]
pub trait OAuthRepository: Send + Sync {
    /// Register an OAuth application.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the insert fails.
    async fn create_oauth_application(
        &self,
        name: &str,
        redirect_uri: &str,
        scopes: &str,
        confidential: Confidential,
    ) -> Result<OAuthApplication, StoreError>;

    /// Look an application up by numeric id.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_oauth_application(&self, id: i64)
        -> Result<Option<OAuthApplication>, StoreError>;

    /// Look an application up by its public uid, which is what the client
    /// sends in `client_id`.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_oauth_application_by_uid(
        &self,
        uid: &str,
    ) -> Result<Option<OAuthApplication>, StoreError>;

    /// List every registered application.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_oauth_applications(&self) -> Result<Vec<OAuthApplication>, StoreError>;

    /// Update the name and redirect URI that were supplied.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the application does not exist and
    /// [`StoreError::Sqlite`] when the write fails.
    async fn update_oauth_application(
        &self,
        id: i64,
        name: Option<&str>,
        redirect_uri: Option<&str>,
    ) -> Result<OAuthApplication, StoreError>;

    /// Delete an application and everything issued for it.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the application does not exist and
    /// [`StoreError::Sqlite`] when the transaction fails.
    async fn delete_oauth_application(&self, id: i64) -> Result<(), StoreError>;

    /// Issue an authorization code for the authorization-code flow.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the insert fails.
    async fn create_oauth_access_grant(
        &self,
        resource_owner_id: &str,
        application_id: i64,
        redirect_uri: &str,
        scopes: &str,
        expires_in: i64,
    ) -> Result<OAuthAccessGrant, StoreError>;

    /// Look an authorization code up without consuming it.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_oauth_access_grant(
        &self,
        token: &str,
    ) -> Result<Option<OAuthAccessGrant>, StoreError>;

    /// Revoke an authorization code.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the delete fails.
    async fn revoke_oauth_access_grant(&self, token: &str) -> Result<(), StoreError>;

    /// Atomically consume an authorization code. `None` means the code is
    /// unknown or was already exchanged.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the transaction fails.
    async fn consume_oauth_access_grant(
        &self,
        token: &str,
    ) -> Result<Option<OAuthAccessGrant>, StoreError>;

    /// Issue an access token, and a refresh token when asked.
    ///
    /// A `None` expiry means the token does not expire.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the transaction fails.
    async fn create_oauth_access_token(
        &self,
        resource_owner_id: &str,
        application_id: i64,
        scopes: &str,
        expires_in: Option<i64>,
        include_refresh_token: RefreshToken,
    ) -> Result<OAuthAccessToken, StoreError>;

    /// Look an access token up by its bearer value.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_oauth_access_token(
        &self,
        token: &str,
    ) -> Result<Option<OAuthAccessToken>, StoreError>;

    /// Look the token family up by its refresh token.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_oauth_access_token_by_refresh(
        &self,
        refresh_token: &str,
    ) -> Result<Option<OAuthAccessToken>, StoreError>;

    /// Active (not revoked) access tokens owned by a resource owner, newest
    /// first. Backs `GET /id/oauth/authorized_applications`.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_oauth_access_tokens_for_owner(
        &self,
        resource_owner_id: &str,
    ) -> Result<Vec<OAuthAccessToken>, StoreError>;

    /// Revoke every access token and pending grant for one application and
    /// resource owner. Backs `DELETE /id/oauth/authorized_applications/:id`.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the transaction fails.
    async fn revoke_oauth_tokens_and_grants_for(
        &self,
        application_id: i64,
        resource_owner_id: &str,
    ) -> Result<(), StoreError>;

    /// Revoke one access token and its refresh token.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the write fails.
    async fn revoke_oauth_access_token(&self, token: &str) -> Result<(), StoreError>;

    /// Revoke the token family that belongs to a refresh token.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the write fails.
    async fn revoke_oauth_access_token_by_refresh(
        &self,
        refresh_token: &str,
    ) -> Result<(), StoreError>;

    /// Atomically revoke a refresh token and issue its successor in one
    /// transaction. `None` means the token is unknown or already rotated.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the transaction fails.
    async fn rotate_oauth_access_token(
        &self,
        refresh_token: &str,
        expires_in: Option<i64>,
    ) -> Result<Option<OAuthAccessToken>, StoreError>;

    /// Create a browser session for the sign-in UI and return its cookie value.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the insert fails.
    async fn create_id_session(&self, username: &str) -> Result<String, StoreError>;

    /// Resolve a browser session cookie to its username.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_id_session(&self, token: &str) -> Result<Option<String>, StoreError>;

    /// Delete one browser session (sign out).
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the delete fails.
    async fn delete_id_session(&self, token: &str) -> Result<(), StoreError>;

    /// Drop every browser session of a user, e.g. after a password change.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the delete fails.
    async fn delete_id_sessions_for(&self, username: &str) -> Result<u64, StoreError>;

    /// Create a single-use password-reset token for a user.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the insert fails.
    async fn create_password_reset_token(&self, username: &str) -> Result<String, StoreError>;

    /// Resolve a reset token that is younger than `max_age_seconds`.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_password_reset_token(
        &self,
        token: &str,
        max_age_seconds: i64,
    ) -> Result<Option<String>, StoreError>;

    /// Atomically redeem a reset token younger than `max_age_seconds`. `None`
    /// means the token is unknown, expired or already used.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the transaction fails.
    async fn consume_password_reset_token(
        &self,
        token: &str,
        max_age_seconds: i64,
    ) -> Result<Option<String>, StoreError>;
}

/// Raw key/value storage plus the operator maintenance flag.
#[async_trait]
pub trait KvRepository: Send + Sync {
    /// Read a value, or `None` when the key does not exist.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn get_kv(&self, key: &str) -> Result<Option<String>, StoreError>;

    /// Write a value, replacing any previous one.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the write fails.
    async fn set_kv(&self, key: &str, value: &str) -> Result<(), StoreError>;

    /// Remove a key. Returns whether a row was removed.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the delete fails.
    async fn remove_kv(&self, key: &str) -> Result<bool, StoreError>;

    /// True while the operator maintenance flag is set.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn maintenance_enabled(&self) -> Result<bool, StoreError>;

    /// Set or clear the operator maintenance flag.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the write fails.
    async fn set_maintenance_enabled(&self, enabled: MaintenanceMode) -> Result<(), StoreError>;
}

/// Live connection-pool counters, when the backend has a pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolStats {
    /// Idle connections available for reuse.
    pub idle: u32,
    /// Connections currently checked out.
    pub in_use: u32,
    /// Maximum number of connections the pool will open.
    pub max: u32,
}

/// Lightweight metadata-backend liveness probe used by `GET /_status`.
///
/// Implementations should issue a cheap query that exercises the connection
/// (for example `SELECT 1`) without taking a write lock or scanning data. The
/// default is a no-op so out-of-tree test doubles that implement the rest of
/// the contract are not forced to add a probe; both in-tree backends override
/// it. PostgreSQL runs the query asynchronously against its pool. SQLite runs
/// it on Tokio's blocking pool, retrying `try_lock` for up to 200ms so briefly
/// contended normal requests do not make the database look unhealthy; if the
/// lock is still held after that budget the probe reports "busy" rather than
/// waiting indefinitely or accumulating queued blocking tasks.
#[async_trait]
pub trait HealthRepository: Send + Sync {
    /// Probe the backend; `Ok(())` means the probe query succeeded.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] (or the backend's equivalent) when the
    /// probe query fails or the connection cannot be acquired in time.
    async fn health_check(&self) -> Result<(), StoreError> {
        Ok(())
    }

    /// Pool occupancy for operator gauges. Backends without a pool return
    /// `None`; the default keeps them from implementing anything.
    async fn pool_stats(&self) -> Option<PoolStats> {
        None
    }
}

/// Operator-managed secrets stored under namespaced KV keys.
#[async_trait]
pub trait SecretsRepository: Send + Sync {
    /// Read one secret, or `None` when it is unset.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn get_secret(&self, group: &str, name: &str) -> Result<Option<String>, StoreError>;

    /// Write one secret, replacing any previous value.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the write fails.
    async fn set_secret(&self, group: &str, name: &str, value: &str) -> Result<(), StoreError>;

    /// Insert a secret only when it does not exist and return the value that is
    /// stored afterwards. An existing SQL `NULL` is treated as absent. This is
    /// the HA-safe bootstrap primitive.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the transaction fails; nothing is
    /// written in that case.
    async fn set_secret_if_absent(
        &self,
        group: &str,
        name: &str,
        value: &str,
    ) -> Result<String, StoreError>;

    /// Remove one secret. Removing a missing secret is a no-op.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the delete fails.
    async fn remove_secret(&self, group: &str, name: &str) -> Result<(), StoreError>;

    /// Newest `updated_at` of the secrets whose name starts with `name_prefix`,
    /// or `None` when none exists. The reload timer uses it to notice a
    /// `set-secret` without reading every value. Backends without a query
    /// return `None` through the default.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn secret_stamp(&self, _name_prefix: &str) -> Result<Option<String>, StoreError> {
        Ok(None)
    }
}

/// A Chef `run_converge` report to persist for one node run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewNodeRun<'a> {
    /// Node the run belongs to, as the client reported it.
    pub node_name: &'a str,
    /// Client-generated run id; unique per node.
    pub run_id: &'a str,
    /// Run status as reported by the client, e.g. `success` or `failed`.
    pub status: &'a str,
    /// RFC 3339 start time, when the report carried one.
    pub start_time: Option<&'a str>,
    /// RFC 3339 end time, when the report carried one.
    pub end_time: Option<&'a str>,
    /// Number of resources in the run.
    pub resource_count: i64,
    /// Number of resources the run actually changed.
    pub updated_resource_count: i64,
    /// Number of resources that failed.
    pub error_count: i64,
    /// Serialized report body, stored as-is.
    pub report: &'a str,
}

/// Filter and result limit for listing stored node runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeRunFilter {
    /// Restrict to one node when set.
    pub node_name: Option<String>,
    /// Restrict to one status when set.
    pub status: Option<String>,
    /// Only runs that started at or after this RFC 3339 timestamp.
    pub since: Option<String>,
    /// Only runs with a non-zero error count.
    pub failures_only: bool,
    /// Maximum number of runs to return.
    pub limit: usize,
}

/// Persisted Chef `run_converge` node runs.
#[async_trait]
pub trait ReportRepository: Send + Sync {
    /// Persist one run, then prune the node's history to `keep_runs` rows.
    ///
    /// # Errors
    /// Returns [`StoreError::Conflict`] when the run id already exists and
    /// [`StoreError::Sqlite`] when the transaction fails.
    async fn store_node_run(
        &self,
        org_id: &str,
        run: NewNodeRun<'_>,
        keep_runs: usize,
    ) -> Result<crate::StoredNodeRun, StoreError>;

    /// List runs matching the filter, newest first.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_node_runs(
        &self,
        org_id: &str,
        filter: &NodeRunFilter,
    ) -> Result<Vec<crate::StoredNodeRun>, StoreError>;

    /// List run summaries without decoding the stored report body.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn list_node_run_summaries(
        &self,
        org_id: &str,
        filter: &NodeRunFilter,
    ) -> Result<Vec<crate::NodeRunSummary>, StoreError>;

    /// Look one run up by node name and run id.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn find_node_run(
        &self,
        org_id: &str,
        node_name: &str,
        run_id: &str,
    ) -> Result<Option<crate::StoredNodeRun>, StoreError>;

    /// The most recent run of one node, or `None` when it has none.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    async fn latest_node_run(
        &self,
        org_id: &str,
        node_name: &str,
    ) -> Result<Option<crate::StoredNodeRun>, StoreError>;
}

/// Installed per-organization object quotas.
pub trait QuotaRepository: Send + Sync {
    /// Replace the whole installed policy.
    fn set_quotas(&self, policy: QuotaPolicy);
    /// Install or clear the ceilings for one organization.
    fn set_org_quotas(&self, org_id: &str, quotas: Option<OrgQuotas>);
    /// The ceiling for one kind, or `None` when unlimited.
    fn quota_limit(&self, org_id: &str, kind: QuotaKind) -> Option<u64>;
    /// Registry for quota rejections.
    fn set_metrics(&self, metrics: Arc<Metrics>);
}

/// The complete metadata store contract.
///
/// The server holds `Arc<dyn MetadataStore>`. The legacy `MigrationRepository`
/// helpers are the only remaining domain outside this contract.
pub trait MetadataStore:
    IdentityRepository
    + AuthzRepository
    + ObjectRepository
    + SandboxRepository
    + CookbookRepository
    + ArtifactRepository
    + PolicyRepository
    + MembershipRepository
    + OAuthRepository
    + KvRepository
    + HealthRepository
    + SecretsRepository
    + ReportRepository
    + QuotaRepository
    + Send
    + Sync
{
}

impl<T> MetadataStore for T where
    T: IdentityRepository
        + AuthzRepository
        + ObjectRepository
        + SandboxRepository
        + CookbookRepository
        + ArtifactRepository
        + PolicyRepository
        + MembershipRepository
        + OAuthRepository
        + KvRepository
        + HealthRepository
        + SecretsRepository
        + ReportRepository
        + QuotaRepository
        + Send
        + Sync
{
}
