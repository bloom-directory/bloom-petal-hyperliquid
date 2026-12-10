petal::route_file!(
    spec: petal::signing_write_spec("hyperliquid.usd_class_transfer")
        .caps(&["bloom:http", "bloom:store", "bloom:sign"]),
    read: |_ctx: &petal::Ctx| {
        petal::read_json_value(&crate::serde_json::json!({
            "description": "write a Hyperliquid usdClassTransfer request moving USDC between this wallet's spot and perp engines; owner signing may require Bloom approval. In unified account mode, which new accounts start in, spot and perp USDC are one balance: there is nothing to move, orders already draw on the whole balance, and Hyperliquid refuses this request. Once an owner signature has taught this Petal the account's address it is refused here before any ceremony; before that, the venue's refusal comes after one. Read users/<account>/abstraction.json first. Only if this account must hold spot and perp USDC apart, write {\"abstraction\":\"disabled\",\"user\":\"<this account's address>\"} to set_abstraction.json to restore standard mode, which splits the balances and can reduce the margin behind open perp positions (user is required until this Petal has seen one of the wallet's owner signatures, and must be the signing account)",
            "body": {
                "amount": "positive USDC decimal with at most 6 decimal places",
                "to_perp": "true moves spot USDC into perp, false moves perp USDC into spot",
                "nonce": "optional unsigned integer in milliseconds. Omit it; the Petal reserves one and reuses it when you retry the same body, so a retry cannot send twice"
            },
            "example": {"amount": "10", "to_perp": true},
            "success_evidence": "after the owner approves and the same body is written again, users/<owner_address>/spot_state.json and clearinghouse.json show the moved USDC; read owner_address from wallets/<wallet>/<index>/address.evm"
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
        crate::usd_class_transfer(ctx, network, wallet, body)
    }
);
