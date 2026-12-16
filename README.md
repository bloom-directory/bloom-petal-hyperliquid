# Hyperliquid Petal

All paths are under `petals/hyperliquid/`. Use `mainnet` (or `testnet`), wallet `<w>`, and account index `<i>` (e.g. `main/0`).

## 1. Check account and market

- `mainnet/users/<0xAddress>/clearinghouse.json` — perp margin, withdrawable USDC, and open positions (`<0xAddress>` is `wallets/<w>/<i>/address.evm`).
- `mainnet/asset_contexts/<COIN>.json` — one-read lookup returning `asset_id` (`a`), `meta` (`szDecimals`, `maxLeverage`), and live `context` (`markPx`, `midPx`). Prefer this over dumping the full `perp_meta.json`.
- `mainnet/users/<0xAddress>/open_orders.json`, `fills.json`, `spot_state.json`.
- `mainnet/users/<0xAddress>/abstraction.json` — the account's mode (`unifiedAccount`, `disabled`, `portfolioMargin`, `dexAbstraction`, or `default` for an account that never set one); see section 6 before any USDC transfer.
- `mainnet/users/<0xAddress>/max_builder_fee/<0xBuilder>.json` — the builder fee cap this account has approved; `referral.json` — accrued builder rewards.

## 2. Set leverage (optional, before ordering)

Write to `mainnet/exchange/<w>/<i>/update_leverage.json`:
```json
{"action":{"type":"updateLeverage","asset":1,"isCross":true,"leverage":3}}
```

## 3. Place an order

Write to `mainnet/exchange/<w>/<i>/order.json` (read `order.json` for full field rules):
```json
{"action":{"type":"order","orders":[{"a":1,"b":true,"p":"3300","s":"0.01","r":false,"t":{"limit":{"tif":"Ioc"}},"c":"0x0000000000000000000000000000a001"}],"grouping":"na"}}
```
- `a`: `asset_id` from `asset_contexts/<COIN>.json`.
- `b`: `true` = buy/long, `false` = sell/short; `r`: reduce-only.
- `p`: decimal string (<=5 sig figs, <=`6 - szDecimals` decimals for perps); `s`: coin size (not USD, <=`szDecimals` decimals, >=$10 notional).
- `t`: `{"limit":{"tif":"Ioc"|"Gtc"|"Alo"}}` (`Ioc` fills immediately only at a price that already crosses the book; `Alo` is post-only).
- `c`: unique client order id (`0x` + 32 hex chars). Omit `nonce`; the Petal reserves and reuses it on retry.
- Inspect the venue reply in `mainnet/exchange/<w>/<i>/last_response.json` and `mainnet/users/<0xAddress>/clearinghouse.json`.

## 4. Other exchange routes

- `cancel.json`, `cancel_by_cloid.json`, `usd_send.json`, `usd_class_transfer.json` (owner-only spot/perp USDC move, not in delegated sessions), `withdraw.json` (Arbitrum USDC withdrawal; reconcile `submitted` records in `withdrawals/<nonce>.json` instead of resubmitting).
- `builder_order.json`, `approve_builder_fee.json`, `set_abstraction.json` — owner-only; see section 6. `raw_signed.json` relays a signed payload and refuses an order carrying a builder.
- Every owner route takes an optional `nonce`. Omit it: the Petal reserves one and reuses it on a retry of the same body, so a retry cannot send twice. If a write is refused as "may already have executed", reconcile through `last_response.json` and the reads the refusal names before choosing another nonce.

## 5. Delegated sessions

- Path: `mainnet/agent_sessions/<w>/<i>/`. Create via `new.json` with a stable `id`; inspect via `status.json`, `last_response.json`, and `last_error.json`.
- Cleanup uses extensionless leaves (`cancel_all`, `close_all`, no `.json`); both fall back to owner approval if the delegated key is stopped or expired.
- No local `stop` leaf: stop via core `wallets/<w>/<i>/sessions/hyperliquid/<key-slot>/stop`. A core stop leaves this Petal's `status.json` at `stopped: false`; core `session.json` is authoritative.
- Upgrading from routes without `<i>`: reconcile pending operations on the old build, keep its package and records, check old withdrawal nonces before retrying, and revoke old venue agents before creating numbered sessions.

## 6. Builder fees and account mode

- An order carrying a builder fee (`{"b": "<0xbuilder>", "f": <tenths of a basis point>}` in the order's `builder`) is written to `mainnet/exchange/<w>/<i>/builder_order.json`, with `order.json`'s body; `order.json` refuses a builder. Owner-signed only: no delegated session route accepts a builder, and `new.json` takes no builder bound. Needs Bloom v0.5.2 or later.
- Rules: core perps only (spot, HIP-3 perps and outcome markets are refused); a builder-bearing sell must be post-only (`Alo`); no trigger orders; no `vaultAddress`; `f` at most 100 (0.1%, the venue's perp cap).
- Approve the builder first: write `{"max_fee_tenths_bps": 10}` to `approve_builder_fee.json` (`builder` is optional when this release embeds a default, which `settings/status.json` names; `0` revokes). Hyperliquid also requires the builder to hold 100 USDC in perps and to be in standard mode, and allows each user at most 10 active approvals.
- Account mode: Hyperliquid opens new accounts in `unifiedAccount`, which merges spot and perp USDC; there the venue refuses `usd_send.json`, and `usd_class_transfer.json` has nothing to move. `{"abstraction":"disabled","user":"<0xAddress>"}` to `set_abstraction.json` restores standard mode (`user` is required until this wallet has signed through the Petal once). Leaving unified mode splits the balances and can reduce the margin behind open perp positions; tell the owner that before writing the change, since the ceremony does not show it.
- Once this Petal has seen an owner signature it knows the account's address and refuses an unapproved builder, a transfer the mode forbids, or (in standard mode) a withdrawal above `withdrawable` before the ceremony; before that, the venue refuses after it. Read `abstraction.json` and `max_builder_fee/<0xBuilder>.json` first.
- Without needing the address, an order whose asset id is unknown, whose price has more than 5 significant figures or more decimals than the asset allows, or whose size has more than `szDecimals` decimals is refused before the ceremony, as are `expiresAfter` in the past and leverage above the asset's `maxLeverage`. The venue would reject each of these after the owner approved. A spot `a` is 10000 plus the pair's `index` field in `spot_meta.json`, not its position; HIP-3 and outcome assets are left to the venue's own check.
