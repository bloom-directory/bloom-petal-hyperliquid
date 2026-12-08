petal::route_file!(spec: petal::static_read_spec(), read: |_ctx: &petal::Ctx| {
    petal::read_json_value(&"# Asset IDs\n\nRead `<network>/asset_contexts/<COIN>.json` for a single perp's `asset_id`, `szDecimals`, `maxLeverage`, and live `markPx`/`midPx` without dumping the full `perp_meta.json`.\nSpot ids use `10000 + spot_index` from `<network>/spot_meta.json`.\n")
});
