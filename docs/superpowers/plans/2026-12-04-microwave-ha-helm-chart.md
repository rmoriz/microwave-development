# Microwave Server HA Helm Chart Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** One Helm chart that installs a 3-replica Microwave Server with CloudNativePG PostgreSQL, 3-node OpenSearch, 3-node source Garage, a 1-node backup Garage, a 2-replica Caddy edge, and a Velero backup plane, including pivotal bootstrap/sync and a pre-upgrade schema-migration hook.

**Architecture:** `charts/microwave` is a parent chart with five pinned dependencies (`cloudnative-pg`, `garage` twice, `opensearch`, `velero`) and its own templates for the server, edge, credentials, bootstrap/migration Jobs, PDBs and NetworkPolicies. Garage is the official chart installed under two aliases; the `garagenodes.deuxfleurs.fr` CRD is shipped once in `crds/`. PostgreSQL is a CNPG `Cluster` with Barman backups to the backup Garage. All chart-owned secrets are rendered once (`lookup`-guarded) or adopted from existing Secrets.

**Tech Stack:** Helm 4.3.2 (compatible with the v3 chart format), Kubernetes 1.29+, CloudNativePG 1.30.2, Garage 2.6.0, OpenSearch 3.10.1, Velero 1.18.2, Caddy 2, Python 3.13 (bootstrap Job only), Bash + `grep` for tests.

**Spec:** `docs/superpowers/specs/2026-12-04-microwave-ha-helm-chart-design.md`

## Global Constraints

- Chart version `0.1.0`, `appVersion: "0.8.0"`; default image `ghcr.io/rmoriz/microwave-server:0.8.0`.
- Pinned dependencies: `cloudnative-pg` 0.29.2, `garage` 0.10.7, `opensearch` 3.11.0, `velero` 12.2.5.
- One chart release per namespace: Garage and OpenSearch names are static (`microwave-garage`, `microwave-garage-backup`, `microwave-opensearch`) so Caddy and the server can reference them.
- Static chart-owned Secret names: `microwave-pivotal`, `microwave-garage-credentials`, `microwave-velero-credentials`.
- No credential is ever plaintext in `values.yaml`; values carry Secret names only.
- `microwave-server serve --check` is the migrate-and-exit entry point; there is no separate migrate command.
- Superuser name is fixed to `pivotal`; the key file is `<dataDir>/pivotal.pem`.
- PostgreSQL must be reached through the CNPG `<cluster>-app` `uri` key with `sslmode=verify-full`; never assemble a password into a ConfigMap.
- OpenSearch runs with the security plugin disabled behind a default-deny NetworkPolicy and is never routed by Caddy.
- The source Garage S3 endpoint is the public `https://<caddy.hosts.s3>`; the server reaches it through Caddy (presigned URLs demand one name).
- Every Job that mutates the database is idempotent; migrations run in a `pre-upgrade` hook, Garage bootstrap in a regular Job.
- `helm lint --strict` and `scripts/test-chart.sh` must pass at every commit.

## Review Focus

1. `helm install --wait` deadlocks when the Garage bucket does not exist yet (Helm waits for pod readiness before post-install hooks). Pinned by the task 6 assertions: Garage bootstrap has no hook annotation, and the Microwave pod has a `wait-for-object-store` initContainer.
2. A GitOps render (`helm template`, no `lookup`) regenerates every credential and silently breaks the stack. Pinned by task 2: `secrets.mode: existing` renders no credential Secret and fails when a name is missing.
3. A backend outage crashloops all server replicas because liveness probes the dependency-aware endpoint. Pinned by task 2: liveness is TCP, readiness is `/_status`.
4. Server-side S3 calls cannot reach the public S3 name (no LB hairpin), so every cookbook read fails. Pinned by task 4/6: `externalTrafficPolicy: Cluster`, explicit `hostAliases` support, and the endpoint rendered from the Caddy host.
5. Rotating the pivotal key or password never reaches the database because a Secret mount alone does nothing. Pinned by task 3: the reconcile Job always runs `user-edit` and adds the key with `add-user-key`.

---

### Task 1: Chart skeleton, pinned dependencies, values, test harness, CI

**Files:**
- Create: `charts/microwave/Chart.yaml`
- Create: `charts/microwave/Chart.lock` (generated)
- Create: `charts/microwave/values.yaml`
- Create: `charts/microwave/values.schema.json`
- Create: `charts/microwave/.helmignore`
- Create: `charts/microwave/templates/_helpers.tpl`
- Create: `charts/microwave/templates/NOTES.txt`
- Create: `scripts/test-chart.sh`
- Modify: `.github/workflows/ci.yml`
- Modify: `.gitignore`

**Interfaces:**
- Consumes: nothing.
- Produces: helper names `microwave.fullname`, `microwave.name`, `microwave.labels`, `microwave.selectorLabels`, `microwave.postgresName`, `microwave.garageSourceName`, `microwave.garageBackupName`, `microwave.opensearchURL`, `microwave.secretsMode`, `microwave.pivotalSecretName`, `microwave.garageSecretName`, `microwave.veleroSecretName`; script functions `render`, `render_only`, `assert_has`, `assert_not`, `assert_count`, `fail`.

- [ ] **Step 1: Write the failing test harness**

Create `scripts/test-chart.sh`:

```bash
#!/usr/bin/env bash
set -euo pipefail

CHART="charts/microwave"
RELEASE="test"
NS="microwave"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

fail() { echo "FAIL: $*" >&2; exit 1; }

render() {
  local name=$1; shift
  helm template "$RELEASE" "$CHART" --namespace "$NS" "$@" >"$WORK/$name.yaml"
}

render_only() {
  local name=$1 tpl=$2; shift 2
  helm template "$RELEASE" "$CHART" --namespace "$NS" --show-only "$tpl" "$@" >"$WORK/$name.yaml"
}

assert_has()    { grep -Eq -- "$2" "$WORK/$1.yaml" || fail "$1: missing /$2/"; }
assert_not()    { ! grep -Eq -- "$2" "$WORK/$1.yaml" || fail "$1: unexpected /$2/"; }
assert_count()  {
  local n
  n=$(grep -Ec -- "$2" "$WORK/$1.yaml" || true)
  [ "$n" -eq "$3" ] || fail "$1: expected $3 of /$2/, found $n"
}

test_skeleton() {
  helm show chart "$CHART" | grep -Eq '^name: microwave'
  helm show chart "$CHART" | grep -Eq '^version: 0\.1\.0'
}

main() {
  helm dependency build "$CHART" >/dev/null
  helm lint --strict "$CHART"
  for t in $(declare -F | awk '{print $3}' | grep '^test_'); do
    echo "== $t"
    "$t"
  done
  echo "chart tests passed"
}

main "$@"
```

- [ ] **Step 2: Run it to verify it fails**

Run: `chmod +x scripts/test-chart.sh && ./scripts/test-chart.sh`
Expected: FAIL — `charts/microwave/Chart.yaml` does not exist.

- [ ] **Step 3: Create the chart metadata and values**

`Chart.yaml` uses these dependencies, in this order, with these aliases and conditions:

```yaml
apiVersion: v2
name: microwave
description: HA Microwave Server with CloudNativePG, OpenSearch, Garage, Caddy and Velero
type: application
version: 0.1.0
appVersion: "0.8.0"
dependencies:
  - name: cloudnative-pg
    alias: cnpg
    version: 0.29.2
    repository: https://cloudnative-pg.github.io/charts
    condition: cnpg.enabled
  - name: garage
    version: 0.10.7
    repository: https://garagehq.deuxfleurs.fr/_helm
    condition: garage.enabled
  - name: garage
    alias: garageBackup
    version: 0.10.7
    repository: https://garagehq.deuxfleurs.fr/_helm
    condition: garageBackup.enabled
  - name: opensearch
    version: 3.11.0
    repository: https://opensearch-project.github.io/helm-charts/
    condition: opensearch.enabled
  - name: velero
    version: 12.2.5
    repository: https://vmware-tanzu.github.io/helm-charts
    condition: velero.enabled
```

`values.yaml` must contain at least these keys with these defaults (nested subchart values are passed through as-is):

```yaml
image: {repository: ghcr.io/rmoriz/microwave-server, tag: "0.8.0", pullPolicy: IfNotPresent}
replicas: 3
secrets:
  mode: generate
  existingSecrets: {pivotal: "", garage: "", velero: ""}
pivotal:
  mode: inherit
  pruneOtherKeys: false
  rotationNonce: ""
  sync: {enabled: false, schedule: "*/30 * * * *"}
  jobImage: ""
config:
  server: {workerThreads: 0, defaultOrgname: ""}
  database: {poolSize: 10}
  search: {timeoutMs: 30000, strictResultAcls: true}
  auth: {skewSeconds: 900}
  limits: {enabled: true}
  mail: {}
  otel: {}
extraConfig: ""
microwave:
  dataDir: /var/lib/microwave
  configPath: /etc/microwave/microwave.toml
  hostAliases: []
  resources: {}
cnpg: {enabled: true}
postgres:
  provision: true
  instances: 3
  storage: {size: 20Gi, storageClass: ""}
  resources: {}
  tls: {mode: verify-full}
  backup:
    enabled: true
    schedule: "0 2 * * *"
    retentionPolicy: "30d"
    addressingStyle: path
    bucket: cnpg
    prefix: microwave
upgrade:
  backupBeforeMigration: {enabled: true, required: false, timeoutSeconds: 900}
opensearch:
  enabled: true
  clusterName: microwave-opensearch
  masterService: microwave-opensearch-master
  replicas: 3
  singleNode: false
  persistence: {enabled: true, size: 20Gi, storageClass: ""}
  resources: {}
  opensearchJavaOpts: "-Xms512M -Xms512M"
  securityConfig: {enabled: false}
  config:
    opensearch.yml: |
      plugins.security.disabled: true
  extraEnvs:
    - {name: DISABLE_SECURITY_PLUGIN, value: "true"}
    - {name: DISABLE_INSTALL_DEMO_CONFIG, value: "true"}
  antiAffinity: soft
  podAnnotations:
    backup.velero.io/backup-volumes-excludes: microwave-opensearch-master
garage:
  enabled: true
  fullnameOverride: microwave-garage
  deployment: {kind: StatefulSet, replicaCount: 3, podManagementPolicy: Parallel}
  garage:
    replicationFactor: "3"
    singleNode: false
    kubernetesSkipCrd: true
    noClusterRole: true
  persistence:
    enabled: true
    meta: {size: 1Gi}
    data: {size: 100Gi}
  service: {admin: {enabled: false}}
  environment:
    - name: GARAGE_ADMIN_TOKEN
      valueFrom: {secretKeyRef: {name: microwave-garage-credentials, key: sourceAdminToken}}
  podAnnotations:
    backup.velero.io/backup-volumes-excludes: "meta,data"
garageBackup:
  enabled: true
  fullnameOverride: microwave-garage-backup
  deployment: {kind: StatefulSet, replicaCount: 1}
  garage:
    replicationFactor: "1"
    singleNode: true
    kubernetesSkipCrd: true
    noClusterRole: true
  persistence:
    enabled: true
    meta: {size: 1Gi}
    data: {size: 100Gi}
  service: {admin: {enabled: false}}
  environment:
    - name: GARAGE_ADMIN_TOKEN
      valueFrom: {secretKeyRef: {name: microwave-garage-credentials, key: backupAdminToken}}
  podAnnotations:
    backup.velero.io/backup-volumes-excludes: "meta,data"
objectStore: {bucket: chef-cookbooks, pathStyle: true}
caddy:
  enabled: true
  replicas: 2
  image: {repository: caddy, tag: "2.10-alpine", pullPolicy: IfNotPresent}
  hosts: {api: chef.example.com, s3: s3.example.com}
  tls: {mode: secret, secretName: "", email: ""}
  trustedProxyCIDRs: ["10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16"]
  service: {type: LoadBalancer, externalTrafficPolicy: Cluster, annotations: {}}
  resources: {}
backup:
  velero: {enabled: true, schedule: "0 1 * * *", ttl: "720h", bucket: velero}
  sourceGarage: {enabled: true, schedule: "0 * * * *", image: "rclone/rclone:1.71.0"}
velero:
  enabled: true
  deployNodeAgent: true
  snapshotsEnabled: false
  credentials: {useSecret: false}
  configuration:
    backupStorageLocation:
      - name: default
        provider: aws
        bucket: velero
        default: true
        credential: {name: microwave-velero-credentials, key: cloud}
        config:
          region: garage
          s3Url: http://microwave-garage-backup:3900
          s3ForcePathStyle: "true"
networkPolicy: {enabled: true}
```

`.helmignore` excludes `tests/`, `.git*`, `*.md` (README is still packaged? No — keep `README.md`, exclude only `tests/`).

`values.schema.json` validates our own top level only, with `"additionalProperties": true` so subchart values pass: enums for `secrets.mode` (`generate|existing`), `pivotal.mode` (`inherit|generate|existing`), `caddy.tls.mode` (`secret|certManager|internal`), `postgres.tls.mode` (`verify-full|disabled`), `postgres.backup.addressingStyle` (`auto|path|virtual`), and `replicas`/`postgres.instances` as integers >= 1.

- [ ] **Step 4: Add helpers and NOTES**

`_helpers.tpl` defines the names from the Interfaces block. `microwave.fullname` follows the standard truncate-63 pattern; `microwave.postgresName` is `<fullname>-postgres`; `microwave.opensearchURL` is `http://{{ .Values.opensearch.clusterName }}-master:9200`; `microwave.secretsMode` returns `.Values.secrets.mode`; the secret-name helpers return the static names in generate mode and `.Values.secrets.existingSecrets.*` (with `required`) in existing mode.

`NOTES.txt` prints: the API and S3 hosts, the `kubectl -n <ns> get cluster <postgresName>` command, the leftover CRDs on uninstall, and the GitOps warning that `secrets.mode` must be `existing` under `helm template`.

- [ ] **Step 5: Ignore the dependency cache and add the CI job**

Append to `.gitignore`:

```
/charts/microwave/charts/
```

In `.github/workflows/ci.yml`, add `chart: ${{ steps.filter.outputs.chart }}` to the `changes` outputs, add to the filter:

```yaml
            chart:
              - 'charts/**'
              - 'scripts/test-chart.sh'
```

and add a job after `claims`:

```yaml
  chart:
    needs: changes
    if: needs.changes.outputs.chart == 'true'
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@v7
      - uses: azure/setup-helm@v4
        with:
          version: v4.3.2
      - run: ./scripts/test-chart.sh
```

- [ ] **Step 6: Run the tests**

Run: `./scripts/test-chart.sh`
Expected: `chart tests passed` (minimal render is empty, lint is clean, dependency build works). Then run `python3 -m unittest scripts/tests/test_workflow_gates.py` — expected PASS, the chart job runs no cargo.

- [ ] **Step 7: Commit**

```bash
git add charts/microwave scripts/test-chart.sh .github/workflows/ci.yml .gitignore
git commit -m "feat(chart): scaffold HA microwave chart with pinned backends"
```

---

### Task 2: Microwave configuration, pivotal Secret, Deployment, Service, PDB

**Files:**
- Create: `charts/microwave/templates/secret-pivotal.yaml`
- Create: `charts/microwave/templates/configmap-microwave.yaml`
- Create: `charts/microwave/templates/deployment-microwave.yaml`
- Create: `charts/microwave/templates/service-microwave.yaml`
- Create: `charts/microwave/templates/pdb-microwave.yaml`
- Create: `charts/microwave/templates/networkpolicy-microwave.yaml`
- Modify: `scripts/test-chart.sh`

**Interfaces:**
- Consumes: helpers from task 1.
- Produces: Secret `microwave-pivotal` keys `pivotal.pem`, `pivotal.password`; ConfigMap `<fullname>-config` key `microwave.toml`; Service `<fullname>` port 8000; Deployment `<fullname>`.

- [ ] **Step 1: Add the failing assertions**

Append to `scripts/test-chart.sh`:

```bash
test_microwave() {
  render default
  render_only mw templates/deployment-microwave.yaml
  assert_has mw 'kind: Deployment'
  assert_count mw 'replicas: 3' 1
  assert_has default 'name: test-microwave-pivotal'
  assert_has default 'pivotal.pem:'
  assert_has default 'pivotal.password:'
  assert_has default 'kind: PodDisruptionBudget'
  assert_has default 'minAvailable: 2'
  assert_has mw 'initContainers:'
  assert_has mw 'name: wait-for-object-store'
  assert_has mw 'livenessProbe:'
  assert_has mw 'tcpSocket:'
  assert_has mw 'readinessProbe:'
  assert_has mw 'path: /_status'
  assert_has mw 'mountPath: /var/lib/microwave/pivotal.pem'
  assert_has mw 'subPath: pivotal.pem'
  assert_has mw 'MW_SERVER__TRUSTED_PROXIES'
  assert_has mw 'MW_OBJECT_STORE__ENDPOINT'
  assert_has mw 'https://s3.example.com'
  assert_has mw 'MW_SEARCH__URL'
  assert_has mw 'http://microwave-opensearch-master:9200'
  assert_has mw 'topologySpreadConstraints:'
}

test_secrets_existing() {
  render existing \
    --set secrets.mode=existing \
    --set secrets.existingSecrets.pivotal=legacy-pivotal \
    --set secrets.existingSecrets.garage=legacy-garage \
    --set secrets.existingSecrets.velero=legacy-velero
  assert_has existing 'name: legacy-pivotal'
  assert_not existing 'name: microwave-pivotal'
  if helm template test charts/microwave --namespace microwave \
      --set secrets.mode=existing >/dev/null 2>&1; then
    fail "existing mode without names must fail render"
  fi
}
```

- [ ] **Step 2: Run to verify failure**

Run: `./scripts/test-chart.sh`
Expected: FAIL — no Deployment.

- [ ] **Step 3: Implement the Secret, ConfigMap and Deployment**

`secret-pivotal.yaml`: render only when `microwave.pivotalSecretName` is chart-owned and `lookup` returns nothing. Data uses `genPrivateKey "rsa"` (PKCS#1 is accepted by `parse_private_key_pem`) and `randAlphaNum 32`; annotation `helm.sh/resource-policy: keep` is **not** used (the Secret must be managed for rotation). In existing mode render nothing.

`configmap-microwave.yaml`: render TOML with `paths.data_dir`, `server.bind = "0.0.0.0:8000"`, `server.worker_threads`, `server.public_url = "https://{{ .Values.caddy.hosts.api }}"` (unless `config.server.publicUrl` is set), `server.trusted_proxies` joined from `caddy.trustedProxyCIDRs`, `database.driver = "postgres"` and `database.pool_size`, `search.backend = "opensearch"` and `search.url` from the helper (or `external.opensearch.url`), and `object_store` with `backend = "garage"`, `bucket`, `endpoint = "https://<caddy.hosts.s3>"`, `region = "garage"`, `path_style = true`. Append `extraConfig` verbatim at the end. Never render credentials.

`deployment-microwave.yaml`:
- `replicas: {{ .Values.replicas }}`, `strategy.rollingUpdate.maxUnavailable: 0`, `maxSurge: 1`.
- Pod labels from `microwave.selectorLabels`, plus `checksum/config` over the ConfigMap and `checksum/pivotal` over `pivotal.rotationNonce`.
- `podAntiAffinity` preferred on `kubernetes.io/hostname` and `topologySpreadConstraints` (maxSkew 1, `ScheduleAnyway`).
- `securityContext`: `runAsNonRoot: true`, `runAsUser: 10001`, `runAsGroup: 10001`, `fsGroup: 10001`.
- `emptyDir: {}` at `/var/lib/microwave`, plus two `secret` volumes mounted with `subPath` `pivotal.pem` and `pivotal.password` (read-only).
- Init container `wait-for-object-store` using the same image: `sh -ec 'until curl -fsS -o /dev/null "$ENDPOINT"; do sleep 2; done'` with `ENDPOINT` set to the S3 bucket URL and a bounded retry count (60).
- Container env: `MW_CONFIG`, `MW_SERVER__BIND` (optional), `MW_DATABASE__BASE_URL` from `secretKeyRef` on `<postgresName>-app` key `uri` (or on `external.postgres.urlSecret` key `uri` when `external.postgres.enabled`), `MW_DATABASE__URL` value `"$(MW_DATABASE__BASE_URL)?sslmode=verify-full&sslrootcert=/etc/microwave/pg/ca.crt"` when `postgres.tls.mode` is `verify-full`, `MW_OBJECT_STORE__ACCESS_KEY`/`SECRET_KEY` from `microwave-garage-credentials` keys `appAccessKey`/`appSecretKey`, `RUST_LOG`.
- Mount `<postgresName>-ca` key `ca.crt` at `/etc/microwave/pg/ca.crt` when TLS is on.
- Render `hostAliases` from `microwave.hostAliases` verbatim (empty by default).
- Liveness `tcpSocket: 8000`; readiness `httpGet /_status` on 8000 (period 5, failureThreshold 3); startup `httpGet /_status` failureThreshold 40, period 3.
- `terminationGracePeriodSeconds: 30`, `topologySpreadConstraints`, `nodeSelector`/`tolerations`/`affinity` for NodePort? No: `priorityClassName`, `resources` from values.

Service: ClusterIP, port 8000, selector from the labels. PDB: `minAvailable: 2`.
`networkpolicy-microwave.yaml` (when `networkPolicy.enabled`): ingress to 8000
only from pods labelled `app.kubernetes.io/name: caddy` and
`app.kubernetes.io/instance: <release>`, plus node IPs for kubelet probes when
`networkPolicy.allowProbes` is true (default true, modeled as a second ingress
rule on 8000 from the node CIDRs value). Egress is allowed in phase 1.

- [ ] **Step 4: Run the tests**

Run: `./scripts/test-chart.sh`
Expected: PASS. If `helm template` complains that `<postgresName>-app` or the CA Secret is missing, that is fine at render time — Kubernetes resolves Secret references at pod start.

- [ ] **Step 5: Commit**

```bash
git add charts/microwave/templates scripts/test-chart.sh
git commit -m "feat(chart): add microwave deployment with pivotal secret and probes"
```

---

### Task 3: Pivotal reconcile Job and optional CronJob

**Files:**
- Create: `charts/microwave/templates/jobs/pivotal-reconcile.yaml`
- Create: `charts/microwave/templates/jobs/pivotal-script.yaml`
- Modify: `scripts/test-chart.sh`

**Interfaces:**
- Consumes: `microwave-pivotal` Secret, `<fullname>-config` ConfigMap, `microwave-garage-credentials`.
- Produces: a Job named `<fullname>-pivotal-reconcile-<revision>` with hook annotations, and optionally a CronJob `<fullname>-pivotal-sync`.

- [ ] **Step 1: Add the failing assertions**

```bash
test_pivotal_reconcile() {
  render default
  render_only reconcile templates/jobs/pivotal-reconcile.yaml
  assert_has reconcile 'helm.sh/hook: post-install,post-upgrade'
  assert_has reconcile 'helm.sh/hook-delete-policy: before-hook-creation'
  assert_has reconcile 'microwave-ctl'
  assert_has reconcile 'user-edit'
  assert_has reconcile 'add-user-key'
  assert_has reconcile 'list-user-keys'
  assert_has reconcile 'openssl'
  assert_has reconcile 'mountPath: /var/lib/microwave/pivotal.pem'
  assert_has reconcile 'MW_DATABASE__URL'
  assert_has default 'kind: CronJob' # disabled by default
  assert_not default 'name: test-microwave-pivotal-sync'
}
```

The last two assertions document that the CronJob is off by default; enable it with `--set pivotal.sync.enabled=true` in a second render and assert `kind: CronJob` appears.

- [ ] **Step 2: Run to verify failure**

Run: `./scripts/test-chart.sh`
Expected: FAIL — no template.

- [ ] **Step 3: Implement the script ConfigMap and both workloads**

`pivotal-script.yaml` holds `sync.sh` with `set -eu` and this sequence:

1. Retry `microwave-ctl --config "$MW_CONFIG" status` up to 60 times, 2 s apart.
2. Derive `/tmp/pivotal.pub` with `openssl rsa -in /secrets/pivotal.pem -pubout` (fail with a clear message if `openssl` is absent).
3. `microwave-ctl user-list | grep -qx pivotal`; if absent, run `user-create pivotal --password "$(cat /secrets/pivotal.password)" --public-key-path /tmp/pivotal.pub`.
4. `keys=$(microwave-ctl list-user-keys pivotal --verbose | tr -d '[:space:]')`; `pub=$(tr -d '[:space:]' </tmp/pivotal.pub)`; if `case` does not match, run `add-user-key pivotal --public-key-path /tmp/pivotal.pub`.
5. If `pivotal.pruneOtherKeys` is true, list keys and delete every key whose name is not the new fingerprint **after** step 4.
6. Always run `user-edit pivotal --input /tmp/edit.json` where `edit.json` is `printf '{"password":"%s"}' "$(cat /secrets/pivotal.password)"`.
7. Print `pivotal sync ok` on success.

The Job mounts the script ConfigMap at `/scripts`, the pivotal Secret at `/secrets`, the config at `/etc/microwave/microwave.toml`, and the CNPG CA when TLS is on. Hook annotations: `post-install,post-upgrade`, `hook-weight: 10`, `hook-delete-policy: before-hook-creation`, `backoffLimit: 2`, `activeDeadlineSeconds: 900`. The same script is used by the CronJob when `pivotal.sync.enabled` is true.

- [ ] **Step 4: Run the tests**

Run: `./scripts/test-chart.sh`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add charts/microwave/templates/jobs scripts/test-chart.sh
git commit -m "feat(chart): reconcile the pivotal superuser key and password"
```

---

### Task 4: Caddy edge (ConfigMap, Deployment, Service, PDB)

**Files:**
- Create: `charts/microwave/templates/caddy/configmap.yaml`
- Create: `charts/microwave/templates/caddy/deployment.yaml`
- Create: `charts/microwave/templates/caddy/service.yaml`
- Create: `charts/microwave/templates/caddy/pdb.yaml`
- Create: `charts/microwave/templates/networkpolicy-caddy.yaml`
- Modify: `scripts/test-chart.sh`

**Interfaces:**
- Consumes: `<fullname>:8000`, `microwave-garage:3900`.
- Produces: Service `<fullname>-caddy` (LoadBalancer 80/443), Deployment `<fullname>-caddy` (2 replicas).

- [ ] **Step 1: Add assertions**

```bash
test_caddy() {
  render default
  render_only caddy templates/caddy/deployment.yaml
  render_only caddysvc templates/caddy/service.yaml
  render_only caddypdb templates/caddy/pdb.yaml
  assert_count caddy 'replicas: 2' 1
  assert_has caddy 'name: test-microwave-caddy'
  assert_has caddy 'reverse_proxy test-microwave:8000'
  assert_has caddy 'reverse_proxy microwave-garage:3900'
  assert_has caddy 'X-Forwarded-Proto'
  assert_has caddy 'X-Forwarded-Host'
  assert_has caddysvc 'type: LoadBalancer'
  assert_has caddysvc 'externalTrafficPolicy: Cluster'
  assert_has caddypdb 'minAvailable: 1'
  assert_has caddy 'checksum/caddyfile'
}
```

- [ ] **Step 2: Run to verify failure**

Run: `./scripts/test-chart.sh`
Expected: FAIL.

- [ ] **Step 3: Implement**

Caddyfile in a ConfigMap:

```
{
  auto_https off
}
http://{$API_HOST} {
  encode gzip
  reverse_proxy {$API_UPSTREAM} {
    header_up Host {host}
    header_up X-Forwarded-Host {host}
    header_up X-Forwarded-Proto {scheme}
    header_up X-Forwarded-For {remote_host}
  }
  log
}
http://{$S3_HOST} {
  encode gzip
  reverse_proxy {$S3_UPSTREAM}
  request_body { max_size 1GB }
}
```

Because TLS terminates at Caddy with an operator-provided certificate, configure `servers :443` with `tls` directives only when `caddy.tls.mode` is `secret`/`certManager`; the plan's test only requires the reverse-proxy lines. Mount the TLS Secret at `/etc/caddy/tls` and reference `tls /etc/caddy/tls/tls.crt /etc/caddy/tls/tls.key` when set. When `caddy.tls.mode: certManager`, render a `cert-manager.io/v1 Certificate` for both hosts with `secretName: <fullname>-caddy-tls`; add `assert_has default 'kind: Certificate'` in that variant only.

Deployment: 2 replicas, `checksum/caddyfile` annotation, `containerPort` 80/443, readiness `httpGet /` with `Host: <api host>`, liveness `tcpSocket 443`, PDB `minAvailable: 1`, hostname spread, env `API_HOST`, `S3_HOST`, `API_UPSTREAM`, `S3_UPSTREAM`.

`networkpolicy-caddy.yaml`: ingress to 80/443 from anywhere (the edge is the
only intentionally public component).

- [ ] **Step 4: Run tests**

Run: `./scripts/test-chart.sh`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add charts/microwave/templates/caddy scripts/test-chart.sh
git commit -m "feat(chart): add the Caddy edge for the API and S3 hosts"
```

---

### Task 5: CloudNativePG Cluster, TLS and Barman backups

**Files:**
- Create: `charts/microwave/templates/postgres/cluster.yaml`
- Create: `charts/microwave/templates/postgres/scheduled-backup.yaml`
- Modify: `scripts/test-chart.sh`

**Interfaces:**
- Consumes: `microwave-garage-credentials` keys `cnpgAccessKey`/`cnpgSecretKey`; `postgres.*` values.
- Produces: `Cluster` `<fullname>-postgres`, Services `<fullname>-postgres-rw`/`-ro`, Secret `<fullname>-postgres-app` with `uri`.

- [ ] **Step 1: Add assertions**

```bash
test_postgres() {
  render default
  render_only pg templates/postgres/cluster.yaml
  render_only pgsched templates/postgres/scheduled-backup.yaml
  assert_has pg 'kind: Cluster'
  assert_has pg 'instances: 3'
  assert_has pg 'database: microwave'
  assert_has pg 'owner: microwave'
  assert_has pg 's3AddressingStyle: path'
  assert_has pg 'destinationPath: s3://cnpg/microwave'
  assert_has pg 'endpointURL: http://microwave-garage-backup:3900'
  assert_has pg 'enablePodAntiAffinity: true'
  assert_has pg 'backup.velero.io/backup-volumes-excludes: pgdata'
  assert_has pgsched 'kind: ScheduledBackup'
  assert_has pgsched 'schedule: "0 2 * * *"'
}

test_postgres_external() {
  render ext --set external.postgres.enabled=true \
    --set external.postgres.urlSecret=pg-url --set postgres.provision=false
  assert_not ext 'kind: Cluster'
  assert_has ext 'name: pg-url'
  assert_has ext 'key: uri'
}
```

- [ ] **Step 2: Run to verify failure**

Run: `./scripts/test-chart.sh`
Expected: FAIL.

- [ ] **Step 3: Implement the Cluster**

`Cluster` spec: `instances`, `storage`, `resources`, `bootstrap.initdb.database: microwave`, `owner: microwave`, `postgresql.parameters.max_connections` computed as `(replicas + 2) * pool_size + 20` (string), `affinity.enablePodAntiAffinity: true`, `topologyKey: kubernetes.io/hostname`, `podAntiAffinityType: preferred`, `inheritedMetadata.annotations."backup.velero.io/backup-volumes-excludes": pgdata`, and — when `postgres.backup.enabled` — `backup.retentionPolicy` plus `barmanObjectStore` with `destinationPath: s3://<bucket>/<prefix>`, `endpointURL` (bundled: `http://microwave-garage-backup:3900`; external: from values), `s3AddressingStyle`, `s3Credentials.accessKeyId/secretAccessKey` from the credentials Secret, and `wal/data.compression: gzip`.

`ScheduledBackup` spec: `schedule`, `backupOwnerReference: cluster`, `cluster.name` and `method: barmanObjectStore`.

When `postgres.provision` is false, render neither object. When `postgres.tls.mode: disabled`, add `postgresql.pg_hba` entries (`host all all all scram-sha-256`) and skip the CA mount in the Deployment (task 2 must read the same value; implement the conditional there too).

- [ ] **Step 4: Run tests**

Run: `./scripts/test-chart.sh`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add charts/microwave/templates/postgres scripts/test-chart.sh
git commit -m "feat(chart): provision HA postgres with barman backups"
```

---

### Task 6: Garage (source + backup), CRD, credentials and bootstrap Jobs

**Files:**
- Create: `charts/microwave/crds/garagenodes.deuxfleurs.fr.yaml`
- Create: `charts/microwave/templates/secret-garage-credentials.yaml`
- Create: `charts/microwave/templates/jobs/garage-script.yaml`
- Create: `charts/microwave/templates/jobs/garage-bootstrap.yaml`
- Create: `charts/microwave/templates/jobs/garage-backup-bootstrap.yaml`
- Create: `charts/microwave/templates/networkpolicy-garage.yaml`
- Modify: `scripts/test-chart.sh`

**Interfaces:**
- Consumes: the `garage`/`garageBackup` subcharts.
- Produces: Secret `microwave-garage-credentials` with keys `sourceAdminToken`, `backupAdminToken`, `appAccessKey`, `appSecretKey`, `cnpgAccessKey`, `cnpgSecretKey`, `veleroAccessKey`, `veleroSecretKey`, `rcloneSourceAccessKey`, `rcloneSourceSecretKey`, `rcloneDestAccessKey`, `rcloneDestSecretKey`.

- [ ] **Step 1: Add assertions**

```bash
test_garage() {
  render default
  assert_has default 'name: microwave-garage'
  assert_has default 'name: microwave-garage-backup'
  assert_has default 'replication_factor = 3'
  assert_has default 'replication_factor = 1'
  assert_has default 'name: GARAGE_ADMIN_TOKEN'
  assert_has default 'key: sourceAdminToken'
  assert_has default 'key: backupAdminToken'
  assert_has default 'skip_crd = true'
}

test_garage_bootstrap() {
  render_only boot templates/jobs/garage-bootstrap.yaml
  render_only bootbackup templates/jobs/garage-backup-bootstrap.yaml
  assert_not boot 'helm.sh/hook'
  assert_not bootbackup 'helm.sh/hook'
  assert_has boot 'python3'
  assert_has boot '/v2/GetClusterStatus'
  assert_has boot '/v2/UpdateClusterLayout'
  assert_has boot '/v2/ApplyClusterLayout'
  assert_has boot '/v2/CreateBucket'
  assert_has boot '/v2/ImportKey'
  assert_has boot '/v2/AllowBucketKey'
  assert_has boot 'microwave-garage-credentials'
  assert_has bootbackup 'microwave-garage-backup'
  render crds --include-crds
  assert_has crds 'name: garagenodes.deuxfleurs.fr'
}
```

- [ ] **Step 2: Run to verify failure**

Run: `./scripts/test-chart.sh`
Expected: FAIL.

- [ ] **Step 3: Implement the CRD, credentials Secret and bootstrap Jobs**

Copy the 43-line CRD from
`https://raw.githubusercontent.com/deuxfleurs-org/garage/main-v2/script/k8s/crd/garagenodes.deuxfleurs.fr.yaml`
into `crds/garagenodes.deuxfleurs.fr.yaml` verbatim (group `deuxfleurs.fr`, kind `GarageNode`, namespaced, v1, fields `address`/`hostname`/`port`).

`secret-garage-credentials.yaml`: in generate mode render only when
`lookup "v1" "Secret" .Release.Namespace "microwave-garage-credentials"` is
empty. Access key IDs are `GK` + 22 uppercase alphanumerics; secrets are 32
random alphanumerics; admin tokens are 32 random alphanumerics. Existing mode
renders nothing and uses `secrets.existingSecrets.garage`.

`garage-script.yaml` holds `bootstrap.py`, stdlib only:

```python
# reads env: ADMIN_TOKEN, BASE (http://microwave-garage), PODS (space separated pod names),
#            CAPACITY_BYTES, ZONE_PREFIX, BUCKET, ACCESS_KEY_ID, SECRET_ACCESS_KEY, PERMISSIONS
# GET  /v2/GetClusterStatus -> nodes[].id, .hostname, .isUp
# GET  /v2/GetClusterLayout -> version, roles[].id/.zone/.capacity
# POST /v2/UpdateClusterLayout {"roles":[{"id":..., "zone":..., "capacity":bytes, "tags":[]}]}
# POST /v2/ApplyClusterLayout {"version": update_response["version"] + 1}
# GET  /v2/ListBuckets -> [{"id":..., "globalAliases":[...]}]
# POST /v2/CreateBucket {"globalAlias": bucket}
# GET  /v2/ListKeys -> [{"id":..., "name":...}]
# POST /v2/ImportKey {"accessKeyId":..., "secretAccessKey":..., "name":...}
# POST /v2/AllowBucketKey {"bucketId":..., "accessKeyId":..., "permissions":{"read":true,"write":true,"owner":true}}
```

Poll `<pod>.<fullname>-headless:3903/v2/GetClusterStatus` until all expected
node IDs are present and `isUp`, with a 300 s timeout. Only call
`UpdateClusterLayout` when a node is missing, or its zone/capacity differs.
After applying, poll `GetClusterStatus` until the new layout version is visible.

`garage-bootstrap.yaml` is a regular Job (`restartPolicy: Never`,
`backoffLimit: 6`, `activeDeadlineSeconds: 900`) running
`python:3.13-alpine` with the script ConfigMap, the credentials Secret and env
`BASE=http://microwave-garage`, `PODS=microwave-garage-0 …-2`,
`CAPACITY_BYTES` from `objectStore.capacityBytes` (default `10737418240`),
`ZONE_PREFIX=dc1`, `BUCKET=chef-cookbooks`, the app key, and owner/read/write
permissions. `garage-backup-bootstrap.yaml` is the same shape for
`microwave-garage-backup` with `PODS=microwave-garage-backup-0`, no layout call
(`singleNode` handles it), and creates `velero`, `cnpg`, `garage-mirror` with the
matching keys.

`networkpolicy-garage.yaml`: allow 3900/3901/3903 only from Caddy pods, the
Microwave pods, the bootstrap Jobs, rclone and same-instance peers.

- [ ] **Step 4: Run tests**

Run: `./scripts/test-chart.sh`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add charts/microwave/crds charts/microwave/templates charts/microwave/values.yaml scripts/test-chart.sh
git commit -m "feat(chart): deploy garage source and backup with admin-api bootstrap"
```

---

### Task 7: OpenSearch wiring and network policy

**Files:**
- Create: `charts/microwave/templates/networkpolicy-opensearch.yaml`
- Modify: `charts/microwave/templates/configmap-microwave.yaml` (external switch)
- Modify: `scripts/test-chart.sh`

**Interfaces:**
- Consumes: `opensearch.*` subchart values.
- Produces: service `microwave-opensearch-master:9200`; no Caddy route.

- [ ] **Step 1: Add assertions**

```bash
test_opensearch() {
  render default
  assert_has default 'name: microwave-opensearch-master'
  assert_has default 'plugins.security.disabled: true'
  assert_has default 'name: DISABLE_SECURITY_PLUGIN'
  assert_not default 'opensearch.example.com'
}

test_opensearch_external() {
  render search --set opensearch.enabled=false \
    --set external.opensearch.enabled=true \
    --set external.opensearch.url=http://search.example:9200
  assert_has search 'MW_SEARCH__URL'
  assert_has search 'http://search.example:9200'
  assert_not search 'kind: StatefulSet'
}
```

- [ ] **Step 2: Run to verify failure**

Run: `./scripts/test-chart.sh`
Expected: FAIL.

- [ ] **Step 3: Implement**

The subchart values from task 1 already disable the security plugin. Add the
NetworkPolicy allowing 9200 only from Microwave pods, reindex/pivotal Jobs and
same-release OpenSearch pods, using selector labels
`app.kubernetes.io/name: opensearch` and `app.kubernetes.io/instance: <release>`.
Make the ConfigMap `search.url` conditional on `external.opensearch.enabled`.

- [ ] **Step 4: Run tests**

Run: `./scripts/test-chart.sh`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add charts/microwave/templates scripts/test-chart.sh
git commit -m "feat(chart): wire opensearch behind an internal-only network policy"
```

---

### Task 8: Pre-upgrade migration hook and backup gate

**Files:**
- Create: `charts/microwave/templates/jobs/migrate-config.yaml`
- Create: `charts/microwave/templates/jobs/migrate.yaml`
- Create: `charts/microwave/templates/jobs/migrate-rbac.yaml`
- Modify: `scripts/test-chart.sh`

**Interfaces:**
- Consumes: `<fullname>-config` content, pivotal Secret, CNPG CA, `<postgresName>-app`.
- Produces: Job `<fullname>-migrate-<revision>` on `pre-upgrade`; ServiceAccount/Role for `backups.postgresql.cnpg.io`.

- [ ] **Step 1: Add assertions**

```bash
test_migrate() {
  render_only cfg templates/jobs/migrate-config.yaml
  render_only mig templates/jobs/migrate.yaml
  render_only rbac templates/jobs/migrate-rbac.yaml
  assert_has cfg 'helm.sh/hook: pre-upgrade'
  assert_has cfg 'test-migrate-config-1'
  assert_has mig 'helm.sh/hook: pre-upgrade'
  assert_has mig 'serve'
  assert_has mig '--check'
  assert_has mig 'test-migrate-config-1'
  assert_not mig 'name: test-microwave-config'
  assert_has rbac 'backups.postgresql.cnpg.io'
  assert_has rbac 'verbs: ["create", "get", "list"]'
  assert_has rbac 'helm.sh/hook: pre-upgrade'
  assert_has rbac 'helm.sh/hook-weight: "-20"'
}
```

- [ ] **Step 2: Run to verify failure**

Run: `./scripts/test-chart.sh`
Expected: FAIL.

- [ ] **Step 3: Implement**

`migrate-config.yaml` is a `pre-upgrade` hook ConfigMap named
`<fullname>-migrate-<revision>` with `hook-weight: -10` and the same
`microwave.toml` content as the release ConfigMap.

`migrate.yaml` is a `pre-upgrade` Job (`hook-weight: 0`,
`hook-delete-policy: before-hook-creation`, `backoffLimit: 1`,
`activeDeadlineSeconds: 900`) running the new image with
`microwave-server serve --check --config /etc/microwave/microwave.toml`,
mounting the hook ConfigMap (not the release one), the pivotal Secret, the CA,
and the same DB env. When `upgrade.backupBeforeMigration.enabled`, an init
container creates a CNPG `Backup` named `<postgresName>-pre-<revision>` with
`curl` + the mounted service-account token and polls `.status.phase` until
`completed`; `required: false` logs and continues on failure.

`migrate-rbac.yaml` renders a ServiceAccount and a namespaced Role limited to
`backups.postgresql.cnpg.io` verbs `create/get/list` plus a RoleBinding. It is a
**`pre-upgrade` hook with `hook-weight: "-20"`** and `hook-delete-policy:
before-hook-creation`, so the ServiceAccount exists before the weight-0 Job
starts; a regular resource would only be created after the hooks, leaving the
Job's pod unschedulable. It renders only when the backup gate or the hook is
enabled.

- [ ] **Step 4: Run tests**

Run: `./scripts/test-chart.sh`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add charts/microwave/templates/jobs scripts/test-chart.sh
git commit -m "feat(chart): migrate the schema in a pre-upgrade hook"
```

---

### Task 9: Velero backup plane, Schedule and Garage mirror

**Files:**
- Create: `charts/microwave/templates/secret-velero.yaml`
- Create: `charts/microwave/templates/backup/schedule.yaml`
- Create: `charts/microwave/templates/backup/rclone-cronjob.yaml`
- Modify: `scripts/test-chart.sh`

**Interfaces:**
- Consumes: `velero` subchart, `microwave-garage-backup`, `microwave-garage`.
- Produces: Secret `microwave-velero-credentials` key `cloud`; `velero.io/v1 Schedule`; a CronJob `<fullname>-garage-mirror`.

- [ ] **Step 1: Add assertions**

```bash
test_backup() {
  render default
  assert_has default 'name: microwave-velero-credentials'
  assert_has default 'key: cloud'
  assert_has default 'provider: aws'
  assert_has default 's3Url: http://microwave-garage-backup:3900'
  assert_has default 's3ForcePathStyle: "true"'
  assert_has default 'kind: Schedule'
  assert_has default 'includedNamespaces:'
  assert_has default 'ttl: "720h"'
  assert_has default 'kind: CronJob'
  assert_has default 'rclone'
  assert_has default '--max-delete'
  assert_has default 'backup.velero.io/backup-volumes-excludes'
}
```

- [ ] **Step 2: Run to verify failure**

Run: `./scripts/test-chart.sh`
Expected: FAIL.

- [ ] **Step 3: Implement**

`secret-velero.yaml`: generate `cloud` as
`[default]\naws_access_key_id=<veleroAccessKey>\naws_secret_access_key=<veleroSecretKey>\n`
plus the two raw keys, `lookup`-guarded like the other Secrets.

`schedule.yaml`: `velero.io/v1 Schedule` when `backup.velero.enabled`, with
`schedule`, `template.ttl`, `includedNamespaces: [<release namespace>]`,
`defaultVolumesToFsBackup: true`, and `labelSelector` absent. Volume exclusions
come from pod annotations already set in tasks 1/5.

`rclone-cronjob.yaml`: when `backup.sourceGarage.enabled`, a CronJob with the
rclone image, `--max-delete 100`, source `http://microwave-garage:3900`
(read-only key) and destination `http://microwave-garage-backup:3900`
(write-only key), bucket `chef-cookbooks` → `garage-mirror`, path-style, and
`--checksum`.

- [ ] **Step 4: Run tests**

Run: `./scripts/test-chart.sh`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add charts/microwave/templates scripts/test-chart.sh
git commit -m "feat(chart): add velero schedules and the garage mirror"
```

---

### Task 10: README, NOTES, schema polish, docs section, full matrix

**Files:**
- Create: `charts/microwave/README.md`
- Modify: `charts/microwave/templates/NOTES.txt`
- Modify: `charts/microwave/values.schema.json`
- Modify: `docs/deployment.md`
- Modify: `scripts/test-chart.sh`
- Modify: `.github/workflows/ci.yml` (only if the matrix needs another step)

**Interfaces:**
- Consumes: everything.
- Produces: operator documentation and the final test matrix.

- [ ] **Step 1: Add the matrix assertions**

Add a `test_matrix` that renders and asserts each row:

1. defaults (all bundled);
2. `--set external.postgres.enabled=true --set postgres.provision=false --set opensearch.enabled=false --set external.opensearch.enabled=true --set velero.enabled=false --set garageBackup.enabled=false`;
3. `--set secrets.mode=existing` with all three names;
4. `--set networkPolicy.enabled=false --set garage.deployment.replicaCount=1`;
5. `--set caddy.tls.mode=certManager --set certManager.enabled=true` (render the `Certificate` only when a `certManager` values section exists);
6. `--set pivotal.sync.enabled=true` (CronJob present).

Assert the expected `kind:` and the absent `kind:` for each row.

- [ ] **Step 2: Run to verify the new assertions fail**

Run: `./scripts/test-chart.sh`
Expected: FAIL until the docs/schema changes are complete (the matrix itself should pass once step 3 adds the cert-manager conditional).

- [ ] **Step 3: Write the README and the docs section**

`charts/microwave/README.md` must contain, in this order:
1. What it installs and the topology diagram.
2. **GitOps warning**: `secrets.mode: existing`; why `lookup` is empty under `helm template`.
3. Install: `helm dependency build`, `helm install … --atomic --wait --timeout 15m`.
4. `pivotal` modes, rotation runbook (`delete Secret`, bump `rotationNonce`, upgrade, verify rollout), and the fixed name rule.
5. Upgrade model: pre-upgrade `serve --check`, the separate CNPG operator upgrade step, expand/contract for destructive schema changes, `helm rollback` does not revert the schema.
6. Backup matrix and restore order (Velero → CNPG → Microwave → Garage mirror → reindex).
7. Known limits: one release per namespace, backup Garage co-residency, OpenSearch security disabled + NetworkPolicy, experimental multi-replica HA link to `docs/deployment.md` §9.

Append a short "Kubernetes (Helm)" subsection to `docs/deployment.md` §9 linking to `charts/microwave/README.md`, stating the chart path, the pinned backends, and that the server topology remains experimental HA.

- [ ] **Step 4: Run the full suite**

Run: `./scripts/test-chart.sh`
Expected: PASS for every row.

Run: `python3 scripts/check-claims.py --no-coverage` (the chart README is outside the claim inventory; `docs/deployment.md` keeps its existing claims).
Expected: PASS.

Run: `python3 -m unittest scripts/tests/test_workflow_gates.py`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add charts/microwave docs/deployment.md scripts/test-chart.sh .github/workflows/ci.yml
git commit -m "docs(chart): document install, upgrades and restore for the HA chart"
```

---

## Self-Review

- **Spec coverage:** every spec component maps to a task: Microwave (2), pivotal (3), Caddy (4), CNPG + PITR (5), Garage source/backup + bootstrap (6), OpenSearch (7), migrations (8), Velero/rclone (9), docs/verification (10); credential policy (1/2/6/9); NetworkPolicies (6/7 plus task 2's port restriction).
- **Step scan:** each test step carries exact assertions; each code step names files, keys and API payloads. The bootstrap script's endpoints and payloads are from the Garage v2 OpenAPI document.
- **Types/names:** `microwave-fullname` helpers, static Secret names, `microwave-opensearch-master`, `microwave-garage`, `microwave-garage-backup` are used consistently across tasks.
- **Review Focus:** each of the five lines has an owning test (task 6 ordering, task 2 secrets, task 2 probes, task 4/6 S3 name, task 3 reconcile).
- **Proportion:** the plan names behavior and interfaces; YAML bodies are left to the implementer except where a payload or file is fixed by an external API or schema.
