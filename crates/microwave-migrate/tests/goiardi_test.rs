//! goiardi crawl behavior against the shared signed axum fixture.

mod common;

use common::{
    bytes_route, cookbook_routes, json_route, options, raw_route, start_server, BlobRoute, Route,
    BAG_ITEM, CLIENT, DEFAULT_ENV, ENV, NODE, ROLE, USER,
};
use microwave_migrate::{
    crawl_from_goiardi, from_goiardi_with_options, validate_snapshot, GoiardiOptions,
};
use serde_json::json;

const PUBLIC_KEY: &str = include_str!("../../microwave-crypto/tests/fixtures/test_key_pub.pem");
const SYNTHESIZED_ADMIN: &str =
    "source has no user named \"admin\"; synthesized one for the organization association";

fn tempdir() -> tempfile::TempDir {
    tempfile::tempdir().expect("tempdir failed")
}

fn crawl_objects_routes() -> Vec<(&'static str, Route)> {
    vec![
        ("/nodes", json_route(&json!({"web1": "/nodes/web1"}))),
        ("/nodes/web1", raw_route(NODE)),
        ("/roles", json_route(&json!({"web": "/roles/web"}))),
        ("/roles/web", raw_route(ROLE)),
        (
            "/environments",
            json_route(&json!({
                "_default": "/environments/_default",
                "production": "/environments/production",
            })),
        ),
        ("/environments/production", raw_route(ENV)),
        ("/environments/_default", raw_route(DEFAULT_ENV)),
        ("/data", json_route(&json!({"secrets": "/data/secrets"}))),
        (
            "/data/secrets",
            json_route(&json!({"db": "/data/secrets/db"})),
        ),
        ("/data/secrets/db", raw_route(BAG_ITEM)),
    ]
}

#[test]
fn crawls_objects_raw_and_skips_default_environment() {
    let dir = tempdir();
    let (url, _) = start_server(crawl_objects_routes());
    let (snapshot, summary) = crawl_from_goiardi(&options(&url, dir.path())).unwrap();
    assert_eq!(snapshot.data.nodes[0].name, "web1");
    assert_eq!(
        snapshot.data.nodes[0].serialized_object.as_deref(),
        Some(NODE)
    );
    assert_eq!(snapshot.data.roles[0].name, "web");
    // The source `_default` row is skipped, then the policy synthesizes one.
    assert_eq!(snapshot.data.environments.len(), 2);
    assert_eq!(snapshot.data.environments[0].name, "production");
    assert_eq!(snapshot.data.environments[1].name, "_default");
    assert_eq!(snapshot.data.data_bags[0].name, "secrets");
    assert_eq!(snapshot.data.data_bag_items[0].item_name, "db");
    assert_eq!(summary.data_bag_items, 1);
    // The node sits in `_default`, which must count as a known environment.
    assert_eq!(summary.warnings, [SYNTHESIZED_ADMIN]);
    // The summary counts the environment rows, the synthesized one included.
    assert_eq!(summary.environments, snapshot.data.environments.len());
    let names: Vec<&str> = snapshot
        .data
        .global_containers
        .iter()
        .map(|row| row.name.as_str())
        .collect();
    assert!(names.contains(&"users"), "{names:?}");
    assert!(names.contains(&"organizations"), "{names:?}");
}

#[test]
fn node_in_default_environment_does_not_warn_when_the_source_omits_it() {
    let dir = tempdir();
    let mut routes = crawl_objects_routes();
    routes[4].1 = json_route(&json!({}));
    let (url, _) = start_server(routes);
    let (_, summary) = crawl_from_goiardi(&options(&url, dir.path())).unwrap();
    assert_eq!(summary.warnings, [SYNTHESIZED_ADMIN]);
}

#[test]
fn warns_about_an_unknown_node_environment_and_keeps_the_node() {
    let dir = tempdir();
    let mut routes = crawl_objects_routes();
    routes[1].1 =
        raw_route(r#"{"name":"web1","chef_environment":"gone","normal":{},"run_list":[]}"#);
    let (url, _) = start_server(routes);
    let (snapshot, summary) = crawl_from_goiardi(&options(&url, dir.path())).unwrap();
    assert!(summary
        .warnings
        .iter()
        .any(|warning| warning.contains("gone")));
    assert!(snapshot.data.nodes.iter().any(|node| node.name == "web1"));
}

#[test]
fn skip_orphan_clients_keeps_validator_and_webui() {
    let dir = tempdir();
    let mut routes = crawl_objects_routes();
    routes.extend([
        (
            "/clients",
            json_route(&json!({
                "web1": "/clients/web1",
                "old1": "/clients/old1",
                "chef-validator": "/clients/chef-validator",
                "chef-webui": "/clients/chef-webui",
            })),
        ),
        ("/clients/web1", raw_route(CLIENT)),
        (
            "/clients/old1",
            raw_route(r#"{"name":"old1","public_key":"<PUBLIC_KEY>"}"#),
        ),
        (
            "/clients/chef-validator",
            raw_route(r#"{"name":"chef-validator","validator":true,"public_key":"<PUBLIC_KEY>"}"#),
        ),
        (
            "/clients/chef-webui",
            raw_route(r#"{"name":"chef-webui","admin":true,"public_key":"<PUBLIC_KEY>"}"#),
        ),
    ]);
    let (url, _) = start_server(routes);

    // The unfiltered crawl shows the rows the filter has to remove.
    let unfiltered_dir = tempdir();
    let (unfiltered, _) = crawl_from_goiardi(&options(&url, unfiltered_dir.path())).unwrap();
    let old1 = unfiltered
        .data
        .clients
        .iter()
        .find(|client| client.name == "old1")
        .expect("old1 imported without the filter");
    let old1_key = unfiltered
        .data
        .actor_keys
        .iter()
        .find(|key| key.actor_id == old1.id)
        .expect("old1 has a key");
    assert_ne!(old1_key.public_key.len(), 0);
    assert!(unfiltered
        .data
        .authz_entities
        .iter()
        .any(|entity| entity.authz_id == old1.authz_id));
    let (old1_id, old1_authz) = (old1.id.clone(), old1.authz_id.clone());

    let mut options = options(&url, dir.path());
    options.skip_orphan_clients = true;
    let (snapshot, _) = crawl_from_goiardi(&options).unwrap();
    let mut names: Vec<_> = snapshot
        .data
        .clients
        .iter()
        .map(|c| c.name.as_str())
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["chef-validator", "chef-webui", "web1"]);
    assert!(!snapshot
        .data
        .actor_keys
        .iter()
        .any(|key| key.actor_id == old1_id));
    assert!(!snapshot
        .data
        .authz_entities
        .iter()
        .any(|entity| entity.authz_id == old1_authz));
}

#[test]
fn crawls_users_and_clients_with_keys_and_marks_the_layout() {
    let dir = tempdir();
    let dir_path = dir.path();
    let routes = vec![
        ("/users", json_route(&json!({"admin": "/users/admin"}))),
        ("/users/admin", raw_route(USER)),
        ("/clients", json_route(&json!({"web1": "/clients/web1"}))),
        ("/clients/web1", raw_route(CLIENT)),
    ];
    let (url, records) = start_server(routes);
    let (snapshot, summary) = crawl_from_goiardi(&options(&url, dir_path)).unwrap();
    assert_eq!(snapshot.source.layout.as_deref(), Some("goiardi"));
    assert_eq!(snapshot.data.users[0].username, "admin");
    assert!(snapshot.data.users[0].admin);
    assert_eq!(snapshot.data.users[0].password_hash, "");
    assert_eq!(snapshot.data.clients[0].name, "web1");
    assert_eq!(snapshot.data.actor_keys[0].public_key, PUBLIC_KEY);
    assert_eq!(summary.clients, 1);
    let records = records.lock().unwrap();
    assert_ne!(records.len(), 0);
    for record in records.iter() {
        assert_eq!(record.method, "GET");
        assert!(
            record.verified,
            "unsigned or invalid request {} {}: {:?}",
            record.method, record.path, record.verification_error
        );
    }
}

#[test]
fn derives_a_missing_blob_url_from_base_and_copies_the_blob() {
    let out = tempdir();
    let bookshelf = tempdir();
    let (routes, checksum, body) = cookbook_routes(BlobRoute::Served);
    let (url, _) = start_server(routes);
    let options = GoiardiOptions {
        bookshelf_dir: Some(bookshelf.path().to_path_buf()),
        ..options(&url, out.path())
    };
    let (snapshot, summary) = crawl_from_goiardi(&options).unwrap();
    assert_eq!(summary.cookbooks, 1);
    assert_eq!(summary.cookbook_versions, 1);
    assert_eq!(summary.checksums, 1);
    assert_eq!(summary.warnings, [SYNTHESIZED_ADMIN]);
    assert_eq!(snapshot.data.cookbooks[0].name, "app");

    let version = &snapshot.data.cookbook_versions[0];
    assert_eq!(version.name, "app");
    assert_eq!((version.major, version.minor, version.patch), (1, 2, 3));
    let raw = version.serialized_object.as_deref().unwrap();
    assert!(raw.contains(&checksum), "{raw}");
    assert_eq!(snapshot.data.checksums[0].checksum, checksum);
    assert_eq!(
        snapshot.data.cookbook_version_checksums[0].cookbook_version_id,
        version.id
    );
    assert_eq!(
        snapshot.data.cookbook_version_checksums[0].checksum,
        checksum
    );

    let org_id = &snapshot.data.orgs[0].id;
    let blob = bookshelf
        .path()
        .join(format!("organization-{org_id}/checksum-{checksum}"));
    assert_eq!(std::fs::read(blob).unwrap(), body);
}

#[test]
fn an_empty_cookbook_file_copies_the_empty_blob() {
    let out = tempdir();
    let bookshelf = tempdir();
    let checksum = "d41d8cd98f00b204e9800998ecf8427e";
    let versions = json!([{"version": "2.0.0", "url": "/cookbooks/empty/2.0.0"}]);
    let cookbook = json!({"empty": {"url": "/cookbooks/empty", "versions": versions}});
    let version = json!({
        "name": "empty-2.0.0",
        "cookbook": "empty",
        "version": "2.0.0",
        "metadata": {"name": "empty", "version": "2.0.0"},
        "recipes": [{"name": "default.rb", "path": "recipes/default.rb", "checksum": checksum}],
    });
    let routes = vec![
        (
            "/cookbooks",
            json_route(&json!({"empty": cookbook["empty"]})),
        ),
        ("/cookbooks/empty", json_route(&cookbook)),
        ("/cookbooks/empty/2.0.0", json_route(&version)),
        (
            "/file_store/d41d8cd98f00b204e9800998ecf8427e",
            bytes_route(200, Vec::new()),
        ),
    ];
    let (url, _) = start_server(routes);
    let options = GoiardiOptions {
        bookshelf_dir: Some(bookshelf.path().to_path_buf()),
        ..options(&url, out.path())
    };
    let (snapshot, summary) = crawl_from_goiardi(&options).unwrap();
    assert_eq!(summary.blobs_downloaded, 1);
    assert_eq!(summary.checksums, 1);

    let org_id = &snapshot.data.orgs[0].id;
    let blob = bookshelf
        .path()
        .join(format!("organization-{org_id}/checksum-{checksum}"));
    assert_eq!(std::fs::read(blob).unwrap(), Vec::<u8>::new());
}

#[test]
fn a_checksum_without_a_blob_is_an_error_when_blobs_are_requested() {
    let out = tempdir();
    let bookshelf = tempdir();
    let (routes, _, _) = cookbook_routes(BlobRoute::Missing);
    let (url, _) = start_server(routes);
    let options = GoiardiOptions {
        bookshelf_dir: Some(bookshelf.path().to_path_buf()),
        ..options(&url, out.path())
    };
    assert!(crawl_from_goiardi(&options).is_err());
}

#[test]
fn dry_run_writes_no_snapshot_and_fetches_no_blob() {
    let dir = tempdir();
    let bookshelf = tempdir();
    let output = dir.path().join("snapshot.json");
    let (routes, _, _) = cookbook_routes(BlobRoute::Served);
    let (url, records) = start_server(routes);
    let mut options = options(&url, dir.path());
    options.bookshelf_dir = Some(bookshelf.path().to_path_buf());
    options.dry_run = true;
    let summary = from_goiardi_with_options(&options).unwrap();
    assert_eq!(summary.checksums, 1);
    assert!(!output.exists());
    assert!(records
        .lock()
        .unwrap()
        .iter()
        .all(|record| !record.path.starts_with("/file_store/")));
}

#[test]
fn a_real_run_without_a_bookshelf_counts_checksums_but_copies_no_blob() {
    let dir = tempdir();
    let (routes, _, _) = cookbook_routes(BlobRoute::Missing);
    let (url, records) = start_server(routes);
    let summary = from_goiardi_with_options(&options(&url, dir.path())).unwrap();
    assert_eq!(summary.checksums, 1);
    assert_eq!(summary.blobs_downloaded, 0);
    assert_eq!(summary.blobs_skipped, 0);
    assert!(records
        .lock()
        .unwrap()
        .iter()
        .all(|record| !record.path.starts_with("/file_store/")));
}

#[test]
fn an_object_without_acl_is_rejected() {
    let dir = tempdir();
    let (url, _) = start_server(crawl_objects_routes());
    let (mut snapshot, _) = crawl_from_goiardi(&options(&url, dir.path())).unwrap();
    let node_authz = snapshot.data.nodes[0].authz_id.clone();
    snapshot
        .data
        .authz_acl_actor
        .retain(|row| row.target_authz_id != node_authz);
    snapshot
        .data
        .authz_acl_group
        .retain(|row| row.target_authz_id != node_authz);
    let error = validate_snapshot(&snapshot, None).unwrap_err();
    assert!(error.to_string().contains("web1"), "{error}");
}

#[test]
fn a_missing_blob_is_rejected_by_validation_and_names_the_checksum() {
    let dir = tempdir();
    let bookshelf = tempdir();
    let (routes, checksum, _) = cookbook_routes(BlobRoute::Missing);
    let (url, _) = start_server(routes);
    let mut options = options(&url, dir.path());
    options.dry_run = true;
    let (snapshot, _) = crawl_from_goiardi(&options).unwrap();
    let error = validate_snapshot(&snapshot, Some(bookshelf.path())).unwrap_err();
    assert!(error.to_string().contains(&checksum), "{error}");
    assert!(error.to_string().contains("app"), "{error}");
}

#[test]
fn dry_run_counts_checksums_but_writes_nothing() {
    let dir = tempdir();
    let output = dir.path().join("snapshot.json");
    let (routes, _, _) = cookbook_routes(BlobRoute::Missing);
    let (url, _) = start_server(routes);
    let mut options = options(&url, dir.path());
    options.dry_run = true;
    let summary = from_goiardi_with_options(&options).unwrap();
    assert_eq!(summary.checksums, 1);
    assert!(!output.exists());
}
