# `from-api` migration crawl fixes

[FIXME.md](../../../FIXME.md) records four gaps found while migrating a live
Cinc Server 15.10.12 to Microwave 0.7.2. The server and the knife importer are
fine; every gap is in the `microwave-migrate from-api` crawler.

## Problem

The lab crawl produced `containers: 0`, `cookbook_versions: 0`, `checksums: 0`
and `org_user_associations: 0`. After import, `knife node list`,
`client list` and `cookbook list` fail: the API resolves a container row for
every list and create call, so a container missing from the snapshot is a 404,
not just a missing ACL. Nodes cannot fetch cookbooks because no version,
checksum or blob rows exist. Users are not members of the organization. The
crawler also cannot talk to the lab server at all because its self-signed leaf
certificate has `basicConstraints: CA:TRUE`, which rustls-webpki rejects as an
end-entity certificate.

Workspace fixtures hid three of the four defects: they used unwrapped cookbook
bodies, name→URL org-user maps, and no container collection.

## Goals

- A `from-api` snapshot imported into a fresh target serves `knife node list`,
  `client list`, `cookbook list` and cookbook file downloads.
- Organization users become organization members through the snapshot.
- Cookbook versions, file checksums and `--bookshelf-dir` blobs survive the
  crawl.
- A legacy server with a CA:TRUE self-signed leaf can be crawled with an
  explicit opt-in; strict verification stays the default.
- Repeated crawls stay deterministic and idempotent.

## Non-goals

- Nothing in the server API, store schema or snapshot format changes.
- The knife importer is not touched.
- Containers are never recreated through `POST /containers` after import: that
  mints new authz ids and leaves the imported ACLs dangling.
- Password hashes, the user `admin` flag, cookbook artifacts, sandboxes,
  OAuth applications and search indexes remain out of scope; they are legacy
  API limitations or separate slices.
- Importing a crawl over an existing organization is not repaired. The
  supported cutover target is a fresh store.

## Approaches considered

### Containers

1. **Recreate the twelve defaults with `POST /containers` after import.**
   Rejected: the server assigns fresh authz ids, so every imported container
   ACL would point at an authz id that no longer exists.
2. **Hardcode the twelve defaults in the snapshot.**
   Rejected: custom containers and their ACLs would be lost, and the ACLs are
   the whole point.
3. **Crawl the organization's container collection and its ACLs, then ensure
   the twelve canonical names exist.** Chosen: it preserves the source authz
   ids through deterministic derivation, and the fallback keeps a trimmed or
   older source from reproducing the 404. `goiardi` already emits the same
   rows with the same `synthetic_id` scopes.

### Single-key envelopes

1. **Special-case the org-users shape in `crawl_org_users`.**
   Rejected: the same envelope pattern appears in the single-cookbook response
   and can appear in other collections; a special case duplicates parsing.
2. **Unwrap a single-key object in the shared collection parser (and in
   `cookbook_versions`).** Chosen: one rule, covered by unit tests, and the
   existing name→URL, array and paginated shapes keep working.

### TLS

1. **Switch to a client with OpenSSL-compatible verification.**
   Rejected: new runtime dependency, different platform behaviour, large
   change for one migration flag.
2. **Shell out to `curl`/`knife`.**
   Rejected: loses signature handling and error reporting.
3. **Use ureq's TLS configuration with a private root bundle and an explicit
   verification-off switch.** Chosen: ureq 3.5 is already the transport and
   exposes `RootCerts::new_with_certs` and `disable_verification`.

## Behavior

### Containers

`crawl_containers(org)` reads `/organizations/<org>/containers`. The list may
be a name→URL map or an array; each entry is fetched when it carries a URL,
otherwise the inline object is used. The name comes from `containername`, then
`name`, then the list key/URL tail.

For each unique name the crawler emits:

- `authz_entities(authz_id, "container", org_id)` with
  `authz_id = synthetic_id("authz:container:<org>:<name>")`;
- `containers(id, org_id, authz_id, name, ...)` with
  `id = synthetic_id("container:<org>:<name>")`;
- a queued `/organizations/<org>/containers/<name>/_acl` request, applied with
  the existing ACL machinery.

After the source list, any of `microwave_authz::DEFAULT_CONTAINERS` not already
seen is added as a row with the same deterministic ids but without an ACL
request, so a source that cannot list containers still yields a target whose
container lookups succeed. The canonical list is the shared constant, not a
second copy.

Container crawling runs with the other per-organization collections. The
container ACL actors and groups resolve after the whole crawl, like every other
pending ACL.

### Cookbook versions

`cookbook_versions(value)` unwraps a single-key object when the outer object
has neither `versions` nor `version` and the inner object has one of them. It
then applies the existing array / `versions`-map / single-version logic. The
single-cookbook endpoint's real shape
`{"users": {"url": ..., "versions": [...]}}` therefore yields the version list
instead of nothing. The collection name (from the list key) remains the
cookbook name.

No other cookbook parsing changes: version bodies, metadata, `cookbook_files`,
checksums, and blob staging keep their current behaviour. Blob download remains
opt-in through `--bookshelf-dir`.

### Organization users

`map_entry_for_object` recurses once into a single-key object whose value is an
object when the outer object has no name-like field. The inner entry supplies
the name (`username` for `{"user": {"username": "alice"}}`) and its own URL, if
any. The rule is generic and covers `user`, `client`, `group`, `node`, and
similar envelopes.

`crawl_org_users` itself is unchanged: it still creates an association only for
users present in the global user crawl.

### TLS controls

`FromApiOptions` gains:

- `ca_file: Option<PathBuf>` — PEM bundle whose certificates become the only
  trust anchors for this crawl;
- `insecure: bool` — disable certificate-chain and hostname verification.

`Fetcher::new` takes a small `TlsOptions` value. The fetcher names ureq's
`RootCerts::PlatformVerifier` explicitly, so a normal private CA installed in
the system trust store verifies as before; strict verification remains the
default. `--ca-file` replaces the platform roots for this crawl, reads and
parses the bundle eagerly; an unreadable file, malformed PEM, or a bundle with
no certificate fails before the first request with a message naming the path.
A CA:TRUE leaf still fails with `--ca-file` because webpki rejects it as an end
entity; `--insecure` is the documented escape hatch for that legacy shape.

The CLI exposes `--ca-file PATH` and `--insecure`, mutually exclusive. The
default is strict. `--insecure` prints one warning line to stderr before the
crawl and never affects `from-goiardi`.

## Constraints

- Deterministic ids: repeated crawls of the same source produce the same
  snapshot; a second import of an unchanged snapshot is idempotent.
- No new runtime dependency. TLS test dependencies (`axum-server`, `rcgen`,
  `rustls`) are dev-dependencies only.
- No fixed sleeps in tests.
- Every fix has a regression test that uses the real legacy response shape.

## Placement

- `crates/microwave-migrate/src/from_api.rs` — options, `crawl_containers`,
  `crawl_org`, `cookbook_versions`, unit tests for the parser helpers.
- `crates/microwave-migrate/src/crawl.rs` — `TlsOptions`, `Fetcher::new`,
  envelope handling in `map_entry_for_object`, parser unit tests.
- `crates/microwave-migrate/src/goiardi.rs` — pass `TlsOptions::default()`.
- `bin/microwave-migrate/src/main.rs` — `--ca-file`, `--insecure`, warning.
- `crates/microwave-migrate/tests/from_api_test.rs` — integration fixtures and
  TLS loopback tests.
- `bin/microwave-migrate/tests/cli_test.rs` — help coverage.
- `crates/microwave-migrate/README.md`, `docs/deployment.md` — crawled
  collections and TLS flags.

## Tests

- Containers: a fixture with the twelve containers and one container ACL
  produces twelve rows; the ACL targets the `clients` container authz id and
  resolves for the crawled user. After import `list_containers` returns
  twelve, `find_acl_target(..., "containers", "clients")` resolves, the user
  passes `check_permission(Read)` on the container, and creating a node
  succeeds (proving the container row is usable).
- Containers, fallback: a source whose container collection is a 404 still
  yields the twelve canonical rows.
- Cookbooks: the detail fixture uses the single-key wrapper; versions,
  checksums and `--bookshelf-dir` blobs are present.
- Cookbooks, parser: a unit test unwraps the wrapper and keeps array and map
  `versions` shapes working.
- Org users: the array envelope fixture yields the expected association count;
  after import `is_user_in_org` is true. A parser unit test covers the envelope
  and URL inheritance.
- TLS: a loopback server with a CA:TRUE self-signed leaf fails strict mode with
  a certificate error and succeeds with `insecure`; a non-CA leaf signed by a
  private CA fails strict and succeeds with `ca_file`; a bundle without a
  certificate fails with a clear message.
- CLI: `from-api --help` lists both new flags.

## Known limitations

- `--ca-file` cannot make a CA:TRUE leaf verify; use `--insecure` for that
  legacy shape.
- Container ACLs exist only for containers the source lists; the canonical
  fallback rows have no ACLs.
- Importing a crawl into a target that already created the same organization
  conflicts on `(org_id, name)`; start from an empty target.
