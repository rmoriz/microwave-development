# Conformance harness

The black-box conformance harness lives in
[`crates/microwave-conformance`](../crates/microwave-conformance). It drives a
server through public interfaces only: signed Chef HTTP requests, the MCP HTTP
transport, `microwave-ctl`, generated configuration files and real process
start, restart and stop. It complements the other test layers rather than
replacing them:

| Layer | Focus | Limits |
| --- | --- | --- |
| `oc-chef-pedant` via [`scripts/run-pedant.sh`](../scripts/run-pedant.sh) | Upstream Chef API compatibility | Ruby/Bundler, no Microwave extension coverage |
| `crates/microwave-api/tests` | In-process handler and middleware behavior | No binary, config file, process lifecycle, CLI or sockets |
| `crates/microwave-conformance` | Binary, config, CLI, MCP, sinks and real sockets | A work in progress: pilot suites now, more domains in later changes |

The harness has two target modes. **Managed** mode starts and controls a local
`microwave-server` with a generated config, a fresh data directory and a
private loopback port per run. **External** mode connects to an already running
Chef-compatible server with standard superuser credentials and never starts,
stops or reconfigures it.

## Managed quickstart

Use the runner script from the repository root:

```sh
scripts/run-conformance.sh
```

With no arguments it builds `microwave-server` and `microwave-ctl` (unless
`MW_SKIP_BUILD=1`), creates an artifact root, exports the binary paths and
artifact root, and runs every managed and portable tag. It prints one
`PASS`/`FAIL` row per tag and exits non-zero if any tag failed.

Run specific tags:

```sh
scripts/run-conformance.sh harness
scripts/run-conformance.sh mcp
scripts/run-conformance.sh smoke
scripts/run-conformance.sh harness smoke
```

Reuse existing `target/debug` binaries without rebuilding:

```sh
MW_SKIP_BUILD=1 scripts/run-conformance.sh mcp
```

List the tags valid for the current mode:

```sh
scripts/run-conformance.sh --list
```

An unknown tag exits `2` and prints the valid list. An unlisted
`tests/portable_*.rs` or `tests/managed_*.rs` file fails the same way before
anything is built or run.

Managed-mode environment variables:

- `MW_SKIP_BUILD=1` skips the `cargo build --locked --bin microwave-server
  --bin microwave-ctl` step.
- `MW_SERVER_BIN` and `MW_CTL_BIN` override the binary paths (default:
  `target/debug/microwave-server` and `target/debug/microwave-ctl`).
- `MW_CONFORMANCE_ARTIFACTS` sets the artifact root; otherwise the runner
  creates a temporary directory with `mktemp` under `TMPDIR` (or `/tmp`).
- `MW_CONFORMANCE_KEEP=1` keeps run artifacts even when a test passes.

Direct `cargo test -p microwave-conformance` also works in managed mode once
the binaries are built; it looks in `target/debug` unless `MW_SERVER_BIN` and
`MW_CTL_BIN` are set and stores run directories under `target/conformance`.

## External target

External mode points the portable suites at another Chef-compatible server, for
example Chef Server, Cinc Server or a private Chef deployment:

```sh
MW_CONFORMANCE_TARGET=external \
MW_CONFORMANCE_URL=https://chef.example.test \
MW_CONFORMANCE_SUPERUSER_NAME=pivotal \
MW_CONFORMANCE_SUPERUSER_KEY_PATH=/path/to/pivotal.pem \
scripts/run-conformance.sh smoke
```

Environment variables read by external mode:

- `MW_CONFORMANCE_TARGET=external` selects external mode.
- `MW_CONFORMANCE_URL` is the required base URL.
- `MW_CONFORMANCE_SUPERUSER_NAME` defaults to `pivotal`.
- `MW_CONFORMANCE_SUPERUSER_KEY` holds the PEM contents, or
  `MW_CONFORMANCE_SUPERUSER_KEY_PATH` names a file containing it. One of the
  two is required.
- `MW_CONFORMANCE_CHEF_VERSION` sets the `X-Chef-Version` header (default
  `18.10.17`).
- `MW_CONFORMANCE_SIGN_VERSION` sets the signing version: `1.0`, `1.1` or
  `1.3` (default `1.3`).
- `MW_CONFORMANCE_API_VERSION` sets the API version header (default `0`).

Point the portable suite at the external server with only those variables; the
runner does not build or start anything in external mode. With no tags the
runner runs every portable tag, and `--list` prints only the portable tags.

Use a disposable test server with superuser credentials that may create
organizations. The suites create organizations with per-run random names, along
with clients, users and data bags, and do not delete those objects afterwards
(including after failures). Expect leftover test data on the target and delete
it yourself or discard the server when you are done. Only portable tags are
accepted in external mode; a managed tag is rejected with exit `2`:

```sh
MW_CONFORMANCE_TARGET=external scripts/run-conformance.sh mcp
# error: tag 'mcp' is managed-only; ... only portable tags are allowed: smoke
```

Never point managed tags at a shared server. They start a local
`microwave-server`, edit its generated config and invoke `microwave-ctl`.

## Adding a suite

A suite is one integration-test file per tag, so each domain is its own cargo
test target:

- `tests/portable_<tag>.rs` for suites that must run against any
  Chef-compatible server. Add `<tag>` to `PORTABLE_TAGS` in
  [`scripts/run-conformance.sh`](../scripts/run-conformance.sh).
- `tests/managed_<tag>.rs` for Microwave-specific suites. Add `<tag>` to
  `MANAGED_TAGS` in the same script.

The runner checks every `tests/portable_*.rs` and `tests/managed_*.rs` file
against those lists before running anything, and also checks that every listed
tag has a file, so a new suite cannot silently be skipped or run in the wrong
mode.

Portable suites follow the `World` API only (`World::from_env()` or
`World::connect`, signed clients, seeding and assertions). In external mode
`World::from_env()` connects from the `MW_CONFORMANCE_*` variables; in managed
mode it owns a hidden private server with the default config for the duration
of the test. Portable suite rules:

- use only standard Chef Server HTTP endpoints, headers and response contracts;
- make no assumptions about Microwave configuration keys, log wording, data
  directories, binary names or the CLI;
- give every test organization a unique name (`unique_name`); created
  organizations, clients, users and data bags are not deleted by the harness,
  so reruns need a disposable server or manual cleanup;
- expect behavior any Chef-compatible server should implement;
- do not use `ManagedServer`, `Ctl`, sinks or config editing, and do not import
  `microwave-api`, `microwave-config`, `microwave-store` or `microwave-mcp`
  (`microwave-crypto` is allowed for request signing).

Managed suites use `ManagedServer` to start, restart and configure a local
server, reach its `World` through `server.world()`, and exercise the CLI and
sinks where needed. Reserve managed suites for Microwave extensions and
capabilities that need process control: MCP, quotas and limits, the
server-admin API, mail and password reset, action notifications, session
cookies, cookbook scanning, metrics, data-collector forwarding configuration,
`microwave-ctl`, backup/TLS and custom configuration keys. When a feature has
both a standard Chef contract and Microwave extensions, put the standard part
in a portable suite and the extension in a managed suite.

Both kinds of tests are ordinary `#[tokio::test(flavor = "multi_thread")]`
integration tests. `MW_CONFORMANCE_TARGET` is exported by the runner; in
managed mode `MW_SERVER_BIN` and `MW_CTL_BIN` are exported too.

GitHub CI runs `scripts/run-conformance.sh` in the `conformance` job of
`ci.yml` for Rust changes. The tag-triggered `release.yml` runs the same
harness in its `conformance` job before `build` starts, so archives, `.deb`
packages, container images and the published release are gated on the
conformance suite passing. Failure artifacts from both jobs are uploaded as
`conformance-artifacts`.

## Artifacts and debugging

Each managed server run and each external `World` (from `World::connect` or
external-mode `World::from_env`) gets its own run directory under the artifact
root (the runner prints the root; direct `cargo test` uses
`target/conformance`). Managed run directories contain:

- `http.jsonl` — the redacted HTTP trace: method, path, status, duration and
  truncated bodies. Signing headers and password fields are redacted, and
  private keys are never written to the trace.
- `server.log` — combined standard output and error of the managed
  `microwave-server` process, including restarts.
- `microwave.toml` — the generated configuration, including any test
  overrides.
- `data/` — the server data directory, including `pivotal.pem` and the SQLite
  database.
- `keys/` — private keys of seeded actors, written with mode `0600`.

External world run directories contain `http.jsonl` and the `keys/` written by
seeding; they have no server process, config, data directory or `server.log`.
A failed `ManagedServer::start` or `restart`, including a failure to initialize
the `World` after the server became ready, always retains its run directory and
reports its path and the tail of `server.log` in the returned error.

A managed server is killed and reaped when the test handle is dropped. On a
panic or when `MW_CONFORMANCE_KEEP=1` is set, the run directory of a managed
world or an external `World` is kept and its path is printed; a successful run
removes it unless retention was requested. The runner prints the artifact root
at the end of every run, and calls it out when a tag failed.

Direct `cargo test` runs without the runner use the same artifact behavior
under `target/conformance`. Set `MW_CONFORMANCE_ARTIFACTS` to choose a
different root, and `MW_CONFORMANCE_KEEP=1` to retain passing runs for
inspection.

## First milestone and limitations

The first milestone provides the harness library, the two target modes, the
runner script and the pilot suites: `managed_harness`, `managed_mcp`,
`managed_converge_stream` and `portable_smoke`. Further managed suites per
extension domain follow in separate changes; the existing in-process tests and
pedant stay in place.

The converge stream suite uses `Client::get_stream` and
`Client::get_stream_with_headers` for a signed long-lived SSE `GET` and reads
the response incrementally with `reqwest::Response::chunk`; the other client
methods buffer the full response body.

The runner does not provision PostgreSQL, OpenSearch or object stores. The
config builder accepts arbitrary TOML overrides, so a test or a later runner
profile can point a managed server at externally running services. Portable
tests in managed mode start a private server per test for isolation; sharing
one server per suite is a possible later optimization. There is no scenario
DSL and no standalone prebuilt runner binary in the first milestone.
