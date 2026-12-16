# Live Converge Log Streaming Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Stream a converging node's log lines and resource/run events in real time to an org-scoped, Chef-signed SSE endpoint, fed by a `client.d` handler installed by the `microwave` cookbook.

**Architecture:** The node-side Ruby handler and log tee batch records and POST them with the node's Chef signature to `POST /organizations/:org/converge-stream`; the server validates them, stamps org/node/run/ts/sequence and publishes them to an in-process per-org hub. `GET /organizations/:org/converge-stream` subscribes to that hub as an SSE stream, filtered by the principal's node Read ACLs.

**Tech Stack:** Rust (axum 0.8 + `sse` feature, tokio broadcast/watch), serde; Ruby (stdlib + `Chef::ServerAPI` in `cinc-client`), ChefSpec/RSpec cookbook tests; Docusaurus docs.

**Spec:** `docs/superpowers/specs/2026-12-16-converge-log-streaming-design.md`

## Global Constraints

- Section `[converge_stream]` defaults: `enabled = false`, `max_subscribers_per_org = 32`, `buffered_events_per_org = 1024`, `heartbeat_seconds = 15`. Env overrides `MW_CONVERGE_STREAM__ENABLED`, `MW_CONVERGE_STREAM__MAX_SUBSCRIBERS_PER_ORG`, `MW_CONVERGE_STREAM__BUFFERED_EVENTS_PER_ORG`, `MW_CONVERGE_STREAM__HEARTBEAT_SECONDS`; zero values for the three numeric keys fail validation with key `converge_stream.<field>`.
- Ingest limits: body 1 MiB, at most 500 events per batch, `line` truncated (on a char boundary) to at most 8192 bytes with suffix `[truncated]`. Ingest is client-only: `ActorType::Client` and `node_name == principal.name`, else `403`.
- SSE headers: `Content-Type: text/event-stream`, `Cache-Control: no-cache`, `X-Accel-Buffering: no`; no `Content-Encoding`. Events: `id: <boot_id>-<seq>` (random UUID boot id), `event: log|resource|run|dropped|resync`; every data record carries `org`, `node_name`, `run_id`, `ts` (RFC 3339 UTC millis), `kind`, and kind fields. Heartbeat comment every `heartbeat_seconds`.
- Control events: `dropped` data `{"dropped":N}` (id = latest id when present), `resync` data `{}`. `Last-Event-ID` replays following buffered records if boot id matches and no record was evicted, else emits `resync` and goes live; no header starts live only.
- Subscribe: `?node=<name>` exact filter (404 missing, 403 unreadable); unfiltered events filtered by per-node Read ACL (superuser bypass, per-subscriber cache TTL 5 s, checked with `check_permission`). Subscriber cap reached → `503` with `Retry-After` (`crate::limits::layer::overloaded(1)`).
- SSE `GET` is admitted and rate-limited normally but its admission permits are released when the response head is produced (no `hold_until_body_ends`). Server shutdown closes all streams.
- Node side: opt-in recipe `microwave::converge_logs`; `run_id = run_status.run_id`; capture from `run_start`; final flush waits at most 1.0 s; no streamer error may escape into the run; `run` end event is enqueued before the final flush; thread-local `:microwave_converge_logs_shipper` suppresses capture of shipper's own log writes.
- `cargo fmt --all` and `cargo clippy --workspace --all-targets` before committing Rust; one focused commit per task. `README.md` has pre-existing uncommitted edits: never stage them (use `git add -p` for README).
- No schema changes. Hub is in-process only; docs state the multi-replica limitation.

## Review Focus

1. Slow or failing server on the node: `finish_run` must return within ~1 s and transport exceptions must never escape the handler or log device (tested in Task 7).
2. Hostile or malformed ingest input: >1 MiB body → 413, >500 events / missing required fields / bad JSON → 400, overlong multibyte `line` truncated on a char boundary to ≤8192 bytes without rejecting the batch, invalid/missing `ts` replaced by server time (Task 3).
3. Subscriber pressure and disconnect: cap returns 503 with `Retry-After`, dropping the response frees the slot, lagging subscriber gets `dropped`, held stream does not pin admission permits (Tasks 2, 4, 5).
4. Auth and ACL edges: unsigned/malformed signature rejected, non-member user rejected, client spoofing another node rejected, `?node` missing/unreadable gives 404/403, unfiltered stream hides unreadable nodes' events (Tasks 3, 4).
5. Reconnect and lifecycle: Last-Event-ID from another boot or evicted record yields `resync`, a caught-up or old valid id replays without loss, shutdown ends open streams promptly and later subscribers still connect after a slot is freed (Tasks 2, 4, 6).

---

### Task 1: `[converge_stream]` configuration

**Files:**
- Modify: `crates/microwave-config/src/config.rs` (struct list around line 15, defaults/validation near lines 171-215, env overrides near line 879, env doc comment near line 400)
- Test: `crates/microwave-config/tests/config_test.rs`

**Interfaces:**
- Consumes: existing `Config` serde defaults, `apply_env`, `parse_bool`, `parse_value`, `validate_services`, `ConfigError::InvalidValue`.
- Produces: `pub converge_stream: ConvergeStreamConfig` on `Config`; `pub struct ConvergeStreamConfig { pub enabled: bool, pub max_subscribers_per_org: usize, pub buffered_events_per_org: usize, pub heartbeat_seconds: u64 }` with `#[serde(default)]`, `Default` = `false, 32, 1024, 15`.

- [ ] **Step 1: Write failing config tests** in `config_test.rs`:

```rust
#[test]
fn converge_stream_defaults_are_off_with_bounded_hub() {
    let c = Config::default();
    assert!(!c.converge_stream.enabled);
    assert_eq!(c.converge_stream.max_subscribers_per_org, 32);
    assert_eq!(c.converge_stream.buffered_events_per_org, 1024);
    assert_eq!(c.converge_stream.heartbeat_seconds, 15);
}

#[test]
fn converge_stream_env_overrides_and_zero_rejected() {
    let _guard = ENV_LOCK.lock().unwrap();
    for (k, v) in [
        ("MW_CONVERGE_STREAM__ENABLED", "true"),
        ("MW_CONVERGE_STREAM__MAX_SUBSCRIBERS_PER_ORG", "4"),
        ("MW_CONVERGE_STREAM__BUFFERED_EVENTS_PER_ORG", "64"),
        ("MW_CONVERGE_STREAM__HEARTBEAT_SECONDS", "5"),
    ] { std::env::set_var(k, v); }
    let mut c = Config::default();
    c.apply_env().unwrap();
    assert!(c.converge_stream.enabled);
    assert_eq!(c.converge_stream.max_subscribers_per_org, 4);
    assert_eq!(c.converge_stream.buffered_events_per_org, 64);
    assert_eq!(c.converge_stream.heartbeat_seconds, 5);
    for k in [
        "MW_CONVERGE_STREAM__ENABLED",
        "MW_CONVERGE_STREAM__MAX_SUBSCRIBERS_PER_ORG",
        "MW_CONVERGE_STREAM__BUFFERED_EVENTS_PER_ORG",
        "MW_CONVERGE_STREAM__HEARTBEAT_SECONDS",
    ] { std::env::remove_var(k); }

    for (field, toml) in [
        ("max_subscribers_per_org", "[converge_stream]\nmax_subscribers_per_org = 0\n"),
        ("buffered_events_per_org", "[converge_stream]\nbuffered_events_per_org = 0\n"),
        ("heartbeat_seconds", "[converge_stream]\nheartbeat_seconds = 0\n"),
    ] {
        let err = Config::from_toml_str(toml).unwrap_err();
        assert!(format!("{err:?}").contains(&format!("converge_stream.{field}")));
    }
}
```

Also assert `Config::from_toml_str("[converge_stream]\nenabled = true\n")` parses with defaults for the rest.

- [ ] **Step 2: Run it and verify failure** — `cargo test -p microwave-config --test config_test converge_stream` → compile error / missing field.

- [ ] **Step 3: Implement** `ConvergeStreamConfig` (derive `Debug, Clone, Serialize, Deserialize, PartialEq, Eq`, `#[serde(default)]`), add the field to `Config`, implement `Default`, parse/validate in `parse_toml` (or `validate_services`: reject each numeric `0` with `ConfigError::InvalidValue { key: "converge_stream.<field>", value: "0" }`), add `MW_CONVERGE_STREAM__*` handling in `apply_env` using `parse_bool`/`parse_value`, and append the env names to the `apply_env` doc comment.

- [ ] **Step 4: Run tests** — `cargo test -p microwave-config` → PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/microwave-config/src/config.rs crates/microwave-config/tests/config_test.rs
git commit -m "feat(config): add converge stream settings"
```

---

### Task 2: Hub, record types and `AppState` wiring

**Files:**
- Create: `crates/microwave-api/src/converge_stream.rs`
- Modify: `crates/microwave-api/src/lib.rs` (add `pub mod converge_stream;` beside other modules)
- Modify: `crates/microwave-api/src/state.rs` (add field + construct in `with_metrics`)
- Test: unit tests in `crates/microwave-api/src/converge_stream.rs` (`#[cfg(test)] mod tests`)

**Interfaces:**
- Consumes: `microwave_config::ConvergeStreamConfig`, `tokio::sync::{broadcast, watch}`, `chrono::{DateTime, SecondsFormat, Utc}`, `uuid::Uuid`.
- Produces (all `pub` in `microwave_api::converge_stream`):
```rust
pub const MAX_LINE_BYTES: usize = 8192;
pub const MAX_EVENTS_PER_BATCH: usize = 500;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EventKind { Log, Resource, Run }
impl EventKind { pub fn as_str(self) -> &'static str; } // "log" | "resource" | "run"

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct StreamError {
    #[serde(default, skip_serializing_if = "Option::is_none")] pub class: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub message: Option<String>,
}

/// One ingest event: `ts` is per-event; kind-specific fields are optional and
/// validated by `validate_and_prepare`; serialization skips absent fields.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct StreamEvent {
    pub kind: EventKind,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub ts: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub level: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub line: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub resource_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub resource_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub error: Option<StreamError>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StreamRecord {
    #[serde(skip_serializing)] pub id: String, // format!("{boot_id}-{seq}")
    pub org: String,
    pub node_name: String,
    pub run_id: String,
    pub ts: String,
    #[serde(flatten)] pub event: StreamEvent, // event.ts is None in a record
}

pub enum SubscribeError { TooManySubscribers }

pub struct Subscription { /* private: receiver: broadcast::Receiver<Arc<StreamRecord>>,
    replay: VecDeque<Arc<StreamRecord>>, resync: bool, shutdown: watch::Receiver<bool>, guard */ }
impl Drop for Subscription { /* decrement org subscriber count */ }

pub struct ConvergeStreamHub { /* boot_id, capacities, Mutex<HashMap<String, OrgState>>, watch::Sender<bool> */ }
impl ConvergeStreamHub {
    pub fn from_config(config: &ConvergeStreamConfig) -> Self;
    /// Validates/normalizes timestamps (RFC3339 -> UTC millis, invalid/missing
    /// -> now), assigns per-org seq ids, pushes to ring (bounded), broadcasts;
    /// strips event.ts after moving it into record.ts. Returns count.
    pub fn publish(&self, org_id: &str, org_name: &str, node_name: &str, run_id: &str, events: Vec<StreamEvent>) -> usize;
    pub fn subscribe(&self, org_id: &str, last_event_id: Option<&str>) -> Result<Subscription, SubscribeError>;
    pub fn latest_id(&self, org_id: &str) -> Option<String>;
    pub fn shutdown(&self);
}
```
`AppState` gets `pub converge_stream: Arc<crate::converge_stream::ConvergeStreamHub>` built in `with_metrics` from `&config.converge_stream`.

- [ ] **Step 1: Write failing hub unit tests** in `converge_stream.rs`:
  - `publish_stamps_identity_timestamps_and_ids`: publish 2 events for org `acme` (org_id `o1`), node `web1`, run `r1`, one with `ts = Some("2026-10-27T10:00:00+02:00")`, one with `ts = Some("nope")`; assert ids end in `-1`/`-2` with the same boot prefix, first `ts == "2026-10-27T08:00:00.000Z"`, second parses RFC3339 and ends with `Z` with length 24, serialized JSON contains `"node_name":"web1"`, `"kind":"log"` and no duplicate `ts`.
  - `subscribe_replays_after_last_event_id_without_gap`: capacity 3; publish 1..=2; subscribe with `Some("<id-of-1>")` → replay is `[id-2]`, `resync == false`; subscribe with `None` → replay empty, `resync == false`.
  - `unknown_boot_or_evicted_or_future_id_resyncs`: capacity 2; publish 1..=3 (ring holds 2,3); subscribe with id of `1` (evicted) → `resync == true`; wrong boot id → resync; id with seq 99 → resync; id of `3` (equal next_seq) → no resync, empty replay.
  - `subscriber_cap_counts_and_drop_frees_slot`: cap 1; first subscribe ok, second `Err(TooManySubscribers)`; drop first; third ok. Different orgs do not share the cap.
  - `lagged_receiver_observes_lagged_error`: capacity 1; subscribe; publish 2 without polling receiver; `subscription.receiver.try_recv()` returns `Err(TryRecvError::Lagged(1))` (test module may touch private fields).
  - `shutdown_signal_flips`: subscribe; `*subscription.shutdown.borrow() == false`; `hub.shutdown()`; `subscription.shutdown.changed().await` Ok, value true.

- [ ] **Step 2: Run tests to verify failure** — `cargo test -p microwave-api --lib converge_stream` fails (module missing).

- [ ] **Step 3: Implement** types, hub (lazy org entry created on subscribe or publish; channel capacity `buffered_events_per_org.max(1)`; ring `VecDeque<(u64, Arc<StreamRecord>)>` bounded to the same capacity), replay/resync logic, guard Drop, shutdown `watch::channel(false)`. Wire field in `state.rs`.

- [ ] **Step 4: Run tests** — `cargo test -p microwave-api --lib converge_stream` → PASS; `cargo test -p microwave-api --lib state` (or full `--lib`) → PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/microwave-api/src/converge_stream.rs crates/microwave-api/src/lib.rs crates/microwave-api/src/state.rs
git commit -m "feat(api): add converge stream hub and record types"
```

---

### Task 3: Signed ingest endpoint `POST /organizations/:org/converge-stream`

**Files:**
- Modify: `crates/microwave-api/src/converge_stream.rs` (routes, ingest handler, validation/truncation)
- Modify: `crates/microwave-api/src/lib.rs` (middleware merge)
- Create: `crates/microwave-api/tests/converge_stream_test.rs`

**Interfaces:**
- Consumes: Task 1 config, Task 2 hub/types, `crate::helpers::organization`, `crate::ApiError`, `support::signed_request`.
- Produces: `pub fn routes() -> Router<AppState>` with `.route("/organizations/{organization}/converge-stream", post(ingest))` and `.layer(DefaultBodyLimit::max(MAX_INGEST_BYTES))`, `pub const MAX_INGEST_BYTES: usize = 1_048_576;`. Handler returns `200` JSON `{}` on success.

**Behaviour to implement:**
- `ingest(State, Extension<AuthContext>, Bytes) -> Result<Json<Value>, ApiError>`.
- `organization(&auth)?`; if `auth.principal.actor_type != ActorType::Client` → `ApiError::forbidden_with("client principal required")`; parse `serde_json::from_slice::<IngestBatch>` where `IngestBatch { node_name: String, run_id: String, events: Vec<StreamEvent> }` (bad JSON → `ApiError::bad_request("Invalid JSON")`); `node_name != auth.principal.name` → 403 `forbidden_with("node_name does not match authenticated client")`; `run_id.trim().is_empty()` → 400 `bad_request("Field 'run_id' missing")`; `events.len() > MAX_EVENTS_PER_BATCH` → 400 `bad_request("too many events in batch")`; empty `events` → 200 `{}` no publish.
- Per event required non-empty strings: `Log` → `line` (may be empty? require the field present; empty string is accepted); `Resource` → `resource_type`, `resource_name`, `action`, `status`; `Run` → `status`. Missing/empty → 400 `bad_request("Invalid event")`. Truncate `Log.line` to `MAX_LINE_BYTES` bytes on a char boundary, appending `[truncated]` while keeping total length ≤ 8192 bytes (reserve suffix length).
- Merge into `lib.rs` router immediately after the data-collector block:
```rust
if state.config.converge_stream.enabled {
    inner = inner.merge(converge_stream::routes());
}
```
- Disabled route is absent → router fallback returns 404.

- [ ] **Step 1: Write failing integration tests** in `converge_stream_test.rs`:

```rust
// helpers: enabled_config(), app_with_stream(config) -> (AppState, Router)
// support::add_org(&state, "acme").await; create clients via signed POST
// /organizations/acme/clients {"name":"web1","public_key": support::PUBLIC_KEY}
fn batch(node: &str, run: &str, events: Value) -> Vec<u8> { json!({"node_name":node,"run_id":run,"events":events}).to_string().into_bytes() }
```
Tests (names + key assertions):
  - `disabled_route_returns_404`: default config, signed POST as pivotal → 404.
  - `ingest_requires_signed_authentication`: unsigned POST with header `x-chef-version: 19.4.47` → 401; malformed `x-ops-sign` request → 401.
  - `client_ingests_batch_and_empty_batch_is_noop`: signed POST as client `web1` with log/resource/run events → 200 `{}`; empty events → 200; user `pivotal` → 403; client `web1` with `node_name: "web2"` → 403.
  - `malformed_and_oversized_batches_are_rejected`: `not-json` → 400; `events: vec![json!({"kind":"log","line":"x"}); 501]` → 400; missing `resource_type` → 400; body of `MAX_INGEST_BYTES + 1` bytes signed as `web1` → 413.
  - `overlong_multibyte_line_is_truncated_on_char_boundary`: log line `"ä".repeat(5000)` → 200; check via a hub subscriber (subscribe `acme` via `state.converge_stream.subscribe("acme_id"... )` or read the record after subscribing before POST) that `line.unwrap().len() <= 8192`, `is_char_boundary` valid (String valid UTF-8) and ends with `[truncated]`.
  - `missing_or_invalid_ts_becomes_server_time`: post event with `"ts":"nope"` → published record ts parseable RFC3339 UTC millis; same for omitted ts.

- [ ] **Step 2: Run tests to verify failure** — `cargo test -p microwave-api --test converge_stream_test` fails (route absent).

- [ ] **Step 3: Implement** the route, handler, validation, truncation, and `lib.rs` merge.

- [ ] **Step 4: Run tests** — `cargo test -p microwave-api --test converge_stream_test` → PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/microwave-api/src/converge_stream.rs crates/microwave-api/src/lib.rs crates/microwave-api/tests/converge_stream_test.rs
git commit -m "feat(api): add signed converge stream ingest endpoint"
```

---

### Task 4: SSE subscribe endpoint `GET /organizations/:org/converge-stream`

**Files:**
- Modify: `Cargo.toml` (workspace axum: `axum = { version = "0.8", features = ["sse"] }`)
- Modify: `crates/microwave-api/src/converge_stream.rs` (route `.get(subscribe)`, `SubscribeParams`, `NodeReadFilter`, SSE stream state)
- Modify: `crates/microwave-api/tests/converge_stream_test.rs`
- Modify: `Cargo.lock` only if cargo updates it for the feature.

**Interfaces:**
- Consumes: Task 2 `Subscription` fields, `crate::helpers::{organization, require_permission, is_superuser}`, `store.find_node`, `store.check_permission`, `Permission::Read`, `crate::limits::layer::overloaded`, `axum::response::sse::{Event, KeepAlive, Sse}`, `futures_util::stream::unfold`.
- Produces:
```rust
#[derive(Deserialize)]
struct SubscribeParams { node: Option<String> }
const ACL_CACHE_TTL: Duration = Duration::from_secs(5);
struct NodeReadFilter { allowed: HashMap<String, (bool, Instant)> }
impl NodeReadFilter {
    async fn can_read(&mut self, state: &AppState, auth: &AuthContext, org: &Org, node_name: &str) -> bool;
}
```
- `subscribe(State<AppState>, Extension<AuthContext>, Query<SubscribeParams>, HeaderMap) -> Result<Response, ApiError>` returning `Ok(response)` where response may be `overloaded(1).into_response()` on `TooManySubscribers`.
- Event construction: `Event::default().id(record.id.clone()).event(record.event.kind.as_str()).data(serde_json::to_string(record).expect("record serializes"))`; control events `event("resync").data("{}")` and `event("dropped").data(json!({"dropped": n}).to_string())` (with `.id(latest_id)` when `hub.latest_id(&org_id)` returns `Some`).
- Response: `Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(heartbeat_seconds)).text("keepalive")).into_response()` with header `x-accel-buffering: no` added.

**Behaviour to implement:**
- `?node`: `find_node` → `ApiError::not_found(format!("Cannot load node '{node}'"))`; `require_permission(&state, &auth, &node.authz_id, Permission::Read).await?`.
- Subscribe via `state.converge_stream.subscribe(&org.id, last_event_id)` where `last_event_id` is header `last-event-id` when valid UTF-8; `TooManySubscribers` → `Ok(crate::limits::layer::overloaded(1))`.
- `NodeReadFilter::can_read`: superuser → true (cache not required); cache hit <5 s → value; miss: `find_node` None → false; else `check_permission(&auth.principal.authz_id, &node.authz_id, Permission::Read)` (store error → false/log) and cache.
- Stream loop: (1) drain `subscription.replay` first, applying node filter + ACL filter; (2) if `subscription.resync` emit `resync` once; (3) if `*subscription.shutdown.borrow()` return None; select on `subscription.shutdown.changed()` → return None, and `subscription.receiver.recv()`: `Ok(record)` → filter node name + `can_read`, yield data event for matches else keep looping; `Err(Lagged(n))` → yield `dropped`; `Err(Closed)` → return None.

- [ ] **Step 1: Add failing tests** in `converge_stream_test.rs` (read SSE with `let mut stream = response.into_body().into_data_stream();` + `futures_util::StreamExt::next`; parse chunks by accumulating until `\n\n` and splitting `id:`, `event:`, `data:` lines):
  - `stream_delivers_records_from_multiple_nodes_with_identity`: create nodes `web1`,`web2` as pivotal (`PUT /organizations/acme/nodes/web1`), clients `web1`,`web2`; open signed GET as `pivotal`; POST batch as `web1` with a log, as `web2` with a run event; read two events: `event: log` then `event: run`, each data JSON has `org:"acme"`, matching `node_name`, `run_id`, `ts`, `kind`, and SSE `id` is non-empty and both share boot-id prefix with different suffixes.
  - `event_kinds_map_to_kind_fields`: resource event arrives as `event: resource` with `resource_type:"service"`, `resource_name:"nginx"`, `action:"restart"`, `status:"updated"`, `duration_ms:18`; log carries `level` and `line`.
  - `node_query_filters_stream`: open signed GET `.../converge-stream?node=web1`; ingest web2 then web1; first data event is `node_name == "web1"`.
  - `node_filter_missing_or_unreadable`: `?node=missing` → 404; user `agent` (created via `support::add_user`, `support::associate`) without read on `web2` → `?node=web2` 403.
  - `unfiltered_stream_applies_node_read_acl`: set node `web1` Read to user `agent` only via `state.sqlite().set_acl_for_permission_split(&authz_id, Permission::Read, &["agent".into()], &[], &[])` (authz id from `state.store.find_acl_target(&org.id, "nodes", "web1")`); signed GET as `agent`; ingest web2 then web1 as respective clients; first event is `web1`. Also assert a non-member user gets 403.
  - `last_event_id_replay_and_resync`: open stream, ingest event1, capture its id; ingest event2; open new stream with header `Last-Event-ID: <id1>` → first event is event2 with its id; open with `Last-Event-ID: other-boot-1` → first event is `event: resync` data `{}`.
  - `slow_subscriber_gets_dropped`: config `buffered_events_per_org = 2`; open stream as pivotal; ingest 3 events before polling body; first streamed event is `event: dropped` with `dropped >= 1`.
  - `subscriber_cap_returns_503_and_drop_frees_slot`: config `max_subscribers_per_org = 1`; first GET 200; second GET 503 with `Retry-After` header; drop first response; third GET 200.
  - `stream_headers_and_no_compression`: GET with `Accept-Encoding: gzip` → `content-type: text/event-stream`, `cache-control: no-cache`, `x-accel-buffering: no`, no `content-encoding`.
  - `heartbeat_is_emitted`: config `heartbeat_seconds = 1`; open stream with no events; next chunk within 2 s contains `keepalive`.
  - `shutdown_closes_open_stream`: open stream; `state.converge_stream.shutdown()`; stream ends (`stream.next().await` is `None` within 1 s).

- [ ] **Step 2: Run tests to verify failure** — `cargo test -p microwave-api --test converge_stream_test` fails on GET route / missing SSE feature.

- [ ] **Step 3: Implement** route, handler, ACL filter, SSE stream; enable axum `sse` feature.

- [ ] **Step 4: Run tests** — `cargo test -p microwave-api --test converge_stream_test` → PASS.

- [ ] **Step 5: Commit** (include `Cargo.lock` only if changed)

```bash
git add Cargo.toml Cargo.lock crates/microwave-api/src/converge_stream.rs crates/microwave-api/tests/converge_stream_test.rs
git commit -m "feat(api): add SSE subscribe endpoint for converge streams"
```

---

### Task 5: Release admission permits after SSE connect

**Files:**
- Modify: `crates/microwave-api/src/converge_stream.rs` (path helper + unit test)
- Modify: `crates/microwave-api/src/limits/layer.rs` (admission)
- Modify: `crates/microwave-api/tests/converge_stream_test.rs`

**Interfaces:**
- Produces: `pub(crate) fn is_subscribe_request(method: &axum::http::Method, path: &str) -> bool` — true only for `Method::GET` and paths whose `/`-trimmed segments are exactly `organizations`, non-empty `<org>`, `converge-stream` (trailing slash accepted because admission runs before trailing-slash normalization).
- Consumes in `admission`: compute `let subscribe = crate::converge_stream::is_subscribe_request(request.method(), request.uri().path());` before `next.run`; after the response, `if subscribe { return response; }` instead of `hold_until_body_ends(response, permits)`. Admission and source/global rate+concurrency accounting for the connect stay unchanged.

- [ ] **Step 1: Write failing tests**:
  - Unit test in `converge_stream.rs`: `is_subscribe_request` true for `GET /organizations/acme/converge-stream` and `GET /organizations/acme/converge-stream/`; false for `POST` same path, `/organizations/acme/converge-stream/extra`, `/organizations//converge-stream`, `/organizations/acme/converge-streams`.
  - Integration test `held_stream_does_not_pin_admission_permit`: config `enabled = true`, `limits.enabled = true`, `limits.global.in_flight = 1`, `limits.queue_timeout_ms = 0`, `limits.source.rate_per_second = 1000`, `limits.source.burst = 1000`, org/principal limits high enough; open SSE GET as pivotal (hold response, do not drain body); then signed GET `/organizations/acme/nodes` as pivotal → `200` (with the bug it is `503`).

- [ ] **Step 2: Run tests to verify failure** — `cargo test -p microwave-api --test converge_stream_test held_stream_does_not_pin_admission_permit` fails with 503.

- [ ] **Step 3: Implement** helper and admission change.

- [ ] **Step 4: Run tests** — `cargo test -p microwave-api --test converge_stream_test held_stream` and `cargo test -p microwave-api --test limits_test` → PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/microwave-api/src/converge_stream.rs crates/microwave-api/src/limits/layer.rs crates/microwave-api/tests/converge_stream_test.rs
git commit -m "fix(api): release admission permits after SSE connect"
```

---

### Task 6: Close open streams on server shutdown

**Files:**
- Modify: `bin/microwave-server/src/main.rs` (`serve`)

**Interfaces:**
- Consumes: `state.converge_stream.shutdown()` from Task 2 and existing `shutdown: Arc<tokio::sync::Notify>` (`notify_one` is used, so no second waiter may be added).
- Produces: in `serve`, clone `let hub = Arc::clone(&state.converge_stream);` before the TLS/plain branches; inside the existing TLS shutdown task call `hub.shutdown();` immediately before `shutdown_handle.graceful_shutdown(...)`; in the plain branch call `hub.shutdown();` inside the `with_graceful_shutdown` future after `shutdown.notified().await` and before it returns. Clone per branch so both branches own a hub handle.

- [ ] **Step 1: Implement** the wiring. (The stream-closing behavior is already covered by `shutdown_closes_open_stream` in Task 4.)
- [ ] **Step 2: Verify** — `cargo check -p microwave-server` (or workspace `cargo check --workspace`) succeeds; `cargo test -p microwave-api --test converge_stream_test shutdown_closes_open_stream` passes.
- [ ] **Step 3: Commit**

```bash
git add bin/microwave-server/src/main.rs
git commit -m "fix(server): close converge streams on shutdown"
```

---

### Task 7: Cookbook streamer library and unit specs

**Files:**
- Create: `cookbooks/microwave/files/default/converge_logs.rb`
- Create: `cookbooks/microwave/spec/converge_logs_spec.rb`

**Interfaces (Ruby, module `Microwave::ConvergeLogs`):**
```ruby
MAX_FLUSH_WAIT_SECONDS = 1.0
SHIPPER_THREAD_KEY = :microwave_converge_logs_shipper

class Streamer
  # Keyword args with defaults from spec: server_url: nil, node_name: nil,
  # batch_interval_ms: 1000, max_batch_events: 200, max_batch_bytes: 65_536,
  # max_queue_events: 5000, max_line_bytes: 8192, http_timeout_ms: 2000,
  # transport: nil  # callable #call(payload); default ServerApiTransport.new(server_url)
  def start_run(run_id)        # resets state, starts flusher thread, records run/started event
  def active?                   # true from start_run until finish_run completes
  def record_event(hash)        # no-op unless active; bounded enqueue (drop + dropped_count++)
  def record_log_line(line)     # builds {kind:'log', level: from '[time] LEVEL: msg' if present, line:, ts:}; enqueues
  def finish_run(status, error: nil) # enqueues {kind:'run', status:, error:} even if queue full;
                                 # signals flush, joins thread <= MAX_FLUSH_WAIT_SECONDS, then kills/abandons;
                                 # always clears active state, never raises
  def dropped_count
end

class LogDevice
  # write(message): never raises; splits into complete lines (keeps partial tail);
  # no-op when SHIPPER_THREAD_KEY is set on current thread or streamer not active;
  # passes lines to streamer.record_log_line. close: flushes partial tail.
  # sync=(_value): no-op.
end

class EventHandler
  # all callbacks rescue StandardError and never raise
  # run_start(version, run_status) -> streamer.start_run(run_status.run_id)
  # resource_action_start(resource, action, *) -> status 'started'
  # resource_updated(resource, action) -> 'updated'; resource_skipped(..., _conditional=nil) -> 'skipped'
  # resource_failed(resource, action, exception) -> 'failed' with error {class:, message:}
  # run_completed(_node, _run_status = nil) -> finish_run('success')
  # run_failed(exception, _run_status = nil) -> finish_run('failure', error: {class: exception.class.name, message: exception.message})
end

class ServerApiTransport
  # call(payload): Chef::ServerAPI.new(server_url).post('converge-stream', payload)
end

def self.install!(server_url: nil, node_name: nil, **tuning) # builds Streamer + EventHandler,
  # appends handler to Chef::Config[:event_handlers], appends LogDevice.new(streamer) to
  # Array(Chef::Config[:log_location]) and stores the array back; returns streamer
```
Record shapes match the spec JSON: `{ts:, kind: 'log', level:, line:}`, `{ts:, kind: 'resource', resource_type:, resource_name:, action:, status:, duration_ms: (omitted)}`, `{ts:, kind: 'run', status:, error:}`. `ts = Time.now.utc.iso8601(3)`. Batch payload `{"node_name"=>..., "run_id"=>..., "events"=>[...]}`. Flusher: pops batches by `max_batch_events`/`max_batch_bytes` or after `batch_interval_ms`; wraps each `transport.call(payload)` in `Timeout.timeout(http_timeout_ms / 1000.0)` with `SHIPPER_THREAD_KEY` set around the call; rescues all errors; after 3 consecutive failed batches stops posting for the rest of the run. Bounded queue drops new records when full (except the finish `run` event).

- [ ] **Step 1: Write failing specs** in `cookbooks/microwave/spec/converge_logs_spec.rb` (`require_relative 'spec_helper'`, `load File.expand_path('../files/default/converge_logs.rb', __dir__)`):
  - `run_start captures run id and emits a started run event`: fake `run_status = double(run_id: 'run-42')`; injected transport `->(payload) { posts << payload }`; handler `run_start('19', run_status)`, then `run_completed(nil, run_status)`; assert every posted payload has `run_id == 'run-42'`/`node_name`, events include `{kind:'run', status:'started'}` first and `{kind:'run', status:'success'}` last; assert `streamer.active?` false before `run_start`.
  - `resource events carry type name action status`: `resource = double(resource_name: :service, name: 'nginx')`; call `resource_action_start(resource,'restart')`, `resource_updated(resource,'restart')`, `resource_failed(resource,'restart', RuntimeError.new('boom'))`; finish; payload events include statuses `started`,`updated`,`failed` with `resource_type: 'service'`, `resource_name: 'nginx'`, `action: 'restart'` and failed `error.class == 'RuntimeError'`, `error.message == 'boom'`.
  - `log tee parses level and reassembles partial lines`: `device = LogDevice.new(streamer)` with active run; `device.write("[2026-12-16T10:00:00Z] INFO: hel")`, `device.write("lo\nworld\n")`; finish; log events are `{level:'info', line:'hello'}` and `{line:'world'}` (second has no level).
  - `tee suppresses shipper thread and inactive writes and never raises`: before `start_run`, write ignored; with active run set `Thread.current[:microwave_converge_logs_shipper] = true`, write ignored, clear; passing an object whose `to_s` raises still returns without raising.
  - `queue is bounded and finish run event survives a full queue`: `max_queue_events: 2`, `batch_interval_ms: 60_000`; record 5 events before finish (the bounded queue keeps events 1 and 2, drops 3-5); `dropped_count == 3`; finish with capture transport; posted payloads contain events 1 and 2 plus the run success event, and none of 3-5.
  - `finish_run is bounded and swallows transport failures`: transport sleeps 5 s; record one event; start; `started = monotonic`; `finish_run('success')`; elapsed < 2.5 s; and a separate case where transport raises `StandardError` three times → no exception escapes, posts stop at 3 and later events are not posted.
  - `batching splits by max_batch_events`: `max_batch_events: 2`, long interval; record 5 events; finish (5 events + run end = 6 queued events); assertions: three posted payloads, each with exactly 2 events, and the union of posted events equals all recorded events.
  - `install registers handler and log device`: stub `Chef::Config[:chef_server_url]`, `[:node_name]`, `[:event_handlers]` (`[]`), `[:log_location]` (`STDOUT`); call `install!`; assert `Chef::Config[:event_handlers].length == 1`, `Array(Chef::Config[:log_location])` includes a `LogDevice`.

- [ ] **Step 2: Run specs to verify failure** — `cd cookbooks/microwave && bundle exec rspec spec/converge_logs_spec.rb` → fail (file missing).

- [ ] **Step 3: Implement** the library file.

- [ ] **Step 4: Run specs** — `cd cookbooks/microwave && bundle exec rspec spec/converge_logs_spec.rb` → PASS.

- [ ] **Step 5: Commit**

```bash
git add cookbooks/microwave/files/default/converge_logs.rb cookbooks/microwave/spec/converge_logs_spec.rb
git commit -m "feat(cookbook): add converge logs client streamer library"
```

---

### Task 8: `microwave::converge_logs` recipe, attributes and cookbook docs

**Files:**
- Modify: `cookbooks/microwave/attributes/default.rb`
- Create: `cookbooks/microwave/recipes/converge_logs.rb`
- Create: `cookbooks/microwave/templates/converge_logs_client_d.rb.erb`
- Modify: `cookbooks/microwave/metadata.rb` (add `recipe 'microwave::converge_logs', '...'` line)
- Modify: `cookbooks/microwave/README.md` (recipe table, new section with usage and attribute table)
- Modify: `cookbooks/microwave/spec/metadata_spec.rb` (recipe list includes `'microwave::converge_logs'`)
- Create: `cookbooks/microwave/spec/converge_logs_recipe_spec.rb`

**Interfaces:**
- Attributes under `node['microwave']['converge_logs']`: `server_url` nil, `node_name` nil, `client_d_dir` nil, `batch_interval_ms` 1000, `max_batch_events` 200, `max_batch_bytes` 65_536, `max_queue_events` 5000, `max_line_bytes` 8192, `http_timeout_ms` 2000.
- Recipe: `client_d_dir = node['microwave']['converge_logs']['client_d_dir'].to_s.empty? ? Chef::Config[:client_d_dir] : node['microwave']['converge_logs']['client_d_dir']`; raises when still empty. Declares `directory '/usr/local/lib/microwave'` (root 0755), `cookbook_file '/usr/local/lib/microwave/converge_logs.rb'` (source `converge_logs.rb`, root 0644), `directory client_d_dir`, and `template File.join(client_d_dir, '90-microwave-converge-logs.rb')` (source `converge_logs_client_d.rb.erb`, root 0644) with variables server_url/node_name (nil stays nil; library resolves `Chef::Config` defaults) and numeric tuning values.
- Template renders a `require '/usr/local/lib/microwave/converge_logs'` and `Microwave::ConvergeLogs.install!(server_url: <%= @server_url.inspect %>, node_name: <%= @node_name.inspect %>, batch_interval_ms: <%= @batch_interval_ms.to_i %>, ...)` call.

- [ ] **Step 1: Write failing recipe spec** in `converge_logs_recipe_spec.rb`:
```ruby
require_relative 'spec_helper'

describe 'microwave::converge_logs' do
  let(:chef_run) do
    ChefSpec::SoloRunner.new(platform: 'debian', version: '13') do |node|
      node.normal['microwave']['converge_logs']['client_d_dir'] = '/etc/cinc/client.d'
    end.converge('microwave::converge_logs')
  end

  it 'installs the library and renders the client.d drop-in with defaults' do
    expect(chef_run).to create_directory('/usr/local/lib/microwave')
    expect(chef_run).to create_cookbook_file('/usr/local/lib/microwave/converge_logs.rb')
    expect(chef_run).to create_directory('/etc/cinc/client.d')
    expect(chef_run).to render_file('/etc/cinc/client.d/90-microwave-converge-logs.rb')
      .with_content(%r{Microwave::ConvergeLogs\.install!})
      .with_content(/batch_interval_ms: 1000/)
      .with_content(/max_batch_events: 200/)
      .with_content(/server_url: nil/)
  end
end
```
Add a second context overriding `server_url`, `node_name`, `batch_interval_ms`, `http_timeout_ms` and asserting those rendered values, and a context where `client_d_dir` is nil asserting the path comes from `Chef::Config[:client_d_dir]` (`allow(Chef::Config).to receive(:[]).and_call_original; allow(Chef::Config).to receive(:[]).with(:client_d_dir).and_return('/etc/cinc/client.d')`).

- [ ] **Step 2: Run specs to verify failure** — `cd cookbooks/microwave && bundle exec rspec spec/converge_logs_recipe_spec.rb` fails (recipe missing).
- [ ] **Step 3: Implement** attributes, recipe, template, metadata/README/spec list updates.
- [ ] **Step 4: Run specs** — `cd cookbooks/microwave && bundle exec rspec` → PASS.
- [ ] **Step 5: Commit**

```bash
git add cookbooks/microwave/attributes/default.rb cookbooks/microwave/recipes/converge_logs.rb cookbooks/microwave/templates/converge_logs_client_d.rb.erb cookbooks/microwave/metadata.rb cookbooks/microwave/README.md cookbooks/microwave/spec/metadata_spec.rb cookbooks/microwave/spec/converge_logs_recipe_spec.rb
git commit -m "feat(cookbook): add microwave::converge_logs recipe"
```

---

### Task 9: Server documentation and docs site wiring

**Files:**
- Create: `docs/converge-streaming.md`
- Modify: `docs/index.md`, `docs/deployment.md` (config table rows near the Data Collector rows, API endpoint table row, optional short subsection)
- Modify: `README.md` (one new row in the "What works" table; stage only that new hunk with `git add -p`, leaving the pre-existing edits unstaged)
- Modify: `website/docs/docusaurus.config.ts` (include list), `website/docs/sidebars.ts` (Operator guides entry)

**Content required in `docs/converge-streaming.md`:**
- What it does and the two halves: server config `[converge_stream]` (table with the four keys, defaults, env vars, `enabled = false` default, limit constants) and opt-in cookbook recipe `microwave::converge_logs` (usage snippet + attribute table).
- Ingest request JSON example with `node_name`, `run_id`, `events` (log/resource/run forms), semantics (client-only, node_name match, 1 MiB / 500 events / 8 KiB line truncation, ts normalization).
- SSE stream format example (the `id:`/`event:`/`data:` blocks from the spec), record fields, `event` kinds, `dropped`/`resync` control events, heartbeat, and a `curl -N` example showing the signed Chef headers (`X-Ops-Sign`, `X-Ops-Userid`, `X-Ops-Timestamp`, `X-Ops-Content-Hash`, `X-Ops-Authorization-1`, `X-Ops-Server-API-Version`) with a note to sign with the caller's key, plus `?node=` and `Last-Event-ID`.
- Permissions/ACL behavior, subscriber cap and 503 + Retry-After, `run_id` joins to `node_runs`/MCP run tools, node-side capture window and 1 s best-effort end flush, in-process-only single-replica limitation, and that stream records are not persisted (use the data collector `store = local|both` + MCP for finished runs).

- [ ] **Step 1: Write the doc and wire links/config/sidebar.** Add the deployment config-reference rows:
  `converge_stream.enabled` / `MW_CONVERGE_STREAM__ENABLED` default `false`; `converge_stream.max_subscribers_per_org` / `MW_CONVERGE_STREAM__MAX_SUBSCRIBERS_PER_ORG` default `32`; `converge_stream.buffered_events_per_org` / `MW_CONVERGE_STREAM__BUFFERED_EVENTS_PER_ORG` default `1024`; `converge_stream.heartbeat_seconds` / `MW_CONVERGE_STREAM__HEARTBEAT_SECONDS` default `15`. Add API table rows for `POST /organizations/:org/converge-stream` (signed client ingest) and `GET /organizations/:org/converge-stream` (signed SSE, ACL-filtered).
- [ ] **Step 2: Verify docs** — `cd website/docs && npm run build` → succeeds with no broken-link errors; `python3 scripts/check-claims.py` → passes (fix any claim entry it demands); `git diff --stat` confirms no unrelated README hunks staged.
- [ ] **Step 3: Commit** (use `git add -p README.md` and accept only the new row)
```bash
git add docs/converge-streaming.md docs/index.md docs/deployment.md website/docs/docusaurus.config.ts website/docs/sidebars.ts
git commit -m "docs(converge-streaming): document live converge logs"
```

---

## Final verification (after all tasks)

- `cargo fmt --all -- --check`
- `cargo clippy --workspace --all-targets`
- `cargo test --workspace`
- `cd cookbooks/microwave && bundle exec rspec`
- `cd website/docs && npm run build`
