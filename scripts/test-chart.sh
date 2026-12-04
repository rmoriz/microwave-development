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
