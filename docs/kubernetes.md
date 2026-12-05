# Kubernetes (Helm)

The [`charts/microwave`](https://github.com/rmoriz/microwave-development/blob/main/charts/microwave/README.md)
chart is the Kubernetes form of the shared-backend topology in
[Deployment](./deployment.md#9-ha-layout): stateless Microwave replicas in
front of CloudNativePG, OpenSearch and Garage, with Envoy Gateway (Gateway API)
as the edge and a Velero backup plane.

The chart is opinionated and self-contained. One release installs the
server, its three backends, the edge, the backup Garage, the operators it uses
and the bootstrap/migration Jobs. It also supports external PostgreSQL,
OpenSearch and S3 by disabling the bundled components.

Microwave's multi-replica topology over PostgreSQL is **experimental HA** and
has not been load-validated. The chart does not change that caveat; see
[Deployment §9](./deployment.md#9-ha-layout).

## How it works

```text
clients ──TLS──> Envoy Gateway ──> Microwave ×3 ──> PostgreSQL ×3 (CNPG)
                       (Gateway API)       ├─────────> OpenSearch ×3
                    └──> Garage ×3          │
                                   └─────────> Garage backup ×1  <── Velero,
                                                          CNPG Barman, rclone
```

- **Microwave** is stateless: users, organizations, keys, ACLs, OAuth tokens
  and sessions live in PostgreSQL; cookbook blobs in Garage; the search index in
  OpenSearch. A pod has an `emptyDir` data directory and shares only the pivotal
  key/password Secret. There are no sticky sessions.
- **PostgreSQL** is a three-instance CloudNativePG cluster: a primary, one
  synchronous standby and one asynchronous standby. The read-write Service
  follows the primary. Schema migrations run inside the server under an advisory
  lock, so replicas can start concurrently.
- **OpenSearch** is a derived three-node index. The security plugin is disabled
  because the server has no search-auth configuration; the cluster is not routed
  by the Gateway and a NetworkPolicy allows 9200 only from Microwave.
- **Garage** is the source S3 store: three nodes, one zone per pod,
  `replication_factor = 3`. The bootstrap Job waits for the nodes, assigns the
  layout through the admin API and creates the bucket and keys. The Gateway
  exposes the S3 API because the endpoint appears in presigned `/bookshelf` URLs.
- **Envoy Gateway** is the only public component. The chart renders a Gateway
  API `Gateway` with API/S3 listeners, two `HTTPRoute`s and an `EnvoyProxy`
  with two proxy replicas. It preserves `Host` and sets the `X-Forwarded-*`
  headers; the TLS Secret is reloaded by Envoy Gateway's SDS.
- **Backups**: Velero backs up Kubernetes objects; CloudNativePG archives WAL
  and base backups to a second, single-node Garage; an `rclone` CronJob mirrors
  the cookbook bucket; OpenSearch is rebuilt with `microwave-ctl reindex`.
- **Pivotal**: a post-install/post-upgrade/post-rollback Job registers the key
  and re-applies the password from the `microwave-pivotal` Secret.
- **Migrations**: a `pre-upgrade` (and `pre-rollback`) hook runs
  `microwave-server serve --check` with the new image before the rollout and can
  trigger a CNPG base backup first.

See the
[chart README](https://github.com/rmoriz/microwave-development/blob/main/charts/microwave/README.md)
for the request flow, the credential contract, backup/restore order and the
external-backend switches.

## Resource requirements

The chart sets requests for every bundled component, so pods are `Burstable`
rather than `BestEffort`. These are starting defaults, not a capacity plan:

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

The defaults sum to roughly **1.9 vCPU and 4.5 GiB of requests**, about
**20.25 GiB of memory limits** (burst ceilings, not reservations) and **114 GiB of PVCs**. The Velero
and CloudNativePG operator subcharts add their own overhead; budget about
1 vCPU and 1 GiB for them and the Kubernetes system pods, for roughly
**2.9 vCPU and 5.5 GiB of requests** in total.

- **Production HA minimum:** three worker nodes, each 4 vCPU / 8 GiB
  (12 vCPU / 24 GiB total) and roughly 130 GiB of storage for the default PVCs.
  Use 4 vCPU / 16 GiB per node for headroom and a real node-loss margin. The
  table lists requests; actual memory use is higher, especially for OpenSearch
  and the Envoy proxies.
  The chart's anti-affinity is preferred; make it required if replicas must not
  share a node. Reduce the `*.storage.size` values or use external S3 for a
  smaller volume.
- **Single-node demo:** 4 vCPU and 8 GiB with the slim profile (one of each
  backend). The full 3/3/3 topology with Envoy Gateway needs about 12 GiB of
  actual memory on one node. One node is not HA.

`objectStore.capacityBytes` (8 GiB by default) is the layout capacity assigned
to each source Garage node. Keep it below the data PVC. Because the source
cluster uses `replication_factor = 3`, the usable cookbook capacity is roughly
that per-node figure, not three times it.

## Applying the chart

Prerequisites: Kubernetes 1.29+, Helm 3.14+/4.x, a StorageClass, a TLS
certificate covering both hostnames (or cert-manager), and three or more nodes
for failure tolerance. Pods must be able to reach the S3 LoadBalancer address
(hairpin) or `microwave.hostAliases` must map it to the Envoy proxy Service.

```sh
helm dependency build charts/microwave
helm install microwave charts/microwave -n microwave --create-namespace \
  --set edge.tls.mode=secret \
  --set edge.hosts.api=chef.example.com \
  --set edge.hosts.s3=s3.example.com \
  --set edge.tls.secretName=chef-example-tls \
  --atomic --wait --timeout 15m
```

The Garage bucket is created by a regular Job; Microwave pods wait for it in an
init container, so `--wait` does not deadlock. `--atomic` rolls back if the
readiness checks fail.

Verify:

```sh
kubectl -n microwave get pods
kubectl -n microwave get cluster microwave-microwave-postgres
kubectl -n microwave get backupstoragelocation default       # Available
kubectl -n microwave get svc -l gateway.envoyproxy.io/owning-gateway-name=microwave-microwave-edge
curl -H 'Host: chef.example.com' http://127.0.0.1:8080/_status
```

`/_status` must show `chef_sql`, `bookshelf` and `chef_opensearch` as `pong`.

### GitOps

`secrets.mode: generate` uses Helm's `lookup`, which is empty under
`helm template`; a GitOps render would rotate credentials on every sync. Use
`secrets.mode: existing` and create the fixed Secrets yourself:
`microwave-pivotal`, `microwave-garage-credentials`, `microwave-garage-rpc` and
`microwave-garage-backup-rpc`. The chart README lists every key.

### Upgrades

`helm upgrade --atomic --wait --timeout 15m` runs the pre-upgrade migration
hook and the pivotal reconcile. Schema changes are forward-only: `helm rollback`
restores manifests, not the database. Upgrade the CNPG operator in its own
release/step, not in the same change as the server, because hooks run before
regular resources.

### Local profile

For Docker Desktop or kind, use plain HTTP on the edge and reduced storage:

```yaml
edge:
  service: {type: NodePort}
  hosts: {api: localhost, s3: s3.local}
  tls: {mode: disabled}
postgres: {instances: 1, storage: {size: 2Gi}}
opensearch: {singleNode: true, replicas: 1, persistence: {size: 2Gi}}
garage:
  deployment: {replicaCount: 1}
  garage: {replicationFactor: "1"}
  persistence: {meta: {size: 512Mi}, data: {size: 2Gi}}
garagebackup:
  persistence: {meta: {size: 512Mi}, data: {size: 2Gi}}
objectStore: {capacityBytes: 1610612736}
```

The S3 host must resolve to the Envoy proxy Service. Map `s3.local` to its
ClusterIP with `microwave.hostAliases` after install (the chart README shows the
commands). Use 4 vCPU and 8 GiB for the slim profile; `tls.mode=disabled` is for
local clusters only.

## Limits worth knowing

- One release per namespace: Garage/OpenSearch names and credential Secrets are
  fixed.
- OpenSearch runs without authentication and is internal-only; do not expose it.
- The backup Garage is a single node in the same cluster. Copy it off-site for
  real disaster recovery.
- `helm uninstall` leaves the Garage, CNPG, Velero, Gateway API and Envoy Gateway
CRDs behind.
- Readiness requires PostgreSQL and the object store, not OpenSearch: a search
  outage degrades search but keeps the API serving.
