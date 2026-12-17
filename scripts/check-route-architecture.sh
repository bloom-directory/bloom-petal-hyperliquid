#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

failed=0

if command -v rg >/dev/null 2>&1; then
  search_lines() { rg -n -- "$@"; }
  search_quiet() { rg -q -- "$@"; }
  search_files() { rg -l -- "$@"; }
else
  search_lines() {
    local pattern="$1"
    shift
    grep -R -n -E -- "$pattern" "$@"
  }
  search_quiet() {
    local pattern="$1"
    shift
    grep -R -q -E -- "$pattern" "$@"
  }
  search_files() {
    local pattern="$1"
    shift
    grep -R -l -E -- "$pattern" "$@"
  }
fi

if search_lines \
  'crate::(read|write)[[:space:]]*\(|(pub[[:space:]]+)?fn[[:space:]]+(read|write|session_read|session_write|exchange_read|exchange_write|read_request|validate_write_file_action)[[:space:]]*\(' \
  route/files route/src; then
  echo "route architecture check: catch-all read/write dispatch is forbidden" >&2
  failed=1
fi

if search_lines 'current_route_(canonical_)?path[[:space:]]*\(' route/src; then
  echo "route architecture check: shared code must not inspect route identity" >&2
  failed=1
fi

if search_lines 'petal[[:space:]]*=[[:space:]]*\{[^}]*path[[:space:]]*=[[:space:]]*"\.\./sdk"' route/Cargo.toml \
  || search_lines '^path[[:space:]]*=[[:space:]]*"sdk"$' petal-build.toml; then
  echo "route architecture check: use the canonical pinned Petal SDK" >&2
  failed=1
fi

if [[ -e sdk/Cargo.toml || -e xtask/Cargo.toml ]]; then
  echo "route architecture check: vendored SDKs and builders are forbidden" >&2
  failed=1
fi

# route/Cargo.toml pins the SDK to a release tag, route/Cargo.lock records the
# commit that tag names, and release.yml calls the release workflow at that
# commit.
sdk_source="$(awk '
  /^\[\[package\]\]/ { sdk = 0 }
  $0 == "name = \"bloom-petal-sdk\"" { sdk = 1 }
  sdk && /^source = / { sub(/^source = "/, ""); sub(/"$/, ""); print; exit }
' route/Cargo.lock)"
if [[ ! "$sdk_source" =~ ^git\+https://github\.com/bloom-directory/petal\?tag=(v[0-9]+\.[0-9]+\.[0-9]+)#([0-9a-f]{40})$ ]]; then
  echo "route architecture check: route/Cargo.lock must pin the Petal SDK to a release tag" >&2
  failed=1
else
  sdk_tag="${BASH_REMATCH[1]}"
  sdk_commit="${BASH_REMATCH[2]}"
  if ! search_quiet "tag = \"${sdk_tag//./\\.}\"" route/Cargo.toml; then
    echo "route architecture check: route/Cargo.toml must pin the Petal SDK tag route/Cargo.lock records, $sdk_tag" >&2
    failed=1
  fi
  if ! search_quiet "release-petal\.yml@$sdk_commit\$" .github/workflows/release.yml; then
    echo "route architecture check: .github/workflows/release.yml must pin the release workflow to $sdk_commit, the commit $sdk_tag names" >&2
    failed=1
  fi
fi

while IFS= read -r route_file; do
  if ! search_quiet 'read:' "$route_file"; then
    echo "route architecture check: writable route needs a local read handler: $route_file" >&2
    failed=1
  fi
done < <(search_files 'petal::write_spec' route/files)

if search_files 'secret_key|load_secret_bytes|load_secret_json|"secrets"' route/files >/dev/null; then
  echo "route architecture check: route files must not reference secret-namespace accessors" >&2
  failed=1
fi

if [[ "$failed" -ne 0 ]]; then
  exit 1
fi

echo "route architecture check passed"
