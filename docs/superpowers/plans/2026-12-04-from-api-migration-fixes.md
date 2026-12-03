# `from-api` Migration Crawl Fixes Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make a `microwave-migrate from-api` snapshot produce a working Microwave target: containers and their ACLs exist, cookbook versions/checksums/blobs are present, organization users are members, and a legacy CA:TRUE certificate can be crawled with an explicit opt-in.

**Architecture:** Extend the existing live crawler in `crates/microwave-migrate`. Containers are derived deterministically from the source container collection plus the shared canonical list. Two shared parsers learn the single-key envelope the legacy API uses. The fetcher gains a private `TlsOptions`; the CLI exposes `--ca-file` and `--insecure` while keeping strict verification the default.

**Tech Stack:** Rust, ureq 3.5 (rustls), axum test server, rcgen, rusqlite-backed `microwave-store`, clap.

**Spec:** `docs/superpowers/specs/2026-12-04-from-api-migration-fixes-design.md`

## Global Constraints

- No server, store-schema or snapshot-format change; `from-api` and its snapshot only.
- Never create containers through `POST /containers` after import.
- Deterministic ids: `synthetic_id("container:<org>:<name>")` and `synthetic_id("authz:container:<org>:<name>")`, matching `goiardi`.
- Strict TLS verification is the default; `--ca-file` and `--insecure` are explicit, mutually exclusive opt-ins.
- No new runtime dependency; `axum-server`, `rcgen` and `rustls` are dev-dependencies only.
- No fixed sleeps in tests.
- Rust changes end with `cargo fmt --all` and `cargo clippy --workspace --all-targets`.
- One focused commit per task.

## Review Focus

- A source whose container collection is missing or returns an empty list must still yield the twelve canonical rows; otherwise the target keeps the original 404. Covered by `falls_back_to_the_canonical_containers_when_the_collection_is_missing`.
- A container list rendered as an array of `containername` objects must not be dropped by the shared name extractor. Covered by `a_container_collection_entry_uses_containername`.
- A cookbook body that already carries a top-level `version` (a version object) must not be mistaken for a wrapper. Covered by `array_versions_map_and_single_version_shapes_still_parse`.
- A CA bundle that also contains a private-key block, and a bundle with no certificate, must behave predictably. Covered by `ca_file_trusts_a_private_ca_leaf` (bundle includes a key block) and `ca_file_without_a_certificate_fails_before_the_first_request`.
- An org-users array that uses plain URL strings or an unknown envelope key must keep working or skip cleanly rather than panic. Covered by `an_org_users_string_array_still_yields_names` and the parser's existing fall-through.

---

### Task 1: Crawl organization containers and their ACLs

**Files:**
- Modify: `crates/microwave-migrate/src/from_api.rs` (`crawl_org`, new `crawl_containers` and `push_container`; imports)
- Modify: `crates/microwave-migrate/src/crawl.rs` (`map_entry_for_object` name chain)
- Test: `crates/microwave-migrate/src/crawl.rs` (`mod tests`)
- Test: `crates/microwave-migrate/tests/from_api_test.rs`

**Interfaces:**
- Produces: `fn crawl_containers(&mut self, org: &OrgRow) -> Result<(), MigrateError>` and `fn push_container(&mut self, org: &OrgRow, name: &str, seen: &mut HashSet<String>) -> Option<String>` on `Crawler`; the latter returns the authz id when a row was inserted.
- Consumes: `microwave_authz::DEFAULT_CONTAINERS`, `ContainerRow`, `ensure_entity`, `queue_acl`, `entry_raw`, `string_field`.

- [ ] **Step 1: Write the failing integration tests**

In `crates/microwave-migrate/tests/from_api_test.rs`, make `start_server` accept owned path strings so a fixture can build container paths in a loop:

```rust
fn start_server<I, S>(routes: I) -> (String, Arc<Mutex<Vec<Recorded>>>)
where
    I: IntoIterator<Item = (S, Route)>,
    S: Into<String>,
{
    let routes: HashMap<String, Route> = routes
        .into_iter()
        .map(|(path, route)| (path.into(), route))
        .collect();
    // ... unchanged body
}
```

Add `microwave_authz::DEFAULT_CONTAINERS`, `microwave_store::NewNode`, and `microwave_migrate::write_snapshot` to the imports.

Add the fixture and tests:

```rust
fn container_routes() -> Vec<(String, Route)> {
    let mut routes = vec![
        ("/users".to_string(), json_route(json!({"alice": "/users/alice"}))),
        ("/users/alice".to_string(), json_route(json!({"username": "alice"}))),
        (
            "/organizations/acme".to_string(),
            json_route(json!({"name": "acme", "full_name": "Acme Corp", "guid": ORG_ID})),
        ),
        ("/organizations/acme/users".to_string(), json_route(json!([]))),
    ];
    let mut listed = serde_json::Map::new();
    for name in DEFAULT_CONTAINERS {
        listed.insert(
            name.to_string(),
            json!(format!("/organizations/acme/containers/{name}")),
        );
        routes.push((
            format!("/organizations/acme/containers/{name}"),
            json_route(json!({"containername": name, "containerpath": name})),
        ));
    }
    routes.push((
        "/organizations/acme/containers".to_string(),
        json_route(Value::Object(listed)),
    ));
    routes.push((
        "/organizations/acme/containers/clients/_acl".to_string(),
        json_route(acl(&["alice"], &[])),
    ));
    routes
}

#[test]
fn crawls_and_imports_organization_containers_with_their_acls() {
    let dir = tempfile::tempdir().unwrap();
    let (url, _records) = start_server(container_routes());
    let mut options = options(&url, dir.path());
    options.org = Some("acme".to_string());

    let snapshot = crawl_from_api(&options).unwrap();
    assert_eq!(snapshot.data.containers.len(), DEFAULT_CONTAINERS.len());
    let mut names: Vec<&str> = snapshot.data.containers.iter().map(|row| row.name.as_str()).collect();
    names.sort_unstable();
    let mut expected = DEFAULT_CONTAINERS.to_vec();
    expected.sort_unstable();
    assert_eq!(names, expected);

    let clients = snapshot.data.containers.iter().find(|row| row.name == "clients").unwrap();
    let alice = snapshot.data.users.iter().find(|row| row.username == "alice").unwrap();
    assert!(snapshot.data.authz_entities.iter().any(|row| {
        row.authz_id == clients.authz_id && row.entity_type == "container"
    }));
    assert!(snapshot.data.authz_acl_actor.iter().any(|row| {
        row.target_authz_id == clients.authz_id
            && row.permission == "read"
            && row.actor_authz_id == alice.authz_id
    }));

    write_snapshot(&snapshot, &options.output).unwrap();
    let target = tempfile::tempdir().unwrap();
    import(target.path(), &options.output).unwrap();
    let store = SqliteStore::open(&target.path().join("microwave.db")).unwrap();
    let org = store.find_org("acme").unwrap().unwrap();
    assert_eq!(store.list_containers(&org.id).unwrap().len(), DEFAULT_CONTAINERS.len());
    let imported_clients = store.find_container(&org.id, "clients").unwrap().unwrap();
    assert!(store
        .check_permission(&alice.authz_id, &imported_clients.authz_id, Permission::Read)
        .unwrap());
    assert_eq!(
        store.find_acl_target(&org.id, "containers", "clients").unwrap().as_deref(),
        Some(imported_clients.authz_id.as_str())
    );

    // Proves the imported container row is usable by the creation path.
    store
        .create_node(
            &org.id,
            NewNode {
                name: "web2",
                body: r#"{"name":"web2"}"#,
                environment: "_default",
                policy_name: None,
                policy_group: None,
                creator_authz_id: &alice.authz_id,
            },
        )
        .unwrap();
}

#[test]
fn falls_back_to_the_canonical_containers_when_the_collection_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let (url, _records) = start_server(vec![
        ("/users", json_route(json!({"alice": "/users/alice"}))),
        ("/users/alice", json_route(json!({"username": "alice"}))),
        (
            "/organizations/acme",
            json_route(json!({"name": "acme", "guid": ORG_ID})),
        ),
    ]);
    let mut options = options(&url, dir.path());
    options.org = Some("acme".to_string());

    let snapshot = crawl_from_api(&options).unwrap();
    assert_eq!(snapshot.data.containers.len(), DEFAULT_CONTAINERS.len());
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p microwave-migrate --test from_api_test container`
Expected: FAIL — the first test asserts 12 containers but the snapshot has 0; the fallback test fails for the same reason.

- [ ] **Step 3: Add the parser unit test**

In `crates/microwave-migrate/src/crawl.rs`'s existing `mod tests`, add:

```rust
#[test]
fn a_container_collection_entry_uses_containername() {
    let (entries, _) = parse_collection(json!([
        {"containername": "custom", "containerpath": "custom"}
    ]));
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "custom");
}
```

Run: `cargo test -p microwave-migrate --lib a_container_collection_entry_uses_containername`
Expected: FAIL — the entry is dropped because `map_entry_for_object` does not read `containername`.

- [ ] **Step 4: Implement the container crawl**

In `crates/microwave-migrate/src/from_api.rs`:

- Add `ContainerRow` to the `microwave_store` import list.
- Add `use microwave_authz::DEFAULT_CONTAINERS;`.
- In `crawl_org`, call `self.crawl_containers(org)?;` before `self.crawl_clients(org)?;`.

Add:

```rust
fn crawl_containers(&mut self, org: &OrgRow) -> Result<(), MigrateError> {
    let entries = self.fetcher.get_collection(&format!(
        "/organizations/{}/containers",
        encode_segment(&org.name)
    ))?;
    let mut seen = HashSet::new();
    for entry in entries {
        let list_name = entry.name.clone();
        let Some((value, _)) = self.entry_raw(
            &entry,
            &format!(
                "/organizations/{}/containers/{}",
                encode_segment(&org.name),
                encode_segment(&list_name)
            ),
        )? else {
            continue;
        };
        let name = string_field(&value, "containername")
            .or_else(|| string_field(&value, "name"))
            .filter(|name| !name.is_empty())
            .unwrap_or(list_name);
        if let Some(authz_id) = self.push_container(org, &name, &mut seen) {
            self.queue_acl(
                Some(&org.name),
                None,
                &format!(
                    "/organizations/{}/containers/{}/_acl",
                    encode_segment(&org.name),
                    encode_segment(&name)
                ),
                &authz_id,
            );
        }
    }
    // A source that cannot list containers must not reproduce the target's
    // missing-container 404. The fallback rows carry no ACL.
    for name in DEFAULT_CONTAINERS {
        self.push_container(org, name, &mut seen);
    }
    Ok(())
}

fn push_container(
    &mut self,
    org: &OrgRow,
    name: &str,
    seen: &mut HashSet<String>,
) -> Option<String> {
    if !seen.insert(name.to_string()) {
        return None;
    }
    let authz_id = synthetic_id(&format!("authz:container:{}:{name}", org.name));
    self.ensure_entity(&authz_id, "container", Some(&org.id));
    self.data.containers.push(ContainerRow {
        id: synthetic_id(&format!("container:{}:{name}", org.name)),
        org_id: org.id.clone(),
        authz_id: authz_id.clone(),
        name: name.to_string(),
        created_at: self.generated_at.clone(),
        updated_at: self.generated_at.clone(),
    });
    Some(authz_id)
}
```

In `crates/microwave-migrate/src/crawl.rs`, add
`.or_else(|| string_field(&value, "containername"))` to the name chain in
`map_entry_for_object` (after `groupname`).

- [ ] **Step 5: Run the tests to verify they pass**

Run: `cargo test -p microwave-migrate --test from_api_test container`
Run: `cargo test -p microwave-migrate --lib a_container_collection_entry_uses_containername`
Expected: PASS.

- [ ] **Step 6: Commit**

```bash
git add crates/microwave-migrate/src/from_api.rs crates/microwave-migrate/src/crawl.rs crates/microwave-migrate/tests/from_api_test.rs
git commit -m "feat(migrate): crawl organization containers and their ACLs"
```

---

### Task 2: Unwrap the single-cookbook envelope

**Files:**
- Modify: `crates/microwave-migrate/src/from_api.rs` (`cookbook_versions`, new unit-test module)
- Test: `crates/microwave-migrate/src/from_api.rs` (`mod tests`)
- Test: `crates/microwave-migrate/tests/from_api_test.rs` (fixtures)

**Interfaces:**
- Produces: `fn single_object_value(value: &Value) -> Option<&Value>` in `from_api.rs`, returning the inner object for a one-key object whose value is an object.
- Consumes: the existing `cookbook_versions` array / `versions`-map / single-version branches, unchanged.

- [ ] **Step 1: Write the failing unit tests**

At the end of `crates/microwave-migrate/src/from_api.rs`, add:

```rust
#[cfg(test)]
mod tests {
    use super::cookbook_versions;
    use serde_json::json;

    #[test]
    fn a_single_cookbook_envelope_is_unwrapped() {
        let value = json!({
            "users": {
                "url": "/organizations/acme/cookbooks/users/8.1.21",
                "versions": [
                    {"version": "8.1.21", "url": "/organizations/acme/cookbooks/users/8.1.21"}
                ]
            }
        });
        assert_eq!(
            cookbook_versions(&value),
            vec![(
                "8.1.21".to_string(),
                Some("/organizations/acme/cookbooks/users/8.1.21".to_string())
            )]
        );
    }

    #[test]
    fn array_versions_map_and_single_version_shapes_still_parse() {
        let array = json!([{"version": "1.0.0", "url": "/c/1.0.0"}]);
        assert_eq!(
            cookbook_versions(&array),
            vec![("1.0.0".to_string(), Some("/c/1.0.0".to_string()))]
        );

        let map = json!({
            "versions": {"1.0.0": [{"version": "1.0.0", "url": "/c/1.0.0"}]}
        });
        assert_eq!(
            cookbook_versions(&map),
            vec![("1.0.0".to_string(), Some("/c/1.0.0".to_string()))]
        );

        let single = json!({"version": "1.0.0", "url": "/c/1.0.0"});
        assert_eq!(
            cookbook_versions(&single),
            vec![("1.0.0".to_string(), Some("/c/1.0.0".to_string()))]
        );
    }
}
```

Run: `cargo test -p microwave-migrate --lib cookbook`
Expected: FAIL — the envelope test returns an empty vector.

- [ ] **Step 2: Use the real detail shape in the integration fixtures**

In `crates/microwave-migrate/tests/from_api_test.rs`:

Change `/organizations/acme/cookbooks/app` in `full_routes()` to the wrapper:

```rust
json_route(json!({
    "app": {
        "url": "/organizations/acme/cookbooks/app/1.2.3",
        "versions": [
            {"version": "1.2.3", "url": "/organizations/acme/cookbooks/app/1.2.3"}
        ]
    }
})),
```

In `blob_crawl_routes(version_body)`, change the detail route from
`("/organizations/acme/cookbooks/app", json_route(cookbook))` to
`("/organizations/acme/cookbooks/app", json_route(json!({"app": cookbook})))`.

Add a multi-cookbook regression test:

```rust
#[test]
fn crawls_every_wrapped_cookbook_with_its_versions() {
    let dir = tempfile::tempdir().unwrap();
    let mut routes: Vec<(String, Route)> = vec![
        ("/users".to_string(), json_route(json!({"alice": "/users/alice"}))),
        ("/users/alice".to_string(), json_route(json!({"username": "alice"}))),
        (
            "/organizations/acme".to_string(),
            json_route(json!({"name": "acme", "guid": ORG_ID})),
        ),
    ];
    let mut listed = serde_json::Map::new();
    for (index, name) in ["alpha", "beta", "gamma"].iter().enumerate() {
        let version = format!("1.0.{index}");
        let version_url = format!("/organizations/acme/cookbooks/{name}/{version}");
        listed.insert(
            name.to_string(),
            json!({
                "url": format!("/organizations/acme/cookbooks/{name}"),
                "versions": [{"version": version, "url": version_url}]
            }),
        );
        routes.push((
            format!("/organizations/acme/cookbooks/{name}"),
            json_route({
                let mut wrapper = serde_json::Map::new();
                wrapper.insert(
                    name.to_string(),
                    json!({
                        "url": version_url,
                        "versions": [{"version": version, "url": version_url}]
                    }),
                );
                Value::Object(wrapper)
            }),
        ));
        routes.push((
            version_url.clone(),
            json_route(json!({
                "name": format!("{name}-{version}"),
                "cookbook": name,
                "version": version,
                "frozen?": false,
                "metadata": {"name": name, "version": version},
                "recipes": [{
                    "name": "default.rb",
                    "path": "recipes/default.rb",
                    "checksum": format!("{:032x}", index + 1)
                }]
            })),
        ));
    }
    routes.push((
        "/organizations/acme/cookbooks".to_string(),
        json_route(Value::Object(listed)),
    ));

    let (url, _records) = start_server(routes);
    let mut options = options(&url, dir.path());
    options.org = Some("acme".to_string());

    let snapshot = crawl_from_api(&options).unwrap();
    assert_eq!(snapshot.data.cookbooks.len(), 3);
    assert_eq!(snapshot.data.cookbook_versions.len(), 3);
    assert_eq!(snapshot.data.checksums.len(), 3);
}
```

Note: the `version`/`version_url` variables are moved into `json!` values by
copy in the fixture; use `.clone()` where the compiler requires it.

Run: `cargo test -p microwave-migrate --test from_api_test cookbook`
Expected: FAIL — versions, checksums and the multi-cookbook count are 0.

- [ ] **Step 3: Implement the unwrap**

In `crates/microwave-migrate/src/from_api.rs`, add above `cookbook_versions`:

```rust
/// The single-cookbook endpoint wraps the cookbook under its own name:
/// `{"users": {"url": "...", "versions": [...]}}`.
fn single_object_value(value: &Value) -> Option<&Value> {
    let map = value.as_object()?;
    if map.len() != 1 {
        return None;
    }
    map.values().next().filter(|inner| inner.is_object())
}
```

At the top of the non-array branch of `cookbook_versions`, before reading
`value.get("versions")`, recurse when the wrapper applies:

```rust
if let Some(inner) = single_object_value(value) {
    if inner.get("versions").is_some() || inner.get("version").is_some() {
        return cookbook_versions(inner);
    }
}
```

- [ ] **Step 4: Run the tests to verify they pass**

Run: `cargo test -p microwave-migrate --lib cookbook`
Run: `cargo test -p microwave-migrate --test from_api_test cookbook`
Run: `cargo test -p microwave-migrate --test from_api_test blob`
Expected: PASS, including the existing blob-download tests now going through the wrapper.

- [ ] **Step 5: Commit**

```bash
git add crates/microwave-migrate/src/from_api.rs crates/microwave-migrate/tests/from_api_test.rs
git commit -m "fix(migrate): unwrap single-cookbook responses so versions survive"
```

---

### Task 3: Read wrapped organization user entries

**Files:**
- Modify: `crates/microwave-migrate/src/crawl.rs` (`map_entry_for_object`)
- Test: `crates/microwave-migrate/src/crawl.rs` (`mod tests`)
- Test: `crates/microwave-migrate/tests/from_api_test.rs`

**Interfaces:**
- Produces: unchanged `map_entry_for_object(&Map<String, Value>) -> Option<CollectionEntry>` with one-level envelope recursion.
- Consumes: `CollectionEntry`, `url_field`, `string_field`.

- [ ] **Step 1: Write the failing parser unit tests**

In `crates/microwave-migrate/src/crawl.rs`'s `mod tests`:

```rust
#[test]
fn an_organization_user_envelope_supplies_the_username() {
    let (entries, next) = parse_collection(json!([{"user": {"username": "alice"}}]));
    assert_eq!(next, None);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "alice");
}

#[test]
fn an_org_users_string_array_still_yields_names() {
    let (entries, _) = parse_collection(json!(["/users/alice", "/users/bob"]));
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].name, "alice");
    assert_eq!(entries[1].name, "bob");
}

#[test]
fn an_unknown_envelope_without_a_name_is_skipped() {
    let (entries, _) = parse_collection(json!([{"unknown": {"value": 1}}]));
    assert!(entries.is_empty());
}
```

Run: `cargo test -p microwave-migrate --lib user`
Expected: FAIL — the envelope entry is dropped.

- [ ] **Step 2: Use the real org-users shape in the integration fixture**

In `crates/microwave-migrate/tests/from_api_test.rs`, change
`/organizations/acme/users` in `full_routes()` to:

```rust
json_route(json!([
    {"user": {"username": "alice"}},
    {"user": {"username": "bob"}}
])),
```

In the existing full-crawl test (the one asserting two
`org_user_associations`), after opening the imported store and finding
`imported_org`, add:

```rust
let imported_alice = store.find_user("alice").unwrap().unwrap();
assert!(store.is_user_in_org(&imported_org.id, &imported_alice.id).unwrap());
```

Run: `cargo test -p microwave-migrate --test from_api_test crawls`
Expected: FAIL — `org_user_associations` is empty and `is_user_in_org` is false.

- [ ] **Step 3: Implement the envelope recursion**

In `crates/microwave-migrate/src/crawl.rs`, change `map_entry_for_object` so
that when the existing name chain yields `None`, it recurses into the single
object-valued entry of a one-key map:

```rust
fn map_entry_for_object(object: &Map<String, Value>) -> Option<CollectionEntry> {
    let value = Value::Object(object.clone());
    let name = string_field(&value, "name")
        .or_else(|| string_field(&value, "username"))
        .or_else(|| string_field(&value, "clientname"))
        .or_else(|| string_field(&value, "groupname"))
        .or_else(|| string_field(&value, "containername"))
        .or_else(|| string_field(&value, "id"))
        .or_else(|| {
            url_field(&value).map(|url| {
                url.trim_end_matches('/')
                    .rsplit('/')
                    .next()
                    .unwrap_or_default()
                    .to_string()
            })
        });
    if let Some(name) = name {
        return Some(CollectionEntry {
            name,
            url: url_field(&value),
            value,
        });
    }
    if object.len() == 1 {
        if let Some(Value::Object(inner)) = object.values().next() {
            return map_entry_for_object(inner);
        }
    }
    None
}
```

- [ ] **Step 4: Run the tests to verify they pass**

Run: `cargo test -p microwave-migrate --lib user`
Run: `cargo test -p microwave-migrate --lib envelope`
Run: `cargo test -p microwave-migrate --test from_api_test crawls`
Expected: PASS, including the existing two-association assertion and the new
membership check.

- [ ] **Step 5: Commit**

```bash
git add crates/microwave-migrate/src/crawl.rs crates/microwave-migrate/tests/from_api_test.rs
git commit -m "fix(migrate): read wrapped organization user entries"
```

---

### Task 4: Add `--ca-file` and `--insecure` TLS controls

**Files:**
- Modify: `crates/microwave-migrate/Cargo.toml` (dev-dependencies)
- Modify: `crates/microwave-migrate/src/crawl.rs` (`TlsOptions`, `Fetcher::new`)
- Modify: `crates/microwave-migrate/src/from_api.rs` (`FromApiOptions`, `Crawler::new`)
- Modify: `crates/microwave-migrate/src/goiardi.rs` (call site)
- Modify: `bin/microwave-migrate/src/main.rs` (flags, wiring, warning)
- Test: `crates/microwave-migrate/tests/from_api_test.rs`
- Test: `bin/microwave-migrate/tests/cli_test.rs`

**Interfaces:**
- Produces: `pub(crate) struct TlsOptions<'a> { pub(crate) ca_file: Option<&'a Path>, pub(crate) insecure: bool }` in `crawl.rs`; `Fetcher::new(base_url, client_name, key_path, api_version, socks5, tls: TlsOptions<'_>)`.
- Produces: `FromApiOptions { ca_file: Option<PathBuf>, insecure: bool }`.
- Consumes: `ureq::tls::{TlsConfig, RootCerts, PemItem, parse_pem}`.

- [ ] **Step 1: Add the TLS dev-dependencies**

In `crates/microwave-migrate/Cargo.toml` under `[dev-dependencies]` add:

```toml
axum-server.workspace = true
rcgen.workspace = true
rustls.workspace = true
```

- [ ] **Step 2: Write the failing TLS integration tests**

In `crates/microwave-migrate/tests/from_api_test.rs`, add the imports and
helpers:

```rust
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
```

(`Arc` and `Mutex` are already imported at the top of the file.)

```rust
fn tls_routes() -> Vec<(&'static str, Route)> {
    vec![
        ("/users", json_route(json!({"alice": "/users/alice"}))),
        ("/users/alice", json_route(json!({"username": "alice"}))),
        (
            "/organizations/acme",
            json_route(json!({"name": "acme", "guid": ORG_ID})),
        ),
    ]
}

fn start_tls_server(
    routes: Vec<(&'static str, Route)>,
    chain: Vec<CertificateDer<'static>>,
    key: PrivatePkcs8KeyDer<'static>,
) -> String {
    let routes: HashMap<String, Route> = routes
        .into_iter()
        .map(|(path, route)| (path.to_string(), route))
        .collect();
    let records = Arc::new(Mutex::new(Vec::new()));
    let state = AppState {
        routes: Arc::new(routes),
        records,
    };
    let app = Router::new().fallback(handle).with_state(state);

    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(chain, key.into())
        .unwrap();

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async move {
            let server = axum_server::from_tcp_rustls(
                listener,
                axum_server::tls_rustls::RustlsConfig::from_config(Arc::new(config)),
            )
            .unwrap();
            server.serve(app.into_make_service()).await.unwrap();
        });
    });
    format!("https://{address}")
}

fn ca_true_self_signed_leaf() -> (Vec<CertificateDer<'static>>, PrivatePkcs8KeyDer<'static>) {
    let mut params = CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.distinguished_name.push(DnType::CommonName, "legacy");
    let key = KeyPair::generate().unwrap();
    let cert = params.self_signed(&key).unwrap();
    (
        vec![CertificateDer::from(cert.der().to_vec())],
        PrivatePkcs8KeyDer::from(key.serialize_der()),
    )
}

fn private_ca_leaf() -> (Vec<CertificateDer<'static>>, PrivatePkcs8KeyDer<'static>, String) {
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.distinguished_name.push(DnType::CommonName, "test CA");
    let ca_key = KeyPair::generate().unwrap();
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();

    let mut leaf_params = CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap();
    leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let leaf_key = KeyPair::generate().unwrap();
    let leaf_cert = leaf_params
        .signed_by(&leaf_key, &Issuer::from_params(&ca_params, &ca_key))
        .unwrap();

    (
        vec![
            CertificateDer::from(leaf_cert.der().to_vec()),
            CertificateDer::from(ca_cert.der().to_vec()),
        ],
        PrivatePkcs8KeyDer::from(leaf_key.serialize_der()),
        ca_cert.pem(),
    )
}

#[test]
fn strict_tls_rejects_a_ca_true_leaf_and_insecure_accepts_it() {
    let dir = tempfile::tempdir().unwrap();
    let (chain, key) = ca_true_self_signed_leaf();
    let url = start_tls_server(tls_routes(), chain, key);

    let mut options = options(&url, dir.path());
    options.org = Some("acme".to_string());
    let error = crawl_from_api(&options).unwrap_err();
    assert!(
        error.to_string().to_lowercase().contains("certificate"),
        "{error}"
    );

    options.insecure = true;
    let snapshot = crawl_from_api(&options).unwrap();
    assert_eq!(snapshot.data.users.len(), 1);
}

#[test]
fn ca_file_trusts_a_private_ca_leaf() {
    let dir = tempfile::tempdir().unwrap();
    let (chain, key, ca_pem) = private_ca_leaf();
    let url = start_tls_server(tls_routes(), chain, key);
    let ca_path = dir.path().join("ca.pem");
    // A real bundle may also contain a private key; it must be ignored.
    std::fs::write(&ca_path, format!("{ca_pem}{PRIVATE_KEY}")).unwrap();

    let mut options = options(&url, dir.path());
    options.org = Some("acme".to_string());
    let strict = crawl_from_api(&options).unwrap_err();
    assert!(
        strict.to_string().to_lowercase().contains("certificate"),
        "{strict}"
    );

    options.ca_file = Some(ca_path);
    let snapshot = crawl_from_api(&options).unwrap();
    assert_eq!(snapshot.data.users.len(), 1);
}

#[test]
fn ca_file_without_a_certificate_fails_before_the_first_request() {
    let dir = tempfile::tempdir().unwrap();
    let ca_path = dir.path().join("keys.pem");
    let key = KeyPair::generate().unwrap();
    std::fs::write(&ca_path, key.serialize_pem()).unwrap();

    let mut options = options("https://127.0.0.1:1", dir.path());
    options.ca_file = Some(ca_path);
    let error = crawl_from_api(&options).unwrap_err();
    assert!(error.to_string().contains("no certificates found"), "{error}");
}
```

Run: `cargo test -p microwave-migrate --test from_api_test tls`
Expected: the test file does not compile because `FromApiOptions` has no
`ca_file`/`insecure` fields yet.

- [ ] **Step 3: Implement `TlsOptions` and the fetcher configuration**

In `crates/microwave-migrate/src/crawl.rs`:

```rust
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct TlsOptions<'a> {
    pub(crate) ca_file: Option<&'a Path>,
    pub(crate) insecure: bool,
}
```

Change `Fetcher::new` to take `tls: TlsOptions<'_>`. After the proxy block and
before `config.build()`, add:

```rust
let mut tls_config = ureq::tls::TlsConfig::builder()
    // Keep a private CA installed in the platform store working.
    .root_certs(ureq::tls::RootCerts::PlatformVerifier);
if tls.insecure {
    tls_config = tls_config.disable_verification(true);
} else if let Some(path) = tls.ca_file {
    let pem = std::fs::read(path).map_err(|source| MigrateError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    let mut certs = Vec::new();
    for item in ureq::tls::parse_pem(&pem) {
        match item {
            Ok(ureq::tls::PemItem::Certificate(cert)) => certs.push(cert),
            Ok(ureq::tls::PemItem::PrivateKey(_)) => {}
            Err(error) => {
                return Err(MigrateError::Config(format!(
                    "failed to parse CA bundle {}: {error}",
                    path.display()
                )));
            }
        }
    }
    if certs.is_empty() {
        return Err(MigrateError::Config(format!(
            "no certificates found in CA bundle {}",
            path.display()
        )));
    }
    tls_config = tls_config.root_certs(ureq::tls::RootCerts::new_with_certs(&certs));
}
config = config.tls_config(tls_config.build());
```

- [ ] **Step 4: Wire the options through the crawlers**

In `crates/microwave-migrate/src/from_api.rs`:

- Add to `FromApiOptions`:

```rust
/// PEM bundle of private CA certificates used to verify the legacy server.
pub ca_file: Option<PathBuf>,
/// Disable TLS certificate verification for this crawl.
pub insecure: bool,
```

- Initialize both in `FromApiOptions::new`: `ca_file: None, insecure: false`.
- In `Crawler::new`, pass
  `TlsOptions { ca_file: options.ca_file.as_deref(), insecure: options.insecure }`
  as the last argument to `Fetcher::new`, and import `TlsOptions` from
  `crate::crawl`.
- In `crates/microwave-migrate/src/goiardi.rs`, pass `TlsOptions::default()`
  as the last argument and add `TlsOptions` to the `crate::crawl` import.

Run: `cargo test -p microwave-migrate --test from_api_test`
Expected: PASS for the whole crawler suite, including the three new TLS tests.

- [ ] **Step 5: Add the CLI flags and warning**

In `bin/microwave-migrate/src/main.rs`, extend `Command::FromApi`:

```rust
/// PEM bundle of private CA certificates used to verify the legacy server.
#[arg(long, value_name = "PATH")]
ca_file: Option<PathBuf>,
/// Disable TLS certificate verification (legacy self-signed servers only).
///
/// The crawl is exposed to a network attacker. Prefer --ca-file.
#[arg(long, conflicts_with = "ca_file")]
insecure: bool,
```

Destructure both in the match arm, set `options.ca_file = ca_file;` and
`options.insecure = insecure;`, and print the warning before crawling:

```rust
if options.insecure {
    eprintln!("warning: TLS certificate verification is disabled for this crawl");
}
```

Run: `cargo test -p microwave-migrate-bin --test cli_test from_api`
Expected: PASS, including the existing from-api tests.

- [ ] **Step 6: Cover the flags in the CLI tests**

In `bin/microwave-migrate/tests/cli_test.rs`, extend
`from_api_help_lists_org_and_api_version`:

```rust
assert!(message.contains("--ca-file"));
assert!(message.contains("--insecure"));
```

Add:

```rust
#[test]
fn from_api_rejects_ca_file_together_with_insecure() {
    let dir = tempfile::tempdir().unwrap();
    let output = run(&[
        "from-api",
        "--url",
        "https://chef.example.com",
        "--client-name",
        "migration",
        "--key",
        dir.path().join("migration.pem").to_str().unwrap(),
        "--output",
        dir.path().join("snapshot.json").to_str().unwrap(),
        "--insecure",
        "--ca-file",
        dir.path().join("ca.pem").to_str().unwrap(),
    ]);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("cannot be used with"));
}
```

Run: `cargo test -p microwave-migrate-bin --test cli_test from_api`
Expected: PASS.

- [ ] **Step 7: Commit**

```bash
git add crates/microwave-migrate/Cargo.toml crates/microwave-migrate/src/crawl.rs \
  crates/microwave-migrate/src/from_api.rs crates/microwave-migrate/src/goiardi.rs \
  crates/microwave-migrate/tests/from_api_test.rs \
  bin/microwave-migrate/src/main.rs bin/microwave-migrate/tests/cli_test.rs
git commit -m "feat(migrate): add --ca-file and --insecure to from-api"
```

---

### Task 5: Update documentation and run the full verification

**Files:**
- Modify: `crates/microwave-migrate/README.md`
- Modify: `docs/deployment.md`

- [ ] **Step 1: Update the crate README**

In `crates/microwave-migrate/README.md`:

- In the `from-api` command examples, add one showing `--ca-file` and one
  showing `--insecure` with a one-line comment that it is for a legacy
  self-signed certificate.
- Under **What is crawled**, add
  `- containers and their ACLs (the twelve canonical containers are added when the source does not list them)`.
- In **Deferred**, remove "containers" from the first sentence.
- Add a paragraph after the signature paragraph explaining: strict
  verification uses the platform trust store by default; `--ca-file` replaces
  it with a PEM bundle; `--insecure` disables verification and prints a
  warning; a CA:TRUE leaf needs `--insecure` because webpki rejects it as an
  end entity.

- [ ] **Step 2: Update the deployment guide**

In `docs/deployment.md` section 11, after the `--bookshelf-dir` paragraph,
add one paragraph:

```markdown
If the legacy server presents a private CA, pass `--ca-file CA.pem`; if its
leaf certificate has `basicConstraints: CA:TRUE` (common on older
self-signed installs), no trust bundle can make rustls accept it as an
end-entity certificate, and `--insecure` is the explicit escape hatch. Both
flags are opt-in and `--insecure` prints a warning. The crawl records
organization containers and their ACLs, so `knife node list`, `client list`
and `cookbook list` work after import.
```

- [ ] **Step 3: Run the focused suites**

Run: `cargo test -p microwave-migrate`
Run: `cargo test -p microwave-migrate-bin`
Expected: PASS.

- [ ] **Step 4: Format, lint and run the workspace suite**

Run: `cargo fmt --all`
Run: `cargo clippy --workspace --all-targets`
Run: `cargo test --workspace`
Expected: PASS, with PostgreSQL tests skipping when no database is configured.

- [ ] **Step 5: Commit**

```bash
git add crates/microwave-migrate/README.md docs/deployment.md
git commit -m "docs(migrate): document containers and the from-api TLS controls"
```
