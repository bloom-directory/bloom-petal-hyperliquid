petal::route_file!(
    spec: petal::signing_write_spec("hyperliquid.approve_builder_fee")
        .caps(&["bloom:http", "bloom:store", "bloom:sign"]),
    read: |_ctx: &petal::Ctx| {
        petal::read_json_value(&crate::serde_json::json!({
            "description": "write a Hyperliquid approveBuilderFee request approving a maximum fee for a builder; must be signed by the main wallet and may require Bloom approval",
            "body": {
                "builder": "optional lowercase 0x builder address; omit to use this release's default builder, which settings/status.json names; required when no default is configured",
                "max_fee_tenths_bps": "maximum builder fee in tenths of a basis point (10 = 1bp), 0 through 100; 0 revokes the approval. This Petal places builder-bearing orders only on core perps, where the venue caps the fee at 100 (0.1%), so the approval is capped there too: a standing grant above it could never be used from here",
                "nonce": "optional unsigned integer in milliseconds. Omit it; the Petal reserves one and reuses it when you retry the same body, so a retry cannot send twice"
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
        crate::approve_builder_fee(ctx, network, wallet, body)
    }
);
