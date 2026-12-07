# Hyperliquid Petal — Development

This package exposes Hyperliquid HyperCore reads, signed exchange actions,
owner-approved USDC transfers/withdrawals, and bounded API-agent sessions under
`petals/hyperliquid/`. Agent-facing usage and operating rules live in
`README.md` (the only file Bloom serves at the Petal root; `AGENTS.md` is
packaged for repo contributors and hidden from Petal listings and reads).

All HTTP access, persistence, and signing are mediated by Bloom's triad
authority path. Bounded agent private keys remain exclusively in Signer; the
Petal persists only the public `KeyRef` and EVM address. Session key routes are
declared by canonical patterns in `petal.toml` and resolved to package-local
route IDs while packaging.

## Build

Owner signature requests carry the full typed message or the exact exchange
action, nonce, environment, vault and expiry to Broker for independent review.
The exchange action's ordered MessagePack commitment is rebuilt before its
hash is approved. Unknown market IDs remain explicitly unverified rather than
borrowing a token name or logo. A venue agent authorization includes no
spending ceiling or duration: Petal session limits are local controls, and
the existing delegated-action approval covers later session actions.

Delegated actions also carry the complete ordered action witness to Broker
on every signing use. Broker rebuilds its exact preimage before permitting
the signature, without adding an owner ceremony per trade. This does not
promote local session limits to venue-enforced constraints or establish market
identity, fills or settlement. Publish this package with the matching Broker;
older hash-only agent callers cannot satisfy the use-time verification.

```sh
scripts/check-route-architecture.sh
scripts/build.sh
cargo run --manifest-path ../bloom/Cargo.toml -p bloom -- petals build .
```

Run the host-side test suites with:

```sh
cargo test --manifest-path route/Cargo.toml --locked
```

The shared signing vectors in `route/tests/fixtures/hyperliquid-signing.json`
freeze ordered MessagePack bytes and EIP-712 hashes for both environments,
all five action types, optional fields, vault and expiry. Broker's companion
test consumes the same fixture; update both copies together. Regenerate with
`uv run --with hyperliquid-python-sdk==0.24.0 python scripts/generate-signing-vectors.py`.

Owner-approved exchange batches must fit Broker's 256-field review limit.
Oversized batches are rejected before approval or nonce reservation with an
instruction to split the batch. The limit counts actual fields, including
trigger details and client order IDs; delegated sessions keep their separate
use-time verification bounds.

Bloom PR [#224](https://github.com/bloom-directory/bloom/pull/224) adds the
compiled producer regression in
`crates/bloom-petals/tests/explicit_account_packages.rs`:
`real_signing_producers_reach_the_host_with_selected_account_and_full_witness`.
It runs the actual component against Machine's host boundary with a nonzero
account, retained delegated KeyRef, exact preimage/hash and complete action
witness. It uses fixture host outcomes and proves no live venue execution.

## Installation

Bloom provisions the pinned Hyperliquid release during `bloom init` when
`hyperliquid` is present in `[petals].preinstalled` (it is part of Bloom's
default set). To install this repository manually while developing:

```sh
bloom petals install https://github.com/bloom-directory/bloom-petal-hyperliquid
bloom vfs cat /petals/hyperliquid/README.md
bloom vfs ls /petals/hyperliquid/mainnet/exchange/main/0
```

The Petal packager includes the repository-root `README.md` and `AGENTS.md`.
Bloom serves `README.md` at the Petal root automatically (and hides `AGENTS.md`
from agent listings and reads); it does not need WASM routes or entries in the
guest root index.

## Releases

Installable archives are built by the tag-triggered release workflow using the
pinned `bloom-directory/petal` packaging toolchain. CI runs the same packaging
validation before a tag is created. Release tags use Semantic Versioning with
a `v` prefix and publish:

- `hyperliquid-vX.Y.Z.petal.tar.gz`
- `SHA256SUMS`
- `petal-release.json`

Published assets are immutable. Bloom's built-in catalog pins the release tag,
source commit, archive name, and package hash. The route crate and canonical
Petal SDK are locked in `route/Cargo.lock`.
