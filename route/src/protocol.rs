use alloy_dyn_abi::eip712::TypedData;
use alloy_primitives::{Address, B256, Signature};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha3::{Digest, Keccak256};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SigningPayload {
    pub preimage: Vec<u8>,
    pub hash: B256,
    pub review: Vec<u8>,
}

fn typed_signing_payload(td: &TypedData) -> Result<SigningPayload, String> {
    let mut preimage = Vec::with_capacity(66);
    preimage.extend_from_slice(&[0x19, 0x01]);
    preimage.extend_from_slice(td.domain().separator().as_slice());
    preimage.extend_from_slice(td.hash_struct().map_err(|e| e.to_string())?.as_slice());
    let hash = B256::from_slice(&Keccak256::digest(&preimage));
    let review = serde_json::to_vec(&json!({
        "schema":"bloom.message.review.v1", "kind":"eip712", "typed_data":td
    }))
    .map_err(|error| error.to_string())?;
    Ok(SigningPayload {
        preimage,
        hash,
        review,
    })
}

pub const MAINNET_URL: &str = "https://api.hyperliquid.xyz";
pub const TESTNET_URL: &str = "https://api.hyperliquid-testnet.xyz";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Network {
    Mainnet,
    Testnet,
}
impl Network {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "mainnet" => Ok(Self::Mainnet),
            "testnet" => Ok(Self::Testnet),
            _ => Err(format!("unsupported network {raw}")),
        }
    }
    pub fn url(self) -> &'static str {
        match self {
            Self::Mainnet => MAINNET_URL,
            Self::Testnet => TESTNET_URL,
        }
    }
    pub fn chain(self) -> &'static str {
        match self {
            Self::Mainnet => "Mainnet",
            Self::Testnet => "Testnet",
        }
    }
    /// The network's path segment under `/petals/hyperliquid/`.
    pub fn dir(self) -> &'static str {
        match self {
            Self::Mainnet => "mainnet",
            Self::Testnet => "testnet",
        }
    }
    pub fn source(self) -> &'static str {
        match self {
            Self::Mainnet => "a",
            Self::Testnet => "b",
        }
    }
    pub fn signature_chain_id(self) -> u64 {
        // Hyperliquid's official SDK signs user actions on this fixed EIP-712
        // chain for both environments; `hyperliquidChain` provides the
        // Mainnet/Testnet replay separation.
        0x66eee
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignatureJson {
    pub r: String,
    pub s: String,
    pub v: u8,
}
impl SignatureJson {
    pub fn from_raw(raw: &[u8]) -> Result<Self, String> {
        let sig = Signature::from_raw(raw).map_err(|e| format!("invalid signature: {e}"))?;
        let b = sig.as_bytes();
        let mut v = b[64];
        if v < 27 {
            v += 27;
        }
        Ok(Self {
            r: format!("0x{}", hex::encode(&b[..32])),
            s: format!("0x{}", hex::encode(&b[32..64])),
            v,
        })
    }

    pub fn validate(&self) -> Result<(), String> {
        fn part(name: &str, value: &str) -> Result<(), String> {
            if value.len() != 66
                || !value.starts_with("0x")
                || !value[2..].bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Err(format!("signature {name} must be a 32-byte 0x hex string"));
            }
            Ok(())
        }
        part("r", &self.r)?;
        part("s", &self.s)?;
        if !matches!(self.v, 27 | 28) {
            return Err("signature v must be 27 or 28".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
#[serde(deny_unknown_fields)]
pub enum ExchangeAction {
    #[serde(rename = "order")]
    Order {
        orders: Vec<OrderWire>,
        grouping: Grouping,
        #[serde(skip_serializing_if = "Option::is_none")]
        builder: Option<BuilderFee>,
    },
    #[serde(rename = "cancel")]
    Cancel {
        cancels: Vec<CancelWire>,
        #[serde(rename = "f", skip_serializing_if = "Option::is_none")]
        fast: Option<bool>,
    },
    #[serde(rename = "cancelByCloid")]
    CancelByCloid {
        cancels: Vec<CancelByCloidWire>,
        #[serde(rename = "f", skip_serializing_if = "Option::is_none")]
        fast: Option<bool>,
    },
    #[serde(rename = "scheduleCancel")]
    ScheduleCancel {
        #[serde(skip_serializing_if = "Option::is_none")]
        time: Option<u64>,
    },
    #[serde(rename = "updateLeverage")]
    UpdateLeverage {
        asset: u32,
        #[serde(rename = "isCross")]
        is_cross: bool,
        leverage: u32,
    },
}
impl ExchangeAction {
    /// Broker reserves four fields for network, nonce, vault and expiry.
    /// Count the serialized leaves so optional client IDs and trigger fields
    /// consume the same budget as they do in the owner review.
    pub fn validate_owner_review(&self) -> Result<(), String> {
        fn leaves(value: &Value) -> usize {
            match value {
                Value::Object(values) => values.values().map(leaves).sum::<usize>().max(1),
                Value::Array(values) => values.iter().map(leaves).sum::<usize>().max(1),
                _ => 1,
            }
        }
        let action = serde_json::to_value(self).map_err(|error| error.to_string())?;
        if 4 + leaves(&action) > 256 {
            return Err("action exceeds Broker's 256-field owner review limit; split the batch into smaller requests".into());
        }
        Ok(())
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::Order { .. } => "order",
            Self::Cancel { .. } => "cancel",
            Self::CancelByCloid { .. } => "cancelByCloid",
            Self::ScheduleCancel { .. } => "scheduleCancel",
            Self::UpdateLeverage { .. } => "updateLeverage",
        }
    }
    pub fn intent(&self) -> &'static str {
        match self {
            Self::Order {
                builder: Some(_), ..
            } => BUILDER_ORDER_INTENT,
            Self::Order { .. } => "hyperliquid.order",
            Self::Cancel { .. } => "hyperliquid.cancel",
            Self::CancelByCloid { .. } => "hyperliquid.cancel_by_cloid",
            Self::ScheduleCancel { .. } => "hyperliquid.schedule_cancel",
            Self::UpdateLeverage { .. } => "hyperliquid.update_leverage",
        }
    }
    /// True for an order that names a builder, and therefore declares a fee.
    pub fn carries_builder(&self) -> bool {
        matches!(
            self,
            Self::Order {
                builder: Some(_),
                ..
            }
        )
    }
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::Order {
                orders, builder, ..
            } => {
                if orders.is_empty() {
                    return Err("orders must not be empty".into());
                }
                for o in orders {
                    o.validate()?;
                }
                if let Some(builder) = builder {
                    parse_address(&builder.address)?;
                    if builder.address != builder.address.to_ascii_lowercase() {
                        return Err("builder address must be lowercase".into());
                    }
                    if builder.fee_tenths_bps == 0 {
                        return Err("builder fee must be greater than zero".into());
                    }
                    // The perp cap, whatever the legs: a builder-bearing leg
                    // is signed here only on a core perp, since the fee
                    // claim refuses spot, HIP-3 and outcome legs before any
                    // bound is computed, and `approve_builder_fee` is capped
                    // at the same ceiling, the most any order placed here can
                    // charge. The venue's higher spot ceiling is unreachable
                    // from this Petal and is not stated here.
                    if builder.fee_tenths_bps > MAX_PERP_BUILDER_FEE_TENTHS_BPS {
                        return Err(format!(
                            "builder fee exceeds the venue cap of {MAX_PERP_BUILDER_FEE_TENTHS_BPS} tenths of a basis point for perp orders, the only orders that may carry a builder fee here"
                        ));
                    }
                }
            }
            Self::Cancel { cancels, fast } => {
                if cancels.is_empty() {
                    return Err("cancels must not be empty".into());
                };
                if *fast == Some(false) {
                    return Err("omit f when false".into());
                }
            }
            Self::CancelByCloid { cancels, fast } => {
                if cancels.is_empty() {
                    return Err("cancels must not be empty".into());
                };
                if *fast == Some(false) {
                    return Err("omit f when false".into());
                };
                for c in cancels {
                    validate_cloid(&c.cloid)?;
                }
            }
            Self::ScheduleCancel { .. } => {}
            Self::UpdateLeverage { leverage, .. } => {
                if *leverage == 0 || *leverage > 50 {
                    return Err("leverage must be 1..=50".into());
                }
            }
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrderWire {
    #[serde(rename = "a")]
    pub asset: u32,
    #[serde(rename = "b")]
    pub is_buy: bool,
    #[serde(rename = "p")]
    pub price: String,
    #[serde(rename = "s")]
    pub size: String,
    #[serde(rename = "r")]
    pub reduce_only: bool,
    #[serde(rename = "t")]
    pub order_type: OrderTypeWire,
    #[serde(rename = "c", skip_serializing_if = "Option::is_none")]
    pub cloid: Option<String>,
}
impl OrderWire {
    fn validate(&self) -> Result<(), String> {
        decimal("price", &self.price)?;
        validate_price_figures("price", &self.price)?;
        decimal("size", &self.size)?;
        if let Some(c) = &self.cloid {
            validate_cloid(c)?;
        }
        match (&self.order_type.limit, &self.order_type.trigger) {
            (Some(_), None) => {}
            (None, Some(trigger)) => {
                decimal("triggerPx", &trigger.trigger_px)?;
                validate_price_figures("triggerPx", &trigger.trigger_px)?;
            }
            _ => return Err("order type must contain exactly one of limit or trigger".into()),
        }
        Ok(())
    }

    /// Every price this leg carries: the limit price, and the trigger price
    /// of a trigger order.
    pub fn prices(&self) -> Vec<(&'static str, &str)> {
        let mut prices = vec![("price", self.price.as_str())];
        if let Some(trigger) = &self.order_type.trigger {
            prices.push(("triggerPx", trigger.trigger_px.as_str()));
        }
        prices
    }
}

/// Hyperliquid's price precision: an integer is always accepted; any other
/// price may carry at most five significant figures. The per-asset decimal
/// bound (`6 - szDecimals` for perps, `8 - szDecimals` for spot) needs the
/// venue's metadata and is checked in the write path, see
/// `check_leg_precision`.
pub const MAX_PRICE_SIGNIFICANT_FIGURES: usize = 5;

/// Significant figures of a canonical decimal: its digits without leading
/// zeros (a canonical decimal carries no trailing zeros after the point).
pub fn significant_figures(raw: &str) -> usize {
    raw.chars()
        .filter(char::is_ascii_digit)
        .skip_while(|c| *c == '0')
        .count()
}

/// Digits after the decimal point of a canonical decimal; none for an
/// integer.
pub fn decimal_places(raw: &str) -> usize {
    raw.split_once('.').map_or(0, |(_, frac)| frac.len())
}

/// Refuses a non-integer price with more than five significant figures, which
/// the venue rejects on arrival. Runs after `decimal`, so `raw` is canonical.
pub fn validate_price_figures(name: &str, raw: &str) -> Result<(), String> {
    if !raw.contains('.') {
        return Ok(());
    }
    let figures = significant_figures(raw);
    if figures > MAX_PRICE_SIGNIFICANT_FIGURES {
        return Err(format!(
            "{name} {raw} has {figures} significant figures; Hyperliquid accepts at most {MAX_PRICE_SIGNIFICANT_FIGURES} unless the price is an integer"
        ));
    }
    Ok(())
}

/// The decimal bounds one asset puts on an order leg. `price_decimals` is
/// `6 - szDecimals` for a perp and `8 - szDecimals` for a spot pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetPrecision {
    pub name: String,
    pub sz_decimals: usize,
    pub price_decimals: usize,
}

impl AssetPrecision {
    pub fn perp(name: impl Into<String>, sz_decimals: usize) -> Self {
        Self {
            name: name.into(),
            sz_decimals,
            price_decimals: 6usize.saturating_sub(sz_decimals),
        }
    }
    pub fn spot(name: impl Into<String>, sz_decimals: usize) -> Self {
        Self {
            name: name.into(),
            sz_decimals,
            price_decimals: 8usize.saturating_sub(sz_decimals),
        }
    }
}

/// Refuses a leg whose size or prices carry more decimals than the asset
/// allows; the venue would reject the whole order after the ceremony.
pub fn check_leg_precision(leg: &OrderWire, asset: &AssetPrecision) -> Result<(), String> {
    let size_decimals = decimal_places(&leg.size);
    if size_decimals > asset.sz_decimals {
        return Err(format!(
            "size {} has {size_decimals} decimals; {} (asset {}) allows at most {} (its szDecimals)",
            leg.size, asset.name, leg.asset, asset.sz_decimals
        ));
    }
    for (name, price) in leg.prices() {
        let places = decimal_places(price);
        if places > asset.price_decimals {
            return Err(format!(
                "{name} {price} has {places} decimals; {} (asset {}) allows at most {} (szDecimals {})",
                asset.name, leg.asset, asset.price_decimals, asset.sz_decimals
            ));
        }
    }
    Ok(())
}

/// Refuses leverage above the asset's own ceiling, which `validate` cannot
/// see: it only bounds the venue-wide `1..=50`.
pub fn check_leverage_bound(
    leverage: u32,
    asset: u32,
    name: &str,
    max_leverage: u32,
) -> Result<(), String> {
    if leverage > max_leverage {
        return Err(format!(
            "leverage {leverage} exceeds {name}'s maxLeverage of {max_leverage} (asset {asset}, from perp_meta.json)"
        ));
    }
    Ok(())
}

/// An `expiresAfter` at or before now would be rejected by the venue on
/// arrival, after the owner approved it.
pub fn validate_expires_after(expires_after: Option<u64>, now_ms: u64) -> Result<(), String> {
    match expires_after {
        Some(expires) if expires <= now_ms => Err(format!(
            "expiresAfter {expires} is not after the current time {now_ms} (milliseconds since the epoch); omit it or set a later time"
        )),
        _ => Ok(()),
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Grouping {
    #[serde(rename = "na")]
    Na,
    #[serde(rename = "normalTpsl")]
    NormalTpsl,
    #[serde(rename = "positionTpsl")]
    PositionTpsl,
}
/// Core perpetual asset ids are below this offset; spot asset ids are
/// `SPOT_ASSET_ID_OFFSET + spot pair index`.
pub const SPOT_ASSET_ID_OFFSET: u32 = 10_000;
/// Builder-deployed (HIP-3) perpetual asset ids are
/// `HIP3_ASSET_ID_OFFSET + perp_dex_index * 10_000 + index_in_meta`, below
/// `OUTCOME_ASSET_ID_OFFSET`.
pub const HIP3_ASSET_ID_OFFSET: u32 = 100_000;
/// Outcome asset ids are `OUTCOME_ASSET_ID_OFFSET + 10 * outcome + side`.
pub const OUTCOME_ASSET_ID_OFFSET: u32 = 100_000_000;
/// A core (non-HIP-3) perpetual.
pub fn is_core_perp_asset(asset: u32) -> bool {
    asset < SPOT_ASSET_ID_OFFSET
}
/// A spot pair: between the spot and HIP-3 offsets.
pub fn is_spot_asset(asset: u32) -> bool {
    (SPOT_ASSET_ID_OFFSET..HIP3_ASSET_ID_OFFSET).contains(&asset)
}
/// A builder-deployed (HIP-3) perpetual.
pub fn is_hip3_perp_asset(asset: u32) -> bool {
    (HIP3_ASSET_ID_OFFSET..OUTCOME_ASSET_ID_OFFSET).contains(&asset)
}
/// An outcome market.
pub fn is_outcome_asset(asset: u32) -> bool {
    asset >= OUTCOME_ASSET_ID_OFFSET
}
/// Hyperliquid's venue-enforced builder fee ceiling for perpetual orders
/// (0.1%), expressed in tenths of a basis point, the unit of `BuilderFee::f`.
pub const MAX_PERP_BUILDER_FEE_TENTHS_BPS: u32 = 100;
/// The operation class every builder-bearing order signs under; only an
/// owner signs one, since `session_policy` refuses a session order that
/// carries a builder. It is the only class in this Petal whose claims
/// declare a fee, so Bloom can enroll it as fee-bearing while
/// `hyperliquid.order` and `hyperliquid.agent_action` stay fee-free. Broker
/// requires a class to be uniformly one or the other: it refuses a
/// fee-declaring claim in a fee-free class (`FEE_NOT_ALLOWED`) and a fee-free
/// claim in a fee-bearing one (`FEE_REQUIRED`), so a mixed class would refuse
/// one kind of order whichever way it was enrolled.
pub const BUILDER_ORDER_INTENT: &str = "hyperliquid.builder_order";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuilderFee {
    #[serde(rename = "b")]
    pub address: String,
    #[serde(rename = "f")]
    pub fee_tenths_bps: u32,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrderTypeWire {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<LimitOrderType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger: Option<TriggerOrderType>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitOrderType {
    pub tif: TimeInForce,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TriggerOrderType {
    #[serde(rename = "isMarket")]
    pub is_market: bool,
    #[serde(rename = "triggerPx")]
    pub trigger_px: String,
    pub tpsl: TpSl,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum TimeInForce {
    #[serde(rename = "Alo")]
    Alo,
    #[serde(rename = "Ioc")]
    Ioc,
    #[serde(rename = "Gtc")]
    Gtc,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TpSl {
    Tp,
    Sl,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelWire {
    #[serde(rename = "a")]
    pub asset: u32,
    #[serde(rename = "o")]
    pub oid: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelByCloidWire {
    pub asset: u32,
    pub cloid: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignSubmit {
    pub action: ExchangeAction,
    #[serde(default)]
    pub nonce: Option<u64>,
    #[serde(default, rename = "vaultAddress")]
    pub vault_address: Option<String>,
    #[serde(default, rename = "expiresAfter")]
    pub expires_after: Option<u64>,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedSubmit {
    pub action: ExchangeAction,
    pub nonce: u64,
    pub signature: SignatureJson,
    #[serde(default, rename = "vaultAddress")]
    pub vault_address: Option<String>,
    #[serde(default, rename = "expiresAfter")]
    pub expires_after: Option<u64>,
}

pub fn parse_address(raw: &str) -> Result<Address, String> {
    if raw.len() != 42 || !raw.starts_with("0x") || !raw[2..].chars().all(|c| c.is_ascii_hexdigit())
    {
        return Err("address must be a 42-character 0x hex string".into());
    };
    raw.parse().map_err(|e| format!("address: {e}"))
}
/// Whether two orders in one batch share a client order id, ignoring hex case.
/// Reconciliation finds an order by its id, so a shared one is ambiguous.
pub fn shares_cloid(orders: &[OrderWire]) -> bool {
    let mut cloids: Vec<String> = orders
        .iter()
        .filter_map(|order| order.cloid.as_deref().map(str::to_ascii_lowercase))
        .collect();
    cloids.sort();
    cloids.windows(2).any(|pair| pair[0] == pair[1])
}
/// Every order must carry its own client order id.
///
/// An order whose submission is uncertain is reconciled by `c`: it is what
/// finds the order in `frontend_open_orders.json` and `fills.json`, and what
/// the session routes' correlated receipts are keyed on. An order without one
/// cannot be reconciled at all, and two orders sharing one are ambiguous, so
/// both are refused before anything is signed or sent.
///
/// Shared by all three order routes so the rule cannot drift between them.
pub fn validate_order_cloids(orders: &[OrderWire]) -> Result<(), String> {
    if orders.iter().any(|order| order.cloid.is_none()) {
        return Err(
            "every order needs c, a unique client order id (0x plus 32 hex digits), so an uncertain submission can be reconciled"
                .into(),
        );
    }
    if shares_cloid(orders) {
        return Err("two orders share c; give each order its own client order id".into());
    }
    Ok(())
}

pub fn validate_cloid(raw: &str) -> Result<(), String> {
    if raw.len() != 34 || !raw.starts_with("0x") || !raw[2..].chars().all(|c| c.is_ascii_hexdigit())
    {
        Err("cloid must be a 34-character 0x hex string".into())
    } else {
        Ok(())
    }
}
fn decimal(name: &str, raw: &str) -> Result<(), String> {
    if raw.is_empty()
        || raw.len() > 40
        || raw.starts_with('-')
        || raw.starts_with('+')
        || raw.contains('e')
        || raw.contains('E')
        || raw.starts_with('.')
        || raw.ends_with('.')
        || raw.contains("..")
        || raw.ends_with('0') && raw.contains('.')
        || !raw.chars().all(|c| c.is_ascii_digit() || c == '.')
    {
        Err(format!("{name} must be a canonical decimal"))
    } else {
        let value = raw
            .parse::<f64>()
            .map_err(|_| format!("{name} is not a decimal"))?;
        if !value.is_finite() || value <= 0.0 {
            return Err(format!("{name} must be > 0"));
        }
        Ok(())
    }
}

/// Renders a builder fee expressed in tenths of a basis point (the `f` unit
/// used everywhere else in this Petal) as the percent string Hyperliquid's
/// `approveBuilderFee` action expects for `maxFeeRate` (e.g. `f = 1` is the
/// official SDK's `"0.001%"`). Pure integer math keeps this exact: `f` tenths
/// of a bp is `f / 1000` percent.
pub fn builder_fee_max_rate_string(fee_tenths_bps: u32) -> String {
    let whole = fee_tenths_bps / 1_000;
    let frac = fee_tenths_bps % 1_000;
    if frac == 0 {
        format!("{whole}%")
    } else {
        let mut frac_digits = format!("{frac:03}");
        while frac_digits.ends_with('0') {
            frac_digits.pop();
        }
        format!("{whole}.{frac_digits}%")
    }
}

pub fn action_hash(
    action: &ExchangeAction,
    nonce: u64,
    vault: Option<Address>,
    expires: Option<u64>,
) -> Result<B256, String> {
    let mut bytes = rmp_serde::to_vec_named(action).map_err(|e| e.to_string())?;
    bytes.extend_from_slice(&nonce.to_be_bytes());
    match vault {
        Some(a) => {
            bytes.push(1);
            bytes.extend_from_slice(a.as_slice())
        }
        None => bytes.push(0),
    }
    if let Some(e) = expires {
        bytes.push(0);
        bytes.extend_from_slice(&e.to_be_bytes())
    }
    Ok(B256::from_slice(&Keccak256::digest(bytes)))
}
fn typed_agent(network: Network, connection: B256) -> Result<TypedData, String> {
    serde_json::from_value(json!({"types":{"EIP712Domain":[{"name":"name","type":"string"},{"name":"version","type":"string"},{"name":"chainId","type":"uint256"},{"name":"verifyingContract","type":"address"}],"Agent":[{"name":"source","type":"string"},{"name":"connectionId","type":"bytes32"}]},"primaryType":"Agent","domain":{"name":"Exchange","version":"1","chainId":1337,"verifyingContract":"0x0000000000000000000000000000000000000000"},"message":{"source":network.source(),"connectionId":format!("{connection:#x}")}})).map_err(|e|e.to_string())
}
pub fn l1_signing_hash(
    network: Network,
    action: &ExchangeAction,
    nonce: u64,
    vault: Option<Address>,
    expires: Option<u64>,
) -> Result<B256, String> {
    let td = typed_agent(network, action_hash(action, nonce, vault, expires)?)?;
    let hash: B256 = td.eip712_signing_hash().map_err(|e| e.to_string())?;
    Ok(hash)
}
pub fn l1_signing_payload(
    network: Network,
    action: &ExchangeAction,
    nonce: u64,
    vault: Option<Address>,
    expires: Option<u64>,
) -> Result<SigningPayload, String> {
    let mut payload = typed_signing_payload(&typed_agent(
        network,
        action_hash(action, nonce, vault, expires)?,
    )?)?;
    payload.review = serde_json::to_vec(&json!({
        "schema":"bloom.message.review.v1", "kind":"hyperliquid_l1",
        "network":match network { Network::Mainnet => "mainnet", Network::Testnet => "testnet" },
        "action":action, "nonce":nonce,
        "vault_address":vault.map(|address| format!("{address:#x}")), "expires_after":expires
    }))
    .map_err(|error| error.to_string())?;
    Ok(payload)
}
fn user_typed(network: Network, kind: &str, message: Value) -> Result<TypedData, String> {
    let (type_name, type_fields) = match kind {
        "approveAgent" => (
            "ApproveAgent",
            json!([{"name":"hyperliquidChain","type":"string"},{"name":"agentAddress","type":"address"},{"name":"agentName","type":"string"},{"name":"nonce","type":"uint64"}]),
        ),
        "usdSend" => (
            "UsdSend",
            json!([{"name":"hyperliquidChain","type":"string"},{"name":"destination","type":"string"},{"name":"amount","type":"string"},{"name":"time","type":"uint64"}]),
        ),
        "usdClassTransfer" => (
            "UsdClassTransfer",
            json!([{"name":"hyperliquidChain","type":"string"},{"name":"amount","type":"string"},{"name":"toPerp","type":"bool"},{"name":"nonce","type":"uint64"}]),
        ),
        "userSetAbstraction" => (
            "UserSetAbstraction",
            json!([{"name":"hyperliquidChain","type":"string"},{"name":"user","type":"address"},{"name":"abstraction","type":"string"},{"name":"nonce","type":"uint64"}]),
        ),
        "approveBuilderFee" => (
            "ApproveBuilderFee",
            json!([{"name":"hyperliquidChain","type":"string"},{"name":"maxFeeRate","type":"string"},{"name":"builder","type":"address"},{"name":"nonce","type":"uint64"}]),
        ),
        "withdraw3" => (
            "Withdraw",
            json!([{"name":"hyperliquidChain","type":"string"},{"name":"destination","type":"string"},{"name":"amount","type":"string"},{"name":"time","type":"uint64"}]),
        ),
        _ => return Err("unsupported user action".into()),
    };
    let primary_type = format!("HyperliquidTransaction:{type_name}");
    serde_json::from_value(json!({"types":{"EIP712Domain":[{"name":"name","type":"string"},{"name":"version","type":"string"},{"name":"chainId","type":"uint256"},{"name":"verifyingContract","type":"address"}],primary_type.clone():type_fields},"primaryType":primary_type,"domain":{"name":"HyperliquidSignTransaction","version":"1","chainId":network.signature_chain_id(),"verifyingContract":"0x0000000000000000000000000000000000000000"},"message":message})).map_err(|e|e.to_string())
}
pub fn approve_agent_hash(
    network: Network,
    agent: Address,
    name: &str,
    nonce: u64,
) -> Result<(Value, B256), String> {
    let msg = json!({"hyperliquidChain":network.chain(),"agentAddress":format!("{agent:#x}"),"agentName":name,"nonce":nonce});
    let td = user_typed(network, "approveAgent", msg)?;
    let hash: B256 = td.eip712_signing_hash().map_err(|e| e.to_string())?;
    Ok((
        json!({"type":"approveAgent","hyperliquidChain":network.chain(),"signatureChainId":format!("0x{:x}",network.signature_chain_id()),"agentAddress":format!("{agent:#x}"),"agentName":name,"nonce":nonce}),
        hash,
    ))
}
pub fn approve_agent_payload(
    network: Network,
    agent: Address,
    name: &str,
    nonce: u64,
) -> Result<(Value, SigningPayload), String> {
    let msg = json!({"hyperliquidChain":network.chain(),"agentAddress":format!("{agent:#x}"),"agentName":name,"nonce":nonce});
    let payload = typed_signing_payload(&user_typed(network, "approveAgent", msg)?)?;
    Ok((
        json!({"type":"approveAgent","hyperliquidChain":network.chain(),"signatureChainId":format!("0x{:x}",network.signature_chain_id()),"agentAddress":format!("{agent:#x}"),"agentName":name,"nonce":nonce}),
        payload,
    ))
}
/// Recovers the address that produced `raw` over `hash`.
///
/// This is the same recovery Hyperliquid performs to decide which account an
/// `approveAgent` action belongs to, so the address it yields is by definition
/// the account the session's orders will execute against. Taking the owner
/// address from here rather than from the request body is what keeps the
/// session's bounds (leverage, cancel-all, close-all) pointed at the account
/// that is actually at risk.
pub fn recover_signer(hash: &B256, raw: &[u8]) -> Result<String, String> {
    let sig = Signature::from_raw(raw).map_err(|e| format!("invalid signature: {e}"))?;
    let address = sig
        .recover_address_from_prehash(hash)
        .map_err(|e| format!("cannot recover owner address from signature: {e}"))?;
    Ok(format!("{address:#x}"))
}
/// Recovers the signer from a `SignatureJson` already produced for
/// submission, so callers that only hold the r/s/v form (the shape returned
/// once signing completes) don't need the raw 65-byte signature kept alive
/// separately just to answer "whose account did this actually sign for?".
pub fn recover_signer_from_json(hash: &B256, sig: &SignatureJson) -> Result<String, String> {
    let r: B256 = sig
        .r
        .parse()
        .map_err(|e| format!("invalid signature r: {e}"))?;
    let s: B256 = sig
        .s
        .parse()
        .map_err(|e| format!("invalid signature s: {e}"))?;
    let signature = Signature::from_scalars_and_parity(r, s, sig.v != 27);
    let address = signature
        .recover_address_from_prehash(hash)
        .map_err(|e| format!("cannot recover owner address from signature: {e}"))?;
    Ok(format!("{address:#x}"))
}
pub fn usd_send_hash(
    network: Network,
    destination: Address,
    amount: &str,
    nonce: u64,
) -> Result<(Value, B256), String> {
    let msg = json!({"hyperliquidChain":network.chain(),"destination":format!("{destination:#x}"),"amount":amount,"time":nonce});
    let td = user_typed(network, "usdSend", msg)?;
    let hash: B256 = td.eip712_signing_hash().map_err(|e| e.to_string())?;
    Ok((
        json!({"type":"usdSend","hyperliquidChain":network.chain(),"signatureChainId":format!("0x{:x}",network.signature_chain_id()),"destination":format!("{destination:#x}"),"amount":amount,"time":nonce}),
        hash,
    ))
}
pub fn usd_send_payload(
    network: Network,
    destination: Address,
    amount: &str,
    nonce: u64,
) -> Result<(Value, SigningPayload), String> {
    let msg = json!({"hyperliquidChain":network.chain(),"destination":format!("{destination:#x}"),"amount":amount,"time":nonce});
    let payload = typed_signing_payload(&user_typed(network, "usdSend", msg)?)?;
    Ok((
        json!({"type":"usdSend","hyperliquidChain":network.chain(),"signatureChainId":format!("0x{:x}",network.signature_chain_id()),"destination":format!("{destination:#x}"),"amount":amount,"time":nonce}),
        payload,
    ))
}
/// Builds the `withdraw3` user action and its EIP-712 signing payload for an
/// owner-approved withdrawal from Hyperliquid to an external chain.
///
/// Field order and the `HyperliquidTransaction:Withdraw` primary type follow
/// hyperliquid-python-sdk `WITHDRAW_SIGN_TYPES`/`sign_withdraw_from_bridge_action`
/// (revision 2fdb18f9517675ea03695a0962bd19eece9c83f0); the outer envelope nonce
/// must equal `time`, mirroring the SDK. `destination` is an external chain
/// address and is normalized to lowercase, matching the SDK's wire action.
pub fn withdraw_message(network: Network, destination: Address, amount: &str, time: u64) -> Value {
    json!({"hyperliquidChain":network.chain(),"destination":format!("{destination:#x}"),"amount":amount,"time":time})
}
pub fn withdraw_action(network: Network, destination: Address, amount: &str, time: u64) -> Value {
    json!({"type":"withdraw3","hyperliquidChain":network.chain(),"signatureChainId":format!("0x{:x}",network.signature_chain_id()),"destination":format!("{destination:#x}"),"amount":amount,"time":time})
}
pub fn withdraw_hash(
    network: Network,
    destination: Address,
    amount: &str,
    time: u64,
) -> Result<(Value, B256), String> {
    let msg = withdraw_message(network, destination, amount, time);
    let td = user_typed(network, "withdraw3", msg)?;
    let hash: B256 = td.eip712_signing_hash().map_err(|e| e.to_string())?;
    Ok((withdraw_action(network, destination, amount, time), hash))
}
pub fn withdraw_payload(
    network: Network,
    destination: Address,
    amount: &str,
    time: u64,
) -> Result<(Value, SigningPayload), String> {
    let msg = withdraw_message(network, destination, amount, time);
    let payload = typed_signing_payload(&user_typed(network, "withdraw3", msg)?)?;
    Ok((withdraw_action(network, destination, amount, time), payload))
}
fn usd_class_transfer_message(network: Network, amount: &str, to_perp: bool, nonce: u64) -> Value {
    json!({"hyperliquidChain":network.chain(),"amount":amount,"toPerp":to_perp,"nonce":nonce})
}
fn usd_class_transfer_action(network: Network, amount: &str, to_perp: bool, nonce: u64) -> Value {
    json!({"type":"usdClassTransfer","hyperliquidChain":network.chain(),"signatureChainId":format!("0x{:x}",network.signature_chain_id()),"amount":amount,"toPerp":to_perp,"nonce":nonce})
}
pub fn usd_class_transfer_hash(
    network: Network,
    amount: &str,
    to_perp: bool,
    nonce: u64,
) -> Result<(Value, B256), String> {
    let msg = usd_class_transfer_message(network, amount, to_perp, nonce);
    let td = user_typed(network, "usdClassTransfer", msg)?;
    let hash: B256 = td.eip712_signing_hash().map_err(|e| e.to_string())?;
    Ok((
        usd_class_transfer_action(network, amount, to_perp, nonce),
        hash,
    ))
}
pub fn usd_class_transfer_payload(
    network: Network,
    amount: &str,
    to_perp: bool,
    nonce: u64,
) -> Result<(Value, SigningPayload), String> {
    let msg = usd_class_transfer_message(network, amount, to_perp, nonce);
    let payload = typed_signing_payload(&user_typed(network, "usdClassTransfer", msg)?)?;
    Ok((
        usd_class_transfer_action(network, amount, to_perp, nonce),
        payload,
    ))
}
/// The account modes Hyperliquid's `userSetAbstraction` accepts, spelled as
/// the venue spells them. `disabled` is the standard account, with separate
/// spot and perp USDC; `unifiedAccount` merges them, and while it is active
/// the venue refuses `usdSend` and `usdClassTransfer` with "Action disabled
/// when unified account is active". The venue reports an account that never
/// set a mode as `default`, which is a reading, not a value it accepts here.
pub const ACCOUNT_ABSTRACTIONS: &[&str] = &["disabled", "unifiedAccount", "portfolioMargin"];
pub fn parse_account_abstraction(raw: &str) -> Result<&'static str, String> {
    ACCOUNT_ABSTRACTIONS
        .iter()
        .copied()
        .find(|mode| *mode == raw)
        .ok_or_else(|| {
            format!(
                "abstraction must be one of {}",
                ACCOUNT_ABSTRACTIONS.join(", ")
            )
        })
}
fn set_abstraction_message(
    network: Network,
    user: Address,
    abstraction: &str,
    nonce: u64,
) -> Value {
    json!({"hyperliquidChain":network.chain(),"user":format!("{user:#x}"),"abstraction":abstraction,"nonce":nonce})
}
fn set_abstraction_action(network: Network, user: Address, abstraction: &str, nonce: u64) -> Value {
    json!({"type":"userSetAbstraction","hyperliquidChain":network.chain(),"signatureChainId":format!("0x{:x}",network.signature_chain_id()),"user":format!("{user:#x}"),"abstraction":abstraction,"nonce":nonce})
}
pub fn set_abstraction_hash(
    network: Network,
    user: Address,
    abstraction: &str,
    nonce: u64,
) -> Result<(Value, B256), String> {
    let msg = set_abstraction_message(network, user, abstraction, nonce);
    let td = user_typed(network, "userSetAbstraction", msg)?;
    let hash: B256 = td.eip712_signing_hash().map_err(|e| e.to_string())?;
    Ok((
        set_abstraction_action(network, user, abstraction, nonce),
        hash,
    ))
}
pub fn set_abstraction_payload(
    network: Network,
    user: Address,
    abstraction: &str,
    nonce: u64,
) -> Result<(Value, SigningPayload), String> {
    let msg = set_abstraction_message(network, user, abstraction, nonce);
    let payload = typed_signing_payload(&user_typed(network, "userSetAbstraction", msg)?)?;
    Ok((
        set_abstraction_action(network, user, abstraction, nonce),
        payload,
    ))
}
fn approve_builder_fee_message(
    network: Network,
    builder: Address,
    max_fee_rate: &str,
    nonce: u64,
) -> Value {
    json!({"hyperliquidChain":network.chain(),"maxFeeRate":max_fee_rate,"builder":format!("{builder:#x}"),"nonce":nonce})
}
fn approve_builder_fee_action(
    network: Network,
    builder: Address,
    max_fee_rate: &str,
    nonce: u64,
) -> Value {
    json!({"type":"approveBuilderFee","hyperliquidChain":network.chain(),"signatureChainId":format!("0x{:x}",network.signature_chain_id()),"maxFeeRate":max_fee_rate,"builder":format!("{builder:#x}"),"nonce":nonce})
}
pub fn approve_builder_fee_hash(
    network: Network,
    builder: Address,
    max_fee_rate: &str,
    nonce: u64,
) -> Result<(Value, B256), String> {
    let msg = approve_builder_fee_message(network, builder, max_fee_rate, nonce);
    let td = user_typed(network, "approveBuilderFee", msg)?;
    let hash: B256 = td.eip712_signing_hash().map_err(|e| e.to_string())?;
    Ok((
        approve_builder_fee_action(network, builder, max_fee_rate, nonce),
        hash,
    ))
}
pub fn approve_builder_fee_payload(
    network: Network,
    builder: Address,
    max_fee_rate: &str,
    nonce: u64,
) -> Result<(Value, SigningPayload), String> {
    let msg = approve_builder_fee_message(network, builder, max_fee_rate, nonce);
    let payload = typed_signing_payload(&user_typed(network, "approveBuilderFee", msg)?)?;
    Ok((
        approve_builder_fee_action(network, builder, max_fee_rate, nonce),
        payload,
    ))
}
pub fn user_payload(action: Value, nonce: u64, sig: SignatureJson) -> Value {
    json!({"action":action,"nonce":nonce,"signature":sig})
}
pub fn exchange_payload(
    action: ExchangeAction,
    nonce: u64,
    sig: SignatureJson,
    vault: Option<String>,
    expires: Option<u64>,
) -> Result<Value, String> {
    action.validate()?;
    sig.validate()?;
    let mut v = json!({"action":action,"nonce":nonce,"signature":sig});
    let o = v.as_object_mut().unwrap();
    if let Some(x) = vault {
        parse_address(&x)?;
        o.insert("vaultAddress".into(), Value::String(x.to_ascii_lowercase()));
    }
    if let Some(x) = expires {
        o.insert("expiresAfter".into(), Value::from(x));
    }
    Ok(v)
}

/// A USDC amount the caller means to move, in micros; zero is refused.
pub fn usdc_amount_micros(raw: &str) -> Result<u64, String> {
    let micros = usdc_balance_micros(raw)?;
    if micros == 0 {
        return Err("amount must be greater than zero".into());
    }
    Ok(micros)
}

/// A USDC balance as the venue reports it, in micros. Zero is a balance:
/// Hyperliquid reports an empty account as "0.0", and a check that could
/// not read that would let a withdrawal from nothing reach its ceremony.
pub fn usdc_balance_micros(raw: &str) -> Result<u64, String> {
    if raw.is_empty()
        || raw.len() > 40
        || raw.starts_with('-')
        || raw.starts_with('+')
        || raw.contains('e')
        || raw.contains('E')
    {
        return Err("amount must be a plain positive USDC decimal".into());
    }
    let mut pieces = raw.split('.');
    let whole = pieces.next().unwrap_or_default();
    let fraction = pieces.next().unwrap_or_default();
    if pieces.next().is_some()
        || whole.is_empty()
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || !fraction.bytes().all(|b| b.is_ascii_digit())
        || fraction.len() > 6
    {
        return Err("amount must have at most 6 decimal places".into());
    }
    let micros = whole
        .parse::<u64>()
        .map_err(|_| "amount is too large".to_string())?
        .checked_mul(1_000_000)
        .and_then(|x| {
            let mut padded = fraction.to_string();
            while padded.len() < 6 {
                padded.push('0');
            }
            padded.parse::<u64>().ok().and_then(|f| x.checked_add(f))
        })
        .ok_or_else(|| "amount is too large".to_string())?;
    Ok(micros)
}

pub fn validate_usdc_amount(raw: &str) -> Result<(), String> {
    usdc_amount_micros(raw).map(|_| ())
}

pub fn validate_exchange_response(value: &Value) -> Result<(), String> {
    if value.get("status").and_then(Value::as_str) != Some("ok") {
        return Err(format!("Hyperliquid exchange rejected action: {value}"));
    }
    if let Some(statuses) = value
        .pointer("/response/data/statuses")
        .and_then(Value::as_array)
    {
        for status in statuses {
            if let Some(error) = status.get("error").and_then(Value::as_str) {
                return Err(format!("Hyperliquid exchange rejected action: {error}"));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use k256::ecdsa::SigningKey;

    /// The venue's "0.0" is a balance of nothing, not an unparseable value;
    /// only an amount to move must be above zero.
    #[test]
    fn a_zero_balance_parses_while_a_zero_amount_is_refused() {
        for zero in ["0", "0.0", "0.000000"] {
            assert_eq!(usdc_balance_micros(zero), Ok(0), "{zero}");
            assert!(usdc_amount_micros(zero).is_err(), "{zero}");
        }
        assert_eq!(usdc_balance_micros("169.469759"), Ok(169_469_759));
        assert_eq!(usdc_amount_micros("169.469759"), Ok(169_469_759));
        assert!(usdc_balance_micros("-1").is_err());
        assert!(usdc_balance_micros("1e3").is_err());
    }

    #[test]
    fn a_batch_may_not_reuse_a_client_order_id() {
        let order = |c: &str| -> OrderWire {
            serde_json::from_value(json!({"a":3,"b":true,"p":"1","s":"1","r":false,
                "t":{"limit":{"tif":"Gtc"}},"c":c}))
            .unwrap()
        };
        let a = "0x0000000000000000000000000000a001";
        let b = "0x0000000000000000000000000000a002";
        assert!(!shares_cloid(&[order(a), order(b)]));
        assert!(shares_cloid(&[order(a), order(b), order(a)]));
        assert!(shares_cloid(&[
            order("0x000000000000000000000000000000ab"),
            order("0x000000000000000000000000000000AB"),
        ]));
    }

    /// The owner address must come from the signature, not from the caller.
    ///
    /// It feeds the venue reads behind `max_leverage`, `cancel_all` and
    /// `close_all`. While it was a request field, an agent could name any
    /// account: point it at one sitting at 1x and the leverage bound passed
    /// while the order executed on the real wallet, and the two kill switches
    /// read an account with no orders and reported success having closed
    /// nothing.
    #[test]
    fn owner_address_is_recovered_from_the_signature_not_supplied_by_the_caller() {
        let (_, payload) = approve_agent_payload(
            Network::Mainnet,
            Address::from([0x22; 20]),
            "bloom-agent",
            7,
        )
        .expect("payload builds");

        let signing_key = SigningKey::from_bytes(&[0x11; 32].into()).expect("valid key");
        let (signature, recovery_id) = signing_key
            .sign_prehash_recoverable(payload.hash.as_slice())
            .expect("signs the prehash");
        let raw =
            Signature::from_signature_and_parity(signature, recovery_id.to_byte() != 0).as_bytes();

        let uncompressed = signing_key.verifying_key().to_encoded_point(false);
        let expected = Address::from_slice(&Keccak256::digest(&uncompressed.as_bytes()[1..])[12..]);

        assert_eq!(
            recover_signer(&payload.hash, &raw),
            Ok(format!("{expected:#x}")),
            "the recovered address must be the signer's own"
        );

        // A signature over a different action must not recover to the signer:
        // this is what stops a signature being replayed to bind some other
        // account as the session owner.
        let (_, other) = approve_agent_payload(
            Network::Mainnet,
            Address::from([0x33; 20]),
            "bloom-agent",
            7,
        )
        .expect("payload builds");
        assert_ne!(
            recover_signer(&other.hash, &raw),
            Ok(format!("{expected:#x}")),
            "a signature bound to one action must not authenticate another"
        );
    }

    #[test]
    fn recover_signer_from_json_matches_recovery_from_the_raw_signature() {
        let (_, payload) = approve_agent_payload(
            Network::Mainnet,
            Address::from([0x22; 20]),
            "bloom-agent",
            7,
        )
        .expect("payload builds");
        let signing_key = SigningKey::from_bytes(&[0x11; 32].into()).expect("valid key");
        let (signature, recovery_id) = signing_key
            .sign_prehash_recoverable(payload.hash.as_slice())
            .expect("signs the prehash");
        let raw =
            Signature::from_signature_and_parity(signature, recovery_id.to_byte() != 0).as_bytes();

        let expected = recover_signer(&payload.hash, &raw).expect("recovers from raw bytes");
        let json = SignatureJson::from_raw(&raw).expect("converts to r/s/v form");
        assert_eq!(
            recover_signer_from_json(&payload.hash, &json),
            Ok(expected),
            "recovery from the r/s/v form must agree with recovery from the raw signature"
        );
    }

    fn cancel() -> ExchangeAction {
        ExchangeAction::Cancel {
            cancels: vec![CancelWire { asset: 0, oid: 42 }],
            fast: None,
        }
    }

    #[test]
    fn shared_signing_vectors_freeze_ordered_bytes_and_hashes() {
        let vectors: Vec<Value> =
            serde_json::from_str(include_str!("../tests/fixtures/hyperliquid-signing.json"))
                .unwrap();
        assert_eq!(vectors.len(), 40);
        for vector in vectors {
            let action: ExchangeAction = serde_json::from_value(vector["action"].clone()).unwrap();
            let nonce = vector["nonce"].as_u64().unwrap();
            let vault = vector["vault_address"]
                .as_str()
                .map(|s| parse_address(s).unwrap());
            let expires = vector["expires_after"].as_u64();
            assert_eq!(
                hex::encode(rmp_serde::to_vec_named(&action).unwrap()),
                vector["messagepack"],
                "{vector}"
            );
            assert_eq!(
                format!(
                    "{:#x}",
                    action_hash(&action, nonce, vault, expires).unwrap()
                ),
                vector["action_hash"],
                "{vector}"
            );
            let payload = l1_signing_payload(
                Network::parse(vector["network"].as_str().unwrap()).unwrap(),
                &action,
                nonce,
                vault,
                expires,
            )
            .unwrap();
            assert_eq!(
                hex::encode(payload.preimage),
                vector["preimage"],
                "{vector}"
            );
            assert_eq!(format!("{:#x}", payload.hash), vector["hash"], "{vector}");
        }
    }

    #[test]
    fn owner_review_rejects_batches_at_the_actual_field_boundary() {
        for (item, accepted) in [
            (
                json!({"a":0,"b":true,"p":"100","s":"0.01","r":false,"t":{"limit":{"tif":"Gtc"}}}),
                41,
            ),
            (
                json!({"a":0,"b":true,"p":"100","s":"0.01","r":false,"t":{"limit":{"tif":"Gtc"}},"c":"0x00000000000000000000000000000001"}),
                35,
            ),
            (
                json!({"a":0,"b":true,"p":"100","s":"0.01","r":false,"t":{"trigger":{"isMarket":true,"triggerPx":"110","tpsl":"tp"}},"c":"0x00000000000000000000000000000001"}),
                27,
            ),
        ] {
            for count in [accepted, accepted + 1] {
                let action: ExchangeAction = serde_json::from_value(
                    json!({"type":"order","orders":vec![item.clone(); count],"grouping":"na"}),
                )
                .unwrap();
                action.validate().unwrap();
                let result = action.validate_owner_review();
                if count == accepted {
                    result.unwrap();
                } else {
                    assert!(result.unwrap_err().contains("split the batch"));
                }
            }
        }
        // Four context fields + type + 125 two-field cancellations + fast = 256.
        for fast in [None, Some(true)] {
            let mut action = ExchangeAction::Cancel {
                cancels: vec![CancelWire { asset: 0, oid: 42 }; 125],
                fast,
            };
            action.validate_owner_review().unwrap();
            if let ExchangeAction::Cancel { cancels, .. } = &mut action {
                cancels.push(CancelWire { asset: 0, oid: 43 });
            }
            assert!(action.validate_owner_review().is_err());
            // Display validation must not impose the owner limit on delegated uses.
            action.validate().unwrap();
        }
    }

    #[test]
    fn l1_hash_matches_official_sdk_vectors() {
        let a = cancel();
        assert_eq!(
            format!(
                "{:#x}",
                l1_signing_hash(Network::Mainnet, &a, 123, None, None).unwrap()
            ),
            "0x7cb15de4533207eb7ed1d50d08d207b39d8f4f080373f4047e19ed3025e1e0ca"
        );
        assert_eq!(
            format!(
                "{:#x}",
                l1_signing_hash(Network::Testnet, &a, 123, None, None).unwrap()
            ),
            "0x9a1e431de1fe475322c242fb1683d63f13a866cdcfdd2851ff7a627eb141e77f"
        );
    }

    #[test]
    fn every_supported_l1_action_matches_official_sdk_vectors() {
        let cases = [
            (
                json!({
                    "type": "order",
                    "orders": [{
                        "a": 0,
                        "b": true,
                        "p": "100",
                        "s": "0.01",
                        "r": false,
                        "t": {"limit": {"tif": "Gtc"}}
                    }],
                    "grouping": "na"
                }),
                "0x3e4725cbdfbc7859f0eac9a6f0f5e23c08b451a789ba28d2e604539a10f55d99",
            ),
            (
                json!({
                    "type": "cancelByCloid",
                    "cancels": [{
                        "asset": 0,
                        "cloid": "0x00000000000000000000000000000001"
                    }]
                }),
                "0xf69225f3a4dfaa49730f3b3e4e562c05215744fcf4b78f95700c096612bb627a",
            ),
            (
                json!({"type": "scheduleCancel", "time": 123456789}),
                "0x5eaf78ea6168a8b021b5f0be05b98730c3ea50bd3dfb77111d3599d2eaf2c000",
            ),
            (
                json!({
                    "type": "updateLeverage",
                    "asset": 0,
                    "isCross": true,
                    "leverage": 3
                }),
                "0x0fd70a29585f861b7494fecd56775498fa6f5b17d44094b147e0d4d7a5ad673a",
            ),
        ];
        for (value, expected) in cases {
            let action: ExchangeAction = serde_json::from_value(value).unwrap();
            let hash = l1_signing_hash(Network::Mainnet, &action, 123, None, None).unwrap();
            assert_eq!(format!("{hash:#x}"), expected);
        }
    }

    #[test]
    fn vault_and_expiry_hash_matches_official_sdk_vector() {
        let action: ExchangeAction = serde_json::from_value(json!({
            "type": "order",
            "orders": [{
                "a": 0,
                "b": true,
                "p": "100",
                "s": "0.01",
                "r": false,
                "t": {"limit": {"tif": "Gtc"}}
            }],
            "grouping": "na"
        }))
        .unwrap();
        let vault = parse_address("0x0000000000000000000000000000000000000003").unwrap();
        let hash =
            l1_signing_hash(Network::Mainnet, &action, 123, Some(vault), Some(999999)).unwrap();
        assert_eq!(
            format!("{hash:#x}"),
            "0xd1d31414c406d9f99e01134e80157b5ef8ff36b0e554935a6a526134ac111438"
        );
    }

    #[test]
    fn payload_rejects_empty_cancel_and_invalid_addresses() {
        let empty = ExchangeAction::Cancel {
            cancels: vec![],
            fast: None,
        };
        let sig = SignatureJson {
            r: format!("0x{}", "00".repeat(32)),
            s: format!("0x{}", "00".repeat(32)),
            v: 27,
        };
        assert!(exchange_payload(empty, 1, sig.clone(), None, None).is_err());
        assert!(parse_address("0x1234").is_err());
        assert!(exchange_payload(cancel(), 1, sig, Some("0x1234".into()), None).is_err());
    }

    #[test]
    fn write_models_reject_unknown_fields_and_invalid_order_types() {
        assert!(
            serde_json::from_value::<SignSubmit>(json!({
                "action": {"type": "scheduleCancel"},
                "nonse": 1
            }))
            .is_err()
        );
        let action: ExchangeAction = serde_json::from_value(json!({
            "type": "order",
            "orders": [{
                "a": 0,
                "b": true,
                "p": "100",
                "s": "0.01",
                "r": false,
                "t": {}
            }],
            "grouping": "na"
        }))
        .unwrap();
        assert_eq!(
            action.validate(),
            Err("order type must contain exactly one of limit or trigger".into())
        );

        let builder_action: ExchangeAction = serde_json::from_value(json!({
            "type": "order",
            "orders": [{
                "a": 0, "b": true, "p": "100", "s": "0.01", "r": false,
                "t": {"limit": {"tif": "Gtc"}}
            }],
            "grouping": "na",
            "builder": {
                "b": "0x0000000000000000000000000000000000000001",
                "f": 10
            }
        }))
        .unwrap();
        assert_eq!(builder_action.validate(), Ok(()));
    }

    fn order_with_builder(asset: u32, address: &str, fee_tenths_bps: u32) -> ExchangeAction {
        serde_json::from_value(json!({
            "type": "order",
            "orders": [{
                "a": asset, "b": true, "p": "100", "s": "0.01", "r": false,
                "t": {"limit": {"tif": "Gtc"}}
            }],
            "grouping": "na",
            "builder": {"b": address, "f": fee_tenths_bps}
        }))
        .unwrap()
    }

    #[test]
    fn builder_orders_sign_under_their_own_fee_bearing_intent() {
        let addr = "0x0000000000000000000000000000000000000001";
        let with_builder = order_with_builder(0, addr, 10);
        assert!(with_builder.carries_builder());
        assert_eq!(with_builder.intent(), BUILDER_ORDER_INTENT);
        assert_eq!(BUILDER_ORDER_INTENT, "hyperliquid.builder_order");
        let ExchangeAction::Order {
            orders, grouping, ..
        } = with_builder
        else {
            unreachable!()
        };
        let without = ExchangeAction::Order {
            orders,
            grouping,
            builder: None,
        };
        assert!(!without.carries_builder());
        assert_eq!(without.intent(), "hyperliquid.order");
    }

    #[test]
    fn builder_fees_are_bounded_by_the_perp_cap_and_a_lowercase_address() {
        let addr = "0x0000000000000000000000000000000000000001";
        // at the perp cap: accepted
        assert_eq!(order_with_builder(0, addr, 100).validate(), Ok(()));
        // over the perp cap: rejected
        assert!(
            order_with_builder(0, addr, 101)
                .validate()
                .unwrap_err()
                .contains("venue cap of 100")
        );
        // A spot leg takes the same cap. The venue allows spot builder fees
        // up to 1%, but no builder-bearing spot leg is signed here (the fee
        // claim refuses it), so `validate` states no ceiling it cannot use.
        assert_eq!(
            order_with_builder(SPOT_ASSET_ID_OFFSET, addr, 100).validate(),
            Ok(())
        );
        assert!(
            order_with_builder(SPOT_ASSET_ID_OFFSET, addr, 101)
                .validate()
                .unwrap_err()
                .contains("venue cap of 100")
        );
        // zero fee is rejected outright
        assert!(
            order_with_builder(0, addr, 0)
                .validate()
                .unwrap_err()
                .contains("greater than zero")
        );
        // uppercase address is rejected (the "0x" prefix must stay intact)
        let checksummed = format!(
            "0x{}",
            "000000000000000000000000000000000000000a".to_ascii_uppercase()
        );
        assert!(
            order_with_builder(0, &checksummed, 10)
                .validate()
                .unwrap_err()
                .contains("lowercase")
        );
    }

    #[test]
    // The fee claim refuses any spot leg before signing, so this batch is
    // unreachable with a builder attached; `validate` still answers for it
    // with the one cap it applies.
    fn mixed_perp_and_spot_orders_take_the_perp_cap() {
        let addr = "0x0000000000000000000000000000000000000001";
        let mixed_batch = |fee_tenths_bps: u32| -> ExchangeAction {
            serde_json::from_value(json!({
                "type": "order",
                "orders": [
                    {"a": 0, "b": true, "p": "100", "s": "0.01", "r": false,
                     "t": {"limit": {"tif": "Gtc"}}},
                    {"a": SPOT_ASSET_ID_OFFSET, "b": true, "p": "100", "s": "0.01", "r": false,
                     "t": {"limit": {"tif": "Gtc"}}}
                ],
                "grouping": "na",
                "builder": {"b": addr, "f": fee_tenths_bps}
            }))
            .unwrap()
        };
        // at the perp cap even though a spot leg is also present: accepted
        assert_eq!(mixed_batch(100).validate(), Ok(()));
        // over the perp cap: rejected, though within the venue's spot cap
        assert!(
            mixed_batch(101)
                .validate()
                .unwrap_err()
                .contains("venue cap of 100")
        );
    }

    #[test]
    fn hip3_perps_take_the_perp_builder_fee_cap() {
        let addr = "0x0000000000000000000000000000000000000001";
        // 100000 + dex 1 * 10000 + index 0: a perp, so 0.1% is the ceiling.
        assert!(is_hip3_perp_asset(110_000));
        assert!(!is_spot_asset(110_000));
        assert!(is_spot_asset(SPOT_ASSET_ID_OFFSET));
        assert!(is_spot_asset(HIP3_ASSET_ID_OFFSET - 1));
        assert!(is_core_perp_asset(SPOT_ASSET_ID_OFFSET - 1));
        assert!(!is_core_perp_asset(SPOT_ASSET_ID_OFFSET));
        assert!(is_hip3_perp_asset(HIP3_ASSET_ID_OFFSET));
        assert!(is_hip3_perp_asset(OUTCOME_ASSET_ID_OFFSET - 1));
        // Outcome 0, side 0 is the first outcome id.
        assert!(is_outcome_asset(OUTCOME_ASSET_ID_OFFSET));
        assert!(!is_hip3_perp_asset(OUTCOME_ASSET_ID_OFFSET));
        // 100000000 + 10 * outcome 1 + side 0: an outcome, not a HIP-3 perp.
        assert!(is_outcome_asset(100_000_010));
        assert!(!is_hip3_perp_asset(100_000_010));
        assert!(!is_spot_asset(100_000_010));
        // An outcome-only order takes the perp cap too; the fee claim then
        // refuses it with its own reason.
        assert!(
            order_with_builder(100_000_010, addr, 500)
                .validate()
                .unwrap_err()
                .contains("venue cap of 100")
        );
        let mixed: ExchangeAction = serde_json::from_value(json!({
            "type": "order",
            "orders": [
                {"a": 100_000_010, "b": true, "p": "0.5", "s": "10", "r": false, "t": {"limit": {"tif": "Gtc"}}},
                {"a": 0, "b": true, "p": "100", "s": "1", "r": false, "t": {"limit": {"tif": "Gtc"}}}
            ],
            "grouping": "na",
            "builder": {"b": addr, "f": 500}
        }))
        .unwrap();
        assert!(mixed.validate().unwrap_err().contains("venue cap of 100"));
        assert_eq!(
            order_with_builder(110_000, addr, MAX_PERP_BUILDER_FEE_TENTHS_BPS).validate(),
            Ok(())
        );
        assert!(
            order_with_builder(110_000, addr, MAX_PERP_BUILDER_FEE_TENTHS_BPS + 1)
                .validate()
                .unwrap_err()
                .contains("venue cap of 100")
        );
    }

    #[test]
    fn builder_fee_max_rate_string_is_an_exact_percent_conversion() {
        // matches the official Python SDK example: f=1 approves as "0.001%"
        assert_eq!(builder_fee_max_rate_string(1), "0.001%");
        assert_eq!(builder_fee_max_rate_string(10), "0.01%");
        assert_eq!(builder_fee_max_rate_string(100), "0.1%");
        assert_eq!(builder_fee_max_rate_string(1_000), "1%");
        assert_eq!(builder_fee_max_rate_string(1_234), "1.234%");
        assert_eq!(builder_fee_max_rate_string(0), "0%");
    }

    #[test]
    fn approve_builder_fee_wire_action_matches_official_field_order() {
        let builder = parse_address("0x8c967e73e7b15087c42a10d344cff4c96d877f1d").unwrap();
        let (action, hash) =
            approve_builder_fee_hash(Network::Testnet, builder, "0.001%", 99).unwrap();
        assert_eq!(action["type"], "approveBuilderFee");
        assert_eq!(action["hyperliquidChain"], Network::Testnet.chain());
        assert_eq!(
            action["signatureChainId"],
            format!("0x{:x}", Network::Testnet.signature_chain_id())
        );
        assert_eq!(action["maxFeeRate"], "0.001%");
        assert_eq!(
            action["builder"],
            "0x8c967e73e7b15087c42a10d344cff4c96d877f1d"
        );
        assert_eq!(action["nonce"], 99);

        let td = user_typed(
            Network::Testnet,
            "approveBuilderFee",
            approve_builder_fee_message(Network::Testnet, builder, "0.001%", 99),
        )
        .unwrap();
        assert_eq!(
            td.resolver
                .encode_type("HyperliquidTransaction:ApproveBuilderFee")
                .unwrap(),
            "HyperliquidTransaction:ApproveBuilderFee(string hyperliquidChain,string maxFeeRate,address builder,uint64 nonce)"
        );
        assert_eq!(td.eip712_signing_hash().unwrap(), hash);
    }

    #[test]
    fn approve_builder_fee_accepts_a_zero_rate_as_a_revocation() {
        // Hyperliquid represents revoking a previously granted builder
        // approval as an approveBuilderFee action with maxFeeRate "0%";
        // this must sign and encode cleanly like any other rate.
        let builder = parse_address("0x8c967e73e7b15087c42a10d344cff4c96d877f1d").unwrap();
        let max_fee_rate = builder_fee_max_rate_string(0);
        assert_eq!(max_fee_rate, "0%");
        let (action, hash) =
            approve_builder_fee_hash(Network::Testnet, builder, &max_fee_rate, 1).unwrap();
        assert_eq!(action["maxFeeRate"], "0%");

        let td = user_typed(
            Network::Testnet,
            "approveBuilderFee",
            approve_builder_fee_message(Network::Testnet, builder, &max_fee_rate, 1),
        )
        .unwrap();
        assert_eq!(td.eip712_signing_hash().unwrap(), hash);
    }

    #[test]
    fn approve_builder_fee_payload_preimage_preserves_the_signing_hash() {
        let builder = parse_address("0x0000000000000000000000000000000000000001").unwrap();
        let (action, expected) =
            approve_builder_fee_hash(Network::Testnet, builder, "0.01%", 7).unwrap();
        let (payload_action, payload) =
            approve_builder_fee_payload(Network::Testnet, builder, "0.01%", 7).unwrap();
        assert_eq!(action, payload_action);
        assert_eq!(payload.hash, expected);
        assert_eq!(
            B256::from_slice(&Keccak256::digest(&payload.preimage)),
            expected
        );
        assert_eq!(&payload.preimage[..2], &[0x19, 0x01]);
    }

    #[test]
    fn approve_builder_fee_hashes_are_distinct_across_builder_rate_nonce_and_network() {
        let builder = parse_address("0x0000000000000000000000000000000000000001").unwrap();
        let other_builder = parse_address("0x0000000000000000000000000000000000000002").unwrap();
        let (_, base) = approve_builder_fee_hash(Network::Mainnet, builder, "0.01%", 99).unwrap();
        let (_, other_builder_hash) =
            approve_builder_fee_hash(Network::Mainnet, other_builder, "0.01%", 99).unwrap();
        let (_, other_rate) =
            approve_builder_fee_hash(Network::Mainnet, builder, "0.02%", 99).unwrap();
        let (_, other_nonce) =
            approve_builder_fee_hash(Network::Mainnet, builder, "0.01%", 100).unwrap();
        let (_, testnet) =
            approve_builder_fee_hash(Network::Testnet, builder, "0.01%", 99).unwrap();
        for other in [other_builder_hash, other_rate, other_nonce, testnet] {
            assert_ne!(base, other);
        }
    }

    #[test]
    fn user_hash_contains_correct_wire_action() {
        let destination = parse_address("0x0000000000000000000000000000000000000001").unwrap();
        let (action, hash) = usd_send_hash(Network::Testnet, destination, "1.25", 99).unwrap();
        assert_eq!(action["type"], "usdSend");
        assert_eq!(action["time"], 99);
        assert_eq!(
            format!("{hash:#x}"),
            "0x76e0a8bd20747053a2b976294b2e490756b4f22d64bb496d0161beea903ccfd3"
        );
    }

    #[test]
    fn withdraw_hash_matches_official_sdk_vectors() {
        let destination = parse_address("0x0000000000000000000000000000000000000abc").unwrap();
        // Independently generated with hyperliquid-python-sdk 0.24.0
        // (2fdb18f9517675ea03695a0962bd19eece9c83f0) and eth_account 0.13.7.
        let (action, hash) =
            withdraw_hash(Network::Mainnet, destination, "5", 1_700_000_000_123).unwrap();
        assert_eq!(action["type"], "withdraw3");
        assert_eq!(action["hyperliquidChain"], "Mainnet");
        assert_eq!(action["signatureChainId"], "0x66eee");
        assert_eq!(action["amount"], "5");
        assert_eq!(action["time"], json!(1_700_000_000_123u64));
        assert_eq!(
            format!("{hash:#x}"),
            "0xfdc0510ba2b5bbb4c74ee38922d6200b9b6f23c7387d8e6ed439a37b8c166b68"
        );

        let testnet = parse_address("0x0000000000000000000000000000000000000001").unwrap();
        let (_, testnet_hash) = withdraw_hash(Network::Testnet, testnet, "1.25", 99).unwrap();
        assert_eq!(
            format!("{testnet_hash:#x}"),
            "0x95e81c402d7369c6e6b700970d9ce469b991a25f5b4487403e6974fb3a9b79d2"
        );

        let (_, micro_hash) = withdraw_hash(Network::Mainnet, destination, "0.000001", 7).unwrap();
        assert_eq!(
            format!("{micro_hash:#x}"),
            "0x5a0784e606cb0b7765df1eb4d03452fb2ce30c37a475e9b90669213a1485778b"
        );
    }

    #[test]
    fn changing_any_withdrawal_field_changes_the_signed_payload() {
        let destination = parse_address("0x0000000000000000000000000000000000000abc").unwrap();
        let other = parse_address("0x0000000000000000000000000000000000000abd").unwrap();
        let (_, base) = withdraw_hash(Network::Mainnet, destination, "5", 123).unwrap();
        for changed in [
            withdraw_hash(Network::Mainnet, other, "5", 123),
            withdraw_hash(Network::Mainnet, destination, "6", 123),
            withdraw_hash(Network::Mainnet, destination, "5", 124),
            withdraw_hash(Network::Testnet, destination, "5", 123),
        ] {
            assert_ne!(base, changed.unwrap().1);
        }
    }

    #[test]
    fn withdraw3_is_never_encoded_as_usd_send() {
        let destination = parse_address("0x0000000000000000000000000000000000000abc").unwrap();
        let time = 1_700_000_000_123;
        let (_, withdraw) = withdraw_hash(Network::Mainnet, destination, "5", time).unwrap();
        let (usd_action, usd_send) =
            usd_send_hash(Network::Mainnet, destination, "5", time).unwrap();
        // Independent usdSend vector for the same logical fields, generated
        // with the same SDK revision: the two primary types must not collide.
        assert_eq!(
            format!("{usd_send:#x}"),
            "0x021efb1fbaf03e9ce707057dabb484ede6ed402abc5a642dd13864fe19e14551"
        );
        assert_ne!(withdraw, usd_send);
        assert_eq!(usd_action["type"], "usdSend");
        let td = user_typed(
            Network::Mainnet,
            "withdraw3",
            withdraw_message(Network::Mainnet, destination, "5", time),
        )
        .unwrap();
        assert_eq!(
            td.resolver
                .encode_type("HyperliquidTransaction:Withdraw")
                .unwrap(),
            "HyperliquidTransaction:Withdraw(string hyperliquidChain,string destination,string amount,uint64 time)"
        );
    }

    #[test]
    fn withdraw_signature_recovers_official_sdk_signer() {
        // Signature produced by hyperliquid-python-sdk 0.24.0 + eth_account
        // 0.13.7 over the mainnet "5" fixture above; recovery here uses the
        // same primitive Hyperliquid applies to decide which account debits.
        let destination = parse_address("0x0000000000000000000000000000000000000abc").unwrap();
        let (action, hash) =
            withdraw_hash(Network::Mainnet, destination, "5", 1_700_000_000_123).unwrap();
        let raw = [
            hex::decode("40d1bdae7aefbbdab1f2b7bad15563e775f09401c4bc871ba2845194500bb5ba")
                .unwrap(),
            hex::decode("5458f107c3f2e7b7c5a5793fdb50ed029f08c7136272ef2b3a7552cc3716a90d")
                .unwrap(),
            vec![27],
        ]
        .concat();
        assert_eq!(
            recover_signer(&hash, &raw),
            Ok("0x19e7e376e7c213b7e7e7e46cc70a5dd086daff2a".into())
        );
        assert_eq!(
            action["destination"],
            "0x0000000000000000000000000000000000000abc"
        );
    }

    #[test]
    fn withdraw_payload_preimage_preserves_the_signing_hash() {
        let destination = parse_address("0x0000000000000000000000000000000000000abc").unwrap();
        let (action, expected) =
            withdraw_hash(Network::Testnet, destination, "0.000001", 7).unwrap();
        let (payload_action, payload) =
            withdraw_payload(Network::Testnet, destination, "0.000001", 7).unwrap();
        assert_eq!(action, payload_action);
        assert_eq!(payload.hash, expected);
        assert_eq!(
            B256::from_slice(&Keccak256::digest(&payload.preimage)),
            expected
        );
        assert_eq!(&payload.preimage[..2], &[0x19, 0x01]);
    }

    #[test]
    fn set_abstraction_wire_action_matches_official_field_order() {
        let user = parse_address("0x0000000000000000000000000000000000000001").unwrap();
        for network in [Network::Mainnet, Network::Testnet] {
            let (action, hash) = set_abstraction_hash(network, user, "disabled", 99).unwrap();
            assert_eq!(action["type"], "userSetAbstraction");
            assert_eq!(action["hyperliquidChain"], network.chain());
            assert_eq!(
                action["signatureChainId"],
                format!("0x{:x}", network.signature_chain_id())
            );
            assert_eq!(action["user"], "0x0000000000000000000000000000000000000001");
            assert_eq!(action["abstraction"], "disabled");
            assert_eq!(action["nonce"], 99);
            assert!(action.get("amount").is_none());
            assert!(action.get("time").is_none());

            let td = user_typed(
                network,
                "userSetAbstraction",
                set_abstraction_message(network, user, "disabled", 99),
            )
            .unwrap();
            assert_eq!(
                td.resolver
                    .encode_type("HyperliquidTransaction:UserSetAbstraction")
                    .unwrap(),
                "HyperliquidTransaction:UserSetAbstraction(string hyperliquidChain,address user,string abstraction,uint64 nonce)"
            );
            assert_eq!(td.eip712_signing_hash().unwrap(), hash);
            if matches!(network, Network::Testnet) {
                assert_eq!(
                    format!("{hash:#x}"),
                    "0x81fa346177aff3cb390ff464ae19496a8d8805327c3d87cc8eae5f4d9a8c548f",
                    "fixed vector generated independently with hyperliquid-python-sdk 0.24.1"
                );
            }
        }
    }

    #[test]
    fn set_abstraction_modes_users_and_networks_produce_distinct_hashes() {
        let user = parse_address("0x0000000000000000000000000000000000000001").unwrap();
        let other_user = parse_address("0x0000000000000000000000000000000000000002").unwrap();
        let (_, disabled) = set_abstraction_hash(Network::Mainnet, user, "disabled", 99).unwrap();
        let (_, unified) =
            set_abstraction_hash(Network::Mainnet, user, "unifiedAccount", 99).unwrap();
        let (_, portfolio) =
            set_abstraction_hash(Network::Mainnet, user, "portfolioMargin", 99).unwrap();
        let (_, testnet) = set_abstraction_hash(Network::Testnet, user, "disabled", 99).unwrap();
        let (_, someone_else) =
            set_abstraction_hash(Network::Mainnet, other_user, "disabled", 99).unwrap();
        let (_, other_nonce) =
            set_abstraction_hash(Network::Mainnet, user, "disabled", 100).unwrap();
        for other in [unified, portfolio, testnet, someone_else, other_nonce] {
            assert_ne!(disabled, other);
        }
        // A mode change must never collide with a transfer signed on the same nonce.
        let (_, transfer) = usd_class_transfer_hash(Network::Mainnet, "12.5", true, 99).unwrap();
        assert_ne!(disabled, transfer);
    }

    #[test]
    fn set_abstraction_payload_preimage_preserves_the_signing_hash() {
        let user = parse_address("0x0000000000000000000000000000000000000001").unwrap();
        for mode in ACCOUNT_ABSTRACTIONS {
            let (action, expected) = set_abstraction_hash(Network::Testnet, user, mode, 7).unwrap();
            let (payload_action, payload) =
                set_abstraction_payload(Network::Testnet, user, mode, 7).unwrap();
            assert_eq!(action, payload_action);
            assert_eq!(payload.hash, expected);
            assert_eq!(
                B256::from_slice(&Keccak256::digest(&payload.preimage)),
                expected
            );
            assert_eq!(&payload.preimage[..2], &[0x19, 0x01]);
        }
    }

    #[test]
    fn account_abstraction_values_are_the_venues_own() {
        for mode in ["disabled", "unifiedAccount", "portfolioMargin"] {
            assert_eq!(parse_account_abstraction(mode).unwrap(), mode);
        }
        // `default` is what the venue reports for an account that never set a
        // mode; it is not a mode that can be requested.
        for bad in [
            "default",
            "Disabled",
            "unified_account",
            "standard",
            "",
            " disabled",
        ] {
            let error = parse_account_abstraction(bad).unwrap_err();
            assert!(
                error.contains("disabled, unifiedAccount, portfolioMargin"),
                "{error}"
            );
        }
    }

    #[test]
    fn usd_class_transfer_wire_action_matches_official_field_order() {
        for (to_perp, network) in [(true, Network::Mainnet), (false, Network::Testnet)] {
            let (action, hash) = usd_class_transfer_hash(network, "12.5", to_perp, 99).unwrap();
            assert_eq!(action["type"], "usdClassTransfer");
            assert_eq!(action["hyperliquidChain"], network.chain());
            assert_eq!(
                action["signatureChainId"],
                format!("0x{:x}", network.signature_chain_id())
            );
            assert_eq!(action["amount"], "12.5");
            assert_eq!(action["toPerp"], to_perp);
            assert_eq!(action["nonce"], 99);
            assert!(action.get("destination").is_none());
            assert!(action.get("time").is_none());

            let td = user_typed(
                network,
                "usdClassTransfer",
                usd_class_transfer_message(network, "12.5", to_perp, 99),
            )
            .unwrap();
            assert_eq!(
                td.resolver
                    .encode_type("HyperliquidTransaction:UsdClassTransfer")
                    .unwrap(),
                "HyperliquidTransaction:UsdClassTransfer(string hyperliquidChain,string amount,bool toPerp,uint64 nonce)"
            );
            assert_eq!(td.eip712_signing_hash().unwrap(), hash);
            if to_perp && matches!(network, Network::Mainnet) {
                assert_eq!(
                    format!("{hash:#x}"),
                    "0x29fa4bdb0a00d2029c823eaa2ec8bee390b0b98e3bb0544085bfc98c47e6b29c",
                    "fixed vector generated independently with hyperliquid-python-sdk 0.24.0"
                );
            }
        }
    }

    #[test]
    fn usd_class_transfer_directions_and_networks_produce_distinct_hashes() {
        let (_, to_perp) = usd_class_transfer_hash(Network::Mainnet, "12.5", true, 99).unwrap();
        let (_, to_spot) = usd_class_transfer_hash(Network::Mainnet, "12.5", false, 99).unwrap();
        let (_, testnet) = usd_class_transfer_hash(Network::Testnet, "12.5", true, 99).unwrap();
        let (_, other_amount) =
            usd_class_transfer_hash(Network::Mainnet, "12.6", true, 99).unwrap();
        let (_, other_nonce) =
            usd_class_transfer_hash(Network::Mainnet, "12.5", true, 100).unwrap();
        for other in [to_spot, testnet, other_amount, other_nonce] {
            assert_ne!(to_perp, other);
        }
        // usdClassTransfer must never collide with a usdSend of the same amount.
        let destination = parse_address("0x0000000000000000000000000000000000000001").unwrap();
        let (_, send) = usd_send_hash(Network::Mainnet, destination, "12.5", 99).unwrap();
        assert_ne!(to_perp, send);
    }

    #[test]
    fn usd_class_transfer_payload_preimage_preserves_the_signing_hash() {
        for to_perp in [true, false] {
            let (action, expected) =
                usd_class_transfer_hash(Network::Testnet, "0.000001", to_perp, 7).unwrap();
            let (payload_action, payload) =
                usd_class_transfer_payload(Network::Testnet, "0.000001", to_perp, 7).unwrap();
            assert_eq!(action, payload_action);
            assert_eq!(payload.hash, expected);
            assert_eq!(
                B256::from_slice(&Keccak256::digest(&payload.preimage)),
                expected
            );
            assert_eq!(&payload.preimage[..2], &[0x19, 0x01]);
        }
    }

    #[test]
    fn usd_class_transfer_amounts_reject_negatives_exponents_and_extra_precision() {
        for bad in [
            "-1",
            "+1",
            "1e6",
            "1E6",
            "0",
            "0.0",
            "1.0000001",
            "",
            " 1",
            "1 ",
            "abc",
            "1.2.3",
            ".5",
            // The subaccount suffix form is intentionally unsupported by this route.
            "1 subaccount:0x0000000000000000000000000000000000000000",
        ] {
            assert!(
                validate_usdc_amount(bad).is_err(),
                "expected {bad:?} to be rejected"
            );
        }
        for good in ["1", "0.000001", "12.5", "1000000.123456"] {
            assert!(
                validate_usdc_amount(good).is_ok(),
                "expected {good:?} to be accepted"
            );
        }
        assert_eq!(usdc_amount_micros("12.5"), Ok(12_500_000));
    }

    fn leg(asset: u32, price: &str, size: &str) -> OrderWire {
        OrderWire {
            asset,
            is_buy: true,
            price: price.into(),
            size: size.into(),
            reduce_only: false,
            order_type: OrderTypeWire {
                limit: Some(LimitOrderType {
                    tif: TimeInForce::Alo,
                }),
                trigger: None,
            },
            cloid: None,
        }
    }

    #[test]
    fn prices_keep_five_significant_figures_unless_integer() {
        for good in [
            "48277",
            "123456789",
            "4827.5",
            "0.00012345",
            "1.2345",
            "0.5",
        ] {
            assert!(
                validate_price_figures("price", good).is_ok(),
                "expected {good:?} to be accepted"
            );
        }
        for bad in ["48277.5", "0.0012345678", "12345.6", "1.23456"] {
            let error = validate_price_figures("price", bad).unwrap_err();
            assert!(error.contains("significant figures"), "{error}");
            assert!(error.contains(bad), "{error}");
        }
        assert_eq!(significant_figures("0.00012345"), 5);
        assert_eq!(decimal_places("48277.5"), 1);
        assert_eq!(decimal_places("48277"), 0);
        // The leg validator applies it to both prices of a trigger order.
        let mut trigger = leg(3, "48000", "0.0003");
        trigger.order_type = OrderTypeWire {
            limit: None,
            trigger: Some(TriggerOrderType {
                is_market: true,
                trigger_px: "48277.5".into(),
                tpsl: TpSl::Tp,
            }),
        };
        assert!(
            trigger
                .validate()
                .unwrap_err()
                .contains("triggerPx 48277.5")
        );
        assert!(leg(3, "48277.5", "0.0003").validate().is_err());
        assert!(leg(3, "48277", "0.0003").validate().is_ok());
    }

    #[test]
    fn leg_precision_is_bounded_by_the_asset() {
        let btc = AssetPrecision::perp("BTC", 5);
        assert_eq!(btc.price_decimals, 1);
        assert!(check_leg_precision(&leg(3, "48000.5", "0.00001"), &btc).is_ok());
        let size = check_leg_precision(&leg(3, "48000", "0.000001"), &btc).unwrap_err();
        assert!(size.contains("size 0.000001 has 6 decimals"), "{size}");
        assert!(size.contains("szDecimals"), "{size}");
        let price = check_leg_precision(&leg(3, "4800.12", "0.0003"), &btc).unwrap_err();
        assert!(price.contains("price 4800.12 has 2 decimals"), "{price}");
        assert!(price.contains("at most 1"), "{price}");
        // Spot pairs get two more price decimals.
        let purr = AssetPrecision::spot("PURR/USDC", 0);
        assert_eq!(purr.price_decimals, 8);
        assert!(check_leg_precision(&leg(10000, "0.12345", "12"), &purr).is_ok());
        assert!(check_leg_precision(&leg(10000, "0.1", "12.5"), &purr).is_err());
    }

    #[test]
    fn leverage_is_bounded_by_the_asset_and_expiry_by_the_clock() {
        assert!(check_leverage_bound(40, 3, "BTC", 40).is_ok());
        let error = check_leverage_bound(45, 3, "BTC", 40).unwrap_err();
        assert!(
            error.contains("leverage 45 exceeds BTC's maxLeverage of 40"),
            "{error}"
        );
        assert!(validate_expires_after(None, 1_000).is_ok());
        assert!(validate_expires_after(Some(1_001), 1_000).is_ok());
        let error = validate_expires_after(Some(1_000), 1_000).unwrap_err();
        assert!(error.contains("expiresAfter 1000 is not after"), "{error}");
        assert!(validate_expires_after(Some(1), 1_000).is_err());
    }

    #[test]
    fn approve_agent_hash_matches_official_sdk_vector() {
        let agent = parse_address("0x0000000000000000000000000000000000000002").unwrap();
        let (action, hash) = approve_agent_hash(Network::Testnet, agent, "bloom-test", 99).unwrap();
        assert_eq!(action["type"], "approveAgent");
        assert_eq!(
            format!("{hash:#x}"),
            "0x83174cd6237cd6f87b18b95f027955cdf8f19ed616da0843224f9ceb64f1b2ff"
        );
    }

    #[test]
    fn payload_preimages_preserve_official_signing_hashes() {
        let agent = parse_address("0x0000000000000000000000000000000000000002").unwrap();
        let (_, expected) = approve_agent_hash(Network::Testnet, agent, "bloom-test", 99).unwrap();
        let (_, payload) =
            approve_agent_payload(Network::Testnet, agent, "bloom-test", 99).unwrap();
        let review: Value = serde_json::from_slice(&payload.review).unwrap();
        assert_eq!(review["schema"], "bloom.message.review.v1");
        assert_eq!(review["kind"], "eip712");
        let typed: TypedData = serde_json::from_value(review["typed_data"].clone()).unwrap();
        assert_eq!(typed.eip712_signing_hash().unwrap(), payload.hash);
        assert_eq!(payload.hash, expected);
        assert_eq!(
            B256::from_slice(&Keccak256::digest(&payload.preimage)),
            expected
        );

        let action = cancel();
        let expected = l1_signing_hash(Network::Mainnet, &action, 123, None, None).unwrap();
        let payload = l1_signing_payload(Network::Mainnet, &action, 123, None, None).unwrap();
        let review: Value = serde_json::from_slice(&payload.review).unwrap();
        assert_eq!(review["kind"], "hyperliquid_l1");
        assert_eq!(review["action"], serde_json::to_value(&action).unwrap());
        assert_eq!(review["nonce"], 123);
        assert_eq!(review["network"], "mainnet");
        assert_eq!(payload.hash, expected);
        assert_eq!(
            B256::from_slice(&Keccak256::digest(&payload.preimage)),
            expected
        );
    }

    #[test]
    fn rejects_malformed_signatures_and_amounts() {
        assert!(
            SignatureJson {
                r: "0x00".into(),
                s: "0x00".into(),
                v: 27
            }
            .validate()
            .is_err()
        );
        assert!(
            SignatureJson {
                r: format!("0x{}", "00".repeat(32)),
                s: format!("0x{}", "00".repeat(32)),
                v: 0
            }
            .validate()
            .is_err()
        );
        assert!(validate_usdc_amount("0").is_err());
        assert!(validate_usdc_amount("1.0000001").is_err());
        assert!(validate_usdc_amount("1.25").is_ok());
    }

    #[test]
    fn rejects_exchange_error_envelopes() {
        assert!(validate_exchange_response(&json!({"status":"err","response":"bad"})).is_err());
        assert!(
            validate_exchange_response(&json!({
                "status":"ok",
                "response":{"data":{"statuses":[{"error":"bad order"}]}}
            }))
            .is_err()
        );
        assert!(validate_exchange_response(&json!({"status":"ok"})).is_ok());
    }
}
