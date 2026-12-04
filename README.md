# Hyperliquid Petal

All paths are under `petals/hyperliquid/`. Use `mainnet` (or `testnet`), wallet `<w>`, and account index `<i>` (e.g. `main/0`).

## 1. Check account and market

- `mainnet/users/<0xAddress>/clearinghouse.json` — perp margin, withdrawable USDC, and open positions (`<0xAddress>` is `wallets/<w>/<i>/address.evm`).
- `mainnet/asset_contexts/<COIN>.json` — one-read lookup returning `asset_id` (`a`), `meta` (`szDecimals`, `maxLeverage`), and live `context` (`markPx`, `midPx`). Prefer this over dumping the full `perp_meta.json`.
- `mainnet/users/<0xAddress>/open_orders.json`, `fills.json`, `spot_state.json`.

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

- `cancel.json`, `cancel_by_cloid.json`, `usd_send.json`, `usd_class_transfer.json`, `withdraw.json` (Arbitrum USDC withdrawal; status in `withdrawals/<nonce>.json`).
- Delegated sessions: `mainnet/agent_sessions/<w>/<i>/`.
