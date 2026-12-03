#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PETAL_REV="2beed2ff344ce2b0c112e07096027e1ae0404007"

# A release build embeds this release's default builder address. The release
# workflow passes it as the generic PETAL_COMPILE_TIME_SECRET; re-export it
# under the name route/src/settings.rs reads. It is public on-chain data, not
# a credential: it is a build input only because this repository is public,
# and the owner still approves the address in every ceremony. A build that
# sets nothing has no default, and callers must name a builder.
#
# An empty value is the same as an unset one. The pinned release workflow
# always exports the variable, as the empty string when the repository has no
# HYPERLIQUID_BUILDER_ADDRESS secret, so a release without a default builder
# must build rather than fail here; settings.rs reads an empty value the same
# way.
#
# Only the compile-time secret may set the default. A value inherited from the
# caller's environment would otherwise embed silently as the release default.
unset HYPERLIQUID_BUILDER_ADDRESS
if [[ -n "${PETAL_COMPILE_TIME_SECRET:-}" ]]; then
  if [[ ! "$PETAL_COMPILE_TIME_SECRET" =~ ^0x[0-9a-f]{40}$ ]]; then
    echo "PETAL_COMPILE_TIME_SECRET must be a builder address: 0x followed by 40 lowercase hex digits" >&2
    exit 1
  fi
  export HYPERLIQUID_BUILDER_ADDRESS="$PETAL_COMPILE_TIME_SECRET"
fi
unset PETAL_COMPILE_TIME_SECRET

# Bloom materializes composed route artifacts here after package validation
# (both `bloom petals install <dir>` and the developer provenance-enrollment
# path write it directly into this tree). They are derived from the route
# sources and must not survive a source rebuild, or the next
# `bloom petals build/install` rejects the stale bytes before it gets a
# chance to regenerate them.
rm -rf -- "$ROOT/artifacts"

if [[ -n "${PETAL_BIN:-}" ]]; then
  "$PETAL_BIN" build --root "$ROOT"
else
  tool_root="$ROOT/target/petal-tool"
  cargo install \
    --git https://github.com/bloom-directory/petal \
    --rev "$PETAL_REV" \
    --locked \
    --root "$tool_root" \
    bloom-petal-cli
  "$tool_root/bin/petal" build --root "$ROOT"
fi
