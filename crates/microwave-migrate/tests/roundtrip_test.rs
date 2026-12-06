//! Export and import round trips for snapshots, archives, and secrets.

use microwave_authz::create_organization;
use microwave_migrate::{
    export, export_archive, export_archive_with_private_keys, export_with_options, import,
    import_archive, import_archive_with_private_keys, MigrateError, PrivateKeyExportOptions,
    PrivateKeyImportOptions, SecretExport,
};
use microwave_store::{
    ActorType, Admin, Compression, Confidential, Frozen, MaintenanceMode, NewNode, Permission,
    RefreshToken, SqliteStore, Validator,
};
use serde_json::Value;
use std::io::Read;
use std::path::Path;

const PUBLIC_KEY: &str = include_str!("../../microwave-crypto/tests/fixtures/test_key_pub.pem");
const PRIVATE_KEY: &str = include_str!("../../microwave-crypto/tests/fixtures/test_key.pem");

const NODE_BODY: &str = r#"{"name":"web1","json_class":"Chef::Node","chef_type":"node","chef_environment":"_default","run_list":["role[web]"],"normal":{"tags":["blue"]}}"#;
const ROLE_BODY: &str = r#"{"name":"web","json_class":"Chef::Role","chef_type":"role","run_list":["recipe[app::default]"],"default_attributes":{},"override_attributes":{}}"#;
const ENVIRONMENT_BODY: &str = r#"{"name":"production","json_class":"Chef::Environment","chef_type":"environment","cookbook_versions":{},"default_attributes":{"tier":"prod"},"override_attributes":{}}"#;
const DATA_BAG_ITEM_BODY: &str =
    r#"{"id":"database","host":"db.example.com","password":"from-a-secret-store"}"#;
const COOKBOOK_MANIFEST: &str = r#"{"name":"app-1.2.3","cookbook_name":"app","version":"1.2.3","recipes":[{"name":"default.rb","path":"recipes/default.rb","checksum":"0123456789abcdef0123456789abcdef","specificity":"default"}]}"#;
const POLICY_BODY: &str = r#"{"name":"app","revision_id":"rev1","run_list":["recipe[app::default]"],"cookbook_locks":{}}"#;
const CHECKSUM: &str = "0123456789abcdef0123456789abcdef";

fn database(dir: &Path) -> std::path::PathBuf {
    dir.join("microwave.db")
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "a single ordered end-to-end scenario; the step order is part of the behaviour under test"
)]
async fn exported_snapshot_round_trips_identity_authz_and_objects() {
    let source_dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&database(source_dir.path())).unwrap();

    let pivotal = store
        .create_user(
            "pivotal",
            "pivotal@example.com",
            "bcrypt",
            "pivotal-hash",
            "pivotal-salt",
            Admin::Yes,
        )
        .unwrap();
    let alice = store
        .create_user(
            "alice",
            "alice@example.com",
            "sha1+bcrypt",
            "alice-hash",
            "alice-salt",
            Admin::No,
        )
        .unwrap();
    let bob = store
        .create_user(
            "bob",
            "bob@example.com",
            "erlang-bcrypt-0.5.0",
            "bob-hash",
            "bob-salt",
            Admin::No,
        )
        .unwrap();

    store
        .add_actor_key(&alice.id, ActorType::User, "default", PUBLIC_KEY)
        .unwrap();

    let acme = create_organization(
        &store,
        "acme",
        "Acme Corp",
        &alice.id,
        &alice.authz_id,
        None,
    )
    .await
    .unwrap();
    let beta = create_organization(&store, "beta", "Beta Inc", &bob.id, &bob.authz_id, None)
        .await
        .unwrap();

    let web = store
        .create_client(&acme.id, "web", Validator::No, Admin::No)
        .unwrap();
    store
        .add_actor_key(&web.id, ActorType::Client, "default", PUBLIC_KEY)
        .unwrap();
    let ci = store
        .create_client(&beta.id, "ci", Validator::Yes, Admin::No)
        .unwrap();

    let node = store
        .create_node(
            &acme.id,
            NewNode {
                name: "web1",
                body: NODE_BODY,
                environment: "_default",
                policy_name: None,
                policy_group: None,
                creator_authz_id: &alice.authz_id,
            },
        )
        .unwrap();
    store
        .set_acl(&node.authz_id, Permission::Read, Some(&bob.authz_id), None)
        .unwrap();
    let ops = store.create_group_for_org(&acme.id, "ops").unwrap();
    let ops_nested = store.create_group_for_org(&acme.id, "ops-nested").unwrap();
    store
        .add_group_child(&ops.authz_id, &ops_nested.authz_id)
        .unwrap();
    store
        .add_group_member(&ops_nested.authz_id, &bob.authz_id)
        .unwrap();
    store
        .set_acl(
            &node.authz_id,
            Permission::Update,
            None,
            Some(&ops.authz_id),
        )
        .unwrap();

    let role = store
        .create_role(&acme.id, "web", ROLE_BODY, &alice.authz_id)
        .unwrap();
    let environment = store
        .create_environment(&acme.id, "production", ENVIRONMENT_BODY, &alice.authz_id)
        .unwrap();
    let data_bag = store
        .create_data_bag(&acme.id, "secrets", &alice.authz_id)
        .unwrap();
    let data_bag_item = store
        .create_data_bag_item(&acme.id, "secrets", "database", DATA_BAG_ITEM_BODY)
        .unwrap();

    let (sandbox, _) = store
        .create_sandbox(&acme.id, &[CHECKSUM.to_string()])
        .unwrap();
    store.commit_sandbox(&acme.id, &sandbox).unwrap();
    let cookbook = store
        .create_cookbook_version(
            &acme.id,
            "app",
            "1.2.3",
            COOKBOOK_MANIFEST,
            &[CHECKSUM.to_string()],
            Frozen::No,
            &alice.authz_id,
        )
        .unwrap();
    let source_association = store
        .associate_policy_revision(
            &acme.id,
            "production",
            "app",
            "rev1",
            POLICY_BODY,
            "{}",
            &alice.authz_id,
        )
        .unwrap()
        .0;
    let source_policy = store.find_policy(&acme.id, "app").unwrap().unwrap();
    let source_revision = store
        .find_policy_revision(&acme.id, "app", "rev1")
        .unwrap()
        .unwrap();
    let oauth_application = store
        .create_oauth_application(
            "Supermarket",
            "https://supermarket.example.com/auth/chef/callback",
            "openid profile",
            Confidential::Yes,
        )
        .unwrap();

    let snapshot_path = source_dir.path().join("snapshot.json");
    export_with_options(source_dir.path(), &snapshot_path, SecretExport::Include).unwrap();
    let document: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&snapshot_path).unwrap()).unwrap();
    assert_eq!(document["format"], "microwave-server-snapshot");
    assert_eq!(document["version"], 1);
    assert_eq!(document["source"]["kind"], "local-store");
    assert_eq!(document["secrets_included"], true);
    assert_eq!(
        document["data"]["oauth_applications"][0]["secret"],
        oauth_application.secret
    );
    assert_eq!(
        document["data"]["users"]
            .as_array()
            .unwrap()
            .iter()
            .find(|user| user["username"] == "alice")
            .unwrap()["password_hash"],
        "alice-hash"
    );

    drop(store);
    let target_dir = tempfile::tempdir().unwrap();
    import(target_dir.path(), &snapshot_path).unwrap();
    let imported = SqliteStore::open(&database(target_dir.path())).unwrap();

    let imported_alice = imported.find_user("alice").unwrap().unwrap();
    assert_eq!(imported_alice.id, alice.id);
    assert_eq!(imported_alice.authz_id, alice.authz_id);
    assert_eq!(imported_alice.password_hash, "alice-hash");
    assert_eq!(imported_alice.password_salt, "alice-salt");
    assert_eq!(imported_alice.hash_type, "sha1+bcrypt");
    assert_eq!(imported_alice.created_at, alice.created_at);
    assert_eq!(imported_alice.updated_at, alice.updated_at);

    let imported_pivotal = imported.find_user("pivotal").unwrap().unwrap();
    assert!(imported_pivotal.admin);
    assert_eq!(imported_pivotal.id, pivotal.id);

    let imported_acme = imported.find_org("acme").unwrap().unwrap();
    assert_eq!(imported_acme.id, acme.id);
    assert_eq!(imported_acme.authz_id, acme.authz_id);
    assert_eq!(imported_acme.full_name, "Acme Corp");
    assert_eq!(imported_acme.created_at, acme.created_at);
    assert_eq!(imported.find_org("beta").unwrap().unwrap().id, beta.id);
    assert_eq!(imported.list_orgs().unwrap().len(), 2);
    assert_eq!(imported.list_users().unwrap().len(), 3);
    assert_eq!(
        imported
            .list_org_users(&imported_acme.id)
            .unwrap()
            .iter()
            .map(|user| user.username.as_str())
            .collect::<Vec<_>>(),
        vec!["alice"]
    );

    let imported_web = imported
        .find_client(&imported_acme.id, "web")
        .unwrap()
        .unwrap();
    assert_eq!(imported_web.id, web.id);
    assert_eq!(imported_web.authz_id, web.authz_id);
    assert!(!imported_web.validator);
    let imported_ci = imported.find_client(&beta.id, "ci").unwrap().unwrap();
    assert_eq!(imported_ci.id, ci.id);
    assert!(imported_ci.validator);

    let user_key = imported
        .find_actor_key(&alice.id, ActorType::User, "default")
        .unwrap()
        .unwrap();
    assert_eq!(user_key.public_key, PUBLIC_KEY);
    let client_key = imported
        .find_actor_key(&web.id, ActorType::Client, "default")
        .unwrap()
        .unwrap();
    assert_eq!(client_key.public_key, PUBLIC_KEY);

    let imported_node = imported.find_node(&acme.id, "web1").unwrap().unwrap();
    assert_eq!(imported_node.id, node.id);
    assert_eq!(imported_node.authz_id, node.authz_id);
    assert_eq!(imported_node.serialized_object, NODE_BODY);
    assert_eq!(imported_node.created_at, node.created_at);
    assert!(imported
        .check_permission(&bob.authz_id, &imported_node.authz_id, Permission::Read)
        .unwrap());
    assert!(!imported
        .check_permission(&bob.authz_id, &imported_node.authz_id, Permission::Create)
        .unwrap());
    // The nested group (bob -> ops-nested -> ops) and its ACL survive.
    assert!(imported
        .check_permission(&bob.authz_id, &imported_node.authz_id, Permission::Update)
        .unwrap());

    let imported_role = imported.find_role(&acme.id, "web").unwrap().unwrap();
    assert_eq!(imported_role.id, role.id);
    assert_eq!(imported_role.authz_id, role.authz_id);
    assert_eq!(imported_role.serialized_object, ROLE_BODY);
    let imported_environment = imported
        .find_environment(&acme.id, "production")
        .unwrap()
        .unwrap();
    assert_eq!(imported_environment.id, environment.id);
    assert_eq!(imported_environment.serialized_object, ENVIRONMENT_BODY);
    assert_eq!(
        imported
            .find_data_bag(&acme.id, "secrets")
            .unwrap()
            .unwrap()
            .id,
        data_bag.id
    );
    let imported_item = imported
        .find_data_bag_item(&acme.id, "secrets", "database")
        .unwrap()
        .unwrap();
    assert_eq!(imported_item.id, data_bag_item.id);
    assert_eq!(imported_item.serialized_object, DATA_BAG_ITEM_BODY);
    assert!(imported.checksum_exists(&acme.id, CHECKSUM).unwrap());

    let imported_cookbook = imported
        .find_cookbook_version(&acme.id, "app", "1.2.3")
        .unwrap()
        .unwrap();
    assert_eq!(imported_cookbook.id, cookbook.id);
    assert_eq!(imported_cookbook.authz_id, cookbook.authz_id);
    assert_eq!(imported_cookbook.manifest, COOKBOOK_MANIFEST);
    assert_eq!(imported_cookbook.checksums, vec![CHECKSUM.to_string()]);
    assert_eq!(imported_cookbook.created_at, cookbook.created_at);

    let imported_policy = imported.find_policy(&acme.id, "app").unwrap().unwrap();
    assert_eq!(imported_policy.id, source_policy.id);
    assert_eq!(imported_policy.authz_id, source_policy.authz_id);
    let imported_revision = imported
        .find_policy_revision(&acme.id, "app", "rev1")
        .unwrap()
        .unwrap();
    assert_eq!(imported_revision.id, source_revision.id);
    assert_eq!(imported_revision.serialized_object, POLICY_BODY);
    let association = imported
        .find_policy_group_association(&acme.id, "production", "app")
        .unwrap()
        .unwrap();
    assert_eq!(association.id, source_association.id);
    assert_eq!(association.revision_id, "rev1");
    assert_eq!(association.serialized_object, POLICY_BODY);

    let imported_oauth = imported.list_oauth_applications().unwrap();
    assert_eq!(imported_oauth.len(), 1);
    assert_eq!(imported_oauth[0].id, oauth_application.id);
    assert_eq!(imported_oauth[0].uid, oauth_application.uid);

    // Re-importing is safe and does not duplicate rows.
    import(target_dir.path(), &snapshot_path).unwrap();
    let imported_again = SqliteStore::open(&database(target_dir.path())).unwrap();
    assert_eq!(imported_again.list_users().unwrap().len(), 3);
    assert_eq!(imported_again.list_orgs().unwrap().len(), 2);
    assert_eq!(imported_again.list_nodes(&acme.id).unwrap().len(), 1);
    assert_eq!(
        imported_again
            .list_cookbook_versions(&acme.id)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn export_never_contains_plaintext_passwords_or_private_keys() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&database(dir.path())).unwrap();
    store
        .create_user(
            "alice",
            "alice@example.com",
            "bcrypt",
            "$2b$12$stored-hash",
            "stored-salt",
            Admin::No,
        )
        .unwrap();
    // Simulate key and password files living in the data directory. The
    // exporter must only read database rows, never adjacent secret material.
    std::fs::write(dir.path().join("alice.pem"), PRIVATE_KEY).unwrap();
    std::fs::write(dir.path().join("pivotal.password"), "super-secret-login").unwrap();

    let snapshot_path = dir.path().join("snapshot.json");
    export(dir.path(), &snapshot_path).unwrap();
    let text = std::fs::read_to_string(&snapshot_path).unwrap();

    assert!(!text.contains("BEGIN RSA PRIVATE KEY"));
    assert!(!text.contains("BEGIN PRIVATE KEY"));
    assert!(!text.contains("private_key"));
    assert!(!text.contains("super-secret-login"));
    assert!(!text.contains("password\":"));
    assert!(text.contains("$2b$12$stored-hash"));
    assert!(text.contains("stored-salt"));
    assert!(text.contains("\"hash_type\": \"bcrypt\""));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&snapshot_path)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[test]
fn rejects_malformed_and_unsupported_snapshots() {
    let dir = tempfile::tempdir().unwrap();
    let snapshot_path = dir.path().join("snapshot.json");

    std::fs::write(&snapshot_path, "{ not json").unwrap();
    let error = import(dir.path(), &snapshot_path).unwrap_err();
    assert!(matches!(error, MigrateError::InvalidJson(_)));

    std::fs::write(
        &snapshot_path,
        r#"{"format":"microwave-server-snapshot","version":999,"generated_at":"2026-10-24T00:00:00Z","source":{"kind":"local-store"},"data":{}}"#,
    )
    .unwrap();
    let error = import(dir.path(), &snapshot_path).unwrap_err();
    assert!(matches!(
        error,
        MigrateError::UnsupportedVersion {
            found: 999,
            supported: 1
        }
    ));

    std::fs::write(
        &snapshot_path,
        r#"{"format":"some-other-tool","version":1,"generated_at":"2026-10-24T00:00:00Z","source":{"kind":"local-store"},"data":{}}"#,
    )
    .unwrap();
    let error = import(dir.path(), &snapshot_path).unwrap_err();
    assert!(matches!(error, MigrateError::UnsupportedFormat(_)));
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "a single ordered end-to-end scenario; the step order is part of the behaviour under test"
)]
fn safe_export_redacts_secrets_and_include_secrets_round_trips_them() {
    let source = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&database(source.path())).unwrap();
    let org = store.create_org("secure", "Secure Org").unwrap();
    store
        .set_secret("bookshelf", "secret_access_key", "bookshelf-secret")
        .unwrap();
    store.set_kv("custom:flag", "custom-value").unwrap();
    store
        .set_maintenance_enabled(MaintenanceMode::Enabled)
        .unwrap();
    let application = store
        .create_oauth_application(
            "Portal",
            "https://portal.example.com/cb",
            "openid",
            Confidential::Yes,
        )
        .unwrap();
    let grant = store
        .create_oauth_access_grant(
            "resource-owner",
            application.id,
            "https://portal.example.com/cb",
            "openid",
            300,
        )
        .unwrap();
    let token = store
        .create_oauth_access_token(
            "resource-owner",
            application.id,
            "openid",
            Some(3600),
            RefreshToken::Include,
        )
        .unwrap();
    let refresh_token = token.refresh_token.clone().unwrap();
    let (sandbox_id, _) = store.create_sandbox(&org.id, &[]).unwrap();
    let sandbox_created_at = store
        .sandbox_created_at(&org.id, &sandbox_id)
        .unwrap()
        .unwrap();
    drop(store);

    let connection = rusqlite::Connection::open(database(source.path())).unwrap();
    connection
        .execute(
            "INSERT INTO telemetry (property, event_timestamp) VALUES ('usage', '2026-10-25T00:00:00Z')",
            [],
        )
        .unwrap();
    drop(connection);

    let safe = source.path().join("safe.json");
    export(source.path(), &safe).unwrap();
    let safe_text = std::fs::read_to_string(&safe).unwrap();
    for secret in [
        application.secret.as_str(),
        grant.token.as_str(),
        token.token.as_str(),
        refresh_token.as_str(),
        "bookshelf-secret",
        "custom-value",
    ] {
        assert!(
            !safe_text.contains(secret),
            "safe export leaked secret {secret:?}"
        );
    }
    let document: Value = serde_json::from_str(&safe_text).unwrap();
    assert_eq!(document["secrets_included"], false);
    // The maintenance flag is functional state and survives; every other row
    // (custom data, secrets, sessions) is dropped.
    assert_eq!(
        document["data"]["kvpair"],
        serde_json::json!([{
            "key": "maintenance:enabled",
            "value": "true",
            "updated_at": document["data"]["kvpair"][0]["updated_at"],
        }])
    );
    assert_eq!(
        document["data"]["oauth_access_grants"],
        serde_json::json!([])
    );
    assert_eq!(
        document["data"]["oauth_access_tokens"],
        serde_json::json!([])
    );
    assert_eq!(document["data"]["oauth_applications"][0]["secret"], "");
    assert_eq!(document["data"]["sandboxes"].as_array().unwrap().len(), 1);
    assert_eq!(document["data"]["telemetry"].as_array().unwrap().len(), 1);

    let safe_target = tempfile::tempdir().unwrap();
    import(safe_target.path(), &safe).unwrap();
    let imported = SqliteStore::open(&database(safe_target.path())).unwrap();
    assert!(imported
        .get_secret("bookshelf", "secret_access_key")
        .unwrap()
        .is_none());
    assert!(imported.get_kv("custom:flag").unwrap().is_none());
    // The maintenance flag is functional state, not a credential, so a safe
    // migration keeps it instead of silently re-enabling the server.
    assert!(imported.maintenance_enabled().unwrap());
    assert!(imported
        .find_oauth_access_grant(&grant.token)
        .unwrap()
        .is_none());
    assert!(imported
        .find_oauth_access_token(&token.token)
        .unwrap()
        .is_none());
    assert_eq!(
        imported
            .find_oauth_application(application.id)
            .unwrap()
            .unwrap()
            .secret,
        ""
    );
    assert!(imported.sandbox_exists(&org.id, &sandbox_id).unwrap());
    assert_eq!(
        imported.sandbox_created_at(&org.id, &sandbox_id).unwrap(),
        Some(sandbox_created_at.clone())
    );
    drop(imported);

    let full = source.path().join("full.json");
    export_with_options(source.path(), &full, SecretExport::Include).unwrap();
    let full_document: Value =
        serde_json::from_str(&std::fs::read_to_string(&full).unwrap()).unwrap();
    assert_eq!(full_document["secrets_included"], true);

    let full_target = tempfile::tempdir().unwrap();
    import(full_target.path(), &full).unwrap();
    let restored = SqliteStore::open(&database(full_target.path())).unwrap();
    assert_eq!(
        restored
            .get_secret("bookshelf", "secret_access_key")
            .unwrap()
            .as_deref(),
        Some("bookshelf-secret")
    );
    assert_eq!(
        restored.get_kv("custom:flag").unwrap().as_deref(),
        Some("custom-value")
    );
    assert!(restored.maintenance_enabled().unwrap());
    assert_eq!(
        restored
            .find_oauth_application(application.id)
            .unwrap()
            .unwrap()
            .secret,
        application.secret
    );
    let restored_grant = restored
        .find_oauth_access_grant(&grant.token)
        .unwrap()
        .unwrap();
    assert_eq!(restored_grant.id, grant.id);
    assert_eq!(restored_grant.created_at, grant.created_at);
    let restored_token = restored
        .find_oauth_access_token(&token.token)
        .unwrap()
        .unwrap();
    assert_eq!(restored_token.id, token.id);
    assert_eq!(
        restored_token.refresh_token.as_deref(),
        Some(refresh_token.as_str())
    );
    assert_eq!(restored_token.created_at, token.created_at);
    assert_eq!(
        restored.sandbox_created_at(&org.id, &sandbox_id).unwrap(),
        Some(sandbox_created_at)
    );

    let connection = rusqlite::Connection::open(database(full_target.path())).unwrap();
    let telemetry: Vec<(String, String)> = {
        let mut statement = connection
            .prepare("SELECT property, event_timestamp FROM telemetry ORDER BY property")
            .unwrap();
        let rows = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap();
        rows.collect::<Result<Vec<_>, _>>().unwrap()
    };
    assert_eq!(
        telemetry,
        vec![("usage".to_string(), "2026-10-25T00:00:00Z".to_string())]
    );
    drop(connection);

    // Importing a safe snapshot into an existing store must not erase secrets
    // that the safe snapshot omitted or blanked.
    import(full_target.path(), &safe).unwrap();
    let preserved = SqliteStore::open(&database(full_target.path())).unwrap();
    assert_eq!(
        preserved
            .find_oauth_application(application.id)
            .unwrap()
            .unwrap()
            .secret,
        application.secret
    );
    assert_eq!(
        preserved
            .get_secret("bookshelf", "secret_access_key")
            .unwrap()
            .as_deref(),
        Some("bookshelf-secret")
    );
    assert!(preserved
        .find_oauth_access_token(&token.token)
        .unwrap()
        .is_some());
    drop(preserved);

    // A second import of the full snapshot is idempotent.
    import(full_target.path(), &full).unwrap();
    let again = SqliteStore::open(&database(full_target.path())).unwrap();
    let connection = rusqlite::Connection::open(database(full_target.path())).unwrap();
    let count: i64 = connection
        .query_row("SELECT COUNT(*) FROM telemetry", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 1);
    assert_eq!(
        again
            .find_oauth_access_token(&token.token)
            .unwrap()
            .unwrap()
            .id,
        token.id
    );
}

fn telemetry_rows(database: &Path) -> Vec<(String, String)> {
    let connection = rusqlite::Connection::open(database).expect("open failed");
    let mut statement = connection
        .prepare("SELECT property, event_timestamp FROM telemetry ORDER BY property")
        .expect("prepare failed");
    let rows = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("query_map failed");
    rows.collect::<Result<Vec<_>, _>>().expect("value failed")
}

#[test]
fn telemetry_import_merges_and_preserves_local_rows() {
    let source = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&database(source.path())).unwrap();
    store
        .create_org("telemetry-merge", "Telemetry Merge")
        .unwrap();
    let connection = rusqlite::Connection::open(database(source.path())).unwrap();
    connection
        .execute(
            "INSERT INTO telemetry (property, event_timestamp) VALUES ('source-event', '2026-10-25T00:00:00Z')",
            [],
        )
        .unwrap();
    drop(connection);
    drop(store);
    let snapshot = source.path().join("telemetry.json");
    export(source.path(), &snapshot).unwrap();

    let target = tempfile::tempdir().unwrap();
    let target_store = SqliteStore::open(&database(target.path())).unwrap();
    let connection = rusqlite::Connection::open(database(target.path())).unwrap();
    connection
        .execute(
            "INSERT INTO telemetry (property, event_timestamp) VALUES ('local-event', '2026-10-24T00:00:00Z')",
            [],
        )
        .unwrap();
    drop(connection);
    drop(target_store);

    import(target.path(), &snapshot).unwrap();
    assert_eq!(
        telemetry_rows(&database(target.path())),
        vec![
            (
                "local-event".to_string(),
                "2026-10-24T00:00:00Z".to_string()
            ),
            (
                "source-event".to_string(),
                "2026-10-25T00:00:00Z".to_string()
            ),
        ]
    );
    import(target.path(), &snapshot).unwrap();
    assert_eq!(telemetry_rows(&database(target.path())).len(), 2);
}

#[test]
fn archive_round_trips_snapshot_and_bookshelf_blob() {
    let source = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&database(source.path())).unwrap();
    let org = store.create_org("archive", "Archive Org").unwrap();
    drop(store);

    let blob_dir = source
        .path()
        .join("bookshelf")
        .join(format!("organization-{}", org.id));
    std::fs::create_dir_all(&blob_dir).unwrap();
    let blob = blob_dir.join("checksum-0123456789abcdef0123456789abcdef");
    std::fs::write(&blob, b"cookbook-bytes").unwrap();

    let archive = source.path().join("migration.tar.gz");
    export_archive(source.path(), &archive).unwrap();
    assert!(archive.is_file());

    let target = tempfile::tempdir().unwrap();
    import_archive(target.path(), &archive).unwrap();
    let restored = SqliteStore::open(&database(target.path())).unwrap();
    assert_eq!(restored.find_org("archive").unwrap().unwrap().id, org.id);
    let restored_blob = target
        .path()
        .join("bookshelf")
        .join(format!("organization-{}", org.id))
        .join("checksum-0123456789abcdef0123456789abcdef");
    assert_eq!(std::fs::read(restored_blob).unwrap(), b"cookbook-bytes");
}

fn write_private_fixture(path: &Path, contents: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create_dir_all failed");
    }
    std::fs::write(path, contents).expect("write failed");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .expect("set_permissions failed");
    }
}

fn archive_entries(path: &Path) -> Vec<(String, Vec<u8>, u32)> {
    let file = std::fs::File::open(path).expect("open failed");
    let decoder = flate2::read::GzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);
    let mut entries = Vec::new();
    for entry in archive.entries().expect("entries failed") {
        let mut entry = entry.expect("entry failed");
        let name = entry
            .path()
            .expect("path failed")
            .to_string_lossy()
            .into_owned();
        let mode = entry.header().mode().expect("mode failed");
        let mut data = Vec::new();
        entry.read_to_end(&mut data).expect("read_to_end failed");
        entries.push((name, data, mode));
    }
    entries
}

#[test]
fn archive_excludes_private_files_by_default() {
    let source = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&database(source.path())).unwrap();
    store
        .create_org("private-default", "Private Default")
        .unwrap();
    drop(store);
    write_private_fixture(&source.path().join("pivotal.pem"), b"PIVOTAL-MARKER");
    write_private_fixture(
        &source.path().join("private-chef-secrets.json"),
        b"SECRETS-MARKER",
    );
    write_private_fixture(&source.path().join("webui_priv.pem"), b"WEBUI-MARKER");
    write_private_fixture(&source.path().join("notes.txt"), b"NOT-A-KEY");

    let archive = source.path().join("safe.tar.gz");
    export_archive(source.path(), &archive).unwrap();
    let entries = archive_entries(&archive);
    assert!(!entries
        .iter()
        .any(|(name, _, _)| name.starts_with("secrets/")));
    let payload = entries
        .iter()
        .flat_map(|(_, data, _)| data.iter().copied())
        .collect::<Vec<_>>();
    let payload = String::from_utf8_lossy(&payload);
    for marker in [
        "PIVOTAL-MARKER",
        "SECRETS-MARKER",
        "WEBUI-MARKER",
        "NOT-A-KEY",
    ] {
        assert!(!payload.contains(marker), "archive leaked {marker}");
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "a single ordered end-to-end scenario; the step order is part of the behaviour under test"
)]
fn archive_private_keys_round_trip_to_data_dir_and_tls_paths() {
    let source = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&database(source.path())).unwrap();
    store
        .create_org("private-roundtrip", "Private Roundtrip")
        .unwrap();
    drop(store);
    write_private_fixture(&source.path().join("pivotal.pem"), b"PIVOTAL-MARKER");
    write_private_fixture(&source.path().join("pivotal.password"), b"PASSWORD-MARKER");
    write_private_fixture(
        &source.path().join("objectstore.secret"),
        b"OBJECTSTORE-MARKER",
    );
    write_private_fixture(
        &source.path().join("private-chef-secrets.json"),
        b"CHEF-SECRETS-MARKER",
    );
    write_private_fixture(&source.path().join("oc_id_priv.pem"), b"OC-ID-MARKER");
    write_private_fixture(&source.path().join("notes.txt"), b"NOT-A-KEY");
    let tls_source = tempfile::tempdir().unwrap();
    let cert_source = tls_source.path().join("tls/site.crt");
    let key_source = tls_source.path().join("tls/site.key");
    write_private_fixture(&cert_source, b"CERT-MARKER");
    write_private_fixture(&key_source, b"TLS-KEY-MARKER");

    let archive = source.path().join("private.tar.gz");
    let export_options = PrivateKeyExportOptions {
        data_dir: Some(source.path().to_path_buf()),
        tls_cert_path: Some(cert_source),
        tls_key_path: Some(key_source),
    };
    export_archive_with_private_keys(
        source.path(),
        &archive,
        SecretExport::Omit,
        Some(&export_options),
    )
    .unwrap();

    let entries = archive_entries(&archive);
    let manifest_entry = entries
        .iter()
        .find(|(name, _, _)| name == "secrets/manifest.json")
        .expect("secrets manifest is present");
    let manifest: Value = serde_json::from_slice(&manifest_entry.1).unwrap();
    assert_eq!(manifest["format"], "microwave-migrate-private-files");
    assert_eq!(manifest["version"], 1);
    assert_eq!(manifest["entries"].as_array().unwrap().len(), 7);
    for expected in [
        "pivotal.pem",
        "pivotal.password",
        "objectstore.secret",
        "private-chef-secrets.json",
        "oc_id_priv.pem",
        "site.crt",
        "site.key",
    ] {
        assert!(
            entries.iter().any(|(name, _, mode)| {
                name.starts_with("secrets/files/") && name.ends_with(expected) && *mode == 0o600
            }),
            "missing private archive entry {expected}"
        );
    }
    assert!(!entries
        .iter()
        .any(|(name, _, _)| name.ends_with("notes.txt")));
    assert!(manifest["entries"]
        .as_array()
        .unwrap()
        .iter()
        .all(|entry| entry["mode"] == 0o600));

    let target = tempfile::tempdir().unwrap();
    let target_tls = tempfile::tempdir().unwrap();
    let target_cert = target_tls.path().join("restored/nested/site.crt");
    let target_key = target_tls.path().join("restored/nested/site.key");
    let import_options = PrivateKeyImportOptions {
        force: false,
        secrets_dir: None,
        data_dir: Some(target.path().to_path_buf()),
        tls_cert_path: Some(target_cert.clone()),
        tls_key_path: Some(target_key.clone()),
    };
    import_archive_with_private_keys(
        target.path(),
        &archive,
        Compression::default(),
        &import_options,
    )
    .unwrap();

    assert_eq!(
        std::fs::read(target.path().join("pivotal.pem")).unwrap(),
        b"PIVOTAL-MARKER"
    );
    assert_eq!(
        std::fs::read(target.path().join("pivotal.password")).unwrap(),
        b"PASSWORD-MARKER"
    );
    assert_eq!(
        std::fs::read(target.path().join("objectstore.secret")).unwrap(),
        b"OBJECTSTORE-MARKER"
    );
    assert_eq!(
        std::fs::read(target.path().join("private-chef-secrets.json")).unwrap(),
        b"CHEF-SECRETS-MARKER"
    );
    assert_eq!(
        std::fs::read(target.path().join("oc_id_priv.pem")).unwrap(),
        b"OC-ID-MARKER"
    );
    assert_eq!(std::fs::read(&target_cert).unwrap(), b"CERT-MARKER");
    assert_eq!(std::fs::read(&target_key).unwrap(), b"TLS-KEY-MARKER");
    assert!(!target.path().join("notes.txt").exists());

    let missing_tls = tempfile::tempdir().unwrap();
    let missing_tls_options = PrivateKeyImportOptions {
        force: false,
        secrets_dir: None,
        data_dir: Some(missing_tls.path().to_path_buf()),
        tls_cert_path: None,
        tls_key_path: None,
    };
    let error = import_archive_with_private_keys(
        missing_tls.path(),
        &archive,
        Compression::default(),
        &missing_tls_options,
    )
    .unwrap_err();
    assert!(error.to_string().contains("server.tls.cert_path"));
    assert!(!database(missing_tls.path()).exists());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for path in [
            target.path().join("pivotal.pem"),
            target.path().join("pivotal.password"),
            target.path().join("objectstore.secret"),
            target.path().join("private-chef-secrets.json"),
            target.path().join("oc_id_priv.pem"),
            target_cert,
            target_key,
        ] {
            let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let parent_mode = std::fs::metadata(target_tls.path().join("restored/nested"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(parent_mode, 0o700);
    }
}

#[test]
fn empty_archive_bookshelf_requires_force_over_populated_target() {
    let source = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&database(source.path())).unwrap();
    store
        .create_org("empty-bookshelf", "Empty Bookshelf")
        .unwrap();
    drop(store);
    let archive = source.path().join("empty-bookshelf.tar.gz");
    export_archive(source.path(), &archive).unwrap();

    let target = tempfile::tempdir().unwrap();
    let live_bookshelf = target.path().join("bookshelf");
    std::fs::create_dir_all(&live_bookshelf).unwrap();
    std::fs::write(live_bookshelf.join("live-blob"), b"LIVE-DATA").unwrap();
    let options = PrivateKeyImportOptions {
        data_dir: Some(target.path().to_path_buf()),
        ..PrivateKeyImportOptions::default()
    };
    let error =
        import_archive_with_private_keys(target.path(), &archive, Compression::default(), &options)
            .unwrap_err();
    let message = error.to_string();
    assert!(message.contains("bookshelf is empty"), "{message}");
    assert!(message.contains("--force"), "{message}");
    assert_eq!(
        std::fs::read(live_bookshelf.join("live-blob")).unwrap(),
        b"LIVE-DATA"
    );
    assert!(!database(target.path()).exists());

    let forced = PrivateKeyImportOptions {
        force: true,
        ..options
    };
    import_archive_with_private_keys(target.path(), &archive, Compression::default(), &forced)
        .unwrap();
    assert!(database(target.path()).exists());
    assert!(live_bookshelf.is_dir());
    assert_eq!(std::fs::read_dir(&live_bookshelf).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn archive_bookshelf_replaces_a_symlink_without_following_it() {
    let source = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&database(source.path())).unwrap();
    let org = store
        .create_org("symlink-bookshelf", "Symlink Bookshelf")
        .unwrap();
    drop(store);
    let source_blob_dir = source
        .path()
        .join("bookshelf")
        .join(format!("organization-{}", org.id));
    std::fs::create_dir_all(&source_blob_dir).unwrap();
    std::fs::write(source_blob_dir.join("checksum-new"), b"NEW-DATA").unwrap();
    let archive = source.path().join("symlink-bookshelf.tar.gz");
    export_archive(source.path(), &archive).unwrap();

    let external = tempfile::tempdir().unwrap();
    std::fs::write(external.path().join("old-blob"), b"OLD-DATA").unwrap();
    let target = tempfile::tempdir().unwrap();
    let live_bookshelf = target.path().join("bookshelf");
    std::os::unix::fs::symlink(external.path(), &live_bookshelf).unwrap();

    let options = PrivateKeyImportOptions {
        data_dir: Some(target.path().to_path_buf()),
        ..PrivateKeyImportOptions::default()
    };
    import_archive_with_private_keys(target.path(), &archive, Compression::default(), &options)
        .unwrap();

    let metadata = std::fs::symlink_metadata(&live_bookshelf).unwrap();
    assert!(metadata.is_dir());
    assert!(!metadata.file_type().is_symlink());
    let restored = live_bookshelf
        .join(format!("organization-{}", org.id))
        .join("checksum-new");
    assert_eq!(std::fs::read(restored).unwrap(), b"NEW-DATA");
    assert_eq!(
        std::fs::read(external.path().join("old-blob")).unwrap(),
        b"OLD-DATA"
    );
}

fn write_pivotal_manifest_archive(path: &Path, snapshot: &str) {
    let manifest = serde_json::json!({
        "format": "microwave-migrate-private-files",
        "version": 1,
        "entries": [{
            "kind": "data-dir",
            "archive_path": "secrets/files/0001-pivotal.pem",
            "original_path": "/source/pivotal.pem",
            "relative_path": "pivotal.pem",
            "suggested_name": "pivotal.pem",
            "mode": 384,
        }]
    });
    let manifest_bytes = serde_json::to_vec(&manifest).expect("to_vec failed");
    write_test_archive(
        path,
        &[
            (
                "snapshot.json",
                tar::EntryType::Regular,
                None,
                snapshot.as_bytes(),
            ),
            (
                "secrets/manifest.json",
                tar::EntryType::Regular,
                None,
                &manifest_bytes,
            ),
            (
                "secrets/files/0001-pivotal.pem",
                tar::EntryType::Regular,
                None,
                b"STAGED-KEY",
            ),
        ],
    );
}

#[test]
fn private_files_are_not_committed_when_database_import_fails() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("db-failure.tar.gz");
    let snapshot = serde_json::json!({
        "format": "microwave-server-snapshot",
        "version": 1,
        "generated_at": "2026-10-25T00:00:00Z",
        "source": {"kind": "local-store"},
        "secrets_included": false,
        "data": {
            "users": [
                {"id": "u1", "authz_id": "a1", "username": "duplicate-user"},
                {"id": "u2", "authz_id": "a2", "username": "duplicate-user"}
            ]
        }
    });
    write_pivotal_manifest_archive(&archive, &snapshot.to_string());

    let target = tempfile::tempdir().unwrap();
    let options = PrivateKeyImportOptions {
        data_dir: Some(target.path().to_path_buf()),
        ..PrivateKeyImportOptions::default()
    };
    let error =
        import_archive_with_private_keys(target.path(), &archive, Compression::default(), &options)
            .unwrap_err();
    assert_ne!(error.to_string().len(), 0);
    assert!(!target.path().join("pivotal.pem").exists());
    let staged_temps = std::fs::read_dir(target.path())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
        .count();
    assert_eq!(staged_temps, 0);
    let store = SqliteStore::open(&database(target.path())).unwrap();
    assert!(store.find_user("duplicate-user").unwrap().is_none());
}

#[test]
fn private_restore_preflight_rejects_bad_parent_before_database() {
    let source = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&database(source.path())).unwrap();
    store
        .create_org("private-preflight", "Private Preflight")
        .unwrap();
    drop(store);
    write_private_fixture(&source.path().join("pivotal.pem"), b"PIVOTAL");
    let tls_source = tempfile::tempdir().unwrap();
    let cert = tls_source.path().join("site.crt");
    let key = tls_source.path().join("site.key");
    write_private_fixture(&cert, b"CERT");
    write_private_fixture(&key, b"KEY");
    let archive = source.path().join("preflight.tar.gz");
    let export_options = PrivateKeyExportOptions {
        data_dir: Some(source.path().to_path_buf()),
        tls_cert_path: Some(cert),
        tls_key_path: Some(key),
    };
    export_archive_with_private_keys(
        source.path(),
        &archive,
        SecretExport::Omit,
        Some(&export_options),
    )
    .unwrap();

    let target = tempfile::tempdir().unwrap();
    let blocker = target.path().join("blocker");
    std::fs::write(&blocker, b"not-a-directory").unwrap();
    let options = PrivateKeyImportOptions {
        data_dir: Some(target.path().to_path_buf()),
        tls_cert_path: Some(blocker.join("cert.pem")),
        tls_key_path: Some(blocker.join("key.pem")),
        ..PrivateKeyImportOptions::default()
    };
    let error =
        import_archive_with_private_keys(target.path(), &archive, Compression::default(), &options)
            .unwrap_err();
    assert!(error.to_string().contains("is not a directory"));
    assert!(!database(target.path()).exists());
    assert!(!target.path().join("pivotal.pem").exists());
    assert_eq!(std::fs::read(&blocker).unwrap(), b"not-a-directory");
}

#[test]
fn archive_private_keys_refuse_overwrite_and_support_secrets_dir() {
    let source = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&database(source.path())).unwrap();
    store.create_org("private-force", "Private Force").unwrap();
    drop(store);
    write_private_fixture(&source.path().join("pivotal.pem"), b"NEW-KEY");
    let archive = source.path().join("private.tar.gz");
    let export_options = PrivateKeyExportOptions {
        data_dir: Some(source.path().to_path_buf()),
        tls_cert_path: None,
        tls_key_path: None,
    };
    export_archive_with_private_keys(
        source.path(),
        &archive,
        SecretExport::Omit,
        Some(&export_options),
    )
    .unwrap();

    let target = tempfile::tempdir().unwrap();
    write_private_fixture(&target.path().join("pivotal.pem"), b"OLD-KEY");
    let import_options = PrivateKeyImportOptions {
        force: false,
        secrets_dir: None,
        data_dir: Some(target.path().to_path_buf()),
        tls_cert_path: None,
        tls_key_path: None,
    };
    let error = import_archive_with_private_keys(
        target.path(),
        &archive,
        Compression::default(),
        &import_options,
    )
    .unwrap_err();
    assert!(error.to_string().contains("--force"));
    assert_eq!(
        std::fs::read(target.path().join("pivotal.pem")).unwrap(),
        b"OLD-KEY"
    );
    assert!(!database(target.path()).exists());

    let forced = PrivateKeyImportOptions {
        force: true,
        ..import_options
    };
    import_archive_with_private_keys(target.path(), &archive, Compression::default(), &forced)
        .unwrap();
    assert_eq!(
        std::fs::read(target.path().join("pivotal.pem")).unwrap(),
        b"NEW-KEY"
    );

    let secrets_dir = tempfile::tempdir().unwrap();
    let separate_data = tempfile::tempdir().unwrap();
    let import_options = PrivateKeyImportOptions {
        force: false,
        secrets_dir: Some(secrets_dir.path().to_path_buf()),
        data_dir: Some(separate_data.path().to_path_buf()),
        tls_cert_path: None,
        tls_key_path: None,
    };
    import_archive_with_private_keys(
        separate_data.path(),
        &archive,
        Compression::default(),
        &import_options,
    )
    .unwrap();
    assert_eq!(
        std::fs::read(secrets_dir.path().join("pivotal.pem")).unwrap(),
        b"NEW-KEY"
    );
    assert!(!separate_data.path().join("pivotal.pem").exists());
}

fn write_test_archive(path: &Path, entries: &[(&str, tar::EntryType, Option<&str>, &[u8])]) {
    let file = std::fs::File::create(path).expect("create failed");
    let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
    let mut builder = tar::Builder::new(encoder);
    for (name, entry_type, link_name, data) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(*entry_type);
        header.set_size(u64::try_from(data.len()).expect("a byte length always fits in u64"));
        header.set_mode(0o644);
        header.set_mtime(0);
        let bytes = name.as_bytes();
        header.as_gnu_mut().expect("as_gnu_mut failed").name[..bytes.len()].copy_from_slice(bytes);
        if let Some(link_name) = link_name {
            header
                .set_link_name(link_name)
                .expect("set_link_name failed");
        }
        header.set_cksum();
        builder.append(&header, *data).expect("append failed");
    }
    let encoder = builder
        .into_inner()
        .expect("the encoder must be recoverable");
    encoder
        .finish()
        .expect("finishing the encoder must succeed");
}

fn write_manifest_archive(
    path: &Path,
    kind: &str,
    relative_path: Option<&str>,
    suggested_name: &str,
    original_path: &str,
) {
    let valid_snapshot = r#"{"format":"microwave-server-snapshot","version":1,"generated_at":"2026-10-25T00:00:00Z","source":{"kind":"local-store"},"data":{}}"#;
    let manifest = serde_json::json!({
        "format": "microwave-migrate-private-files",
        "version": 1,
        "entries": [{
            "kind": kind,
            "archive_path": "secrets/files/0001-payload",
            "original_path": original_path,
            "relative_path": relative_path,
            "suggested_name": suggested_name,
            "mode": 384,
        }]
    });
    let manifest_bytes = serde_json::to_vec(&manifest).expect("to_vec failed");
    write_test_archive(
        path,
        &[
            (
                "snapshot.json",
                tar::EntryType::Regular,
                None,
                valid_snapshot.as_bytes(),
            ),
            (
                "secrets/manifest.json",
                tar::EntryType::Regular,
                None,
                &manifest_bytes,
            ),
            (
                "secrets/files/0001-payload",
                tar::EntryType::Regular,
                None,
                b"payload",
            ),
        ],
    );
}

#[test]
fn private_manifest_rejects_non_allowlisted_or_inconsistent_paths() {
    let dir = tempfile::tempdir().unwrap();
    let cases = [
        ("nested/evil.conf", "evil.conf"),
        ("microwave.db", "microwave.db"),
        ("/tmp/evil", "evil"),
        ("../evil", "evil"),
        ("pivotal.pem", "other.pem"),
    ];
    for (index, (relative_path, suggested_name)) in cases.iter().enumerate() {
        let archive = dir.path().join(format!("bad-{index}.tar.gz"));
        write_manifest_archive(
            &archive,
            "data-dir",
            Some(relative_path),
            suggested_name,
            "/source/pivotal.pem",
        );
        let target = tempfile::tempdir().unwrap();
        let error = import_archive(target.path(), &archive).unwrap_err();
        assert!(
            matches!(error, MigrateError::Archive(_)),
            "unexpected error for {relative_path:?}: {error}"
        );
        assert!(!database(target.path()).exists());
        assert!(!target.path().join("nested/evil.conf").exists());
        assert!(!target.path().join("evil").exists());
    }

    let archive = dir.path().join("bad-tls-relative.tar.gz");
    write_manifest_archive(
        &archive,
        "tls-certificate",
        Some("nested/site.crt"),
        "site.crt",
        "/source/site.crt",
    );
    let target = tempfile::tempdir().unwrap();
    let error = import_archive(target.path(), &archive).unwrap_err();
    assert!(matches!(error, MigrateError::Archive(_)));
    assert!(!database(target.path()).exists());
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "a single ordered end-to-end scenario; the step order is part of the behaviour under test"
)]
fn archive_import_rejects_path_traversal_and_symlinks_before_touching_data() {
    let valid_snapshot = r#"{"format":"microwave-server-snapshot","version":1,"generated_at":"2026-10-25T00:00:00Z","source":{"kind":"local-store"},"data":{}}"#;

    let dir = tempfile::tempdir().unwrap();
    let traversal = dir.path().join("traversal.tar.gz");
    write_test_archive(
        &traversal,
        &[
            (
                "snapshot.json",
                tar::EntryType::Regular,
                None,
                valid_snapshot.as_bytes(),
            ),
            ("../escape", tar::EntryType::Regular, None, b"escaped"),
        ],
    );
    let target = tempfile::tempdir().unwrap();
    let error = import_archive(target.path(), &traversal).unwrap_err();
    assert!(matches!(error, MigrateError::Archive(_)));
    assert!(!database(target.path()).exists());
    assert!(!target.path().join("escape").exists());

    let symlink = dir.path().join("symlink.tar.gz");
    write_test_archive(
        &symlink,
        &[
            (
                "snapshot.json",
                tar::EntryType::Regular,
                None,
                valid_snapshot.as_bytes(),
            ),
            (
                "bookshelf/link",
                tar::EntryType::Symlink,
                Some("/etc/passwd"),
                b"",
            ),
        ],
    );
    let target = tempfile::tempdir().unwrap();
    let error = import_archive(target.path(), &symlink).unwrap_err();
    let message = error.to_string();
    assert!(message.contains("symlink"), "unexpected error: {message}");
    assert!(!database(target.path()).exists());
    assert!(!target.path().join("bookshelf").join("link").exists());

    let secret_symlink = dir.path().join("secret-symlink.tar.gz");
    write_test_archive(
        &secret_symlink,
        &[
            (
                "snapshot.json",
                tar::EntryType::Regular,
                None,
                valid_snapshot.as_bytes(),
            ),
            (
                "secrets/files/link",
                tar::EntryType::Symlink,
                Some("/etc/passwd"),
                b"",
            ),
        ],
    );
    let target = tempfile::tempdir().unwrap();
    let error = import_archive(target.path(), &secret_symlink).unwrap_err();
    assert!(error.to_string().contains("symlink"));
    assert!(!database(target.path()).exists());
    assert!(!target.path().join("secrets").exists());

    let absolute = dir.path().join("absolute.tar.gz");
    write_test_archive(
        &absolute,
        &[
            (
                "snapshot.json",
                tar::EntryType::Regular,
                None,
                valid_snapshot.as_bytes(),
            ),
            (
                "/etc/microwave-escape",
                tar::EntryType::Regular,
                None,
                b"escape",
            ),
        ],
    );
    let target = tempfile::tempdir().unwrap();
    let error = import_archive(target.path(), &absolute).unwrap_err();
    assert!(error.to_string().contains("absolute paths"));
    assert!(!database(target.path()).exists());

    let secret_traversal = dir.path().join("secret-traversal.tar.gz");
    write_test_archive(
        &secret_traversal,
        &[
            (
                "snapshot.json",
                tar::EntryType::Regular,
                None,
                valid_snapshot.as_bytes(),
            ),
            (
                "secrets/files/../../escape",
                tar::EntryType::Regular,
                None,
                b"escape",
            ),
        ],
    );
    let target = tempfile::tempdir().unwrap();
    let error = import_archive(target.path(), &secret_traversal).unwrap_err();
    assert!(error.to_string().contains("absolute paths"));
    assert!(!database(target.path()).exists());
    assert!(!target.path().join("escape").exists());
}

#[cfg(unix)]
#[test]
fn archive_export_rejects_symlinked_bookshelf_content() {
    let source = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&database(source.path())).unwrap();
    store
        .create_org("archive-symlink", "Archive Symlink")
        .unwrap();
    drop(store);
    let bookshelf = source.path().join("bookshelf");
    std::fs::create_dir_all(&bookshelf).unwrap();
    std::os::unix::fs::symlink("/etc/passwd", bookshelf.join("leaked")).unwrap();

    let archive = source.path().join("unsafe.tar.gz");
    let error = export_archive(source.path(), &archive).unwrap_err();
    assert!(matches!(error, MigrateError::Archive(_)));
    assert!(!archive.exists());
}

#[test]
fn old_snapshot_without_extended_fields_still_imports() {
    let dir = tempfile::tempdir().unwrap();
    let snapshot = dir.path().join("old.json");
    std::fs::write(
        &snapshot,
        r#"{"format":"microwave-server-snapshot","version":1,"generated_at":"2026-10-24T00:00:00Z","source":{"kind":"local-store"},"data":{"users":[{"id":"u1","authz_id":"a1","username":"alice","password_hash":"hash","password_salt":"salt","hash_type":"bcrypt","admin":false,"recovery_authentication_enabled":false,"last_updated_by":"","created_at":"2026-10-24T00:00:00Z","updated_at":"2026-10-24T00:00:00Z"}]}}"#,
    )
    .unwrap();
    let target = tempfile::tempdir().unwrap();
    import(target.path(), &snapshot).unwrap();
    let store = SqliteStore::open(&database(target.path())).unwrap();
    assert_eq!(store.find_user("alice").unwrap().unwrap().id, "u1");
    assert!(store.get_kv("anything").unwrap().is_none());
}

#[test]
fn from_api_requires_a_readable_private_key() {
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("snapshot.json");
    let error = microwave_migrate::from_api(
        "https://chef.example.com",
        "migration-client",
        &dir.path().join("migration-client.pem"),
        &output,
    )
    .unwrap_err();
    assert!(matches!(error, MigrateError::Read { .. }));
    assert!(!output.exists());
}

#[tokio::test]
async fn import_records_a_pending_search_reindex() {
    let source_dir = tempfile::tempdir().unwrap();
    SqliteStore::open(&database(source_dir.path())).unwrap();
    let snapshot = source_dir.path().join("snapshot.json");
    export(source_dir.path(), &snapshot).unwrap();

    let target_dir = tempfile::tempdir().unwrap();
    import(target_dir.path(), &snapshot).unwrap();

    let imported = SqliteStore::open(&database(target_dir.path())).unwrap();
    let value = imported
        .get_kv(microwave_store::search_job::SEARCH_REINDEX_PENDING_KEY)
        .unwrap()
        .expect("the import leaves a pending reindex marker");
    let request = microwave_store::search_job::SearchReindexRequest::decode(&value).unwrap();
    assert_eq!(request.reason, "import");
    assert!(!request.id.is_empty());
}
