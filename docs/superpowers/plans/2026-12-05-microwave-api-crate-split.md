# Microwave API Crate Split Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Split `microwave-api` into `microwave-api-types`, `microwave-search`, `microwave-limits` and `microwave-mcp` without changing any HTTP or MCP behavior.

**Architecture:** Extract a small shared types crate first, then move the search and limits engines, then move the MCP tools behind an `McpApi` trait implemented by `AppState`. `microwave-api` keeps routers, middleware, `AppState`, actions, health, landing and the domain handlers, and re-exports the moved items so existing paths keep working.

**Tech Stack:** Rust 2021, axum 0.8, tokio, rmcp 3.8, schemars 1, sqlx/SQLite/PostgreSQL, Cargo workspace.

**Spec:** `docs/superpowers/specs/2026-12-05-microwave-api-crate-split-design.md`

## Global Constraints

- Workspace version `0.8.0`, edition 2021, `rust-version = "1.94"`; new crates use `version.workspace = true`, `edition.workspace`, `[lints] workspace = true`.
- No route, status, header, JSON field, config key, log field or MCP tool name may change.
- Every existing `microwave_api::…` import path must keep compiling.
- Run `cargo fmt --all` and `cargo clippy --workspace --all-targets` before each Rust commit.
- `cargo test --workspace` must be green before the final commit; targeted suites are the gate per task.
- Use `KACHE_DISABLED=1` for every measurement command.
- Commit messages are imperative with a scope; no `Co-Authored-By` line.
- Only `website/**` changes need `npm test`; this plan must not touch `website/**`.
- Do not add dependencies that the moved code does not already use.

## Review Focus

These are the failure modes this refactor can introduce without any test failing by itself. Each is pinned to the task that owns it:

1. **MCP 401 loses `WWW-Authenticate: Bearer`.** `mcp_test` asserts the header for a missing token, a wrong token and an org with no configured token. Task 5 keeps the header and runs that test.
2. **A search index call site is missed**, so writes stop updating the index. Task 2 keeps the `crate::search::index::…` wrapper names and runs `search_test`, `client_reindex_test` and `search_acl_test`.
3. **Limits middleware changes behavior** (source IP resolution, `Retry-After`, exempt paths). Task 3 runs `limits_test` and `http_hardening_test`.
4. **Chef JSON error bodies change shape** after `ApiError` moves. Task 1 runs `json_error_test` and the auth contract tests.
5. **A public import path or the server/CLI stops building.** Task 5 runs `cargo check -p microwave-server -p microwave-ctl`, and Task 6 runs the full workspace.

---

### Task 0: Baseline and commit the design

**Files:**
- Create: `docs/superpowers/plans/2026-12-05-microwave-api-crate-split-measurements.md`
- Already present: `docs/superpowers/specs/2026-12-05-microwave-api-crate-split-design.md`

**Interfaces:**
- Consumes: nothing.
- Produces: the baseline table every later task compares against.

- [ ] **Step 1: Confirm the branch is clean and green**

Run: `git status --short` (expect empty) and `cargo test -p microwave-api --test mcp_test --test search_test --test limits_test --test json_error_test` (expect PASS).

- [ ] **Step 2: Create the measurement log**

Create `docs/superpowers/plans/2026-12-05-microwave-api-crate-split-measurements.md` with this table and fill the "before" column by running each command twice:

```markdown
| Scenario | Before | After |
|---|---:|---:|
| cold `cargo check -p microwave-api --tests` | | |
| incremental touch MCP | | |
| incremental touch search | | |
| incremental touch limits | | |
| incremental touch a handler (`nodes.rs`) | | |
| `cargo build -p microwave-server` | | |
```

- [ ] **Step 3: Run the baseline**

Run each, prefixing `KACHE_DISABLED=1` and using `/usr/bin/time -p`: cold (`cargo clean` first, then `cargo check -p microwave-api --tests`), then for each touch scenario `touch` the current file (`src/mcp/tools.rs`, `src/search/query.rs`, `src/limits/bucket.rs`, `src/nodes.rs`) and rerun the same check. Record the wall-clock seconds. Note the `cargo check --timings` top unit in the log.

- [ ] **Step 4: Commit the design, plan and baseline**

```bash
git add docs/superpowers/specs/2026-12-05-microwave-api-crate-split-design.md docs/superpowers/plans/2026-12-05-microwave-api-crate-split.md docs/superpowers/plans/2026-12-05-microwave-api-crate-split-measurements.md
git commit -m "docs(api): add the crate split design and implementation plan"
```

---

### Task 1: Create `microwave-api-types`

**Files:**
- Create: `crates/microwave-api-types/Cargo.toml`
- Create: `crates/microwave-api-types/src/lib.rs`
- Create: `crates/microwave-api-types/src/error.rs`
- Create: `crates/microwave-api-types/src/auth.rs`
- Create: `crates/microwave-api-types/src/cookbook.rs`
- Modify: `Cargo.toml` (workspace members)
- Modify: `crates/microwave-api/Cargo.toml` (add path dependency)
- Modify: `crates/microwave-api/src/error.rs` (re-export shim)
- Modify: `crates/microwave-api/src/state.rs` (remove the two type definitions)
- Modify: `crates/microwave-api/src/cookbooks.rs` (import the moved helpers)
- Modify: `crates/microwave-api/src/search/mod.rs` (temporary error mapping, three sites)

**Interfaces:**
- Consumes: `microwave-store`, `microwave-objectstore`, `axum`, `serde_json`, `tracing`.
- Produces:
  - `microwave_api_types::ApiError` with today's fields and constructors.
  - `microwave_api_types::{ApiVersion, AuthContext}`; `AuthContext` keeps `principal`, `org`, `key_name`, `is_superuser`.
  - `microwave_api_types::object_store_failure(org_id, operation, error, message) -> ApiError`.
  - `microwave_api_types::cookbook::{validate_cookbook_name, validate_version, sort_versions_descending, valid_object_name, parse_version_value, version_key}`.

- [ ] **Step 1: Run the covering tests before the move**

Run: `cargo test -p microwave-api --test json_error_test --test auth_header_contract_test --test authentication_test`.
Expected: PASS.

- [ ] **Step 2: Create the crate and move the code**

Copy `src/error.rs` into `crates/microwave-api-types/src/error.rs` unchanged except for crate-relative paths; copy `ApiVersion` and `AuthContext` from `src/state.rs` into `src/auth.rs`; move the six cookbook helpers listed above into `src/cookbook.rs` and make them `pub`. `src/lib.rs` declares `pub mod error; pub mod cookbook; mod auth;` and re-exports `ApiError`, `ApiVersion`, `AuthContext`.

Cargo dependencies for the new crate: `axum`, `microwave-objectstore`, `microwave-store`, `serde_json`, `tracing`; dev-dependency `tracing-subscriber` (the moved `error.rs` test uses it).

- [ ] **Step 3: Wire the workspace and replace the API definitions**

Add `"crates/microwave-api-types"` to the root `members`. Add the path dependency to `microwave-api/Cargo.toml`.

Replace `crates/microwave-api/src/error.rs` with:

```rust
//! Re-exports the shared API error type.
pub use microwave_api_types::ApiError;
pub(crate) use microwave_api_types::object_store_failure;

/// Temporary bridge until `From<SearchError>` moves with the search crate.
pub(crate) fn search_error_to_api(error: crate::search::SearchError) -> ApiError {
    match error {
        crate::search::SearchError::BadRequest => ApiError::bad_request("invalid query"),
        other => {
            tracing::error!(error = %other, "search backend error");
            ApiError::internal()
        }
    }
}
```

In `state.rs`, delete the `ApiVersion` and `AuthContext` definitions and re-export them from `microwave_api_types`. In `cookbooks.rs`, import the six helpers instead of defining them. In `search/mod.rs`, change the three `.map_err(ApiError::from)` sites to `.map_err(crate::error::search_error_to_api)`.

- [ ] **Step 4: Verify the move**

Run: `cargo test -p microwave-api-types && cargo test -p microwave-api --test json_error_test --test auth_header_contract_test --test authentication_test`.
Expected: PASS with no test-body changes.

- [ ] **Step 5: Format and lint**

Run: `cargo fmt --all && cargo clippy -p microwave-api-types -p microwave-api --all-targets`.
Expected: no warnings.

- [ ] **Step 6: Commit**

```bash
git add Cargo.toml crates/microwave-api-types crates/microwave-api
git commit -m "refactor(api): extract shared API types into microwave-api-types"
```

---

### Task 2: Extract `microwave-search`

**Files:**
- Create: `crates/microwave-search/Cargo.toml`
- Create: `crates/microwave-search/src/lib.rs`
- Move: `crates/microwave-api/src/search/{backend,expand,index,opensearch,query,reindex,timed}.rs` → `crates/microwave-search/src/`
- Modify: `Cargo.toml` (members)
- Modify: `crates/microwave-api/Cargo.toml`
- Modify: `crates/microwave-api/src/search/mod.rs` (re-exports and wrapper module)
- Create: `crates/microwave-api/src/search/index.rs` (AppState wrappers)
- Modify: `crates/microwave-api/src/error.rs` (delete the temporary bridge)
- Modify: `crates/microwave-api/src/health.rs`
- Modify: `crates/microwave-api/src/state.rs`

**Interfaces:**
- Consumes: `microwave-api-types`, `microwave-config`, `microwave-store`, `microwave-metrics`, `reqwest`, `tokio`, `async-trait`, `serde`, `serde_json`, `tracing`.
- Produces:
  - `microwave_search::{SearchBackend, SearchError, IndexKind, SearchRequest, SearchDocument, SearchHits, IndexOutcome, EmbeddedSearch, OpenSearchBackend, TimedSearch, build_search_backend}`.
  - `microwave_search::query::Query`, `expand`, `reindex`, `timed`.
  - `index_object(store, backend, org, kind, object)`, `index_node(store, backend, org, node)`, `index_client(...)`, `index_data_bag_item(...)`, `delete_document(store, org_id, id)`, `delete_organization(store, org_id)`.
  - `impl From<SearchError> for ApiError` inside the new crate.

- [ ] **Step 1: Run the search suites before the move**

Run: `cargo test -p microwave-api --test search_test --test search_grammar_test --test search_acl_test --test opensearch_test --test opensearch_mapping_test --test client_reindex_test`.
Expected: PASS.

- [ ] **Step 2: Move the engine into the new crate**

Create the crate, move the seven modules, rewrite `crate::search::…` to `crate::…`, and replace `crate::{ApiError, AppState}` with `microwave_api_types::ApiError`. Change the indexing helpers to take `store: &dyn MetadataStore` and `backend: &dyn SearchBackend` instead of `&AppState`. Add the `From<SearchError> for ApiError` impl in `lib.rs` or `backend.rs`.

- [ ] **Step 3: Keep the API paths working**

In `crates/microwave-api/src/search/mod.rs`, keep the handlers and replace the moved `pub use` list with re-exports from `microwave_search`. Add `crates/microwave-api/src/search/index.rs` with the old function names taking `&AppState`, each delegating with `&*state.store` and `&*state.search`; the same wrapper module re-exports the stateless items the handlers still use (`SearchEntry`, `load_entries_by_ids`, `unknown_index`) from `microwave_search::index`. This keeps the ~25 handler call sites unchanged.

In `error.rs`, delete `search_error_to_api` and restore `.map_err(ApiError::from)` in the three handler sites. In `health.rs` and `state.rs`, import the search types from `microwave_search`.

- [ ] **Step 4: Verify search behavior**

Run: `cargo test -p microwave-search && cargo test -p microwave-api --test search_test --test search_grammar_test --test search_acl_test --test opensearch_test --test opensearch_mapping_test --test client_reindex_test`.
Expected: PASS.

- [ ] **Step 5: Format and lint**

Run: `cargo fmt --all && cargo clippy -p microwave-search -p microwave-api --all-targets`.

- [ ] **Step 6: Commit**

```bash
git add Cargo.toml crates/microwave-search crates/microwave-api
git commit -m "refactor(search): extract the search engine into microwave-search"
```

---

### Task 3: Extract `microwave-limits`

**Files:**
- Create: `crates/microwave-limits/Cargo.toml`
- Create: `crates/microwave-limits/src/lib.rs`
- Move: `crates/microwave-api/src/limits/{bucket,source}.rs` → `crates/microwave-limits/src/`
- Move: `Limiter`, `Scope`, `Rejection`, `LimitPermit` from `crates/microwave-api/src/limits/mod.rs`
- Move: `proxy_matches`, `ipv4_matches`, `ipv6_matches` from `crates/microwave-api/src/middleware.rs`
- Modify: `Cargo.toml` (members)
- Modify: `crates/microwave-api/Cargo.toml`
- Modify: `crates/microwave-api/src/limits/mod.rs` (re-export shim)
- Modify: `crates/microwave-api/src/limits/layer.rs` (imports)
- Modify: `crates/microwave-api/src/middleware.rs` (import `proxy_matches`)

**Interfaces:**
- Consumes: `microwave-config`, `microwave-store`, `microwave-metrics`, `axum`, `tokio`.
- Produces:
  - `microwave_limits::{Limiter, Scope, Rejection, LimitPermit, client_ip, proxy_matches}`.
  - `Limiter::new(&LimitsConfig, Arc<Metrics>)`, `check_global`, `check_org_principal` behavior unchanged.

- [ ] **Step 1: Run the limits suites before the move**

Run: `cargo test -p microwave-api --test limits_test --test http_hardening_test --test status_test`.
Expected: PASS.

- [ ] **Step 2: Move the engine**

Create the crate, move `bucket.rs` and `source.rs`, move the limiter types from `mod.rs`, and move `proxy_matches` plus its two private helpers out of `middleware.rs`. `source.rs` imports `proxy_matches` from the new crate root. Keep all public item names and the `Limiter` constructor signature identical.

- [ ] **Step 3: Keep the middleware layer in the API**

Replace `crates/microwave-api/src/limits/mod.rs` with `pub use microwave_limits::{…}; pub mod layer;` and update `layer.rs` to import `client_ip`, `LimitPermit`, `Rejection` and `Scope` from `microwave_limits`. Update `middleware.rs` to import the moved `proxy_matches`.

- [ ] **Step 4: Verify limits behavior**

Run: `cargo test -p microwave-limits && cargo test -p microwave-api --test limits_test --test http_hardening_test --test status_test`.
Expected: PASS.

- [ ] **Step 5: Format and lint**

Run: `cargo fmt --all && cargo clippy -p microwave-limits -p microwave-api --all-targets`.

- [ ] **Step 6: Commit**

```bash
git add Cargo.toml crates/microwave-limits crates/microwave-api
git commit -m "refactor(limits): extract the limiter engine into microwave-limits"
```

---

### Task 4: Create `microwave-mcp` context, trait and auth

**Files:**
- Create: `crates/microwave-mcp/Cargo.toml`
- Create: `crates/microwave-mcp/src/lib.rs`
- Create: `crates/microwave-mcp/src/api.rs` (`McpApi` trait)
- Create: `crates/microwave-mcp/src/context.rs` (moved and adapted)
- Create: `crates/microwave-mcp/src/auth.rs` (moved and adapted)
- Modify: `Cargo.toml` (members)
- Modify: `crates/microwave-api/Cargo.toml` (add the dependency; not used yet)
- Test: `crates/microwave-mcp/src/auth.rs` (unit tests stay with the module)

**Interfaces:**
- Consumes: `microwave-api-types`, `microwave-config`, `microwave-store`, `microwave-objectstore`, `microwave-metrics`, `http`, `async-trait`, `subtle`, `tracing`.
- Produces:
  - `McpApi` with the exact signatures in the spec.
  - `McpContext { api: Arc<dyn McpApi>, org, principal, is_superuser, writes, max_results, max_result_bytes, max_upload_bytes }` and its helpers.
  - `auth::authenticate(api: Arc<dyn McpApi>, organization: &str, headers: &HeaderMap) -> Result<McpContext, ApiError>`.

- [ ] **Step 1: Run the current MCP suite as the baseline**

Run: `cargo test -p microwave-api --test mcp_test`.
Expected: PASS.

- [ ] **Step 2: Create the crate and the trait**

Create `api.rs` with the `McpApi` trait from the spec. Copy `mcp/context.rs` and `mcp/auth.rs`; replace `AppState` with `Arc<dyn McpApi>` and `axum::http`/`axum::response` with `http` and `ApiError`. `auth::authenticate` returns `ApiError`, not a `Response`, and builds the context from `api.config()`.

- [ ] **Step 3: Verify the crate compiles and its unit tests pass**

Run: `cargo test -p microwave-mcp && cargo test -p microwave-api --test mcp_test`.
Expected: PASS; the API still runs its old MCP implementation, so this proves the new crate is additive.

- [ ] **Step 4: Format and lint**

Run: `cargo fmt --all && cargo clippy -p microwave-mcp --all-targets`.

- [ ] **Step 5: Commit**

```bash
git add Cargo.toml crates/microwave-mcp crates/microwave-api/Cargo.toml
git commit -m "refactor(mcp): add the microwave-mcp context, trait and auth"
```

---

### Task 5: Move the MCP tools and switch the API over

**Files:**
- Move: `crates/microwave-api/src/mcp/tools.rs` → `crates/microwave-mcp/src/tools.rs`
- Move: `crates/microwave-api/src/mcp/cookbook_upload.rs` → `crates/microwave-mcp/src/cookbook_upload.rs`
- Create: `crates/microwave-mcp/src/server.rs` (`server_config`, `service`)
- Modify: `crates/microwave-mcp/src/lib.rs`
- Modify: `crates/microwave-api/src/mcp/mod.rs` (route keeps auth, limits and 401 header)
- Create: `crates/microwave-api/src/mcp_api.rs` (`impl McpApi for AppState`)
- Delete: `crates/microwave-api/src/mcp/{auth,context,cookbook_upload,tools}.rs`
- Modify: `crates/microwave-api/src/lib.rs` (`mod mcp_api;`)
- Modify: `crates/microwave-api/Cargo.toml` (drop `rmcp` and `schemars`)

**Interfaces:**
- Consumes: everything from Task 4, plus `rmcp`, `schemars`, `base64`, `chrono`, `serde`, `serde_json`.
- Produces:
  - `microwave_mcp::{McpServer, McpContext, McpApi, service, auth}`.
  - `impl McpApi for AppState` in the API crate.
  - A `microwave-api` normal dependency tree with no `rmcp`.

- [ ] **Step 1: Move the tools and upload decoder**

Copy `tools.rs` and `cookbook_upload.rs`; replace `ctx.state` with `ctx.api`, `crate::cookbooks::{render_manifest, resolve_version, sort_versions_descending}` with the trait methods and `microwave_api_types::cookbook`, and `crate::nodes`/`crate::environments`/`crate::cookbooks::put_cookbook_version_object` with trait calls. Keep every tool name, argument struct and description unchanged.

- [ ] **Step 2: Move the service factory**

Create `server.rs` with `server_config(config: &Config) -> StreamableHttpServerConfig` and `service(ctx: McpContext, config: &Config) -> StreamableHttpService<McpServer, LocalSessionManager>` using today's body from `mcp/mod.rs`.

- [ ] **Step 3: Implement `McpApi` for `AppState`**

Add `src/mcp_api.rs` with the getters and delegating methods. Each method calls today's `crate::nodes::…`, `crate::environments::…` or `crate::cookbooks::…` function with `self` as the state, so no business logic is duplicated.

- [ ] **Step 4: Switch the route over**

In `src/mcp/mod.rs`, keep `routes()` and `handle`. Build `let api: Arc<dyn McpApi> = Arc::new(state.clone());`, call `microwave_mcp::auth::authenticate(Arc::clone(&api), &organization, &headers)`, and on error convert with `IntoResponse`; if the status is `401`, insert `WWW-Authenticate: Bearer`. Then get the service from `microwave_mcp::service(ctx, &state.config)`, call `oneshot`, and map the body. Re-export `McpServer`, `McpContext` and `McpApi` from the module for path compatibility. Delete the moved files and remove `rmcp`/`schemars` from `microwave-api/Cargo.toml`.

- [ ] **Step 5: Verify the MCP behavior and the dependency cut**

Run: `cargo test -p microwave-mcp && cargo test -p microwave-api --test mcp_test --test internal_routes_test`, then `cargo tree -p microwave-api -e normal | grep -c rmcp` (expect `0`), then `cargo check -p microwave-server -p microwave-ctl`.
Expected: all PASS, zero `rmcp` lines for the API.

- [ ] **Step 6: Format and lint**

Run: `cargo fmt --all && cargo clippy -p microwave-mcp -p microwave-api --all-targets`.

- [ ] **Step 7: Commit**

```bash
git add Cargo.toml crates/microwave-mcp crates/microwave-api
git commit -m "refactor(mcp): move the MCP tools into microwave-mcp"
```

---

### Task 6: Document, measure and close the loop

**Files:**
- Modify: `AGENTS.md` (crate layout)
- Modify: `docs/superpowers/plans/2026-12-05-microwave-api-crate-split-measurements.md` (after column and notes)
- Possibly modify: crate-level `//!` docs in each new `lib.rs`

**Interfaces:**
- Consumes: the finished crates.
- Produces: the report the design promises.

- [ ] **Step 1: Update the repository map**

Add a short "Crate boundaries" paragraph to `AGENTS.md` naming the four new crates and what stays in `microwave-api`. Keep it to a few lines; do not duplicate the design doc.

- [ ] **Step 2: Run the full gates**

Run: `cargo fmt --all --check`, `cargo clippy --workspace --all-targets`, `cargo test --workspace`, `python3 scripts/check-claims.py`, `scripts/run-pedant.sh core`.
Expected: all green. If `scripts/run-pedant.sh core` needs services not available, record that and run the `microwave-api` integration suites instead; do not skip silently.

- [ ] **Step 3: Re-run every measurement**

Repeat the Task 0 scenarios with `KACHE_DISABLED=1`, best of two, and fill the "After" column. For the touch scenarios, touch the file in its new crate. Record any anomaly (cache, thermal, background load).

- [ ] **Step 4: Write the honest result**

Add a short paragraph under the table: which scenarios improved, which stayed flat, and whether the split met the design's success criteria. If the build gain is absent, say so and recommend stopping before any further split.

- [ ] **Step 5: Commit**

```bash
git add AGENTS.md docs/superpowers/plans/2026-12-05-microwave-api-crate-split-measurements.md crates
git commit -m "docs(api): record the crate split results and the new layout"
```
