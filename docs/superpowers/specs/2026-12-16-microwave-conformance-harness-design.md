# Microwave Conformance Harness — Design

- **Date:** 2026-12-16
- **Status:** Draft for approval
- **Scope:** New workspace crate `crates/microwave-conformance`, its runner script and docs
- **Approach chosen:** A dedicated Rust black-box harness with a managed and an external target mode

## Intent

Microwave has behavior that `oc-chef-pedant` does not cover: MCP, quotas and
limits, the server-admin API, mail and password reset, action notifications,
session cookies, cookbook scanning, metrics, and the `microwave-ctl` surfaces.
The vendored `oc-chef-pedant` checkout stays untouched, so those extensions
need their own harness.

Today most of that behavior is covered by in-process tests under
`crates/microwave-api/tests/` that call `router(AppState)` directly. They are
fast and useful, but they bypass the binary, configuration, process lifecycle,
CLI, real sockets and MCP transport. A black-box harness closes that gap.

The harness is not microwave-only: the same signed HTTP client, seeding and
assertion helpers must be usable against any Chef-compatible server
implementation (Chef Server, Cinc Server, private Chef, a Go or Ruby server).
Portable suites run against an external target given only a URL and
credentials; microwave-specific suites use a locally managed server.

## What exists

| Layer | Covers | Limits |
| --- | --- | --- |
| `oc-chef-pedant` via `scripts/run-pedant.sh` | Upstream Chef API compatibility | Ruby/Bundler, nightly/CI gates, no extension coverage, one server per tag |
| `crates/microwave-api/tests` | In-process handler and middleware behavior | No binary, config file, process lifecycle, CLI or sockets |
| `bin/*/tests` | CLI argument and exit-code behavior | No HTTP/MCP interaction |
| `examples/docker-e2e`, `docker-load` | Client convergence and load | Docker stack, not per-feature acceptance |

## Goals

- Test through public interfaces only: signed HTTP, MCP HTTP, CLI, config file,
  process start/stop/restart, and observable side effects (SMTP, callbacks,
  metrics, files).
- One harness supporting two target modes:
  - **managed**: start and control the `microwave-server` binary with a
    generated config and fresh data directory;
  - **external**: connect to an already running Chef-compatible server using
    standard Chef API credentials, without starting or configuring it.
- Make portability an API-level boundary: portable suites are written against
  the target-neutral `World` API only; managed-only capabilities live on a
  separate handle and are gated by the runner's tag lists.
- Isolate tests: unique temporary data directories or unique org names, fresh
  loopback ports, no shared mutable global state, deterministic waits.
- Produce debuggable failures: server log, generated config and redacted HTTP
  trace kept on failure; print the artifact path.
- Run with the normal Rust toolchain and `cargo test`; no Ruby, no Bundler.
- Keep the existing in-process tests and pedant in place; add the missing
  layer instead of migrating them.

## Non-goals

- Modifying anything under `chef-server/oc-chef-pedant` or replacing pedant.
- Re-porting every in-process assertion or the Chef CRUD matrix pedant already
  covers.
- A generic YAML/TOML scenario DSL or a Cucumber-style runner.
- Provisioning external PostgreSQL, OpenSearch or object-store services in the
  first milestone. The config builder accepts arbitrary TOML, so tests or a
  later runner profile can point at running services.
- Testing website, cookbooks or Docker node images.
- Testing destructive or load behavior against shared external servers.

## Anti-goals

- Importing `microwave-api`, `microwave-config`, `microwave-store` or
  `microwave-mcp` from the harness. `microwave-crypto` is allowed for request
  signing; nothing else couples tests to server internals.
- Fixed ports, fixed data directories or one shared server across tests that
  mutate global configuration.
- Assertions on log wording, exact internal error text or response field order.
- A portable suite that needs microwave-only endpoints, config keys or a
  process handle.

## Constraints

- Rust edition 2021, inherits workspace lints, `publish = false`, package
  under `crates/` so the existing `rust` CI path filter includes it.
- Documented public items (`missing_docs` applies).
- `cargo test --workspace` must run the managed suites; the runner script sets
  `MW_SERVER_BIN`/`MW_CTL_BIN` explicitly, and the crate fails with a clear
  message when run alone and the binary is not built.
- External mode assumes a disposable test server with permission to create
  organizations (standard superuser credentials). It never starts or restarts
  the target and never edits its configuration.
- Workflow edits, if any, must keep `scripts/tests/test_workflow_gates.py`
  green; the first milestone needs no new CI job because `crates/**` already
  triggers the Rust `test` job.

## Approaches considered

### A. Separate pedant-shaped Ruby/RSpec directory (rejected)

A second directory that requires pedant's request/auth helpers and holds only
extension specs. It matches pedant's style, but needs Ruby and Bundler in CI,
duplicates helper maintenance and is cumbersome for MCP, CLI, SMTP capture and
process restart. It also offers no type-level separation between suites that
could run against a foreign server and microwave-only suites.

### B. Dedicated Rust black-box crate with managed and external targets (chosen)

A small library crate owns target construction, seeding, signed HTTP, MCP,
CLI, sinks and artifacts. Tests are ordinary Rust integration tests grouped by
domain into separate binaries. The common `World` handle talks to either a
managed or an external server; `ManagedServer` adds process, config, CLI,
restart and sinks. Portable tests take only `World`; managed tests take
`ManagedServer`.

This gives one toolchain, real process/transport coverage, and a clean contract
boundary. The cost is building the helper layer once and relying on ordinary
cargo test filters rather than RSpec-style reporting.

### C. Declarative scenario runner on top of the Rust harness (deferred)

A runner binary executing TOML/YAML cases would let non-Rust authors add cases
and generate reports. It is a useful layer later, but designing a DSL now is
premature and awkward for multi-process, race and sink-based scenarios. If it
is ever added, it should call the same library.

## Design

### Crate and modules

```text
crates/microwave-conformance/
  Cargo.toml
  src/
    lib.rs           # public exports, test-support prelude
    target/          # Target, ExternalTarget, ManagedOptions
    world.rs         # World: URL, signing, org/actor provisioning, HTTP helpers
    server.rs        # ManagedServer: process lifecycle, config, artifacts
    config.rs        # base TOML config and path-based overrides
    client.rs        # signed Chef HTTP client, response wrapper, HTTP trace
    seed.rs          # org/user/client/group provisioning through public API
    mcp.rs           # MCP JSON-RPC client over HTTP
    ctl.rs           # microwave-ctl invocation with captured output
    sinks/           # SMTP and HTTP callback sinks
    artifacts.rs     # run directories, redaction, keep-on-failure handling
  tests/
    portable_*.rs    # external-safe suites; use World only
    managed_*.rs     # microwave suites; use ManagedServer
```

Tests are split by file so each domain is its own cargo test target
(`cargo test -p microwave-conformance --test managed_mcp`), mirroring pedant's
tag selection without sharing its Ruby runner.

### Target model and portability boundary

```rust
pub enum Target {
    Managed(ManagedOptions),
    External(ExternalTarget),
}

pub struct World { /* base_url, superuser key, signing options, trace */ }
pub struct ManagedServer { /* child process, config, data dir, artifacts */ }

impl ManagedServer {
    pub async fn start(options: ManagedOptions) -> Result<Self, HarnessError>;
    pub fn world(&self) -> &World;
    pub async fn restart(&mut self) -> Result<(), HarnessError>;
    pub fn ctl(&self) -> Ctl<'_>;
    pub fn smtp_sink(&self) -> &SmtpSink;
    // stop on Drop, kill escalation, artifact retention
}

impl World {
    /// External: connect from env. Managed: start a hidden default server.
    pub async fn from_env() -> Result<Self, HarnessError>;
    pub async fn connect(target: ExternalTarget) -> Result<Self, HarnessError>;
    pub async fn create_org(&self, name: &str) -> Result<OrgHandle, HarnessError>;
}
```

Portable suites receive only `World`. Managed suites receive
`ManagedServer` and reach the common API through `world()`. Because the split
is in the constructors and types, portable test code has no process, config or
CLI handle in scope; the runner's tag lists keep managed-only suites out of an
external run. The one crate shares one package, so the boundary is enforced by
the API shape and the runner rather than by separate crates; a reviewer sees
`ManagedServer` in a `portable_*` file as a classification bug.

Portable tests obtain their handle through `World::from_env()`:
- in external mode it connects using the external target environment
  (`MW_CONFORMANCE_TARGET=external`, URL and credentials);
- in managed mode (`MW_CONFORMANCE_TARGET=managed`, the default) it starts a
  private `ManagedServer` with the default config and owns it as a hidden
  guard inside `World`. The test cannot reconfigure, restart or call `ctl`,
  but gets the same lifecycle, readiness, cleanup and keep-on-failure
  artifacts as managed suites. One server per portable test costs about three
  seconds of startup; the portable suite is expected to stay small, so the
  simple isolation wins. A shared per-suite server is a later optimization if
  the suite grows.

### Managed target lifecycle

- One temporary run directory per suite or test: `data/`, generated
  `microwave.toml`, `server.log`, `http.jsonl`. The runner sets the artifact
  root; direct `cargo test` uses a temp directory under `target/conformance/`.
- The base config enables SQLite, local object store, generous rate limits and
  a small node license, matching the shape `run-pedant.sh` uses. Tests patch
  arbitrary TOML via a path setter (for example `mcp.enabled = true`,
  `[mcp.organizations.<org>]`, SMTP host/port) before start or restart.
- Pick an unused loopback port; start `microwave-server serve --config ...`;
  poll `/_status` with a bounded timeout. Startup failure includes the last
  lines of `server.log`.
- `restart()` stops and starts the same data directory and config file; tests
  that rotate secrets or change config explicitly restart.
- Drop terminates the child (graceful then kill). On panic or when
  `MW_CONFORMANCE_KEEP=1`, the artifact directory is kept and its path is
  printed; on success it is removed unless retention was requested.
- `MW_SERVER_BIN` and `MW_CTL_BIN` override binary discovery; defaults look in
  the cargo target directory. No cargo build is invoked from inside a test.

### External target

`ExternalTarget` is configured from environment variables by the runner or
directly in Rust:

- `MW_CONFORMANCE_URL` (for example `https://chef.example.test:443`)
- `MW_CONFORMANCE_SUPERUSER_NAME` (default `pivotal`)
- `MW_CONFORMANCE_SUPERUSER_KEY` (PEM contents) or
  `MW_CONFORMANCE_SUPERUSER_KEY_PATH`
- `MW_CONFORMANCE_CHEF_VERSION` (default matches pedant's `18.10.17`)
- `MW_CONFORMANCE_SIGN_VERSION` (default `1.3`; `1.0`, `1.1`, `1.3`)
- `MW_CONFORMANCE_API_VERSION` (default `0`)

External mode has no process, config, CLI, restart or managed sinks. Seeding
and requests use only the standard Chef HTTP API, so Chef Server, Cinc Server
or another implementation with compatible signed requests and org/user/client
creation can be targeted. TLS verification follows the normal client rule;
an explicit insecure opt-in exists only for test certificates. Cleanup of
created organizations is best effort; names carry a per-run random suffix.

### Seeding and actor handles

In managed mode the harness reads `<data_dir>/pivotal.pem`; in external mode it
uses the configured superuser key. Provisioning then uses only signed public
API calls:

- create organization, accept the validator key from either response shape
  (`private_key` or `chef_key.private_key`);
- create users and clients with explicit key creation and keep their private
  keys in memory and in the artifact `keys/` directory with `0600`;
- set group membership through the groups API when a test needs it.

`OrgHandle` exposes named actors (`validator`, `admin client`, `admin user`,
`non-admin`) that implement the signed client trait. Names are namespaced with
a short unique suffix when a test uses a shared external org.

### Signed client and HTTP trace

- Requests are signed with `microwave_crypto::sign_request`; headers match
  Chef's signed-header protocol (`X-Ops-Sign`, `X-Ops-Userid`, timestamp,
  content hash and authorization lines). `SignVersion` and the version/API
  headers are per-client settings, defaulting to the external-safe values
  above.
- The client supports JSON responses, raw bodies, status/header inspection and
  a small JSON assertion helper. It does not hide status codes behind panics
  unless the test calls an assertion.
- Every request appends a JSON line to `http.jsonl`: method, path, status,
  duration and truncated bodies. Signing headers and password fields are
  redacted; private keys are never written to the trace.

### MCP, CLI and sinks

- `mcp.rs` sends JSON-RPC `initialize`, `tools/list` and `tools/call` over the
  MCP HTTP transport with a bearer token, parses JSON or SSE responses and
  returns typed errors for transport, protocol and tool failures.
- `ctl.rs` runs `microwave-ctl` with the managed server's config path,
  captures stdout/stderr/status and exposes convenience methods for secret
  rotation and backup commands used by tests.
- `sinks/` provides an in-process SMTP sink (receives mail from password-reset
  tests) and an HTTP callback sink (records request notifications/forwarding),
  each with wait-for-record with a timeout instead of fixed sleeps. Sinks are
  managed-only because their endpoints must be written into server config.

### Suite classification and runner

`scripts/run-conformance.sh [TAG ...]` is the canonical entry point.

- In the default managed mode it builds `microwave-server` and `microwave-ctl`
  once unless `MW_SKIP_BUILD=1`, creates an artifact root, exports the binary
  paths and artifact root, and runs each requested tag as its cargo test
  target. With no arguments it runs every managed and portable tag. A summary
  line per tag reports pass/fail; test failures keep their artifacts.
- `MW_CONFORMANCE_TARGET=external` requires URL and credentials, does not build
  or start anything, and accepts only portable tags. Managed-only tags are
  rejected with the list of valid portable tags.
- The script owns two explicit lists, `PORTABLE_TAGS` and `MANAGED_TAGS`,
  mapped to `portable_*`/`managed_*` test files. Adding a suite means adding
  a test file and its tag; an unlisted test file is a script-level failure so
  no suite silently runs in the wrong mode.

Portable suite rules:

- use only `World` (`World::from_env()`/`connect`, signed clients, seeding) and
  never `ManagedServer`, `Ctl`, sinks or config; managed mode starts the
  hidden server for them;
- only standard Chef Server HTTP endpoints, headers and response contracts;
- no assumptions about microwave configuration keys, logs, data directories,
  binary names or CLI;
- test-specific org names always unique;
- behavior expected to be implemented by any Chef-compatible server.

Managed suite rules: anything using MCP, quotas, admin API, notifications,
mail, session cookies, scanning, metrics, data-collector forwarding config,
CLI/backup/TLS or custom config keys. Where a feature has a standard Chef
contract and microwave extensions, the portable suite owns the standard part
and the managed suite owns the extension.

### First milestone

1. Implement the library crate, runner script and docs
   (`docs/conformance.md`, test matrix in `AGENTS.md` / `docs/index.md`).
2. Add one managed pilot suite for MCP (auth, initialize, tools/list, a write
   call with restart/secret flow) and one portable pilot suite that proves
   seeding and signed requests against an external Chef-compatible target
   (org, client, user, one object lifecycle).
3. Run the portable pilot against microwave itself and document how to point
   it at another implementation.
4. Add further managed suites per extension domain in separate changes; the
   existing in-process tests stay until a domain's black-box coverage makes a
   test redundant.

## Open points for the builder

- Exact helper method names and assertion ergonomics are the builder's call;
  the types and boundary above are fixed.
- Whether to offer a prebuilt standalone runner binary for non-Rust users is
  deferred until external usage shows the need; the library API is the stable
  base either way.
- CI artifact upload for conformance failures can be added once the suite has
  enough tests to make it useful; no workflow change is required for the
  first milestone.
