//! Snapshot export/import coverage for the PostgreSQL backend.
//!
//! Set `MICROWAVE_TEST_POSTGRES_URL` (or run `scripts/run-postgres-tests.sh`)
//! to execute this test. Without a configured database it skips with a clear
//! message. A configured database that cannot be reached is a hard failure.

use microwave_store::{
    ActorType, Admin, ArtifactRepository, AuthzRepository, Compression, Confidential,
    CookbookRepository, Frozen, IdentityRepository, ImportTargetCounts, KvRepository,
    MaintenanceMode, MembershipRepository, NewNode, OAuthAccessGrant, OAuthAccessToken,
    OAuthApplication, OAuthRepository, ObjectRepository, Org, PolicyRepository, RefreshToken,
    SandboxRepository, SecretsRepository, StoreSnapshot, User, Validator, COMPRESSED_PREFIX,
};
use microwave_store_postgres::PostgresStore;

fn test_url() -> Option<String> {
    std::env::var("MICROWAVE_TEST_POSTGRES_URL")
        .ok()
        .filter(|url| !url.trim().is_empty())
}

fn suffix() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock is after the Unix epoch")
        .as_nanos();
    format!("{}-{nanos}", std::process::id())
}

/// Rows seeded by [`seed_every_collection`] that the assertions refer to.
struct Seeded {
    org: Org,
    org_name: String,
    user: User,
    application: OAuthApplication,
    grant: OAuthAccessGrant,
    access_token: OAuthAccessToken,
    empty_sandbox: String,
    node_name: String,
    policy_name: String,
}

/// Populate every collection the snapshot format covers.
async fn seed_every_collection(store: &PostgresStore, suffix: &str) -> Seeded {
    let base = seed_org_and_principals(store, suffix).await;
    let node_name = seed_objects(store, &base, suffix).await;
    let state = seed_policies_oauth_and_state(store, &base, suffix).await;
    Seeded {
        org: base.org,
        org_name: base.org_name,
        user: base.user,
        application: state.application,
        grant: state.grant,
        access_token: state.access_token,
        empty_sandbox: state.empty_sandbox,
        node_name,
        policy_name: state.policy_name,
    }
}

/// Seeded org plus the principals that own everything else.
struct SeedBase {
    org: Org,
    org_name: String,
    creator: String,
    user: User,
}

/// Create the org, its containers and groups, and the user and client rows.
async fn seed_org_and_principals(store: &PostgresStore, suffix: &str) -> SeedBase {
    let org_name = format!("snapshot-org-{suffix}");
    let org = store
        .create_org(&org_name, "Snapshot Org")
        .await
        .expect("create the snapshot org");
    let creator = store.create_actor().await.expect("create the acl actor");
    for container in [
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
    ] {
        store
            .create_container_for_org(&org.id, container)
            .await
            .expect("create an org container");
    }
    store
        .create_group_for_org_with_acl(&org.id, "admins", &creator)
        .await
        .expect("create the admins group");
    store
        .ensure_global_container("users")
        .await
        .expect("create global users container");
    let user = store
        .create_user(
            &format!("snapshot-user-{suffix}"),
            &format!("snapshot-user-{suffix}@example.com"),
            "bcrypt",
            "snapshot-hash",
            "snapshot-salt",
            Admin::Yes,
        )
        .await
        .expect("create the snapshot user");
    store
        .associate_user_org(&org.id, &user.id)
        .await
        .expect("associate the user with the org");
    store
        .create_invitation(&org.id, &user.id, &creator)
        .await
        .expect("create the invitation");
    let client = store
        .create_client(
            &org.id,
            &format!("client-{suffix}"),
            Validator::No,
            Admin::No,
        )
        .await
        .expect("create the client");
    store
        .create_actor_key(
            &client.id,
            ActorType::Client,
            "snapshot-key",
            "-----BEGIN PUBLIC KEY-----\nsnapshot\n-----END PUBLIC KEY-----",
            "infinity",
        )
        .await
        .expect("create the client actor key");
    SeedBase {
        org,
        org_name,
        creator,
        user,
    }
}

/// Create the node, environment, role, data bag, sandbox and cookbook rows.
async fn seed_objects(store: &PostgresStore, base: &SeedBase, suffix: &str) -> String {
    let org_id = &base.org.id;
    let node_name = format!("node-{suffix}");
    store
        .create_node(
            org_id,
            NewNode {
                name: &node_name,
                body: r#"{"name":"node","chef_environment":"_default"}"#,
                environment: "_default",
                policy_name: None,
                policy_group: None,
                creator_authz_id: &base.creator,
            },
        )
        .await
        .expect("create the node");
    store
        .create_environment(org_id, "staging", r#"{"name":"staging"}"#, &base.creator)
        .await
        .expect("create the environment");
    store
        .create_role(org_id, "web", r#"{"name":"web"}"#, &base.creator)
        .await
        .expect("create the role");
    store
        .create_data_bag(org_id, "secrets", &base.creator)
        .await
        .expect("create the data bag");
    store
        .create_data_bag_item(
            org_id,
            "secrets",
            "api",
            r#"{"id":"api","token":"snapshot"}"#,
        )
        .await
        .expect("create the data bag item");

    let checksum = format!("{:032x}", suffix.len());
    let (sandbox_id, _) = store
        .create_sandbox(org_id, std::slice::from_ref(&checksum))
        .await
        .expect("create the sandbox");
    store
        .commit_sandbox(org_id, &sandbox_id)
        .await
        .expect("commit the sandbox");
    store
        .create_cookbook_version(
            org_id,
            &format!("cookbook-{suffix}"),
            "1.0.0",
            r#"{"name":"cookbook"}"#,
            std::slice::from_ref(&checksum),
            Frozen::No,
            &base.creator,
        )
        .await
        .expect("create the cookbook version");
    store
        .create_cookbook_artifact_version(
            org_id,
            &format!("artifact-{suffix}"),
            "identifier-1",
            r#"{"name":"artifact"}"#,
            std::slice::from_ref(&checksum),
            &base.creator,
        )
        .await
        .expect("create the cookbook artifact version");
    node_name
}

/// Policy, OAuth and singleton state seeded last.
struct SeedState {
    policy_name: String,
    application: OAuthApplication,
    grant: OAuthAccessGrant,
    access_token: OAuthAccessToken,
    empty_sandbox: String,
}

/// Create the policy, OAuth, kv, secret, maintenance and telemetry rows.
async fn seed_policies_oauth_and_state(
    store: &PostgresStore,
    base: &SeedBase,
    suffix: &str,
) -> SeedState {
    let org_id = &base.org.id;
    let policy_name = format!("policy-{suffix}");
    let policy_body =
        format!(r#"{{"name":"{policy_name}","revision_id":"revision-1","run_list":[]}}"#);
    store
        .create_policy_revision(
            org_id,
            &policy_name,
            "revision-1",
            &policy_body,
            &base.creator,
        )
        .await
        .expect("create the policy revision");
    store
        .associate_policy_revision(
            org_id,
            &format!("group-{suffix}"),
            &policy_name,
            "revision-1",
            &policy_body,
            &format!(r#"{{"name":"group-{suffix}"}}"#),
            &base.creator,
        )
        .await
        .expect("associate the policy revision");
    let application = store
        .create_oauth_application(
            &format!("app-{suffix}"),
            "https://example.com/callback",
            "",
            Confidential::Yes,
        )
        .await
        .expect("create the OAuth application");
    let grant = store
        .create_oauth_access_grant(
            &format!("owner-{suffix}"),
            application.id,
            "https://example.com/callback",
            "openid",
            300,
        )
        .await
        .expect("create the OAuth access grant");
    let access_token = store
        .create_oauth_access_token(
            &format!("owner-{suffix}"),
            application.id,
            "openid",
            Some(3600),
            RefreshToken::Include,
        )
        .await
        .expect("create the OAuth access token");
    store
        .set_kv(&format!("snapshot:flag-{suffix}"), "snapshot-value")
        .await
        .expect("set the snapshot kv pair");
    store
        .set_secret("bookshelf", "secret_access_key", "snapshot-secret")
        .await
        .expect("set the bookshelf secret");
    store
        .set_maintenance_enabled(MaintenanceMode::Enabled)
        .await
        .expect("enable maintenance mode");
    let (empty_sandbox, _) = store
        .create_sandbox(org_id, &[])
        .await
        .expect("create the empty sandbox");
    sqlx::query("INSERT INTO telemetry (property, event_timestamp) VALUES ($1, $2)")
        .bind(format!("snapshot-{suffix}"))
        .bind("2026-10-25T00:00:00Z")
        .execute(store.pool())
        .await
        .expect("insert the telemetry row");
    SeedState {
        policy_name,
        application,
        grant,
        access_token,
        empty_sandbox,
    }
}

#[tokio::test]
async fn snapshot_round_trips_every_seeded_collection() {
    let Some(url) = test_url() else {
        eprintln!(
            "SKIP: MICROWAVE_TEST_POSTGRES_URL is not set; start a disposable \
             PostgreSQL with scripts/run-postgres-tests.sh"
        );
        return;
    };
    let store = PostgresStore::connect(&url)
        .await
        .expect("connect to configured PostgreSQL");
    let suffix = suffix();
    let seeded = seed_every_collection(&store, &suffix).await;

    let before = store.export_snapshot().await.unwrap();
    assert_full_export(&before, &seeded, &suffix);

    // A safe export is a separate view: it must not disturb the store and it
    // must omit every secret-bearing row/value.
    let safe = store.export_snapshot_with_options(false).await.unwrap();
    assert_safe_export(&safe, &seeded, &suffix);

    let raw_node: String =
        sqlx::query_scalar("SELECT serialized_object FROM nodes WHERE org_id = $1 AND name = $2")
            .bind(&seeded.org.id)
            .bind(&seeded.node_name)
            .fetch_one(store.pool())
            .await
            .unwrap();
    assert!(
        raw_node.starts_with(COMPRESSED_PREFIX),
        "the stored node body must stay compressed, got {raw_node}"
    );

    // Importing the same snapshot twice must be idempotent and preserve every
    // source id, timestamp, hash, and key.
    store.import_snapshot(&before).await.unwrap();
    store.import_snapshot(&before).await.unwrap();
    let after = store.export_snapshot().await.unwrap();
    assert_eq!(before, after);

    // Import into a *fresh* database. A missing sequence reset would still pass
    // the same-database test above because the original inserts already
    // advanced the sequence, so this is the probative check.
    import_into_fresh_database(&url, &suffix, &before, &seeded).await;

    // Maintenance mode is global to the shared test database; restore it so
    // later HTTP runtime/CLI suites do not see 503 responses.
    store
        .set_maintenance_enabled(MaintenanceMode::Disabled)
        .await
        .unwrap();
}

/// Import the snapshot into a fresh database and check that ids, secrets and
/// sequences survive.
async fn import_into_fresh_database(
    base_url: &str,
    suffix: &str,
    before: &StoreSnapshot,
    seeded: &Seeded,
) {
    let (scratch_name, scratch_url) = create_scratch_database(base_url, suffix).await;
    let target = PostgresStore::connect(&scratch_url)
        .await
        .expect("connect to fresh snapshot target");
    target
        .import_snapshot(before)
        .await
        .expect("import the snapshot into the fresh target");
    let target_snapshot = target
        .export_snapshot()
        .await
        .expect("export the fresh target");
    assert_eq!(before, &target_snapshot, "fresh import must round-trip");
    assert_eq!(
        target
            .get_secret("bookshelf", "secret_access_key")
            .await
            .expect("read the imported bookshelf secret")
            .as_deref(),
        Some("snapshot-secret"),
        "the imported bookshelf secret must survive"
    );
    assert!(
        target
            .maintenance_enabled()
            .await
            .expect("read the imported maintenance flag"),
        "maintenance mode must survive the import"
    );
    assert_eq!(
        target
            .find_oauth_access_grant(&seeded.grant.token)
            .await
            .expect("look up the imported access grant")
            .expect("the imported access grant exists")
            .id,
        seeded.grant.id,
        "the imported access grant must match"
    );
    assert_eq!(
        target
            .find_oauth_access_token(&seeded.access_token.token)
            .await
            .expect("look up the imported access token")
            .expect("the imported access token exists")
            .id,
        seeded.access_token.id,
        "the imported access token must match"
    );
    assert!(
        target
            .sandbox_exists(&seeded.org.id, &seeded.empty_sandbox)
            .await
            .expect("check the imported sandbox"),
        "the imported sandbox must exist"
    );
    let telemetry_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM telemetry WHERE property = $1")
            .bind(format!("snapshot-{suffix}"))
            .fetch_one(target.pool())
            .await
            .expect("count the imported telemetry row");
    assert_eq!(telemetry_count, 1, "the imported telemetry row must exist");

    assert_sequences_advanced(&target).await;

    // A normal insert after import must not collide with an imported id.
    let next = target
        .create_oauth_application(
            &format!("app-next-{suffix}"),
            "https://example.com/next",
            "",
            Confidential::Yes,
        )
        .await
        .expect("insert an application after the import");
    assert!(
        next.id > seeded.application.id,
        "a post-import application id must not collide with an imported id"
    );
    drop(target);
    drop_scratch_database(base_url, &scratch_name).await;
}

/// Assert that every sequence-backed table points past its imported max id.
async fn assert_sequences_advanced(target: &PostgresStore) {
    for table in [
        "cookbooks",
        "cookbook_artifacts",
        "cookbook_artifact_versions",
        "oauth_applications",
        "oauth_access_grants",
        "oauth_access_tokens",
    ] {
        let max: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT COALESCE(MAX(id), 0) FROM {table}"
        )))
        .fetch_one(target.pool())
        .await
        .expect("read imported max id");
        assert!(
            max > 0,
            "{table} should contain an imported snapshot row for this check"
        );
        let next: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT nextval(pg_get_serial_sequence('{table}', 'id'))"
        )))
        .fetch_one(target.pool())
        .await
        .expect("read next sequence value");
        assert!(
            next > max,
            "{table} sequence must advance beyond imported max id {max}, got {next}"
        );
    }
}

/// Assert that a full export carries every seeded row.
fn assert_full_export(before: &StoreSnapshot, seeded: &Seeded, suffix: &str) {
    assert_exported_sessions(before, seeded, suffix);
    assert_exported_metadata(before, seeded);
}

/// Assert that session-bearing rows survive a full export.
fn assert_exported_sessions(before: &StoreSnapshot, seeded: &Seeded, suffix: &str) {
    assert!(
        before
            .kvpair
            .iter()
            .any(|row| row.key == format!("snapshot:flag-{suffix}")
                && row.value.as_deref() == Some("snapshot-value")),
        "the seeded kv pair is missing from the snapshot"
    );
    assert!(
        before
            .oauth_access_grants
            .iter()
            .any(|row| row.token == seeded.grant.token),
        "the seeded access grant is missing from the snapshot"
    );
    assert!(
        before
            .oauth_access_tokens
            .iter()
            .any(|row| row.token == seeded.access_token.token),
        "the seeded access token is missing from the snapshot"
    );
    assert!(
        before
            .sandboxes
            .iter()
            .any(|row| row.sandbox_id == seeded.empty_sandbox),
        "the empty sandbox is missing from the snapshot"
    );
    assert!(
        before
            .telemetry
            .iter()
            .any(|row| row.property == format!("snapshot-{suffix}")),
        "the seeded telemetry row is missing from the snapshot"
    );
}

/// Assert that the plain metadata rows survive a full export.
fn assert_exported_metadata(before: &StoreSnapshot, seeded: &Seeded) {
    assert!(
        before.orgs.iter().any(|row| row.name == seeded.org_name),
        "the seeded org is missing from the snapshot"
    );
    assert!(
        before
            .global_containers
            .iter()
            .any(|row| row.name == "users"),
        "the snapshot must carry the global containers"
    );
    let exported_node = before
        .nodes
        .iter()
        .find(|row| row.name == seeded.node_name)
        .expect("node is in the snapshot");
    assert_eq!(
        exported_node.serialized_object.as_deref(),
        Some(r#"{"name":"node","chef_environment":"_default"}"#),
        "the exported node body must be decompressed"
    );
    assert!(
        before
            .cookbook_artifact_versions
            .iter()
            .find(|row| row.identifier == "identifier-1")
            .expect("artifact version is in the snapshot")
            .serialized_object
            .as_deref()
            .is_some_and(|value| !value.starts_with(COMPRESSED_PREFIX)),
        "the exported artifact body must be decompressed"
    );
    assert!(
        before.users.iter().any(|row| row.id == seeded.user.id),
        "the seeded user is missing from the snapshot"
    );
    assert!(
        before
            .cookbook_versions
            .iter()
            .any(|row| row.name.starts_with("cookbook-")),
        "the seeded cookbook version is missing from the snapshot"
    );
    assert!(
        before
            .cookbook_artifact_versions
            .iter()
            .any(|row| row.identifier == "identifier-1"),
        "the seeded artifact version is missing from the snapshot"
    );
    assert!(
        before
            .org_user_invites
            .iter()
            .any(|row| row.user_id == seeded.user.id),
        "the seeded invitation is missing from the snapshot"
    );
    assert!(
        before
            .policy_group_revision_associations
            .iter()
            .any(|row| row.policy_revision_name == seeded.policy_name),
        "the seeded policy group association is missing from the snapshot"
    );
    assert!(
        before
            .oauth_applications
            .iter()
            .any(|row| row.id == seeded.application.id),
        "the seeded OAuth application is missing from the snapshot"
    );
}

/// Assert that a safe export drops secrets and session state.
fn assert_safe_export(safe: &StoreSnapshot, seeded: &Seeded, suffix: &str) {
    // Only functional state survives a safe export; the seeded maintenance
    // flag stays, every secret, session and arbitrary row is dropped.
    assert_eq!(safe.kvpair.len(), 1, "a safe export keeps one kv pair");
    assert_eq!(
        safe.kvpair[0].key, "maintenance:enabled",
        "a safe export keeps the maintenance flag"
    );
    assert!(
        safe.oauth_access_grants.is_empty(),
        "a safe export drops access grants"
    );
    assert!(
        safe.oauth_access_tokens.is_empty(),
        "a safe export drops access tokens"
    );
    assert!(
        safe.oauth_applications
            .iter()
            .filter(|row| row.id == seeded.application.id)
            .all(|row| row.secret.is_empty()),
        "a safe export clears the application secret"
    );
    assert!(
        safe.sandboxes
            .iter()
            .any(|row| row.sandbox_id == seeded.empty_sandbox),
        "a safe export keeps sandboxes"
    );
    assert!(
        safe.telemetry
            .iter()
            .any(|row| row.property == format!("snapshot-{suffix}")),
        "a safe export keeps telemetry"
    );
}

#[tokio::test]
async fn safe_snapshot_import_restores_metadata_without_secrets() {
    let Some(url) = test_url() else {
        eprintln!(
            "SKIP: MICROWAVE_TEST_POSTGRES_URL is not set; start a disposable \
             PostgreSQL with scripts/run-postgres-tests.sh"
        );
        return;
    };
    let store = PostgresStore::connect(&url)
        .await
        .expect("connect to configured PostgreSQL");
    let suffix = suffix();
    let org = store
        .create_org(&format!("safe-org-{suffix}"), "Safe Org")
        .await
        .unwrap();
    let application = store
        .create_oauth_application(
            &format!("safe-app-{suffix}"),
            "https://example.com/safe",
            "",
            Confidential::Yes,
        )
        .await
        .unwrap();
    let grant = store
        .create_oauth_access_grant(
            &format!("safe-owner-{suffix}"),
            application.id,
            "https://example.com/safe",
            "",
            300,
        )
        .await
        .unwrap();
    let access_token = store
        .create_oauth_access_token(
            &format!("safe-owner-{suffix}"),
            application.id,
            "",
            Some(300),
            RefreshToken::Omit,
        )
        .await
        .unwrap();
    store
        .set_secret("bookshelf", "secret_access_key", "safe-secret")
        .await
        .unwrap();
    let (sandbox, _) = store.create_sandbox(&org.id, &[]).await.unwrap();

    let snapshot = store.export_snapshot_with_options(false).await.unwrap();
    let (scratch_name, scratch_url) = create_scratch_database(&url, &suffix).await;
    let target = PostgresStore::connect(&scratch_url)
        .await
        .expect("connect to safe snapshot target");
    let local_telemetry = format!("local-telemetry-{suffix}");
    sqlx::query("INSERT INTO telemetry (property, event_timestamp) VALUES ($1, $2)")
        .bind(&local_telemetry)
        .bind("2026-10-24T00:00:00Z")
        .execute(target.pool())
        .await
        .unwrap();
    target.import_snapshot(&snapshot).await.unwrap();
    let local_telemetry_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM telemetry WHERE property = $1")
            .bind(&local_telemetry)
            .fetch_one(target.pool())
            .await
            .unwrap();
    assert_eq!(
        local_telemetry_count, 1,
        "the pre-import telemetry row survives"
    );

    assert_safe_import_target(
        &target,
        &SafeRecords {
            org_id: &org.id,
            application: &application,
            grant: &grant,
            access_token: &access_token,
            sandbox: &sandbox,
        },
    )
    .await;

    drop(target);
    drop_scratch_database(&url, &scratch_name).await;
}

/// Rows that must still be present, or specifically absent, after a safe import.
struct SafeRecords<'a> {
    org_id: &'a str,
    application: &'a OAuthApplication,
    grant: &'a OAuthAccessGrant,
    access_token: &'a OAuthAccessToken,
    sandbox: &'a str,
}

/// Assert that a safe import restores metadata but no secret or session row.
async fn assert_safe_import_target(target: &PostgresStore, records: &SafeRecords<'_>) {
    assert!(
        target
            .get_secret("bookshelf", "secret_access_key")
            .await
            .expect("read the imported bookshelf secret")
            .is_none(),
        "a safe import must not restore the bookshelf secret"
    );
    assert!(
        target
            .find_oauth_access_grant(&records.grant.token)
            .await
            .expect("look up the imported access grant")
            .is_none(),
        "a safe import must not restore the access grant"
    );
    assert!(
        target
            .find_oauth_access_token(&records.access_token.token)
            .await
            .expect("look up the imported access token")
            .is_none(),
        "a safe import must not restore the access token"
    );
    assert_eq!(
        target
            .find_oauth_application(records.application.id)
            .await
            .expect("look up the imported OAuth application")
            .expect("a safe import restores the OAuth application")
            .secret,
        "",
        "a safe import must clear the application secret"
    );
    assert!(
        target
            .sandbox_exists(records.org_id, records.sandbox)
            .await
            .expect("check the imported sandbox"),
        "a safe import must restore the sandbox"
    );
}

#[tokio::test]
async fn imports_snapshot_with_compression_none() {
    let Some(url) = test_url() else {
        eprintln!(
            "SKIP: MICROWAVE_TEST_POSTGRES_URL is not set; start a disposable \
             PostgreSQL with scripts/run-postgres-tests.sh"
        );
        return;
    };
    let store = PostgresStore::connect(&url)
        .await
        .expect("connect to configured PostgreSQL");
    let suffix = suffix();
    let org = store
        .create_org(&format!("plain-import-org-{suffix}"), "Plain Import Org")
        .await
        .unwrap();
    let creator = store.create_actor().await.unwrap();
    for container in ["nodes"] {
        store
            .create_container_for_org(&org.id, container)
            .await
            .unwrap();
    }
    let name = format!("plain-import-node-{suffix}");
    let body = format!(r#"{{"name":"{name}"}}"#);
    store
        .create_node(
            &org.id,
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
        .unwrap();
    let snapshot = store.export_snapshot().await.unwrap();

    let (scratch_name, scratch_url) = create_scratch_database(&url, &suffix).await;
    let target = PostgresStore::connect_with_compression(&scratch_url, Compression::None)
        .await
        .expect("connect to plain-import target");
    target.import_snapshot(&snapshot).await.unwrap();

    let raw: String =
        sqlx::query_scalar("SELECT serialized_object FROM nodes WHERE org_id = $1 AND name = $2")
            .bind(&org.id)
            .bind(&name)
            .fetch_one(target.pool())
            .await
            .expect("read raw imported value");
    assert_eq!(raw, body);
    assert!(!raw.starts_with(COMPRESSED_PREFIX));
    let node = target
        .find_node(&org.id, &name)
        .await
        .unwrap()
        .expect("imported node exists");
    assert_eq!(node.serialized_object, body);

    drop(target);
    drop_scratch_database(&url, &scratch_name).await;
}

#[tokio::test]
async fn import_derives_missing_meta_deps_and_environment_constraints() {
    let Some(url) = test_url() else {
        eprintln!(
            "SKIP: MICROWAVE_TEST_POSTGRES_URL is not set; start a disposable \
             PostgreSQL with scripts/run-postgres-tests.sh"
        );
        return;
    };
    let store = PostgresStore::connect(&url)
        .await
        .expect("connect to configured PostgreSQL");
    let suffix = suffix();
    let org = store
        .create_org(&format!("derived-org-{suffix}"), "Derived Org")
        .await
        .unwrap();
    let creator = store.create_actor().await.unwrap();
    for container in ["cookbooks", "environments"] {
        store
            .create_container_for_org(&org.id, container)
            .await
            .unwrap();
    }
    let cookbook = format!("derived-cookbook-{suffix}");
    let environment = format!("derived-environment-{suffix}");
    store
        .create_cookbook_version(
            &org.id,
            &cookbook,
            "1.0.0",
            r#"{"name":"derived","metadata":{"dependencies":{"nginx":">= 0.0.0"}}}"#,
            &[],
            Frozen::No,
            &creator,
        )
        .await
        .unwrap();
    store
        .create_environment(
            &org.id,
            &environment,
            r#"{"name":"derived","cookbook_versions":{"nginx":"~> 1.0"}}"#,
            &creator,
        )
        .await
        .unwrap();

    let mut snapshot = store.export_snapshot().await.unwrap();
    snapshot
        .cookbook_versions
        .iter_mut()
        .find(|version| version.name == cookbook)
        .expect("seeded cookbook version")
        .meta_deps = None;

    let (scratch_name, scratch_url) = create_scratch_database(&url, &suffix).await;
    let target = PostgresStore::connect(&scratch_url)
        .await
        .expect("connect to derived snapshot target");
    target.import_snapshot(&snapshot).await.unwrap();

    let version = target
        .find_cookbook_version(&org.id, &cookbook, "1.0.0")
        .await
        .unwrap()
        .expect("imported version");
    assert_eq!(
        version.meta_deps.as_deref(),
        Some(r#"{"nginx":">= 0.0.0"}"#)
    );
    let environment = target
        .find_environment(&org.id, &environment)
        .await
        .unwrap()
        .expect("imported environment");
    assert_eq!(
        environment.cookbook_constraints.as_deref(),
        Some(r#"{"nginx":"~> 1.0"}"#)
    );

    drop(target);
    drop_scratch_database(&url, &scratch_name).await;
}

#[tokio::test]
async fn migration_adds_the_environment_constraints_column() {
    let Some(url) = test_url() else {
        eprintln!(
            "SKIP: MICROWAVE_TEST_POSTGRES_URL is not set; start a disposable \
             PostgreSQL with scripts/run-postgres-tests.sh"
        );
        return;
    };
    let suffix = suffix();

    // A fresh database gets the column straight from the embedded schema.
    let (name, fresh_url) = create_scratch_database(&url, &format!("{suffix}-fresh")).await;
    let store = PostgresStore::connect(&fresh_url)
        .await
        .expect("migrate fresh scratch database");
    assert!(
        environment_constraints_column_exists(store.pool()).await,
        "fresh database is missing environments.cookbook_constraints"
    );

    // A database created before the column existed gains it on the next
    // migration run, which must stay idempotent.
    sqlx::query("ALTER TABLE environments DROP COLUMN cookbook_constraints")
        .execute(store.pool())
        .await
        .expect("drop the column to simulate an older database");
    assert!(!environment_constraints_column_exists(store.pool()).await);
    store.migrate().await.expect("re-run the migration");
    assert!(
        environment_constraints_column_exists(store.pool()).await,
        "re-running the migration did not restore the column"
    );
    store.migrate().await.expect("migration stays idempotent");

    drop(store);
    drop_scratch_database(&url, &name).await;
}

#[tokio::test]
async fn import_target_counts_starts_empty_and_counts_orgs() {
    let Some(url) = test_url() else {
        eprintln!(
            "SKIP: MICROWAVE_TEST_POSTGRES_URL is not set; start a disposable \
             PostgreSQL with scripts/run-postgres-tests.sh"
        );
        return;
    };
    let suffix = suffix();
    let (name, scratch_url) = create_scratch_database(&url, &suffix).await;
    let store = PostgresStore::connect(&scratch_url)
        .await
        .expect("connect to fresh scratch database");

    assert_eq!(
        store.import_target_counts().await.unwrap(),
        ImportTargetCounts::default()
    );

    store
        .create_org(&format!("counts-org-{suffix}"), "Counts Org")
        .await
        .unwrap();
    let counts = store.import_target_counts().await.unwrap();
    assert_eq!(counts.orgs, 1);
    assert_eq!(counts.users, 0);

    drop(store);
    drop_scratch_database(&url, &name).await;
}

async fn environment_constraints_column_exists(pool: &sqlx::PgPool) -> bool {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (
             SELECT 1 FROM information_schema.columns
             WHERE table_schema = current_schema()
               AND table_name = 'environments'
               AND column_name = 'cookbook_constraints'
         )",
    )
    .fetch_one(pool)
    .await
    .expect("query the environment columns")
}

fn database_url_with_name(url: &str, name: &str) -> String {
    let (base, query) = match url.split_once('?') {
        Some((base, query)) => (base, format!("?{query}")),
        None => (url, String::new()),
    };
    let prefix = match base.rfind('/') {
        Some(index) => &base[..=index],
        None => base,
    };
    format!("{prefix}{name}{query}")
}

async fn create_scratch_database(base_url: &str, suffix: &str) -> (String, String) {
    let name = format!("snapshot_{suffix}").replace('-', "_");
    let pool = sqlx::PgPool::connect(base_url)
        .await
        .expect("connect to configured PostgreSQL");
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE \"{name}\"")))
        .execute(&pool)
        .await
        .expect("create scratch database");
    pool.close().await;
    let url = database_url_with_name(base_url, &name);
    (name, url)
}

async fn drop_scratch_database(base_url: &str, name: &str) {
    let pool = sqlx::PgPool::connect(base_url)
        .await
        .expect("connect to configured PostgreSQL");
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE \"{name}\" WITH (FORCE)"
    )))
    .execute(&pool)
    .await
    .expect("drop scratch database");
    pool.close().await;
}
