petal::route_file!(spec: petal::static_read_spec(), read: |_ctx: &petal::Ctx| {
    petal::read_json_value(&"# Asset IDs\n\nRead `<network>/asset_contexts/<COIN>.json` for a single perp's `asset_id`, `szDecimals`, `maxLeverage`, and live `markPx`/`midPx` without dumping the full `perp_meta.json`.\nSpot ids use `10000 + index` where `index` is each pair's `index` field in `<network>/spot_meta.json`, not its position in the list, which has gaps.\n")
});
