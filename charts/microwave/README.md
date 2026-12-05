# microwave Helm chart

Installs a high-availability Microwave Server with:

- 3 Microwave Server replicas (no sticky sessions),
- CloudNativePG PostgreSQL (3 instances, streaming replication, Barman PITR),
- OpenSearch (3 nodes, derived search index),
- Garage source (3 nodes, `replication_factor = 3`) and a separate
  single-node Garage for backups,
- Envoy Gateway (Gateway API; two proxy replicas) as the only public edge,
- Velero (one server) plus a daily `Schedule`, and an hourly `rclone` mirror of
  the cookbook bucket.

```text
clients ──TLS──> Envoy Gateway ──> Microwave ×3 ──> PostgreSQL ×3 (CNPG)
                       (Gateway API)       ├─────────> OpenSearch ×3
                    └──> Garage ×3          │
                                   └─────────> Garage backup ×1  <── Velero,
                                                          CNPG Barman, rclone
```

Microwave's multi-replica topology over PostgreSQL is **experimental HA**.
It has not been load-validated; see `docs/deployment.md` §9 in the repository.
Prefer vertical capacity plus `pg_dump`/Barman backups where that is acceptable.

## How it works

The chart separates a stateless request tier from stateful backends.

- **Edge.** Envoy Gateway is the only public component. The chart renders a
  Gateway API `Gateway` with two listeners (API and S3) and two `HTTPRoute`s:
  the API host to the Microwave Service on 8000 and the S3 host to Garage on
  3900. The Gateway proxies preserve `Host` (Garage's SigV4 signature depends
  on it) and set the `X-Forwarded-*` headers; `server.trusted_proxies` trusts
  the Envoy pod range. Envoy Gateway handles certificate reload from the TLS
  Secret through SDS.
- **Microwave.** Three replicas, no sticky sessions. The server keeps no
  request state: users, organizations, keys, ACLs, OAuth tokens and sessions
  live in PostgreSQL; cookbook blobs live in Garage; the search index lives in
  OpenSearch. Each pod has an `emptyDir` data directory and only shares the
  `pivotal.pem`/`pivotal.password` Secret. A rolling update uses
  `maxUnavailable: 0`, and a PDB keeps one replica available for voluntary
  disruptions.
- **PostgreSQL.** CloudNativePG runs three instances: one primary, one
  synchronous standby (`minSyncReplicas: 1`) and one asynchronous standby. The
  `-rw` Service always points at the primary. `serve --check` and the server
  apply the embedded schema under an advisory lock, so replicas can start
  concurrently. WAL archiving and base backups go to the backup Garage through
  Barman (`s3AddressingStyle: path`, `AWS_REGION=garage`).
- **OpenSearch.** Three combined master/data/ingest nodes. The security plugin
  is disabled because the server's `search` configuration has no auth or CA
  field; OpenSearch is not routed by the Gateway and a default-deny NetworkPolicy
  allows 9200 only from Microwave. The index is derived: `microwave-ctl reindex`
  rebuilds it from PostgreSQL after a restore.
- **Garage.** The source cluster has three nodes, one zone per pod, and
  `replication_factor = 3`. A regular bootstrap Job waits for all nodes, assigns
  the layout through the v2 admin API, creates the cookbook bucket and imports
  the S3 keys. The S3 endpoint handed to clients is the public Gateway host,
  because it appears in presigned `/bookshelf` URLs. A second, single-node Garage
  receives Velero backups, CNPG backups and the `rclone` mirror of the cookbook
  bucket.
- **Pivotal.** The server creates `pivotal` on first start from the mounted
  Secret. A post-install/post-upgrade/post-rollback Job then verifies the key,
  adds it if missing, and always re-applies the password, so the Secret wins.
- **Migrations and backups.** A `pre-upgrade` (and `pre-rollback`) hook runs
  `microwave-server serve --check` with the new image before the rollout, and
  optionally triggers a CNPG base backup first. Velero backs up the Kubernetes
  objects; CNPG owns PostgreSQL PITR; `rclone` mirrors cookbook objects;
  OpenSearch is rebuilt by reindex.

## Resource requirements

The chart ships requests for every component so pods are `Burstable` rather than
`BestEffort`. The defaults below are a working starting point, not a capacity
plan: cookbook count, search volume and request rate decide the real sizing.

| Component | Replicas | CPU request | Memory request | Memory limit | Persistent storage |
|---|---:|---:|---:|---:|---|
| Microwave | 3 | 100m | 128Mi | 512Mi | none (`emptyDir`) |
| PostgreSQL (CNPG) | 3 | 100m | 256Mi | 2Gi | 10Gi each |
| OpenSearch | 3 | 250m | 768Mi | 2Gi | 10Gi each |
| Garage source | 3 | 50m | 128Mi | 1Gi | 10Gi data + 1Gi meta each |
| Garage backup | 1 | 50m | 128Mi | 1Gi | 20Gi data + 1Gi meta |
| Envoy Gateway controller | 2 | 100m | 256Mi | 1Gi | none |
| Envoy proxy (Gateway) | 2 | 50m | 64Mi | 256Mi | none |
| Bootstrap/migration/pivotal Jobs | transient | 50m | 64Mi | 256Mi | none |

Summed over the defaults: **~1.9 vCPU and ~4.5 GiB of requests**, ~20.25 GiB of
memory limits (burst ceilings, not reservations), and **~114 GiB of PVCs**.
The Velero and CloudNativePG operator subcharts default to no requests; budget
another ~1 vCPU and ~1 GiB for them and for the Kubernetes system pods, so
plan for roughly **2.9 vCPU and 5.5 GiB of requests** in total.

Sizing recommendations:

- **Production HA minimum:** three worker nodes, each **4 vCPU / 8 GiB**
  (12 vCPU / 24 GiB total) and a StorageClass with **~130 GiB** free for the
  default PVCs. For headroom and a real node-loss margin, use **4 vCPU / 16 GiB**
  per node. The numbers in the table are requests; actual memory use is higher,
  especially for OpenSearch and the Envoy proxies. The anti-affinity in the chart is preferred; set a required
  anti-affinity through the component values if replicas must never share a node.
  Reduce `postgres.storage.size`, `opensearch.persistence.size`,
  `garage.persistence.*` and `garagebackup.persistence.*` to fit a smaller
  volume, or point the object store at external S3.
- **Single-node demo (Docker Desktop, kind):** **4 vCPU and 8 GiB** with the
  slim profile below (one of each backend). The full 3/3/3 topology with Envoy
  Gateway needs about **12 GiB** of actual memory on one node and is not HA:
  all replicas share the same failure domain.
- The defaults allocate 8 GiB of layout capacity per source Garage node to a
  10 GiB data PVC. With `replication_factor = 3` every object is stored on all
  three nodes, so the cluster's usable cookbook capacity is about 8 GiB, not
  3 × 8 GiB. Raise both `garage.persistence.data.size` and
  `objectStore.capacityBytes` together for a larger corpus.

## Cluster requirements

- Kubernetes 1.29+ and Helm 3.14+/4.x.
- A default StorageClass, or explicit `storageClass` values for PostgreSQL,
  OpenSearch and both Garage instances. The hostpath/`local` provisioners work
  for a demo; use a replicated class in production.
- A TLS certificate covering both `edge.hosts.api` and `edge.hosts.s3`, or
  cert-manager (`edge.tls.mode=certManager`). The Gateway references the
  Secret; Envoy Gateway reloads it when it changes.
- Envoy Gateway and the Gateway API CRDs. `envoyGateway.install=true` (default)
  installs them with this release; set it to false only when a compatible
  Envoy Gateway and the `eg` GatewayClass already exist.
- Pods must be able to reach the S3 LoadBalancer address (LB hairpin). Set
  `microwave.hostAliases` if your cloud does not support it.
- Three or more nodes for real failure tolerance. The chart can schedule on one
  node, but then a node loss takes the whole stack.

**One release per namespace.** Garage and OpenSearch names are static
(`microwave-garage`, `microwave-garage-backup`, `microwave-opensearch`) and the
credential Secrets have fixed names, so two releases in one namespace collide.

## Applying the chart

Build the pinned dependencies, then install into a namespace. The install waits
for the Garage bucket and the pivotal reconcile Job; `--atomic` rolls the
release back if the readiness checks do not pass.

### Install

```sh
helm dependency build charts/microwave
helm install microwave charts/microwave -n microwave --create-namespace \
  --set edge.tls.mode=secret \
  --set edge.hosts.api=chef.example.com \
  --set edge.hosts.s3=s3.example.com \
  --set edge.tls.secretName=chef-example-tls \
  --atomic --wait --timeout 15m
```

For a local or isolated cluster (Docker Desktop, kind) use
`edge.tls.mode=disabled`: the Gateway serves plain HTTP on port 80, the
object-store endpoint becomes `http://<s3 host>`, and no certificate is
needed. Never use this outside development.

The default `edge.tls.mode: secret` references the TLS Secret (default name
`<release>-edge-tls`; the Secret must cover both hosts). `edge.tls.mode:
certManager` renders a `cert-manager.io/v1 Certificate` when
`certManager.enabled=true`; set `certManager.issuerRef.name` to your issuer.
Envoy Gateway watches the Secret and reloads the certificate without a pod
restart.

The Garage bucket is created by a regular bootstrap Job. Microwave pods wait
for it in a `wait-for-object-store` initContainer, so `--wait` works.

### Verify the install

```sh
kubectl -n microwave get pods
kubectl -n microwave get gateway microwave-microwave-edge
kubectl -n microwave get httproute
kubectl -n microwave get cluster microwave-microwave-postgres
kubectl -n microwave get backupstoragelocation default       # Available
# The Envoy proxy Service is created by Envoy Gateway:
kubectl -n microwave get svc -l gateway.envoyproxy.io/owning-gateway-name=microwave-microwave-edge
kubectl -n microwave port-forward svc/<proxy-service> 8080:80
curl -H 'Host: chef.example.com' http://127.0.0.1:8080/_status
```

`/_status` must report `chef_sql`, `bookshelf` and `chef_opensearch` as `pong`.
With TLS enabled, port-forward 443 and use `https://` with the certificate's
hostname. The pivotal reconcile Job and both Garage bootstrap Jobs must be
`Completed`.

### Local profile (Docker Desktop, kind)

The slim topology (one PostgreSQL, one OpenSearch, one source Garage, three
Microwave replicas) fits on a single node with **4 vCPU and 8 GiB** if storage
is reduced and the edge uses plain HTTP. `edge.tls.mode=disabled` is the
supported local mode. Use a hostname for the S3 listener and map it to the Envoy proxy
Service in the Microwave pods:

```yaml
edge:
  service: {type: NodePort}
  hosts:
    api: localhost
    s3: s3.local
  tls: {mode: disabled}
postgres:
  instances: 1
  storage: {size: 2Gi}
opensearch:
  singleNode: true
  replicas: 1
  persistence: {size: 2Gi}
garage:
  deployment: {replicaCount: 1}
  garage: {replicationFactor: "1"}
  persistence:
    meta: {size: 512Mi}
    data: {size: 2Gi}
garagebackup:
  persistence:
    meta: {size: 512Mi}
    data: {size: 2Gi}
objectStore: {capacityBytes: 1610612736}
```

Install with `-f values-dev.yaml`. Find the Envoy proxy Service and map
`s3.local` to its ClusterIP for the Microwave pods:

```sh
PROXY=$(kubectl -n mw-ha get svc   -l gateway.envoyproxy.io/owning-gateway-name=mw-microwave-edge   -o jsonpath='{.items[0].metadata.name}')
IP=$(kubectl -n mw-ha get svc "$PROXY" -o jsonpath='{.spec.clusterIP}')
helm upgrade mw charts/microwave -n mw-ha -f values-dev.yaml   --set microwave.hostAliases[0].ip="$IP"   --set microwave.hostAliases[0].hostnames[0]=s3.local
```

Access the API with
`kubectl -n mw-ha port-forward svc/$PROXY 8080:80` and
`curl -H 'Host: localhost' http://127.0.0.1:8080/_status`. The slim profile fits
a 4 vCPU / 8 GiB single node; the full 3/3/3 stack needs about 12 GiB of actual
memory and 6+ vCPU on one node.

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
backup:
  sourceGarage: {enabled: false}
  # Keep this true when an existing Velero with the Velero CRDs is installed;
  # set it false when there is no Velero at all.
  velero: {enabled: false}
velero: {enabled: false}                         # do not install the subchart
```

The object-store endpoint appears in presigned URLs handed to `cinc-client`.
It must be reachable from the nodes and must match the certificate SAN.

## Known limits

- **OpenSearch security is disabled.** The server's `search` config has no
  auth or CA field. OpenSearch is not routed by the Gateway and a default-deny
  NetworkPolicy allows 9200 only from Microwave. Do not expose it.
- **Readiness ignores OpenSearch.** Readiness requires PostgreSQL and the
  object store; a search outage degrades search but does not remove all
  replicas from the Service. Liveness is `/version`.
- **S3 hairpin.** Server-side S3 calls go through the public S3 hostname, the
  same name presigned URLs use. Default `externalTrafficPolicy: Cluster`;
  `microwave.hostAliases` maps the host to the Envoy proxy Service IP when hairpin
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
- `objectStore.capacityBytes` defaults to 8 GiB, below the 10 GiB data PVC.
  Raise it together with the PVC for a larger corpus.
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
- The Gateway renders only the API listener/route when `garage.enabled=false`
  (external object store); the external endpoint is not proxied by this chart.
- `helm uninstall` also leaves the Gateway API and Envoy Gateway CRDs behind;
  remove them only if no other Gateway uses them.
