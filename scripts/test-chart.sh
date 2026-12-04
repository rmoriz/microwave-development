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
  assert_has default 'minAvailable: 2'
  assert_has mw 'initContainers:'
  assert_has mw 'name: wait-for-object-store'
  assert_has mw 'livenessProbe:'
  assert_has mw 'exec:'
  assert_has mw '/version'
  assert_has mw 'readinessProbe:'
  assert_has mw '/_status'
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
  render existing --set secrets.mode=existing
  assert_not existing 'pivotal.pem:'
  assert_has existing 'secretName: microwave-pivotal'
}

test_pivotal_reconcile() {  render default
  render_only reconcile templates/jobs/pivotal-reconcile.yaml
  render_only pscript templates/jobs/pivotal-script.yaml
  assert_has reconcile 'helm.sh/hook: post-install,post-upgrade'
  assert_has reconcile 'helm.sh/hook-delete-policy: before-hook-creation'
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
  assert_has caddysvc 'type: LoadBalancer'
  assert_has caddysvc 'externalTrafficPolicy: Cluster'
  assert_has caddypdb 'minAvailable: 1'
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
