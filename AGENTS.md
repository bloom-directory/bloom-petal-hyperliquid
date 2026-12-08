# Hyperliquid Petal operating contract

Read `README.md` and inspect the target file before every write. Market and
account reads are best-effort POST requests to Hyperliquid's `/info` endpoint.

Exchange writes accept JSON bodies documented by `order.json`, `cancel.json`,
`cancel_by_cloid.json`, `schedule_cancel.json`, `update_leverage.json`,
`raw_signed.json`, `usd_send.json`, `usd_class_transfer.json`, and
`withdraw.json`.
`usd_class_transfer.json` moves USDC between the wallet's own spot and perp
engines and is owner-only; it is deliberately absent from the delegated agent
session surface. `send_asset.json` is a deprecated alias
for `usd_send.json`; it does not implement Hyperliquid's generalized
`sendAsset` action. `withdraw.json` submits Hyperliquid's `withdraw3`
action: it debits the gross amount from the account's withdrawable USDC and
settles on Arbitrum minus the venue's flat fee, so venue acceptance is never
settlement proof. Operation records are listed at `withdrawals/` and readable
at `withdrawals/<nonce>.json`; while a record is `submitted` (outcome
uncertain), never resubmit — reconcile through the record and venue reads. A
nonce is bound to its exact action: reusing it for a different body is
rejected, not treated as a retry. Owner-signed actions may return an approval-required error;
retry the exact same body after completing the Bloom ceremony. Agent sessions
are created through `agent_sessions/new.json` with a stable `id` and
must be inspected through their `status.json`, `last_response.json`, and
`last_error.json` files. Session cleanup uses extensionless command leaves
(`cancel_all`, `close_all`): do not append `.json`. There is no local `stop`
leaf; stop a session by writing to the core
`wallets/<w>/<index>/sessions/hyperliquid/<key-slot>/stop` path (which revokes
approvals through Broker). A core stop leaves this Petal's `status.json` at
`stopped: false`; `wallets/<w>/<index>/sessions/hyperliquid/<key-slot>/session.json`
is authoritative, and `cancel_all`/`close_all` fall back to owner approval if
the delegated key is stopped or expired. Before upgrading from routes without
`<index>`, reconcile pending operations on the old build, keep its package and
records, check old withdrawal nonces before retrying, and revoke old venue
agents before creating numbered sessions.

Route files own their parameter parsing, `/info` request bodies, response
projection, read descriptions, write-action compatibility, and endpoint
selection. Do not add catch-all `read` or `write` functions that inspect the
current route path, filename, or suffix. Keep shared route code limited to
typed protocol logic and substantial infrastructure such as HTTP, signing,
storage, idempotency, session policy, and multi-step exchange operations.

Run `scripts/check-route-architecture.sh` after changing route files or shared
route code.

Use mainnet unless the user names testnet. Deposits to Hyperliquid come from
Arbitrum; this Petal has no deposit route. Order and cancel bodies take an
asset index, not a coin name: a perpetual's position in the `universe` array
of `<network>/perp_meta.json`, which differs between mainnet and testnet.
Omit `nonce` unless retrying an expired approval; an explicit nonce must be
the current Unix time in milliseconds. `last_response.json` is `null` until
the first venue response.

Never infer that a staged transaction, approval challenge, or accepted route
write means a broadcast or fill completed. Do not use mainnet with material
funds without explicit authorization.
