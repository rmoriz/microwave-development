//! Backend-neutral store matrix.
//!
//! Every suite in this file is generic over [`MetadataStore`] and runs twice:
//! once against an in-memory SQLite store, and once against PostgreSQL when
//! `MICROWAVE_TEST_POSTGRES_URL` is set. The PostgreSQL half deliberately fails
//! loudly when the variable is present but the database cannot be reached or
//! migrated; only an unset variable skips.
//!
//! Names and checksums are unique per run so the PostgreSQL suites can run in
//! parallel against a shared database and against the existing
//! `microwave-store-postgres` integration tests.

use microwave_config::OrgQuotas;
use microwave_metrics::Metrics;
use microwave_store::{
    ActorType, Admin, Confidential, Frozen, GroupMembers, MaintenanceMode, MetadataStore, NewNode,
    NewNodeRun, NodeRunFilter, Org, Permission, QuotaKind, QuotaPolicy, RecoveryAuthentication,
    RefreshToken, SqliteStore, StoreError, UserPatch, UserProfile, Validator,
};
use std::sync::{Arc, Once, OnceLock};
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Backend selection
// ---------------------------------------------------------------------------

#[expect(
    clippy::print_stderr,
    reason = "a skipped PostgreSQL half of the matrix must announce itself on stderr"
)]
fn test_postgres_url() -> Option<String> {
    let Some(value) = std::env::var_os("MICROWAVE_TEST_POSTGRES_URL") else {
        static WARN: Once = Once::new();
        WARN.call_once(|| {
            eprintln!(
                "SKIP: MICROWAVE_TEST_POSTGRES_URL is not set; run \
                 scripts/run-postgres-tests.sh to include the PostgreSQL half \
                 of the dual-backend matrix"
            );
        });
        return None;
    };
    let url = value
        .into_string()
        .expect("MICROWAVE_TEST_POSTGRES_URL must be valid UTF-8");
    assert!(
        !url.trim().is_empty(),
        "MICROWAVE_TEST_POSTGRES_URL is set but empty; unset it to skip PostgreSQL \
         or provide a connection URL"
    );
    Some(url)
}

/// A backend store plus the PostgreSQL handle needed for test cleanup.
struct TestStore {
    metadata: Arc<dyn MetadataStore>,
    postgres: Option<microwave_store_postgres::PostgresStore>,
}

impl TestStore {
    async fn cleanup_global_groups(&self, names: &[String]) {
        let Some(postgres) = &self.postgres else {
            return;
        };
        for name in names {
            let authz_id: Option<String> =
                sqlx::query_scalar("DELETE FROM global_groups WHERE name = $1 RETURNING authz_id")
                    .bind(name)
                    .fetch_optional(postgres.pool())
                    .await
                    .unwrap_or_else(|error| panic!("delete test global group {name}: {error}"));
            if let Some(authz_id) = authz_id {
                sqlx::query("DELETE FROM authz_entities WHERE authz_id = $1")
                    .bind(authz_id)
                    .execute(postgres.pool())
                    .await
                    .unwrap_or_else(|error| {
                        panic!("delete test global group authz entity {name}: {error}")
                    });
            }
        }
    }
}

#[expect(
    clippy::unused_async,
    reason = "the matrix macro awaits every backend constructor uniformly, so the SQLite half stays async"
)]
async fn sqlite_store() -> Option<TestStore> {
    Some(TestStore {
        metadata: Arc::new(SqliteStore::open_in_memory().expect("open in-memory SQLite store")),
        postgres: None,
    })
}

/// Apply the embedded schema exactly once per test binary.
///
/// Each `#[tokio::test]` owns its runtime, so a shared `sqlx` pool cannot be
/// reused across tests. A process-wide `OnceLock` still lets every test call
/// the normal connect-and-migrate path exactly once without running migration
/// DDL concurrently with another suite's DML, which can deadlock on
/// PostgreSQL. The result is cached instead of panicking inside `Once`, so
/// every test reports the original connection or migration error.
fn ensure_postgres_schema(url: &str) {
    static MIGRATED: OnceLock<Result<(), String>> = OnceLock::new();
    let result = MIGRATED.get_or_init(|| {
        let url = url.to_string();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| format!("build migration runtime: {error}"))?;
            runtime.block_on(async move {
                microwave_store_postgres::PostgresStore::connect(&url)
                    .await
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            })
        })
        .join()
        .unwrap_or_else(|_| Err("PostgreSQL migration thread panicked".to_string()))
    });
    if let Err(error) = result {
        panic!(
            "MICROWAVE_TEST_POSTGRES_URL is set but connecting or migrating the \
             test database failed: {error}"
        );
    }
}

async fn postgres_store() -> Option<TestStore> {
    let url = test_postgres_url()?;
    ensure_postgres_schema(&url);
    let store = microwave_store_postgres::PostgresStore::connect_existing(&url)
        .await
        .unwrap_or_else(|error| {
            panic!(
                "MICROWAVE_TEST_POSTGRES_URL is set but connecting to the migrated \
                 test database failed: {error}"
            )
        });
    Some(TestStore {
        metadata: Arc::new(store.clone()),
        postgres: Some(store),
    })
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

struct Fixture {
    org: Org,
    creator_authz_id: String,
}

const ORG_CONTAINERS: [&str; 12] = [
    "clients",
    "containers",
    "cookbooks",
    "cookbook_artifacts",
    "data",
    "environments",
    "groups",
    "nodes",
    "policies",
    "policy_groups",
    "roles",
    "sandboxes",
];

fn unique(prefix: &str) -> String {
    format!("{prefix}-{}", Uuid::new_v4().simple())
}

fn checksum() -> String {
    Uuid::new_v4().simple().to_string()
}

/// Run `count` futures as independent Tokio tasks released together by a
/// barrier. The matrix tests use a multi-thread runtime so this exercises real
/// database concurrency instead of polling two futures sequentially.
async fn run_concurrently<T, F, Fut>(count: usize, f: F) -> Vec<T>
where
    T: Send + 'static,
    F: Fn(usize) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = T> + Send + 'static,
{
    let barrier = Arc::new(tokio::sync::Barrier::new(count));
    let mut handles = Vec::with_capacity(count);
    for index in 0..count {
        let barrier = Arc::clone(&barrier);
        let future = f(index);
        handles.push(tokio::spawn(async move {
            barrier.wait().await;
            future.await
        }));
    }
    let mut results = Vec::with_capacity(count);
    for handle in handles {
        results.push(handle.await.expect("concurrent matrix task panicked"));
    }
    results
}

fn is_32_hex(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Standard organization bootstrap: org, creator actor, containers and the
/// `users`/`admins` groups used by membership flows.
async fn fixture<S: MetadataStore + ?Sized>(store: &S) -> Fixture {
    let org = store
        .create_org(&unique("matrix-org"), "Matrix Organization")
        .await
        .expect("create matrix org");
    let creator_authz_id = store
        .create_actor()
        .await
        .expect("create matrix creator actor");
    for container in ORG_CONTAINERS {
        store
            .create_container_for_org_with_acl(&org.id, container, &creator_authz_id)
            .await
            .expect("create matrix org container");
    }
    for group in ["users", "admins"] {
        store
            .create_group_for_org_with_acl(&org.id, group, &creator_authz_id)
            .await
            .expect("create matrix org group");
    }
    Fixture {
        org,
        creator_authz_id,
    }
}

async fn cleanup_org<S: MetadataStore + ?Sized>(store: &S, org_id: &str) {
    store.delete_org(org_id).await.expect("delete matrix org");
}

async fn create_user<S: MetadataStore + ?Sized>(store: &S, prefix: &str) -> microwave_store::User {
    let username = unique(prefix);
    store
        .create_user(
            &username,
            &format!("{username}@example.test"),
            "bcrypt",
            "$2b$12$matrix",
            "salt",
            Admin::No,
        )
        .await
        .expect("create matrix user")
}

// ---------------------------------------------------------------------------
// Suites
// ---------------------------------------------------------------------------

#[expect(
    clippy::too_many_lines,
    reason = "each suite is one linear dual-backend scenario sharing a single org fixture and its cleanup; \
              splitting the flow across helpers would hide the order the store calls are asserted in"
)]
mod suite {
    use super::*;

    pub(crate) async fn org_deletion(store: &Arc<dyn MetadataStore>) -> Vec<String> {
        let name = unique("delete-org");
        let org = store
            .create_org(&name, "Delete Organization")
            .await
            .expect("create org for deletion");
        let read_access_name = format!("{name}_read_access_group");
        let read_access = store
            .ensure_global_group(&read_access_name)
            .await
            .expect("create org read access group");
        store
            .ensure_global_group("server-admins")
            .await
            .expect("ensure server admins");
        let child = store
            .create_group_for_org(&org.id, "admins")
            .await
            .expect("create org group");
        store
            .create_group_for_org(&org.id, "users")
            .await
            .expect("create users group");
        let member = create_user(store.as_ref(), "deleted-org-member").await;
        store
            .add_user_to_org(&org.id, &member.id)
            .await
            .expect("add member to deleted org");
        assert!(
            store
                .find_group(&org.id, &member.id)
                .await
                .expect("find member USAG")
                .is_some(),
            "assertion failed: {}",
            stringify!(store.find_group(&org.id, &member.id).await.is_some())
        );
        store
            .add_group_child(&read_access.authz_id, &child.authz_id)
            .await
            .expect("join read access group to org group");

        assert!(
            store
                .find_global_group(&read_access_name)
                .await
                .expect("find read access group")
                .is_some(),
            "assertion failed: {}",
            stringify!(store.find_global_group(&read_access_name).await.is_some())
        );
        assert_ne!(
            store
                .get_acl_entries(&read_access.authz_id)
                .await
                .expect("read access group ACL rows"),
            Vec::new(),
            "inequality assertion failed: {} vs {}",
            stringify!(store.get_acl_entries(&read_access.authz_id).await),
            stringify!(Vec::new())
        );

        store.delete_org(&org.id).await.expect("delete org");

        assert!(
            store
                .find_org(&name)
                .await
                .expect("find deleted org")
                .is_none(),
            "assertion failed: {}",
            stringify!(store.find_org(&name).await.is_none())
        );
        assert!(
            store
                .find_group(&org.id, &member.id)
                .await
                .expect("find deleted member USAG")
                .is_none(),
            "assertion failed: {}",
            stringify!(store.find_group(&org.id, &member.id).await.is_none())
        );
        assert!(
            store
                .find_global_group(&read_access_name)
                .await
                .expect("find deleted read access group")
                .is_none(),
            "assertion failed: {}",
            stringify!(store.find_global_group(&read_access_name).await.is_none())
        );
        match store.get_acl_entries(&read_access.authz_id).await {
            Ok(entries) => assert!(
                entries.is_empty(),
                "read access ACL rows survived org deletion: {entries:?}"
            ),
            Err(StoreError::NotFound(_)) => {}
            Err(error) => panic!("read access ACL rows after delete: {error}"),
        }
        assert!(
            store
                .find_global_group("server-admins")
                .await
                .expect("find server admins after org deletion")
                .is_some(),
            "server-admins must survive org deletion"
        );
        Vec::new()
    }

    pub(crate) async fn identity(store: &Arc<dyn MetadataStore>) -> Vec<String> {
        let fixture = fixture(store.as_ref()).await;
        let org = &fixture.org;

        assert_eq!(
            store.find_org(&org.name).await.expect("find_org").as_ref(),
            Some(org),
            "equality assertion failed: {} vs {}",
            stringify!(store.find_org(&org.name).await.as_ref()),
            stringify!(Some(org))
        );
        assert_eq!(
            store
                .find_org_by_id(&org.id)
                .await
                .expect("find_org_by_id")
                .as_ref(),
            Some(org),
            "equality assertion failed: {} vs {}",
            stringify!(store.find_org_by_id(&org.id).await.as_ref()),
            stringify!(Some(org))
        );
        assert!(
            store.list_orgs().await.expect("list_orgs").contains(org),
            "assertion failed: {}",
            stringify!(store.list_orgs().await.contains(org))
        );

        let updated_org = store
            .update_org(&org.name, "Matrix Organization Updated")
            .await
            .expect("update org");
        assert_eq!(
            updated_org.id,
            org.id,
            "equality assertion failed: {} vs {}",
            stringify!(updated_org.id),
            stringify!(org.id)
        );
        assert_eq!(
            updated_org.full_name,
            "Matrix Organization Updated",
            "equality assertion failed: {} vs {}",
            stringify!(updated_org.full_name),
            stringify!("Matrix Organization Updated")
        );
        assert!(
            store
                .list_orgs()
                .await
                .expect("list_orgs")
                .contains(&updated_org),
            "assertion failed: {}",
            stringify!(store.list_orgs().await.contains(&updated_org))
        );

        let profile = UserProfile {
            display_name: Some("Matrix User".into()),
            first_name: Some("Matrix".into()),
            middle_name: Some(String::new()),
            last_name: Some("User".into()),
            external_authentication_uid: Some(format!("uid-{}", unique("ext"))),
        };
        let username = unique("user");
        let email = format!("{username}@example.test");
        let user = store
            .create_user_with_profile(
                &username,
                Some(&email),
                "bcrypt",
                "$2b$12$matrix",
                "salt",
                Admin::No,
                &profile,
            )
            .await
            .expect("create user with profile");
        assert!(
            is_32_hex(&user.id),
            "assertion failed: {}",
            stringify!(is_32_hex(&user.id))
        );
        assert!(
            is_32_hex(&user.authz_id),
            "assertion failed: {}",
            stringify!(is_32_hex(&user.authz_id))
        );
        assert_eq!(
            user.email.as_deref(),
            Some(email.as_str()),
            "equality assertion failed: {} vs {}",
            stringify!(user.email.as_deref()),
            stringify!(Some(email.as_str()))
        );
        assert_eq!(
            user.display_name.as_deref(),
            Some("Matrix User"),
            "equality assertion failed: {} vs {}",
            stringify!(user.display_name.as_deref()),
            stringify!(Some("Matrix User"))
        );
        assert_eq!(
            user.first_name.as_deref(),
            Some("Matrix"),
            "equality assertion failed: {} vs {}",
            stringify!(user.first_name.as_deref()),
            stringify!(Some("Matrix"))
        );
        assert_eq!(
            user.middle_name.as_deref(),
            Some(""),
            "equality assertion failed: {} vs {}",
            stringify!(user.middle_name.as_deref()),
            stringify!(Some(""))
        );
        assert_eq!(
            user.last_name.as_deref(),
            Some("User"),
            "equality assertion failed: {} vs {}",
            stringify!(user.last_name.as_deref()),
            stringify!(Some("User"))
        );
        assert!(!user.admin, "assertion failed: {}", stringify!(!user.admin));

        assert_eq!(
            store
                .find_user(&username)
                .await
                .expect("find_user")
                .as_ref(),
            Some(&user),
            "equality assertion failed: {} vs {}",
            stringify!(store.find_user(&username).await.as_ref()),
            stringify!(Some(&user))
        );
        assert_eq!(
            store
                .find_user_by_id(&user.id)
                .await
                .expect("find_user_by_id")
                .as_ref(),
            Some(&user),
            "equality assertion failed: {} vs {}",
            stringify!(store.find_user_by_id(&user.id).await.as_ref()),
            stringify!(Some(&user))
        );
        assert!(
            store
                .list_users()
                .await
                .expect("list_users")
                .contains(&user),
            "assertion failed: {}",
            stringify!(store.list_users().await.contains(&user))
        );
        assert!(
            store
                .list_users_filtered(Some(&email.to_uppercase()), None)
                .await
                .expect("list_users_filtered")
                .contains(&user),
            "assertion failed: {}",
            stringify!(store
                .list_users_filtered(Some(&email.to_uppercase()), None)
                .await
                .contains(&user))
        );
        assert!(
            store
                .list_users_filtered(None, profile.external_authentication_uid.as_deref(),)
                .await
                .expect("list_users_filtered")
                .contains(&user),
            "assertion failed: {}",
            stringify!(store
                .list_users_filtered(None, profile.external_authentication_uid.as_deref(),)
                .await
                .contains(&user))
        );

        // Emails are unique case-insensitively.
        let duplicate = store
            .create_user(
                &unique("duplicate"),
                &email.to_uppercase(),
                "bcrypt",
                "$2b$12$other",
                "salt",
                Admin::No,
            )
            .await;
        assert!(
            matches!(duplicate, Err(StoreError::Conflict(_))),
            "assertion failed: {}",
            stringify!(matches!(duplicate, Err(StoreError::Conflict(_))))
        );

        let peer = create_user(store.as_ref(), "peer").await;
        assert!(
            !store
                .users_share_org(&user.id, &peer.id)
                .await
                .expect("users do not share an org yet"),
            "assertion failed: {}",
            stringify!(!store.users_share_org(&user.id, &peer.id).await)
        );
        store
            .add_user_to_org(&org.id, &user.id)
            .await
            .expect("add user to matrix org");
        store
            .add_user_to_org(&org.id, &peer.id)
            .await
            .expect("add peer to matrix org");
        assert!(
            store
                .users_share_org(&user.id, &peer.id)
                .await
                .expect("users share an org"),
            "assertion failed: {}",
            stringify!(store.users_share_org(&user.id, &peer.id).await)
        );

        // Full update path used by the API's PUT handler.
        let peer_email = format!("{}@example.test", unique("peer-updated"));
        let peer = store
            .update_user(
                &peer.username,
                Some(&peer_email),
                Some(("$2b$12$updated", "updated-salt", "bcrypt")),
                Some(true),
            )
            .await
            .expect("update peer");
        assert_eq!(
            peer.email.as_deref(),
            Some(peer_email.as_str()),
            "equality assertion failed: {} vs {}",
            stringify!(peer.email.as_deref()),
            stringify!(Some(peer_email.as_str()))
        );
        assert_eq!(
            peer.password_hash,
            "$2b$12$updated",
            "equality assertion failed: {} vs {}",
            stringify!(peer.password_hash),
            stringify!("$2b$12$updated")
        );
        assert_eq!(
            peer.password_salt,
            "updated-salt",
            "equality assertion failed: {} vs {}",
            stringify!(peer.password_salt),
            stringify!("updated-salt")
        );
        assert!(peer.admin, "assertion failed: {}", stringify!(peer.admin));

        // Patch path: rename, profile fields, external UID and admin flag.
        let renamed_name = unique("user-renamed");
        let patched = store
            .update_user_patch(
                &username,
                &UserPatch {
                    new_username: Some(renamed_name.clone()),
                    email: Some(format!("{renamed_name}@example.test")),
                    admin: Some(true),
                    display_name: Some(Some("Renamed User".into())),
                    first_name: Some(None),
                    external_authentication_uid: Some(Some("matrix-uid".into())),
                    ..Default::default()
                },
            )
            .await
            .expect("patch user");
        assert_eq!(
            patched.username,
            renamed_name,
            "equality assertion failed: {} vs {}",
            stringify!(patched.username),
            stringify!(renamed_name)
        );
        assert_eq!(
            patched.display_name.as_deref(),
            Some("Renamed User"),
            "equality assertion failed: {} vs {}",
            stringify!(patched.display_name.as_deref()),
            stringify!(Some("Renamed User"))
        );
        assert_eq!(
            patched.first_name,
            None,
            "equality assertion failed: {} vs {}",
            stringify!(patched.first_name),
            stringify!(None)
        );
        assert_eq!(
            patched.last_name.as_deref(),
            Some("User"),
            "equality assertion failed: {} vs {}",
            stringify!(patched.last_name.as_deref()),
            stringify!(Some("User"))
        );
        assert_eq!(
            patched.external_authentication_uid.as_deref(),
            Some("matrix-uid"),
            "equality assertion failed: {} vs {}",
            stringify!(patched.external_authentication_uid.as_deref()),
            stringify!(Some("matrix-uid"))
        );
        assert!(
            patched.admin,
            "assertion failed: {}",
            stringify!(patched.admin)
        );
        assert!(
            store
                .find_user(&username)
                .await
                .expect("find_user")
                .is_none(),
            "assertion failed: {}",
            stringify!(store.find_user(&username).await.is_none())
        );
        assert_eq!(
            store
                .find_user(&renamed_name)
                .await
                .expect("find_user")
                .as_ref(),
            Some(&patched),
            "equality assertion failed: {} vs {}",
            stringify!(store.find_user(&renamed_name).await.as_ref()),
            stringify!(Some(&patched))
        );

        store
            .set_recovery_authentication_enabled(&renamed_name, RecoveryAuthentication::Enabled)
            .await
            .expect("enable recovery authentication");
        let recovered = store
            .find_user(&renamed_name)
            .await
            .expect("find renamed user")
            .expect("renamed user exists");
        assert!(
            recovered.recovery_authentication_enabled,
            "assertion failed: {}",
            stringify!(recovered.recovery_authentication_enabled)
        );

        // Every user ACL includes server-admins for create/read/update/delete
        // (but not grant), matching the SQLite account-service default.
        let user_acl = store
            .get_acl_entries(&patched.authz_id)
            .await
            .expect("user ACL");
        for permission in [
            Permission::Create,
            Permission::Read,
            Permission::Update,
            Permission::Delete,
        ] {
            let entry = user_acl
                .iter()
                .find(|entry| entry.permission == permission)
                .expect("user permission entry");
            assert!(
                entry.groups.contains(&"::server-admins".to_string()),
                "server-admins missing from {permission:?}: {entry:?}"
            );
            assert!(
                entry.users.contains(&patched.username),
                "assertion failed: {}",
                stringify!(entry.users.contains(&patched.username))
            );
        }
        let grant = user_acl
            .iter()
            .find(|entry| entry.permission == Permission::Grant)
            .expect("user grant entry");
        assert!(
            !grant.groups.contains(&"::server-admins".to_string()),
            "assertion failed: {}",
            stringify!(!grant.groups.contains(&"::server-admins".to_string()))
        );
        assert!(
            grant.users.contains(&patched.username),
            "assertion failed: {}",
            stringify!(grant.users.contains(&patched.username))
        );

        // Keys are shared by all actor types.
        let user_key = store
            .create_actor_key(
                &patched.id,
                ActorType::User,
                "deploy",
                "-----BEGIN PUBLIC KEY-----\ndeploy\n-----END PUBLIC KEY-----",
                "2000-01-01T00:00:00Z",
            )
            .await
            .expect("create deploy key");
        assert!(
            user_key.expired,
            "assertion failed: {}",
            stringify!(user_key.expired)
        );
        assert_eq!(
            store
                .find_actor_key(&patched.id, ActorType::User, "deploy")
                .await
                .expect("find_actor_key")
                .as_ref(),
            Some(&user_key),
            "equality assertion failed: {} vs {}",
            stringify!(store
                .find_actor_key(&patched.id, ActorType::User, "deploy")
                .await
                .as_ref()),
            stringify!(Some(&user_key))
        );
        let renamed_key = store
            .update_actor_key(
                &patched.id,
                ActorType::User,
                "deploy",
                Some("deploy-2"),
                Some("-----BEGIN PUBLIC KEY-----\nrotated\n-----END PUBLIC KEY-----"),
                Some("infinity"),
            )
            .await
            .expect("rename and rotate key");
        assert_eq!(
            renamed_key.key_name,
            "deploy-2",
            "equality assertion failed: {} vs {}",
            stringify!(renamed_key.key_name),
            stringify!("deploy-2")
        );
        assert!(
            !renamed_key.expired,
            "assertion failed: {}",
            stringify!(!renamed_key.expired)
        );
        assert!(
            renamed_key.public_key.contains("rotated"),
            "assertion failed: {}",
            stringify!(renamed_key.public_key.contains("rotated"))
        );
        assert_eq!(
            store
                .list_actor_keys(&patched.id, ActorType::User)
                .await
                .expect("list_actor_keys"),
            vec![renamed_key.clone()],
            "equality assertion failed: {} vs {}",
            stringify!(store.list_actor_keys(&patched.id, ActorType::User).await),
            stringify!(vec![renamed_key.clone()])
        );
        assert_eq!(
            store
                .find_actor_keys(&patched.id, ActorType::User)
                .await
                .expect("find_actor_keys"),
            vec![renamed_key.clone()],
            "equality assertion failed: {} vs {}",
            stringify!(store.find_actor_keys(&patched.id, ActorType::User).await),
            stringify!(vec![renamed_key.clone()])
        );

        let default_key = store
            .update_or_create_default_key(
                &patched.id,
                ActorType::User,
                "-----BEGIN PUBLIC KEY-----\ndefault\n-----END PUBLIC KEY-----",
            )
            .await
            .expect("create default user key");
        assert_eq!(
            default_key.key_name,
            "default",
            "equality assertion failed: {} vs {}",
            stringify!(default_key.key_name),
            stringify!("default")
        );
        let rotated_default = store
            .update_or_create_default_key(
                &patched.id,
                ActorType::User,
                "-----BEGIN PUBLIC KEY-----\ndefault-rotated\n-----END PUBLIC KEY-----",
            )
            .await
            .expect("rotate default user key");
        assert!(
            rotated_default.public_key.contains("default-rotated"),
            "assertion failed: {}",
            stringify!(rotated_default.public_key.contains("default-rotated"))
        );

        // Clients have their own key namespace and ACL-bearing authz id.
        let client_name = unique("client");
        let client = store
            .create_client(&org.id, &client_name, Validator::Yes, Admin::No)
            .await
            .expect("create client");
        assert!(
            is_32_hex(&client.authz_id),
            "assertion failed: {}",
            stringify!(is_32_hex(&client.authz_id))
        );
        assert!(
            client.validator,
            "assertion failed: {}",
            stringify!(client.validator)
        );
        assert!(
            !client.admin,
            "assertion failed: {}",
            stringify!(!client.admin)
        );
        assert_eq!(
            store
                .find_client(&org.id, &client_name)
                .await
                .expect("find_client")
                .as_ref(),
            Some(&client),
            "equality assertion failed: {} vs {}",
            stringify!(store.find_client(&org.id, &client_name).await.as_ref()),
            stringify!(Some(&client))
        );
        assert!(
            store
                .list_clients(&org.id)
                .await
                .expect("list_clients")
                .contains(&client),
            "assertion failed: {}",
            stringify!(store.list_clients(&org.id).await.contains(&client))
        );

        let acl_client_name = unique("acl-client");
        let acl_client = store
            .create_client_with_acl(
                &org.id,
                &acl_client_name,
                Validator::No,
                Admin::No,
                Some(&patched.authz_id),
            )
            .await
            .expect("create client with ACL");
        assert!(
            !acl_client.validator,
            "assertion failed: {}",
            stringify!(!acl_client.validator)
        );
        let acl = store
            .get_acl_entries(&acl_client.authz_id)
            .await
            .expect("read client ACL");
        let read = acl
            .iter()
            .find(|entry| entry.permission == Permission::Read)
            .expect("client read entry");
        assert_eq!(
            read.users,
            vec![patched.username.clone()],
            "equality assertion failed: {} vs {}",
            stringify!(read.users),
            stringify!(vec![patched.username.clone()])
        );
        // Non-validator clients also grant themselves every permission.
        assert_eq!(
            read.clients,
            vec![acl_client_name.clone()],
            "equality assertion failed: {} vs {}",
            stringify!(read.clients),
            stringify!(vec![acl_client_name.clone()])
        );

        let renamed_client_name = unique("client-renamed");
        let renamed_client = store
            .update_client(
                &org.id,
                &client_name,
                &renamed_client_name,
                Some(false),
                None,
            )
            .await
            .expect("rename client");
        assert_eq!(
            renamed_client.name,
            renamed_client_name,
            "equality assertion failed: {} vs {}",
            stringify!(renamed_client.name),
            stringify!(renamed_client_name)
        );
        assert!(
            !renamed_client.validator,
            "assertion failed: {}",
            stringify!(!renamed_client.validator)
        );
        assert!(
            store
                .find_client(&org.id, &client_name)
                .await
                .expect("find_client")
                .is_none(),
            "assertion failed: {}",
            stringify!(store.find_client(&org.id, &client_name).await.is_none())
        );

        let client_key = store
            .update_or_create_default_key(
                &renamed_client.id,
                ActorType::Client,
                "-----BEGIN PUBLIC KEY-----\nclient\n-----END PUBLIC KEY-----",
            )
            .await
            .expect("create client key");
        assert_eq!(
            client_key.actor_id,
            renamed_client.id,
            "equality assertion failed: {} vs {}",
            stringify!(client_key.actor_id),
            stringify!(renamed_client.id)
        );
        assert_eq!(
            client_key.key_name,
            "default",
            "equality assertion failed: {} vs {}",
            stringify!(client_key.key_name),
            stringify!("default")
        );
        assert_eq!(
            store
                .list_actor_keys(&renamed_client.id, ActorType::Client)
                .await
                .expect("list_actor_keys")
                .len(),
            1,
            "equality assertion failed: {} vs {}",
            stringify!(store
                .list_actor_keys(&renamed_client.id, ActorType::Client)
                .await
                .len()),
            stringify!(1)
        );

        // Principals resolve users and org-scoped clients by name.
        let principals = store
            .find_principals(Some(&org.id), &renamed_name)
            .await
            .expect("find user principal");
        assert_eq!(
            principals.len(),
            1,
            "equality assertion failed: {} vs {}",
            stringify!(principals.len()),
            stringify!(1)
        );
        assert_eq!(
            principals[0].actor_type,
            ActorType::User,
            "equality assertion failed: {} vs {}",
            stringify!(principals[0].actor_type),
            stringify!(ActorType::User)
        );
        assert_eq!(
            principals[0].actor_id,
            patched.id,
            "equality assertion failed: {} vs {}",
            stringify!(principals[0].actor_id),
            stringify!(patched.id)
        );
        assert_eq!(
            principals[0].org_id.as_deref(),
            Some(org.id.as_str()),
            "equality assertion failed: {} vs {}",
            stringify!(principals[0].org_id.as_deref()),
            stringify!(Some(org.id.as_str()))
        );
        let principal_keys = store
            .find_principal_keys(&principals[0])
            .await
            .expect("find principal keys");
        assert!(
            principal_keys.contains(&renamed_key),
            "assertion failed: {}",
            stringify!(principal_keys.contains(&renamed_key))
        );
        assert!(
            principal_keys.iter().any(|key| key.key_name == "default"),
            "assertion failed: {}",
            stringify!(principal_keys.iter().any(|key| key.key_name == "default"))
        );

        let client_principals = store
            .find_principals(Some(&org.id), &renamed_client_name)
            .await
            .expect("find client principal");
        assert_eq!(
            client_principals.len(),
            1,
            "equality assertion failed: {} vs {}",
            stringify!(client_principals.len()),
            stringify!(1)
        );
        assert_eq!(
            client_principals[0].actor_type,
            ActorType::Client,
            "equality assertion failed: {} vs {}",
            stringify!(client_principals[0].actor_type),
            stringify!(ActorType::Client)
        );
        assert_eq!(
            client_principals[0].authz_id,
            renamed_client.authz_id,
            "equality assertion failed: {} vs {}",
            stringify!(client_principals[0].authz_id),
            stringify!(renamed_client.authz_id)
        );

        store
            .delete_actor_key(&patched.id, ActorType::User, "deploy-2")
            .await
            .expect("delete deploy key");
        assert!(
            store
                .find_actor_key(&patched.id, ActorType::User, "deploy-2")
                .await
                .expect("find_actor_key")
                .is_none(),
            "assertion failed: {}",
            stringify!(store
                .find_actor_key(&patched.id, ActorType::User, "deploy-2")
                .await
                .is_none())
        );

        store
            .delete_client(&org.id, &renamed_client_name)
            .await
            .expect("delete renamed client");
        store
            .delete_client(&org.id, &acl_client_name)
            .await
            .expect("delete ACL client");
        assert!(
            store
                .find_client(&org.id, &renamed_client_name)
                .await
                .expect("find_client")
                .is_none(),
            "assertion failed: {}",
            stringify!(store
                .find_client(&org.id, &renamed_client_name)
                .await
                .is_none())
        );
        store.delete_user(&renamed_name).await.expect("delete user");
        store
            .delete_user(&peer.username)
            .await
            .expect("delete peer");
        cleanup_org(store.as_ref(), &org.id).await;
        Vec::new()
    }

    pub(crate) async fn users_inherit_container_acl(store: &Arc<dyn MetadataStore>) -> Vec<String> {
        let name = unique("inherited-user");
        let user = store
            .create_user(
                &name,
                &format!("{name}@example.com"),
                "bcrypt",
                "h",
                "s",
                Admin::No,
            )
            .await
            .expect("create user");
        let entries = store
            .get_acl_entries(&user.authz_id)
            .await
            .expect("user acl");
        for permission in [
            Permission::Create,
            Permission::Read,
            Permission::Update,
            Permission::Delete,
        ] {
            let entry = entries
                .iter()
                .find(|entry| entry.permission == permission)
                .unwrap_or_else(|| panic!("missing {permission:?} ACE"));
            assert!(
                entry.groups.contains(&"::server-admins".to_string()),
                "server-admins missing from {permission:?}: {entry:?}"
            );
            assert!(
                entry.users.contains(&name),
                "user missing from its own {permission:?} ACE: {entry:?}"
            );
        }
        Vec::new()
    }

    pub(crate) async fn global_containers(store: &Arc<dyn MetadataStore>) -> Vec<String> {
        let users = store
            .ensure_global_container("users")
            .await
            .expect("ensure users");
        let again = store
            .ensure_global_container("users")
            .await
            .expect("ensure users again");
        assert_eq!(users.authz_id, again.authz_id, "ensure must be idempotent");

        let entries = store
            .get_acl_entries(&users.authz_id)
            .await
            .expect("users container acl");
        for permission in [
            Permission::Create,
            Permission::Read,
            Permission::Update,
            Permission::Delete,
        ] {
            let entry = entries
                .iter()
                .find(|entry| entry.permission == permission)
                .unwrap_or_else(|| panic!("missing {permission:?} ACE"));
            assert!(
                entry.groups.contains(&"::server-admins".to_string()),
                "server-admins missing from {permission:?}: {entry:?}"
            );
        }
        let grant = entries
            .iter()
            .find(|entry| entry.permission == Permission::Grant)
            .expect("grant ACE row");
        assert!(grant.groups.is_empty(), "server-admins must not hold grant");

        let organizations = store
            .ensure_global_container("organizations")
            .await
            .expect("ensure organizations");
        let organization_entries = store
            .get_acl_entries(&organizations.authz_id)
            .await
            .expect("organizations container acl");
        // Upstream grants `server-admins` on `users` only. Other suites share
        // this database and may have granted an organization admin group here
        // to exercise the ACL backfill, so only the group matters.
        assert!(
            organization_entries
                .iter()
                .all(|entry| !entry.groups.contains(&"::server-admins".to_string())),
            "the organizations container must not grant server-admins: {organization_entries:?}"
        );

        let names: Vec<String> = store
            .list_global_containers()
            .await
            .expect("list global containers")
            .into_iter()
            .map(|container| container.name)
            .collect();
        assert!(
            names.contains(&"users".to_string()),
            "assertion failed: {}",
            stringify!(names.contains(&"users".to_string()))
        );
        assert!(
            names.contains(&"organizations".to_string()),
            "assertion failed: {}",
            stringify!(names.contains(&"organizations".to_string()))
        );

        Vec::new()
    }

    pub(crate) async fn authz(store: &Arc<dyn MetadataStore>) -> Vec<String> {
        let fixture = fixture(store.as_ref()).await;
        let org = &fixture.org;

        // Entity id primitives.
        let actor = store.create_actor().await.expect("create actor");
        let object = store.create_object().await.expect("create object");
        let raw_group = store.create_group("raw").await.expect("create raw group");
        let raw_container = store
            .create_container()
            .await
            .expect("create raw container");
        for id in [&actor, &object, &raw_group, &raw_container] {
            assert!(
                is_32_hex(id),
                "assertion failed: {}",
                stringify!(is_32_hex(id))
            );
        }

        // Group CRUD, including create-with-ACL, rename and delete.
        let group_name = unique("group");
        let group = store
            .create_group_for_org_with_acl(&org.id, &group_name, &fixture.creator_authz_id)
            .await
            .expect("create group with ACL");
        assert_eq!(
            store
                .find_group(&org.id, &group_name)
                .await
                .expect("find_group")
                .as_ref(),
            Some(&group),
            "equality assertion failed: {} vs {}",
            stringify!(store.find_group(&org.id, &group_name).await.as_ref()),
            stringify!(Some(&group))
        );
        assert!(
            store
                .list_groups(&org.id)
                .await
                .expect("list_groups")
                .contains(&group),
            "assertion failed: {}",
            stringify!(store.list_groups(&org.id).await.contains(&group))
        );
        let renamed_group_name = unique("group-renamed");
        let renamed_group = store
            .rename_group(&org.id, &group_name, &renamed_group_name)
            .await
            .expect("rename group");
        assert_eq!(
            renamed_group.name,
            renamed_group_name,
            "equality assertion failed: {} vs {}",
            stringify!(renamed_group.name),
            stringify!(renamed_group_name)
        );
        assert!(
            store
                .find_group(&org.id, &group_name)
                .await
                .expect("find_group")
                .is_none(),
            "assertion failed: {}",
            stringify!(store.find_group(&org.id, &group_name).await.is_none())
        );

        // Container CRUD.
        let container_name = unique("container");
        let container = store
            .create_container_for_org_with_acl(&org.id, &container_name, &fixture.creator_authz_id)
            .await
            .expect("create container with ACL");
        assert_eq!(
            store
                .find_container(&org.id, &container_name)
                .await
                .expect("find_container")
                .as_ref(),
            Some(&container),
            "equality assertion failed: {} vs {}",
            stringify!(store
                .find_container(&org.id, &container_name)
                .await
                .as_ref()),
            stringify!(Some(&container))
        );
        assert!(
            store
                .list_containers(&org.id)
                .await
                .expect("list_containers")
                .contains(&container),
            "assertion failed: {}",
            stringify!(store.list_containers(&org.id).await.contains(&container))
        );

        // ACL target with no inherited permission of its own.
        let target_name = unique("acl-target");
        let target = store
            .create_container_for_org(&org.id, &target_name)
            .await
            .expect("create ACL target");
        let user = create_user(store.as_ref(), "acl-user").await;
        let client_name = unique("acl-client");
        let client = store
            .create_client(&org.id, &client_name, Validator::No, Admin::No)
            .await
            .expect("create ACL client");
        assert!(
            is_32_hex(&client.authz_id),
            "assertion failed: {}",
            stringify!(is_32_hex(&client.authz_id))
        );
        let child_name = unique("child-group");
        let child = store
            .create_group_for_org(&org.id, &child_name)
            .await
            .expect("create child group");
        store
            .add_group_member(&renamed_group.authz_id, &actor)
            .await
            .expect("add actor to group");
        store
            .add_group_child(&renamed_group.authz_id, &child.authz_id)
            .await
            .expect("nest child group");

        store
            .set_acl(
                &target.authz_id,
                Permission::Read,
                Some(&actor),
                Some(&child.authz_id),
            )
            .await
            .expect("grant read to actor and child group");
        assert!(
            store
                .check_permission(&actor, &target.authz_id, Permission::Read)
                .await
                .expect("recursive read check"),
            "assertion failed: {}",
            stringify!(
                store
                    .check_permission(&actor, &target.authz_id, Permission::Read)
                    .await
            )
        );
        assert!(
            !store
                .check_permission(&actor, &target.authz_id, Permission::Update)
                .await
                .expect("denied update check"),
            "assertion failed: {}",
            stringify!(
                !store
                    .check_permission(&actor, &target.authz_id, Permission::Update)
                    .await
            )
        );
        assert!(
            matches!(
                store
                    .ensure_acyclic(&child.authz_id, &renamed_group.authz_id)
                    .await,
                Err(StoreError::Invalid(_))
            ),
            "assertion failed: {}",
            stringify!(matches!(
                store
                    .ensure_acyclic(&child.authz_id, &renamed_group.authz_id)
                    .await,
                Err(StoreError::Invalid(_))
            ))
        );

        let entries = store
            .get_acl_entries(&target.authz_id)
            .await
            .expect("read ACL entries");
        assert_eq!(
            entries.len(),
            Permission::ALL.len(),
            "equality assertion failed: {} vs {}",
            stringify!(entries.len()),
            stringify!(Permission::ALL.len())
        );
        let read = entries
            .iter()
            .find(|entry| entry.permission == Permission::Read)
            .expect("read entry");
        assert_eq!(
            read.groups,
            vec![child_name.clone()],
            "equality assertion failed: {} vs {}",
            stringify!(read.groups),
            stringify!(vec![child_name.clone()])
        );
        let acl = store.get_acl(&target.authz_id).await.expect("read ACL");
        assert_eq!(
            acl.len(),
            Permission::ALL.len(),
            "equality assertion failed: {} vs {}",
            stringify!(acl.len()),
            stringify!(Permission::ALL.len())
        );

        // Replace a single permission from names.
        store
            .set_acl_for_permission(
                &target.authz_id,
                Permission::Update,
                std::slice::from_ref(&user.username),
                std::slice::from_ref(&renamed_group_name),
            )
            .await
            .expect("set update ACL from names");
        assert!(
            store
                .check_permission(&user.authz_id, &target.authz_id, Permission::Update)
                .await
                .expect("direct user update"),
            "assertion failed: {}",
            stringify!(
                store
                    .check_permission(&user.authz_id, &target.authz_id, Permission::Update)
                    .await
            )
        );
        assert!(
            store
                .check_permission(&actor, &target.authz_id, Permission::Update)
                .await
                .expect("group update"),
            "assertion failed: {}",
            stringify!(
                store
                    .check_permission(&actor, &target.authz_id, Permission::Update)
                    .await
            )
        );
        assert!(
            matches!(
                store
                    .set_acl_for_permission(
                        &target.authz_id,
                        Permission::Update,
                        &[unique("missing-user")],
                        &[],
                    )
                    .await,
                Err(StoreError::Invalid(_))
            ),
            "assertion failed: {}",
            stringify!(matches!(
                store
                    .set_acl_for_permission(
                        &target.authz_id,
                        Permission::Update,
                        &[unique("missing-user")],
                        &[],
                    )
                    .await,
                Err(StoreError::Invalid(_))
            ))
        );

        // Split user/client/group replacement.
        store
            .set_acl_for_permission_split(
                &target.authz_id,
                Permission::Delete,
                std::slice::from_ref(&user.username),
                std::slice::from_ref(&client_name),
                std::slice::from_ref(&child_name),
            )
            .await
            .expect("set split delete ACL");
        let entries = store
            .get_acl_entries(&target.authz_id)
            .await
            .expect("read split ACL");
        let delete = entries
            .iter()
            .find(|entry| entry.permission == Permission::Delete)
            .expect("delete entry");
        assert_eq!(
            delete.users,
            vec![user.username.clone()],
            "equality assertion failed: {} vs {}",
            stringify!(delete.users),
            stringify!(vec![user.username.clone()])
        );
        assert_eq!(
            delete.clients,
            vec![client_name.clone()],
            "equality assertion failed: {} vs {}",
            stringify!(delete.clients),
            stringify!(vec![client_name.clone()])
        );
        assert_eq!(
            delete.groups,
            vec![child_name.clone()],
            "equality assertion failed: {} vs {}",
            stringify!(delete.groups),
            stringify!(vec![child_name.clone()])
        );

        // Grant-all is visible for every permission.
        let grant_target = store
            .create_container_for_org(&org.id, &unique("grant-target"))
            .await
            .expect("create grant target");
        store
            .grant_actor_all(&grant_target.authz_id, &user.authz_id)
            .await
            .expect("grant all");
        for permission in Permission::ALL {
            assert!(
                store
                    .check_permission(&user.authz_id, &grant_target.authz_id, permission)
                    .await
                    .unwrap_or_else(|error| panic!("check {permission:?}: {error}")),
                "assertion failed: {}",
                stringify!(store
                    .check_permission(&user.authz_id, &grant_target.authz_id, permission)
                    .await
                    .unwrap_or_else(|error| panic!("check {permission:?}: {error}")))
            );
        }

        // Replace group membership by name.
        store
            .replace_group_members(
                &org.id,
                &renamed_group.authz_id,
                Some(std::slice::from_ref(&user.username)),
                Some(std::slice::from_ref(&client_name)),
                Some(std::slice::from_ref(&child_name)),
            )
            .await
            .expect("replace group members");
        assert_eq!(
            store
                .list_group_members(&org.id, &renamed_group.authz_id)
                .await
                .expect("list replaced members"),
            GroupMembers {
                users: vec![user.username.clone()],
                clients: vec![client_name.clone()],
                groups: vec![child_name.clone()],
            },
            "equality assertion failed: {} vs {}",
            stringify!(
                store
                    .list_group_members(&org.id, &renamed_group.authz_id)
                    .await
            ),
            stringify!(GroupMembers {
                users: vec![user.username.clone()],
                clients: vec![client_name.clone()],
                groups: vec![child_name.clone()],
            })
        );

        // Global groups are addressable as `::name` and nested into org groups.
        // Concurrent bootstrap calls must converge on one row. Eight real
        // Tokio tasks are released by a barrier; reverting the atomic-insert
        // implementation in either backend makes at least one caller observe
        // a spurious conflict.
        let concurrent_group = unique("concurrent-global-group");
        let results = run_concurrently(8, {
            let store = Arc::clone(store);
            let name = concurrent_group.clone();
            move |_| {
                let store = Arc::clone(&store);
                let name = name.clone();
                async move { store.ensure_global_group(&name).await }
            }
        })
        .await;
        let groups: Vec<_> = results
            .into_iter()
            .map(|result| result.expect("concurrent ensure_global_group"))
            .collect();
        let first = groups.first().expect("at least one global group");
        assert!(
            groups.iter().all(|group| group == first),
            "all concurrent calls must return the same global group"
        );
        let global = store
            .ensure_global_group(&unique("global-group"))
            .await
            .expect("ensure global group");
        assert_eq!(
            store
                .find_global_group(&global.name)
                .await
                .expect("find_global_group")
                .as_ref(),
            Some(&global),
            "equality assertion failed: {} vs {}",
            stringify!(store.find_global_group(&global.name).await.as_ref()),
            stringify!(Some(&global))
        );
        store
            .add_group_member(&global.authz_id, &actor)
            .await
            .expect("add actor to global group");
        let global_acl_name = format!("::{}", global.name);
        store
            .set_acl_for_permission(
                &target.authz_id,
                Permission::Create,
                &[],
                std::slice::from_ref(&global_acl_name),
            )
            .await
            .expect("grant create to global group");
        assert!(
            store
                .check_permission(&actor, &target.authz_id, Permission::Create)
                .await
                .expect("global group create check"),
            "assertion failed: {}",
            stringify!(
                store
                    .check_permission(&actor, &target.authz_id, Permission::Create)
                    .await
            )
        );
        let entries = store
            .get_acl_entries(&target.authz_id)
            .await
            .expect("read global ACL");
        let create = entries
            .iter()
            .find(|entry| entry.permission == Permission::Create)
            .expect("create entry");
        assert_eq!(
            create.groups,
            vec![global_acl_name.clone()],
            "equality assertion failed: {} vs {}",
            stringify!(create.groups),
            stringify!(vec![global_acl_name.clone()])
        );
        store
            .add_group_child(&renamed_group.authz_id, &global.authz_id)
            .await
            .expect("nest global group");
        assert!(
            store
                .list_group_members(&org.id, &renamed_group.authz_id)
                .await
                .expect("list nested global group")
                .groups
                .contains(&global_acl_name),
            "assertion failed: {}",
            stringify!(store
                .list_group_members(&org.id, &renamed_group.authz_id)
                .await
                .groups
                .contains(&global_acl_name))
        );

        // ACL target lookup covers org-scoped object types.
        assert_eq!(
            store
                .find_acl_target(&org.id, "containers", &target_name)
                .await
                .expect("find container ACL target"),
            Some(target.authz_id.clone()),
            "equality assertion failed: {} vs {}",
            stringify!(
                store
                    .find_acl_target(&org.id, "containers", &target_name)
                    .await
            ),
            stringify!(Some(target.authz_id.clone()))
        );
        assert!(
            store
                .find_acl_target(&org.id, "nodes", &unique("missing"))
                .await
                .expect("missing ACL target")
                .is_none(),
            "assertion failed: {}",
            stringify!(store
                .find_acl_target(&org.id, "nodes", &unique("missing"))
                .await
                .is_none())
        );

        // Direct (non-invitation) association also lands in the users group
        // and receives the org read ACE when the read group exists.
        let direct = create_user(store.as_ref(), "direct").await;
        let read_group = format!("{}_read_access_group", org.name);
        store
            .ensure_global_group(&read_group)
            .await
            .expect("ensure read access group");
        store
            .associate_user_org(&org.id, &direct.id)
            .await
            .expect("associate user directly");
        assert!(
            store
                .is_user_in_org(&org.id, &direct.id)
                .await
                .expect("direct association"),
            "assertion failed: {}",
            stringify!(store.is_user_in_org(&org.id, &direct.id).await)
        );
        let direct_acl = store
            .get_acl_entries(&direct.authz_id)
            .await
            .expect("direct user ACL");
        assert!(
            direct_acl
                .iter()
                .find(|entry| entry.permission == Permission::Read)
                .expect("direct read entry")
                .groups
                .contains(&format!("::{read_group}")),
            "assertion failed: {}",
            stringify!(direct_acl
                .iter()
                .find(|entry| entry.permission == Permission::Read)
                .groups
                .contains(&format!("::{read_group}")))
        );

        // Adding opposite edges concurrently must not produce a cycle. Both
        // callers lock/check/insert in one transaction; exactly one succeeds
        // and the other observes the new edge as a cycle.
        let concurrent_parent = store
            .create_group_for_org(&org.id, &unique("cycle-parent"))
            .await
            .expect("create cycle parent");
        let concurrent_child = store
            .create_group_for_org(&org.id, &unique("cycle-child"))
            .await
            .expect("create cycle child");
        let results = run_concurrently(2, {
            let store = Arc::clone(store);
            let parent = concurrent_parent.authz_id.clone();
            let child = concurrent_child.authz_id.clone();
            move |index| {
                let store = Arc::clone(&store);
                let (from, to) = if index % 2 == 0 {
                    (parent.clone(), child.clone())
                } else {
                    (child.clone(), parent.clone())
                };
                async move { store.add_group_child(&from, &to).await }
            }
        })
        .await;
        assert_eq!(
            results.iter().filter(|result| result.is_ok()).count(),
            1,
            "exactly one concurrent edge insertion must succeed: {results:?}"
        );
        assert!(
            results
                .iter()
                .any(|result| matches!(result, Err(StoreError::Invalid(_)))),
            "the losing insertion must report a cycle: {results:?}"
        );

        // Cleanup per-org objects, then the org itself.
        store
            .delete_container(&org.id, &container_name)
            .await
            .expect("delete container");
        store
            .delete_group(&org.id, &renamed_group_name)
            .await
            .expect("delete group");
        store
            .delete_group(&org.id, &child_name)
            .await
            .expect("delete child group");
        assert!(
            store
                .find_container(&org.id, &container_name)
                .await
                .expect("find_container")
                .is_none(),
            "assertion failed: {}",
            stringify!(store
                .find_container(&org.id, &container_name)
                .await
                .is_none())
        );
        assert!(
            store
                .find_group(&org.id, &renamed_group_name)
                .await
                .expect("find_group")
                .is_none(),
            "assertion failed: {}",
            stringify!(store
                .find_group(&org.id, &renamed_group_name)
                .await
                .is_none())
        );
        store
            .delete_client(&org.id, &client_name)
            .await
            .expect("delete ACL client");
        store
            .delete_user(&user.username)
            .await
            .expect("delete ACL user");
        store
            .delete_user(&direct.username)
            .await
            .expect("delete direct user");
        cleanup_org(store.as_ref(), &org.id).await;
        vec![concurrent_group, global.name, read_group]
    }

    pub(crate) async fn objects(store: &Arc<dyn MetadataStore>) -> Vec<String> {
        let fixture = fixture(store.as_ref()).await;
        let org = &fixture.org;
        let creator = &fixture.creator_authz_id;

        let node_name = unique("node");
        let node_body = format!(r#"{{"name":"{node_name}","run_list":[]}}"#);
        let node = store
            .create_node(
                &org.id,
                NewNode {
                    name: &node_name,
                    body: &node_body,
                    environment: "_default",
                    policy_name: None,
                    policy_group: None,
                    creator_authz_id: creator,
                },
            )
            .await
            .expect("create node");
        assert!(
            is_32_hex(&node.id),
            "assertion failed: {}",
            stringify!(is_32_hex(&node.id))
        );
        assert!(
            is_32_hex(&node.authz_id),
            "assertion failed: {}",
            stringify!(is_32_hex(&node.authz_id))
        );
        assert_eq!(
            store
                .find_node(&org.id, &node_name)
                .await
                .expect("find_node")
                .as_ref(),
            Some(&node),
            "equality assertion failed: {} vs {}",
            stringify!(store.find_node(&org.id, &node_name).await.as_ref()),
            stringify!(Some(&node))
        );
        assert!(
            store
                .list_nodes(&org.id)
                .await
                .expect("list_nodes")
                .contains(&node),
            "assertion failed: {}",
            stringify!(store.list_nodes(&org.id).await.contains(&node))
        );
        assert_eq!(
            store
                .list_nodes(&org.id)
                .await
                .expect("list org nodes")
                .len(),
            1,
            "equality assertion failed: {} vs {}",
            stringify!(store.list_nodes(&org.id).await.len()),
            stringify!(1)
        );
        assert!(
            matches!(
                store
                    .create_node(
                        &org.id,
                        NewNode {
                            name: &node_name,
                            body: &node_body,
                            environment: "_default",
                            policy_name: None,
                            policy_group: None,
                            creator_authz_id: creator,
                        },
                    )
                    .await,
                Err(StoreError::Conflict(_))
            ),
            "assertion failed: {}",
            stringify!(matches!(
                store
                    .create_node(
                        &org.id,
                        NewNode {
                            name: &node_name,
                            body: &node_body,
                            environment: "_default",
                            policy_name: None,
                            policy_group: None,
                            creator_authz_id: creator,
                        },
                    )
                    .await,
                Err(StoreError::Conflict(_))
            ))
        );

        let updated_body = format!(r#"{{"name":"{node_name}","run_list":["role[web]"]}}"#);
        let updated_node = store
            .update_node(
                &org.id,
                &node_name,
                &updated_body,
                "production",
                Some("base"),
                Some("prod"),
            )
            .await
            .expect("update node");
        assert_eq!(
            updated_node.environment,
            "production",
            "equality assertion failed: {} vs {}",
            stringify!(updated_node.environment),
            stringify!("production")
        );
        assert_eq!(
            updated_node.policy_name.as_deref(),
            Some("base"),
            "equality assertion failed: {} vs {}",
            stringify!(updated_node.policy_name.as_deref()),
            stringify!(Some("base"))
        );
        assert_eq!(
            updated_node.policy_group.as_deref(),
            Some("prod"),
            "equality assertion failed: {} vs {}",
            stringify!(updated_node.policy_group.as_deref()),
            stringify!(Some("prod"))
        );
        assert_eq!(
            updated_node.serialized_object,
            updated_body,
            "equality assertion failed: {} vs {}",
            stringify!(updated_node.serialized_object),
            stringify!(updated_body)
        );
        assert_eq!(
            store
                .list_nodes_in_environment(&org.id, "production")
                .await
                .expect("list nodes by environment"),
            vec![updated_node.clone()],
            "equality assertion failed: {} vs {}",
            stringify!(store.list_nodes_in_environment(&org.id, "production").await),
            stringify!(vec![updated_node.clone()])
        );
        assert_eq!(
            store
                .list_nodes_in_environment(&org.id, "_default")
                .await
                .expect("list_nodes_in_environment"),
            Vec::new(),
            "equality assertion failed: {} vs {}",
            stringify!(store.list_nodes_in_environment(&org.id, "_default").await),
            stringify!(Vec::new())
        );
        assert_eq!(
            store
                .find_acl_target(&org.id, "nodes", &node_name)
                .await
                .expect("node ACL target"),
            Some(updated_node.authz_id.clone()),
            "equality assertion failed: {} vs {}",
            stringify!(store.find_acl_target(&org.id, "nodes", &node_name).await),
            stringify!(Some(updated_node.authz_id.clone()))
        );

        let role_name = unique("role");
        let role_body = format!(r#"{{"name":"{role_name}","run_list":[]}}"#);
        let role = store
            .create_role(&org.id, &role_name, &role_body, creator)
            .await
            .expect("create role");
        assert_eq!(
            store
                .find_role(&org.id, &role_name)
                .await
                .expect("find_role")
                .as_ref(),
            Some(&role),
            "equality assertion failed: {} vs {}",
            stringify!(store.find_role(&org.id, &role_name).await.as_ref()),
            stringify!(Some(&role))
        );
        assert!(
            store
                .list_roles(&org.id)
                .await
                .expect("list_roles")
                .contains(&role),
            "assertion failed: {}",
            stringify!(store.list_roles(&org.id).await.contains(&role))
        );
        let role_updated = format!(r#"{{"name":"{role_name}","run_list":["recipe[apache]"]}}"#);
        let role = store
            .update_role(&org.id, &role_name, &role_updated)
            .await
            .expect("update role");
        assert_eq!(
            role.serialized_object,
            role_updated,
            "equality assertion failed: {} vs {}",
            stringify!(role.serialized_object),
            stringify!(role_updated)
        );
        assert_eq!(
            store
                .find_acl_target(&org.id, "roles", &role_name)
                .await
                .expect("find_acl_target"),
            Some(role.authz_id.clone()),
            "equality assertion failed: {} vs {}",
            stringify!(store.find_acl_target(&org.id, "roles", &role_name).await),
            stringify!(Some(role.authz_id.clone()))
        );

        let environment_name = unique("env");
        let environment_body = format!(r#"{{"name":"{environment_name}"}}"#);
        let environment = store
            .create_environment(&org.id, &environment_name, &environment_body, creator)
            .await
            .expect("create environment");
        assert_eq!(
            store
                .find_environment(&org.id, &environment_name)
                .await
                .expect("find_environment")
                .as_ref(),
            Some(&environment),
            "equality assertion failed: {} vs {}",
            stringify!(store
                .find_environment(&org.id, &environment_name)
                .await
                .as_ref()),
            stringify!(Some(&environment))
        );
        assert!(
            store
                .list_environments(&org.id)
                .await
                .expect("list_environments")
                .contains(&environment),
            "assertion failed: {}",
            stringify!(store
                .list_environments(&org.id)
                .await
                .contains(&environment))
        );
        let environment_updated =
            format!(r#"{{"name":"{environment_name}","description":"matrix"}}"#);
        let environment = store
            .update_environment(&org.id, &environment_name, &environment_updated)
            .await
            .expect("update environment");
        assert_eq!(
            environment.serialized_object,
            environment_updated,
            "equality assertion failed: {} vs {}",
            stringify!(environment.serialized_object),
            stringify!(environment_updated)
        );
        assert_eq!(
            store
                .find_acl_target(&org.id, "environments", &environment_name)
                .await
                .expect("find_acl_target"),
            Some(environment.authz_id.clone()),
            "equality assertion failed: {} vs {}",
            stringify!(
                store
                    .find_acl_target(&org.id, "environments", &environment_name)
                    .await
            ),
            stringify!(Some(environment.authz_id.clone()))
        );

        let bag_name = unique("bag");
        let bag = store
            .create_data_bag(&org.id, &bag_name, creator)
            .await
            .expect("create data bag");
        assert_eq!(
            store
                .find_data_bag(&org.id, &bag_name)
                .await
                .expect("find_data_bag")
                .as_ref(),
            Some(&bag),
            "equality assertion failed: {} vs {}",
            stringify!(store.find_data_bag(&org.id, &bag_name).await.as_ref()),
            stringify!(Some(&bag))
        );
        assert!(
            store
                .list_data_bags(&org.id)
                .await
                .expect("list_data_bags")
                .contains(&bag),
            "assertion failed: {}",
            stringify!(store.list_data_bags(&org.id).await.contains(&bag))
        );
        assert_eq!(
            store
                .find_acl_target(&org.id, "data", &bag_name)
                .await
                .expect("find_acl_target"),
            Some(bag.authz_id.clone()),
            "equality assertion failed: {} vs {}",
            stringify!(store.find_acl_target(&org.id, "data", &bag_name).await),
            stringify!(Some(bag.authz_id.clone()))
        );

        let item_name = unique("item");
        let item_body = format!(r#"{{"id":"{item_name}","password":"hunter2"}}"#);
        let item = store
            .create_data_bag_item(&org.id, &bag_name, &item_name, &item_body)
            .await
            .expect("create data bag item");
        assert_eq!(
            item.serialized_object, item_body,
            "data bag item should be stored as written"
        );
        assert_eq!(
            store
                .find_data_bag_item(&org.id, &bag_name, &item_name)
                .await
                .expect("find_data_bag_item")
                .as_ref(),
            Some(&item),
            "equality assertion failed: {} vs {}",
            stringify!(store
                .find_data_bag_item(&org.id, &bag_name, &item_name)
                .await
                .as_ref()),
            stringify!(Some(&item))
        );
        assert_eq!(
            store
                .list_data_bag_items(&org.id, &bag_name)
                .await
                .expect("list_data_bag_items"),
            vec![item.clone()],
            "equality assertion failed: {} vs {}",
            stringify!(store.list_data_bag_items(&org.id, &bag_name).await),
            stringify!(vec![item.clone()])
        );
        let item_updated = format!(r#"{{"id":"{item_name}","password":"rotated"}}"#);
        let item = store
            .update_data_bag_item(&org.id, &bag_name, &item_name, &item_updated)
            .await
            .expect("update data bag item");
        assert_eq!(
            item.serialized_object,
            item_updated,
            "equality assertion failed: {} vs {}",
            stringify!(item.serialized_object),
            stringify!(item_updated)
        );

        store
            .delete_data_bag_item(&org.id, &bag_name, &item_name)
            .await
            .expect("delete data bag item");
        assert!(
            store
                .find_data_bag_item(&org.id, &bag_name, &item_name)
                .await
                .expect("find_data_bag_item")
                .is_none(),
            "assertion failed: {}",
            stringify!(store
                .find_data_bag_item(&org.id, &bag_name, &item_name)
                .await
                .is_none())
        );
        store
            .delete_data_bag(&org.id, &bag_name)
            .await
            .expect("delete data bag");
        store
            .delete_role(&org.id, &role_name)
            .await
            .expect("delete role");
        store
            .delete_environment(&org.id, &environment_name)
            .await
            .expect("delete environment");
        store
            .delete_node(&org.id, &node_name)
            .await
            .expect("delete node");
        assert!(
            store
                .find_node(&org.id, &node_name)
                .await
                .expect("find_node")
                .is_none(),
            "assertion failed: {}",
            stringify!(store.find_node(&org.id, &node_name).await.is_none())
        );
        assert_eq!(
            store.list_data_bags(&org.id).await.expect("list_data_bags"),
            Vec::new(),
            "equality assertion failed: {} vs {}",
            stringify!(store.list_data_bags(&org.id).await),
            stringify!(Vec::new())
        );
        assert_eq!(
            store.list_roles(&org.id).await.expect("list_roles"),
            Vec::new(),
            "equality assertion failed: {} vs {}",
            stringify!(store.list_roles(&org.id).await),
            stringify!(Vec::new())
        );
        assert_eq!(
            store
                .list_environments(&org.id)
                .await
                .expect("list_environments"),
            Vec::new(),
            "equality assertion failed: {} vs {}",
            stringify!(store.list_environments(&org.id).await),
            stringify!(Vec::new())
        );
        cleanup_org(store.as_ref(), &org.id).await;
        Vec::new()
    }

    pub(crate) async fn environment_constraints(store: &Arc<dyn MetadataStore>) -> Vec<String> {
        let fixture = fixture(store.as_ref()).await;
        let org_id = &fixture.org.id;
        let creator = &fixture.creator_authz_id;
        let name = unique("constrained-env");

        let body = format!(r#"{{"name":"{name}","cookbook_versions":{{"apache":">= 1.2.0"}}}}"#);
        let environment = store
            .create_environment(org_id, &name, &body, creator)
            .await
            .expect("create constrained environment");
        assert_eq!(
            environment.cookbook_constraints.as_deref(),
            Some(r#"{"apache":">= 1.2.0"}"#),
            "equality assertion failed: {} vs {}",
            stringify!(environment.cookbook_constraints.as_deref()),
            stringify!(Some(r#"{"apache":">= 1.2.0"}"#))
        );
        let found = store
            .find_environment(org_id, &name)
            .await
            .expect("find constrained environment")
            .expect("constrained environment exists");
        assert_eq!(
            found.cookbook_constraints,
            environment.cookbook_constraints,
            "equality assertion failed: {} vs {}",
            stringify!(found.cookbook_constraints),
            stringify!(environment.cookbook_constraints)
        );

        // The shared named-object SQL selects a literal NULL for these, so the
        // read path must map it to `None` rather than fail or return a value.
        let role_name = unique("constrained-role");
        store
            .create_role(
                org_id,
                &role_name,
                &format!(r#"{{"name":"{role_name}"}}"#),
                creator,
            )
            .await
            .expect("create role");
        let role = store
            .find_role(org_id, &role_name)
            .await
            .expect("find role")
            .expect("role exists");
        assert_eq!(
            role.cookbook_constraints,
            None,
            "equality assertion failed: {} vs {}",
            stringify!(role.cookbook_constraints),
            stringify!(None)
        );
        let bag_name = unique("constrained-bag");
        store
            .create_data_bag(org_id, &bag_name, creator)
            .await
            .expect("create data bag");
        let bag = store
            .find_data_bag(org_id, &bag_name)
            .await
            .expect("find data bag")
            .expect("data bag exists");
        assert_eq!(
            bag.cookbook_constraints,
            None,
            "equality assertion failed: {} vs {}",
            stringify!(bag.cookbook_constraints),
            stringify!(None)
        );

        let updated_body = format!(
            r#"{{"name":"{name}","cookbook_versions":{{"apache":"= 1.4.0","nginx":"~> 2.4"}}}}"#
        );
        store
            .update_environment(org_id, &name, &updated_body)
            .await
            .expect("update environment constraints");
        let updated = store
            .find_environment(org_id, &name)
            .await
            .expect("reload updated environment")
            .expect("updated environment exists");
        assert_eq!(
            updated.cookbook_constraints.as_deref(),
            Some(r#"{"apache":"= 1.4.0","nginx":"~> 2.4"}"#),
            "equality assertion failed: {} vs {}",
            stringify!(updated.cookbook_constraints.as_deref()),
            stringify!(Some(r#"{"apache":"= 1.4.0","nginx":"~> 2.4"}"#))
        );

        // Dropping the constraint on update clears the column instead of
        // keeping the previous map.
        let cleared_body = format!(r#"{{"name":"{name}"}}"#);
        store
            .update_environment(org_id, &name, &cleared_body)
            .await
            .expect("clear environment constraints");
        let cleared = store
            .find_environment(org_id, &name)
            .await
            .expect("reload cleared environment")
            .expect("cleared environment exists");
        assert_eq!(
            cleared.cookbook_constraints,
            None,
            "equality assertion failed: {} vs {}",
            stringify!(cleared.cookbook_constraints),
            stringify!(None)
        );

        store
            .delete_role(org_id, &role_name)
            .await
            .expect("delete role");
        store
            .delete_data_bag(org_id, &bag_name)
            .await
            .expect("delete data bag");
        store
            .delete_environment(org_id, &name)
            .await
            .expect("delete environment");
        cleanup_org(store.as_ref(), org_id).await;
        Vec::new()
    }

    pub(crate) async fn cookbooks(store: &Arc<dyn MetadataStore>) -> Vec<String> {
        let fixture = fixture(store.as_ref()).await;
        let org = &fixture.org;
        let creator = &fixture.creator_authz_id;
        let cookbook_name = unique("cookbook");
        let first = checksum();
        let second = checksum();
        // Checksum vectors are returned in database order; sort the input so
        // the create result and the subsequent finds compare directly.
        let mut checksums = vec![first.clone(), second.clone()];
        checksums.sort();

        let (sandbox_id, checks) = store
            .create_sandbox(&org.id, &checksums)
            .await
            .expect("create sandbox");
        assert!(
            is_32_hex(&sandbox_id),
            "assertion failed: {}",
            stringify!(is_32_hex(&sandbox_id))
        );
        assert_eq!(
            checks.len(),
            2,
            "equality assertion failed: {} vs {}",
            stringify!(checks.len()),
            stringify!(2)
        );
        assert!(
            checks.iter().all(|check| check.needs_upload),
            "assertion failed: {}",
            stringify!(checks.iter().all(|check| check.needs_upload))
        );
        assert!(
            store
                .sandbox_exists(&org.id, &sandbox_id)
                .await
                .expect("sandbox exists"),
            "assertion failed: {}",
            stringify!(store.sandbox_exists(&org.id, &sandbox_id).await)
        );
        assert!(
            store
                .sandbox_created_at(&org.id, &sandbox_id)
                .await
                .expect("sandbox created at")
                .is_some(),
            "assertion failed: {}",
            stringify!(store
                .sandbox_created_at(&org.id, &sandbox_id)
                .await
                .is_some())
        );
        let mut sorted = checksums.clone();
        sorted.sort();
        assert_eq!(
            store
                .sandbox_checksums(&org.id, &sandbox_id)
                .await
                .expect("sandbox checksums"),
            sorted,
            "equality assertion failed: {} vs {}",
            stringify!(store.sandbox_checksums(&org.id, &sandbox_id).await),
            stringify!(sorted)
        );
        assert!(
            !store
                .checksum_exists(&org.id, &first)
                .await
                .expect("checksum not committed"),
            "assertion failed: {}",
            stringify!(!store.checksum_exists(&org.id, &first).await)
        );
        store
            .commit_sandbox(&org.id, &sandbox_id)
            .await
            .expect("commit sandbox");
        assert!(
            !store
                .sandbox_exists(&org.id, &sandbox_id)
                .await
                .expect("sandbox consumed"),
            "assertion failed: {}",
            stringify!(!store.sandbox_exists(&org.id, &sandbox_id).await)
        );
        for checksum in &checksums {
            assert!(
                store
                    .checksum_exists(&org.id, checksum)
                    .await
                    .expect("checksum committed"),
                "assertion failed: {}",
                stringify!(store.checksum_exists(&org.id, checksum).await)
            );
            assert_eq!(
                store
                    .find_checksum(&org.id, checksum)
                    .await
                    .expect("find checksum")
                    .as_deref(),
                Some(checksum.as_str()),
                "equality assertion failed: {} vs {}",
                stringify!(store.find_checksum(&org.id, checksum).await.as_deref()),
                stringify!(Some(checksum.as_str()))
            );
        }
        let (_, recheck) = store
            .create_sandbox(&org.id, &checksums)
            .await
            .expect("create second sandbox");
        assert!(
            recheck.iter().all(|check| !check.needs_upload),
            "assertion failed: {}",
            stringify!(recheck.iter().all(|check| !check.needs_upload))
        );

        // Empty sandboxes are real and can be committed.
        let (empty_sandbox, empty_checks) = store
            .create_sandbox(&org.id, &[])
            .await
            .expect("create empty sandbox");
        assert_eq!(
            empty_checks,
            Vec::new(),
            "equality assertion failed: {} vs {}",
            stringify!(empty_checks),
            stringify!(Vec::new())
        );
        assert!(
            store
                .sandbox_exists(&org.id, &empty_sandbox)
                .await
                .expect("empty sandbox exists"),
            "assertion failed: {}",
            stringify!(store.sandbox_exists(&org.id, &empty_sandbox).await)
        );
        assert_eq!(
            store
                .sandbox_checksums(&org.id, &empty_sandbox)
                .await
                .expect("empty sandbox checksums"),
            Vec::<std::string::String>::new(),
            "equality assertion failed: {} vs {}",
            stringify!(store.sandbox_checksums(&org.id, &empty_sandbox).await),
            stringify!(Vec::new())
        );
        store
            .commit_sandbox(&org.id, &empty_sandbox)
            .await
            .expect("commit empty sandbox");

        let manifest = format!(r#"{{"name":"{cookbook_name}","version":"1.0.0"}}"#);
        let version = store
            .create_cookbook_version(
                &org.id,
                &cookbook_name,
                "1.0.0",
                &manifest,
                &checksums,
                Frozen::Yes,
                creator,
            )
            .await
            .expect("create cookbook version");
        assert!(
            is_32_hex(&version.id),
            "assertion failed: {}",
            stringify!(is_32_hex(&version.id))
        );
        assert!(
            is_32_hex(&version.authz_id),
            "assertion failed: {}",
            stringify!(is_32_hex(&version.authz_id))
        );
        assert!(
            version.frozen,
            "assertion failed: {}",
            stringify!(version.frozen)
        );
        assert_eq!(
            version.checksums,
            checksums,
            "equality assertion failed: {} vs {}",
            stringify!(version.checksums),
            stringify!(checksums)
        );
        assert!(
            version.meta_deps.is_none(),
            "assertion failed: {}",
            stringify!(version.meta_deps.is_none())
        );
        assert_eq!(
            store
                .find_cookbook_version(&org.id, &cookbook_name, "1.0.0")
                .await
                .expect("find_cookbook_version")
                .as_ref(),
            Some(&version),
            "equality assertion failed: {} vs {}",
            stringify!(store
                .find_cookbook_version(&org.id, &cookbook_name, "1.0.0")
                .await
                .as_ref()),
            stringify!(Some(&version))
        );
        assert_eq!(
            store
                .list_cookbook_versions(&org.id)
                .await
                .expect("list cookbook versions"),
            vec![version.clone()],
            "equality assertion failed: {} vs {}",
            stringify!(store.list_cookbook_versions(&org.id).await),
            stringify!(vec![version.clone()])
        );
        assert!(
            matches!(
                store
                    .create_cookbook_version(
                        &org.id,
                        &cookbook_name,
                        "1.0.0",
                        &manifest,
                        &checksums,
                        Frozen::No,
                        creator,
                    )
                    .await,
                Err(StoreError::Conflict(_))
            ),
            "assertion failed: {}",
            stringify!(matches!(
                store
                    .create_cookbook_version(
                        &org.id,
                        &cookbook_name,
                        "1.0.0",
                        &manifest,
                        &checksums,
                        false,
                        creator,
                    )
                    .await,
                Err(StoreError::Conflict(_))
            ))
        );

        let updated_manifest = format!(
            r#"{{"name":"{cookbook_name}","version":"1.0.0","description":"updated",
                "metadata":{{"dependencies":{{"nginx":">= 0.0.0"}}}}}}"#
        );
        let (updated, purged) = store
            .update_cookbook_version(
                &org.id,
                &cookbook_name,
                "1.0.0",
                &updated_manifest,
                &checksums,
                Frozen::Yes,
                creator,
            )
            .await
            .expect("update cookbook version");
        assert_eq!(
            updated.manifest,
            updated_manifest,
            "equality assertion failed: {} vs {}",
            stringify!(updated.manifest),
            stringify!(updated_manifest)
        );
        assert_eq!(
            updated.meta_deps.as_deref(),
            Some(r#"{"nginx":">= 0.0.0"}"#),
            "equality assertion failed: {} vs {}",
            stringify!(updated.meta_deps.as_deref()),
            stringify!(Some(r#"{"nginx":">= 0.0.0"}"#))
        );
        assert!(
            updated.frozen,
            "assertion failed: {}",
            stringify!(updated.frozen)
        );
        assert_eq!(
            purged,
            Vec::<std::string::String>::new(),
            "equality assertion failed: {} vs {}",
            stringify!(purged),
            stringify!(Vec::new())
        );
        let found = store
            .find_cookbook_version(&org.id, &cookbook_name, "1.0.0")
            .await
            .expect("find_cookbook_version")
            .expect("value");
        assert_eq!(
            found.manifest,
            updated_manifest,
            "equality assertion failed: {} vs {}",
            stringify!(found.manifest),
            stringify!(updated_manifest)
        );
        assert_eq!(
            found.meta_deps.as_deref(),
            Some(r#"{"nginx":">= 0.0.0"}"#),
            "equality assertion failed: {} vs {}",
            stringify!(found.meta_deps.as_deref()),
            stringify!(Some(r#"{"nginx":">= 0.0.0"}"#))
        );

        // A second version that keeps sharing the first checksum.
        let second_manifest = format!(
            r#"{{"name":"{cookbook_name}","version":"2.0.0",
                "metadata":{{"dependencies":{{"nghttp2":"~> 1.0"}}}}}}"#
        );
        let second_version = store
            .create_cookbook_version(
                &org.id,
                &cookbook_name,
                "2.0.0",
                &second_manifest,
                std::slice::from_ref(&first),
                Frozen::No,
                creator,
            )
            .await
            .expect("create second cookbook version");
        assert_eq!(
            second_version.meta_deps.as_deref(),
            Some(r#"{"nghttp2":"~> 1.0"}"#),
            "equality assertion failed: {} vs {}",
            stringify!(second_version.meta_deps.as_deref()),
            stringify!(Some(r#"{"nghttp2":"~> 1.0"}"#))
        );
        assert_eq!(
            store
                .find_cookbook_version(&org.id, &cookbook_name, "2.0.0")
                .await
                .expect("find_cookbook_version")
                .as_ref(),
            Some(&second_version),
            "equality assertion failed: {} vs {}",
            stringify!(store
                .find_cookbook_version(&org.id, &cookbook_name, "2.0.0")
                .await
                .as_ref()),
            stringify!(Some(&second_version))
        );

        let (deleted, purged) = store
            .delete_cookbook_version(&org.id, &cookbook_name, "1.0.0")
            .await
            .expect("delete first cookbook version");
        assert_eq!(
            deleted.id,
            version.id,
            "equality assertion failed: {} vs {}",
            stringify!(deleted.id),
            stringify!(version.id)
        );
        // The first checksum is still referenced by 2.0.0; the second is not.
        assert_eq!(
            purged,
            vec![second.clone()],
            "equality assertion failed: {} vs {}",
            stringify!(purged),
            stringify!(vec![second.clone()])
        );
        assert!(
            store
                .checksum_exists(&org.id, &first)
                .await
                .expect("shared checksum retained"),
            "assertion failed: {}",
            stringify!(store.checksum_exists(&org.id, &first).await)
        );
        assert!(
            !store
                .checksum_exists(&org.id, &second)
                .await
                .expect("unreferenced checksum purged"),
            "assertion failed: {}",
            stringify!(!store.checksum_exists(&org.id, &second).await)
        );

        let (deleted, purged) = store
            .delete_cookbook_version(&org.id, &cookbook_name, "2.0.0")
            .await
            .expect("delete second cookbook version");
        assert_eq!(
            deleted.id,
            second_version.id,
            "equality assertion failed: {} vs {}",
            stringify!(deleted.id),
            stringify!(second_version.id)
        );
        assert_eq!(
            purged,
            vec![first.clone()],
            "equality assertion failed: {} vs {}",
            stringify!(purged),
            stringify!(vec![first.clone()])
        );
        assert!(
            !store
                .checksum_exists(&org.id, &first)
                .await
                .expect("last checksum purged"),
            "assertion failed: {}",
            stringify!(!store.checksum_exists(&org.id, &first).await)
        );
        assert!(
            matches!(
                store
                    .delete_cookbook_version(&org.id, &cookbook_name, "2.0.0")
                    .await,
                Err(StoreError::NotFound(_))
            ),
            "assertion failed: {}",
            stringify!(matches!(
                store
                    .delete_cookbook_version(&org.id, &cookbook_name, "2.0.0")
                    .await,
                Err(StoreError::NotFound(_))
            ))
        );

        cleanup_org(store.as_ref(), &org.id).await;
        Vec::new()
    }

    pub(crate) async fn policies(store: &Arc<dyn MetadataStore>) -> Vec<String> {
        let fixture = fixture(store.as_ref()).await;
        let org = &fixture.org;
        let creator = &fixture.creator_authz_id;
        let policy_name = unique("policy");
        let group_name = unique("policy-group");
        let first_body =
            format!(r#"{{"name":"{policy_name}","revision_id":"1.0.0","run_list":[]}}"#);
        let second_body =
            format!(r#"{{"name":"{policy_name}","revision_id":"2.0.0","run_list":[]}}"#);
        let group_body = format!(r#"{{"name":"{group_name}"}}"#);

        let revision = store
            .create_policy_revision(&org.id, &policy_name, "1.0.0", &first_body, creator)
            .await
            .expect("create policy revision");
        assert!(
            is_32_hex(&revision.id),
            "assertion failed: {}",
            stringify!(is_32_hex(&revision.id))
        );
        assert!(
            is_32_hex(&revision.policy_authz_id),
            "assertion failed: {}",
            stringify!(is_32_hex(&revision.policy_authz_id))
        );
        assert_eq!(
            revision.serialized_object,
            first_body,
            "equality assertion failed: {} vs {}",
            stringify!(revision.serialized_object),
            stringify!(first_body)
        );
        assert_eq!(
            store
                .find_policy_revision(&org.id, &policy_name, "1.0.0")
                .await
                .expect("find_policy_revision")
                .as_ref(),
            Some(&revision),
            "equality assertion failed: {} vs {}",
            stringify!(store
                .find_policy_revision(&org.id, &policy_name, "1.0.0")
                .await
                .as_ref()),
            stringify!(Some(&revision))
        );
        assert!(
            store
                .find_policy(&org.id, &policy_name)
                .await
                .expect("find policy")
                .is_some(),
            "assertion failed: {}",
            stringify!(store.find_policy(&org.id, &policy_name).await.is_some())
        );
        assert!(
            store
                .list_policies(&org.id)
                .await
                .expect("list policies")
                .iter()
                .any(|policy| policy.name == policy_name),
            "assertion failed: {}",
            stringify!(store
                .list_policies(&org.id)
                .await
                .iter()
                .any(|policy| policy.name == policy_name))
        );
        assert_eq!(
            store
                .list_policy_revisions(&org.id, &policy_name)
                .await
                .expect("list policy revisions"),
            vec![revision.clone()],
            "equality assertion failed: {} vs {}",
            stringify!(store.list_policy_revisions(&org.id, &policy_name).await),
            stringify!(vec![revision.clone()])
        );
        assert!(
            store
                .list_all_policy_revisions(&org.id)
                .await
                .expect("list all revisions")
                .contains(&revision),
            "assertion failed: {}",
            stringify!(store
                .list_all_policy_revisions(&org.id)
                .await
                .contains(&revision))
        );

        let second_revision = store
            .create_policy_revision(&org.id, &policy_name, "2.0.0", &second_body, creator)
            .await
            .expect("create second policy revision");
        assert!(
            is_32_hex(&second_revision.id),
            "assertion failed: {}",
            stringify!(is_32_hex(&second_revision.id))
        );
        assert_eq!(
            store
                .list_policy_revisions(&org.id, &policy_name)
                .await
                .expect("list two revisions")
                .len(),
            2,
            "equality assertion failed: {} vs {}",
            stringify!(store
                .list_policy_revisions(&org.id, &policy_name)
                .await
                .len()),
            stringify!(2)
        );

        let policy_group = store
            .create_policy_group(&org.id, &group_name, &group_body, creator)
            .await
            .expect("create policy group");
        assert_eq!(
            policy_group.serialized_object,
            group_body,
            "equality assertion failed: {} vs {}",
            stringify!(policy_group.serialized_object),
            stringify!(group_body)
        );
        assert_eq!(
            store
                .find_policy_group(&org.id, &group_name)
                .await
                .expect("find_policy_group")
                .as_ref(),
            Some(&policy_group),
            "equality assertion failed: {} vs {}",
            stringify!(store.find_policy_group(&org.id, &group_name).await.as_ref()),
            stringify!(Some(&policy_group))
        );
        assert!(
            store
                .list_policy_groups(&org.id)
                .await
                .expect("list policy groups")
                .contains(&policy_group),
            "assertion failed: {}",
            stringify!(store
                .list_policy_groups(&org.id)
                .await
                .contains(&policy_group))
        );

        let (association, created) = store
            .associate_policy_revision(
                &org.id,
                &group_name,
                &policy_name,
                "1.0.0",
                &first_body,
                &group_body,
                creator,
            )
            .await
            .expect("associate policy revision");
        assert!(created, "assertion failed: {}", stringify!(created));
        assert_eq!(
            association.policy_group_name,
            group_name,
            "equality assertion failed: {} vs {}",
            stringify!(association.policy_group_name),
            stringify!(group_name)
        );
        assert_eq!(
            association.policy_name,
            policy_name,
            "equality assertion failed: {} vs {}",
            stringify!(association.policy_name),
            stringify!(policy_name)
        );
        assert_eq!(
            association.revision_id,
            "1.0.0",
            "equality assertion failed: {} vs {}",
            stringify!(association.revision_id),
            stringify!("1.0.0")
        );
        assert_eq!(
            association.serialized_object,
            first_body,
            "equality assertion failed: {} vs {}",
            stringify!(association.serialized_object),
            stringify!(first_body)
        );
        assert_eq!(
            store
                .find_policy_group_association(&org.id, &group_name, &policy_name)
                .await
                .expect("find_policy_group_association")
                .as_ref(),
            Some(&association),
            "equality assertion failed: {} vs {}",
            stringify!(store
                .find_policy_group_association(&org.id, &group_name, &policy_name)
                .await
                .as_ref()),
            stringify!(Some(&association))
        );
        assert_eq!(
            store
                .list_policy_group_associations(&org.id, &group_name)
                .await
                .expect("list associations"),
            vec![association.clone()],
            "equality assertion failed: {} vs {}",
            stringify!(
                store
                    .list_policy_group_associations(&org.id, &group_name)
                    .await
            ),
            stringify!(vec![association.clone()])
        );
        assert_eq!(
            store
                .list_policy_groups_for_revision(&org.id, &policy_name, "1.0.0")
                .await
                .expect("groups for revision"),
            vec![group_name.clone()],
            "equality assertion failed: {} vs {}",
            stringify!(
                store
                    .list_policy_groups_for_revision(&org.id, &policy_name, "1.0.0")
                    .await
            ),
            stringify!(vec![group_name.clone()])
        );

        // Re-association moves the group and reports `created = false`.
        let (reassociated, created) = store
            .associate_policy_revision(
                &org.id,
                &group_name,
                &policy_name,
                "2.0.0",
                &second_body,
                &group_body,
                creator,
            )
            .await
            .expect("re-associate policy revision");
        assert!(!created, "assertion failed: {}", stringify!(!created));
        assert_eq!(
            reassociated.id,
            association.id,
            "equality assertion failed: {} vs {}",
            stringify!(reassociated.id),
            stringify!(association.id)
        );
        assert_eq!(
            reassociated.revision_id,
            "2.0.0",
            "equality assertion failed: {} vs {}",
            stringify!(reassociated.revision_id),
            stringify!("2.0.0")
        );
        assert_eq!(
            store
                .list_policy_groups_for_revision(&org.id, &policy_name, "2.0.0")
                .await
                .expect("groups for second revision"),
            vec![group_name.clone()],
            "equality assertion failed: {} vs {}",
            stringify!(
                store
                    .list_policy_groups_for_revision(&org.id, &policy_name, "2.0.0")
                    .await
            ),
            stringify!(vec![group_name.clone()])
        );
        assert_eq!(
            store
                .list_policy_groups_for_revision(&org.id, &policy_name, "1.0.0")
                .await
                .expect("groups for first revision"),
            Vec::<std::string::String>::new(),
            "equality assertion failed: {} vs {}",
            stringify!(
                store
                    .list_policy_groups_for_revision(&org.id, &policy_name, "1.0.0")
                    .await
            ),
            stringify!(Vec::new())
        );

        store
            .delete_policy_group_association(&org.id, &group_name, &policy_name)
            .await
            .expect("delete association");
        assert!(
            store
                .find_policy_group_association(&org.id, &group_name, &policy_name)
                .await
                .expect("find_policy_group_association")
                .is_none(),
            "assertion failed: {}",
            stringify!(store
                .find_policy_group_association(&org.id, &group_name, &policy_name)
                .await
                .is_none())
        );
        store
            .delete_policy_group(&org.id, &group_name)
            .await
            .expect("delete policy group");
        store
            .delete_policy_revision(&org.id, &policy_name, "2.0.0")
            .await
            .expect("delete second revision");
        assert!(
            store
                .find_policy_revision(&org.id, &policy_name, "2.0.0")
                .await
                .expect("find_policy_revision")
                .is_none(),
            "assertion failed: {}",
            stringify!(store
                .find_policy_revision(&org.id, &policy_name, "2.0.0")
                .await
                .is_none())
        );
        store
            .delete_policy(&org.id, &policy_name)
            .await
            .expect("delete policy");
        assert!(
            store
                .find_policy(&org.id, &policy_name)
                .await
                .expect("find_policy")
                .is_none(),
            "assertion failed: {}",
            stringify!(store.find_policy(&org.id, &policy_name).await.is_none())
        );
        assert_eq!(
            store
                .list_policy_revisions(&org.id, &policy_name)
                .await
                .expect("revisions removed with policy"),
            Vec::new(),
            "equality assertion failed: {} vs {}",
            stringify!(store.list_policy_revisions(&org.id, &policy_name).await),
            stringify!(Vec::new())
        );
        assert!(
            matches!(
                store
                    .delete_policy_revision(&org.id, &policy_name, "1.0.0")
                    .await,
                Err(StoreError::NotFound(_))
            ),
            "assertion failed: {}",
            stringify!(matches!(
                store
                    .delete_policy_revision(&org.id, &policy_name, "1.0.0")
                    .await,
                Err(StoreError::NotFound(_))
            ))
        );

        cleanup_org(store.as_ref(), &org.id).await;
        Vec::new()
    }

    pub(crate) async fn artifacts(store: &Arc<dyn MetadataStore>) -> Vec<String> {
        let fixture = fixture(store.as_ref()).await;
        let org = &fixture.org;
        let creator = &fixture.creator_authz_id;
        let name = unique("artifact");
        let artifact_checksum = checksum();
        let checksums = vec![artifact_checksum.clone()];

        let (sandbox_id, _) = store
            .create_sandbox(&org.id, &checksums)
            .await
            .expect("create artifact sandbox");
        store
            .commit_sandbox(&org.id, &sandbox_id)
            .await
            .expect("commit artifact checksum");

        let first_manifest = format!(r#"{{"name":"{name}","version":"1.0.0"}}"#);
        let first = store
            .create_cookbook_artifact_version(
                &org.id,
                &name,
                "1.0.0",
                &first_manifest,
                &checksums,
                creator,
            )
            .await
            .expect("create artifact version");
        assert!(
            is_32_hex(&first.authz_id),
            "assertion failed: {}",
            stringify!(is_32_hex(&first.authz_id))
        );
        assert_eq!(
            first.identifier,
            "1.0.0",
            "equality assertion failed: {} vs {}",
            stringify!(first.identifier),
            stringify!("1.0.0")
        );
        assert_eq!(
            first.created_by,
            *creator,
            "equality assertion failed: {} vs {}",
            stringify!(first.created_by),
            stringify!(*creator)
        );
        assert_eq!(
            first.checksums,
            checksums,
            "equality assertion failed: {} vs {}",
            stringify!(first.checksums),
            stringify!(checksums)
        );
        assert_eq!(
            store
                .find_cookbook_artifact_version(&org.id, &name, "1.0.0")
                .await
                .expect("find_cookbook_artifact_version")
                .as_ref(),
            Some(&first),
            "equality assertion failed: {} vs {}",
            stringify!(store
                .find_cookbook_artifact_version(&org.id, &name, "1.0.0")
                .await
                .as_ref()),
            stringify!(Some(&first))
        );
        assert_eq!(
            store
                .find_cookbook_artifact(&org.id, &name)
                .await
                .expect("find artifact")
                .expect("artifact exists")
                .identifiers,
            vec!["1.0.0".to_string()],
            "equality assertion failed: {} vs {}",
            stringify!(
                store
                    .find_cookbook_artifact(&org.id, &name)
                    .await
                    .identifiers
            ),
            stringify!(vec!["1.0.0".to_string()])
        );

        let second_manifest = format!(r#"{{"name":"{name}","version":"2.0.0"}}"#);
        let second = store
            .create_cookbook_artifact_version(
                &org.id,
                &name,
                "2.0.0",
                &second_manifest,
                &[],
                creator,
            )
            .await
            .expect("create second artifact version");
        assert_eq!(
            store
                .find_cookbook_artifact(&org.id, &name)
                .await
                .expect("find artifact with two versions")
                .expect("artifact exists")
                .identifiers,
            vec!["1.0.0".to_string(), "2.0.0".to_string()],
            "equality assertion failed: {} vs {}",
            stringify!(
                store
                    .find_cookbook_artifact(&org.id, &name)
                    .await
                    .identifiers
            ),
            stringify!(vec!["1.0.0".to_string(), "2.0.0".to_string()])
        );
        assert!(
            store
                .list_cookbook_artifacts(&org.id)
                .await
                .expect("list artifacts")
                .iter()
                .any(|artifact| artifact.name == name),
            "assertion failed: {}",
            stringify!(store
                .list_cookbook_artifacts(&org.id)
                .await
                .iter()
                .any(|artifact| artifact.name == name))
        );
        assert!(
            matches!(
                store
                    .create_cookbook_artifact_version(
                        &org.id,
                        &name,
                        "1.0.0",
                        &first_manifest,
                        &[],
                        creator,
                    )
                    .await,
                Err(StoreError::Conflict(_))
            ),
            "assertion failed: {}",
            stringify!(matches!(
                store
                    .create_cookbook_artifact_version(
                        &org.id,
                        &name,
                        "1.0.0",
                        &first_manifest,
                        &[],
                        creator,
                    )
                    .await,
                Err(StoreError::Conflict(_))
            ))
        );

        let (deleted, purged) = store
            .delete_cookbook_artifact_version(&org.id, &name, "1.0.0")
            .await
            .expect("delete first artifact version");
        assert_eq!(
            deleted.id,
            first.id,
            "equality assertion failed: {} vs {}",
            stringify!(deleted.id),
            stringify!(first.id)
        );
        assert_eq!(
            purged,
            checksums,
            "equality assertion failed: {} vs {}",
            stringify!(purged),
            stringify!(checksums)
        );
        assert_eq!(
            store
                .find_cookbook_artifact(&org.id, &name)
                .await
                .expect("find remaining artifact")
                .expect("artifact remains")
                .identifiers,
            vec!["2.0.0".to_string()],
            "equality assertion failed: {} vs {}",
            stringify!(
                store
                    .find_cookbook_artifact(&org.id, &name)
                    .await
                    .identifiers
            ),
            stringify!(vec!["2.0.0".to_string()])
        );
        assert!(
            !store
                .checksum_exists(&org.id, &artifact_checksum)
                .await
                .expect("artifact checksum purged"),
            "assertion failed: {}",
            stringify!(!store.checksum_exists(&org.id, &artifact_checksum).await)
        );

        let (deleted, purged) = store
            .delete_cookbook_artifact_version(&org.id, &name, "2.0.0")
            .await
            .expect("delete last artifact version");
        assert_eq!(
            deleted.id,
            second.id,
            "equality assertion failed: {} vs {}",
            stringify!(deleted.id),
            stringify!(second.id)
        );
        assert_eq!(
            purged,
            Vec::<std::string::String>::new(),
            "equality assertion failed: {} vs {}",
            stringify!(purged),
            stringify!(Vec::new())
        );
        assert!(
            store
                .find_cookbook_artifact(&org.id, &name)
                .await
                .expect("artifact removed")
                .is_none(),
            "assertion failed: {}",
            stringify!(store.find_cookbook_artifact(&org.id, &name).await.is_none())
        );
        assert!(
            matches!(
                store
                    .delete_cookbook_artifact_version(&org.id, &name, "2.0.0")
                    .await,
                Err(StoreError::NotFound(_))
            ),
            "assertion failed: {}",
            stringify!(matches!(
                store
                    .delete_cookbook_artifact_version(&org.id, &name, "2.0.0")
                    .await,
                Err(StoreError::NotFound(_))
            ))
        );

        cleanup_org(store.as_ref(), &org.id).await;
        Vec::new()
    }

    pub(crate) async fn membership(store: &Arc<dyn MetadataStore>) -> Vec<String> {
        let fixture = fixture(store.as_ref()).await;
        let org = &fixture.org;
        let users_group = store
            .find_group(&org.id, "users")
            .await
            .expect("find users group")
            .expect("users group exists");
        let admins_group = store
            .find_group(&org.id, "admins")
            .await
            .expect("find admins group")
            .expect("admins group exists");
        let read_group = format!("{}_read_access_group", org.name);
        store
            .ensure_global_group(&read_group)
            .await
            .expect("ensure org read access group");

        let user = create_user(store.as_ref(), "member").await;
        let other = create_user(store.as_ref(), "invitee").await;
        let third = create_user(store.as_ref(), "rejected").await;

        store
            .add_user_to_org(&org.id, &user.id)
            .await
            .expect("add member to org");
        assert!(
            store
                .is_user_in_org(&org.id, &user.id)
                .await
                .expect("member in org"),
            "assertion failed: {}",
            stringify!(store.is_user_in_org(&org.id, &user.id).await)
        );
        assert!(
            store
                .user_in_group(&users_group.authz_id, &user.authz_id)
                .await
                .expect("member in users group"),
            "assertion failed: {}",
            stringify!(
                store
                    .user_in_group(&users_group.authz_id, &user.authz_id)
                    .await
            )
        );
        let usag = store
            .find_group(&org.id, &user.id)
            .await
            .expect("find user-specific group")
            .expect("user-specific group exists");
        assert!(
            store
                .user_in_group(&usag.authz_id, &user.authz_id)
                .await
                .expect("member in own user-specific group"),
            "assertion failed: {}",
            stringify!(store.user_in_group(&usag.authz_id, &user.authz_id).await)
        );
        let users_members = store
            .list_group_members(&org.id, &users_group.authz_id)
            .await
            .expect("list users group members");
        assert_eq!(
            users_members.users,
            Vec::<std::string::String>::new(),
            "equality assertion failed: {} vs {}",
            stringify!(users_members.users),
            stringify!(Vec::new())
        );
        assert_eq!(
            users_members.groups,
            vec![user.id.clone()],
            "equality assertion failed: {} vs {}",
            stringify!(users_members.groups),
            stringify!(vec![user.id.clone()])
        );
        assert_eq!(
            store.list_org_users(&org.id).await.expect("list org users"),
            vec![user.clone()],
            "equality assertion failed: {} vs {}",
            stringify!(store.list_org_users(&org.id).await),
            stringify!(vec![user.clone()])
        );
        assert!(
            store
                .list_user_orgs(&user.id)
                .await
                .expect("list user orgs")
                .contains(org),
            "assertion failed: {}",
            stringify!(store.list_user_orgs(&user.id).await.contains(org))
        );
        let read_ace = store
            .get_acl_entries(&user.authz_id)
            .await
            .expect("member ACL")
            .into_iter()
            .find(|entry| entry.permission == Permission::Read)
            .expect("read ACE");
        assert!(
            read_ace.groups.contains(&format!("::{read_group}")),
            "assertion failed: {}",
            stringify!(read_ace.groups.contains(&format!("::{read_group}")))
        );

        assert!(
            !store
                .is_org_admin_for_user(&user.authz_id, &user.id)
                .await
                .expect("not an org admin"),
            "assertion failed: {}",
            stringify!(!store.is_org_admin_for_user(&user.authz_id, &user.id).await)
        );
        store
            .add_group_member(&admins_group.authz_id, &user.authz_id)
            .await
            .expect("add member to admins");
        assert!(
            store
                .is_org_admin_for_user(&user.authz_id, &user.id)
                .await
                .expect("org admin"),
            "assertion failed: {}",
            stringify!(store.is_org_admin_for_user(&user.authz_id, &user.id).await)
        );
        assert!(
            matches!(
                store
                    .remove_user_from_org(&org.id, &user.id, &user.username)
                    .await,
                Err(StoreError::Forbidden(_))
            ),
            "assertion failed: {}",
            stringify!(matches!(
                store
                    .remove_user_from_org(&org.id, &user.id, &user.username)
                    .await,
                Err(StoreError::Forbidden(_))
            ))
        );
        store
            .remove_group_member(&admins_group.authz_id, &user.authz_id)
            .await
            .expect("remove member from admins");

        // Unrelated ACL entries survive org removal.
        store
            .set_acl(
                &user.authz_id,
                Permission::Update,
                Some(&other.authz_id),
                None,
            )
            .await
            .expect("grant unrelated update ACE");
        store
            .remove_user_from_org(&org.id, &user.id, &user.username)
            .await
            .expect("remove member from org");
        assert!(
            !store
                .is_user_in_org(&org.id, &user.id)
                .await
                .expect("member left org"),
            "assertion failed: {}",
            stringify!(!store.is_user_in_org(&org.id, &user.id).await)
        );
        assert!(
            !store
                .user_in_group(&users_group.authz_id, &user.authz_id)
                .await
                .expect("member left users group"),
            "assertion failed: {}",
            stringify!(
                !store
                    .user_in_group(&users_group.authz_id, &user.authz_id)
                    .await
            )
        );
        assert!(
            store
                .find_group(&org.id, &user.id)
                .await
                .expect("find removed user-specific group")
                .is_none(),
            "assertion failed: {}",
            stringify!(store.find_group(&org.id, &user.id).await.is_none())
        );
        assert_eq!(
            store
                .list_group_members(&org.id, &users_group.authz_id)
                .await
                .expect("list users group after removal")
                .groups,
            Vec::<std::string::String>::new(),
            "equality assertion failed: {} vs {}",
            stringify!(
                store
                    .list_group_members(&org.id, &users_group.authz_id)
                    .await
                    .groups
            ),
            stringify!(Vec::new())
        );
        let after_removal = store
            .get_acl_entries(&user.authz_id)
            .await
            .expect("member ACL after removal");
        assert!(
            !after_removal
                .iter()
                .find(|entry| entry.permission == Permission::Read)
                .expect("read ACE after removal")
                .groups
                .contains(&format!("::{read_group}")),
            "assertion failed: {}",
            stringify!(!after_removal
                .iter()
                .find(|entry| entry.permission == Permission::Read)
                .groups
                .contains(&format!("::{read_group}")))
        );
        let update_users = &after_removal
            .iter()
            .find(|entry| entry.permission == Permission::Update)
            .expect("update ACE after removal")
            .users;
        // The user's own ACE survives removal; the unrelated grant is kept too.
        assert!(
            update_users.contains(&user.username),
            "assertion failed: {}",
            stringify!(update_users.contains(&user.username))
        );
        assert!(
            update_users.contains(&other.username),
            "assertion failed: {}",
            stringify!(update_users.contains(&other.username))
        );

        // Invitations: accept associates and consumes.
        let invite = store
            .create_invitation(&org.id, &other.id, &user.id)
            .await
            .expect("create invitation");
        assert_eq!(
            store
                .find_invitation(&invite.id)
                .await
                .expect("find invite"),
            Some(invite.clone()),
            "equality assertion failed: {} vs {}",
            stringify!(store.find_invitation(&invite.id).await),
            stringify!(Some(invite.clone()))
        );
        assert_eq!(
            store
                .list_org_invitations(&org.id)
                .await
                .expect("list org invitations"),
            vec![invite.clone()],
            "equality assertion failed: {} vs {}",
            stringify!(store.list_org_invitations(&org.id).await),
            stringify!(vec![invite.clone()])
        );
        assert_eq!(
            store
                .list_user_invitations(&other.id)
                .await
                .expect("list user invitations"),
            vec![invite.clone()],
            "equality assertion failed: {} vs {}",
            stringify!(store.list_user_invitations(&other.id).await),
            stringify!(vec![invite.clone()])
        );
        assert_eq!(
            store
                .count_user_invitations(&other.id)
                .await
                .expect("count invitations"),
            1,
            "equality assertion failed: {} vs {}",
            stringify!(store.count_user_invitations(&other.id).await),
            stringify!(1)
        );
        assert_eq!(
            store
                .accept_invitation(&invite.id)
                .await
                .expect("accept invitation"),
            invite,
            "equality assertion failed: {} vs {}",
            stringify!(store.accept_invitation(&invite.id).await),
            stringify!(invite)
        );
        assert!(
            store
                .is_user_in_org(&org.id, &other.id)
                .await
                .expect("invitee associated"),
            "assertion failed: {}",
            stringify!(store.is_user_in_org(&org.id, &other.id).await)
        );
        assert!(
            store
                .user_in_group(&users_group.authz_id, &other.authz_id)
                .await
                .expect("invitee in users group"),
            "assertion failed: {}",
            stringify!(
                store
                    .user_in_group(&users_group.authz_id, &other.authz_id)
                    .await
            )
        );
        assert!(
            store
                .find_group(&org.id, &other.id)
                .await
                .expect("find invitee user-specific group")
                .is_some(),
            "assertion failed: {}",
            stringify!(store.find_group(&org.id, &other.id).await.is_some())
        );
        assert_eq!(
            store
                .list_group_members(&org.id, &users_group.authz_id)
                .await
                .expect("list users group after invite")
                .groups,
            vec![other.id.clone()],
            "equality assertion failed: {} vs {}",
            stringify!(
                store
                    .list_group_members(&org.id, &users_group.authz_id)
                    .await
                    .groups
            ),
            stringify!(vec![other.id.clone()])
        );
        assert_eq!(
            store
                .count_user_invitations(&other.id)
                .await
                .expect("invitation consumed"),
            0,
            "equality assertion failed: {} vs {}",
            stringify!(store.count_user_invitations(&other.id).await),
            stringify!(0)
        );
        assert!(
            !store
                .users_share_org(&user.id, &other.id)
                .await
                .expect("removed member no longer shares the org"),
            "assertion failed: {}",
            stringify!(!store.users_share_org(&user.id, &other.id).await)
        );

        // Reject leaves no association.
        let rejected = store
            .create_invitation(&org.id, &third.id, &user.id)
            .await
            .expect("create rejected invitation");
        assert_eq!(
            store
                .reject_invitation(&rejected.id)
                .await
                .expect("reject invitation"),
            rejected,
            "equality assertion failed: {} vs {}",
            stringify!(store.reject_invitation(&rejected.id).await),
            stringify!(rejected)
        );
        assert!(
            !store
                .is_user_in_org(&org.id, &third.id)
                .await
                .expect("rejected user not associated"),
            "assertion failed: {}",
            stringify!(!store.is_user_in_org(&org.id, &third.id).await)
        );
        assert!(
            store
                .find_invitation(&rejected.id)
                .await
                .expect("rejected invitation consumed")
                .is_none(),
            "assertion failed: {}",
            stringify!(store.find_invitation(&rejected.id).await.is_none())
        );

        // Explicit delete and missing-invitation errors.
        let deleted = store
            .create_invitation(&org.id, &third.id, &user.id)
            .await
            .expect("create deletable invitation");
        store
            .delete_invitation(&deleted.id)
            .await
            .expect("delete invitation");
        assert!(
            store
                .find_invitation(&deleted.id)
                .await
                .expect("deleted invitation")
                .is_none(),
            "assertion failed: {}",
            stringify!(store.find_invitation(&deleted.id).await.is_none())
        );
        assert!(
            matches!(
                store.delete_invitation(&deleted.id).await,
                Err(StoreError::NotFound(_))
            ),
            "assertion failed: {}",
            stringify!(matches!(
                store.delete_invitation(&deleted.id).await,
                Err(StoreError::NotFound(_))
            ))
        );

        // Direct association helper also grants the read ACE.
        let direct = create_user(store.as_ref(), "direct-member").await;
        store
            .associate_user_org(&org.id, &direct.id)
            .await
            .expect("associate user directly");
        assert!(
            store
                .is_user_in_org(&org.id, &direct.id)
                .await
                .expect("direct association"),
            "assertion failed: {}",
            stringify!(store.is_user_in_org(&org.id, &direct.id).await)
        );
        assert!(
            store
                .get_acl_entries(&direct.authz_id)
                .await
                .expect("direct member ACL")
                .iter()
                .find(|entry| entry.permission == Permission::Read)
                .expect("direct read ACE")
                .groups
                .contains(&format!("::{read_group}")),
            "assertion failed: {}",
            stringify!(store
                .get_acl_entries(&direct.authz_id)
                .await
                .iter()
                .find(|entry| entry.permission == Permission::Read)
                .groups
                .contains(&format!("::{read_group}")))
        );

        cleanup_org(store.as_ref(), &org.id).await;
        for username in [
            &user.username,
            &other.username,
            &third.username,
            &direct.username,
        ] {
            store
                .delete_user(username)
                .await
                .expect("delete matrix member");
        }
        vec![read_group]
    }

    pub(crate) async fn oauth_atomicity(store: &Arc<dyn MetadataStore>) -> Vec<String> {
        let owner = create_user(store.as_ref(), "oauth-atomic-owner").await;
        let app = store
            .create_oauth_application(
                &unique("oauth-atomic-app"),
                "https://example.test/oauth/callback",
                "read",
                Confidential::No,
            )
            .await
            .expect("create oauth app");

        // Authorization code: exactly one of eight concurrent consumes wins.
        let grant = store
            .create_oauth_access_grant(
                &owner.id,
                app.id,
                "https://example.test/oauth/callback",
                "read",
                300,
            )
            .await
            .expect("create grant");
        let mut handles = Vec::new();
        for _ in 0..8 {
            let store = Arc::clone(store);
            let code = grant.token.clone();
            handles.push(tokio::spawn(async move {
                store
                    .consume_oauth_access_grant(&code)
                    .await
                    .expect("consume grant")
                    .is_some()
            }));
        }
        let mut winners = 0;
        for handle in handles {
            if handle.await.expect("join consume") {
                winners += 1;
            }
        }
        assert_eq!(winners, 1, "a code must be exchangeable exactly once");

        // Refresh token: exactly one rotation wins and leaves exactly one
        // active token for the owner.
        let token = store
            .create_oauth_access_token(&owner.id, app.id, "read", Some(300), RefreshToken::Include)
            .await
            .expect("create token");
        let refresh = token.refresh_token.clone().expect("refresh token");
        let mut handles = Vec::new();
        for _ in 0..8 {
            let store = Arc::clone(store);
            let refresh = refresh.clone();
            handles.push(tokio::spawn(async move {
                store
                    .rotate_oauth_access_token(&refresh, Some(300))
                    .await
                    .expect("rotate token")
                    .is_some()
            }));
        }
        let mut rotations = 0;
        for handle in handles {
            if handle.await.expect("join rotate") {
                rotations += 1;
            }
        }
        assert_eq!(rotations, 1, "a refresh token must rotate exactly once");
        let active = store
            .list_oauth_access_tokens_for_owner(&owner.id)
            .await
            .expect("active tokens");
        assert_eq!(active.len(), 1, "{active:?}");
        assert_ne!(
            active[0].token,
            token.token,
            "inequality assertion failed: {} vs {}",
            stringify!(active[0].token),
            stringify!(token.token)
        );
        Vec::new()
    }

    pub(crate) async fn oauth(store: &Arc<dyn MetadataStore>) -> Vec<String> {
        let owner = create_user(store.as_ref(), "oauth-owner").await;
        let app_name = unique("oauth-app");
        let app = store
            .create_oauth_application(
                &app_name,
                "https://example.test/oauth/callback",
                "read profile",
                Confidential::No,
            )
            .await
            .expect("create oauth application");
        assert!(
            !app.confidential,
            "assertion failed: {}",
            stringify!(!app.confidential)
        );
        assert_ne!(
            app.uid,
            "",
            "inequality assertion failed: {} vs {}",
            stringify!(app.uid),
            stringify!("")
        );
        assert_ne!(
            app.secret,
            "",
            "inequality assertion failed: {} vs {}",
            stringify!(app.secret),
            stringify!("")
        );
        assert_eq!(
            store
                .find_oauth_application(app.id)
                .await
                .expect("find oauth application")
                .as_ref(),
            Some(&app),
            "equality assertion failed: {} vs {}",
            stringify!(store.find_oauth_application(app.id).await.as_ref()),
            stringify!(Some(&app))
        );
        assert_eq!(
            store
                .find_oauth_application_by_uid(&app.uid)
                .await
                .expect("find oauth application by uid")
                .as_ref(),
            Some(&app),
            "equality assertion failed: {} vs {}",
            stringify!(store.find_oauth_application_by_uid(&app.uid).await.as_ref()),
            stringify!(Some(&app))
        );
        assert!(
            store
                .list_oauth_applications()
                .await
                .expect("list oauth applications")
                .contains(&app),
            "assertion failed: {}",
            stringify!(store.list_oauth_applications().await.contains(&app))
        );

        let updated = store
            .update_oauth_application(
                app.id,
                Some(&format!("{app_name}-renamed")),
                Some("https://example.test/oauth/renamed"),
            )
            .await
            .expect("update oauth application");
        assert_eq!(
            updated.name,
            format!("{app_name}-renamed"),
            "equality assertion failed: {} vs {}",
            stringify!(updated.name),
            stringify!(format!("{app_name}-renamed"))
        );
        assert_eq!(
            updated.redirect_uri,
            "https://example.test/oauth/renamed",
            "equality assertion failed: {} vs {}",
            stringify!(updated.redirect_uri),
            stringify!("https://example.test/oauth/renamed")
        );
        assert_eq!(
            updated.uid,
            app.uid,
            "equality assertion failed: {} vs {}",
            stringify!(updated.uid),
            stringify!(app.uid)
        );
        assert_eq!(
            updated.secret,
            app.secret,
            "equality assertion failed: {} vs {}",
            stringify!(updated.secret),
            stringify!(app.secret)
        );

        let grant = store
            .create_oauth_access_grant(
                &owner.id,
                app.id,
                "https://example.test/oauth/callback",
                "read",
                600,
            )
            .await
            .expect("create oauth grant");
        assert_eq!(
            grant.resource_owner_id,
            owner.id,
            "equality assertion failed: {} vs {}",
            stringify!(grant.resource_owner_id),
            stringify!(owner.id)
        );
        assert_eq!(
            grant.application_id,
            app.id,
            "equality assertion failed: {} vs {}",
            stringify!(grant.application_id),
            stringify!(app.id)
        );
        assert_eq!(
            grant.expires_in,
            600,
            "equality assertion failed: {} vs {}",
            stringify!(grant.expires_in),
            stringify!(600)
        );
        assert_eq!(
            grant.scopes,
            "read",
            "equality assertion failed: {} vs {}",
            stringify!(grant.scopes),
            stringify!("read")
        );
        assert!(
            grant.revoked_at.is_none(),
            "assertion failed: {}",
            stringify!(grant.revoked_at.is_none())
        );
        assert_eq!(
            store
                .find_oauth_access_grant(&grant.token)
                .await
                .expect("find oauth grant")
                .as_ref(),
            Some(&grant),
            "equality assertion failed: {} vs {}",
            stringify!(store.find_oauth_access_grant(&grant.token).await.as_ref()),
            stringify!(Some(&grant))
        );
        store
            .revoke_oauth_access_grant(&grant.token)
            .await
            .expect("revoke oauth grant");
        assert!(
            store
                .find_oauth_access_grant(&grant.token)
                .await
                .expect("find revoked grant")
                .expect("grant still exists")
                .revoked_at
                .is_some(),
            "assertion failed: {}",
            stringify!(store
                .find_oauth_access_grant(&grant.token)
                .await
                .revoked_at
                .is_some())
        );

        let token = store
            .create_oauth_access_token(&owner.id, app.id, "read", Some(3600), RefreshToken::Include)
            .await
            .expect("create oauth token");
        assert_eq!(
            token.resource_owner_id.as_deref(),
            Some(owner.id.as_str()),
            "equality assertion failed: {} vs {}",
            stringify!(token.resource_owner_id.as_deref()),
            stringify!(Some(owner.id.as_str()))
        );
        assert_eq!(
            token.application_id,
            Some(app.id),
            "equality assertion failed: {} vs {}",
            stringify!(token.application_id),
            stringify!(Some(app.id))
        );
        assert_eq!(
            token.expires_in,
            Some(3600),
            "equality assertion failed: {} vs {}",
            stringify!(token.expires_in),
            stringify!(Some(3600))
        );
        assert_eq!(
            token.scopes,
            "read",
            "equality assertion failed: {} vs {}",
            stringify!(token.scopes),
            stringify!("read")
        );
        assert!(
            token.revoked_at.is_none(),
            "assertion failed: {}",
            stringify!(token.revoked_at.is_none())
        );
        let refresh = token.refresh_token.clone().expect("refresh token");
        assert_eq!(
            store
                .find_oauth_access_token(&token.token)
                .await
                .expect("find oauth token")
                .as_ref(),
            Some(&token),
            "equality assertion failed: {} vs {}",
            stringify!(store.find_oauth_access_token(&token.token).await.as_ref()),
            stringify!(Some(&token))
        );
        assert_eq!(
            store
                .find_oauth_access_token_by_refresh(&refresh)
                .await
                .expect("find oauth token by refresh")
                .as_ref(),
            Some(&token),
            "equality assertion failed: {} vs {}",
            stringify!(store
                .find_oauth_access_token_by_refresh(&refresh)
                .await
                .as_ref()),
            stringify!(Some(&token))
        );
        store
            .revoke_oauth_access_token(&token.token)
            .await
            .expect("revoke oauth token");
        assert!(
            store
                .find_oauth_access_token(&token.token)
                .await
                .expect("find revoked oauth token")
                .expect("token still exists")
                .revoked_at
                .is_some(),
            "assertion failed: {}",
            stringify!(store
                .find_oauth_access_token(&token.token)
                .await
                .revoked_at
                .is_some())
        );
        // Revoking the access token also invalidates the refresh token of the
        // same grant, so it cannot be rotated into a fresh pair.
        assert!(
            store
                .find_oauth_access_token_by_refresh(&refresh)
                .await
                .expect("find revoked refresh token")
                .is_none(),
            "assertion failed: {}",
            stringify!(store
                .find_oauth_access_token_by_refresh(&refresh)
                .await
                .is_none())
        );
        assert!(
            store
                .rotate_oauth_access_token(&refresh, Some(3600))
                .await
                .expect("rotate revoked refresh token")
                .is_none(),
            "assertion failed: {}",
            stringify!(store
                .rotate_oauth_access_token(&refresh, Some(3600))
                .await
                .is_none())
        );

        let second = store
            .create_oauth_access_token(&owner.id, app.id, "read", None, RefreshToken::Omit)
            .await
            .expect("create token without refresh");
        assert!(
            second.refresh_token.is_none(),
            "assertion failed: {}",
            stringify!(second.refresh_token.is_none())
        );
        assert!(
            second.expires_in.is_none(),
            "assertion failed: {}",
            stringify!(second.expires_in.is_none())
        );

        // Revoking by refresh token still marks the row.
        let third = store
            .create_oauth_access_token(&owner.id, app.id, "read", Some(3600), RefreshToken::Include)
            .await
            .expect("create token for refresh revocation");
        let third_refresh = third.refresh_token.clone().expect("refresh token");
        store
            .revoke_oauth_access_token_by_refresh(&third_refresh)
            .await
            .expect("revoke token by refresh");
        assert!(
            store
                .find_oauth_access_token_by_refresh(&third_refresh)
                .await
                .expect("find token revoked by refresh")
                .expect("token still exists")
                .revoked_at
                .is_some(),
            "assertion failed: {}",
            stringify!(store
                .find_oauth_access_token_by_refresh(&third_refresh)
                .await
                .revoked_at
                .is_some())
        );

        // Browser sessions.
        let session = store
            .create_id_session(&owner.username)
            .await
            .expect("create id session");
        assert_eq!(
            store.find_id_session(&session).await.expect("find session"),
            Some(owner.username.clone()),
            "equality assertion failed: {} vs {}",
            stringify!(store.find_id_session(&session).await),
            stringify!(Some(owner.username.clone()))
        );
        store
            .delete_id_session(&session)
            .await
            .expect("delete id session");
        assert!(
            store
                .find_id_session(&session)
                .await
                .expect("deleted session")
                .is_none(),
            "assertion failed: {}",
            stringify!(store.find_id_session(&session).await.is_none())
        );

        // Password resets are single-use; concurrent consumers cannot both win.
        let reset = store
            .create_password_reset_token(&owner.username)
            .await
            .expect("create password reset token");
        assert_eq!(
            store
                .find_password_reset_token(&reset, 3600)
                .await
                .expect("find password reset token"),
            Some(owner.username.clone()),
            "equality assertion failed: {} vs {}",
            stringify!(store.find_password_reset_token(&reset, 3600).await),
            stringify!(Some(owner.username.clone()))
        );
        assert_eq!(
            store
                .consume_password_reset_token(&reset, 3600)
                .await
                .expect("consume password reset token"),
            Some(owner.username.clone()),
            "equality assertion failed: {} vs {}",
            stringify!(store.consume_password_reset_token(&reset, 3600).await),
            stringify!(Some(owner.username.clone()))
        );
        assert_eq!(
            store
                .consume_password_reset_token(&reset, 3600)
                .await
                .expect("consume password reset token twice"),
            None,
            "equality assertion failed: {} vs {}",
            stringify!(store.consume_password_reset_token(&reset, 3600).await),
            stringify!(None)
        );

        let concurrent = store
            .create_password_reset_token(&owner.username)
            .await
            .expect("create concurrent reset token");
        let results = run_concurrently(8, {
            let store = Arc::clone(store);
            let token = concurrent.clone();
            move |_| {
                let store = Arc::clone(&store);
                let token = token.clone();
                async move { store.consume_password_reset_token(&token, 3600).await }
            }
        })
        .await;
        let winners = results
            .into_iter()
            .filter_map(|result| result.expect("concurrent reset consumer"))
            .count();
        assert_eq!(winners, 1, "exactly one reset consumer must win");

        // Deleting the application cascades grants and tokens.
        store
            .delete_oauth_application(app.id)
            .await
            .expect("delete oauth application");
        assert!(
            store
                .find_oauth_application(app.id)
                .await
                .expect("find deleted application")
                .is_none(),
            "assertion failed: {}",
            stringify!(store.find_oauth_application(app.id).await.is_none())
        );
        assert!(
            store
                .find_oauth_access_grant(&grant.token)
                .await
                .expect("deleted application grant")
                .is_none(),
            "assertion failed: {}",
            stringify!(store.find_oauth_access_grant(&grant.token).await.is_none())
        );
        assert!(
            store
                .find_oauth_access_token(&token.token)
                .await
                .expect("deleted application token")
                .is_none(),
            "assertion failed: {}",
            stringify!(store.find_oauth_access_token(&token.token).await.is_none())
        );
        assert!(
            store
                .find_oauth_access_token(&second.token)
                .await
                .expect("deleted application second token")
                .is_none(),
            "assertion failed: {}",
            stringify!(store.find_oauth_access_token(&second.token).await.is_none())
        );

        store
            .delete_user(&owner.username)
            .await
            .expect("delete oauth owner");
        Vec::new()
    }

    pub(crate) async fn kv_secrets(store: &Arc<dyn MetadataStore>) -> Vec<String> {
        // The maintenance flag is global to the database. Serialize the test
        // inside this binary; separate processes must not run their
        // maintenance assertions against the same database concurrently.
        static MAINTENANCE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let _maintenance_lock = MAINTENANCE_LOCK.lock().await;

        let key = unique("matrix:kv");
        assert_eq!(
            store.get_kv(&key).await.expect("missing kv"),
            None,
            "equality assertion failed: {} vs {}",
            stringify!(store.get_kv(&key).await),
            stringify!(None)
        );
        store.set_kv(&key, "one").await.expect("set kv");
        assert_eq!(
            store.get_kv(&key).await.expect("get kv"),
            Some("one".into()),
            "equality assertion failed: {} vs {}",
            stringify!(store.get_kv(&key).await),
            stringify!(Some("one".into()))
        );
        store.set_kv(&key, "two").await.expect("overwrite kv");
        assert_eq!(
            store.get_kv(&key).await.expect("get updated kv"),
            Some("two".into()),
            "equality assertion failed: {} vs {}",
            stringify!(store.get_kv(&key).await),
            stringify!(Some("two".into()))
        );
        assert!(
            store.remove_kv(&key).await.expect("remove kv"),
            "assertion failed: {}",
            stringify!(store.remove_kv(&key).await)
        );
        assert!(
            !store.remove_kv(&key).await.expect("remove missing kv"),
            "assertion failed: {}",
            stringify!(!store.remove_kv(&key).await)
        );

        let maintenance_was = store
            .maintenance_enabled()
            .await
            .expect("read maintenance flag");
        // Run the toggled assertions in a child task so the parent can restore
        // the flag before propagating a panic. If the toggle fails before it
        // takes effect, restoring the original value is harmless.
        let maintenance_store = Arc::clone(store);
        let toggled = tokio::spawn(async move {
            maintenance_store
                .set_maintenance_enabled(MaintenanceMode::from(!maintenance_was))
                .await
                .expect("toggle maintenance");
            assert_eq!(
                maintenance_store
                    .maintenance_enabled()
                    .await
                    .expect("read toggled maintenance"),
                !maintenance_was,
                "equality assertion failed: {} vs {}",
                stringify!(maintenance_store.maintenance_enabled().await),
                stringify!(!maintenance_was)
            );
        })
        .await;
        store
            .set_maintenance_enabled(MaintenanceMode::from(maintenance_was))
            .await
            .expect("restore maintenance flag");
        match toggled {
            Ok(()) => {}
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            Err(error) => panic!("maintenance worker failed: {error}"),
        }
        assert_eq!(
            store
                .maintenance_enabled()
                .await
                .expect("read restored maintenance"),
            maintenance_was,
            "maintenance flag must be restored"
        );

        let group = "matrix-secrets";
        let name = unique("secret");
        assert_eq!(
            store
                .get_secret(group, &name)
                .await
                .expect("missing secret"),
            None,
            "equality assertion failed: {} vs {}",
            stringify!(store.get_secret(group, &name).await),
            stringify!(None)
        );
        store
            .set_secret(group, &name, "s3cr3t")
            .await
            .expect("set secret");
        assert_eq!(
            store.get_secret(group, &name).await.expect("get secret"),
            Some("s3cr3t".into()),
            "equality assertion failed: {} vs {}",
            stringify!(store.get_secret(group, &name).await),
            stringify!(Some("s3cr3t".into()))
        );
        store
            .set_secret(group, &name, "rotated")
            .await
            .expect("rotate secret");
        assert_eq!(
            store
                .get_secret(group, &name)
                .await
                .expect("get rotated secret"),
            Some("rotated".into()),
            "equality assertion failed: {} vs {}",
            stringify!(store.get_secret(group, &name).await),
            stringify!(Some("rotated".into()))
        );
        store
            .remove_secret(group, &name)
            .await
            .expect("remove secret");
        assert!(
            matches!(
                store.remove_secret(group, &name).await,
                Err(StoreError::NotFound(_))
            ),
            "assertion failed: {}",
            stringify!(matches!(
                store.remove_secret(group, &name).await,
                Err(StoreError::NotFound(_))
            ))
        );
        assert!(
            matches!(
                store.set_secret("bad group", &name, "x").await,
                Err(StoreError::Invalid(_))
            ),
            "assertion failed: {}",
            stringify!(matches!(
                store.set_secret("bad group", &name, "x").await,
                Err(StoreError::Invalid(_))
            ))
        );
        assert!(
            matches!(
                store.set_secret(group, &name, "").await,
                Err(StoreError::Invalid(_))
            ),
            "assertion failed: {}",
            stringify!(matches!(
                store.set_secret(group, &name, "").await,
                Err(StoreError::Invalid(_))
            ))
        );

        let absent = unique("bootstrap");
        assert_eq!(
            store
                .set_secret_if_absent(group, &absent, "first")
                .await
                .expect("first bootstrap"),
            "first",
            "equality assertion failed: {} vs {}",
            stringify!(store.set_secret_if_absent(group, &absent, "first").await),
            stringify!("first")
        );
        assert_eq!(
            store
                .set_secret_if_absent(group, &absent, "second")
                .await
                .expect("second bootstrap"),
            "first",
            "equality assertion failed: {} vs {}",
            stringify!(store.set_secret_if_absent(group, &absent, "second").await),
            stringify!("first")
        );
        assert_eq!(
            store
                .get_secret(group, &absent)
                .await
                .expect("bootstrap secret"),
            Some("first".into()),
            "equality assertion failed: {} vs {}",
            stringify!(store.get_secret(group, &absent).await),
            stringify!(Some("first".into()))
        );
        let race_name = format!("{absent}-race");
        let results = run_concurrently(8, {
            let store = Arc::clone(store);
            let race_name = race_name.clone();
            move |index| {
                let store = Arc::clone(&store);
                let race_name = race_name.clone();
                let value = format!("value-{index}");
                async move { store.set_secret_if_absent(group, &race_name, &value).await }
            }
        })
        .await;
        let values: Vec<_> = results
            .into_iter()
            .map(|result| result.expect("concurrent bootstrap insert"))
            .collect();
        assert!(
            values.iter().all(|value| value == &values[0]),
            "concurrent bootstrap must converge: {values:?}"
        );
        assert_eq!(
            store
                .get_secret(group, &race_name)
                .await
                .expect("raced bootstrap secret"),
            Some(values[0].clone()),
            "equality assertion failed: {} vs {}",
            stringify!(store.get_secret(group, &race_name).await),
            stringify!(Some(values[0].clone()))
        );
        store
            .remove_secret(group, &race_name)
            .await
            .expect("remove raced secret");
        store
            .remove_secret(group, &absent)
            .await
            .expect("remove bootstrap secret");
        Vec::new()
    }

    pub(crate) async fn bulk_lookups(store: &Arc<dyn MetadataStore>) -> Vec<String> {
        let fixture = fixture(store.as_ref()).await;
        let org = &fixture.org;
        let creator = &fixture.creator_authz_id;

        let mut node_names = vec![unique("bulk-node"), unique("bulk-node")];
        node_names.sort();
        let mut node_ids = Vec::new();
        for (index, name) in node_names.iter().enumerate() {
            let body = format!(r#"{{"name":"{name}"}}"#);
            let node = store
                .create_node(
                    &org.id,
                    NewNode {
                        name,
                        body: &body,
                        environment: "_default",
                        policy_name: None,
                        policy_group: None,
                        creator_authz_id: creator,
                    },
                )
                .await
                .expect("create node for bulk lookup");
            if index == 0 {
                node_ids.push(node.id);
            }
        }
        assert_eq!(
            store
                .list_node_names(&org.id)
                .await
                .expect("list node names"),
            node_names,
            "equality assertion failed: {} vs {}",
            stringify!(store.list_node_names(&org.id).await),
            stringify!(node_names)
        );
        let nodes = store
            .find_nodes_by_ids(&org.id, &node_ids)
            .await
            .expect("find nodes by id");
        assert_eq!(
            nodes.len(),
            1,
            "equality assertion failed: {} vs {}",
            stringify!(nodes.len()),
            stringify!(1)
        );
        assert_eq!(
            nodes[0].name,
            node_names[0],
            "equality assertion failed: {} vs {}",
            stringify!(nodes[0].name),
            stringify!(node_names[0])
        );
        assert_eq!(
            store
                .find_nodes_by_ids(&org.id, &[])
                .await
                .expect("empty node id lookup"),
            Vec::new(),
            "equality assertion failed: {} vs {}",
            stringify!(store.find_nodes_by_ids(&org.id, &[]).await),
            stringify!(Vec::new())
        );

        let role_name = unique("bulk-role");
        let role_body = format!(r#"{{"name":"{role_name}","run_list":[]}}"#);
        let role = store
            .create_role(&org.id, &role_name, &role_body, creator)
            .await
            .expect("create role for bulk lookup");
        let roles = store
            .find_roles_by_ids(&org.id, std::slice::from_ref(&role.id))
            .await
            .expect("find roles by id");
        assert_eq!(
            roles.len(),
            1,
            "equality assertion failed: {} vs {}",
            stringify!(roles.len()),
            stringify!(1)
        );
        assert_eq!(
            roles[0].name,
            role_name,
            "equality assertion failed: {} vs {}",
            stringify!(roles[0].name),
            stringify!(role_name)
        );
        assert!(
            store
                .list_role_names(&org.id)
                .await
                .expect("list role names")
                .contains(&role_name),
            "assertion failed: {}",
            stringify!(store.list_role_names(&org.id).await.contains(&role_name))
        );

        let environment_name = unique("bulk-env");
        let environment_body = format!(r#"{{"name":"{environment_name}"}}"#);
        let environment = store
            .create_environment(&org.id, &environment_name, &environment_body, creator)
            .await
            .expect("create environment for bulk lookup");
        let environments = store
            .find_environments_by_ids(&org.id, std::slice::from_ref(&environment.id))
            .await
            .expect("find environments by id");
        assert_eq!(
            environments.len(),
            1,
            "equality assertion failed: {} vs {}",
            stringify!(environments.len()),
            stringify!(1)
        );
        assert_eq!(
            environments[0].name,
            environment_name,
            "equality assertion failed: {} vs {}",
            stringify!(environments[0].name),
            stringify!(environment_name)
        );
        assert!(
            store
                .list_environment_names(&org.id)
                .await
                .expect("list environment names")
                .contains(&environment_name),
            "assertion failed: {}",
            stringify!(store
                .list_environment_names(&org.id)
                .await
                .contains(&environment_name))
        );

        let data_bag_name = unique("bulk-bag");
        store
            .create_data_bag(&org.id, &data_bag_name, creator)
            .await
            .expect("create data bag for bulk lookup");
        let item_name = unique("bulk-item");
        let item = store
            .create_data_bag_item(&org.id, &data_bag_name, &item_name, "{\"value\":1}")
            .await
            .expect("create data bag item for bulk lookup");
        let items = store
            .find_data_bag_items_by_ids(&org.id, &data_bag_name, std::slice::from_ref(&item.id))
            .await
            .expect("find data bag items by id");
        assert_eq!(
            items.len(),
            1,
            "equality assertion failed: {} vs {}",
            stringify!(items.len()),
            stringify!(1)
        );
        assert_eq!(
            items[0].item_name,
            item_name,
            "equality assertion failed: {} vs {}",
            stringify!(items[0].item_name),
            stringify!(item_name)
        );
        assert!(
            store
                .list_data_bag_names(&org.id)
                .await
                .expect("list data bag names")
                .contains(&data_bag_name),
            "assertion failed: {}",
            stringify!(store
                .list_data_bag_names(&org.id)
                .await
                .contains(&data_bag_name))
        );

        let client_name = unique("bulk-client");
        let client = store
            .create_client(&org.id, &client_name, Validator::No, Admin::No)
            .await
            .expect("create client for bulk lookup");
        let clients = store
            .find_clients_by_ids(&org.id, std::slice::from_ref(&client.id))
            .await
            .expect("find clients by id");
        assert_eq!(
            clients.len(),
            1,
            "equality assertion failed: {} vs {}",
            stringify!(clients.len()),
            stringify!(1)
        );
        assert_eq!(
            clients[0].name,
            client_name,
            "equality assertion failed: {} vs {}",
            stringify!(clients[0].name),
            stringify!(client_name)
        );

        let policy_name = unique("bulk-policy");
        let policy_body =
            format!(r#"{{"name":"{policy_name}","revision_id":"1.0.0","run_list":[]}}"#);
        let policy = store
            .create_policy_revision(&org.id, &policy_name, "1.0.0", &policy_body, creator)
            .await
            .expect("create policy for bulk lookup");
        assert!(
            store
                .list_policy_revision_refs(&org.id)
                .await
                .expect("list policy revision refs")
                .contains(&(policy.name.clone(), policy.revision_id.clone())),
            "assertion failed: {}",
            stringify!(store
                .list_policy_revision_refs(&org.id)
                .await
                .contains(&(policy.name.clone(), policy.revision_id.clone())))
        );

        let checksums = vec![checksum(), checksum()];
        let (sandbox_id, _) = store
            .create_sandbox(&org.id, &checksums)
            .await
            .expect("create sandbox for checksum lookup");
        store
            .commit_sandbox(&org.id, &sandbox_id)
            .await
            .expect("commit sandbox for checksum lookup");
        assert_eq!(
            store
                .existing_checksums(
                    &org.id,
                    &[checksums[0].clone(), "missing-checksum".to_string()]
                )
                .await
                .expect("existing checksums"),
            vec![checksums[0].clone()],
            "equality assertion failed: {} vs {}",
            stringify!(
                store
                    .existing_checksums(
                        &org.id,
                        &[checksums[0].clone(), "missing-checksum".to_string()]
                    )
                    .await
            ),
            stringify!(vec![checksums[0].clone()])
        );
        assert_eq!(
            store
                .existing_checksums(&org.id, &[])
                .await
                .expect("empty checksum lookup"),
            Vec::<std::string::String>::new(),
            "equality assertion failed: {} vs {}",
            stringify!(store.existing_checksums(&org.id, &[]).await),
            stringify!(Vec::new())
        );

        cleanup_org(store.as_ref(), &org.id).await;
        Vec::new()
    }

    pub(crate) async fn reports(store: &Arc<dyn MetadataStore>) -> Vec<String> {
        let fixture = fixture(store.as_ref()).await;
        let org_id = &fixture.org.id;

        let stored = store
            .store_node_run(
                org_id,
                NewNodeRun {
                    node_name: "web1",
                    run_id: "run-1",
                    status: "success",
                    start_time: Some("2026-10-27T10:00:00.000Z"),
                    end_time: Some("2026-10-27T10:01:00.000Z"),
                    resource_count: 3,
                    updated_resource_count: 2,
                    error_count: 0,
                    report: r#"{"message_type":"run_converge","run_id":"run-1"}"#,
                },
                10,
            )
            .await
            .expect("store report");
        assert_eq!(
            stored.node_name,
            "web1",
            "equality assertion failed: {} vs {}",
            stringify!(stored.node_name),
            stringify!("web1")
        );
        assert_eq!(
            stored.start_time,
            "2026-10-27T10:00:00.000Z",
            "equality assertion failed: {} vs {}",
            stringify!(stored.start_time),
            stringify!("2026-10-27T10:00:00.000Z")
        );
        assert_eq!(
            stored.report,
            r#"{"message_type":"run_converge","run_id":"run-1"}"#,
            "equality assertion failed: {} vs {}",
            stringify!(stored.report),
            stringify!(r#"{"message_type":"run_converge","run_id":"run-1"}"#)
        );

        let retry = store
            .store_node_run(
                org_id,
                NewNodeRun {
                    node_name: "web1",
                    run_id: "run-1",
                    status: "failure",
                    start_time: Some("2026-10-27T10:00:00.000Z"),
                    end_time: Some("2026-10-27T10:02:00.000Z"),
                    resource_count: 3,
                    updated_resource_count: 1,
                    error_count: 1,
                    report: r#"{"message_type":"run_converge","run_id":"retry"}"#,
                },
                10,
            )
            .await
            .expect("retry report");
        assert_eq!(
            retry.id,
            stored.id,
            "equality assertion failed: {} vs {}",
            stringify!(retry.id),
            stringify!(stored.id)
        );
        assert_eq!(
            retry.status,
            "failure",
            "equality assertion failed: {} vs {}",
            stringify!(retry.status),
            stringify!("failure")
        );

        let failures = store
            .list_node_runs(
                org_id,
                &NodeRunFilter {
                    node_name: Some("web1".into()),
                    status: None,
                    since: None,
                    failures_only: true,
                    limit: 10,
                },
            )
            .await
            .expect("list failures");
        assert_eq!(
            failures.len(),
            1,
            "equality assertion failed: {} vs {}",
            stringify!(failures.len()),
            stringify!(1)
        );
        assert_eq!(
            failures[0].run_id,
            "run-1",
            "equality assertion failed: {} vs {}",
            stringify!(failures[0].run_id),
            stringify!("run-1")
        );

        let since = store
            .list_node_runs(
                org_id,
                &NodeRunFilter {
                    node_name: None,
                    status: None,
                    since: Some("2026-10-27T09:30:00.000Z".into()),
                    failures_only: false,
                    limit: 10,
                },
            )
            .await
            .expect("list since");
        assert_eq!(
            since.len(),
            1,
            "equality assertion failed: {} vs {}",
            stringify!(since.len()),
            stringify!(1)
        );

        assert_eq!(
            store
                .find_node_run(org_id, "web1", "run-1")
                .await
                .expect("find report")
                .map(|run| run.id),
            Some(stored.id.clone()),
            "equality assertion failed: {} vs {}",
            stringify!(store
                .find_node_run(org_id, "web1", "run-1")
                .await
                .map(|run| run.id)),
            stringify!(Some(stored.id.clone()))
        );
        assert_eq!(
            store
                .latest_node_run(org_id, "web1")
                .await
                .expect("latest report")
                .map(|run| run.run_id),
            Some("run-1".to_string()),
            "equality assertion failed: {} vs {}",
            stringify!(store
                .latest_node_run(org_id, "web1")
                .await
                .map(|run| run.run_id)),
            stringify!(Some("run-1".to_string()))
        );

        for (run_id, start) in [
            ("run-2", "2026-10-27T11:00:00.000Z"),
            ("run-3", "2026-10-27T12:00:00.000Z"),
        ] {
            store
                .store_node_run(
                    org_id,
                    NewNodeRun {
                        node_name: "web1",
                        run_id,
                        status: "success",
                        start_time: Some(start),
                        end_time: None,
                        resource_count: 1,
                        updated_resource_count: 1,
                        error_count: 0,
                        report: r#"{"message_type":"run_converge"}"#,
                    },
                    2,
                )
                .await
                .expect("store pruned report");
        }
        let kept = store
            .list_node_runs(
                org_id,
                &NodeRunFilter {
                    node_name: Some("web1".into()),
                    status: None,
                    since: None,
                    failures_only: false,
                    limit: 10,
                },
            )
            .await
            .expect("list kept");
        assert_eq!(
            kept.iter()
                .map(|run| run.run_id.as_str())
                .collect::<Vec<_>>(),
            vec!["run-3", "run-2"],
            "equality assertion failed: {} vs {}",
            stringify!(kept
                .iter()
                .map(|run| run.run_id.as_str())
                .collect::<Vec<_>>()),
            stringify!(vec!["run-3", "run-2"])
        );

        let without_start = store
            .store_node_run(
                org_id,
                NewNodeRun {
                    node_name: "web-none",
                    run_id: "run-none",
                    status: "success",
                    start_time: None,
                    end_time: None,
                    resource_count: 1,
                    updated_resource_count: 1,
                    error_count: 0,
                    report: r#"{"message_type":"run_converge","run_id":"run-none"}"#,
                },
                10,
            )
            .await
            .expect("store report without start time");
        assert!(
            chrono::DateTime::parse_from_rfc3339(&without_start.start_time).is_ok(),
            "assertion failed: {}",
            stringify!(chrono::DateTime::parse_from_rfc3339(&without_start.start_time).is_ok())
        );
        assert!(
            without_start.start_time.ends_with('Z'),
            "assertion failed: {}",
            stringify!(without_start.start_time.ends_with('Z'))
        );
        assert_eq!(
            without_start.start_time.len(),
            24,
            "equality assertion failed: {} vs {}",
            stringify!(without_start.start_time.len()),
            stringify!(24)
        );

        store
            .store_node_run(
                org_id,
                NewNodeRun {
                    node_name: "web-since",
                    run_id: "run-since",
                    status: "success",
                    start_time: Some("2026-10-27T09:00:00.000Z"),
                    end_time: None,
                    resource_count: 1,
                    updated_resource_count: 1,
                    error_count: 0,
                    report: r#"{"message_type":"run_converge","run_id":"run-since"}"#,
                },
                10,
            )
            .await
            .expect("store report for offset since filters");

        for (since, expected_len) in [
            ("2026-10-27T10:00:00+02:00", 1),
            ("2026-10-27T11:01:00+02:00", 0),
        ] {
            let runs = store
                .list_node_runs(
                    org_id,
                    &NodeRunFilter {
                        node_name: Some("web-since".into()),
                        status: None,
                        since: Some(since.into()),
                        failures_only: false,
                        limit: 10,
                    },
                )
                .await
                .expect("list with normalized since");
            assert_eq!(runs.len(), expected_len, "since = {since}");
        }

        let invalid_since = store
            .list_node_runs(
                org_id,
                &NodeRunFilter {
                    node_name: Some("web-since".into()),
                    status: None,
                    since: Some("not-a-timestamp".into()),
                    failures_only: false,
                    limit: 10,
                },
            )
            .await;
        assert!(
            matches!(invalid_since, Err(StoreError::Invalid(_))),
            "assertion failed: {}",
            stringify!(matches!(invalid_since, Err(StoreError::Invalid(_))))
        );

        let other = store
            .create_org(&unique("reports-other"), "Other")
            .await
            .expect("create other org");
        assert_eq!(
            store
                .list_node_runs(
                    &other.id,
                    &NodeRunFilter {
                        node_name: None,
                        status: None,
                        since: None,
                        failures_only: false,
                        limit: 10,
                    },
                )
                .await
                .expect("list other org"),
            Vec::new(),
            "equality assertion failed: {} vs {}",
            stringify!(
                store
                    .list_node_runs(
                        &other.id,
                        &NodeRunFilter {
                            node_name: None,
                            status: None,
                            since: None,
                            failures_only: false,
                            limit: 10,
                        },
                    )
                    .await
            ),
            stringify!(Vec::new())
        );

        cleanup_org(store.as_ref(), &fixture.org.id).await;
        cleanup_org(store.as_ref(), &other.id).await;
        Vec::new()
    }

    pub(crate) async fn checksums(store: &Arc<dyn MetadataStore>) -> Vec<String> {
        let fixture = fixture(store.as_ref()).await;
        let org = &fixture.org;
        let checksums = vec![checksum(), checksum()];

        store
            .ensure_checksums(&org.id, &checksums)
            .await
            .expect("ensure checksums");
        store
            .ensure_checksums(&org.id, &checksums)
            .await
            .expect("ensure checksums is idempotent");

        let mut expected = checksums.clone();
        expected.sort();
        let mut found = store
            .existing_checksums(&org.id, &checksums)
            .await
            .expect("existing checksums");
        found.sort();
        assert_eq!(
            found,
            expected,
            "equality assertion failed: {} vs {}",
            stringify!(found),
            stringify!(expected)
        );

        let other = store
            .create_org(&unique("matrix-other-org"), "Other Organization")
            .await
            .expect("create other org");
        assert!(
            !store
                .checksum_exists(&other.id, &checksums[0])
                .await
                .expect("checksum isolation"),
            "assertion failed: {}",
            stringify!(!store.checksum_exists(&other.id, &checksums[0]).await)
        );

        cleanup_org(store.as_ref(), &org.id).await;
        cleanup_org(store.as_ref(), &other.id).await;
        Vec::new()
    }

    pub(crate) async fn quota_nodes(store: &Arc<dyn MetadataStore>) -> Vec<String> {
        let metrics = Arc::new(Metrics::new());
        store.set_metrics(Arc::clone(&metrics));
        let fixture = fixture(store.as_ref()).await;
        let org = &fixture.org;
        let creator = fixture.creator_authz_id.as_str();
        let mut policy = QuotaPolicy::default();
        policy.set_org(
            &org.id,
            Some(OrgQuotas {
                max_nodes: Some(1),
                ..Default::default()
            }),
        );
        store.set_quotas(policy);

        store
            .create_node(
                &org.id,
                NewNode {
                    name: "web1",
                    body: r#"{"name":"web1","run_list":[]}"#,
                    environment: "_default",
                    policy_name: None,
                    policy_group: None,
                    creator_authz_id: creator,
                },
            )
            .await
            .expect("first node");

        let error = store
            .create_node(
                &org.id,
                NewNode {
                    name: "web2",
                    body: r#"{"name":"web2","run_list":[]}"#,
                    environment: "_default",
                    policy_name: None,
                    policy_group: None,
                    creator_authz_id: creator,
                },
            )
            .await
            .expect_err("second node over the limit");
        assert_eq!(
            error.to_string(),
            "node limit of 1 reached",
            "equality assertion failed: {} vs {}",
            stringify!(error.to_string()),
            stringify!("node limit of 1 reached")
        );
        assert!(
            matches!(
                error,
                StoreError::Quota {
                    kind: QuotaKind::Node,
                    limit: 1
                }
            ),
            "assertion failed: {}",
            stringify!(matches!(
                error,
                StoreError::Quota {
                    kind: QuotaKind::Node,
                    limit: 1
                }
            ))
        );
        let series = metrics.limit_series();
        assert!(
            series.iter().any(|series| {
                series.scope == "quota:node" && series.outcome == "rejected" && series.org == org.id
            }),
            "assertion failed: {}",
            stringify!(series.iter().any(|series| {
                series.scope == "quota:node" && series.outcome == "rejected" && series.org == org.id
            }))
        );

        // Re-upload of the existing row at the ceiling stays a 409.
        let conflict = store
            .create_node(
                &org.id,
                NewNode {
                    name: "web1",
                    body: r#"{"name":"web1","run_list":[]}"#,
                    environment: "_default",
                    policy_name: None,
                    policy_group: None,
                    creator_authz_id: creator,
                },
            )
            .await
            .expect_err("duplicate");
        assert!(matches!(conflict, StoreError::Conflict(_)), "{conflict}");

        store
            .delete_node(&org.id, "web1")
            .await
            .expect("delete frees the slot");
        store
            .create_node(
                &org.id,
                NewNode {
                    name: "web2",
                    body: r#"{"name":"web2","run_list":[]}"#,
                    environment: "_default",
                    policy_name: None,
                    policy_group: None,
                    creator_authz_id: creator,
                },
            )
            .await
            .expect("slot after delete");

        // A different organization without an entry is unlimited.
        let other = {
            let other_fixture = super::fixture(store.as_ref()).await;
            store
                .create_node(
                    &other_fixture.org.id,
                    NewNode {
                        name: "web1",
                        body: r#"{"name":"web1","run_list":[]}"#,
                        environment: "_default",
                        policy_name: None,
                        policy_group: None,
                        creator_authz_id: &other_fixture.creator_authz_id,
                    },
                )
                .await
                .expect("unlimited org");
            other_fixture
        };

        cleanup_org(store.as_ref(), &org.id).await;
        cleanup_org(store.as_ref(), &other.org.id).await;
        Vec::new()
    }

    pub(crate) async fn quota_nodes_concurrent(store: &Arc<dyn MetadataStore>) -> Vec<String> {
        let fixture = fixture(store.as_ref()).await;
        let org = &fixture.org;
        let mut policy = QuotaPolicy::default();
        policy.set_org(
            &org.id,
            Some(OrgQuotas {
                max_nodes: Some(2),
                ..Default::default()
            }),
        );
        store.set_quotas(policy);

        let creator = fixture.creator_authz_id.clone();
        let results = run_concurrently(4, {
            let store = Arc::clone(store);
            let org_id = org.id.clone();
            let creator = creator.clone();
            move |index| {
                let store = Arc::clone(&store);
                let org_id = org_id.clone();
                let creator = creator.clone();
                async move {
                    let name = format!("web{index}");
                    let body = format!(r#"{{"name":"{name}","run_list":[]}}"#);
                    store
                        .create_node(
                            &org_id,
                            NewNode {
                                name: &name,
                                body: &body,
                                environment: "_default",
                                policy_name: None,
                                policy_group: None,
                                creator_authz_id: &creator,
                            },
                        )
                        .await
                        .is_ok()
                }
            }
        })
        .await;
        assert_eq!(results.iter().filter(|ok| **ok).count(), 2, "{results:?}");
        // `count_nodes` is global; parallel matrix tests share a PostgreSQL
        // database, so count this organization's nodes instead.
        assert_eq!(
            store.list_nodes(&org.id).await.expect("list").len(),
            2,
            "equality assertion failed: {} vs {}",
            stringify!(store.list_nodes(&org.id).await.len()),
            stringify!(2)
        );

        cleanup_org(store.as_ref(), &org.id).await;
        Vec::new()
    }

    pub(crate) async fn quota_cookbooks(store: &Arc<dyn MetadataStore>) -> Vec<String> {
        let fixture = fixture(store.as_ref()).await;
        let org = &fixture.org;
        let creator = fixture.creator_authz_id.as_str();
        let cookbook_name = unique("quota-cookbook");
        let artifact_name = unique("quota-artifact");
        let manifest = format!(r#"{{"name":"{cookbook_name}","version":"1.0.0"}}"#);
        let mut policy = QuotaPolicy::default();
        policy.set_org(
            &org.id,
            Some(OrgQuotas {
                max_cookbook_versions: Some(1),
                ..Default::default()
            }),
        );
        store.set_quotas(policy);

        store
            .create_cookbook_version(
                &org.id,
                &cookbook_name,
                "1.0.0",
                &manifest,
                &[],
                Frozen::No,
                creator,
            )
            .await
            .expect("first cookbook version");

        let error = store
            .create_cookbook_version(
                &org.id,
                &cookbook_name,
                "2.0.0",
                &format!(r#"{{"name":"{cookbook_name}","version":"2.0.0"}}"#),
                &[],
                Frozen::No,
                creator,
            )
            .await
            .expect_err("second cookbook version over the limit");
        assert_eq!(
            error.to_string(),
            "cookbook version limit of 1 reached",
            "equality assertion failed: {} vs {}",
            stringify!(error.to_string()),
            stringify!("cookbook version limit of 1 reached")
        );

        // Re-upload of the existing version at the ceiling stays a conflict.
        let conflict = store
            .create_cookbook_version(
                &org.id,
                &cookbook_name,
                "1.0.0",
                &manifest,
                &[],
                Frozen::No,
                creator,
            )
            .await
            .expect_err("duplicate cookbook version");
        assert!(matches!(conflict, StoreError::Conflict(_)), "{conflict}");

        // Artifact versions share the kind and its ceiling.
        let artifact_error = store
            .create_cookbook_artifact_version(
                &org.id,
                &artifact_name,
                "1.0.0",
                &format!(r#"{{"name":"{artifact_name}","version":"1.0.0"}}"#),
                &[],
                creator,
            )
            .await
            .expect_err("artifact version over the limit");
        assert_eq!(
            artifact_error.to_string(),
            "cookbook version limit of 1 reached",
            "equality assertion failed: {} vs {}",
            stringify!(artifact_error.to_string()),
            stringify!("cookbook version limit of 1 reached")
        );

        store
            .delete_cookbook_version(&org.id, &cookbook_name, "1.0.0")
            .await
            .expect("delete frees the slot");

        // A stored artifact version is the one allowed row; a new artifact is
        // rejected, its re-upload keeps the conflict answer.
        store
            .create_cookbook_artifact_version(
                &org.id,
                &artifact_name,
                "1.0.0",
                &format!(r#"{{"name":"{artifact_name}","version":"1.0.0"}}"#),
                &[],
                creator,
            )
            .await
            .expect("artifact after delete");
        let other_artifact = store
            .create_cookbook_artifact_version(
                &org.id,
                &unique("quota-artifact-other"),
                "1.0.0",
                &format!(r#"{{"name":"{artifact_name}","version":"1.0.0"}}"#),
                &[],
                creator,
            )
            .await
            .expect_err("second artifact over the limit");
        assert_eq!(
            other_artifact.to_string(),
            "cookbook version limit of 1 reached",
            "equality assertion failed: {} vs {}",
            stringify!(other_artifact.to_string()),
            stringify!("cookbook version limit of 1 reached")
        );
        let artifact_conflict = store
            .create_cookbook_artifact_version(
                &org.id,
                &artifact_name,
                "1.0.0",
                &format!(r#"{{"name":"{artifact_name}","version":"1.0.0"}}"#),
                &[],
                creator,
            )
            .await
            .expect_err("duplicate artifact version");
        assert!(
            matches!(artifact_conflict, StoreError::Conflict(_)),
            "{artifact_conflict}"
        );

        store
            .delete_cookbook_artifact_version(&org.id, &artifact_name, "1.0.0")
            .await
            .expect("deleted artifact frees the slot");
        store
            .create_cookbook_version(
                &org.id,
                &cookbook_name,
                "2.0.0",
                &format!(r#"{{"name":"{cookbook_name}","version":"2.0.0"}}"#),
                &[],
                Frozen::No,
                creator,
            )
            .await
            .expect("slot after delete");

        let other = {
            let other_fixture = super::fixture(store.as_ref()).await;
            store
                .create_cookbook_version(
                    &other_fixture.org.id,
                    &cookbook_name,
                    "3.0.0",
                    &format!(r#"{{"name":"{cookbook_name}","version":"3.0.0"}}"#),
                    &[],
                    Frozen::No,
                    &other_fixture.creator_authz_id,
                )
                .await
                .expect("unlimited org");
            other_fixture
        };

        cleanup_org(store.as_ref(), &org.id).await;
        cleanup_org(store.as_ref(), &other.org.id).await;
        Vec::new()
    }

    pub(crate) async fn quota_environments(store: &Arc<dyn MetadataStore>) -> Vec<String> {
        let fixture = fixture(store.as_ref()).await;
        let org = &fixture.org;
        let creator = fixture.creator_authz_id.as_str();
        let mut policy = QuotaPolicy::default();
        policy.set_org(
            &org.id,
            Some(OrgQuotas {
                max_environments: Some(2),
                ..Default::default()
            }),
        );
        store.set_quotas(policy);

        for name in ["first", "second"] {
            store
                .create_environment(&org.id, name, &format!(r#"{{"name":"{name}"}}"#), creator)
                .await
                .expect("environment under the limit");
        }
        let error = store
            .create_environment(&org.id, "third", r#"{"name":"third"}"#, creator)
            .await
            .expect_err("third environment over the limit");
        assert_eq!(
            error.to_string(),
            "environment limit of 2 reached",
            "equality assertion failed: {} vs {}",
            stringify!(error.to_string()),
            stringify!("environment limit of 2 reached")
        );

        // `_default` is exempt, so it still fits at the ceiling.
        store
            .create_environment(&org.id, "_default", r#"{"name":"_default"}"#, creator)
            .await
            .expect("_default is exempt from the ceiling");

        // An exempt `_default` leaves the whole ceiling for custom names.
        let one = {
            let other_fixture = super::fixture(store.as_ref()).await;
            store.set_org_quotas(
                &other_fixture.org.id,
                Some(OrgQuotas {
                    max_environments: Some(1),
                    ..Default::default()
                }),
            );
            store
                .create_environment(
                    &other_fixture.org.id,
                    "_default",
                    r#"{"name":"_default"}"#,
                    &other_fixture.creator_authz_id,
                )
                .await
                .expect("_default fits a ceiling of one");
            store
                .create_environment(
                    &other_fixture.org.id,
                    "first",
                    r#"{"name":"first"}"#,
                    &other_fixture.creator_authz_id,
                )
                .await
                .expect("one custom environment fits");
            let error = store
                .create_environment(
                    &other_fixture.org.id,
                    "second",
                    r#"{"name":"second"}"#,
                    &other_fixture.creator_authz_id,
                )
                .await
                .expect_err("second custom environment over the limit");
            assert_eq!(
                error.to_string(),
                "environment limit of 1 reached",
                "equality assertion failed: {} vs {}",
                stringify!(error.to_string()),
                stringify!("environment limit of 1 reached")
            );
            other_fixture
        };

        // Zero still admits the auto-created `_default`.
        let zero = {
            let other_fixture = super::fixture(store.as_ref()).await;
            store.set_org_quotas(
                &other_fixture.org.id,
                Some(OrgQuotas {
                    max_environments: Some(0),
                    ..Default::default()
                }),
            );
            store
                .create_environment(
                    &other_fixture.org.id,
                    "_default",
                    r#"{"name":"_default"}"#,
                    &other_fixture.creator_authz_id,
                )
                .await
                .expect("_default fits a ceiling of zero");
            let error = store
                .create_environment(
                    &other_fixture.org.id,
                    "first",
                    r#"{"name":"first"}"#,
                    &other_fixture.creator_authz_id,
                )
                .await
                .expect_err("custom environment over a ceiling of zero");
            assert_eq!(
                error.to_string(),
                "environment limit of 0 reached",
                "equality assertion failed: {} vs {}",
                stringify!(error.to_string()),
                stringify!("environment limit of 0 reached")
            );
            other_fixture
        };

        cleanup_org(store.as_ref(), &org.id).await;
        cleanup_org(store.as_ref(), &one.org.id).await;
        cleanup_org(store.as_ref(), &zero.org.id).await;
        Vec::new()
    }

    pub(crate) async fn quota_roles(store: &Arc<dyn MetadataStore>) -> Vec<String> {
        let fixture = fixture(store.as_ref()).await;
        let org = &fixture.org;
        let creator = fixture.creator_authz_id.as_str();
        let mut policy = QuotaPolicy::default();
        policy.set_org(
            &org.id,
            Some(OrgQuotas {
                max_roles: Some(1),
                ..Default::default()
            }),
        );
        store.set_quotas(policy);

        store
            .create_role(&org.id, "first", r#"{"name":"first"}"#, creator)
            .await
            .expect("first role");
        let error = store
            .create_role(&org.id, "second", r#"{"name":"second"}"#, creator)
            .await
            .expect_err("second role over the limit");
        assert_eq!(
            error.to_string(),
            "role limit of 1 reached",
            "equality assertion failed: {} vs {}",
            stringify!(error.to_string()),
            stringify!("role limit of 1 reached")
        );

        let conflict = store
            .create_role(&org.id, "first", r#"{"name":"first"}"#, creator)
            .await
            .expect_err("duplicate role");
        assert!(matches!(conflict, StoreError::Conflict(_)), "{conflict}");

        store
            .delete_role(&org.id, "first")
            .await
            .expect("delete frees the slot");
        store
            .create_role(&org.id, "second", r#"{"name":"second"}"#, creator)
            .await
            .expect("slot after delete");

        let other = {
            let other_fixture = super::fixture(store.as_ref()).await;
            store
                .create_role(
                    &other_fixture.org.id,
                    "first",
                    r#"{"name":"first"}"#,
                    &other_fixture.creator_authz_id,
                )
                .await
                .expect("unlimited org");
            other_fixture
        };

        cleanup_org(store.as_ref(), &org.id).await;
        cleanup_org(store.as_ref(), &other.org.id).await;
        Vec::new()
    }

    pub(crate) async fn quota_policies(store: &Arc<dyn MetadataStore>) -> Vec<String> {
        let fixture = fixture(store.as_ref()).await;
        let org = &fixture.org;
        let creator = fixture.creator_authz_id.as_str();
        let policy_name = unique("quota-policy");
        let group_name = unique("quota-group");
        let first_body =
            format!(r#"{{"name":"{policy_name}","revision_id":"1.0.0","run_list":[]}}"#);
        let second_body =
            format!(r#"{{"name":"{policy_name}","revision_id":"2.0.0","run_list":[]}}"#);
        let group_body = format!(r#"{{"name":"{group_name}"}}"#);
        let mut policy = QuotaPolicy::default();
        policy.set_org(
            &org.id,
            Some(OrgQuotas {
                max_policy_revisions: Some(1),
                ..Default::default()
            }),
        );
        store.set_quotas(policy);

        store
            .create_policy_revision(&org.id, &policy_name, "1.0.0", &first_body, creator)
            .await
            .expect("first policy revision");
        let error = store
            .create_policy_revision(&org.id, &policy_name, "2.0.0", &second_body, creator)
            .await
            .expect_err("second policy revision over the limit");
        assert_eq!(
            error.to_string(),
            "policy revision limit of 1 reached",
            "equality assertion failed: {} vs {}",
            stringify!(error.to_string()),
            stringify!("policy revision limit of 1 reached")
        );

        store
            .create_policy_group(&org.id, &group_name, &group_body, creator)
            .await
            .expect("policy group");

        // Reusing the existing revision is not a new row; a new revision is.
        store
            .associate_policy_revision(
                &org.id,
                &group_name,
                &policy_name,
                "1.0.0",
                &first_body,
                &group_body,
                creator,
            )
            .await
            .expect("association to the existing revision");
        let error = store
            .associate_policy_revision(
                &org.id,
                &group_name,
                &policy_name,
                "2.0.0",
                &second_body,
                &group_body,
                creator,
            )
            .await
            .expect_err("association creating a revision over the limit");
        assert_eq!(
            error.to_string(),
            "policy revision limit of 1 reached",
            "equality assertion failed: {} vs {}",
            stringify!(error.to_string()),
            stringify!("policy revision limit of 1 reached")
        );

        store
            .delete_policy_revision(&org.id, &policy_name, "1.0.0")
            .await
            .expect("delete frees the slot");
        store
            .associate_policy_revision(
                &org.id,
                &group_name,
                &policy_name,
                "2.0.0",
                &second_body,
                &group_body,
                creator,
            )
            .await
            .expect("association after delete");

        let other = {
            let other_fixture = super::fixture(store.as_ref()).await;
            store
                .create_policy_revision(
                    &other_fixture.org.id,
                    &policy_name,
                    "3.0.0",
                    &format!(r#"{{"name":"{policy_name}","revision_id":"3.0.0","run_list":[]}}"#),
                    &other_fixture.creator_authz_id,
                )
                .await
                .expect("unlimited org");
            other_fixture
        };

        cleanup_org(store.as_ref(), &org.id).await;
        cleanup_org(store.as_ref(), &other.org.id).await;
        Vec::new()
    }
}

// ---------------------------------------------------------------------------
// Test registration
// ---------------------------------------------------------------------------

macro_rules! matrix {
    ($backend:ident, $make:path, [$($test:ident),+ $(,)?]) => {
        mod $backend {
            use super::*;

            $(
                #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
                async fn $test() {
                    let Some(backend) = $make().await else {
                        return;
                    };
                    let global_groups = suite::$test(&backend.metadata).await;
                    backend.cleanup_global_groups(&global_groups).await;
                }
            )+
        }
    };
}

matrix!(
    sqlite,
    sqlite_store,
    [
        org_deletion,
        identity,
        authz,
        global_containers,
        users_inherit_container_acl,
        objects,
        environment_constraints,
        cookbooks,
        policies,
        artifacts,
        membership,
        oauth,
        oauth_atomicity,
        kv_secrets,
        bulk_lookups,
        reports,
        checksums,
        quota_nodes,
        quota_nodes_concurrent,
        quota_cookbooks,
        quota_environments,
        quota_roles,
        quota_policies,
    ]
);

matrix!(
    postgres,
    postgres_store,
    [
        org_deletion,
        identity,
        authz,
        global_containers,
        users_inherit_container_acl,
        objects,
        environment_constraints,
        cookbooks,
        policies,
        artifacts,
        membership,
        oauth,
        oauth_atomicity,
        kv_secrets,
        bulk_lookups,
        reports,
        checksums,
        quota_nodes,
        quota_nodes_concurrent,
        quota_cookbooks,
        quota_environments,
        quota_roles,
        quota_policies,
    ]
);
