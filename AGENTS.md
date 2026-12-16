# Working in this repository

## Layout

- `crates/`, `bin/`: the Rust workspace (server, API, store backends, CLI).
  The API stack is split into `microwave-api-types` (shared errors, auth
  context and stateless helpers), `microwave-search` (query, indexing and
  backends), `microwave-limits` (the limiter engine) and `microwave-mcp`
  (tools and rmcp service); `microwave-api` keeps routers, middleware,
  `AppState`, actions, health and the domain handlers.
- `crates/microwave-api/assets/`: the landing page, the favicon and the fonts.
  Embedded into the binary and shared with the homepage and the docs site;
  verified by `cargo test --workspace`.
- `website/homepage`: the static Astro marketing site for `microwave.io`.
- `docker/`: the pinned collector and Prometheus configs behind the root
  compose `observability` profile.
- `docs/`: operator and contributor documentation. `docs/mcp.md` is the guide
  the homepage links to. `docs/crates.md` is the crate map.
- `docs/superpowers/`: specs and implementation plans.

## Which tests to run

Run the suite for the area you touched, not the whole workspace by default.

| Change | Verify with |
|---|---|
| `website/**` only | `cd website/homepage && npm test` |
| `website/docs/**` | `cd website/docs && npm run build` |
| `website/**` and `docs/mcp.md` | the same; the content test asserts guide facts |
| `docs/mcp.md` only | the same; it checks the guide file |
| `crates/**`, `bin/**`, `Cargo.toml` | `cargo test --workspace` |
| `crates/microwave-conformance/**` | `scripts/run-conformance.sh harness` (or the full tag list; see `docs/conformance.md`) |
| a moved `crates/**` path, `docs/claims.toml`, or `TODO.md` provenance | `python3 scripts/check-claims.py` |
| `packaging/**`, `scripts/*deb*` | `scripts/build-deb.sh && scripts/test-deb.sh` |
| `cookbooks/**` | `cd cookbooks/microwave && bundle exec rspec`, then `bundle exec rake kitchen:all_in_one`, `kitchen:split` and `kitchen:disable` for resource, recipe or fixture changes |
| Rust + website together | both |

`npm test` runs `astro check`, the built-HTML content tests, and Playwright
with axe. A website-only commit does not need `cargo test`.

CI is path-filtered: documentation changes only run the `claims` and `docs`
jobs, homepage changes only `claims` and `homepage`, and the Rust jobs
(`fmt`, `clippy`, `test`, `pedant`, `postgres`) only run when code changes.
`cookbooks/**`, `docs/**` and `website/**` alone never build Rust — a new
`cargo` job needs `if: needs.changes.outputs.rust == 'true'` and its paths must
stay out of the `rust` filter; `scripts/tests/test_workflow_gates.py` fails
when either slips. `pedant` gates on the whole workspace, so a Rust change
waits for the strict suites; `pedant.yml` keeps the nightly run as a canary.
Workflow
edits run `claims`, which lints them; `cookbook.yml` also lists itself in its
path filter, so a cookbook workflow edit runs its own `specs` and `kitchen`
jobs on the next push or pull request.

Linux jobs prefer the repository's own runner (ci100) and fall back to a hosted
image while it is offline; `pick-runner.yml` makes that call. `ruby/setup-ruby`
never installs a Ruby on a self-hosted runner, so ci100 has to carry the
versions the workflows ask for — `3.3` for the cookbook, `3.4.12` for `pedant`
— in `$RUNNER_TOOL_CACHE/Ruby/<version>/x64` with the `.complete` marker next to
it. A missing one fails the job at the setup step; the action prints the
`ruby-build` recipe that fills the slot.

`pedant` runs in CI for every Rust change; locally run
`scripts/run-pedant.sh <tag>` for the suites you touched instead of the whole
`strict` set.

The black-box conformance harness has its own runner:
`scripts/run-conformance.sh [TAG ...]` builds the binaries, exports
`MW_SERVER_BIN`/`MW_CTL_BIN` and the artifact root, and summarizes each tag
(see `docs/conformance.md`). `cargo test --workspace` also runs its managed
suites and expects `microwave-server` and `microwave-ctl` to be built; use the
runner when you want explicit binary paths, artifacts or external-mode tag
checks. Adding a `managed_*.rs` or `portable_*.rs` suite requires adding its
tag to the lists in `scripts/run-conformance.sh`.

Run `cargo fmt --all` and `cargo clippy --workspace --all-targets` before
committing Rust. The homepage has no linter beyond `astro check`.

## Website rules

`website/homepage/README.md` is binding. The short version:

- English copy, playful cooking angle, no invented metrics, customers, or
  certifications.
- Keep every factual claim traceable to the repository or `docs/mcp.md`.
- MCP is always `experimental`. Writes are on by default and switched off with
  `writes = false`. Never write `AI-powered` or `built-in AI`.
- The page must stay useful with JavaScript disabled, avoid horizontal
  overflow at 320/375/768/900/1440 px, and keep one `h1` plus a sane heading
  order.
- No runtime requests, client-side framework, or new dependency. The
  self-hosted MCP demo player is the one exception; it loads on click.
- Internal URLs go through `withBase()`; `BASE_PATH` and the docs `baseUrl`
  change together. Pages serves the site under `/microwave-development/`.

## Docs writing

- Prefer `cinc-client` over `chef-client` in prose and examples. Keep
  `chef-client` only where upstream Chef is specifically meant, or where a
  literal command, path or upstream spec name really is `chef-client`.

## Rust notes

- `cargo test` needs no external services for the default suites; Postgres
  tests skip when no database is configured.
- Keep the signed HTTP API and the MCP tools on the same service, validation,
  and ACL paths. MCP is a thin surface over the API, not a second
  implementation.
- MCP tool calls must keep the structured log line: organization, principal,
  tool, duration, result count, outcome, and the target on writes.
- A request with no `X-Chef-Version`, no `X-Cinc-Version` and no `X-Ops-*`
  header (a partial signature counts too) gets the static landing page instead
  of the JSON `400`, but only on a path `location /` owns. The nginx-owned
  paths (`/version`, `/_status`, `/_stats`, `/server_api_version`, `/id*`,
  `/bookshelf/*`, `…/validate`, `…/required_recipe`, `…/data-collector`, `…/mcp`,
  compliance) keep their own answer. The hardening headers
  (`Content-Security-Policy`, `X-Frame-Options`, `X-Content-Type-Options`,
  `X-XSS-Protection`, `Referrer-Policy`) belong to static responses only, never
  to API answers.
  `favicon.svg` is byte-identical on server, homepage and docs; a test compares
  all three files.
- Local builds may run through [kache](https://github.com/kunobi-ninja/kache):
  it configures Cargo for every project on the machine and sits in
  `RUSTC_WRAPPER`; plain `cargo` commands stay the same. Prefix a command with
  `KACHE_DISABLED=1` when it must not touch the cache.

## docker-e2e notes

- `examples/docker-e2e/docker-compose.yml` owns the node images
  (`microwave-e2e-node-debian`, `-ubuntu`, `-fedora`, `-amazon`). Verify node
  image changes with `docker compose build node-debian node-ubuntu
  node-fedora node-amazon` from `examples/docker-e2e/`, not with ad-hoc `docker build`.
- Clean up every check image and container in the same step that created it.
  One-off builds such as the `mw-node-check` / `mw-workstation-check` tags in
  `docs/superpowers/plans/` pile up, shadow the real stack names, and confuse
  later checks. If a throwaway build is unavoidable, tag it obviously, then
  `docker rm -f` its containers and `docker rmi` the image before moving on —
  also when the check passed. Never leave `mw-*` tags or `*check*` containers
  behind.
- `examples/docker-e2e/client/Dockerfile` is shared by all nodes and branches on the
  base image (`apt-get`, `ID=amzn`, `dnf`); a change there affects every node,
  so build all four after touching it.
- `examples/docker-postgres-opensearch-garage` is a copy of that stack with
  external PostgreSQL, OpenSearch and Garage backends. It duplicates the node
  services, `client/`, seed and workstation files; keep shared changes in sync
  and give it its own Compose project name and ports.
- After a base image bump, remove what the bump superseded: the old
  `<distro>:<tag>` tags (`fedora:41` …) and any pulled-but-unpinned images
  such as `amazonlinux:2027`. Only the tags pinned in `docker-compose.yml`
  should remain.

## docker-load notes

- `docker-load/docker-compose.yml` owns the load test stack. Build and tear it
  down through it, never with ad-hoc `docker build`, and always
  `down -v --rmi local`; `run.sh` ends on that, so no container, volume or
  locally built image survives a run.
- The root `docker-compose.yml` `observability` profile (collector, Prometheus)
  is opt-in; the `MW_OTEL__*` entries on `microwave` stay unconditional, so a
  plain `up` without the profile is the fail-open case where the server serves
  and `/_stats` reports the export error.

## cookbook (kitchen) notes

- `cookbooks/microwave/test/fixtures/docker-compose.yml` owns the kitchen
  backend stack. Build and tear it down through that file, never with ad-hoc
  `docker build`; `post_destroy` ends on `down -v --rmi local`, so no container,
  volume or locally built node image survives a suite. The apt cache and the
  captured kitchen logs are the only leftovers, both git-ignored.

## Release notes

- `[workspace.package] version` in `Cargo.toml` and the release tag are
  identical. Bump the version in the same change that is tagged `vX.Y.Z`;
  never let the manifest and the tag diverge.

## Committing

- Work directly on the current branch unless told otherwise.
- One focused commit per change, imperative subject with a scope
  (`feat(website):`, `fix(mcp):`, `docs(mcp):`).
- Commit only after the relevant suite is green.

## Speed

- Move fast and fix forward: merge once it compiles; wait only for checks
  that gate the merge.
- No fixed sleeps to wait on CI: use `gh run watch <id> --exit-status`.
- Never end your turn while still waiting on something.
