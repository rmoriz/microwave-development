# Live converge log streaming

Live converge log streaming lets operators watch an organization's nodes
converge while it happens: the log lines and structured resource/run events a
`cinc-client`[^cinc] run produces, mixed across hosts in one stream and always
tagged with the `node_name` that produced them.

It has two halves, both opt-in:

- **Node side:** the `microwave::converge_logs` cookbook recipe installs a
  `client.d` drop-in that tees the client's log output and registers an event
  handler. A background thread batches records and POSTs them with the node's
  existing Chef signature.
- **Server side:** `[converge_stream]` enables a signed ingest endpoint and an
  org-scoped Server-Sent Events (SSE) endpoint. The server validates each batch,
  stamps identity and timestamps, and fans records out to subscribers through
  an in-process per-organization hub.

The server routes are off by default (`enabled = false`); when disabled both
paths answer `404`. Stream records are not persisted — see
[Limitations and finished runs](#limitations-and-finished-runs) for the
single-replica boundary and for reading completed runs after the fact.

## Server configuration

Enable the routes in `microwave.toml`:

```toml
[converge_stream]
enabled = true
max_subscribers_per_org = 32
buffered_events_per_org = 1024
heartbeat_seconds = 15
```

| Key | Default | Environment variable | Meaning |
|---|---|---|---|
| `converge_stream.enabled` | `false` | `MW_CONVERGE_STREAM__ENABLED` | Mount `POST` and `GET /organizations/:org/converge-stream`. Disabled returns `404`. |
| `converge_stream.max_subscribers_per_org` | `32` | `MW_CONVERGE_STREAM__MAX_SUBSCRIBERS_PER_ORG` | Concurrent SSE subscribers per organization per process; excess connections get `503` with `Retry-After`. |
| `converge_stream.buffered_events_per_org` | `1024` | `MW_CONVERGE_STREAM__BUFFERED_EVENTS_PER_ORG` | Per-organization broadcast capacity and `Last-Event-ID` replay ring size. |
| `converge_stream.heartbeat_seconds` | `15` | `MW_CONVERGE_STREAM__HEARTBEAT_SECONDS` | SSE keepalive comment interval in seconds. |

The three numeric keys must be greater than zero; validation rejects `0` and
names the key (`converge_stream.<field>`). `microwave-ctl check-config` and
`microwave-server serve --check` validate the block.

The ingest limits are constants rather than settings:

- Request body at most **1 MiB** (`1,048,576` bytes); a larger body returns
  `413 Payload Too Large`.
- At most **500 events** per batch; more returns `400 Bad Request`.
- Any event string field (`level`, `line`, `resource_type`, `resource_name`,
  `action`, `status`, `error.class`, `error.message`) over **8192 bytes** is
  truncated on a UTF-8 character boundary and given the suffix `[truncated]`
  (the suffix counts within the 8192 bytes). Overlong fields are not a batch
  error.
- A top-level `run_id` over **8192 bytes** returns `400 Bad Request`; it is
  never truncated so the join key to `node_runs` stays intact.

## Node-side cookbook recipe

`microwave::converge_logs` is opt-in and is not included by `default`,
`embedded`, `server`, or any other recipe. Add it to the run list of any node
whose client should stream its converge logs. The recipe uses only
platform-neutral `directory`, `cookbook_file`, and `template` resources and
plain Ruby, so it works on any node with a supported `cinc-client` (the
cookbook's client range is `>= 19.4.46`, `< 20`), not only Debian 13.

```ruby
# Optional override; see the attribute table for the default.
# The URL passed to Chef::ServerAPI must include the organization path.
node.default['microwave']['converge_logs']['server_url'] =
  'https://chef.example.com/organizations/acme'

include_recipe 'microwave::converge_logs'
```

The recipe installs the library at
`/usr/local/lib/microwave/converge_logs.rb` and renders the `client.d` drop-in
`<client_d_dir>/90-microwave-converge-logs.rb` (`root:root`, mode `0644`). The
drop-in requires the library, appends the streamer's log device to
`Chef::Config[:log_location]`, and appends its event handler to
`Chef::Config[:event_handlers]`. No shipping thread starts until the client
fires `run_start`.

| Attribute | Default | Purpose |
|---|---|---|
| `node['microwave']['converge_logs']['server_url']` | `nil` | Base URL for `Chef::ServerAPI.new(server_url).post('converge-stream', payload)`, so it must include the organization path (`https://host/organizations/<org>`). `nil` uses `Chef::Config[:chef_server_url]`. |
| `node['microwave']['converge_logs']['node_name']` | `nil` | Node name sent in each batch; `nil` uses `Chef::Config[:node_name]`. It must equal the authenticated client name. |
| `node['microwave']['converge_logs']['client_d_dir']` | `nil` | Directory for `90-microwave-converge-logs.rb`; `nil` uses `Chef::Config[:client_d_dir]`. The recipe raises when both are empty. |
| `node['microwave']['converge_logs']['batch_interval_ms']` | `1000` | Flush an incomplete batch after this many milliseconds. |
| `node['microwave']['converge_logs']['max_batch_events']` | `200` | Flush a batch once it holds this many events. |
| `node['microwave']['converge_logs']['max_batch_bytes']` | `65_536` | Flush a batch once it reaches this many JSON bytes. |
| `node['microwave']['converge_logs']['max_queue_events']` | `5000` | Bounded queue size for regular events; events arriving while it is full are dropped. |
| `node['microwave']['converge_logs']['max_line_bytes']` | `8192` | Longest log line captured, in bytes; longer lines are truncated locally before posting. |
| `node['microwave']['converge_logs']['http_timeout_ms']` | `2000` | Timeout for one batch POST. |

### Capture window and run identity

The handler's `run_start(version, run_status)` callback starts the run and
records `run_status.run_id`; every record in that run carries that same
`run_id`. Consequently it is the same identifier the stock data collector puts
in its run payload and the key stored in `node_runs`, independent of whether
the data collector is enabled on the node. See
[Limitations and finished runs](#limitations-and-finished-runs) for joining it
to the MCP run tools.

Capture is active from `run_start` until the final flush after
`run_completed`/`run_failed`. That includes the start of the run, cookbook sync
and compile, and the converge. Log lines emitted before the client run starts
(configuration and plugin loading) are not captured. Only the client's own
formatted log output and its event dispatch are streamed — not arbitrary
subprocess stdout/stderr.

The recipe emits:

- `run` records with status `started` at `run_start`, `success` on
  `run_completed`, and `failure` on `run_failed` (with `error.class` and
  `error.message`).
- `resource` records from `resource_action_start` (`started`),
  `resource_updated` (`updated`), `resource_skipped` (`skipped`), and
  `resource_failed` (`failed`, with error class and message).
- `log` records for each complete line written through the log tee. A `level`
  is taken from the formatted `[timestamp] LEVEL: message` prefix when present.

Every write, callback, and HTTP POST is wrapped so a streaming error never
raises into or fails the converge.

### Batching, failures, and the end-of-run flush

A background thread started at `run_start` drains the bounded queue and flushes
a batch when it reaches `max_batch_events`, reaches `max_batch_bytes`, or has
waited `batch_interval_ms` since the first pending event. Each POST goes through
`Chef::ServerAPI`, so the node's existing client key, API version headers, and
TLS settings reach Microwave.

Delivery is best-effort:

- A batch has at most `http_timeout_ms`; every transport error is swallowed.
- After **3 consecutive failed batches**, posting stops for the rest of the run
  and the queue is cleared. A successful batch resets the failure streak.
- The run-end `run` event is enqueued before the final flush is signalled. The
  callbacks wait at most **1 second** (`MAX_FLUSH_WAIT_SECONDS`) for the final
  flush; when the cap expires the remaining queue is discarded and the shipper
  thread is stopped. There is no separate retry for the final flush. The end
  record is therefore best-effort within that one-second cap, not guaranteed.

## Ingest: `POST /organizations/:org/converge-stream`

The ingest endpoint accepts one JSON batch. It uses the normal signed Chef
authentication path; the caller must be a **client** principal in the
organization, and the batch's `node_name` must equal the authenticated client's
name. A user principal or a mismatched `node_name` returns `403`. This stops one
machine from injecting records under another host's name.

```json
{
  "node_name": "web-01",
  "run_id": "3d1f...",
  "events": [
    {
      "ts": "2026-12-16T10:00:01.120Z",
      "kind": "log",
      "level": "info",
      "line": "* service[nginx] action restart"
    },
    {
      "ts": "2026-12-16T10:00:01.140Z",
      "kind": "resource",
      "resource_type": "service",
      "resource_name": "nginx",
      "action": "restart",
      "status": "updated",
      "duration_ms": 18
    },
    {
      "ts": "2026-12-16T10:00:05.000Z",
      "kind": "run",
      "status": "failure",
      "error": {"class": "RuntimeError", "message": "boom"}
    }
  ]
}
```

Semantics:

- `node_name` and `run_id` are required strings; a missing or whitespace-only
  `run_id` is a `400`. `node_name` must match the signed client.
- `events` is required and may contain at most 500 events. An empty list is
  accepted as a no-op returning `200` with `{}` and publishes nothing.
- `kind` is `log`, `resource`, or `run`. Unknown or missing `kind` is a `400`.
  `log` requires a `line` string; `resource` requires non-empty
  `resource_type`, `resource_name`, `action`, and `status`; `run` requires a
  non-empty `status`. Optional `level`, `duration_ms` (non-negative integer),
  and `error` (`class`, `message`) are carried when present. The shipped node
  streamer does not measure `duration_ms`; it is part of the accepted wire shape
  for other emitters.
- Unknown JSON fields are ignored for forward compatibility. A malformed body,
  invalid shape, or batch with more than 500 events rejects the whole request
  (`400`); a body over 1 MiB is `413`. Nothing from a rejected request is
  published.
- `ts` is optional per event. A valid RFC 3339 timestamp is normalized to UTC
  with millisecond precision and a `Z` suffix; a missing or invalid `ts` is
  replaced with the server's current UTC time in the same format.
- On accept the server stamps every record with the organization name,
  `node_name`, `run_id`, and normalized `ts`, assigns the next monotonic
  per-organization sequence number in array order, and broadcasts. Ingest
  returns `200` with `{}`.
- Every event string field over 8192 bytes (`level`, `line`, `resource_type`,
  `resource_name`, `action`, `status`, `error.class`, `error.message`) is
  truncated on a character boundary and gets the suffix `[truncated]`; the
  event is still accepted.
- A top-level `run_id` over 8192 bytes is rejected with `400 Bad Request` and
  nothing in the batch is published; `run_id` is not truncated.
- Ingest stays under the normal request rate and in-flight limits. It is not
  stored in `node_runs` and does not touch the data-collector forwarding path.

When `converge_stream.enabled` is false, the path is not mounted and returns
`404` for every method.

## Subscribe: `GET /organizations/:org/converge-stream`

The subscribe endpoint is a normal signed route for a **user or client**
principal in the organization. The signature is verified at connect time only;
a long-lived stream can outlive the timestamp-skew window, so each reconnect
must be freshly signed.

Response headers are:

- `Content-Type: text/event-stream`
- `Cache-Control: no-cache`
- `X-Accel-Buffering: no` (keeps nginx from buffering the stream)

The SSE body is left uncompressed (no `Content-Encoding`).

### Stream format

Each data event has an `id`, an `event` name equal to its `kind`, and one JSON
`data` object:

```text
id: 0b6f4a7e-2c1d-4d8b-9c0a-2f6c9a1e7f42-42
event: log
data: {"org":"acme","node_name":"web-01","run_id":"3d1f...","ts":"2026-12-16T10:00:01.120Z","kind":"log","level":"info","line":"* service[nginx] action restart"}

id: 0b6f4a7e-2c1d-4d8b-9c0a-2f6c9a1e7f42-43
event: resource
data: {"org":"acme","node_name":"web-01","run_id":"3d1f...","ts":"2026-12-16T10:00:01.140Z","kind":"resource","resource_type":"service","resource_name":"nginx","action":"restart","status":"updated","duration_ms":18}

id: 0b6f4a7e-2c1d-4d8b-9c0a-2f6c9a1e7f42-44
event: run
data: {"org":"acme","node_name":"web-01","run_id":"3d1f...","ts":"2026-12-16T10:00:05.000Z","kind":"run","status":"failure","error":{"class":"RuntimeError","message":"boom"}}
```

- `id` is `<boot_id>-<seq>`. `boot_id` is a random UUID for the current server
  process; `seq` is a monotonically increasing per-organization counter
  assigned at ingest. Broadcast, replay, and subscribers all see the same id.
- The JSON object always carries `org`, `node_name`, `run_id`, `ts`, and
  `kind`; absent optional fields are omitted. `ts` is RFC 3339 UTC with
  millisecond precision. The SSE `id` is not repeated inside the JSON.
- Kind-specific fields:
  - `log`: `line`, optional `level`.
  - `resource`: `resource_type`, `resource_name`, `action`, `status`, optional
    `duration_ms` and `error`.
  - `run`: `status`, optional `error` (`class`, `message`).

The shipped node streamer sends resource statuses `started`, `updated`,
`skipped`, and `failed`, and run statuses `started`, `success`, and `failure`.

### Control events and heartbeat

Control events have their own `event` names, never contain a `node_name`, and
carry the organization's latest record id when one exists:

```text
event: dropped
data: {"dropped":3}

event: resync
data: {}
```

- `dropped` reports how many records a slow subscriber fell behind
  (`{"dropped":N}`) because the broadcast buffer filled; the stream then
  resumes with the records still buffered.
- `resync` (`{}`) is emitted when a `Last-Event-ID` cannot be satisfied. No
  buffered records are replayed in that case and the stream continues live.
- While idle, the server sends an SSE comment heartbeat such as
  `: keepalive` every `heartbeat_seconds`.

### `?node=` and `Last-Event-ID`

The optional query parameter `node=<name>` restricts the stream to one node,
exact match. Without it the stream is organization-wide and each event is
filtered against the principal's node Read permission (see
[Permissions and limits](#permissions-and-limits)).

- If the named node does not exist in the organization, connect returns `404`.
  If the principal cannot Read that node, connect returns `403`.
- `Last-Event-ID: <boot_id>-<seq>` asks the server to resume after `<seq>`. If
  the boot id matches the current process and `<seq>` is still in the
  organization's replay ring (or is the latest assigned id), the server replays
  the records after it in order and then continues live. Otherwise — malformed
  id, other boot id, evicted seq, or future seq — the server emits `resync` and
  continues live. A fresh connection with no `Last-Event-ID` starts live only;
  history before connect is not replayed.
- The replay ring holds `buffered_events_per_org` records per organization.
  Since it lives in process memory, a server restart changes the boot id and
  loses the ring; a reconnect then gets `resync`.

### Signed `curl -N` example

The request must be signed with the caller's Chef private key (version 1.3 is
shown). `X-Ops-Authorization-1` (and `-2`, … when longer) carries the base64
RSA signature of the canonical request in chunks of at most 60 characters; the
`X-Ops-Content-Hash` below is the base64 SHA-256 of the empty GET body. Use
your signing tooling or Chef SDK to fill in the authorization header — the
placeholders are not runnable as-is.

```sh
# Fill in X-Ops-Authorization-1 with the signature from the caller's key.
curl -N \
  -H 'X-Ops-Sign: algorithm=sha256;version=1.3;' \
  -H 'X-Ops-Userid: pivotal' \
  -H "X-Ops-Timestamp: $(date -u +%Y-%m-%dT%H:%M:%SZ)" \
  -H 'X-Ops-Content-Hash: 47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=' \
  -H 'X-Ops-Authorization-1: <base64 signature of the canonical request>' \
  -H 'X-Ops-Server-API-Version: 2' \
  'https://chef.example.com/organizations/acme/converge-stream'
```

Filter to one node and resume after a previous event id (re-sign the GET with
a fresh `X-Ops-Timestamp` on every reconnect). The query string and extra
headers do not change the signed method and path:

```sh
curl -N \
  -H 'X-Ops-Sign: algorithm=sha256;version=1.3;' \
  -H 'X-Ops-Userid: pivotal' \
  -H "X-Ops-Timestamp: $(date -u +%Y-%m-%dT%H:%M:%SZ)" \
  -H 'X-Ops-Content-Hash: 47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=' \
  -H 'X-Ops-Authorization-1: <base64 signature of the canonical request>' \
  -H 'X-Ops-Server-API-Version: 2' \
  -H 'Last-Event-ID: 0b6f4a7e-2c1d-4d8b-9c0a-2f6c9a1e7f42-42' \
  'https://chef.example.com/organizations/acme/converge-stream?node=web-01'
```

## Permissions and limits

- **Ingest permissions:** only a client principal may POST, and `node_name`
  must equal that client's name; otherwise `403`. Normal signature
  verification and organization membership apply first.
- **Subscribe permissions:** a signed user or client in the organization.
  Without `?node=`, every data event's `node_name` is checked for Read
  permission on that node. The superuser sees every node. For other principals
  each node's decision is cached per subscriber for 5 seconds and rechecked on
  the next event after the TTL expires; a principal with no readable nodes
  simply receives no data events. With `?node=`, existence and Read are checked
  at connect time (`404` missing node, `403` unreadable).
- **Subscriber cap:** at most `max_subscribers_per_org` concurrent SSE streams
  per organization per process. Connecting when the cap is reached returns
  `503` with `Retry-After: 1` and
  `{"error":["Server is overloaded. Retry later."]}` before a stream slot is
  consumed. Closing a stream frees its slot.
- **Request limits:** the SSE GET is admitted and rate-limited like any other
  signed request, but its admission permits are released as soon as the
  response head is sent rather than being held for the stream's lifetime; the
  dedicated subscriber cap bounds open streams. Ingest keeps the normal
  request-limit behavior. The stream begins after the connect handshake and is
  not compressed.
- **Shutdown:** the server signals the hub during graceful shutdown, which
  closes open SSE streams promptly rather than waiting for the grace timer.

## Limitations and finished runs

- **Process-local hub (single replica).** The hub, replay ring, sequence
  counter, and boot id live in one server process. On a multi-replica
  deployment a subscriber sees only records ingested by its own replica; there
  is no cross-replica fan-out. A node whose POST lands on replica A is not
  visible to a subscriber connected to replica B.
- **Stream records are not persisted.** They are never written to
  `node_runs`, the metadata database, or the data collector. The ring exists
  only for short `Last-Event-ID` reconnects on the same process and boot id.
  There is no history listing after the fact and no replay across a process
  restart or another replica.
- **Finished runs stay in the data collector.** To keep completed run reports,
  run the stock data collector and set `data_collector.store = "local"` or
  `"both"` (the default `forward` mode stores nothing locally). Stored
  `run_converge` reports land in `node_runs`; the MCP `list_runs`,
  `latest_run`, `get_run`, and `list_converge_errors` tools read them when the
  MCP endpoint is enabled. Because the node streamer uses
  `run_status.run_id`, the `run_id` on live stream records is the same key
  `get_run(node_name, run_id)` expects.
- **Best-effort delivery.** The node bounds its queue and stops after three
  consecutive failures; the final flush gets at most one second and no extra
  retry. The server truncates overlong event fields (and rejects an overlong
  `run_id`), and a lagging subscriber gets `dropped` (or `resync` on reconnect)
  rather than unbounded buffering.

## See also

- [Deployment](deployment.md#live-converge-log-streaming) — configuration
  reference rows and endpoint table.
- [`cookbooks/microwave/README.md`](../cookbooks/microwave/README.md#converge-log-streaming)
  — the full recipe, resource, and attribute reference.
- [MCP endpoint](mcp.md) — `list_runs`, `latest_run`, `get_run`, and
  `list_converge_errors`.
- [Data Collector forwarding and local run storage](deployment.md#data-collector-required-recipe-and-telemetry).

[^cinc]: [Cinc Client](https://cinc.sh/) — the open-source Chef client
  distribution.
