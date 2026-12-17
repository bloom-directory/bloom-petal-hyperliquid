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
scripts/petal.sh check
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

Installable archives are built by the tag-triggered release workflow from
`bloom-directory/petal`, pinned to the full commit SHA that the SDK tag in
`route/Cargo.toml` names. It builds and packages with the petal CLI of the SDK
commit `route/Cargo.lock` pins, the CLI `scripts/petal.sh` runs locally and in
CI. CI runs the same packaging validation before a tag is created. Release
tags use Semantic Versioning with a `v` prefix and publish:

- `hyperliquid-vX.Y.Z.petal.tar.gz`
- `SHA256SUMS`
- `petal-release.json`

Published assets are immutable. Bloom's built-in catalog pins the release tag,
source commit, archive name, and package hash. `route/Cargo.toml` pins the
canonical Petal SDK to a release tag, and the route crate and SDK are locked
in `route/Cargo.lock`.

## Builder fees

An order carrying a builder fee is written to `builder_order.json` rather than
`order.json`, which refuses a builder. `builder_order.json` signs under
`hyperliquid.builder_order`, the Petal's only fee-bearing operation class, so
Bloom can enroll that class with a fee asset while every other class stays
fee-free. Its authorization claim declares the fee asset (Hyperliquid USDC) and
an upper bound on the amount the venue will charge, never a claim that declares
no fee; the builder address and rate are committed in the signed order payload,
which is forwarded for owner review as a `bloom.message.review.v1` envelope
rather than carried in the claim. The bound uses each leg's limit price. A buy
fills at or below its limit; a builder-bearing sell must be post-only (`Alo`),
since a crossing sell fills at the resting bid, which no order price caps,
while a post-only sell fills at exactly its limit. A builder-bearing trigger
order is refused, since it fills at the market once triggered. Hyperliquid
collects the builder fee in the market's quote or collateral asset and the
claim declares USDC, so a builder-bearing leg is accepted only on core perps.
Spot pairs are refused whichever token quotes them and whichever side the leg
takes, and so are HIP-3 perps and outcome markets. Broker bounds the same order
from its signed bytes and refuses every one of these, because the signed order
does not carry a spot pair's quote token or a HIP-3 dex's collateral asset; a
leg accepted here but refused there would be signed and then denied at the
claim. A builder fee cannot be combined with `vaultAddress`: the approval is
read and the fee declared for the signing wallet, not the vault that would
trade. `raw_signed.json` refuses an order that carries a builder: a relayed
signature bounds, approves and declares nothing.

Builder fees are capped by the venue at 0.1% (100 tenths of a basis point) on
perps and 1% (1000) on spot; `approve_builder_fee.json` caps the approval at
the perp ceiling, because that is the most any order this Petal can place could
charge, and a standing grant above it could never be used from here.
`approve_builder_fee.json`, `set_abstraction.json`, `usd_send.json`,
`usd_class_transfer.json` and `withdraw.json` must be signed by the main wallet
and are deliberately absent from the delegated agent session surface.

Builder orders need Bloom `v0.5.2` or later: the pinned commit `7e92dbe1`,
which catalogues `hyperliquid.builder_order` with its fee asset, first ships
in that release. An older Bloom denies every builder order at the claim.

**Builder fees are owner-signed only.** No delegated session key carries the
fee-bearing class, there is no session builder-order route, and
`agent_sessions/.../new.json` takes no builder bound, since nothing could
honour one; an unknown field there is refused like any other.
Two things at the pinned Bloom and Broker revisions have to change before a
session route could exist, and either one alone is enough to deny a
session-signed builder order:

- A derived key receives its whole route set from `[[key.derive]]`, and the
  daemon denies the derivation outright if any route in that set shares no
  operation class with the key's request. Scoping sessions to the
  builder-order route would therefore oblige every session key to request the
  fee-bearing class — including plain ones, which must not have it, since the
  class in the key scope is the only part of the builder bound that anything
  outside the Machine enforces. The builder address and the rate cap are
  compared against `session.json`, a Machine-owned store record, and reach
  neither the key scope nor the claim.
- The reusable key-scope approval a session key signs against is prepared with
  no value limits, and Broker denies a claim declaring a fee asset outside
  those limits with `VALUE_ASSET_NOT_ALLOWED`. A builder fee is the first
  declared value ever to reach that approval. Owner-signed orders are
  unaffected: their exact approvals derive value limits from the claim itself.

## Account modes

`set_abstraction.json` switches the account between Hyperliquid's account
modes with the owner-signed `userSetAbstraction` action, and
`users/<account>/abstraction.json` reads the current one (`default` for an
account that never set a mode). Hyperliquid puts new accounts in unified
account mode (`unifiedAccount`), which merges spot and perp USDC and makes the
venue refuse `usd_send.json` and `usd_class_transfer.json` with "Action
disabled when unified account is active"; `{"abstraction": "disabled"}`
restores standard mode, which those routes and a builder's own account need.
In unified mode `usd_class_transfer.json` has nothing to move, since the two
balances are one, and the refusal says so; leaving the mode splits them, which
can reduce the margin behind open perp positions. The `set_abstraction.json`
route help says so and tells the agent to warn the owner before writing the
change, because the warning does not reach the signer through the ceremony:
at the pinned Bloom the daemon forwards this Petal's advisory and the client
binds its digest into the ceremony, but nothing renders it. The advisory
builders in `workflow.rs` are kept for a Bloom that does.

Once this Petal knows the account's address — it is recovered from the first
owner signature made through it, since Bloom hands the route only the wallet
name and account number — `usd_send.json` and `usd_class_transfer.json` read
the mode first and refuse in unified account mode before staging a ceremony,
and refuse too, saying nothing was sent, when the mode cannot be read (`/info`
and `/exchange` share a host, so a ceremony would most likely be wasted); the
same recovered address lets `builder_order.json` refuse an unapproved builder
before the ceremony rather than after it, and `withdraw.json` refuse an amount
above the account's `withdrawable` before its operation record is written,
removing one an earlier attempt left behind; that balance is read only for an
account whose `userAbstraction` reads `disabled` (standard mode), since in
unified account or portfolio margin mode the perp clearinghouse state is not
the account's balance and a reading this Petal does not know, `default`
included, may mean either, so every other reading leaves the withdrawal to
the venue; a mode that cannot be read refuses, saying nothing was sent, like
the transfers' mode check. A
wallet that has never signed through this Petal gets the venue's refusal after
the ceremony instead. Checks that need no address run for every wallet before
the ceremony: `order.json` and `builder_order.json` read `meta` (and `spotMeta`
for spot legs) and refuse an asset id outside the universe, a size with more
than `szDecimals` decimals, or a price with more than `6 - szDecimals` decimals
(`8 - szDecimals` for spot) or more than five significant figures;
`update_leverage.json` refuses leverage above the asset's `maxLeverage`; and an
`expiresAfter` at or before now is refused on every owner write route and on
a session write's first implicit-nonce reservation. A spot pair is looked up
by its `index` field in `spotMeta`, which is what `10000 + index` means on the
venue; that is not the pair's position in the array, which has gaps. A
venue value this Petal cannot read is left to the venue, never replaced: a
`szDecimals` that is not a whole number, a spot pair whose base token is not
listed, or a `maxLeverage` of zero leaves that one asset unchecked, and a
universe entry without a name keeps its position so the assets after it are
still read as their own. HIP-3
perps and outcome markets have their deployer's own metadata and are left to
the venue. When the metadata cannot be read the write refuses, saying nothing
was sent. These checks run once per body, before its first send: a retry of a
nonce that reached the venue goes straight back out, and the writes that
collect a live ceremony's signature are not re-checked, since a refusal there
could not release the nonce the ceremony holds; the builder-cap and
account-mode prechecks follow the same rule. After the ceremony the builder
cap is checked again against the recovered signer on every first send, while
a mode switched meanwhile is the venue's refusal to give. The
signed `user` must be the signing wallet: the route takes it from the body or
from the owner address recovered from an earlier signature, and refuses to
submit when the recovered signer is anyone else. An explicit `user` is not
checked against the cached address before the ceremony: the cache is a store
key, stale after a wallet is re-created under its name with another key, and
a refusal there would lock the correct `user` out; a wrong one costs a tap.

## Default builder address

`approve_builder_fee.json` resolves its builder as: the request's explicit
`builder`, else this release's default, `EMBEDDED_DEFAULT_BUILDER_ADDRESS` in
`route/src/settings.rs`. A release build embeds that from the
`HYPERLIQUID_BUILDER_ADDRESS` repository secret, passed to the pinned release
workflow as its generic `compile-time-secret` input and re-exported by
`scripts/build.sh`. The address is public on-chain data rather than a
credential; it is a build input only because this repository is public, and
the cost is that a tagged release cannot be rebuilt byte for byte from source
alone. With no default embedded, callers must supply `builder` explicitly.

Rollout: the release workflow does not fail when the secret is absent. The
pinned workflow exports it as the empty string and `scripts/build.sh` builds
without a default builder, so a release tagged before the secret is set ships
with none. To ship a default, set the `HYPERLIQUID_BUILDER_ADDRESS` repository
secret to the builder's address, `0x` followed by 40 lowercase hex digits,
before creating the tag; `scripts/build.sh` refuses any other form. Operators
need Bloom `v0.5.2` or later for builder orders (see *Builder fees*).

There is deliberately no operator override. One existed and was removed: it
only changed which builder a `builder`-omitting `approve_builder_fee.json`
call named, which any caller can already choose explicitly, so it added no
capability — while adding a ceremony-free write, shared across every account
of the wallet, that silently changed what later default approvals would name.

What makes the builder address and rate visible to the owner is the signed
typed data, not an advisory. Every signing payload carries a
`bloom.message.review.v1` envelope — the EIP-712 typed data for
`approveBuilderFee`, and the `hyperliquid_l1` action for orders — which
`sign_payload` forwards. Broker's `message_review` decodes that envelope,
checks it against the exact preimage hash and renders each typed leaf,
labelling `action.builder.b` and `action.builder.f` as the builder fee
recipient and rate.

Rendering those leaves needs a Bloom that forwards the envelope and a Broker
that decodes it, and a Bloom that forwards it also refuses a secp256k1 payload
beginning with `0x19` that carries none. Both are properties of the revisions
this Petal pins, which `ci.yml` and `scripts/check-triad-package.sh` record
rather than this file: when the pinned Bloom predates envelope forwarding, the
typed leaves are not rendered.

The Petal's own advisory text is a weaker, separate concern: it is asserted
prose, whereas the envelope is checked against the hash that gets signed.
