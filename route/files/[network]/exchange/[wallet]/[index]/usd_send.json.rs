petal::route_file!(
    spec: petal::signing_write_spec("hyperliquid.usd_send")
        .caps(&["bloom:http", "bloom:store", "bloom:sign"]),
    read: |_ctx: &petal::Ctx| {
        petal::read_json_value(&crate::serde_json::json!({
            "description": "write a Hyperliquid usdSend request; owner signing may require Bloom approval. Hyperliquid refuses this in unified account mode, which new accounts start in. Once an owner signature has taught this Petal the account's address it is refused here before any ceremony; before that, the venue's refusal comes after one. Read users/<account>/abstraction.json and write {\"abstraction\":\"disabled\",\"user\":\"<this account's address>\"} to set_abstraction.json first to restore standard mode, which splits spot and perp USDC and can reduce the margin behind open perp positions (user is required until this Petal has seen one of the wallet's owner signatures, and must be the signing account)",
            "body": {
                "destination": "0x-prefixed account address",
                "amount": "positive USDC decimal with at most 6 decimal places",
                "nonce": "optional unsigned integer in milliseconds. Omit it; the Petal reserves one and reuses it when you retry the same body, so a retry cannot send twice"
            },
            "example": {"destination": "<0x recipient address>", "amount": "1"},
            "success_evidence": "after the owner approves and the same body is written again, last_response.json has status ok; it holds only the latest owner exchange response for this account"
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
        crate::usd_send(ctx, network, wallet, body)
    }
);
