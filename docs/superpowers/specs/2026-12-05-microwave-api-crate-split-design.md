# Microwave API Crate Split — Design

- **Date:** 2026-12-05
- **Status:** Draft for approval
- **Scope:** `crates/microwave-api` and new workspace crates
- **Approach chosen:** A — phased extraction with a small shared types crate and an MCP operations trait

## Intent

`microwave-api` is one compilation unit holding the HTTP API, middleware, search,
rate limits, MCP, landing page and every domain handler. The audit that started
this work called it a 60k-line crate. It is actually ~25k source lines plus ~35k
integration-test lines across 69 files. Splitting the source does not shrink the
test crate, but it does two useful things:

1. **Reviewability:** the API/middleware core stops sharing a file tree with
   search internals, rate-limit internals and MCP tool schemas.
2. **Incremental builds:** edits to MCP, search or limits no longer recompile the
   API crate, and the heavy `rmcp`/`schemars` dependency stops sitting in the
   middle of every API change.

The goal is structural only. HTTP behavior, signatures, configuration and tests
must not change.

## What the code looks like today

| Area | Source lines | Current coupling |
|---|---:|---|
| `src/` total | 24,979 | one crate |
| `src/search/` | ~3,900 | engine plus HTTP handlers; engine touches `AppState` and `ApiError` |
| `src/mcp/` | 1,950 | `rmcp` tools, auth, route; calls node/environment/cookbook operations directly |
| `src/limits/` | 1,250 | limiter engine plus axum middleware; middleware uses bookshelf auth and landing helpers |
| `tests/` | 35,285 | integration tests; only `AppState`, `router`, search types and one bookshelf helper are used |

The dependency graph inside the crate is mostly acyclic already. The only real
blocker is that `mcp` reaches into handler modules and `AppState` directly.

## Goals

- Extract three engines (`search`, `limits`, `mcp`) and one shared type module
  into workspace crates.
- Keep every existing `microwave_api::…` path working through re-exports.
- Keep every route, header, status, config key and MCP tool identical.
- Keep the 69 integration tests unchanged in this work.
- Produce measured before/after build numbers, not assumed ones.
- Land in small phases, each green on its own.

## Non-goals

- No test-suite re-layout (splitting `tests/` is a possible follow-up).
- No behavior, config-schema, route or tool changes.
- No dependency upgrades and no feature flags.
- No extraction of `AppState`, `actions`, `health`, `landing`, `middleware` or
  the domain handlers.
- No crate-per-handler split.

## Anti-goals

- A crate that only exists to hold one file.
- Duplicating node/environment/cookbook logic inside MCP.
- Moving `AppState` out of the API crate just to make the graph look tidy.
- Claiming a build-time win that the measurements do not show.

## Constraints

- Workspace edition 2021, `rust-version` 1.94, shared `[workspace.dependencies]`.
- New crates inherit `[lints] workspace = true`.
- CI path filters already treat `crates/**` as Rust, so no workflow edits are
  expected. `scripts/tests/test_workflow_gates.py` must stay green.
- Pedant and the HTTP parity suites must see no behavioral difference.
- `cargo fmt --all`, strict clippy and `cargo test --workspace` are the gates.

## Approaches considered

### A. Phased extraction with a shared types crate and an MCP trait (chosen)

Create `microwave-api-types` for `ApiError`, `ApiVersion` and `AuthContext`.
Extract `microwave-search` and `microwave-limits` as engines. Extract
`microwave-mcp` behind a small `McpApi` trait that `AppState` implements. Keep
routers, middleware, `AppState` and the domain handlers in `microwave-api`.

Trade-off: one trait layer between MCP and the API, and some `pub(crate)` →
`pub` visibility changes. In exchange the graph stays acyclic without moving
`AppState`, and each phase is independently reversible.

### B. Engine-only extraction

Extract only search and limits. Less work, but `rmcp` and schemars stay in the
API crate and the MCP part of the audit remains unaddressed. Rejected because it
stops short of the requested scope.

### C. Full core layering

Move `AppState`, actions, health and the domain operations into a core/service
crate. Cleanest long-term boundary, but it touches nearly every file, doubles
the work, and risks the schedule. Rejected for this pass; A leaves the door open
to it later.

## Target crate graph

```
microwave-config  microwave-store  microwave-metrics  microwave-objectstore
        \               |                |                  /
         microwave-api-types   microwave-search   microwave-limits
                     \              |                /
                      \        microwave-mcp       /
                       \           |              /
                        \     microwave-api    /
                         \        |          /
                          microwave-server
```

- `microwave-api-types` has no dependency on search, limits or MCP.
- `microwave-search` and `microwave-limits` depend on types only where they
  need `ApiError`.
- `microwave-mcp` depends on types, not on `microwave-api`.
- `microwave-api` depends on all four and keeps the routes.

## Crate contents

### `microwave-api-types` (new, ~600 lines)

Moved from `microwave-api`:

- `ApiError` and its `IntoResponse` rendering (`src/error.rs`).
- `ApiVersion` and `AuthContext` (from `src/state.rs`).
- `From<StoreError> for ApiError`.
- `object_store_failure`, which returns `ApiError` and is used by bookshelf,
  sandboxes and cookbooks. It moves with `error.rs` and is re-exported from the
  API's `error` module.
- Pure cookbook helpers the MCP tools also need: `validate_cookbook_name`,
  `validate_version` and `sort_versions_descending`, plus their private
  `valid_object_name`, `parse_version_value` and `version_key` helpers.
  They are stateless and return `ApiError`, so a shared home avoids duplicating
  cookbook rules or growing the MCP trait with pure functions. The API's
  `cookbooks` module re-exports them, so handler call sites do not change.

`From<SearchError> for ApiError` cannot live in `microwave-api`: after the move
both types are foreign there (E0117). It moves to `microwave-search`, where
`SearchError` is local. The trait impl is still visible everywhere the crate is
linked.

Stays in `microwave-api`: `chef_json` and handler helpers that need `AppState`.

Compatibility: `microwave_api::ApiError`, `microwave_api::state::ApiVersion`,
`microwave_api::state::AuthContext` stay as re-exports.

### `microwave-search` (new, ~3,900 lines)

Moved: `backend`, `expand`, `index`, `opensearch`, `query`, `reindex`, `timed`.

Interface change: the indexing helpers currently take `&AppState`. They become
free functions that take the two handles they actually use:

```rust
pub async fn index_object(
    store: &dyn MetadataStore,
    backend: &dyn SearchBackend,
    org: &Org,
    kind: IndexKind,
    object: &StoredObject,
);

pub async fn index_node(
    store: &dyn MetadataStore,
    backend: &dyn SearchBackend,
    org: &Org,
    node: &StoredNode,
);
```

The client and data-bag-item variants follow the same shape. `delete_document`
and `delete_organization` need only the store and org/id.

The API keeps thin wrapper functions with today's names so the ~25 call sites in
handlers change as little as possible, or a single mechanical rename to a
`search_index` shim module. Loading and document construction stay in the search
crate.

Stays in `microwave-api`: `search::routes`, the axum handlers, ACL post-filter
orchestration that needs `AuthContext`, and the `state.search` handle.

`microwave-search` also owns `impl From<SearchError> for ApiError`, which is the
only coherent home after `ApiError` moves to the types crate.

### `microwave-limits` (new, ~900 lines)

Moved: `bucket`, `source` (IP key and `client_ip`), `Limiter`, `Scope`,
`Rejection`, `LimitPermit`, and the trusted-proxy matcher `proxy_matches`.

Stays in `microwave-api`: `limits::layer` (admission middleware, rejection log,
`AdmissionApplied`, `hold_until_body_ends`, `check_org_principal`) because it
depends on bookshelf auth, landing detection and `AppState`.

Compatibility: `api/src/limits/mod.rs` becomes a re-export shim plus
`pub mod layer;`, so `crate::limits::Limiter` and friends keep resolving.

### `microwave-mcp` (new, ~1,950 lines)

Moved: `tools` (all MCP tools), `context` (`McpContext`), `cookbook_upload`,
`auth` (refactored to return `ApiError` instead of a ready-made axum `Response`),
the rmcp `server_config` construction, and a `service()` factory that builds the
`StreamableHttpService<McpServer, LocalSessionManager>`. The API's route handler
calls that factory and drives it with `tower::ServiceExt::oneshot`, so the API
crate drops both `rmcp` and `schemars` from its own dependencies.

The crate defines:

```rust
#[async_trait]
pub trait McpApi: Send + Sync {
    fn store(&self) -> &Arc<dyn MetadataStore>;
    fn object_store(&self) -> &Arc<dyn ObjectStore + Send + Sync>;
    fn metrics(&self) -> &Arc<Metrics>;
    fn config(&self) -> &Config;

    async fn create_node(&self, auth: &AuthContext, org: &Org, body: &mut Value)
        -> Result<StoredNode, ApiError>;
    async fn update_node(&self, auth: &AuthContext, org: &Org, name: &str, body: &mut Value)
        -> Result<StoredNode, ApiError>;
    async fn delete_node(&self, auth: &AuthContext, org: &Org, name: &str)
        -> Result<StoredNode, ApiError>;

    async fn create_environment(&self, auth: &AuthContext, org: &Org, body: &mut Value)
        -> Result<StoredObject, ApiError>;
    async fn update_environment(&self, auth: &AuthContext, org: &Org, name: &str, body: &mut Value)
        -> Result<(StoredObject, bool), ApiError>;
    async fn delete_environment(&self, auth: &AuthContext, org: &Org, name: &str)
        -> Result<StoredObject, ApiError>;

    async fn put_cookbook_version(
        &self,
        auth: &AuthContext,
        org: &Org,
        name: &str,
        version: &str,
        manifest: &Value,
        api_version: u8,
        force: bool,
    ) -> Result<(StatusCode, Value), ApiError>;
    async fn delete_cookbook_version(
        &self, auth: &AuthContext, org: &Org, name: &str, version: &str, api_version: u8,
    ) -> Result<Value, ApiError>;
    async fn resolve_cookbook_version(
        &self, org: &Org, name: &str, version: &str,
    ) -> Result<Option<StoredCookbookVersion>, ApiError>;
    fn render_manifest(
        &self, manifest: &str, api_version: u8, org_id: &str,
    ) -> Result<Value, ApiError>;
}
```

Every method mirrors the existing function signature exactly, including
`StoredNode`, `StoredObject`, `(StatusCode, Value)` and the rendered manifest
return. `StatusCode` is `http::StatusCode`; the MCP crate already needs `http`
for headers.

`McpContext` holds `Arc<dyn McpApi>` instead of `AppState`. `AppState`
implements `McpApi` by delegating to the existing functions, which stay in the
API crate. The exact signatures mirror today's functions; the builder adjusts
borrows, not behavior.

Stays in `microwave-api`: the axum route `ANY /organizations/{organization}/mcp`,
the limits permits around the call, and the `Router` merge. The handler obtains
the service from `microwave_mcp::service(...)`, calls `oneshot` and maps the
body, so neither `rmcp` nor `schemars` appears in the API's dependency list.

The MCP `401` contract needs one small rule. `authenticate` returns `ApiError`
instead of a built response; the API handler converts it and, when the status is
`401` on the MCP route, inserts `WWW-Authenticate: Bearer`. `mcp_test` asserts
that header for a missing token, a wrong token and an organization with no
configured token.

Compatibility: `microwave_api::mcp` re-exports the moved public items and keeps
`routes()`.

## Dependency and naming decisions

- Crate names: `microwave-api-types`, `microwave-search`, `microwave-limits`,
  `microwave-mcp`. All use `version.workspace = true` and `edition.workspace`.
- No feature flags; MCP is still controlled by the existing runtime config.
- `microwave-api-types` may depend on `axum` for `StatusCode`/`Response`; it
  must not depend on routers or `AppState`.
- `microwave-mcp` carries `rmcp` and `schemars`; it may depend on `http` for
  header and `StatusCode` types, but not on `axum` extractors. Route assembling
  stays in the API.
- `proxy_matches` becomes `pub` in `microwave-limits` and is used by both crates.
  It is plumbing, not a stable external API; document it as internal.

## Review resolutions

The builder review raised four questions; these are the answers, and the rest of
this document follows them:

1. **rmcp ownership.** The MCP crate owns `server_config` and the
   `StreamableHttpService` factory. The API keeps the axum route and calls
   `oneshot`; it drops `rmcp` and `schemars`. The build claim is now accurate.
2. **Cookbook helpers.** `validate_cookbook_name`, `validate_version` and
   `sort_versions_descending` move to `microwave-api-types` as pure helpers;
   they are not trait methods. `delete_cookbook_version` mirrors today's
   `Result<Value, ApiError>` (the rendered manifest), not `bool`.
3. **MCP 401 header.** `authenticate` returns `ApiError`; the API route adds
   `WWW-Authenticate: Bearer` to `401` responses. The contract tests stay
   unchanged.
4. **`From<SearchError>`.** It moves into `microwave-search`; both types are
   foreign if the impl stays in the API. Also corrected: there is no
   `From<ObjectStoreError>` today, and `object_store_failure` moves with
   `error.rs`.

## Compatibility rules

1. Every existing `microwave_api::…` import path used by tests or the server keeps
   working. This includes `AppState`, `router`, `ApiError`, `AuthContext`,
   `search::*`, `bookshelf::routes_with_limit` and `mcp::*`.
2. No route, status code, header, JSON field, log field or MCP tool name changes.
3. The structured MCP log line keeps organization, principal, tool, duration,
   result count, outcome and target.
4. `microwave-server` and `microwave-ctl` require no changes beyond any import
   updates the compiler demands.
5. Config parsing and defaults are untouched.

## Phased implementation

Each phase is one focused commit on the current branch, with its own green test
run. Do not start the next phase until the previous one is green.

### Phase 0 — Baseline and guardrails

- Record `cargo fmt --check`, `cargo clippy --workspace --all-targets`,
  `cargo test --workspace` status.
- Record baseline timings with `KACHE_DISABLED=1`:
  - cold: `cargo clean` then `cargo check -p microwave-api --tests --timings`
  - incremental touches: `src/mcp/tools.rs`, `src/search/query.rs`,
    `src/limits/bucket.rs`, `src/nodes.rs`
- Keep the numbers in the work log and in the final report.

### Phase 1 — `microwave-api-types`

- Create the crate, move `error.rs` (including `object_store_failure`),
  `ApiVersion`, `AuthContext` and the pure cookbook helpers.
- Add re-exports and run the full workspace suite.
- Acceptance: no test changes; dependency graph has no cycle; clippy clean.

### Phase 2 — `microwave-search`

- Create the crate with the engine modules and their unit tests.
- Replace `&AppState` with `(store, backend)` and add API-side wrappers.
- Keep `search::routes` and handlers in the API.
- Acceptance: search, grammar, ACL and reindex tests green; query behavior
  unchanged.

### Phase 3 — `microwave-limits`

- Create the crate with the limiter engine, `client_ip` and `proxy_matches`.
- Keep `limits::layer` in the API and re-export the engine.
- Acceptance: limits, hardening and overload tests green; `Retry-After` and
  metrics unchanged.

### Phase 4 — `microwave-mcp`

- Create the crate, define `McpApi`, move tools/context/upload/auth/config and
  the service factory.
- Implement `McpApi for AppState`; keep the route, the 401 header rule and the
  permit handling in the API.
- Drop `rmcp` and `schemars` from `microwave-api`'s dependencies.
- Acceptance: `mcp_test`, internal-route tests and the pedant MCP-relevant suites
  green; tool schemas and names byte-identical where the tests assert them; the
  `WWW-Authenticate: Bearer` assertions still pass.

### Phase 5 — Shrink, document, measure

- Update `AGENTS.md` layout and any crate-level docs so the map matches reality.
- Run `cargo fmt --all`, `cargo clippy --workspace --all-targets`,
  `cargo test --workspace`, the homepage suite only if `website/**` changed
  (it should not), and `scripts/run-pedant.sh core` plus the MCP-related tags.
- Repeat the Phase 0 measurements and report the delta.
- If incremental gains are absent, say so plainly and stop; do not add more
  crates to chase a number.

## Measurement plan

Record wall-clock and `cargo --timings` per scenario, two runs, best of two, on
the same machine and AC power:

| Scenario | Command |
|---|---|
| Cold API+tests | `cargo clean && cargo check -p microwave-api --tests` |
| Touch MCP | touch the file holding it (before extraction `src/mcp/tools.rs`, after `crates/microwave-mcp/src/tools.rs`) then `cargo check -p microwave-api --tests` |
| Touch search | touch `query.rs` in the same crate holding it, same check |
| Touch limits | touch `bucket.rs` in the same crate holding it, same check |
| Touch a handler | touch `crates/microwave-api/src/nodes.rs`, same check |
| Server link | `cargo build -p microwave-server` once before/after |

Use `KACHE_DISABLED=1` so the compiler cache does not hide the effect. Report
the crate's own compile time and the total end-to-end time separately.

Success looks like: faster incremental checks for MCP/search/limits edits, a
similar or slightly better cold build, unchanged handler-edit time, and a
`microwave-api` source tree small enough that the router, middleware and state
fit in one review sitting. A clean win is not assumed.

## Risks and mitigations

| Risk | Mitigation |
|---|---|
| Trait indirection in MCP makes call sites harder to follow | Small trait, one impl, delegated to the existing functions; keep names identical |
| `pub(crate)` → `pub` widens the API surface | Mark plumbing `#[doc(hidden)]`; only re-export what tests or the server need |
| Error conversions churn many files | Move `ApiError` first; put `From<SearchError>` in `microwave-search`, where the source type is local |
| Build win turns out small | Baseline in Phase 0, checkpoint after Phases 2 and 4, stop if the numbers do not justify more |
| Long-lived branch drifts | One commit per phase, merge forward as soon as each is green |
| Visibility/import mistakes | Compiler-driven moves; no behavior edits in the same commit |

## Out of scope / possible follow-ups

- Split `tests/` by domain into per-crate integration tests.
- Move `actions` and `health` into a service crate if MCP/search extraction
  proves the pattern.
- Revisit approach C (full core layering) only if `AppState` keeps absorbing
  unrelated responsibilities.

## What is left to the builder

- Exact borrow shapes for the `McpApi` methods; mirror the current functions.
- Whether the API keeps wrapper functions or call sites move to a
  `search_index` shim.
- Module-level file placement inside each new crate.
- The precise pedant tag subset that covers MCP and search.
