#!/usr/bin/env bash
#
# Run the black-box conformance harness against either a locally started
# microwave-server (managed mode, the default) or an already running
# Chef-compatible server (MW_CONFORMANCE_TARGET=external).
#
# Usage:
#   scripts/run-conformance.sh [TAG ...]
#
# Tags:
#   managed:  harness mcp converge_stream
#   portable: smoke
#
# With no arguments every tag valid for the selected mode runs. The script
# prints a pass/fail row per tag and exits non-zero if any tag failed.
#
# Environment:
#   MW_CONFORMANCE_TARGET=managed|external  target mode (default: managed)
#   MW_SKIP_BUILD=1                         reuse existing target/debug binaries
#   MW_SERVER_BIN, MW_CTL_BIN               explicit binary paths (managed)
#   MW_CONFORMANCE_ARTIFACTS                artifact root directory
#   MW_CONFORMANCE_KEEP=1                   keep per-run artifacts on success too
#   MW_CONFORMANCE_URL                      external target URL
#   MW_CONFORMANCE_SUPERUSER_KEY            external superuser key (PEM)
#   MW_CONFORMANCE_SUPERUSER_KEY_PATH       external superuser key file
#   MW_CONFORMANCE_SUPERUSER_NAME           external superuser name (pivotal)
#   MW_CONFORMANCE_CHEF_VERSION             X-Chef-Version (18.10.17)
#   MW_CONFORMANCE_SIGN_VERSION             signing version (1.3, 1.1, 1.0)
#   MW_CONFORMANCE_API_VERSION              API version header (0)
#
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TESTS_DIR="$ROOT/crates/microwave-conformance/tests"

PORTABLE_TAGS=(smoke)
MANAGED_TAGS=(harness mcp converge_stream)

tag_in_list() {
  local needle="$1"
  shift
  local item
  for item in "$@"; do
    if [[ "$item" == "$needle" ]]; then
      return 0
    fi
  done
  return 1
}

tag_target() {
  local tag="$1"
  if tag_in_list "$tag" "${PORTABLE_TAGS[@]}"; then
    printf 'portable_%s' "$tag"
    return 0
  fi
  if tag_in_list "$tag" "${MANAGED_TAGS[@]}"; then
    printf 'managed_%s' "$tag"
    return 0
  fi
  return 1
}

# Every tests/portable_*.rs and tests/managed_*.rs file must be named in the
# matching tag list, and every listed tag must have a test file. Catch drift
# before building or running anything so no suite silently runs in the wrong
# mode.
check_suite_files() {
  local missing=0
  local file rel base tag
  for file in "$TESTS_DIR"/portable_*.rs; do
    [[ -e "$file" ]] || continue
    base="$(basename "$file")"
    rel="${file#"$ROOT"/}"
    tag="${base#portable_}"
    tag="${tag%.rs}"
    if ! tag_in_list "$tag" "${PORTABLE_TAGS[@]}"; then
      echo "error: unlisted test file $rel; add tag '$tag' to PORTABLE_TAGS in scripts/run-conformance.sh" >&2
      missing=1
    fi
  done
  for file in "$TESTS_DIR"/managed_*.rs; do
    [[ -e "$file" ]] || continue
    base="$(basename "$file")"
    rel="${file#"$ROOT"/}"
    tag="${base#managed_}"
    tag="${tag%.rs}"
    if ! tag_in_list "$tag" "${MANAGED_TAGS[@]}"; then
      echo "error: unlisted test file $rel; add tag '$tag' to MANAGED_TAGS in scripts/run-conformance.sh" >&2
      missing=1
    fi
  done
  for tag in "${PORTABLE_TAGS[@]}"; do
    if [[ ! -f "$TESTS_DIR/portable_${tag}.rs" ]]; then
      echo "error: PORTABLE_TAGS lists '$tag' but crates/microwave-conformance/tests/portable_${tag}.rs is missing" >&2
      missing=1
    fi
  done
  for tag in "${MANAGED_TAGS[@]}"; do
    if [[ ! -f "$TESTS_DIR/managed_${tag}.rs" ]]; then
      echo "error: MANAGED_TAGS lists '$tag' but crates/microwave-conformance/tests/managed_${tag}.rs is missing" >&2
      missing=1
    fi
  done
  return "$missing"
}

if ! check_suite_files; then
  exit 2
fi

MODE="${MW_CONFORMANCE_TARGET:-managed}"
if [[ -z "$MODE" ]]; then
  MODE="managed"
fi
case "$MODE" in
  managed|external) ;;
  *)
    echo "error: unsupported MW_CONFORMANCE_TARGET '$MODE'; expected managed or external" >&2
    exit 2
    ;;
esac

if [[ "$MODE" == "external" ]]; then
  VALID_TAGS=("${PORTABLE_TAGS[@]}")
else
  VALID_TAGS=("${MANAGED_TAGS[@]}" "${PORTABLE_TAGS[@]}")
fi

if [[ "${1:-}" == "--list" ]]; then
  for tag in "${VALID_TAGS[@]}"; do
    printf '%s\n' "$tag"
  done
  exit 0
fi

if [[ $# -gt 0 ]]; then
  for tag in "$@"; do
    if ! tag_in_list "$tag" "${VALID_TAGS[@]}"; then
      if [[ "$MODE" == "external" ]] && tag_in_list "$tag" "${MANAGED_TAGS[@]}"; then
        echo "error: tag '$tag' is managed-only; with MW_CONFORMANCE_TARGET=external only portable tags are allowed: ${PORTABLE_TAGS[*]}" >&2
      else
        echo "error: unknown tag '$tag'; valid tags for $MODE mode: ${VALID_TAGS[*]}" >&2
      fi
      exit 2
    fi
  done
  TAGS=("$@")
else
  TAGS=("${VALID_TAGS[@]}")
fi

if [[ "$MODE" == "managed" ]]; then
  export MW_CONFORMANCE_TARGET=managed

  if [[ "${MW_SKIP_BUILD:-0}" != "1" ]]; then
    echo "==> building microwave-server and microwave-ctl"
    (cd "$ROOT" && cargo build --locked --bin microwave-server --bin microwave-ctl)
  fi

  if [[ -z "${MW_SERVER_BIN:-}" ]]; then
    MW_SERVER_BIN="$ROOT/target/debug/microwave-server"
  fi
  if [[ -z "${MW_CTL_BIN:-}" ]]; then
    MW_CTL_BIN="$ROOT/target/debug/microwave-ctl"
  fi
  export MW_SERVER_BIN MW_CTL_BIN

  if [[ ! -x "$MW_SERVER_BIN" ]]; then
    echo "error: microwave-server binary not found at $MW_SERVER_BIN" >&2
    exit 2
  fi
  if [[ ! -x "$MW_CTL_BIN" ]]; then
    echo "error: microwave-ctl binary not found at $MW_CTL_BIN" >&2
    exit 2
  fi

  if [[ -z "${MW_CONFORMANCE_ARTIFACTS:-}" ]]; then
    MW_CONFORMANCE_ARTIFACTS="$(mktemp -d "${TMPDIR:-/tmp}/mw-conformance.XXXXXX")"
  else
    mkdir -p "$MW_CONFORMANCE_ARTIFACTS"
  fi
  MW_CONFORMANCE_ARTIFACTS="$(cd "$MW_CONFORMANCE_ARTIFACTS" && pwd)"
  export MW_CONFORMANCE_ARTIFACTS

  echo "==> mode:       managed"
  echo "==> server:     $MW_SERVER_BIN"
  echo "==> ctl:        $MW_CTL_BIN"
  echo "==> artifacts:  $MW_CONFORMANCE_ARTIFACTS"
else
  export MW_CONFORMANCE_TARGET=external

  if [[ -z "${MW_CONFORMANCE_URL:-}" ]]; then
    echo "error: MW_CONFORMANCE_URL is required with MW_CONFORMANCE_TARGET=external" >&2
    exit 2
  fi
  if [[ -n "${MW_CONFORMANCE_SUPERUSER_KEY:-}" ]]; then
    :
  elif [[ -n "${MW_CONFORMANCE_SUPERUSER_KEY_PATH:-}" ]]; then
    if [[ ! -r "$MW_CONFORMANCE_SUPERUSER_KEY_PATH" ]]; then
      echo "error: MW_CONFORMANCE_SUPERUSER_KEY_PATH is not readable: $MW_CONFORMANCE_SUPERUSER_KEY_PATH" >&2
      exit 2
    fi
  else
    echo "error: MW_CONFORMANCE_SUPERUSER_KEY or MW_CONFORMANCE_SUPERUSER_KEY_PATH is required with MW_CONFORMANCE_TARGET=external" >&2
    exit 2
  fi

  if [[ -n "${MW_CONFORMANCE_ARTIFACTS:-}" ]]; then
    mkdir -p "$MW_CONFORMANCE_ARTIFACTS"
    MW_CONFORMANCE_ARTIFACTS="$(cd "$MW_CONFORMANCE_ARTIFACTS" && pwd)"
    export MW_CONFORMANCE_ARTIFACTS
  else
    # Same default the crate uses when the variable is unset.
    MW_CONFORMANCE_ARTIFACTS="$ROOT/target/conformance"
  fi

  echo "==> mode:       external"
  echo "==> target:     $MW_CONFORMANCE_URL"
  echo "==> artifacts:  $MW_CONFORMANCE_ARTIFACTS"
fi

RESULT_TAGS=()
RESULT_STATUS=()
FAILED_TAGS=()

for tag in "${TAGS[@]}"; do
  target="$(tag_target "$tag")"
  echo
  echo "==> [$tag] cargo test -p microwave-conformance --test $target -- --nocapture"
  status=0
  (cd "$ROOT" && cargo test -p microwave-conformance --test "$target" -- --nocapture) || status=$?
  RESULT_TAGS+=("$tag")
  RESULT_STATUS+=("$status")
  if [[ "$status" -ne 0 ]]; then
    FAILED_TAGS+=("$tag")
  fi
done

echo
echo "==> summary"
printf '%-12s %s\n' "TAG" "RESULT"
for i in "${!RESULT_TAGS[@]}"; do
  if [[ "${RESULT_STATUS[$i]}" -eq 0 ]]; then
    printf '%-12s %s\n' "${RESULT_TAGS[$i]}" "PASS"
  else
    printf '%-12s %s\n' "${RESULT_TAGS[$i]}" "FAIL (exit ${RESULT_STATUS[$i]})"
  fi
done

if [[ ${#FAILED_TAGS[@]} -gt 0 ]]; then
  echo "conformance: failing tags: ${FAILED_TAGS[*]}" >&2
  echo "conformance: artifacts kept under $MW_CONFORMANCE_ARTIFACTS" >&2
  echo "artifacts: $MW_CONFORMANCE_ARTIFACTS"
  exit 1
fi

echo "conformance: all selected tags passed"
echo "artifacts: $MW_CONFORMANCE_ARTIFACTS"
