# microwave Helm chart

Installs a high-availability Microwave Server with:

- 3 Microwave Server replicas (no sticky sessions),
- CloudNativePG PostgreSQL (3 instances, streaming replication, Barman PITR),
- OpenSearch (3 nodes, derived search index),
- Garage source (3 nodes, `replication_factor = 3`) and a separate
  single-node Garage for backups,
- Caddy (2 replicas) as the only public edge,
- Velero (one server) plus a daily `Schedule`, and an hourly `rclone` mirror of
  the cookbook bucket.

```text
clients ──TLS──> Caddy ×2 ──> Microwave ×3 ──> PostgreSQL ×3 (CNPG)
                    │              ├─────────> OpenSearch ×3
                    └──> Garage ×3 │
                                   └─────────> Garage backup ×1  <── Velero,
                                                          CNPG Barman, rclone
```

Microwave's multi-replica topology over PostgreSQL is **experimental HA**.
It has not been load-validated; see `docs/deployment.md` §9 in the repository.
Prefer vertical capacity plus `pg_dump`/Barman backups where that is acceptable.

## Requirements

- Kubernetes 1.29+ and Helm 3.14+/4.x.
- Five nodes are recommended (3 server replicas + 3 OpenSearch nodes + 3 Garage
  nodes spread across at least three nodes; Caddy and the backup Garage can
  share).
- A default StorageClass, or explicit `storageClass` values for PostgreSQL,
  OpenSearch and both Garage instances.
- A TLS certificate covering both `caddy.hosts.api` and `caddy.hosts.s3`
  (or cert-manager).
- Pods must be able to reach the S3 LoadBalancer address (LB hairpin). Set
  `microwave.hostAliases` if your cloud does not support it.

**One release per namespace.** Garage and OpenSearch names are static
(`microwave-garage`, `microwave-garage-backup`, `microwave-opensearch`) and the
credential Secrets have fixed names, so two releases in one namespace collide.

## Install

```sh
helm dependency build charts/microwave
helm install microwave charts/microwave -n microwave --create-namespace \
  --set caddy.tls.mode=secret \
  --set caddy.hosts.api=chef.example.com \
  --set caddy.hosts.s3=s3.example.com \
  --set caddy.tls.secretName=chef-example-tls \
  --atomic --wait --timeout 15m
```

For a local or isolated cluster (Docker Desktop, kind) use
`caddy.tls.mode=disabled`: Caddy serves plain HTTP on 8080, the object-store
endpoint becomes `http://<s3 host>`, and no certificate is needed. Never use
this outside development.

The default `caddy.tls.mode: internal` serves a self-signed certificate; for
production set `caddy.tls.mode: secret` (Secret default name
`microwave-caddy-tls`). `caddy.tls.mode: certManager` renders a
`cert-manager.io/v1 Certificate` when `certManager.enabled=true`; set
`certManager.issuerRef.name` to your issuer.

The Garage bucket is created by a regular bootstrap Job. Microwave pods wait
for it in a `wait-for-object-store` initContainer, so `--wait` works.

### GitOps (Argo CD, Flux)

`secrets.mode: generate` uses Helm's `lookup`, which is empty under
`helm template`. A GitOps render would therefore create new credentials on
every sync. **Set `secrets.mode: existing` and create the Secrets yourself.**

The fixed names and keys:

| Secret | Keys |
|---|---|
| `microwave-pivotal` | `pivotal.pem` (private key, PKCS#1 or PKCS#8), `pivotal.password` |
| `microwave-garage-credentials` | `sourceAdminToken`, `backupAdminToken`, `appAccessKey`, `appSecretKey`, `cnpgAccessKey`, `cnpgSecretKey`, `veleroAccessKey`, `veleroSecretKey`, `veleroCloud`, `rcloneSourceAccessKey`, `rcloneSourceSecretKey`, `rcloneDestAccessKey`, `rcloneDestSecretKey` |
| `microwave-garage-rpc` | `rpcSecret` (64 hex chars) |
| `microwave-garage-backup-rpc` | `rpcSecret` (64 hex chars) |

`veleroCloud` is a Velero credentials file:

```
[default]
aws_access_key_id=<veleroAccessKey>
aws_secret_access_key=<veleroSecretKey>
```

Access key IDs must look like `GK` plus 22 alphanumerics. The bootstrap Jobs
import these keys into the matching Garage instance and grant bucket
permissions; the keys are not generated inside Garage.

## Upgrades

Every `helm upgrade` runs a `pre-upgrade` hook Job with the **new** image:

```
microwave-server serve --check --config /etc/microwave/microwave.toml
```

It applies the embedded schema while the old pods still serve
(`maxUnavailable: 0`) and aborts the release on failure. The hook uses its own
revision-named ConfigMap, because regular resources are updated after hooks.
No `migrate` subcommand is needed or available.

- With `upgrade.backupBeforeMigration.enabled=true` (default), the same Job
  first creates a CNPG `Backup` and waits for it. `required=false` (default)
  logs and continues when the backup target is down.
- Schema changes are forward-only. `helm rollback` restores manifests, not the
  database. A release that removes or renames a column needs expand/contract
  and two upgrades.
- Upgrade the CNPG operator (or any backend operator) in its own
  `helm upgrade` step, not together with a Microwave bump: hooks run before the
  operator update.

## Pivotal

The server is authoritative on install: it creates `pivotal` from the mounted
files (`pivotal@localhost`, admin) with the key and password from the Secret.
The post-install/post-upgrade reconcile Job then verifies the key, adds it if
it is missing, and **always** re-applies the password, so the Secret is the
source of truth.

Rotation:

1. Delete `microwave-pivotal` (generate mode) or update it (existing mode).
2. Bump `pivotal.rotationNonce` and `helm upgrade`.
3. The reconcile Job registers the new key and password; the Deployment rolls
   because the pod template's `checksum/pivotal` changes.
4. Old keys keep working unless `pivotal.pruneOtherKeys=true`, which deletes
   every key except the one named `microwave-pivotal`.

`pivotal.mode` defaults to `inherit` (follow `secrets.mode`). The chart fixes
`auth.superuser_name` to `pivotal`. Do not override it in `extraConfig`: the mounted files are named `pivotal.pem`/`pivotal.password`.

An optional `pivotal.sync.enabled=true` adds a CronJob with the same script.

## Backup and restore

| Component | Mechanism |
|---|---|
| Kubernetes objects, Secrets | Velero `Schedule` (`backup.velero.*`) |
| PostgreSQL | CNPG Barman base backups + WAL, `ScheduledBackup` |
| Cookbook objects | `rclone sync` from source Garage to `garage-mirror` |
| OpenSearch | rebuild with `microwave-ctl reindex` |
| Microwave | stateless; depends on PostgreSQL + Garage |

Restore order:

1. Restore the namespace and Secrets with Velero (the CNPG PVCs are excluded
   by pod annotation).
2. Restore the CNPG `Cluster` from Barman to the desired timestamp.
3. Wait for the primary, then start Microwave.
4. Restore cookbook objects from `garage-mirror`.
5. Run `microwave-ctl reindex` to rebuild OpenSearch.

The backup Garage is a single node in the same cluster. It protects against
application and namespace mistakes, **not** against losing the cluster. Copy it
off-site (rclone to external S3, or Garage's own replication) for real
disaster recovery.

## External backends

Set both the backend switch and its provisioning switch:

```yaml
external:
  postgres: {enabled: true, urlSecret: pg-url}   # key: uri
  opensearch: {enabled: true, url: https://search.example:9200}
  objectStore:
    enabled: true
    endpoint: https://s3.example.com
    bucket: chef-cookbooks
  existingSecret: s3-creds                       # keys: accessKey, secretKey
postgres: {provision: false}
opensearch: {enabled: false}
garage: {enabled: false}
garagebackup: {enabled: false}
backup: {sourceGarage: {enabled: false}}
velero: {enabled: false}                         # use an existing Velero
backup: {velero: {enabled: false}}                # no Velero at all
```

The object-store endpoint appears in presigned URLs handed to `cinc-client`.
It must be reachable from the nodes and must match the certificate SAN.

## Known limits

- **OpenSearch security is disabled.** The server's `search` config has no
  auth or CA field. OpenSearch is not routed by Caddy and a default-deny
  NetworkPolicy allows 9200 only from Microwave. Do not expose it.
- **Readiness ignores OpenSearch.** Readiness requires PostgreSQL and the
  object store; a search outage degrades search but does not remove all
  replicas from the Service. Liveness is `/version`.
- **S3 hairpin.** Server-side S3 calls go through the public S3 hostname, the
  same name presigned URLs use. Default `externalTrafficPolicy: Cluster`;
  `microwave.hostAliases` maps the host to the Caddy Service IP when hairpin
  is unavailable.
- **Static names** mean one release per namespace, and existing-mode Secrets
  must use the names above.
- The source Garage runs with the subchart's **cluster-scoped** `garagenodes`
  Role (no CRD write; the CRD comes from `crds/`). The backup Garage reuses the
  source ServiceAccount.
- **RPC secrets** (`microwave-garage-rpc`, `microwave-garage-backup-rpc`) are
  parent-owned; rotating one requires restarting that Garage instance.
- If you change `garage.fullnameOverride`, also set
  `garagebackup.serviceAccount.name` to the source ServiceAccount; the default
  is `microwave-garage`.
- The chart ships **requests** (and some memory limits) for every component so
  pods are Burstable rather than BestEffort. Override `*.resources` for real
  sizing; the defaults are deliberately small.
- `objectStore.capacityBytes` defaults to 90 GiB, below the 100 GiB data PVC.
  Raise it only if the PVC is larger.
- `post-install,post-upgrade,post-rollback` pivotal reconciliation and the
  `pre-upgrade,pre-rollback` migration check are wired; the last hook Job is
  kept for logs until the next upgrade. Hook ConfigMaps/RBAC use
  `hook-succeeded` cleanup.
- **`helm uninstall` leaves CRDs behind**: `garagenodes.deuxfleurs.fr`,
  `clusters.postgresql.cnpg.io`, the Velero CRDs and the CNPG operator CRDs.
  Remove them explicitly if you mean to remove the operators.
- The CNPG and Velero subcharts install cluster-scoped operators. Use
  `cloudnative-pg.enabled=false` / `velero.enabled=false` when the cluster already has
  them.
- Caddy serves only the API host when `garage.enabled=false` (external object
  store); the external endpoint is not proxied by this chart.
