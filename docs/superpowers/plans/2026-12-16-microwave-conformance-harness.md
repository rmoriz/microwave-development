# Microwave Conformance Harness Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build a black-box conformance harness that tests microwave's extension surfaces against managed or external Chef-compatible servers.

**Architecture:** A new workspace crate `crates/microwave-conformance` with a `World` client/seeding layer, a managed `microwave-server` process guard, signed HTTP/MCP/CLI helpers, sinks and failure artifacts. Tests are split into portable suites (external-safe, `World` only) and managed suites (process/config/CLI); `scripts/run-conformance.sh` maps tags to test targets and enforces the mode split.

**Tech Stack:** Rust 2021, `tokio`, `reqwest`, `serde_json`, `toml`, `tempfile`, `uuid`, `thiserror`, `microwave-crypto` (signing only), bash runner, cargo tests.

**Spec:** `docs/superpowers/specs/2026-12-16-microwave-conformance-harness-design.md`

## Global Constraints

- Do not modify anything under `chef-server/oc-chef-pedant`.
- The harness may depend on `microwave-crypto` for request signing only; it must not import `microwave-api`, `microwave-config`, `microwave-store` or `microwave-mcp`.
- Crate is `publish = false`, inherits `[lints] workspace = true`, edition 2021, documented public items (`missing_docs` is a workspace lint).
- Managed tests use fresh temp dirs and loopback ephemeral ports; never fixed ports or shared mutable config.
- External mode uses only standard Chef HTTP API behavior and never starts/stops or configures the target.
- Defaults pinned by the spec: `X-Chef-Version` = `18.10.17`, sign version = `1.3`, API version = `0`, superuser name = `pivotal`; managed base config uses SQLite, local object store, `node_license = 25`, and generous rate limits.
- No Ruby, Bundler or network access in the harness tests.
- Do not add `Co-Authored-By` trailers to commits.

## Review Focus

- **Portable leakage:** a `portable_*` suite importing `ManagedServer` or relying on a microwave-only config/route would still pass locally against microwave but break external targets. The runner rejects managed tags in external mode and managed-only APIs are not reachable through `World`; review any new portable file for managed usage.
- **Failed server startup:** a config or bind failure must return a `HarnessError::Server` containing the artifact path and log tail, keep artifacts, and leave no child process behind.
- **External auth failure:** connecting with wrong credentials must surface a clear HTTP status error from provisioning instead of panicking or silently continuing.
- **Secret and trace leakage:** request traces and artifacts must never contain private keys, signatures or password values; trace JSON must redact `password`/`private_key`/`secret` fields.
- **Secret rotation and restart in MCP:** a token set via `microwave-ctl set-secret mcp <org>` works immediately, the replaced token gets `401`, and a restart keeps the secret working.

---

### Task 1: Crate scaffold, config builder and managed server lifecycle

**Files:**
- Modify: `Cargo.toml` (workspace members: add `crates/microwave-conformance`)
- Create: `crates/microwave-conformance/Cargo.toml`
- Create: `crates/microwave-conformance/src/lib.rs`
- Create: `crates/microwave-conformance/src/error.rs`
- Create: `crates/microwave-conformance/src/config.rs`
- Create: `crates/microwave-conformance/src/artifacts.rs`
- Create: `crates/microwave-conformance/src/server.rs`
- Create: `crates/microwave-conformance/tests/managed_harness.rs`

**Interfaces:**
- Consumes: workspace dependencies already declared in root `Cargo.toml` (`tokio`, `reqwest`, `serde_json`, `toml`, `tempfile`, `uuid`, `thiserror`, `chrono`, `base64`); `microwave-crypto = { path = "../microwave-crypto" }`.
- Produces:
  - `pub enum HarnessError { Io, Http, Crypto, Config(String), Server(String), Protocol(String), Unavailable(&'static str) }` (implements `std::error::Error`, `From` for io/http/crypto)
  - `pub struct ServerConfig` with `new(port: u16, data_dir: &Path) -> Self`, `set(&mut self, dotted_path: &str, value: toml::Value)`, `set_str`, `set_bool`, `set_int`, `render(&self) -> String`, `write_to(&self, path: &Path) -> Result<(), HarnessError>`
  - `pub struct RunDir` with `create(prefix: &str) -> Result<Self, HarnessError>`, `path(&self) -> &Path`, `keep(&mut self)`
  - `pub struct ManagedServer` with `pub async fn start(edit: impl FnOnce(&mut ServerConfig)) -> Result<Self, HarnessError>`, `base_url() -> &str`, `config_path() -> &Path`, `data_dir() -> &Path`, `artifact_dir() -> &Path`, `pid() -> u32`, `pub async fn restart(&mut self) -> Result<(), HarnessError>`

- [ ] **Step 1: Create the crate scaffold and write the failing lifecycle tests**

`crates/microwave-conformance/Cargo.toml`:

```toml
[package]
name = "microwave-conformance"
version.workspace = true
edition.workspace = true
license.workspace = true
rust-version.workspace = true
publish = false

[dependencies]
base64.workspace = true
chrono.workspace = true
microwave-crypto = { path = "../microwave-crypto" }
reqwest.workspace = true
serde.workspace = true
serde_json.workspace = true
tempfile.workspace = true
thiserror.workspace = true
tokio = { workspace = true, features = ["macros", "rt-multi-thread", "net", "time", "process", "fs", "signal"] }
toml.workspace = true
uuid.workspace = true

[lints]
workspace = true
```

Add `crates/microwave-conformance/tests/managed_harness.rs` with tests named:
- `starts_server_and_restarts_on_the_same_data`: `ManagedServer::start(|_| {}).await.unwrap()`, plain reqwest `GET {base_url}/_status` is 200; assert `<data_dir>/pivotal.pem` exists; `let before_pid = server.pid(); server.restart().await.unwrap(); assert_eq!(status, 200); assert!(server.data_dir().join("pivotal.pem").exists());` (pid may be checked for being non-zero, not as an inequality assertion).
- `writes_config_overrides_and_reports_startup_failure`: start with `|c| c.set_str("server.bind", "not-an-address")`; the call returns `Err(HarnessError::Server(message))` and `message` contains `server.log`; the artifact directory still exists with `microwave.toml` and `server.log`. Verify `ServerConfig::render()` contains a nested key set through `set_bool("mcp.enabled", true)`.
- `run_dir_keep_persists_and_default_drop_removes`: create a `RunDir`, capture path, call `keep()`, drop, assert directory exists, remove it; create another, drop, assert missing.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cd crates/microwave-conformance && cargo test --test managed_harness`
Expected: FAIL — crate/types do not exist yet.

- [ ] **Step 3: Implement error, config, artifacts and managed server lifecycle**

- `error.rs`: enum variants from Interfaces, `#[error("...")]` messages including context, `#[from]` for `std::io::Error`, `reqwest::Error`, `microwave_crypto::CryptoError`.
- `config.rs`: base TOML tables from the spec (bind `127.0.0.1:<port>`, data dir and SQLite URL, license 25 with upgrade URL, limits `in_flight=128` and rate/burst `5000`/`10000` for global/source/org/principal, `[limits] queue_timeout_ms = 5000`). `set(dotted_path, value)` walks/creates tables split on `.`; typed setters wrap values. `render` serializes with `toml::to_string_pretty`.
- `artifacts.rs`: root from `MW_CONFORMANCE_ARTIFACTS` if set, else `<workspace target>/conformance` derived from `CARGO_MANIFEST_DIR`; `RunDir::create(prefix)` makes `<root>/<prefix>-<8 hex uuid>/`, default `Drop` removes directory unless `keep()` was called; expose a small internal decision helper for keep-on-failure used by `ManagedServer::Drop` (`std::thread::panicking() || MW_CONFORMANCE_KEEP=1` prints the path and calls `keep`).
- `server.rs`: find binary from `MW_SERVER_BIN` else `<workspace>/target/debug/microwave-server`; missing binary error tells the caller to build `microwave-server` or use `scripts/run-conformance.sh`. Pick an unused loopback port by binding `TcpListener::bind("127.0.0.1:0")` and releasing it. Create artifact dir with `data/` and generated `microwave.toml`; spawn `microwave-server serve --config <config>`, redirect stdout/stderr to `<artifact>/server.log` (append on restart), poll `GET /_status` on plain HTTP every 50ms up to 60s; on early exit or timeout read the last ~40 lines of `server.log` into `HarnessError::Server` while keeping artifacts. `restart()` terminates the child (kill, wait) and starts a new child with the same config/data dir. `Drop` kills/waits the child best-effort and applies artifact retention; never leave a zombie.

Use `#[tokio::test(flavor = "multi_thread")]` for lifecycle tests. Build the binary once before running: `cargo build --bin microwave-server --bin microwave-ctl`.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo build --bin microwave-server --bin microwave-ctl && cargo test -p microwave-conformance --test managed_harness`
Expected: PASS (all three tests).

- [ ] **Step 5: Run fmt/clippy for the new crate and commit**

Run: `cargo fmt --all && cargo clippy -p microwave-conformance --all-targets -- -D warnings`
Then: `git add Cargo.toml Cargo.lock crates/microwave-conformance docs/superpowers/specs/2026-12-16-microwave-conformance-harness-design.md docs/superpowers/plans/2026-12-16-microwave-conformance-harness.md && git commit -m "feat(conformance): add harness crate with managed server lifecycle"`

---

### Task 2: Signed HTTP client, trace redaction and external target

**Files:**
- Create: `crates/microwave-conformance/src/client.rs`
- Create: `crates/microwave-conformance/src/world.rs`
- Modify: `crates/microwave-conformance/src/server.rs` (own a `World`, add `world(&self) -> &World`)
- Modify: `crates/microwave-conformance/src/lib.rs` (export client/world types)
- Modify: `crates/microwave-conformance/tests/managed_harness.rs` (add client/external tests)

**Interfaces:**
- Consumes: Task 1's `ManagedServer`, `HarnessError`, `RunDir`; `microwave_crypto::{sign_request, CanonicalRequest, SignVersion}`.
- Produces:
  - `pub struct SigningOptions { pub version: SignVersion, pub chef_version: String, pub api_version: String }` with `Default` = `V1_3`, `"18.10.17"`, `"0"`
  - `pub struct HttpResponse { pub status: u16, pub headers: reqwest::header::HeaderMap, pub body: Vec<u8> }` with `json(&self) -> Result<serde_json::Value, HarnessError>`, `text(&self) -> Result<String, HarnessError>`, `assert_status(self, expected: u16) -> Self`
  - `pub struct Client` with `request(&self, method: &str, path: &str, body: Option<&[u8]>) -> Result<HttpResponse, HarnessError>`, `get(&self, path: &str)`, `post_json(&self, path: &str, body: &serde_json::Value)`, `put_json(...)`, `delete(&self, path: &str)`
  - `pub struct ExternalTarget { pub base_url: String, pub superuser_name: String, pub superuser_key: String, pub signing: SigningOptions }` with `from_env() -> Result<Self, HarnessError>` and `from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, HarnessError>`
  - `pub struct World` with `connect(target: ExternalTarget) -> Result<Self, HarnessError>`, `base_url(&self) -> &str`, `superuser(&self) -> Client`, `artifacts_dir(&self) -> &Path`
  - `ManagedServer::world(&self) -> &World`

- [ ] **Step 1: Add failing tests to `managed_harness.rs`**

Tests named:
- `signed_superuser_request_and_redacted_trace`: start default server; `let resp = server.world().superuser().get("/organizations").await.unwrap(); assert_eq!(resp.status, 200); assert!(resp.json().unwrap().is_array());` Read `<artifact_dir>/http.jsonl`; assert it contains `"GET"`, `"/organizations"`, `"status":200`; assert it does not contain the contents of `<data_dir>/pivotal.pem` nor `"BEGIN PRIVATE KEY"` nor `"X-Ops-Authorization"`.
- `external_target_defaults_and_missing_url`: `ExternalTarget::from_lookup(|key| (key == "MW_CONFORMANCE_URL").then(|| "http://127.0.0.1:9".to_string()))` yields defaults `superuser_name == "pivotal"`, `signing.version == SignVersion::V1_3`, `chef_version == "18.10.17"`, `api_version == "0"`; missing URL returns `HarnessError::Config` mentioning `MW_CONFORMANCE_URL`.
- `external_connect_uses_standard_signed_api`: start a `ManagedServer`, read `pivotal.pem` from its data dir, build an `ExternalTarget` with its `base_url`, `superuser_name: "pivotal"`, that key and default signing; `World::connect(target).await.unwrap().superuser().get("/organizations").await.unwrap().assert_status(200)`; then `World::connect` with the same target but `superuser_key: "not-a-key"` — `create_org` (added in Task 3) is not available yet, so here assert that a request with a different user id returns `401` (build a `World::connect` target with `superuser_name: "nobody"`; Task 3 will add the wrong-key provisioning assertion).

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p microwave-conformance --test managed_harness`
Expected: FAIL — `World`, `ExternalTarget`, signed client missing.

- [ ] **Step 3: Implement client, tracing and world**

- `client.rs`: timestamp `chrono::Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)`; sign path with query stripped; body bytes hashed as sent. Headers: `content-type: application/json`, `accept: application/json`, `x-chef-version`, `x-ops-server-api-version`, `x-ops-sign` (`algorithm=sha1;version=1.0;`/`algorithm=sha1;version=1.1;`/`algorithm=sha256;version=1.3;`), `x-ops-userid`, `x-ops-timestamp`, `x-ops-content-hash`; base64 signature split into 60-byte `x-ops-authorization-<n>` chunks. Build a `reqwest::Client` per `Client` or shared via `OnceLock`.
- Trace: `Arc<Mutex<File>>` appending one JSON object per request to `<artifacts>/http.jsonl` with `method`, `path`, `status`, `duration_ms`, `request_body`, `response_body` (truncate bodies to 4096 chars). Recursively redact JSON object keys whose lowercase name contains `password`, `private_key`, `secret`, or `authorization`, replacing the value with `"[redacted]"`; never log request signing headers.
- `ExternalTarget::from_lookup`: read `MW_CONFORMANCE_URL` (required, trim trailing `/`), `MW_CONFORMANCE_SUPERUSER_NAME` default `pivotal`, key from `MW_CONFORMANCE_SUPERUSER_KEY` or `MW_CONFORMANCE_SUPERUSER_KEY_PATH` (read file; error if neither); signing from `MW_CONFORMANCE_CHEF_VERSION` (default `18.10.17`), `MW_CONFORMANCE_SIGN_VERSION` (`1.0`/`1.1`/`1.3`, default `1.3`; reject others with `Config` error), `MW_CONFORMANCE_API_VERSION` (default `0`).
- `World::connect`: stores base URL, superuser credentials, signing options, creates `RunDir` for this world's traces/keys if not supplied.
- `ManagedServer::start`: after readiness, read `<data_dir>/pivotal.pem`, build a `World::connect` with that `base_url` and key, store it; `world()` returns it. `restart()` must not invalidate the `World` (same URL/key/config; if port/key unchanged).

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test -p microwave-conformance --test managed_harness`
Expected: PASS.

- [ ] **Step 5: Commit**

Run: `cargo fmt --all && cargo clippy -p microwave-conformance --all-targets -- -D warnings`
Then: `git add crates/microwave-conformance && git commit -m "feat(conformance): add signed HTTP client and external target"`

---

### Task 3: Seeding organizations, actors and groups through the public API

**Files:**
- Create: `crates/microwave-conformance/src/seed.rs`
- Modify: `crates/microwave-conformance/src/world.rs` (org/actor methods)
- Modify: `crates/microwave-conformance/src/lib.rs` (exports, `unique_name`)
- Modify: `crates/microwave-conformance/tests/managed_harness.rs`

**Interfaces:**
- Consumes: Task 2's `Client`, `World`, `HttpResponse`; artifacts dir from `World`.
- Produces:
  - `pub fn unique_name(prefix: &str) -> String` (prefix plus 8 lowercase hex chars from `Uuid::new_v4()`)
  - `pub struct Actor { pub name: String }` with `client(&self) -> Client`
  - `pub struct Org { pub name: String, pub validator: Actor }`
  - `World` methods: `create_org(&self, name: &str) -> Result<Org, HarnessError>`, `create_client(&self, org: &str, name: &str, validator: bool) -> Result<Actor, HarnessError>`, `create_user(&self, name: &str, password: &str) -> Result<Actor, HarnessError>`, `set_group(&self, org: &str, group: &str, users: &[&str], clients: &[&str], groups: &[&str]) -> Result<(), HarnessError>`

- [ ] **Step 1: Add failing seeding tests**

Add to `managed_harness.rs`:
- `seeds_org_client_and_user_with_keys`: start default server; `let org_name = unique_name("seed"); let org = world.create_org(&org_name).await.unwrap(); assert_eq!(org.name, org_name);` `org.validator.client().get(&format!("/organizations/{org_name}")).await.unwrap().assert_status(200);` create client `"admin-client"` with `validator: false`, call `GET /organizations/{org_name}/nodes` and assert status 200 (if the new client lacks ACL, put it in `clients` group via `set_group` first and then assert 200 — verify against the server); create user `unique_name("user")` with password `"foobar"`; assert `<artifact_dir>/keys/<user>.pem` exists with mode `0600` (on Unix); call `set_group(&org_name, "users", &[&user.name], &[], &[])` and assert 200 path — implement `set_group` to expect 200.
- `org_creation_reports_http_errors`: with an external `World::connect` whose `superuser_key` is `"not-a-key"` or whose `superuser_name` is a bogus user, `create_org(&unique_name("bad"))` returns `Err(HarnessError::Server(msg))` or `Protocol`/`Server` error containing the HTTP status (`401` or `403`); no panic.
- Also extend `seeds_...` to read trace `http.jsonl` and assert the user creation request body does not contain `"foobar"` (password redaction).

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p microwave-conformance --test managed_harness`
Expected: FAIL — seed types/methods missing.

- [ ] **Step 3: Implement seeding**

- `create_org`: POST `/organizations` with `{"name": name, "full_name": name, "org_type": "Business"}` using superuser; require status 201 (or accept 200/201); parse validator key from `private_key` or `chef_key.private_key`; validator name from `clientname` falling back to `"{name}-validator"`; build `Actor` with superuser signing options and trace; write key to `<artifacts>/keys/<org>.pem` with mode `0600`.
- `create_client`: POST `/organizations/{org}/clients` with `{"name": name, "validator": validator, "create_key": true}`; parse private key from `private_key` or `chef_key.private_key`; write key file `0600`.
- `create_user`: POST `/users` with `username`, `email = "{name}@example.test"`, `first_name`/`last_name`/`display_name = name`, `password`, `create_key = true`; parse key and write file.
- `set_group`: PUT `/organizations/{org}/groups/{group}` with `{"groupname": group, "actors": {"users": users, "clients": clients, "groups": groups}}`; require 200.
- All non-expected statuses return `HarnessError::Server` including method, path, status and response body; never panic on server error. `Actor` clones share the same trace; `Actor::client()` returns a signed `Client` using the actor's key and the world's signing options.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test -p microwave-conformance --test managed_harness`
Expected: PASS.

- [ ] **Step 5: Commit**

Run: `cargo fmt --all && cargo clippy -p microwave-conformance --all-targets -- -D warnings`
Then: `git add crates/microwave-conformance && git commit -m "feat(conformance): bootstrap actors through the public Chef API"`

---

### Task 4: Portable fixture, managed/external switch and portable smoke suite

**Files:**
- Modify: `crates/microwave-conformance/src/world.rs` (`World::from_env`, hidden managed ownership)
- Create: `crates/microwave-conformance/tests/portable_smoke.rs`
- Modify: `crates/microwave-conformance/tests/managed_harness.rs` (external mode smoke assertion if needed)

**Interfaces:**
- Consumes: Task 1's `ManagedServer`/config, Task 2's `ExternalTarget`/`World::connect`, Task 3's seeding methods.
- Produces: `World::from_env() -> Result<World, HarnessError>`; `MW_CONFORMANCE_TARGET` = `managed` (default) or `external`.

- [ ] **Step 1: Write the failing portable smoke test**

`tests/portable_smoke.rs` must use only `World` APIs (no `ManagedServer`, no config, no ctl):

```rust
#[tokio::test(flavor = "multi_thread")]
async fn portable_org_and_object_lifecycle() {
    let world = World::from_env().await.expect("portable world starts");
    let org_name = unique_name("smoke");
    let org = world.create_org(&org_name).await.expect("create org");
    let client = world.create_client(&org_name, "smoke-client", false).await.expect("create client");
    assert_eq!(client.name, "smoke-client");
    org.validator.client().get(&format!("/organizations/{org_name}")).await.expect("validator request").assert_status(200);

    let su = world.superuser();
    su.post_json(&format!("/organizations/{org_name}/data"), &serde_json::json!({"name":"bag"})).await.expect("create data bag").assert_status(201);
    su.post_json(&format!("/organizations/{org_name}/data/bag"), &serde_json::json!({"id":"item","value":7})).await.expect("create item").assert_status(201);
    let item = su.get(&format!("/organizations/{org_name}/data/bag/item")).await.expect("get item");
    item.assert_status(200);
    assert_eq!(item.json().expect("json")["value"], 7);
    su.delete(&format!("/organizations/{org_name}/data/bag/item")).await.expect("delete item").assert_status(200);
}
```

Confirm exact success statuses against the running server while implementing (Chef data bag create may return `201`; adjust the assertion to the server's standard response only if a real Chef-compatible server uses the same documented status).

Also add a test in `managed_harness.rs` named `world_from_env_managed_starts_hidden_server` that sets `MW_CONFORMANCE_TARGET=managed` only if env mutation is safe; prefer factoring env reading through an internal testable lookup helper so the unit test can assert default + `external` mapping without mutating process env. The portable test itself is the integration proof.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p microwave-conformance --test portable_smoke`
Expected: FAIL — `World::from_env` missing.

- [ ] **Step 3: Implement `World::from_env` and hidden managed ownership**

- Read `MW_CONFORMANCE_TARGET`: absent/`managed` => start a private `ManagedServer::start(|_| {})` with default config, take its `World` and keep ownership of the process/config/artifacts inside an `Option<Box<ManagedOwned>>` field on `World`; `external` => `ExternalTarget::from_env()` then `World::connect`; anything else => `HarnessError::Config` naming the variable and accepted values.
- `ManagedOwned` drop: kill/wait child, keep artifacts when `std::thread::panicking()` or `MW_CONFORMANCE_KEEP=1`, print kept artifact path; ensure no child survives when `World` drops normally.
- Keep `ManagedServer` ownership path working as before: its `world()` borrows a `World` that does not own the process; do not double-kill.

- [ ] **Step 4: Run both suites and both target paths**

Run:
- `cargo test -p microwave-conformance --test managed_harness --test portable_smoke` (managed default)
- `cargo build --bin microwave-server --bin microwave-ctl`
- Start a temporary server manually (or use an existing local test instance) and run:
  `MW_CONFORMANCE_TARGET=external MW_CONFORMANCE_URL=http://127.0.0.1:<port> MW_CONFORMANCE_SUPERUSER_KEY_PATH=<data_dir>/pivotal.pem cargo test -p microwave-conformance --test portable_smoke`
Expected: PASS in both modes; no orphaned server process after tests.

- [ ] **Step 5: Commit**

Run: `cargo fmt --all && cargo clippy -p microwave-conformance --all-targets -- -D warnings`
Then: `git add crates/microwave-conformance && git commit -m "feat(conformance): add portable world fixture and smoke suite"`

---

### Task 5: `microwave-ctl` wrapper, MCP client and managed MCP pilot suite

**Files:**
- Create: `crates/microwave-conformance/src/ctl.rs`
- Create: `crates/microwave-conformance/src/mcp.rs`
- Modify: `crates/microwave-conformance/src/server.rs` (`ctl(&self) -> Ctl<'_>`)
- Modify: `crates/microwave-conformance/src/lib.rs`
- Create: `crates/microwave-conformance/tests/managed_mcp.rs`
- Modify: `crates/microwave-conformance/tests/managed_harness.rs` (optional ctl smoke)

**Interfaces:**
- Consumes: Task 1's `ManagedServer` config path and binary discovery; Task 2's `HttpResponse`; Task 3's `unique_name` and seeding.
- Produces:
  - `pub struct Ctl<'a>` with `run(&self, args: &[&str]) -> Result<CtlOutput, HarnessError>` and `set_secret(&self, group: &str, name: &str, value: &str) -> Result<(), HarnessError>`
  - `pub struct CtlOutput { pub status: i32, pub stdout: String, pub stderr: String }`
  - `pub struct McpClient` with `new(base_url: &str, org: &str, token: &str) -> Self`, `post_raw(&self, body: &serde_json::Value) -> Result<HttpResponse, HarnessError>`, `request(&self, method: &str, params: serde_json::Value) -> Result<serde_json::Value, HarnessError>`, `initialize(&self) -> Result<serde_json::Value, HarnessError>`, `list_tools(&self) -> Result<Vec<serde_json::Value>, HarnessError>`, `call_tool(&self, name: &str, arguments: serde_json::Value) -> Result<serde_json::Value, HarnessError>`

- [ ] **Step 1: Write failing tests in `managed_mcp.rs` and unit tests in `mcp.rs`**

`managed_mcp.rs`:
- `mcp_secret_rotation_and_restart_flow`:
  - `let org_name = unique_name("mcp"); let token1 = "token-one"; let token2 = "token-two";`
  - Start `ManagedServer::start(|c| { c.set_bool("mcp.enabled", true); c.set_str(&format!("mcp.organizations.{org_name}.principal"), "pivotal"); })` (no inline token, so the secret source is used).
  - `world.create_org(&org_name)`; create a client or use superuser to verify nodes later (`world.superuser()`).
  - `McpClient::new(server.base_url(), &org_name, "wrong")` `post_raw(initialize_jsonrpc())` returns `HttpResponse` with `status == 401`; header `www-authenticate` contains `Bearer`.
  - `server.ctl().set_secret("mcp", &org_name, token1).unwrap()`; client with token1 `initialize()` returns object with `"result"`; `list_tools()` contains names `list_nodes` and `create_node`.
  - `call_tool("create_node", json!({"name":"web1","environment":"_default"}))` returns result without `"isError": true`; signed `GET /organizations/{org}/nodes/web1` returns 200; `call_tool("list_nodes", json!({"query":"web"}))` result text mentions `web1`.
  - `set_secret("mcp", &org_name, token2)`; token1 initialize returns 401; token2 initialize succeeds; `server.restart().await`; token2 initialize still succeeds.
- Unit tests in `mcp.rs` for response parsing: JSON response body parses to value; SSE body (`event: message\ndata: {"jsonrpc":"2.0",...}\n\n`) extracts the data JSON; JSON-RPC error object maps to `HarnessError::Protocol` containing the message.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p microwave-conformance --test managed_mcp --lib mcp`
Expected: FAIL — `Ctl`, `McpClient` missing.

- [ ] **Step 3: Implement ctl, MCP client and tool helpers**

- `ctl.rs`: resolve binary from `MW_CTL_BIN` else `<workspace>/target/debug/microwave-ctl`; `run` executes `microwave-ctl --config <config_path> <args...>` with `tokio::process::Command`, captures output, returns `CtlOutput` even on non-zero exit (spawn errors become `HarnessError::Io/Server`). `set_secret` calls `run(&["set-secret", group, name, value])` and maps non-zero status to `HarnessError::Server` including stderr.
- `mcp.rs`: `post_raw` POSTs to `{base_url}/organizations/{org}/mcp` with `content-type: application/json`, `accept: application/json, text/event-stream`, optional `authorization: Bearer <token>`; do not use the signed client. `request` increments a JSON-RPC id, wraps `{"jsonrpc":"2.0","id":id,"method":method,"params":params}`, calls `post_raw`, requires 200, parses JSON or SSE payload, returns the `result` field or maps a JSON-RPC `error` to `HarnessError::Protocol` with `message`. `initialize` uses protocol version `2025-03-26`, empty capabilities, clientInfo name `microwave-conformance`, version `0.1`. `list_tools` returns `result.tools` array. `call_tool` returns `result` object.
- Optional helper in `managed_mcp.rs`: extract text content from a tool result (`result["content"][0]["text"]`) inside the test, not in the library, unless shared by later suites.
- Add `ManagedServer::ctl(&self) -> Ctl<'_>` and binary path for ctl in server module.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test -p microwave-conformance --test managed_mcp --lib mcp`
Expected: PASS.

- [ ] **Step 5: Commit**

Run: `cargo fmt --all && cargo clippy -p microwave-conformance --all-targets -- -D warnings`
Then: `git add crates/microwave-conformance && git commit -m "feat(conformance): add ctl wrapper, MCP client and MCP pilot suite"`

---

### Task 6: SMTP and HTTP callback sinks

**Files:**
- Create: `crates/microwave-conformance/src/sinks/mod.rs`
- Create: `crates/microwave-conformance/src/sinks/smtp.rs`
- Create: `crates/microwave-conformance/src/sinks/http.rs`
- Modify: `crates/microwave-conformance/src/lib.rs`

**Interfaces:**
- Consumes: `tokio` net/fs/time/sync; `HarnessError`.
- Produces:
  - `pub struct SmtpSink` with `pub async fn start() -> Result<Self, HarnessError>`, `address(&self) -> SocketAddr`, `messages(&self) -> Vec<CapturedMail>`, `pub async fn wait_for_mail(&self, predicate: impl Fn(&CapturedMail) -> bool, timeout: Duration) -> Result<CapturedMail, HarnessError>`
  - `pub struct CapturedMail { pub from: String, pub to: Vec<String>, pub data: String }`
  - `pub struct HttpSink` with `pub async fn start() -> Result<Self, HarnessError>`, `url(&self) -> String`, `set_response(&self, status: u16, body: String)`, `requests(&self) -> Vec<CapturedHttpRequest>`, `pub async fn wait_for_request(&self, predicate: impl Fn(&CapturedHttpRequest) -> bool, timeout: Duration) -> Result<CapturedHttpRequest, HarnessError>`
  - `pub struct CapturedHttpRequest { pub method: String, pub path: String, pub headers: Vec<(String, String)>, pub body: Vec<u8> }`

- [ ] **Step 1: Write failing unit tests in `src/sinks/smtp.rs` and `src/sinks/http.rs`**

- SMTP test: start `SmtpSink::start().await`, connect via `tokio::net::TcpStream` to `address()`, perform a minimal plaintext SMTP dialogue (`EHLO test`, `MAIL FROM:<a@example.test>`, `RCPT TO:<b@example.test>`, `DATA`, `Subject: hi\r\n\r\nbody\r\n.\r\n`, `QUIT`), assert responses are 2xx/3xx, then `wait_for_mail` with a predicate on recipient finds one mail with `to == ["b@example.test"]` and body containing `Subject: hi` and `body`; a predicate that never matches with a 100ms timeout returns `HarnessError::Protocol`/timeout error rather than hanging.
- HTTP test: start `HttpSink::start().await`; `set_response(202, "accepted")`; POST JSON to `url() + "/hook?x=1"` using reqwest; assert status 202/body; `wait_for_request` finds method `POST`, path `/hook`, captured body; check timeout behavior similarly.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p microwave-conformance --lib sinks`
Expected: FAIL — sink modules/types missing.

- [ ] **Step 3: Implement sinks**

- `smtp.rs`: bind `127.0.0.1:0`; accept connections in a background task; implement a tolerant plaintext SMTP state machine (220 greeting, EHLO/HELO 250 with no extensions or minimal `250 OK`, MAIL/RCPT 250, DATA 354, collect until `\r\n.\r\n`, 250, QUIT 221, RSET 250, unknown 500). Store messages in `Arc<Mutex<Vec<CapturedMail>>>`; `wait_for_mail` polls every 20ms until timeout using `tokio::time::Instant`. No STARTTLS/auth needed for tests (config `mail.security = "none"`).
- `http.rs`: bind `127.0.0.1:0`; minimal HTTP/1.1 server using `tokio::io` (read headers, `content-length` body; no external HTTP server dependency), record method/path (path without query), headers, body, respond with configured status/body and `content-type: application/json`; `url()` returns `http://127.0.0.1:<port>`.
- Export both from `sinks/mod.rs` and `lib.rs`. Both sinks are managed-only API (tests are unit tests here; later suites use them with config overrides).

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test -p microwave-conformance --lib sinks`
Expected: PASS.

- [ ] **Step 5: Commit**

Run: `cargo fmt --all && cargo clippy -p microwave-conformance --all-targets -- -D warnings`
Then: `git add crates/microwave-conformance && git commit -m "feat(conformance): add SMTP and HTTP callback sinks"`

---

### Task 7: Runner script, documentation and full verification

**Files:**
- Create: `scripts/run-conformance.sh`
- Create: `docs/conformance.md`
- Modify: `AGENTS.md` (testing table / harness notes)
- Modify: `docs/index.md` (link to conformance guide)

**Interfaces:**
- Consumes: Tasks 1–6 crate, binaries `microwave-server` and `microwave-ctl`, test targets `managed_harness`, `managed_mcp`, `portable_smoke`.
- Produces: `scripts/run-conformance.sh [TAG ...]` with `PORTABLE_TAGS=(smoke)` and `MANAGED_TAGS=(harness mcp)`, managed default mode and `MW_CONFORMANCE_TARGET=external` mode; docs describing usage and portable/managed rules.

- [ ] **Step 1: Write the failing runner behavior check**

Before implementing the script, verify the expected contract by running the planned commands once the script is drafted; add a small self-check in the script: derive test source files from `crates/microwave-conformance/tests/{portable_,managed_}*.rs` and exit non-zero listing any file whose tag is missing from the lists. Test by creating a temporary `tests/managed_unlisted.rs` (remove it immediately after) and running `scripts/run-conformance.sh --list` or `scripts/run-conformance.sh harness`; expected error mentions `managed_unlisted`.

- [ ] **Step 2: Implement the runner and docs**

`scripts/run-conformance.sh` (bash, `set -euo pipefail`):
- Resolve `ROOT` from script dir. Tag lists:
  - `PORTABLE_TAGS=(smoke)` mapping tag -> `portable_<tag>`
  - `MANAGED_TAGS=(harness mcp)` mapping tag -> `managed_<tag>`
- `--list` prints available tags for the current mode and exits 0. Unknown tag exits 2 with the valid list.
- Managed mode (default): export `MW_CONFORMANCE_TARGET=managed`; unless `MW_SKIP_BUILD=1`, run `cargo build --locked --bin microwave-server --bin microwave-ctl` from `ROOT`; export `MW_SERVER_BIN` and `MW_CTL_BIN` if not set; create artifact root `MW_CONFORMANCE_ARTIFACTS` default `mktemp -d "${TMPDIR:-/tmp}/mw-conformance.XXXXXX"`; export `MW_CONFORMANCE_ARTIFACTS`; run each requested tag with `cargo test -p microwave-conformance --test <target> -- --nocapture`; collect pass/fail per tag, print a summary table, return non-zero if any tag failed. With no args run all union of managed and portable tags.
- External mode (`MW_CONFORMANCE_TARGET=external`): reject any managed tag with exit 2 and message that only portable tags are allowed (list them); do not build, start or stop anything; require `MW_CONFORMANCE_URL` and key env, run requested portable tags with cargo test using the existing env; with no args run all `PORTABLE_TAGS`.
- Ensure `tests/portable_*.rs` / `tests/managed_*.rs` discovered files are covered by the tag lists; an unlisted file fails before running any tag.
- Artifacts path printed at the end; on failure print the path.

`docs/conformance.md`:
- Purpose and relation to pedant/in-process tests.
- Managed quickstart: `scripts/run-conformance.sh`, `... smoke`, `... mcp`, `MW_SKIP_BUILD=1`.
- External target usage: env vars list and exact example command with `MW_CONFORMANCE_TARGET=external`, pointing `portable_smoke` at another Chef-compatible server; note disposable test server with superuser/org-creation permission, only portable tags, never managed tags.
- How to add a portable vs managed suite (file naming, `World` vs `ManagedServer`, no internal crate imports, portable rules), tag list update in `scripts/run-conformance.sh`.
- Artifacts/debugging (`http.jsonl`, `server.log`, `microwave.toml`, `MW_CONFORMANCE_KEEP=1`), limitations/first milestone.

`AGENTS.md`: add a row in "Which tests to run" for `crates/microwave-conformance/**` -> `scripts/run-conformance.sh harness` (and note full managed suite after adding domains) or a short harness note near testing docs. `docs/index.md`: add a concise link to `conformance.md` in the existing list without inventing counts.

- [ ] **Step 3: Run the script in both modes and check failures**

Run:
- `scripts/run-conformance.sh --list`
- `scripts/run-conformance.sh harness`
- `MW_CONFORMANCE_TARGET=external scripts/run-conformance.sh mcp` — expect exit 2 with managed-only message.
- `scripts/run-conformance.sh smoke`
- `bash -n scripts/run-conformance.sh`
- `python3 scripts/check-claims.py`
Expected: all pass; external-managed rejection exits 2; no orphaned `microwave-server` processes (`pgrep -fl microwave-server` shows none from the run).

- [ ] **Step 4: Final full verification and commit**

Run:
- `cargo fmt --all --check`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo test -p microwave-conformance`
- `cargo test --workspace` (managed suites included; if workspace runtime is too large, at minimum `cargo test -p microwave-conformance --all-targets` and document which workspace check ran)
- `python3 scripts/check-claims.py`

Then: `git add scripts/run-conformance.sh docs/conformance.md AGENTS.md docs/index.md && git commit -m "docs(conformance): add runner script and harness guide"`
