# Crate map

The workspace is split by responsibility, not by technical layer alone. A crate
may only depend on the crates below it in this map; the API crate is the top of
the library stack, and only the binaries and operator tools depend on it.

```text
config   crypto   metrics   store   store-postgres   objectstore
   \       |        |        |            |              /
    +------+--------+--------+------------+-------------+
                         |
             api-types   limits   search   mail
                    \       |        |       /
                     +------+--------+------+
                            |
                      authz  depsolver  tls  oauth  otel
                            \       |      |     |    /
                             +------+------+-----+---+
                                        |
                                 microwave-api
                                 /      |       \
                            server     ctl    migrate
```

## Core and storage

| Crate | Responsibility | Key modules | Main tests |
|---|---|---|---|
| `microwave-config` | TOML/env configuration, validation and tenant maps. | `config.rs`, `tenant_map.rs` | `tests/config_test.rs`, `tests/tenant_map_test.rs` |
| `microwave-crypto` | X-Ops signing, key generation, password hashes. | `auth.rs`, `signature.rs`, `password.rs` | `tests/canonical_test.rs`, `tests/keygen_test.rs`, `tests/fingerprint_test.rs` |
| `microwave-store` | Backend-neutral metadata contract and the SQLite backend. | `backend.rs`, `sqlite.rs`, `migrations/` | `tests/dual_backend.rs`, `tests/backend_contract.rs` |
| `microwave-store-postgres` | PostgreSQL implementation of the same contract. | `store.rs`, `identity.rs`, `authz.rs`, `migration.rs` | `tests/postgres_integration.rs`, `tests/postgres_migration_test.rs` |
| `microwave-authz` | Authorization graph, default org ACL policy and group rules. | `org.rs`, ACL helpers | `tests/org_test.rs`, `tests/acl_test.rs` |
| `microwave-objectstore` | Local, S3 and Garage blob backends, routing and probes. | `lib.rs`, `s3.rs`, `routing.rs`, `probe.rs` | `tests/local_store.rs`, `tests/s3_mock.rs`, `tests/routing_store.rs` |

## Search, limits and shared API types

| Crate | Responsibility | Key modules | Main tests |
|---|---|---|---|
| `microwave-search` | Query grammar, document expansion, embedded/OpenSearch backends and reindex. | `query.rs`, `index.rs`, `opensearch.rs`, `reindex.rs` | crate unit tests; `microwave-api` search and reindex suites |
| `microwave-limits` | Process-local admission, source, org and principal limits. | `bucket.rs`, `source.rs` | crate unit tests; `limits_test`, `http_hardening_test` |
| `microwave-api-types` | `ApiError`, `AuthContext`, `ApiVersion` and pure cookbook helpers shared by the API stack. | `error.rs`, `auth.rs`, `cookbook.rs` | crate unit tests; API error-contract tests |
| `microwave-mail` | Bounded asynchronous SMTP dispatch and message rendering. | `dispatcher.rs`, `smtp.rs` | `tests/dispatcher_test.rs`, `tests/smtp_test.rs` |
| `microwave-metrics` | Metric registry used by the middleware, health probes and search. | `registry.rs`, `route.rs` | crate unit tests |
| `microwave-otel` | OTLP export and process gauges. | `gauges.rs`, `recorder.rs` | `tests/export_test.rs` |
| `microwave-depsolver` | Cookbook version parsing, constraints and backtracking solver. | `version.rs`, `solver.rs` | `tests/depsolver.rs`; API depsolver suite |
| `microwave-tls` | Certificate loading and the TLS listener inputs. | `lib.rs` | crate unit tests |
| `microwave-oauth` | `/id` OAuth2, profile, password reset and application pages. | `lib.rs`, `profile.rs`, `password_reset.rs`, `v1.rs` | API OAuth and session suites |

## API and tools

| Crate | Responsibility | Key modules | Main tests |
|---|---|---|---|
| `microwave-api` | Routers, middleware, `AppState`, domain handlers and compatibility surfaces. | `lib.rs`, `state.rs`, `middleware.rs`, `mcp_api.rs` | `tests/http_parity_test.rs`, `tests/mcp_test.rs`, 69 integration suites |
| `microwave-mcp` | MCP tool definitions, auth, context and the rmcp service factory. | `tools.rs`, `auth.rs`, `context.rs`, `server.rs` | crate unit tests; `mcp_test` |
| `microwave-migrate` | Snapshot format, archive/knife importers, goiardi/from-api crawlers. | `lib.rs`, `archive.rs`, `knife_backup.rs`, `from_api.rs`, `goiardi.rs` | `tests/roundtrip_test.rs`, `tests/knife_backup_test.rs`, `tests/from_api_test.rs` |
| `microwave-ctl` | Operator command implementations and the `chef-server-ctl` surface. | `commands.rs`, `backup.rs`, `diagnostics.rs`, `cli.rs` | `tests/*` plus the binary CLI suite |
| `microwave-load` | Fixture generation and converge load simulation. | `fixture.rs`, `retry.rs` | `tests/seed_into_store.rs` |

## Binaries

| Binary | Package | Role |
|---|---|---|
| `microwave-server` | `microwave-server` | Loads configuration, bootstraps storage, runs the listener and background workers. |
| `microwave-ctl` / `chef-server-ctl` | `microwave-ctl-bin` | Operator CLI. |
| `microwave-migrate` | `microwave-migrate-bin` | Snapshot and legacy migration CLI. |
| `microwave-load` | `microwave-load-bin` | Load-test CLI. |

## Documentation convention

- Every crate has a `//!` header in `lib.rs` describing its boundary.
- `Cargo.toml` carries a one-line `description` for `cargo metadata` and editors.
- Operator and architecture detail lives in this `docs/` tree, not in
  per-crate READMEs. The two exceptions, `microwave-migrate` and
  `microwave-store-postgres`, exist because their command and schema detail is
  too long for rustdoc and is not part of the operator guides.
- Run `cargo doc --workspace --no-deps` for the generated API documentation.
