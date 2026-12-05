//! Integration coverage for the `filtered-dump` and `gather-logs` commands.
//!
//! Each test drives the command through [`microwave_ctl::dispatch`] against a
//! temporary SQLite installation and inspects the files it writes.

use flate2::read::GzDecoder;
use microwave_ctl::{Cli, Command};
use microwave_store::{
    Admin, Client, NewNode, Org, SqliteStore, StoredDataBagItem, StoredNode, StoredObject,
    Validator,
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

const NODE_BODY: &str = r#"{"name":"web1","chef_type":"node","chef_environment":"production","default_attributes":{"tier":"prod","secret":"node-attribute-secret"},"normal":{"tags":["blue"]},"run_list":["role[web]"]}"#;
const SECOND_NODE_BODY: &str =
    r#"{"name":"beta1","chef_environment":"_default","automatic_attributes":{"platform":"linux"}}"#;
const BROKEN_NODE_BODY: &str = "this is not json";
const ENVIRONMENT_BODY: &str = r#"{"name":"production","chef_type":"environment","default_attributes":{"tier":"prod"},"override_attributes":{},"cookbook_versions":{}}"#;
const ROLE_BODY: &str = r#"{"name":"web","chef_type":"role","default_attributes":{"port":8080},"override_attributes":{},"run_list":["recipe[app::default]"]}"#;
const DATA_BAG_ITEM_BODY: &str =
    r#"{"id":"database","host":"db.example.com","password":"data-bag-secret"}"#;

const DB_SECRET: &str = "database-secret-value-0f8f0ac";
const CONFIG_SECRET: &str = "config-secret-value-4b1c9de";
const BLOB_SECRET: &str = "bookshelf-blob-secret-77c28fa";
const ATTRIBUTE_SECRET: &str = "node-attribute-secret";

fn toml_path(path: &Path) -> String {
    path.display()
        .to_string()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

fn write_config(root: &Path, data_dir: &Path, extra: &str) -> PathBuf {
    let database = data_dir.join("microwave.db");
    let path = root.join("microwave.toml");
    let text = format!(
        "[paths]\ndata_dir = \"{}\"\n\n[database]\ndriver = \"sqlite\"\nurl = \"sqlite://{}\"\n{}",
        toml_path(data_dir),
        toml_path(&database),
        extra
    );
    std::fs::write(&path, text).expect("write microwave.toml");
    path
}

fn create_org(store: &SqliteStore, name: &str) -> Org {
    let org = store.create_org(name, name).expect("create organization");
    for container in ["nodes", "environments", "roles", "data"] {
        store
            .create_container_for_org(&org.id, container)
            .expect("create container");
    }
    org
}

fn run(config: &Path, command: Command) -> Result<(), microwave_ctl::CtlError> {
    microwave_ctl::dispatch(Cli {
        config: Some(config.to_path_buf()),
        command,
    })
}

fn read_json(path: &Path) -> Value {
    let text = std::fs::read_to_string(path).expect("read JSON file");
    serde_json::from_str(&text).expect("parse JSON file")
}

fn archive_entries(path: &Path) -> BTreeMap<String, Vec<u8>> {
    let file = std::fs::File::open(path).expect("open archive");
    let decoder = GzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);
    let mut entries = BTreeMap::new();
    for entry in archive.entries().expect("list archive entries") {
        let mut entry = entry.expect("read archive entry");
        let name = entry
            .path()
            .expect("entry path")
            .to_string_lossy()
            .into_owned();
        let mut data = Vec::new();
        entry
            .read_to_end(&mut data)
            .expect("read archive entry contents");
        entries.insert(name, data);
    }
    entries
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

/// Rows created for the filtered-dump fixture, kept for assertion helpers.
struct DumpFixture {
    acme: Org,
    node: StoredNode,
    broken_node: StoredNode,
    environment: StoredObject,
    role: StoredObject,
    client: Client,
    item: StoredDataBagItem,
}

/// Seed two organizations where only `acme` holds every kind of object, and
/// `beta` contributes one node the unfiltered dump must include.
fn seed_dump_fixture(store: &SqliteStore) -> DumpFixture {
    let acme = create_org(store, "acme");
    let beta = create_org(store, "beta");

    let node = store
        .create_node(
            &acme.id,
            NewNode {
                name: "web1",
                body: NODE_BODY,
                environment: "production",
                policy_name: None,
                policy_group: None,
                creator_authz_id: &acme.authz_id,
            },
        )
        .expect("create node web1");
    let broken_node = store
        .create_node(
            &acme.id,
            NewNode {
                name: "broken",
                body: BROKEN_NODE_BODY,
                environment: "production",
                policy_name: None,
                policy_group: None,
                creator_authz_id: &acme.authz_id,
            },
        )
        .expect("create node broken");
    store
        .create_node(
            &beta.id,
            NewNode {
                name: "beta1",
                body: SECOND_NODE_BODY,
                environment: "_default",
                policy_name: None,
                policy_group: None,
                creator_authz_id: &beta.authz_id,
            },
        )
        .expect("create node beta1");
    let environment = store
        .create_environment(&acme.id, "production", ENVIRONMENT_BODY, &acme.authz_id)
        .expect("create environment");
    let role = store
        .create_role(&acme.id, "web", ROLE_BODY, &acme.authz_id)
        .expect("create role");
    let client = store
        .create_client(&acme.id, "web-client", Validator::No, Admin::Yes)
        .expect("create client");
    store
        .create_data_bag(&acme.id, "secrets", &acme.authz_id)
        .expect("create data bag");
    let item = store
        .create_data_bag_item(&acme.id, "secrets", "database", DATA_BAG_ITEM_BODY)
        .expect("create data bag item");

    DumpFixture {
        acme,
        node,
        broken_node,
        environment,
        role,
        client,
        item,
    }
}

fn assert_full_dump(dump: &Path, fixture: &DumpFixture) {
    assert_dumped_organizations(dump, &fixture.acme.id);
    assert_dumped_nodes(dump, fixture);
    assert_dumped_environments(dump, &fixture.acme.id, &fixture.environment);
    assert_dumped_roles(dump, &fixture.acme.id, &fixture.role);
    assert_dumped_clients(dump, &fixture.acme.id, &fixture.client);
    assert_dumped_data_bag_items(dump, &fixture.acme.id, &fixture.item);
}

fn assert_dumped_organizations(dump: &Path, acme_id: &str) {
    let organizations = read_json(&dump.join("organizations.json"));
    let organizations = organizations.as_array().expect("JSON array");
    assert_eq!(organizations.len(), 2, "dump must list both organizations");
    let acme_org = organizations
        .iter()
        .find(|org| org["name"] == "acme")
        .expect("acme organization in dump");
    assert_eq!(acme_org["id"], acme_id, "acme id must round-trip");
    assert!(
        acme_org["created_at"].as_str().is_some(),
        "acme created_at must be a timestamp string"
    );
    assert!(
        acme_org["updated_at"].as_str().is_some(),
        "acme updated_at must be a timestamp string"
    );
    assert!(
        acme_org.get("authz_id").is_none(),
        "dump must not expose authz ids"
    );
}

fn assert_dumped_nodes(dump: &Path, fixture: &DumpFixture) {
    let nodes = read_json(&dump.join("nodes.json"));
    let nodes = nodes.as_array().expect("JSON array");
    assert_eq!(nodes.len(), 3, "dump must list every node");
    let dumped_node = nodes
        .iter()
        .find(|node| node["name"] == "web1")
        .expect("web1 node in dump");
    assert_eq!(
        dumped_node["org_id"], fixture.acme.id,
        "web1 must belong to acme"
    );
    assert_eq!(
        dumped_node["id"], fixture.node.id,
        "web1 id must round-trip"
    );
    assert_eq!(
        dumped_node["environment"], "production",
        "web1 environment must round-trip"
    );
    assert_eq!(
        dumped_node["created_at"], fixture.node.created_at,
        "web1 created_at must round-trip"
    );
    assert_eq!(
        dumped_node["updated_at"], fixture.node.updated_at,
        "web1 updated_at must round-trip"
    );
    assert_eq!(
        dumped_node["serialized_object"]["default_attributes"], "removed 2 entries",
        "default attributes must report the redacted entry count"
    );
    assert_eq!(
        dumped_node["serialized_object"]["normal"], "removed 1 entries",
        "normal attributes must report the redacted entry count"
    );
    assert_eq!(
        dumped_node["serialized_object"]["run_list"][0], "role[web]",
        "run list must survive redaction"
    );
    let broken = nodes
        .iter()
        .find(|node| node["name"] == "broken")
        .expect("broken node in dump");
    assert_eq!(
        broken["id"], fixture.broken_node.id,
        "broken node id must round-trip"
    );
    let broken_object = &broken["serialized_object"];
    assert_eq!(
        broken_object["error"], "could not parse node serialized_object as json",
        "unparsable node bodies must be reported as an error"
    );
}

fn assert_dumped_environments(dump: &Path, acme_id: &str, environment: &StoredObject) {
    let environments = read_json(&dump.join("environments.json"));
    let environments = environments.as_array().expect("JSON array");
    assert_eq!(environments.len(), 1, "dump must list one environment");
    assert_eq!(
        environments[0]["org_id"], acme_id,
        "environment must belong to acme"
    );
    assert_eq!(
        environments[0]["id"], environment.id,
        "environment id must round-trip"
    );
    assert_eq!(
        environments[0]["name"], "production",
        "environment name must round-trip"
    );
    assert_eq!(
        environments[0]["serialized_object"]["default_attributes"], "removed 1 entries",
        "default attributes must report the redacted entry count"
    );
    assert_eq!(
        environments[0]["serialized_object"]["override_attributes"], "removed 0 entries",
        "override attributes must report the redacted entry count"
    );
}

fn assert_dumped_roles(dump: &Path, acme_id: &str, role: &StoredObject) {
    let roles = read_json(&dump.join("roles.json"));
    let roles = roles.as_array().expect("JSON array");
    assert_eq!(roles.len(), 1, "dump must list one role");
    assert_eq!(roles[0]["org_id"], acme_id, "role must belong to acme");
    assert_eq!(roles[0]["id"], role.id, "role id must round-trip");
    assert_eq!(roles[0]["name"], "web", "role name must round-trip");
    assert_eq!(
        roles[0]["serialized_object"]["default_attributes"], "removed 1 entries",
        "default attributes must report the redacted entry count"
    );
}

fn assert_dumped_clients(dump: &Path, acme_id: &str, client: &Client) {
    let clients = read_json(&dump.join("clients.json"));
    let clients = clients.as_array().expect("JSON array");
    assert_eq!(clients.len(), 1, "dump must list one client");
    assert_eq!(clients[0]["org_id"], acme_id, "client must belong to acme");
    assert_eq!(clients[0]["id"], client.id, "client id must round-trip");
    assert_eq!(
        clients[0]["name"], "web-client",
        "client name must round-trip"
    );
    assert_eq!(clients[0]["validator"], false, "client is not a validator");
    assert_eq!(clients[0]["admin"], true, "client is an org admin");
    assert_eq!(
        clients[0]["created_at"], client.created_at,
        "client created_at must round-trip"
    );
    assert_eq!(
        clients[0]["updated_at"], client.updated_at,
        "client updated_at must round-trip"
    );
}

fn assert_dumped_data_bag_items(dump: &Path, acme_id: &str, item: &StoredDataBagItem) {
    let items = read_json(&dump.join("data_bag_items.json"));
    let items = items.as_array().expect("JSON array");
    assert_eq!(items.len(), 1, "dump must list one data bag item");
    assert_eq!(items[0]["org_id"], acme_id, "item must belong to acme");
    assert_eq!(items[0]["id"], item.id, "item id must round-trip");
    assert_eq!(
        items[0]["data_bag_name"], "secrets",
        "data bag name must round-trip"
    );
    assert_eq!(
        items[0]["item_name"], "database",
        "item name must round-trip"
    );
    assert_eq!(
        items[0]["created_at"], item.created_at,
        "item created_at must round-trip"
    );
    assert_eq!(
        items[0]["updated_at"], item.updated_at,
        "item updated_at must round-trip"
    );
    assert_eq!(
        items[0]["serialized_object"]["id"], "database",
        "item id must survive redaction"
    );
    assert_eq!(
        items[0]["serialized_object"]["password"], "value removed",
        "passwords must be redacted"
    );
    assert_eq!(
        items[0]["serialized_object"]["host"], "value removed",
        "hosts must be redacted"
    );
}

fn assert_org_filtered_dump(filtered: &Path, acme_id: &str) {
    let organizations = read_json(&filtered.join("organizations.json"));
    let organizations = organizations.as_array().expect("JSON array");
    assert_eq!(
        organizations.len(),
        1,
        "org filter must keep a single organization"
    );
    assert_eq!(
        organizations[0]["name"], "acme",
        "org filter must keep acme"
    );
    let nodes = read_json(&filtered.join("nodes.json"));
    let nodes = nodes.as_array().expect("JSON array");
    assert_eq!(nodes.len(), 2, "org filter must keep both acme nodes");
    assert!(
        nodes.iter().all(|node| node["org_id"] == acme_id),
        "org filter must drop nodes from other organizations"
    );
    assert!(
        nodes.iter().all(|node| node["name"] != "beta1"),
        "org filter must drop the beta node"
    );
}

/// Assert no archive entry carries a database, config, blob, URL, key or
/// access-key secret.
fn assert_archive_has_no_secrets(entries: &BTreeMap<String, Vec<u8>>) {
    for (name, contents) in entries {
        assert!(
            !contains(contents, DB_SECRET),
            "{name} leaked a database secret"
        );
        assert!(
            !contains(contents, CONFIG_SECRET),
            "{name} leaked a configuration secret"
        );
        assert!(
            !contains(contents, BLOB_SECRET),
            "{name} leaked a bookshelf blob"
        );
        assert!(
            !contains(contents, "hunter2"),
            "{name} leaked URL credentials"
        );
        assert!(
            !contains(contents, "PRIVATE KEY MATERIAL"),
            "{name} leaked a private key"
        );
        assert!(
            !contains(contents, "access-key-value"),
            "{name} leaked an access key"
        );
    }
}

#[test]
fn filtered_dump_redacts_attributes_and_filters_by_org() {
    let root = tempfile::tempdir().unwrap();
    let data_dir = root.path().join("data");
    let config = write_config(root.path(), &data_dir, "");

    let store = SqliteStore::open(&data_dir.join("microwave.db")).unwrap();
    let fixture = seed_dump_fixture(&store);
    drop(store);

    let dump = root.path().join("dump-all");
    run(
        &config,
        Command::FilteredDump {
            output: dump.clone(),
            org: None,
        },
    )
    .unwrap();

    for name in [
        "organizations.json",
        "nodes.json",
        "environments.json",
        "roles.json",
        "data_bag_items.json",
        "clients.json",
    ] {
        assert!(dump.join(name).is_file(), "missing {name}");
    }

    assert_full_dump(&dump, &fixture);

    let nodes_text = std::fs::read_to_string(dump.join("nodes.json")).unwrap();
    assert!(!nodes_text.contains(ATTRIBUTE_SECRET));
    let items_text = std::fs::read_to_string(dump.join("data_bag_items.json")).unwrap();
    assert!(!items_text.contains("data-bag-secret"));

    let filtered = root.path().join("dump-acme");
    run(
        &config,
        Command::FilteredDump {
            output: filtered.clone(),
            org: Some("acme".into()),
        },
    )
    .unwrap();

    assert_org_filtered_dump(&filtered, &fixture.acme.id);

    let error = run(
        &config,
        Command::FilteredDump {
            output: root.path().join("dump-missing"),
            org: Some("missing".into()),
        },
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("does not exist"),
        "unexpected error: {error}"
    );
}

#[test]
fn gather_logs_writes_a_redacted_archive_and_refuses_an_existing_path() {
    let root = tempfile::tempdir().unwrap();
    let data_dir = root.path().join("data");
    let config = write_config(
        root.path(),
        &data_dir,
        &format!(
            "\n[search]\nbackend = \"opensearch\"\nurl = \"http://user:hunter2@search.example:9200/\"\n\
             \n[object_store]\nbackend = \"s3\"\nendpoint = \"https://objects.example\"\n\
             bucket = \"microwave\"\nsecret_key = \"{CONFIG_SECRET}\"\naccess_key = \"access-key-value\"\n"
        ),
    );

    let store = SqliteStore::open(&data_dir.join("microwave.db")).unwrap();
    store
        .set_secret("bookshelf", "secret_access_key", DB_SECRET)
        .unwrap();
    drop(store);

    // Contents must never be collected; only names and sizes are reported.
    std::fs::create_dir_all(data_dir.join("bookshelf")).unwrap();
    std::fs::write(data_dir.join("bookshelf").join("blob"), BLOB_SECRET).unwrap();
    std::fs::write(data_dir.join("private.pem"), "PRIVATE KEY MATERIAL").unwrap();

    let archive_path = root.path().join("logs.tar.gz");
    run(
        &config,
        Command::GatherLogs {
            output: Some(archive_path.clone()),
        },
    )
    .unwrap();

    assert!(archive_path.is_file());
    let entries = archive_entries(&archive_path);
    let names: Vec<&str> = entries.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        vec![
            "README.txt",
            "config.toml",
            "data-listing.txt",
            "journal.txt",
            "status.txt",
            "system.txt"
        ]
    );

    let readme = String::from_utf8(entries["README.txt"].clone()).unwrap();
    assert!(readme.contains("bookshelf"));
    assert!(readme.contains("database"));

    let system = String::from_utf8(entries["system.txt"].clone()).unwrap();
    assert!(system.contains("Data directory:"));
    assert!(system.contains("Database driver: sqlite"));
    assert!(system.contains("SQLite database"));

    let status = String::from_utf8(entries["status.txt"].clone()).unwrap();
    assert!(status.contains("database_readable: true"));
    assert!(status.contains("superuser: pivotal (absent)"));
    assert!(status.contains("maintenance: disabled"));

    let config_entry = String::from_utf8(entries["config.toml"].clone()).unwrap();
    assert!(config_entry.contains("[server]"));
    assert!(config_entry.contains("tls_enabled = false"));
    assert!(config_entry.contains("[paths]"));
    assert!(config_entry.contains("data_dir ="));
    assert!(config_entry.contains("driver = \"sqlite\""));
    assert!(config_entry.contains("backend = \"opensearch\""));
    assert!(config_entry.contains("http://search.example:9200/"));
    assert!(config_entry.contains("bucket = \"microwave\""));

    let listing = String::from_utf8(entries["data-listing.txt"].clone()).unwrap();
    assert!(listing.contains("microwave.db"));
    assert!(listing.contains("bookshelf"));

    assert_archive_has_no_secrets(&entries);

    let existing = root.path().join("already-there.tar.gz");
    std::fs::write(&existing, "keep me").unwrap();
    let error = run(
        &config,
        Command::GatherLogs {
            output: Some(existing.clone()),
        },
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("already exists"),
        "unexpected error: {error}"
    );
    assert_eq!(std::fs::read_to_string(existing).unwrap(), "keep me");
}
