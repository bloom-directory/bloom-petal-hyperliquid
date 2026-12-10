petal::route_file!(
    spec: petal::signing_write_spec("hyperliquid.update_leverage")
        .caps(&["bloom:http", "bloom:store", "bloom:sign"]),
    read: |_ctx: &petal::Ctx| {
        let example = |raw: &str| crate::serde_json::from_str::<crate::serde_json::Value>(raw).unwrap_or_default();
        petal::read_json_value(&crate::serde_json::json!({
            "description": "Write one JSON object to set perp leverage (1..=50) for an asset. Signed actions require Bloom owner approval.",
            "example": example(r#"{"action":{"type":"updateLeverage","asset":1,"isCross":true,"leverage":3}}"#),
            "fields": {
                "action": {
                    "type": "required string: \"updateLeverage\"",
                    "asset": "required perp asset_id from <network>/asset_contexts/<COIN>.json; a core perp id outside perp_meta.json's universe is refused here before any ceremony, while a HIP-3 id (100000 and up) is left to the venue",
                    "isCross": "required boolean: true for cross margin, false for isolated",
                    "leverage": "required integer 1..=50, at most the asset's maxLeverage from <network>/perp_meta.json; more is refused here before any ceremony"
                }
            }
        }))
    },
    write: |ctx: &petal::Ctx, body: &[u8]| {
        if let Err(response) = crate::validate_body_size(body) {
            return response;
        }
        let network = match petal::param(ctx, "network").and_then(|value| {
            crate::Network::parse(value).map_err(|error| petal::error(-3, error))
        }) {
            Ok(network) => network,
            Err(response) => return response,
        };
        let wallet = match petal::param(ctx, "wallet").and_then(|value| {
            crate::parse_wallet_id(value).map_err(|error| petal::error(-3, error))
        }) {
            Ok(wallet) => wallet,
            Err(response) => return response,
        };
        let request = match crate::serde_json::from_slice::<crate::SignSubmit>(body) {
            Ok(request) => request,
            Err(error) => return petal::error(-3, format!("invalid exchange body: {error}")),
        };
        if !matches!(
            &request.action,
            crate::ExchangeAction::UpdateLeverage { .. }
        ) {
            return petal::error(
                -3,
                format!(
                    "update_leverage.json cannot submit action type {}",
                    request.action.kind()
                ),
            );
        }
        crate::owner_action_write(
            ctx,
            network,
            wallet,
            "update_leverage.json",
            body,
            request,
        )
    }
);
