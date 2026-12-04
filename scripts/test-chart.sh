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

test_microwave() {
  render default
  render_only mw templates/deployment-microwave.yaml
  assert_has mw 'kind: Deployment'
  assert_count mw 'replicas: 3' 1
  assert_has default 'name: microwave-pivotal'
  assert_has default 'pivotal.pem:'
  assert_has default 'pivotal.password:'
  assert_has default 'kind: PodDisruptionBudget'
  assert_has default 'maxUnavailable: 1'
  assert_has mw 'initContainers:'
  assert_has mw 'name: wait-for-object-store'
  assert_has mw 'livenessProbe:'
  assert_has mw 'chef_sql'
  assert_has mw 'bookshelf'
  assert_has mw '-ge 90'
  assert_has mw 'requests:'
  assert_has mw 'memory:'
  assert_has mw 'exec:'
  assert_has mw '/version'
  assert_has mw 'readinessProbe:'
  assert_has mw '/_status'
  assert_has mw 'mountPath: /var/lib/microwave/pivotal.pem'
  assert_has mw 'subPath: pivotal.pem'
  render_only cfgcfg templates/configmap-microwave.yaml
  assert_has cfgcfg 'trusted_proxies = \['
  assert_not cfgcfg 'trusted_proxies = "'
  assert_has mw 'MW_SERVER__TRUSTED_PROXIES'
  assert_has mw 'MW_OBJECT_STORE__ENDPOINT'
  assert_has mw 'https://s3.example.com'
  assert_has mw 'MW_SEARCH__URL'
  assert_has mw 'http://microwave-opensearch-master:9200'
  assert_has mw 'topologySpreadConstraints:'
}

test_secrets_existing() {
  render existing --set secrets.mode=existing
  assert_not existing 'pivotal.pem:'
  assert_has existing 'secretName: microwave-pivotal'
}

test_pivotal_reconcile() {  render default
  render_only reconcile templates/jobs/pivotal-reconcile.yaml
  render_only pscript templates/jobs/pivotal-script.yaml
  assert_has reconcile 'helm.sh/hook: post-install,post-upgrade'
  assert_has reconcile 'helm.sh/hook-delete-policy: before-hook-creation,hook-succeeded'
  assert_has reconcile 'mountPath: /scripts'
  assert_has reconcile 'name: test-microwave-pivotal-script'
  assert_has reconcile 'mountPath: /secrets'
  assert_has reconcile 'MW_DATABASE__URL'
  assert_has pscript 'microwave-ctl'
  assert_has pscript 'user-edit'
  assert_has pscript 'add-user-key'
  assert_has pscript 'list-user-keys'
  assert_has pscript 'openssl'
  assert_has pscript 'microwave-pivotal'
  assert_has pscript '--admin'
  assert_has pscript 'delete-user-key pivotal microwave-pivotal'
  assert_has reconcile 'post-rollback'
  render_only jobpull templates/jobs/pivotal-reconcile.yaml \
    --set pivotal.jobImage=example/job:1 --set pivotal.jobPullPolicy=Always
  assert_has jobpull 'imagePullPolicy: Always'
  assert_not default 'name: test-microwave-pivotal-sync'
  render sync --set pivotal.sync.enabled=true
  assert_has sync 'kind: CronJob'
  assert_has sync 'name: test-microwave-pivotal-sync'
}

test_caddy() {
  render default
  render_only caddy templates/caddy/deployment.yaml
  render_only caddycfg templates/caddy/configmap.yaml
  render_only caddysvc templates/caddy/service.yaml
  render_only caddypdb templates/caddy/pdb.yaml
  assert_count caddy 'replicas: 2' 1
  assert_has caddy 'name: test-microwave-caddy'
  assert_has caddy 'checksum/caddyfile'
  assert_has caddycfg 'reverse_proxy test-microwave:8000'
  assert_has caddycfg 'reverse_proxy microwave-garage:3900'
  assert_has caddycfg 'X-Forwarded-Proto'
  assert_has caddycfg 'X-Forwarded-Host'
  assert_has caddycfg 'tls internal'
  assert_has caddysvc 'type: LoadBalancer'
  assert_has caddysvc 'externalTrafficPolicy: Cluster'
  assert_has caddypdb 'maxUnavailable: 1'
}

test_caddy_disabled() {
  render plain --set caddy.tls.mode=disabled --set caddy.service.type=NodePort
  render_only plaincfg templates/caddy/configmap.yaml --set caddy.tls.mode=disabled
  render_only plainsvc templates/caddy/service.yaml --set caddy.tls.mode=disabled --set caddy.service.type=NodePort
  assert_has plaincfg 'http://chef.example.com:8080'
  assert_not plaincfg 'tls /etc/caddy/tls'
  assert_not plaincfg 'tls internal'
  assert_not plainsvc 'port: 443'
  assert_has plain 'http://s3.example.com'
  assert_has plain 'MW_OBJECT_STORE__ENDPOINT'
}

test_postgres() {
  render default
  render_only pg templates/postgres/cluster.yaml
  render_only pgsched templates/postgres/scheduled-backup.yaml
  assert_has pg 'kind: Cluster'
  assert_has pg 'instances: 3'
  assert_has pg 'database: microwave'
  assert_has pg 'owner: microwave'
  assert_has pg 's3AddressingStyle: path'
  assert_has pg 's3://cnpg/microwave'
  assert_has pg 'microwave-garage-backup:3900'
  assert_has pg 'enablePodAntiAffinity: true'
  assert_has pg 'minSyncReplicas: 1'
  assert_has pg 'AWS_REGION'
  assert_has pg 'value: "garage"'
  assert_has default 'port: 5432'
  assert_has pg 'backup.velero.io/backup-volumes-excludes: pgdata'
  assert_has pgsched 'kind: ScheduledBackup'
  assert_has pgsched 'schedule: "0 2'
}

test_postgres_external() {
  render ext --set external.postgres.enabled=true \
    --set external.postgres.urlSecret=pg-url --set postgres.provision=false
  assert_not ext 'name: test-microwave-postgres'
  assert_not ext 'name: test-microwave-postgres-backup'
  assert_has ext 'name: pg-url'
  assert_has ext 'key: uri'
}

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
  assert_has default 'name: microwave-garage-rpc'
  assert_has default 'name: microwave-garage-backup-rpc'
  assert_has default 'dxflrs/garage:v2.6.0'
  assert_has default 'app.kubernetes.io/name: garagebackup'
  assert_has default 'name: microwave-garage-pdb'
  assert_has default 'requests:'
}

test_garage_bootstrap() {
  render_only boot templates/jobs/garage-bootstrap.yaml
  render_only bootbackup templates/jobs/garage-backup-bootstrap.yaml
  render_only gscript templates/jobs/garage-script.yaml
  assert_not boot 'helm.sh/hook'
  assert_not bootbackup 'helm.sh/hook'
  assert_has boot 'python3'
  assert_has boot 'mountPath: /scripts'
  assert_has boot 'name: microwave-garage-credentials'
  assert_has boot '8589934592'
  assert_not boot 'e[+]'
  assert_has gscript '/v2/GetClusterStatus'
  assert_has gscript '/v2/UpdateClusterLayout'
  assert_has gscript '/v2/ApplyClusterLayout'
  assert_has gscript '/v2/CreateBucket'
  assert_has gscript '/v2/ImportKey'
  assert_has gscript '/v2/AllowBucketKey'
  assert_has bootbackup 'microwave-garage-backup'
  render crds --include-crds
  assert_has crds 'name: garagenodes.deuxfleurs.fr'
  assert_has crds 'name: clusters.postgresql.cnpg.io'
}

test_opensearch() {
  render default
  assert_has default 'name: microwave-opensearch-master'
  assert_has default 'plugins.security.disabled: true'
  assert_has default 'name: DISABLE_SECURITY_PLUGIN'
  assert_has default 'port: 9200'
  assert_not default 'opensearch.example.com'
}

test_opensearch_external() {
  render search --set opensearch.enabled=false \
    --set external.opensearch.enabled=true \
    --set external.opensearch.url=http://search.example:9200
  assert_has search 'http://search.example:9200'
  assert_not search 'name: microwave-opensearch-master'
}

test_migrate() {
  render_only cfg templates/jobs/migrate-config.yaml
  render_only mig templates/jobs/migrate.yaml
  render_only rbac templates/jobs/migrate-rbac.yaml
  assert_has cfg 'helm.sh/hook: pre-upgrade'
  assert_has cfg 'test-microwave-migrate-config-1'
  assert_has mig 'helm.sh/hook: pre-upgrade'
  assert_has mig 'serve'
  assert_has mig '--check'
  assert_has mig 'test-microwave-migrate-config-1'
  assert_has mig 'optional: true'
  assert_has mig 'hook-succeeded'
  assert_has mig 'pre-rollback'
  assert_has mig '--cacert /var/run/secrets/kubernetes.io/serviceaccount/ca.crt'
  assert_has mig 'MW_OBJECT_STORE__ACCESS_KEY'
  assert_has mig 'MW_OBJECT_STORE__SECRET_KEY'
  assert_has cfg 'hook-succeeded'
  assert_has rbac 'hook-succeeded'
  assert_not mig 'name: test-microwave-config'
  assert_has rbac 'postgresql.cnpg.io'
  assert_has rbac 'resources: \["backups"\]'
  assert_has rbac 'verbs: \["create", "get", "list"\]'
  assert_has rbac 'helm.sh/hook: pre-upgrade'
  assert_has rbac 'helm.sh/hook-weight: "-20"'
}

test_backup() {
  render default
  assert_has default 'name: microwave-garage-credentials'
  assert_has default 'key: veleroCloud'
  assert_has default 'provider: aws'
  assert_has default 'microwave-garage-backup:3900'
  assert_has default 's3ForcePathStyle: "true"'
  assert_has default 'kind: Schedule'
  assert_has default 'includedNamespaces:'
  assert_has default 'ttl: "720h"'
  assert_has default 'kind: CronJob'
  assert_has default 'rclone'
  assert_has default '--max-delete'
  assert_has default 'backup.velero.io/backup-volumes-excludes'
  render_only sched templates/backup/schedule.yaml
  render_only mirror templates/backup/rclone-cronjob.yaml
  assert_has sched 'kind: Schedule'
  assert_has sched 'includedNamespaces:'
  assert_has mirror 'rclone'
  assert_has mirror '--max-delete'
}

test_matrix() {
  render ext \
    --set external.postgres.enabled=true \
    --set postgres.provision=false \
    --set external.postgres.urlSecret=pg-url \
    --set garage.enabled=false \
    --set garagebackup.enabled=false \
    --set backup.sourceGarage.enabled=false \
    --set external.objectStore.enabled=true \
    --set external.objectStore.endpoint=https://s3.example.com \
    --set external.objectStore.bucket=chef-cookbooks \
    --set external.existingSecret=s3-creds \
    --set opensearch.enabled=false \
    --set external.opensearch.enabled=true \
    --set external.opensearch.url=http://search.example:9200 \
    --set velero.enabled=false \
    --set backup.velero.enabled=false
  assert_not ext 'reverse_proxy microwave-garage:3900'
  assert_not ext 'name: microwave-garage$'
  assert_has ext 'name: s3-creds'
  assert_has ext 'https://s3.example.com'
  assert_not ext 'kind: Schedule$'
  assert_not ext 'kind: CronJob'
  assert_not ext 'name: test-microwave-postgres-backup'

  render nonet --set networkPolicy.enabled=false
  assert_not nonet 'kind: NetworkPolicy'

  render certmanager --set caddy.tls.mode=certManager --set certManager.enabled=true
  assert_has certmanager 'kind: Certificate'

  render sync --set pivotal.sync.enabled=true
  assert_has sync 'kind: CronJob'
}

test_no_duplicate_resources() {
  render default
  local dir
  dir="$(mktemp -d)"
  awk -v dir="$dir" '/^---$/{n++; next} {print > (dir "/doc" n)}' "$WORK/default.yaml"
  for f in "$dir"/doc*; do
    kind="$(sed -n 's/^kind: //p' "$f" | head -1)"
    name="$(sed -n 's/^  name: //p' "$f" | head -1)"
    if [ -n "$kind" ] && [ -n "$name" ]; then
      printf '%s|%s|%s\n' "$kind" "$name" "$(cksum < "$f")"
    fi
  done | sort -u | cut -d'|' -f1,2 | sort | uniq -d >"$dir/dups"
  if [ -s "$dir/dups" ]; then
    fail "duplicate resources: $(tr '\n' ' ' <"$dir/dups")"
  fi
  rm -rf "$dir"
}

main() {
  python3 -m unittest scripts/tests/test_garage_bootstrap.py
  helm repo add cnpg https://cloudnative-pg.github.io/charts >/dev/null 2>&1 || true
  helm repo add garage https://garagehq.deuxfleurs.fr/_helm >/dev/null 2>&1 || true
  helm repo add opensearch https://opensearch-project.github.io/helm-charts/ >/dev/null 2>&1 || true
  helm repo add velero https://vmware-tanzu.github.io/helm-charts >/dev/null 2>&1 || true
  helm dependency build "$CHART" >/dev/null
  helm lint --strict "$CHART"
  for t in $(declare -F | awk '{print $3}' | grep '^test_'); do
    echo "== $t"
    "$t"
  done
  if command -v kubeconform >/dev/null 2>&1; then
    echo "== kubeconform"
    render kubeconform
    kubeconform -strict -summary -ignore-missing-schemas "$WORK/kubeconform.yaml"
  fi
  echo "chart tests passed"
}

main "$@"
