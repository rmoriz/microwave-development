# Live Converge Log Streaming — Design

- **Date:** 2026-12-16
- **Status:** Draft for approval
- **Scope:** `crates/microwave-api`, `crates/microwave-config`, `cookbooks/microwave`, `docs/`
- **Approach chosen:** A — cookbook-installed client event/log handler that batch-POSTs
  with the node's Chef signature; server fans out over an org-scoped SSE endpoint

## Intent

Operators want to watch an organization's nodes converge while it happens: the
log lines and resource events a `cinc-client` run produces, mixed together across
hosts but unambiguous about which host each line belongs to.

The data collector route is not enough for this. A stock `cinc-client` sends only
`run_start` at the beginning and `run_converge` at the end of a run; Microwave
stores only `run_converge` locally (`node_runs`). Nothing arrives mid-run, so live
output needs an opt-in node-side emitter and a streaming surface on the server.

## What exists today

- `POST /organizations/:org/data-collector` accepts `run_converge` payloads
  (or forwards them verbatim), authenticated by signature or a shared collector
  token. `report_ingest.rs` ignores every other `message_type`.
- Signed requests are authenticated by `middleware::authenticate`; a valid
  signature yields `AuthContext { principal, org, ... }` and checks org
  membership for users. Query strings are not part of the signed canonical
  request (signature covers method, path, headers, body hash).
- The request-limiter admission layer holds global/source permits until the
  response body ends (`hold_until_body_ends`); compression skips streaming
  bodies without an exact size hint; plain HTTP graceful shutdown waits for
  active requests without a timer while TLS uses a 5 s grace
  (`SHUTDOWN_GRACE`).
- Axum 0.8 is used without the `sse` feature; `futures-util` is already a
  workspace dependency. No SSE routes exist.
- The `microwave` cookbook manages Microwave server installs with opt-in
  recipes. In `cinc-client`/`chef-client`, `client.d` files are loaded while
  parsing config, before `configure_logging` runs. An extra log destination
  appended to `Chef::Config[:log_location]` becomes an additional
  `Mixlib::Log` logger, and its device receives each formatted log line via
  `write`/`close`/`sync=`. `Chef::Config[:event_handlers]` accepts subscriber
  objects before the client builds its dispatcher.

## Goals

- An opt-in cookbook recipe installs a node-side streamer that, during every
  converge, ships the run's log lines and structured resource/run events in
  batches to Microwave using the node's existing Chef-signed identity.
- Streaming failures never fail, slow down, or alter a converge.
- Server offers one org-scoped resource:
  - `POST /organizations/:org/converge-stream` — batch ingest (signed client).
  - `GET /organizations/:org/converge-stream` — SSE subscription (signed user
    or client), with optional `?node=<name>` filter.
- Every SSE event carries the host (`node_name`), `run_id`, organization and
  timestamp, and names its kind (`log`, `resource`, `run`), so one stream can
  mix hosts without ambiguity.
- Events have stable ids; a bounded per-org ring allows `Last-Event-ID` resume
  across short reconnects.
- Subscription is ACL-filtered to nodes the principal may read, matching node
  read permissions (superuser bypass).
- New surface is off by default via `[converge_stream]` config; docs cover the
  recipe, config, wire/SSE format and limitations.

## Non-goals

- Persisting stream records or listing them after the fact. Completed runs
  remain in `node_runs` and the MCP run tools.
- Cross-replica fan-out: the hub is in-process like the request limiter. On a
  multi-replica deployment a subscriber sees only events ingested by its own
  replica; the docs say so explicitly.
- Changing stock `cinc-client`/`chef-client` or the data collector protocol.
- A new auth scheme (no token-in-query, no WebSocket auth). Normal Chef-signed
  requests only.
- Capturing arbitrary command stdout/stderr; only the client's own log lines
  and event dispatch are streamed.
- Replaying history before a subscriber connected (except the Last-Event-ID
  ring described below).

## Anti-goals

- Streamer errors or slow HTTP on the node never propagate into the run.
- Unbounded memory or blocking: bounded queue on the node, bounded broadcast
  ring on the server, explicit `dropped` event for lagging subscribers,
  bounded subscriber count per org, body/line caps.
- A long-lived SSE connection must not pin the generic in-flight admission
  permits (a handful of subscribers would exhaust the global limit) and must
  not delay server shutdown.
- No leakage of logs for nodes the subscribing principal cannot read.

## Constraints

- Workspace Rust edition/lints; `cargo fmt --all`, strict clippy, workspace
  tests; SQLite and PostgreSQL both supported (no schema change is needed).
- Config follows the existing TOML + `MW_CONVERGE_STREAM__*` override pattern
  and validation.
- Cookbook changes follow the existing rspec/kitchen setup and opt-in recipe
  style; no changes to existing recipes' behavior.
- `docs/superpowers` specs live beside the code; docs claims linting may apply
  to README/cookbook docs edits.

## Approaches

### Node side

**A — Cookbook-installed handler + batch POST (chosen).** `client.d` registers a
structured event handler and appends a tee log destination; a background thread
batches records and POSTs them with `Chef::ServerAPI` (the node's own signed
credentials). Captures both rendered chef-client log lines and structured
resource/run events; no second agent; uses existing node auth. Requires rolling
the recipe out to nodes.

**B — Local log shipper.** Leave the client untouched, ship stdout/journald
with a wrapper or vector/fluent-bit. Captures everything, including output
outside Chef's logger, but adds a second moving part on every node, needs its
own credentials, and knows nothing about run boundaries or resource events.

**C — Upstream client protocol change.** Add mid-run data-collector messages to
cinc-client itself. Cleanest long-term, but a client fork/PR and not required
to ship this on the server.

### Read side

**SSE (chosen).** `text/event-stream` is line-framed, works with `curl -N`,
browsers (`EventSource`) and simple scripts, gives event names and ids for
resume, and is a plain signed GET request. NDJSON chunking would lose event
names/reconnect semantics; WebSocket adds upgrade/auth complexity. SSE
responses pass through the existing compression layer untouched because their
body has no exact size hint.

## Design

### Configuration

New `[converge_stream]` section, default disabled; the routes are only mounted
when enabled (like MCP/data collector). Env overrides follow the existing
`MW_CONVERGE_STREAM__*` convention.

| Key | Default | Meaning |
|---|---|---|
| `enabled` | `false` | Mount ingest and SSE routes |
| `max_subscribers_per_org` | `32` | Concurrent SSE subscribers per org; excess gets `503` + `Retry-After` |
| `buffered_events_per_org` | `1024` | Per-org broadcast capacity / Last-Event-ID ring size |
| `heartbeat_seconds` | `15` | SSE keepalive comment interval |

Constants (not config): ingest body limit 1 MiB, max events per batch 500,
max line/field size 8 KiB (server truncates overlong `line` with a trailing
marker rather than rejecting the batch).

### Ingest: `POST /organizations/:org/converge-stream`

Normal signed-auth route. `AuthContext` must have an organization. Only
`ActorType::Client` principals may ingest and the batch's `node_name` must equal
`principal.name`; a mismatch or user principal gets `403`. This prevents one
machine from injecting log lines under another host's name.

Body is one JSON batch:

```json
{
  "node_name": "web-01",
  "run_id": "3d1f...",
  "events": [
    {"ts":"2026-12-16T10:00:01.120Z","kind":"log","level":"info","line":"* service[nginx] action restart"},
    {"ts":"2026-12-16T10:00:01.140Z","kind":"resource","resource_type":"service","resource_name":"nginx","action":"restart","status":"updated","duration_ms":18},
    {"ts":"2026-12-16T10:00:05.000Z","kind":"run","status":"failure","error":{"class":"RuntimeError","message":"boom"}}
  ]
}
```

- `events` non-empty; `kind` is `log`, `resource`, or `run`; unknown fields are
  ignored (forward compatibility); malformed JSON/shape → `400`.
- `ts` is RFC 3339; when missing/invalid the server uses receive time.
- On accept the server stamps every record with `org`, `node_name`, `run_id`,
  assigns the next org sequence id and broadcasts. An empty event list is
  accepted as a no-op (`200`).
- Ingest stays under the normal request limits and is not stored in `node_runs`.
  It does not touch the data-collector forwarding path.

### Subscribe: `GET /organizations/:org/converge-stream`

Normal signed-auth route; signature is verified at connect time only (a
long-lived stream may outlive the signature timestamp skew; reconnects must be
freshly signed). Response headers: `Content-Type: text/event-stream`,
`Cache-Control: no-cache`, `X-Accel-Buffering: no` (nginx must not buffer).

Query: optional `node=<name>` exact match. With a filter, the named node must
exist (`404` if not) and the principal must have Read on that node (`403`).
Without a filter the stream is org-wide, filtered per node against the
principal's Read permission: superuser sees all; otherwise distinct node names
are checked with the existing batched permission check and cached per
subscriber for a few seconds (expired/recheck on next event after TTL).
Principals without any readable nodes simply receive no data events. Org
membership is already enforced by the auth middleware for user principals.

SSE event envelope (every data event contains all identity fields):

```
id: 2f6c9a1e-7-42
event: log
data: {"org":"acme","node_name":"web-01","run_id":"3d1f...","ts":"2026-12-16T10:00:01.120Z","kind":"log","level":"info","line":"* service[nginx] action restart"}

id: 2f6c9a1e-7-43
event: resource
data: {"org":"acme","node_name":"web-01","run_id":"3d1f...","ts":"2026-12-16T10:00:01.140Z","kind":"resource","resource_type":"service","resource_name":"nginx","action":"restart","status":"updated","duration_ms":18}

id: 2f6c9a1e-7-44
event: run
data: {"org":"acme","node_name":"web-01","run_id":"3d1f...","ts":"2026-12-16T10:00:05.000Z","kind":"run","status":"failure","error":{"class":"RuntimeError","message":"boom"}}
```

- `id` is `<boot_id>-<seq>`: `boot_id` is a random per-process value, `seq` a
  monotonically increasing counter per org. `event` is the record kind
  (`log`, `resource`, `run`). `data` is the record as one JSON object.
- Control events use their own names and never include a `node_name`:
  `event: dropped` with `data: {"dropped":N}` when a slow subscriber lagged
  behind the broadcast ring; `event: resync` when `Last-Event-ID` cannot be
  satisfied; heartbeat comments (`: keepalive\n\n`) every `heartbeat_seconds`.
- Reconnect with `Last-Event-ID: <boot_id>-<seq>`: if `boot_id` matches the
  current process and `seq` is still in the org ring, replay the following
  buffered records and continue live; otherwise emit `resync` and continue
  live. A fresh connection without `Last-Event-ID` starts live only.
- When `max_subscribers_per_org` is reached the handler answers `503` with
  `Retry-After` before opening the stream (no stream slot consumed).

### Hub, ordering and backpressure

`AppState` gains an `Arc<ConvergeStreamHub>` (built in `AppState::new` /
`with_metrics`). Per org it holds a `tokio::sync::broadcast::Sender` with
`buffered_events_per_org` capacity, the bounded replay ring, the next `seq`,
the boot id, and a subscriber count. Records in the ring and on the channel are
`Arc`-shared; the sequence is assigned once at ingest so broadcast, replay and
subscribers see the same ids. Fees: no DB access on the broadcast path, no
per-org channel until the org first ingests.

Broadcast `Lagged(n)` maps to a `dropped` control event (with the current
sequence as id) and the subscriber continues from the newest record; a
subscriber whose client disconnects simply drops its receiver and decrements
the org counter (RAII guard). The hub exposes a shutdown signal watched by every
stream so the server's shutdown path closes open SSE responses promptly instead
of waiting for `SHUTDOWN_GRACE` or hanging plain-HTTP graceful shutdown.
Shutdown is triggered from `bin/microwave-server` together with the existing
shutdown notification.

In-process only: the hub never reads another replica's state. Docs state the
limitation; a shared bus/persistence is a follow-up if HA streaming is needed.

### Middleware interactions

- **Admission permits:** the SSR subscribe request is identified by method
  `GET` + exact path shape `/organizations/:org/converge-stream`. The admission
  layer still admits/rate-limits the connect normally, but does not call
  `hold_until_body_ends` for that request, so permits are released when the
  response head is produced. Ingest `POST` keeps normal body-lifetime holding.
  The dedicated per-org subscriber cap bounds concurrent streams.
- **Compression:** streaming responses have no exact size hint and are left
  uncompressed; a test asserts no `Content-Encoding` on the SSE response.
- **Routing/middleware order:** route is merged into the inner router next to
  data collector/compliance/MCP, only when enabled; trailing slash
  normalization already strips a trailing slash.
- **Auth body limit:** ingest sets `DefaultBodyLimit::max(1 MiB)` locally (same
  pattern as data collector's raised limit) so large batches do not hit the
  2 MiB default or any lower route default.
- **Access log/metrics:** existing request observation runs on connect; the
  stream body is not buffered or logged. No new Prometheus metrics in v1.

### Node-side streamer (cookbook)

- New opt-in recipe `microwave::converge_logs` (not included by `default`,
  `enable`, `server`, `embedded` or other recipes; a node adds it to its run
  list). Attributes live under `node['microwave']['converge_logs']`:

```ruby
default['microwave']['converge_logs']['server_url'] = nil # nil => Chef::Config[:chef_server_url]
default['microwave']['converge_logs']['batch_interval_ms'] = 1000
default['microwave']['converge_logs']['max_batch_events'] = 200
default['microwave']['converge_logs']['max_batch_bytes'] = 65_536
default['microwave']['converge_logs']['max_queue_events'] = 5000
default['microwave']['converge_logs']['max_line_bytes'] = 8192
default['microwave']['converge_logs']['http_timeout_ms'] = 2000
```

- Recipe installs one Ruby library file (streamer implementation) and a
  `client.d` drop-in (e.g. `90-microwave-converge-logs.rb`) under
  `Chef::Config[:client_d_dir]`, owned root and not world-writable. The drop-in
  requires the library, builds the handler with the rendered attributes, adds
  it to `Chef::Config[:event_handlers]`, and appends the tee log device to
  `Chef::Config[:log_location]`.
- **Run lifecycle and run id:** the handler starts a run in the
  `run_start(version, run_status)` callback and ends it after
  `run_completed`/`run_failed`. At `run_start` the client has already assigned
  `run_status.run_id`; the handler uses that value for every record, so it is
  the same `run_id` the stock data collector puts in `run_start` and
  `run_converge` and the same key stored in `node_runs` (independent of whether
  the data collector is enabled). Capture is active from `run_start` until the
  final flush: early startup lines, cookbook sync/compile and the converge are
  included; log lines emitted before the client run starts (config/plugin
  loading) are not.
- **Log capture:** the tee device implements `write`, `close`, `sync=` (the
  client's `LocklessLogDevice` calls `sync=`) and only records while a run is
  active (between `run_start` and the end of the final flush). It must never
  block or raise: each write splits into lines, enqueues to a bounded queue
  and returns; drops when full. Lines written from the shipper's own thread
  are ignored to avoid a feedback loop (posting with `Chef::ServerAPI` itself
  logs). Level is parsed from the formatted line's `LEVEL:` prefix when
  present.
- **Structured events:** handler implements event dispatch callbacks:
  `run_start` (starts the run, captures `run_status.run_id`),
  `resource_action_start`, `resource_updated`, `resource_skipped`,
  `resource_failed`, `run_completed`, `run_failed` (and `converge_complete` if
  useful). `resource` records include resource type/name, action, status
  (`started`/`updated`/`skipped`/`failed`) and duration when available; `run`
  records carry `started`/`success`/`failure` and the error class/message on
  failure.
- **Batching/transport:** a background thread started at `run_start` (the
  handler object is created in `client.d` before any fork; no thread runs
  before the run) drains the queue and flushes when `max_batch_events`,
  `max_batch_bytes`, or `batch_interval_ms` is reached. Each POST goes to
  `<server_url>/converge-stream` via `Chef::ServerAPI.new(server_url)` so the
  node's existing key, API version headers and SSL settings apply. All errors
  are swallowed; after a small number of consecutive failures (e.g. 3) the
  streamer stops posting for the rest of the run rather than slowing the
  converge.
- **Run-end flush budget:** the `run` end event is enqueued before the flush
  is signalled. The event callbacks wait for the final flush at most a hard
  wall-clock cap of 1 second (lower when `http_timeout_ms`/remaining request
  time is smaller); when the cap expires the remaining queue is discarded and
  the thread is abandoned. No retry is attempted specifically for the final
  flush. The docs promise best-effort delivery of the `run` end record within
  that one-second cap, not guaranteed delivery.
- **Platform scope:** the recipe uses only platform-neutral `directory`,
  `file`/`template` resources and plain Ruby inside `cinc-client` (>= 19.4.46).
  The cookbook's `supports` list stays as is for the server-install recipes;
  `converge_logs` is documented as usable on any node with a supported
  `cinc-client`, independent of distro, and adds no kitchen platform. Add the
  recipe entry to `metadata.rb`, the cookbook README and the metadata spec so
  the recipe list stays consistent.
- The recipe's spec tests cover record shape, batching thresholds, bounded
  queue/drop behavior, failure swallowing, loop suppression, `run_id` taken
  from `run_status.run_id`, capture from `run_start`, the bounded end-of-run
  flush, and that no thread starts before `run_start`. The cookbook README
  documents usage.

### Docs

- New operator/consumer doc (e.g. `docs/converge-streaming.md`): recipe usage,
  config keys and env overrides, ingest/SSE wire format with a `curl -N` signed
  example, `Last-Event-ID` semantics, ACL behavior, limits and the
  single-process/multi-replica limitation.
- README feature table, docs index/deployment config reference, and cookbook
  README updated with links. Config docs list the new env vars.

## Verification

- `crates/microwave-api` integration tests: disabled route returns 404;
  unsigned/invalid signature rejected; non-member user forbidden; client
  ingest accepted and node-name mismatch/user ingest forbidden; malformed batch
  rejected; two nodes' records arrive on one stream with correct `node_name`,
  `kind`, ids and ordering; `?node=` filter and `404`/ACL behavior; per-node
  read ACL filtering; subscriber cap `503`; SSE headers and no content
  encoding; admission permit not held for stream lifetime (a held stream does
  not consume the global in-flight budget); `Last-Event-ID` replay, `resync`
  and `dropped`; shutdown closes the stream; ingest still counts under normal
  limits.
- Config unit tests for defaults, TOML parsing and env overrides.
- Cookbook rspec tests, including `run_id` = `run_status.run_id`, capture from
  `run_start`, the 1 s end-of-run flush cap, and no thread before `run_start`,
  plus the existing cookbook suite; docs build/lint as required by the touched
  docs.
- `cargo fmt --all`, `cargo clippy --workspace --all-targets`,
  `cargo test --workspace` before committing.

## What's left to the builder

- Exact installed file paths/names of the Ruby library and drop-in, and whether
  the drop-in template embeds attributes directly or reads a JSON config;
  prefer the simplest fit with the cookbook's existing template style.
- Whether to enable axum's `sse` feature or build the event stream over
  `Body::from_stream` with `futures-util`; either is fine as long as headers,
  heartbeat, ids and shutdown behave as specified.
- Exact ACL cache TTL and helper placement; exact naming of internal Rust
  types/modules (new `converge_stream` module in `microwave-api`).
- Exact JSON field names inside `resource`/`error` records where the examples
  above are illustrative; keep `node_name`, `run_id`, `org`, `ts`, `kind` and
  `line`/`status` stable.
- Test helper placement and whether SSE integration tests use a spawned server
  or `tower::ServiceExt` with a streaming body reader.
