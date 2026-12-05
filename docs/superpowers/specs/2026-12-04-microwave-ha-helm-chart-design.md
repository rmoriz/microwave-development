# Microwave Server Helm chart (HA) — design

Date: 2026-12-04
Status: proposed

## Intent

Deliver one Helm chart, `charts/microwave`, that installs a production-shaped
Microwave Server deployment with PostgreSQL, OpenSearch, Garage, an Envoy Gateway edge,
and a backup plane (Velero plus a dedicated non-HA Garage), with every
application tier able to lose a replica. The chart is the Kubernetes counterpart
to `examples/docker-postgres-opensearch-garage` and follows the topology in
`docs/deployment.md` §9.

The request came with three decisions already made:

1. Backends provisioned operator-style (CloudNativePG) rather than hand-rolled
   PostgreSQL clustering.
2. Envoy Gateway + Gateway API as the edge, not an Ingress controller.
3. Velero does not need to be HA; backups land in a **second, non-HA Garage**.

## Goals

- One `helm install` produces a working stack: 3 Microwave replicas, CNPG
  PostgreSQL (3 instances), OpenSearch (3 nodes), source Garage (3 nodes),
  Envoy Gateway (Gateway API; two proxy replicas), backup Garage (1 node), Velero (1 server), backup CRs.
- The `pivotal` superuser's key and password are identical on every replica,
  created once, reconciled into the metadata store, and rotatable.
- Every stateful component has a restore path that is documented and wired:
  PostgreSQL PITR, cookbook blobs copied off the source Garage, OpenSearch
  rebuilt from PostgreSQL, cluster manifests restored by Velero.
- Values can disable locally provisioned backends and point at external
  PostgreSQL / OpenSearch / S3 instead (`external.*` switches).
- The chart renders and lints in CI without a live cluster.

## Non-goals

- Installing an Ingress controller, cert-manager, the CNPG operator by hand, or
  any other cluster-wide prerequisite beyond the declared chart dependencies.
- Velero HA, cross-cluster Garage replication, multi-region failover.
- LDAP/AD, FIPS, SMTP beyond what `docs/deployment.md` already supports.
- Multi-tenant object-store buckets (`object_store.organizations`); the chart
  sets one bucket per installation.
- Upstream Chef Server migration. `microwave-migrate` remains an operator step.
- A chart for the Cinc Console / WebUI. The Gateway only routes the Microwave
  API and the Garage S3 endpoint.

## Anti-goals

- Silently generating a different `pivotal` key per pod, or per Helm render.
- Claiming Velero alone makes PostgreSQL or OpenSearch recoverable.
- Making the chart depend on the internet at pod start (no `apk add`, no
  `curl | sh` init containers).
- Requiring a specific Ingress class, CNI, or storage provisioner without a
  documented value to change it.

## Constraints found in the code and docs

These are facts the design must respect; each was verified in the repository.

| # | Constraint | Source |
|---|---|---|
| C1 | Multi-replica Microwave is **experimental HA**: several replicas may share one PostgreSQL; no sticky sessions; schema migration is serialized with an advisory lock; not load-validated. | `docs/deployment.md` §9, lines 1395–1480 |
| C2 | The superuser key path is fixed at `<paths.data_dir>/<auth.superuser_name>.pem`; the password at `<...>.password`. There is no config key for either path. | `bin/microwave-server/src/bootstrap.rs:47,84`; no matching field in `crates/microwave-config/src/config.rs` |
| C3 | On start, the server registers a superuser key **only while the account has no keys**, and never rewrites an existing account's password. A replica that lost the key-registration race logs a warning and keeps a private key that does not match the registered public key. | `bin/microwave-server/src/bootstrap.rs:34–113` |
| C4 | The CLI has the primitives needed to reconcile: `user-create --public-key-path`, `user-edit --input` (JSON with optional `password`), `add-user-key --public-key-path`, `list-user-keys`, `delete-user-key`. `user-create` prints a generated key only; nothing prints a public key derived from a private key. | `crates/microwave-ctl/src/cli.rs:60–220,488`; `crates/microwave-ctl/src/admin.rs:31–44` |
| C5 | PEM parsing accepts both PKCS#1 (`BEGIN RSA PRIVATE KEY`) and PKCS#8 (`BEGIN PRIVATE KEY`), and both public-key encodings. Helm's Sprig `genPrivateKey "rsa"` output is therefore accepted. | `crates/microwave-crypto/src/signature.rs:126–150` |
| C6 | The S3 endpoint is embedded in presigned `/bookshelf` URLs handed to clients, so the source Garage must be reachable at a client-facing TLS name whose certificate covers that name. | `docs/deployment.md` §8 and `docker-compose.ha.yml` header |
| C7 | API URLs are built from `Host` / `X-Forwarded-Host` / `X-Forwarded-Proto`, and only peers in `server.trusted_proxies` may set the forwarded headers. | `docs/deployment.md` lines 1465–1477, config table line 134 |
| C8 | `search` has only `backend`, `url`, `timeout_ms`, `strict_result_acls`: no basic auth, bearer token, or CA path. OpenSearch must therefore be reachable over plain HTTP inside the cluster with the security plugin disabled (or the server needs a code change first). | `crates/microwave-config/src/config.rs:1080–1096` |
| C9 | OpenSearch is a derived index: `microwave-ctl reindex [--org X] [--purge]` rebuilds it from the metadata store. Snapshots are an optimisation, not the source of truth. | `crates/microwave-ctl/src/cli.rs:293–310` |
| C10 | The image runs as UID/GID `10001`, uses `/var/lib/microwave` as data dir, `/etc/microwave/microwave.toml` as config, and probes `/_status` (liveness only; it checks upstreams but is safe to use for readiness as well). | `Dockerfile`; `docs/deployment.md` §4 and §12 |
| C11 | Garage's official image is shell-less, so Kubernetes bootstrap must use the admin API (port 3903, bearer `admin_token`) or a rendering sidecar. The compose bootstrap relies on sharing the node's network namespace, which does not exist in Kubernetes. | `packaging/garage-bootstrap.sh`; `packaging/garage.toml` |
| C12 | `database.pool_size` is per process; the sum over all server and Job processes must stay below PostgreSQL `max_connections`. | `docs/deployment.md` config table line 161 |

## Approaches considered

**Backend provisioning**

- **A — Operator-based (chosen):** CloudNativePG for PostgreSQL, the official
  OpenSearch chart, the official Garage chart (installed twice: source and
  backup) plus a bootstrap Job for the layout, buckets and keys. Least custom
  critical code; CNPG gives real failover, fencing, PITR and a documented Velero
  integration.
- **B — Fully templated, no CRDs:** Patroni on a StatefulSet using the
  Kubernetes API as DCS, plus in-chart OpenSearch. Avoids CRDs and operators,
  but makes us the maintainers of the failover path and roughly doubles the
  template surface.
- **C — Microwave only, external managed backends:** smallest chart, best
  durability, but does not satisfy "the chart deploys PostgreSQL, OpenSearch,
  Garage". Kept as a values mode (`external.*`) rather than the default.

**Edge proxy**

- **Envoy Gateway + Gateway API (chosen):** the chart installs Envoy Gateway
  (`gateway-helm`) or uses an existing controller, then renders a `Gateway`
  with API/S3 listeners, two `HTTPRoute`s and an `EnvoyProxy` with two proxy
  replicas. TLS Secrets are reloaded by Envoy Gateway's SDS; `Host` is
  preserved for S3 SigV4; large uploads stream. It is heavier than a bundled
  Caddyfile but removes the certificate-reload gap and is the standard
  Gateway API path.
- **Bundled Caddy:** one Caddyfile and two replicas; simplest and self-contained,
  but file-based certificates are not hot-reloaded and the S3 proxy needs a
  custom body limit. Rejected after the Gateway API decision.
- **Ingress resources for an existing ingress-nginx:** controller-specific S3
  annotations (body size, buffering) and an undeclared controller prerequisite.
  Not chosen.

**Backup plane**

- **Velero + per-component native backups (chosen):** Velero owns Kubernetes
  objects and non-database volumes; CNPG/Barman owns PostgreSQL; OpenSearch is
  rebuilt by reindex; source Garage is copied with `rclone` into the backup
  Garage.
- **Velero only:** simpler, but a filesystem copy of three live PostgreSQL and
  OpenSearch nodes is not a recovery plan.
- **Native backups only:** correct for data, loses the manifests and Secrets.

## Topology

```text
                    clients (chef-client, knife, cinc-console)
                                   │  HTTPS
                                   ▼
                        ┌─────────────────────┐
                        │ Envoy Gateway       │  api.example.com
                        │ (Gateway API)       │  s3.example.com (path-style)
                        └─────────┬───────────┘
                     ┌────────────┴─────────────┐
                     ▼                          ▼
        ┌──────────────────────┐      ┌──────────────────────┐
        │ Microwave ×3         │      │ Garage source ×3     │
        │ Deployment, no PVC   │      │ RF=3, one zone/pod   │
        └───┬────────┬─────────┘      └──────────┬───────────┘
            │        │                           │ rclone (CronJob)
            │        └──────────────┐            ▼
            │                       │      ┌──────────────────────┐
            ▼                       ▼      │ Garage backup ×1     │
   ┌─────────────────┐   ┌────────────────┐│ RF=1, own PVC        │
   │ PostgreSQL ×3   │   │ OpenSearch ×3  ││ velero/cnpg/         │
   │ CNPG, RW + RO   │   │ security off   ││ opensearch/garage    │
   └─────────────────┘   └────────────────┘└──────────┬───────────┘
            │ Barman WAL + base backups                │
            └──────────────────────────────────────────┘
                                   ▲
                                   │ BSL + VolumeSnapshot/kopia
                            ┌──────┴──────┐
                            │ Velero ×1   │
                            └─────────────┘
```

Namespace-scoped objects only, except the CNPG cluster, Garage PVCs and the
Velero resources, which are namespaced too; the operators themselves are
chart dependencies.

## Components

### Microwave Server (Deployment)

- `replicas: 3` (value, default 3), `strategy: RollingUpdate` with
  `maxUnavailable: 0`, `maxSurge: 1`, so a rollout never drops below capacity.
- `podAntiAffinity` preferred across nodes + `topologySpreadConstraints` on
  `kubernetes.io/hostname` (`maxSkew: 1`, `whenUnsatisfiable: ScheduleAnyway`)
  so a single node loss cannot take two replicas.
- `PodDisruptionBudget: minAvailable: 2`.
- Data dir `/var/lib/microwave` is an `emptyDir`: with PostgreSQL + Garage there
  is no node-local state except the pivotal material. WebUI key material is
  materialised from the database by the server.
- `pivotal.pem` and `pivotal.password` are `subPath` mounts from the Secret
  (read-only). `subPath` mounts are intentionally not hot-reloaded; rotation
  ends with a rollout restart (see below).
- Config is a **typed set of values** rendered to TOML by a curated template,
  plus `extraConfig` (a raw TOML string appended last, documented as
  last-one-wins). There is no generic map→TOML renderer: it would be large,
  hard to validate, and would make `values.schema.json` meaningless. Secrets
  arrive through `MW_*` environment variables (`MW_DATABASE__URL`,
  `MW_OBJECT_STORE__*`), never through the ConfigMap.
- `MW_SERVER__TRUSTED_PROXIES` is rendered from `edge.trustedProxyCIDRs`,
  default `10.0.0.0/8,172.16.0.0/12,192.168.0.0/16`. The Microwave port is
  reachable only from the Envoy proxy (NetworkPolicy), so the default does not expose
  header spoofing to the internet, and operators can narrow it.
  `server.public_url` is set to `<scheme>://<edge.hosts.api>` unless overridden.
- Probes: **liveness is an exec probe on `/version`**, never `/_status`, so a
  database or search outage cannot crashloop the whole Deployment. **Readiness
  and startup are exec probes that parse `/_status` and require
  `chef_sql` and `bookshelf` to be `pong`**, ignoring `chef_index`: PostgreSQL
  and the object store are required to serve, while OpenSearch is a derived
  index that can be rebuilt. A search outage degrades search but does not mark
  every replica not-ready.
- Resources, nodeSelector, tolerations, `priorityClassName` exposed as values.

### Credential policy

One switch, `secrets.mode: generate|existing`, covers every credential the chart
owns, for the same reason the pivotal Secret needs it: `lookup` is empty under
`helm template`, so a GitOps render would rotate secrets on every sync and break
the stack silently.

- **generate (default):** each Secret is rendered only when absent, using
  `lookup` plus `randAlphaNum`/`genPrivateKey`, and stays stable across
  `helm upgrade`.
- **existing:** the chart renders no credential Secret. Create
  `microwave-pivotal` and `microwave-garage-credentials` yourself with the keys
  listed in the README. The names are fixed because the Garage subchart values
  cannot be templated; GitOps always uses this mode.
- **PostgreSQL is not chart-owned.** CloudNativePG creates and manages
  `<cluster>-app`; the chart consumes that Secret. No database password is ever
  generated or stored by the chart.
- Garage `rpc_secret`, `admin_token`, every S3 access/secret key, the Velero
  credentials and the pivotal pair follow the switch. Rotating `rpc_secret` is a
  deliberate whole-cluster restart, documented, and never tied to
  `helm upgrade`.
- No credential is ever plaintext in `values.yaml`; values carry Secret names.

`pivotal.mode: inherit|generate|existing` defaults to `inherit` (follow
`secrets.mode`) and exists so a legacy Chef server's pivotal key can be adopted
while the remaining credentials are generated.

### Pivotal bootstrap and sync

The chart supports both `pivotal.mode: generate` and `pivotal.mode: existing`,
with `inherit` (follow `secrets.mode`) as the default. The superuser name is
fixed to `pivotal`: the key file is `<data_dir>/<auth.superuser_name>.pem`, so
the chart fails render when `config.auth.superuser_name` is anything else rather
than mount a file the server would ignore; `extraConfig` must not silently
override `superuser_name`, and the README says so.

**Secret shape** (`microwave-pivotal`):

| Key | Required | Meaning |
|---|---|---|
| `pivotal.pem` | yes | Private key (PEM). PKCS#1 or PKCS#8. |
| `pivotal.password` | yes | Initial/desired superuser password. |
| `pivotal.pub` | optional | Public key. Derived at reconcile time with `openssl` if absent. |

**generate mode.** Helm renders the Secret only when it does not already exist,
using `lookup` plus Sprig `genPrivateKey "rsa"` and `randAlphaNum 32`. This keeps
`helm upgrade` from rotating the key. Because `lookup` returns empty under
`helm template` (ArgoCD, Flux, `--dry-run`), the README states plainly: GitOps
installations must use `existing` mode. A `checksum/password` annotation records
a hash of the password so the reconcile Job can decide whether to rewrite it.

**existing mode.** The operator supplies the Secret before install (from the
legacy Chef server's `pivotal.pem`/`.password`, Vault, External Secrets, or a
`kubectl create secret`). The chart fails render if the secret name is empty.

**Who creates the account.** The server is authoritative on install:
`ensure_superuser` runs before the listener binds and creates `pivotal` from the
mounted files with `pivotal@localhost` and `admin = true`, race-safely across
replicas. The reconcile Job therefore treats "account exists" as success and
never edits the profile. It repairs a deleted account with the same defaults and
reconciles key and password on rotation. There are no `pivotal.email` or
`pivotal.admin` values: with `--wait`, the server wins the install race, so they
would be dead configuration.

**Reconcile Job** (`post-install`, `post-upgrade` hook, plus an optional CronJob
at `pivotal.sync.schedule`):

1. Waits for PostgreSQL to accept connections. The image has no `pg_isready`;
   the first CLI call is retried with backoff for up to N seconds.
2. Ensures the account exists. Absent →
   `user-create pivotal --password "$(cat .../pivotal.password)"
   --public-key-path /tmp/pivotal.pub`, which uses the same
   `pivotal@localhost`/admin defaults as the server. Present → leave the profile
   alone.
3. Derives `/tmp/pivotal.pub` from `pivotal.pem` (`openssl rsa -pubout`) unless
   the Secret carries `pivotal.pub`. The runtime image installs
   `ca-certificates`, which pulls `openssl` on Debian; the Job falls back to a
   configurable `pivotal.jobImage` if that ever stops holding.
4. Compares the fingerprint of the desired public key with
   `microwave-ctl list-user-keys pivotal --verbose`:
   - absent → `add-user-key pivotal --public-key-path /tmp/pivotal.pub`;
   - present → no-op.
   - If `pivotal.pruneOtherKeys: true`, deletes other user keys **after** the
     new one is registered. Default false: deleting keys is destructive and
     upstream operators may have added their own.
5. Always enforces the password with `user-edit pivotal --input <json>`, which
   is idempotent in effect and makes the Secret authoritative (an out-of-band
   password change is undone on the next reconcile, which is the point). The
   chart-generated password is alphanumeric, so the JSON needs no escaping; a
   non-generated Secret password must match `[A-Za-z0-9._~-]+`, documented and
   enforced by `values.schema.json` only for generated mode.
6. Emits a structured log line per action. The Job is idempotent and safe to
   re-run; the CronJob covers drift caused by out-of-band CLI use.

**Rotation** (`pivotal.rotationNonce`, a value the operator bumps):

- Because the Secret name is stable, rotation is explicit: delete the Secret,
  bump `rotationNonce`, `helm upgrade`. The new key/password are rendered, the
  reconcile Job adds the key and updates the password, and
  `microwave.rolloutTrigger` (a pod annotation carrying the Secret checksum)
  restarts the Deployment. Old private keys stop working once pruned; default
  `pruneOtherKeys: false` keeps them valid until the operator removes them.
- existing mode: update the Secret, bump `rotationNonce`, same reconcile and
  rollout.
- The README documents the ordering and the fact that replicas keep serving
  during rotation because no session is bound to the superuser key.

### Upgrades and schema migrations

**How the server migrates.** `PostgresStore::connect*` applies the embedded
schema (`migrations/0001_initial.sql`) in one transaction under
`pg_advisory_xact_lock`, retrying transient deadlocks, before any bootstrap
runs (`crates/microwave-store-postgres/src/store.rs:169–198`). There is no
schema-version table and no `migrate` subcommand; every process converges the
schema on connect. The file is written to be idempotent: `CREATE TABLE IF NOT
EXISTS`, `ADD COLUMN IF NOT EXISTS`, widening `ALTER COLUMN … TYPE`, and
`DO`-block constraint swaps that add new foreign keys as `NOT VALID` so
existing rows are not scanned and new rows are still checked.

`microwave-server serve --check` is the migrate-and-exit entry point: it
connects (which migrates), runs the superuser/ACL/WebUI/object-store bootstrap,
constructs the object store, prints the resolved backend, and returns 0
**before** binding a port or probing buckets
(`bin/microwave-server/src/main.rs:126–214`). No new binary or flag is needed.

**What Helm does.**

- **Fresh install:** no migration hook. CloudNativePG creates the database, the
  first Deployment pod migrates on startup, and readiness gates the rollout.
  A `pre-install` hook cannot work because the database does not exist yet.
- **Upgrade:** a `pre-upgrade` hook Job runs the **new image** with
  `serve --check` and the new configuration, before Helm updates the
  Deployment. It applies the schema while all old pods are still serving
  (`maxUnavailable: 0`), and a failure aborts the release with the old pods
  untouched. It is idempotent; the advisory lock serializes it against a pod
  that starts at the same time.
- **The hook needs its own ConfigMap.** A pre-upgrade hook that mounts the
  release ConfigMap by name would read the *old* content, because regular
  resources are only updated after the hooks. The hook therefore ships
  `<fullname>-migrate-config-<revision>`, itself a `pre-upgrade` hook with a
  lower weight, rendered from the new values. The Job mounts that file as
  `MW_CONFIG`.
- The Job also mounts the pivotal Secret at the fixed data-dir paths (so
  `ensure_superuser` never has a reason to generate key material) and the
  CloudNativePG CA when TLS is on.
- The hook renders from the new values but reads Secrets as they exist
  **before** the upgrade. It must not depend on a credential the same upgrade
  rotates; the database and S3 credentials are stable across upgrades by
  design.
- Hook settings: `hook-weight: 0`, `hook-delete-policy: before-hook-creation`,
  `backoffLimit: 1`, `activeDeadlineSeconds: 900`, the server's resource
  requests. `NOTES.txt` points at
  `kubectl logs job/<release>-migrate-<revision>` when an upgrade fails.

**Optional pre-migration backup gate.** `upgrade.backupBeforeMigration.enabled`
(default `true`): the same hook Job first creates a CNPG `Backup` named
`<cluster>-pre-<revision>` through the Kubernetes API (mounted service-account
token plus `curl`; no `kubectl` in the image) and polls `.status.phase` until
`completed` or the timeout. A namespaced Role grants only `create`/`get`/`list`
on `backups.postgresql.cnpg.io`. `required: false` (default) logs loudly and
continues when the backup target is down; `required: true` blocks the upgrade.
CNPG already archives WAL continuously, so this is an extra verified base
backup, not the only recovery point.

**Ordering caveat.** Hooks run before regular resources. If the same release
also upgrades the CNPG operator subchart or changes the `Cluster` spec, the
migration hook runs against the pre-upgrade database. Operator major upgrades
go in their own `helm upgrade` step first (documented in the README); hook
weights order hook resources, not subchart resources.

**Rollback reality.** `helm rollback` restores manifests, not the database.
Schema changes are forward-only. Today's schema is additive, so the previous
image usually keeps running against the newer schema; a release that removes or
renames a column requires expand/contract and two upgrades, which the chart
cannot detect. The README states the rule and recommends
`helm upgrade --atomic --wait --timeout 15m`.

### Cluster prerequisites and operator modes

CloudNativePG and Velero are cluster-scoped operators with CRDs. Both default to
`mode: install`, which ships the operator as a subchart. `mode: existing` drops
the subchart and assumes a compatible operator is already installed, which is
the common case when the cluster already runs CNPG for other workloads.
`external.postgres.enabled` and `external.opensearch.enabled` separately mean
"do not provision this backend". Helm conditions cannot be negated, so the
values carry both switches and the README states the valid combinations. OpenSearch
is not an operator: its chart is a plain subchart and is skipped only by
`external.opensearch.enabled`. `helm uninstall` does not remove CRDs; `NOTES.txt`
lists them.

### PostgreSQL (CloudNativePG)

- Dependency: `cloudnative-pg` chart (CRDs + operator), pinned.
- `Cluster` resource: 3 instances, `postgresql.parameters.max_connections` set
  from values with headroom for `3 × pool_size + Jobs`.
- Storage: per-instance PVC from `postgres.storage` (size/class).
- HA: CNPG's default synchronous/asynchronous replication; `minSyncReplicas: 1`,
  `maxSyncReplicas: 1`, `failoverDelay: 0` for single-region clusters, exposed
  as values.
- Anti-affinity: `enablePodAntiAffinity: true`,
  `topologyKey: kubernetes.io/hostname`, `podAntiAffinityType: preferred`
  (required is a values opt-in for clusters with enough nodes).
- TLS: CNPG's generated CA is mounted into the Microwave pods and Jobs, and the
  database URL uses `sslmode=verify-full&sslrootcert=/etc/microwave/pg/ca.crt`.
  `postgres.tls.mode: disabled` sets a `host` (non-SSL) `pg_hba` entry for
  clusters that cannot mount the CA. The CA Secret name is taken from the
  `Cluster` name (`<name>-ca`), which CNPG guarantees.
- Backups: `spec.backup.barmanObjectStore` pointing at the **backup Garage**
  (endpoint URL, bucket `cnpg`, prefix `microwave`), WAL compression, retention
  policy, plus a `ScheduledBackup` (`postgres.backup.schedule`, default daily
  at 02:00, `backupOwnerReference: cluster`). `immediate: true` on first
  install is opt-in.
- Exposed as `postgres.primaryService` / `-ro` Services; only the app uses them.
  `MW_DATABASE__URL` comes from the CloudNativePG `<cluster>-app` Secret's `uri`
  key via an intermediate `secretKeyRef` environment variable, expanded with
  `?sslmode=verify-full&sslrootcert=/etc/microwave/pg/ca.crt` in a second
  variable; no password is ever rendered into the ConfigMap. CNPG's `uri` has
  no query string, which the plan asserts in a test.
- `external.postgres.enabled` skips the `Cluster` and uses a supplied URL.

### OpenSearch

- Dependency: official `opensearch` chart, pinned, `singleNode: false`,
  3 replicas with combined `cluster_manager,data,ingest` roles for a compact
  HA footprint. `discovery.seed_hosts` via the chart's headless Service.
- `plugins.security.disabled: true` because of C8; `DISABLE_SECURITY_PLUGIN`
  and `DISABLE_INSTALL_DEMO_CONFIG` equivalent settings.
- OpenSearch is **not** exposed by the Gateway. A `NetworkPolicy` allows ingress only
  from the Microwave pods, the reindex Job and the OpenSearch pods themselves.
  This is the compensating control for the disabled security plugin; the README
  says so in one sentence.
- `sysctlInit`/`additionalConfig` kept at the chart's defaults; JVM heap from
  values.
- Anti-affinity and PDB as with Microwave. PVC per node from `opensearch.storage`.
- Not backed up by Velero or snapshots; `microwave-ctl reindex` rebuilds it.
  A values switch (`opensearch.snapshots.enabled`) can register a snapshot
  repository in the backup Garage for faster restores, implemented in phase 3
  only if the reindex path proves too slow for the target size.
- `external.opensearch.enabled` skips the subchart and uses a supplied URL.

### Garage (source, HA)

- Dependency: the official `garage` chart (`garage/garage` 0.10.7, app v2.6.0),
  installed as the source instance with a **static `fullnameOverride`**
  (`microwave-garage`) because the parent templates and the Gateway need a
  deterministic Service name; one release per namespace is the documented
  constraint.
- `deployment.replicaCount: 3`, `garage.replicationFactor: "3"`,
  `garage.singleNode: false`, `podManagementPolicy: Parallel`,
  `persistence.meta`/`persistence.data` from values.
- Peer discovery uses Garage's `[kubernetes_discovery]` (the chart renders it).
  The `garagenodes.deuxfleurs.fr` CRD is shipped once in
  `charts/microwave/crds/` (43-line schema, source in the plan), both instances
  set `garage.kubernetesSkipCrd: true` and `garage.noClusterRole: true`, and the
  chart's namespaced Role grants only `garagenodes` in the release namespace.
  No cluster-wide RBAC for Garage pods.
- The admin API needs a token: the chart exposes no admin-token value, but it
  supports `environment`, so `GARAGE_ADMIN_TOKEN` comes from
  `valueFrom.secretKeyRef` on the chart's credentials Secret. The admin Service
  stays internal; the bootstrap Job talks to `<pod>.<fullname>-headless:3903`.
- The subcharts' RBAC uses static names, so the source instance runs with the
  chart's ClusterRole (GarageNode CRs cluster-wide; no CRD write because
  `kubernetesSkipCrd: true`) and the backup reuses the source ServiceAccount
  with a namespaced Role. The parent chart does not duplicate that RBAC.
- The RPC secrets are parent-owned (`microwave-garage-rpc`,
  `microwave-garage-backup-rpc`) because the subchart would regenerate them on
  every `helm template`; both instances set `existingRpcSecret`.
- Layout and bucket bootstrap is a **regular Job, not a hook**, with its own
  retry loop. A `post-install` hook cannot seed the bucket before the pods are
  ready, and `helm install --wait` waits for readiness first: the Microwave pods
  would block on the missing bucket while Helm waits on them, and the hook would
  never run. The Job calls the v2 admin API: `GetClusterStatus` (node IDs),
  `GetClusterLayout`, `UpdateClusterLayout`, `ApplyClusterLayout`,
  `ListBuckets`/`CreateBucket`, `ListKeys`/`ImportKey`, `AllowBucketKey`. It is
  idempotent and only mutates when the layout is missing a node or the zone or
  capacity is wrong.
- The Microwave pods get a `wait-for-object-store` initContainer that polls
  `HeadBucket` until the bucket exists or a timeout expires. This keeps `--wait`,
  `--atomic` and GitOps health-wait healthy without disabling `verify_buckets`:
  the server still fails hard on a missing bucket, but only after the bootstrap
  Job had a chance to create it.
- Bucket/key bootstrap in the same Job: `chef-cookbooks` bucket and a
  read/write key for Microwave; one key per consumer thereafter (backup,
  rclone), least privilege, stored in Secrets.
- PDB `minAvailable: 2`. `podManagementPolicy: Parallel` so a fresh cluster
  comes up without waiting for ordinal ordering (the layout Job needs all three
  anyway).
- Health: the admin API's `GET /health` for readiness (bearer token from the
  Secret) and TCP 3900 for liveness.
- A real S3 client-facing certificate is required (C6). The Gateway terminates TLS;
  in-cluster Microwave reaches Garage over plain HTTP at the ClusterIP and uses
  the public `https://s3.example.com` endpoint for presigned URLs. This means
  server-side S3 calls also traverse the Gateway (documented; it keeps one endpoint
  everywhere, which is what presigned URLs demand).
- That last point needs a working path from a pod to the LoadBalancer. The
  default is `externalTrafficPolicy: Cluster` (not `Local`) plus reliance on LB
  hairpin, which works on the common cloud LBs. Where hairpin is unavailable,
  `microwave.hostAliases` maps `s3.<host>` to the Envoy proxy Service IP, and the
  README shows the two-line values change. `externalTrafficPolicy: Local` is
  offered but documented as incompatible with the hairpin default. Egress to
  the LoadBalancer is allowed by the NetworkPolicy explicitly.


### Garage (backup, non-HA)

- The same official `garage` chart, installed as a second, independent instance
  with `fullnameOverride: microwave-garage-backup`, `deployment.replicaCount: 1`,
  `garage.singleNode: true` (the chart runs `--single-node`, sets
  `replication_factor = 1` and lays out the single node itself), its own PVCs,
  `rpc_secret`, admin token and S3 keys.
- It reuses the parent chart's `garagenodes` CRD with
  `kubernetesSkipCrd: true` and `noClusterRole: true`; the namespaced Role is
  granted per instance by the subchart.
- Not exposed outside the cluster; the Gateway has no route to it. Only Velero, CNPG,
  the OpenSearch snapshot repo (if enabled) and the rclone CronJob reach it.
- `nodeSelector`/`nodeAffinity` value so operators can pin it to a different
  node (and ideally a different storage class) than the source Garage. Default
  is a preferred anti-affinity against source Garage pods, not a hard rule.
- Buckets created by the backup bootstrap Job: `velero`, `cnpg`,
  `garage-mirror` (and `opensearch` if snapshots are enabled), each with its own
  least-privilege key from the credentials Secret.
- The README says plainly: this backup lives inside the same cluster; it
  protects against application and namespace mistakes, not against losing the
  cluster. Off-site export is an operator step (rclone to external S3 or
  Garage's own replication to a second site).

### Envoy Gateway (edge)

- Dependency: `gateway-helm` 1.10.0 installs Envoy Gateway and the Gateway API
  CRDs when `envoyGateway.install=true`; otherwise the cluster must already run
  a compatible controller and the `eg` GatewayClass. One Envoy Gateway per
  cluster.
- When `envoyGateway.install=true` the chart also creates the cluster-scoped
  `GatewayClass` `eg`; one Envoy Gateway per cluster.
- `Gateway` with two listeners (API and S3) and `HTTPRoute`s to the Microwave
  Service 8000 and Garage 3900. The S3 listener/route render only when the
  bundled source Garage is enabled (an external object store is not proxied).
- `EnvoyProxy` CR with `replicas: 2` and a Service whose type comes from
  `edge.service.type`; the proxy gets explicit CPU/memory requests.
- TLS: `edge.tls.mode: secret` references an existing Secret for both hostnames;
  `certManager` renders a `cert-manager.io/v1 Certificate`; `disabled` serves
  plain HTTP for local clusters. Envoy Gateway watches the Secret and reloads
  the certificate through SDS, so no pod restart is needed.
- The Gateway preserves `Host` (S3 SigV4) and sets `X-Forwarded-*`;
  `edge.trustedProxyCIDRs` is rendered into `server.trusted_proxies`.
- No session affinity; Microwave is stateless (C1).
- The Envoy proxy runs in the same namespace as the `Gateway` by default; the
  Microwave and Garage NetworkPolicies allow its `gateway.envoyproxy.io/
  owning-gateway-*` labels.

### Velero (backup plane)

- Dependency: `velero` chart, `mode: install | existing | disabled`. In
  `existing`, the chart only renders `BackupStorageLocation`-adjacent CRs
  (Schedule) and values must point at the existing namespace/BSL; no second
  server is installed, avoiding leader-election fights.
- `deployNodeAgent: true` (kopia), `snapshotsEnabled: false` by default (no
  dependency on a CSI snapshot class). `features: EnableCSI` is a values opt-in.
- BackupStorageLocation: `s3` provider, `bucket: velero`,
  `config.s3Url: http://garage-backup:3900`, `s3ForcePathStyle: "true"`,
  `region: garage`, credential `microwave-garage-credentials` key
  `veleroCloud` (the same key pair the backup bootstrap Job imports).
- `Schedule`: `backup.velero.schedule` (default `0 1 * * *`), TTL from values,
  `includedNamespaces: [<release namespace>]`, `excludedResources` for the
  CNPG/OpenSearch/Garage PVCs is **not** enough (Velero excludes volumes by pod
  annotation and resource filter), so the chart annotates the CNPG and
  OpenSearch pods with
  `backup.velero.io/backup-volumes-excludes: <pvc names>` and documents it.
- CNPG's own guidance is followed: Velero restores the `Cluster` CR and the
  Secrets; data comes from Barman on restore (`bootstrap.recovery`).
- `rclone` CronJob (`backup.sourceGarage.schedule`, default hourly) copies the
  `chef-cookbooks` bucket from source Garage to `garage-mirror` in backup
  Garage, with checksum verification and a `--max-delete` guard. It runs with a
  read-only source key and a write-only mirror key.
- Velero is explicitly not HA: one server replica, which is what the request
  asked for.

### Backup and restore matrix

| Component | Mechanism | Restore order |
|---|---|---|
| Kubernetes objects, Secrets (incl. pivotal), Services | Velero | 1 |
| PostgreSQL | CNPG Barman base + WAL, PITR | 2 |
| Microwave | Deployment rolls; health depends on 1–2 | 3 |
| Source Garage objects | `rclone` mirror in backup Garage | 4 (or before serving reads) |
| OpenSearch | `microwave-ctl reindex --purge` (snapshots optional) | 5 |
| Backup Garage itself | operator step (off-site copy) | — |

The README ships this table plus a runbook: restore namespace via Velero with
the CNPG PVCs excluded, restore the `Cluster` from Barman to the desired
timestamp, wait for the primary, then start Microwave, then reindex.

### NetworkPolicy

- Default-deny ingress per component, with explicit allows:
  Envoy proxy ← anywhere (80/443); Microwave ← Envoy proxy only (8000) plus
  kubelet probes; Garage source ← Envoy proxy (3900), Microwave (3900), bootstrap Job,
  rclone (3900), peers (3901); Garage backup ← Velero, CNPG, bootstrap, rclone;
  OpenSearch ← Microwave, reindex Job, peers; PostgreSQL ← Microwave, Jobs,
  CNPG peers. Egress default-allow in phase 1, tightened in phase 3 only where
  it cannot break DNS.
- Values switch `networkPolicy.enabled` (default true) and CIDR overrides for
  the CNI in use.

## Values contract (shape, not every key)

```yaml
image: {repository, tag, pullPolicy}
replicas: 3
secrets:
  mode: generate|existing        # generate is helm-install only (lookup)
config:                          # typed; curated TOML renderer
  server: {workerThreads, publicUrl, defaultOrgname}
  database: {poolSize}
  search: {timeoutMs, strictResultAcls}
  auth: {skewSeconds}
  limits: {...}
  mail: {...}
  otel: {...}
extraConfig: ""                  # raw TOML appended last; advanced escape hatch
operators:
  cnpg: {enabled: true}          # subchart; false = use an existing operator
external:                        # skip in-cluster backends
  postgres: {enabled: false, urlSecret: ...}
  opensearch: {enabled: false, url: ...}
  objectStore: {enabled: false, endpoint, bucket, ...}
objectStore:
  bucket: chef-cookbooks
  pathStyle: true
pivotal:
  mode: inherit|generate|existing
  existingSecret: ""
  pruneOtherKeys: false
  rotationNonce: ""
  sync: {enabled: false, schedule: "*/30 * * * *"}
  jobImage: ""                   # default: the microwave image
postgres:
  provision: true
  instances: 3
  storage: {}
  resources: {}
  tls: {mode: verify-full|disabled}
  backup: {enabled: true, schedule: "0 2 * * *", retentionPolicy, addressingStyle: path}
upgrade:
  backupBeforeMigration: {enabled: true, required: false, timeoutSeconds: 900}
opensearch:                      # official chart values
  enabled: true
  clusterName: microwave-opensearch
  replicas: 3
  persistence: {}
  resources: {}
  opensearchJavaOpts: "-Xms512M -Xms512M"
  securityConfig: {enabled: false}
  snapshots: {enabled: false}
garage:                          # source instance, official chart values
  enabled: true
  fullnameOverride: microwave-garage
  deployment: {replicaCount: 3, podManagementPolicy: Parallel}
  garage: {replicationFactor: "3", singleNode: false, kubernetesSkipCrd: true, noClusterRole: true}
  persistence: {meta: {}, data: {}}
garagebackup:                    # second instance, official chart values
  enabled: true
  fullnameOverride: microwave-garage-backup
  deployment: {replicaCount: 1}
  garage: {replicationFactor: "1", singleNode: true, kubernetesSkipCrd: true, noClusterRole: true}
  persistence: {meta: {}, data: {}}
edge:
  enabled: true
  gatewayClassName: eg
  hosts: {api, s3}
  tls: {mode: secret|certManager|disabled, secretName}
  trustedProxyCIDRs: [10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16]
  replicas: 2
  service: {type: LoadBalancer, annotations}
envoyGateway: {install: true}
gateway-helm: {crds: {enabled: true}, deployment: {replicas: 2}}
microwave:
  hostAliases: []                # e.g. [{ip: <envoy proxy svc IP>, hostnames: [s3.local]}]
backup:
  velero: {enabled: true, schedule: "0 1 * * *", ttl: "720h"}
  sourceGarage: {enabled: true, schedule: "0 * * * *", image}
velero:                          # official chart values; enabled installs the subchart
  enabled: true
  deployNodeAgent: true
  snapshotsEnabled: false
networkPolicy: {enabled}
```

## Chart layout

```
charts/microwave/
  Chart.yaml            # deps: cloudnative-pg, garage, garagebackup, gateway-helm, opensearch, velero
  Chart.lock
  crds/garagenodes.deuxfleurs.fr.yaml   # installed once; both Garage instances skip it
  values.yaml
  values.schema.json
  README.md             # install, GitOps caveat, restore runbook, limitations
  templates/
    _helpers.tpl
    NOTES.txt
    serviceaccount.yaml
    role-cnpg-backup.yaml       # only for the pre-migration Backup gate
    secret-pivotal.yaml
    secret-garage-credentials.yaml
    configmap-microwave.yaml
    deployment-microwave.yaml   # includes the wait-for-object-store init gate
    service-microwave.yaml
    pdb-*.yaml
    networkpolicy-*.yaml
    edge/{gateway,httproute-api,httproute-s3}.yaml
    postgres/cluster.yaml
    backup/{schedule,rclone-cronjob}.yaml   # BSL comes from the velero subchart
    jobs/{migrate-config,migrate,pivotal-reconcile}.yaml   # migrate* are pre-upgrade hooks
    jobs/{garage-bootstrap,garage-backup-bootstrap}.yaml    # regular Jobs, not hooks
    jobs/garage-bootstrap-script.yaml                       # ConfigMap with bootstrap.py
  tests/                # test matrix lives in scripts/test-chart.sh
```

Dependencies are pinned: `cloudnative-pg` 0.29.2 (operator 1.30.2), `garage`
0.10.7 (app v2.6.0), `gateway-helm` 1.10.0, `opensearch` 3.11.0 (app 3.10.1),
`velero` 12.2.5
(app 1.18.2). `charts/microwave/charts/` is git-ignored; `Chart.lock` is
committed and CI runs `helm dependency build`.

`docs/deployment.md` gets a short Kubernetes section linking to
`charts/microwave/README.md`, so operators find it from the existing guide.

## Verification

No live cluster is available in this repository, so correctness is proven by
rendering and by targeted unit checks:

1. `helm dependency update` (pinned) then `helm lint --strict charts/microwave`.
2. `helm template` matrix in `scripts/test-chart.sh`:
   - defaults (all in-cluster, generate mode);
   - `external.*` all true, `backup.velero.mode: disabled`;
   - `secrets.mode: existing` (no credential Secrets rendered; the fixed names are still referenced);
   - `networkPolicy.enabled: false`, `garage.replicas: 1`;
   - cert-manager TLS mode;
   - assert with `kubectl apply --dry-run=client -f -` when a cluster is
     available, otherwise `kubeconform -strict` (downloaded on demand, skipped
     with a clear message when absent).
3. `scripts/test-chart.sh` (plain bash + `helm template` + `grep -E` assertions;
   no extra plugins, because the repository has no helm-unittest or PyYAML)
   asserts: replica count and PDB math; the pivotal Secret is rendered only in
   generate mode and carries annotations; the reconcile Job mounts both files;
   the Garage layout Job target count equals the source replica count; **the
   Garage bootstrap Jobs carry no `helm.sh/hook` while `migrate` and
   `migrate-config` do**; the migrate Job mounts the revision-named config, not
   the release ConfigMap; liveness is a TCP probe and readiness is `/_status`;
   the `wait-for-object-store` init container exists and `verify_buckets` stays
   enabled; `secrets.mode: existing` renders no credential Secret and fails
   without the required names; the CNPG `Cluster` sets
   `s3AddressingStyle: path` and the backup endpoint; the OpenSearch service
   URL matches `clusterName`; the Velero Schedule includes the release
   namespace. `values.schema.json` is validated by `helm lint --strict`.
4. `shellcheck` on any shell embedded in Jobs (heredocs are kept in ConfigMaps
   or `command` arrays, not inline scripts where possible).
5. A `ct`-style golden render is out of scope; the repository's CI gains one
   `helm` job (path-filtered to `charts/**`) running steps 1–3 once the chart
   exists. Adding that job also needs an entry in
   `scripts/tests/test_workflow_gates.py`; if that proves noisy, the job ships
   in a follow-up commit so the chart can land first.

## Risks and open items

| Risk | Mitigation |
|---|---|
| Barman Cloud S3 addressing against an in-cluster Garage without wildcard DNS. **Resolved:** CNPG 1.30's `barmanObjectStore` supports `s3AddressingStyle: path` (requires Barman 3.18+, shipped by the 1.30 operator), so the plan pins `path` and asserts it in a render test. | Keep `postgres.backup.addressingStyle` switchable to `auto`/`virtual` for other stores. |
| Pods cannot hairpin to the LoadBalancer, so `https://s3.<host>` is unreachable from the server. | `externalTrafficPolicy: Cluster` by default, `microwave.hostAliases` escape hatch (Service IP), NetworkPolicy egress allow, and a README paragraph with the symptom (`HeadBucket` timeouts at startup). |
| `openssl` may be absent from a future runtime image. | Secret may carry `pivotal.pub`; `pivotal.jobImage` overrides the Job image. Detect at reconcile and fail with an explicit message. |
| The cluster already runs a CNPG/Velero operator; a second install fights over CRDs/leader election. | `operators.cnpg.mode` and `backup.velero.mode` accept `existing`; `helm uninstall` never removes CRDs; the README states one operator install per cluster. |
| OpenSearch security disabled is a deliberate weakness. | No ingress route, default-deny NetworkPolicy, and a README warning. The long-term fix is a server config for TLS/auth (out of scope). |
| CNPG/OpenSearch/Velero chart value shapes change between versions. | Dependencies pinned in `Chart.lock`; a single `values.yaml` surface isolates upstream keys; CI renders on every chart change. |
| `lookup`-based generation is wrong under GitOps. | `secrets.mode: existing` is the documented path, and the README opens with the distinction. |
| Chart installs CRDs (CNPG, Velero, Gateway API, Envoy Gateway) that outlive `helm uninstall`. | README documents the leftover CRDs and the `kubectl delete crd` list; `NOTES.txt` repeats it. |
| 3 Microwave replicas + Jobs can exceed PostgreSQL `max_connections`. | `max_connections` computed from `replicas × pool_size` with headroom and surfaced in values; a template check fails render when the product exceeds the configured limit. |

## Phasing

1. **Skeleton + stateless tier:** Chart.yaml/values/schema, helpers, credential
   policy, Microwave Deployment (init gate)/Service/ConfigMap/PDB, Envoy Gateway, the
   pivotal Secret + reconcile Job, the migrate hook plus its revision ConfigMap,
   CNPG `Cluster`, NetworkPolicy basics. Render + lint green.
2. **Garage tier:** source and backup StatefulSets, per-pod config rendering,
   headless services, regular (non-hook) layout/bucket/key bootstrap Jobs, the
   `wait-for-object-store` init container, S3 hairpin/`hostAliases` wiring,
   rclone CronJob.
3. **OpenSearch + backup plane:** OpenSearch subchart wiring (security off,
   client URL, PDB/anti-affinity), Velero subchart, BSL, Schedule,
   PVC-exclusion annotations, the pre-migration Backup gate, README restore
   runbook.
4. **Verification and docs:** `scripts/test-chart.sh`, helm-unittest cases,
   `docs/deployment.md` Kubernetes section, CI job (or follow-up commit).

Each phase ends with `helm lint --strict` and `helm template` for the defaults
and one non-default matrix row. The chart is not considered done until phase 4.
