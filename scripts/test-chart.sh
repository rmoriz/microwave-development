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
