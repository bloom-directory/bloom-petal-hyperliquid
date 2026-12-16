use alloy_primitives::Address;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;
use sha3::Digest;

use crate::protocol::{self, ExchangeAction, Network, SignSubmit};
use crate::settings;
use petal::{
    Ctx, DispatchResponse, HostStatus, HttpRequest, PayloadSignRequest, SdkError, SignOutcome,
    SignSelector,
};

const MAX_BODY: usize = 2 * 1024 * 1024;
const CLOSE_SLIPPAGE: f64 = 0.05;
#[derive(Clone, Debug, PartialEq)]
struct ClaimEffects {
    declared_debits: Vec<Value>,
    declared_destinations: Vec<Value>,
    declared_fee: Value,
}

impl ClaimEffects {
    fn none() -> Self {
        Self {
            declared_debits: Vec::new(),
            declared_destinations: Vec::new(),
            declared_fee: json!({"kind": "none"}),
        }
    }

    fn usd_send(amount_micros: u64, destination: Address) -> Self {
        Self {
            declared_debits: vec![json!({
                "asset": {"chain": "hyperliquid", "asset": "usdc"},
                "amount": amount_micros.to_string(),
            })],
            declared_destinations: vec![json!({
                "chain": "hyperliquid",
                "destination": format!("{destination:#x}"),
            })],
            declared_fee: json!({"kind": "none"}),
        }
    }

    /// A withdrawal debits the gross amount from the Hyperliquid account and
    /// settles on the destination chain (Arbitrum). The Broker catalogues petal
    /// operation classes with a `none` fee asset, so the claim itself cannot
    /// carry the venue fee; the exact fee and expected net proceeds travel in
    /// the operation record and the signing advisory instead.
    fn withdraw(amount_micros: u64, destination: Address) -> Self {
        Self {
            declared_debits: vec![json!({
                "asset": {"chain": "hyperliquid", "asset": "usdc"},
                "amount": amount_micros.to_string(),
            })],
            declared_destinations: vec![json!({
                "chain": "arbitrum",
                "destination": format!("{destination:#x}"),
            })],
            declared_fee: json!({"kind": "none"}),
        }
    }

    /// An order that carries a per-order builder fee pays it to a third-party
    /// address the caller chose, so it is a real economic effect the owner's
    /// approval ceremony must see rather than `{"kind":"none"}`. Broker's
    /// `DeclaredFee` is a closed schema (`{"kind":"none"}` or
    /// `{"kind":"fee","chain","asset","amount"}`, `amount` a plain integer
    /// string) with no field for the fee's recipient, so the builder address
    /// itself cannot be carried here — only what will be charged. The
    /// recipient and rate are committed in the signed order payload, and
    /// what shows them to the owner is that payload's
    /// `bloom.message.review.v1` envelope, which Broker checks against the
    /// exact preimage hash before rendering. Not this Petal's advisory
    /// prose, which is asserted rather than checked and is not delivered at
    /// the pinned revisions.
    fn builder_order_fee(fee_micros: u64) -> Self {
        Self {
            declared_debits: Vec::new(),
            declared_destinations: Vec::new(),
            declared_fee: json!({
                "kind": "fee",
                "chain": "hyperliquid",
                "asset": "usdc",
                "amount": fee_micros.to_string(),
            }),
        }
    }
}

/// The builder an order pays and the USDC bound this Petal declares for its
/// fee; `None` for an order that carries no builder. Every market and shape
/// refusal of a builder-bearing leg comes from here, and the owner path
/// computes it once for both the claim and the ceremony advisory, so the
/// bound the owner sees is the one the declared fee was computed from. A
/// session order never reaches this: `session_policy` refuses any builder,
/// so the session path declares no effects.
///
/// The bound is an upper bound (rounded up) on `notional * fee_tenths_bps`,
/// from prices the request itself fixes, so nothing fetched before signing
/// can go stale:
///
/// - A buy fills at or below its limit, so its limit bounds it.
/// - A sell crossing the book fills at the resting bid, which no order price
///   caps from above, so a builder-bearing sell must be post-only (`Alo`):
///   the venue refuses it rather than let it cross, and as a maker it fills
///   at exactly its limit.
/// - A trigger order fills at the market once triggered, so it is refused.
/// - Hyperliquid collects the builder fee in the market's quote or collateral
///   asset, and the claim declares USDC, so only core perps are accepted.
///   Spot pairs are refused whichever token quotes them, and so are HIP-3
///   perps and outcomes. Broker bounds the same order from the signed bytes
///   and cannot read a spot pair's quote token from them, so a spot leg
///   accepted here would be signed and then denied at the claim.
///
/// Every other leg counts, reduce-only included. The venue computes and
/// deducts the exact fee.
fn builder_order_bound(
    action: &ExchangeAction,
) -> Result<Option<(&protocol::BuilderFee, u64)>, String> {
    let ExchangeAction::Order {
        orders,
        builder: Some(builder),
        ..
    } = action
    else {
        return Ok(None);
    };
    protocol::parse_address(&builder.address)?;
    let fee_micros = builder_fee_upper_bound_micros(orders, builder.fee_tenths_bps)?;
    Ok(Some((builder, fee_micros)))
}

/// The claim effect for an order's bound: the builder's fee, exactly when the
/// order carries one, so a builder-bearing order is never signed under
/// `ClaimEffects::none()`.
fn claim_effects_for_bound(bound: Option<(&protocol::BuilderFee, u64)>) -> ClaimEffects {
    match bound {
        Some((_, fee_micros)) => ClaimEffects::builder_order_fee(fee_micros),
        None => ClaimEffects::none(),
    }
}

/// Refuses a builder-bearing leg this Petal cannot bound in USDC.
///
/// Core perps only. Broker computes its own bound from the signed order and
/// refuses anything else, because it cannot read a spot pair's quote token
/// from the order, so accepting a USDC-quoted spot sell here would sign an
/// order the Broker then denies.
fn ensure_builder_leg_can_be_bounded(order: &protocol::OrderWire) -> Result<(), String> {
    if protocol::is_hip3_perp_asset(order.asset) {
        return Err(format!(
            "asset {} is a builder-deployed (HIP-3) perp; Hyperliquid collects its builder fee in that dex's collateral asset, which is not always USDC and which this Petal does not look up, so builder fees are accepted only on core perps",
            order.asset
        ));
    }
    if protocol::is_outcome_asset(order.asset) {
        return Err(format!(
            "asset {} is an outcome market; this Petal does not bound builder fees on outcomes, so builder fees are accepted only on core perps",
            order.asset
        ));
    }
    if protocol::is_spot_asset(order.asset) {
        return Err(format!(
            "asset {} is a spot pair; Hyperliquid collects its builder fee in the pair's quote token, which cannot be read from the signed order, so builder fees are accepted only on core perps",
            order.asset
        ));
    }
    Ok(())
}

fn builder_fee_upper_bound_micros(
    orders: &[protocol::OrderWire],
    fee_tenths_bps: u32,
) -> Result<u64, String> {
    for o in orders {
        ensure_builder_leg_can_be_bounded(o)?;
    }
    let mut fee_micros = 0_u64;
    for o in orders {
        let Some(limit_type) = &o.order_type.limit else {
            return Err(
                "a builder-bearing trigger order cannot be bounded: a stop or take-profit fills at the market once triggered, so its builder fee cannot be declared in advance; submit it without a builder or as a limit order".into(),
            );
        };
        if !o.is_buy && !matches!(limit_type.tif, protocol::TimeInForce::Alo) {
            return Err(
                "a builder-bearing sell must be post-only (tif \"Alo\"): a sell that crosses the book fills at the resting bid, which nothing in the order caps, so its builder fee cannot be bounded; a post-only sell fills at exactly its limit".into(),
            );
        }
        let leg_fee = exact_builder_fee_micros(&o.price, &o.size, fee_tenths_bps)?;
        fee_micros = fee_micros
            .checked_add(leg_fee)
            .ok_or("builder fee exceeds the supported USDC amount")?;
    }
    Ok(fee_micros)
}

/// Round each leg upward in micro-USDC using the signed decimal bytes.
/// Floating-point rounding can erase a fraction above an integer, and
/// saturating a large fee silently understates the amount being authorized.
fn exact_builder_fee_micros(price: &str, size: &str, rate: u32) -> Result<u64, String> {
    use alloy_primitives::U256;

    let decimal = |raw: &str| -> Result<(U256, usize), String> {
        let fraction = raw.split_once('.').map_or(0, |(_, value)| value.len());
        let mantissa = raw
            .replace('.', "")
            .parse::<U256>()
            .map_err(|_| "order price and size exceed the supported decimal range")?;
        Ok((mantissa, fraction))
    };
    let (price, price_scale) = decimal(price)?;
    let (size, size_scale) = decimal(size)?;
    let overflow = "builder fee exceeds the supported USDC amount";
    // 1 USDC = 10^6 micros; one tenth-basis-point = 1/10^5.
    let numerator = price
        .checked_mul(size)
        .and_then(|value| value.checked_mul(U256::from(rate)))
        .and_then(|value| value.checked_mul(U256::from(10)))
        .ok_or(overflow)?;
    let denominator = U256::from(10)
        .checked_pow(U256::from(price_scale + size_scale))
        .ok_or(overflow)?;
    let mut bound = numerator / denominator;
    if numerator % denominator != U256::ZERO {
        bound = bound.checked_add(U256::from(1)).ok_or(overflow)?;
    }
    bound.try_into().map_err(|_| overflow.into())
}

/// The ceremony advisory for an order whose builder bound was accepted, so
/// the owner sees the recipient and the rate rather than only an opaque hash.
fn builder_order_advisory_for(bound: Option<(&protocol::BuilderFee, u64)>) -> Option<Vec<u8>> {
    bound.map(|(builder, fee_micros)| {
        builder_order_advisory(&builder.address, builder.fee_tenths_bps, fee_micros)
    })
}

fn ok_write() -> DispatchResponse {
    DispatchResponse::Write
}
fn invalid(e: impl Into<String>) -> DispatchResponse {
    petal::error(-3, e)
}
fn denied(e: impl Into<String>) -> DispatchResponse {
    petal::error(-2, e)
}
fn backend(e: impl Into<String>) -> DispatchResponse {
    petal::error(-4, e)
}
fn p<'a>(ctx: &'a Ctx, name: &str) -> Result<&'a str, DispatchResponse> {
    petal::param(ctx, name)
}
fn network(ctx: &Ctx) -> Result<Network, DispatchResponse> {
    Network::parse(p(ctx, "network")?).map_err(invalid)
}
fn wallet(ctx: &Ctx) -> Result<String, DispatchResponse> {
    petal::wallet_param(ctx).map(str::to_owned)
}
pub fn parse_wallet_id(raw: &str) -> Result<String, String> {
    petal::validate_wallet_id(raw).map(str::to_owned)
}
fn state_key(parts: &[&str]) -> String {
    format!("state/{}", parts.join("/"))
}

fn save_json(
    key: String,
    v: &(impl Serialize + ?Sized),
    secret: bool,
) -> Result<(), DispatchResponse> {
    let b = serde_json::to_vec(v).map_err(|e| backend(e.to_string()))?;
    crate::host::store_put(&key, &b, secret).map_err(|e| backend(e.message()))
}
fn save_json_new(
    key: String,
    v: &(impl Serialize + ?Sized),
    secret: bool,
) -> Result<(), DispatchResponse> {
    let b = serde_json::to_vec(v).map_err(|e| backend(e.to_string()))?;
    crate::host::store_put_new(&key, &b, secret).map_err(|e| backend(e.message()))
}
fn load_bytes_result(key: &str) -> Result<Option<Vec<u8>>, SdkError> {
    match crate::host::store_get(key, MAX_BODY) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(SdkError::Host(HostStatus::NotFound)) => Ok(None),
        Err(e) => Err(e),
    }
}
fn load_bytes(key: &str) -> Result<Option<Vec<u8>>, DispatchResponse> {
    load_bytes_result(key).map_err(|e| backend(e.message()))
}
fn load_secret_bytes(key: &str) -> Result<Option<Vec<u8>>, DispatchResponse> {
    petal::bindings::bloom::store::kv::get("secrets", key).map_err(backend)
}
fn load_json<T: for<'de> Deserialize<'de>>(key: String) -> Result<Option<T>, DispatchResponse> {
    let Some(b) = load_bytes(&key)? else {
        return Ok(None);
    };
    serde_json::from_slice(&b)
        .map(Some)
        .map_err(|e| backend(format!("stored state is invalid: {e}")))
}
fn load_secret_json<T: for<'de> Deserialize<'de>>(
    key: String,
) -> Result<Option<T>, DispatchResponse> {
    let Some(bytes) = load_secret_bytes(&key)? else {
        return Ok(None);
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|e| backend(format!("stored secret state is invalid: {e}")))
}
fn http_raw(net: Network, path: &str, body: Value) -> Result<(u16, Vec<u8>), DispatchResponse> {
    let b = serde_json::to_vec(&body).map_err(|e| backend(e.to_string()))?;
    let response = crate::host::http_fetch(
        &HttpRequest {
            method: "POST".into(),
            url: format!("{}{path}", net.url()),
            headers: vec![("content-type".into(), "application/json".into())],
            body: b,
        },
        MAX_BODY,
    )
    .map_err(|e| backend(e.message()))?;
    Ok((response.status, response.body))
}
fn route_id(ctx: &Ctx) -> Result<&str, String> {
    ctx.params
        .iter()
        .find_map(|(name, value)| (name == "bloom.route_id").then_some(value.as_str()))
        .ok_or_else(|| "trusted Petal route id is unavailable".into())
}
#[allow(clippy::too_many_arguments)]
fn sign_payload(
    ctx: &Ctx,
    wallet: &str,
    payload: &protocol::SigningPayload,
    operation_class: &str,
    approval_hint: Option<String>,
    key_ref_jcs: Option<Vec<u8>>,
    advisory: Option<Vec<u8>>,
    effects: ClaimEffects,
) -> Result<SignOutcome, String> {
    let request = sign_request(
        ctx,
        wallet,
        payload,
        operation_class,
        approval_hint,
        key_ref_jcs,
        advisory,
        effects,
    )?;
    petal::sdk::sign_payload(&request).map_err(|e| e.message())
}
#[allow(clippy::too_many_arguments)]
fn sign_request(
    ctx: &Ctx,
    wallet: &str,
    payload: &protocol::SigningPayload,
    operation_class: &str,
    approval_hint: Option<String>,
    key_ref_jcs: Option<Vec<u8>>,
    advisory: Option<Vec<u8>>,
    effects: ClaimEffects,
) -> Result<PayloadSignRequest, String> {
    let payload_digest = petal::payload_batch_digest(&[petal::PayloadSignItem {
        preimage: payload.preimage.clone(),
        claimed_hash: payload.hash.into(),
    }])
    .map_err(|error| error.message())?;
    let route = route_id(ctx)?;
    let nonce_digest = Sha256::digest(
        [
            ctx.package_hash.as_bytes(),
            route.as_bytes(),
            operation_class.as_bytes(),
            payload.hash.as_slice(),
        ]
        .concat(),
    );
    let claim = json!({
        "package_hash": ctx.package_hash,
        "route": route,
        "operation_class": operation_class,
        "crypto_suite": "secp256k1-keccak256-recoverable",
        "payload_digest": hex::encode(payload_digest),
        "ordered_hashes": [hex::encode(payload.hash)],
        "declared_debits": effects.declared_debits,
        "declared_destinations": effects.declared_destinations,
        "declared_fee": effects.declared_fee,
        "nonce": hex::encode(&nonce_digest[..16]),
        "claim_assurance": {"kind": "machine_asserted"}
    });
    Ok(PayloadSignRequest {
        wallet: wallet.into(),
        preimage: payload.preimage.clone(),
        claimed_hash: payload.hash.into(),
        signature_algorithm: "secp256k1-keccak256-recoverable".into(),
        operation_class: operation_class.into(),
        petal_use_claim_jcs: serde_jcs::to_vec(&claim).map_err(|e| e.to_string())?,
        // Broker rebuilds the signed bytes from this public action witness
        // before releasing an agent action, whether a delegated key or the
        // owner (cleanup after a stop) signs it.
        claim_assurance_evidence: Some(payload.review.clone()),
        approval_hint,
        action: Some(payload.review.clone()),
        advisory,
        selector: if key_ref_jcs.is_some() {
            SignSelector::Reusable
        } else {
            SignSelector::Exact
        },
        key_ref_jcs,
    })
}
pub fn http_json(net: Network, path: &str, body: Value) -> Result<Value, DispatchResponse> {
    let (status, raw) = http_raw(net, path, body)?;
    let v: Value = serde_json::from_slice(&raw)
        .map_err(|e| backend(format!("Hyperliquid returned invalid JSON: {e}")))?;
    if !(200..300).contains(&status) {
        return Err(backend(format!(
            "Hyperliquid API status {status}: {}",
            safe_json(&v)
        )));
    };
    Ok(v)
}
pub fn http_read_json(net: Network, path: &str, body: Value) -> DispatchResponse {
    let (status, raw) = match http_raw(net, path, body) {
        Ok(response) => response,
        Err(e) => return e,
    };
    read_json_response(status, raw)
}
fn read_json_response(status: u16, raw: Vec<u8>) -> DispatchResponse {
    if let Err(e) = serde_json::from_slice::<serde::de::IgnoredAny>(&raw) {
        return backend(format!("Hyperliquid returned invalid JSON: {e}"));
    }
    if !(200..300).contains(&status) {
        let v: Value = match serde_json::from_slice(&raw) {
            Ok(v) => v,
            Err(e) => return backend(format!("Hyperliquid returned invalid JSON: {e}")),
        };
        return backend(format!(
            "Hyperliquid API status {status}: {}",
            safe_json(&v)
        ));
    }
    DispatchResponse::Read(raw)
}
fn safe_json(v: &Value) -> String {
    let s = serde_json::to_string(v).unwrap_or_else(|_| "<invalid>".into());
    s.chars().take(4096).collect()
}

pub fn exchange_last_response(n: Network, w: &str) -> DispatchResponse {
    match load_bytes(&last_response_key(n, w)) {
        Ok(Some(bytes)) => DispatchResponse::Read(bytes),
        Ok(None) => invalid("no exchange response has been recorded"),
        Err(response) => response,
    }
}

pub fn validate_body_size(body: &[u8]) -> Result<(), DispatchResponse> {
    if body.len() > MAX_BODY {
        Err(invalid("request body is too large"))
    } else {
        Ok(())
    }
}

fn last_response_key(n: Network, w: &str) -> String {
    state_key(&[
        "exchange",
        if matches!(n, Network::Mainnet) {
            "mainnet"
        } else {
            "testnet"
        },
        w,
        "last_response.json",
    ])
}

/// Created before the first send and never rewritten; it goes only with its
/// record, through `discard_pending`. The nonce record is rewritten whole by
/// concurrent approval writes, so its own `submitted` field can be reset by a
/// stale writer; this marker cannot.
fn sent_marker_key(key: &str) -> String {
    format!("{}.sent.json", key.trim_end_matches(".json"))
}

/// Every caller saves right before sending to Hyperliquid or after it
/// accepted, so the record is marked submitted from here on. It also stops
/// expiring: a released reader that ignores `submitted` and the sent marker
/// then reuses this nonce, which can execute once, instead of advising a
/// fresh one. A later approval for the same nonce sets a new expiry.
fn save_pending(key: &str, nonce: u64, completed: bool) -> Result<(), DispatchResponse> {
    let marker = sent_marker_key(key);
    if let Err(first_error) = save_json_new(marker.clone(), &true, false)
        && load_bytes(&marker)?.is_none()
    {
        return Err(first_error);
    }
    let existing = load_json::<PendingNonce>(key.to_owned())?;
    save_json(
        key.to_owned(),
        &submitted_record(existing, nonce, completed),
        false,
    )
}

fn submitted_record(existing: Option<PendingNonce>, nonce: u64, completed: bool) -> PendingNonce {
    PendingNonce {
        nonce,
        expires_ms: u64::MAX,
        action_id: existing.and_then(|state| state.action_id),
        completed,
        submitted: Some(true),
    }
}

/// Whether the nonce under `key` may have been sent to Hyperliquid: by the
/// marker `save_pending` creates before the first send and never removes, or
/// by a record that does not say it was never sent. A record written before
/// `submitted` existed says nothing about a send, and a record marked
/// submitted whose marker is missing was sent; both are possibly sent, and
/// every pre-send check yields to that, so the retry resends the nonce and
/// the venue settles it rather than being told nothing was sent.
fn nonce_was_sent(key: Option<&str>) -> Result<bool, DispatchResponse> {
    let Some(key) = key else {
        return Ok(false);
    };
    if load_bytes(&sent_marker_key(key))?.is_some() {
        return Ok(true);
    }
    Ok(load_json::<PendingNonce>(key.to_owned())?
        .is_some_and(|record| record.submitted != Some(false)))
}

/// Whether the body under `key` still awaits the checks that precede its
/// ceremony: nothing has been sent under its nonce and no ceremony is live
/// for it. The writes that collect an owner's signature repeat the body,
/// and running the checks again on them would refuse what the owner is
/// approving, without being able to release the nonce the ceremony holds.
fn awaiting_first_check(key: Option<&str>) -> Result<bool, DispatchResponse> {
    if nonce_was_sent(key)? {
        return Ok(false);
    }
    let Some(key) = key else {
        return Ok(true);
    };
    Ok(load_json::<PendingNonce>(key.to_owned())?.is_none_or(|record| record.action_id.is_none()))
}

/// Forget a nonce record, so the next `owner_nonce` for the same body
/// reserves a fresh nonce.
///
/// Two callers only. An action whose effect is idempotent and readable back —
/// a mode switch, a fee-cap approval — once `/info` has shown that the effect
/// the record claims is not in force; a fresh nonce for such an action cannot
/// duplicate anything. And `release_unsent`, for a reservation refused before
/// any ceremony, which no venue state hangs on. An order that may have been
/// sent never comes here: a fresh nonce could duplicate it, so it resends on
/// the nonce it has.
///
/// Nor does a contradicted record whose body names its nonce. The nonce index
/// still holds that nonce for that body, so with the record gone a retry of
/// the same body would reserve the consumed nonce again and stage a ceremony
/// the venue must refuse. Kept, the record keeps answering the retry with
/// `contradicted_explicit_nonce` until the body changes its nonce.
fn discard_pending(key: &str) -> Result<(), DispatchResponse> {
    for key in [key.to_owned(), sent_marker_key(key)] {
        match crate::host::store_del(&key) {
            Ok(()) | Err(SdkError::Host(HostStatus::NotFound)) => {}
            Err(e) => return Err(backend(e.message())),
        }
    }
    Ok(())
}

/// Forget a reservation refused on its first attempt, before any ceremony.
///
/// The reservation is a millisecond timestamp. The refusals that come here
/// are ones the owner must act on first — switch the account's mode, approve
/// the builder — perhaps hours or days later; a retry of the same body would
/// then stage a ceremony for a nonce the venue no longer accepts, and the
/// send would mark that dead nonce sent, after which every retry resends it.
/// The reservation's entry in the wallet's nonce index goes with it, so a
/// corrected body may reuse an explicit nonce that was never sent.
///
/// Nothing is released once a ceremony has been staged for the record (it
/// then carries an action id: the owner's tap is in flight, and the
/// approval's own expiry bounds how stale the timestamp can get) or once
/// `nonce_was_sent` says the nonce may have been: a record written before
/// `submitted` existed is possibly sent, and releasing it would tell the
/// retry that nothing was.
///
/// The index entry goes only when it is this record's, which an entry that
/// names its route and body says. A bare digest predates the route and may
/// be another route's reservation of the same bytes; it stays, so other
/// bytes under that nonce are told it belongs to another action.
fn release_unsent(n: Network, w: &str, key: Option<&str>) -> Result<(), DispatchResponse> {
    let Some(key) = key else {
        return Ok(());
    };
    if nonce_was_sent(Some(key))? {
        return Ok(());
    }
    let Some(record) = load_json::<PendingNonce>(key.to_owned())? else {
        return Ok(());
    };
    if record.action_id.is_some() {
        return Ok(());
    }
    discard_pending(key)?;
    let index_entry = format!("{}/{}.json", nonce_index_prefix(n, w), record.nonce);
    let points_here = match load_json::<NonceIndexEntry>(index_entry.clone())? {
        Some(NonceIndexEntry::Routed { digest, leaf }) => {
            owner_nonce_key_for_digest(n, w, &leaf, &digest) == key
        }
        Some(NonceIndexEntry::Digest(_)) | None => false,
    };
    if !points_here {
        return Ok(());
    }
    match crate::host::store_del(&index_entry) {
        Ok(()) | Err(SdkError::Host(HostStatus::NotFound)) => Ok(()),
        Err(e) => Err(backend(e.message())),
    }
}

/// A refusal before any ceremony: release what the first attempt reserved,
/// then answer with the refusal. A store failure while releasing is the
/// answer instead, since the refusal's "nothing was sent" would then hide a
/// reservation that is still held.
fn refused_before_ceremony(
    n: Network,
    w: &str,
    key: Option<&str>,
    refusal: DispatchResponse,
) -> DispatchResponse {
    match release_unsent(n, w, key) {
        Ok(()) => refusal,
        Err(e) => e,
    }
}

/// An explicit nonce the venue has consumed cannot be signed again, and the
/// body names it, so the retry cannot quietly go out under another. The
/// record and its sent marker stay, so the same body keeps getting this
/// answer rather than a ceremony for the consumed nonce.
fn contradicted_explicit_nonce(nonce: u64, effect: &str) -> DispatchResponse {
    invalid(format!(
        "nonce {nonce} was already sent for this body, and Hyperliquid shows the {effect} it asked for is not in force; a retry is a new action and needs a fresh nonce, so omit nonce or choose another"
    ))
}

struct OwnerApproval<'a> {
    pending_nonce_key: Option<&'a str>,
    nonce: u64,
    kind: &'a str,
    advisory: Option<Vec<u8>>,
    effects: ClaimEffects,
}

fn owner_sign_or_approval(
    ctx: &Ctx,
    w: &str,
    payload: &protocol::SigningPayload,
    intent: &str,
    approval_ctx: OwnerApproval<'_>,
) -> Result<protocol::SignatureJson, DispatchResponse> {
    match sign_payload(
        ctx,
        w,
        payload,
        intent,
        None,
        None,
        approval_ctx.advisory,
        approval_ctx.effects,
    ) {
        Ok(SignOutcome::Signature(s)) => match protocol::SignatureJson::from_raw(&s) {
            Ok(x) => Ok(x),
            Err(e) => Err(invalid(e)),
        },
        Ok(SignOutcome::ApprovalPending {
            action_id,
            expires_ms,
        }) => {
            if let Some(key) = approval_ctx.pending_nonce_key {
                // A new approval for an already-sent nonce must not hide that send.
                let submitted = load_json::<PendingNonce>(key.to_owned())?
                    .map_or(Some(false), |state| state.submitted);
                save_json(
                    key.to_owned(),
                    &PendingNonce {
                        nonce: approval_ctx.nonce,
                        expires_ms,
                        action_id: Some(action_id.clone()),
                        completed: false,
                        submitted,
                    },
                    false,
                )?;
            }
            Err(approval(
                approval_ctx.kind,
                &json!({"action_id":action_id,"expires_ms":expires_ms}),
            ))
        }
        Err(e) => Err(denied(format!("signing denied: {e}"))),
    }
}

/// The public owner address last recovered from one of this wallet's owner
/// signatures. Kept so a check that needs it, the builder-approval precheck,
/// can run before the next ceremony instead of only after it; the
/// authoritative check on the freshly recovered signer still runs after.
fn owner_address_key(w: &str) -> String {
    state_key(&["owner-address", w])
}

fn cached_owner_address(w: &str) -> Option<String> {
    load_json::<String>(owner_address_key(w)).ok().flatten()
}

/// Recovers the signer of an owner signature and remembers the address for
/// the wallet. Every owner route calls this, so any owner signature teaches
/// the Petal the account's address, which the transfer routes check the
/// account's mode against, and the builder routes its approvals, before
/// staging a ceremony. A signature the signer cannot be recovered from is not
/// one Hyperliquid would accept either, so it is refused before anything is
/// sent.
fn learn_owner_address(
    w: &str,
    payload: &protocol::SigningPayload,
    sig: &protocol::SignatureJson,
) -> Result<String, DispatchResponse> {
    let owner_address = match protocol::recover_signer_from_json(&payload.hash, sig) {
        Ok(address) => address,
        Err(e) => return Err(backend(e)),
    };
    remember_owner_address(w, &owner_address);
    Ok(owner_address)
}

fn remember_owner_address(w: &str, address: &str) {
    // Best effort: a failed write only costs a wasted ceremony on a later
    // call, never correctness, because the post-signature check still runs.
    let _ = save_json(owner_address_key(w), &address.to_owned(), false);
}

/// A builder fee is approved, checked and declared for the signing account:
/// `maxBuilderFee` is read for the owner, and the claim names the fee as the
/// owner's debit. An order placed for a vault or subaccount trades on that
/// account instead, so the check would pass on the wrong account and the
/// venue would refuse after the ceremony. Refuse the pair until the vault's
/// own approval can be read and declared.
fn validate_owner_target(req: &SignSubmit) -> Result<(), String> {
    if req.vault_address.is_some() && req.action.carries_builder() {
        return Err(
            "a builder fee cannot be combined with vaultAddress: the fee is approved, checked and declared for the signing wallet, not the vault that would trade; omit builder or vaultAddress"
                .into(),
        );
    }
    Ok(())
}

pub fn owner_action_write(
    ctx: &Ctx,
    n: Network,
    w: String,
    operation: &str,
    body: &[u8],
    req: SignSubmit,
) -> DispatchResponse {
    if let Err(error) = req.action.validate() {
        return invalid(error);
    }
    if let Err(error) = req.action.validate_owner_review() {
        return invalid(error);
    }
    if let Err(error) = validate_owner_target(&req) {
        return invalid(error);
    }
    // The claim (and with it every market and bound refusal) comes before the
    // nonce and the ceremony, so an order this Petal will refuse anyway
    // neither reserves a nonce nor sends the owner to approve its builder.
    let bound = match builder_order_bound(&req.action) {
        Ok(bound) => bound,
        Err(e) => return invalid(e),
    };
    let effects = claim_effects_for_bound(bound);
    let (nonce, pending_nonce_key, completed) = match owner_nonce(n, &w, operation, body, req.nonce)
    {
        Ok(x) => x,
        Err(e) => return e,
    };
    if completed {
        return ok_write();
    }
    let vault = match req.vault_address.as_deref() {
        Some(x) => match protocol::parse_address(x) {
            Ok(a) => Some(a),
            Err(e) => return invalid(e),
        },
        None => None,
    };
    let payload =
        match protocol::l1_signing_payload(n, &req.action, nonce, vault, req.expires_after) {
            Ok(h) => h,
            Err(e) => return invalid(e),
        };
    // A retry of an order that was already sent resends it on the same
    // nonce, which Hyperliquid executes at most once. The checks below are
    // preflight for a first send only: run on a resend they would refuse
    // with "nothing was sent" or "approve first" after something may have
    // been sent, and an agent acting on that could place the order again
    // with a new `c`, opening a duplicate position. Nor do they run on the
    // writes that collect a live ceremony's signature, whose refusal could
    // not release the nonce the ceremony holds.
    let first_check = match awaiting_first_check(pending_nonce_key.as_deref()) {
        Ok(first) => first,
        Err(e) => return e,
    };
    if first_check {
        if let Err(e) = protocol::validate_expires_after(req.expires_after, crate::host::now_ms()) {
            return refused_before_ceremony(n, &w, pending_nonce_key.as_deref(), invalid(e));
        }
        if let Err(e) = venue_preflight(n, &req.action) {
            return refused_before_ceremony(n, &w, pending_nonce_key.as_deref(), e);
        }
    }
    // Refuse an unapproved builder before the ceremony whenever the owner
    // address is already known from an earlier signature, so the owner is
    // not asked for a passkey tap the venue would then make pointless. Once
    // per body, like the checks above; the authoritative check on the
    // recovered signer below runs on every first send, the write that
    // collects a live ceremony's signature included, and only a resend of
    // a sent nonce skips it.
    if req.action.carries_builder()
        && first_check
        && let Some(owner_address) = cached_owner_address(&w)
        && let Err(e) = ensure_builder_fee_is_approved(n, &owner_address, &req.action)
    {
        return refused_before_ceremony(n, &w, pending_nonce_key.as_deref(), e);
    }
    let sig = match owner_sign_or_approval(
        ctx,
        &w,
        &payload,
        req.action.intent(),
        OwnerApproval {
            pending_nonce_key: pending_nonce_key.as_deref(),
            nonce,
            kind: "exchange",
            advisory: builder_order_advisory_for(bound),
            effects,
        },
    ) {
        Ok(sig) => sig,
        Err(response) => return response,
    };
    let owner_address = match learn_owner_address(&w, &payload, &sig) {
        Ok(address) => address,
        Err(e) => return e,
    };
    let sent = match nonce_was_sent(pending_nonce_key.as_deref()) {
        Ok(sent) => sent,
        Err(e) => return e,
    };
    if req.action.carries_builder()
        && !sent
        && let Err(e) = ensure_builder_fee_is_approved(n, &owner_address, &req.action)
    {
        return e;
    }
    if let Some(key) = pending_nonce_key.as_ref()
        && let Err(e) = save_pending(key, nonce, false)
    {
        return e;
    }
    let response = submit_l1(
        n,
        w,
        req.action,
        nonce,
        sig,
        req.vault_address,
        req.expires_after,
    );
    if matches!(response, DispatchResponse::Write)
        && let Some(key) = pending_nonce_key
        && let Err(e) = save_pending(&key, nonce, true)
    {
        return e;
    }
    response
}

fn owner_nonce_key(n: Network, w: &str, leaf: &str, body: &[u8]) -> String {
    owner_nonce_key_for_digest(n, w, leaf, &body_digest(body))
}

/// The Keccak digest of a body's exact bytes, as hex: what a pending record
/// is keyed on and what the wallet's nonce index stores against each nonce.
fn body_digest(body: &[u8]) -> String {
    hex::encode(sha3::Keccak256::digest(body))
}

/// The pending record for the body with `digest`, as `owner_nonce_key`
/// computes it from the body itself; `reserve_explicit_nonce` reaches a
/// record from the digest the nonce index holds.
fn owner_nonce_key_for_digest(n: Network, w: &str, leaf: &str, digest: &str) -> String {
    state_key(&[
        "exchange",
        "pending",
        if matches!(n, Network::Mainnet) {
            "mainnet"
        } else {
            "testnet"
        },
        w,
        leaf,
        digest,
        "nonce.json",
    ])
}

fn owner_nonce(
    n: Network,
    w: &str,
    leaf: &str,
    body: &[u8],
    explicit: Option<u64>,
) -> Result<(u64, Option<String>, bool), DispatchResponse> {
    // An explicit nonce is recorded like a reserved one. The body carries the
    // nonce field, so each explicit nonce has its own record, and a retry of
    // the same body finds the sent marker and resends instead of re-running
    // the pre-send checks against a send that may already have landed.
    let marker = body_digest(body);
    let key = owner_nonce_key_for_digest(n, w, leaf, &marker);
    let now = crate::host::now_ms();
    if let Some(pending) = load_json::<PendingNonce>(key.clone())? {
        let sent = load_bytes(&sent_marker_key(&key))?.is_some();
        return resume_pending(&pending, leaf, sent, now)
            .map(|completed| (pending.nonce, Some(key), completed))
            .map_err(invalid);
    }
    let nonce = match explicit {
        Some(nonce) => {
            reserve_explicit_nonce(n, w, leaf, nonce, &marker)?;
            nonce
        }
        None => reserve_nonce(
            &nonce_index_prefix(n, w),
            &NonceIndexEntry::Routed {
                digest: marker,
                leaf: leaf.to_owned(),
            },
        )?,
    };
    let candidate = PendingNonce {
        nonce,
        expires_ms: u64::MAX,
        action_id: None,
        completed: false,
        submitted: Some(false),
    };
    match save_json_new(key.clone(), &candidate, false) {
        Ok(()) => Ok((candidate.nonce, Some(key), false)),
        Err(first_error) => match load_json::<PendingNonce>(key.clone())? {
            Some(winner) => Ok((winner.nonce, Some(key), winner.completed)),
            None => Err(first_error),
        },
    }
}

/// Whether a stored owner nonce may be reused (`Ok(completed)`). Resending
/// the same nonce is safe: Hyperliquid never accepts a nonce twice. A fresh
/// nonce is a new action, so it is only advised when nothing was sent:
/// no sent marker and a record that says it was never submitted.
fn resume_pending(
    pending: &PendingNonce,
    leaf: &str,
    sent: bool,
    now_ms: u64,
) -> Result<bool, String> {
    if pending.completed {
        return Ok(true);
    }
    if pending.expires_ms > now_ms {
        return Ok(false);
    }
    if !sent && pending.submitted == Some(false) {
        return Err(
            "approval expired before anything was sent; retry with an explicit fresh nonce".into(),
        );
    }
    Err(format!(
        "approval expired after nonce {} may have reached Hyperliquid; its outcome is unknown. \
         A fresh nonce is a new action and can duplicate it. First reconcile through \
         last_response.json and {}, then retry with an explicit fresh nonce only if it did \
         not execute",
        pending.nonce,
        reconcile_reads(leaf)
    ))
}

/// Where an owner can see whether an uncertain action of this route executed.
fn reconcile_reads(leaf: &str) -> &'static str {
    match leaf {
        "order.json" | "builder_order.json" => {
            "users/<account>/frontend_open_orders.json and fills.json, matched by each order's c"
        }
        "approve_builder_fee.json" => {
            "users/<account>/max_builder_fee/<builder>.json, to see the cap now in force"
        }
        "cancel.json" | "cancel_by_cloid.json" | "schedule_cancel.json" => {
            "users/<account>/frontend_open_orders.json, to see whether the orders are still open"
        }
        "set_abstraction.json" => {
            "users/<account>/abstraction.json, to see the account's current mode"
        }
        "update_leverage.json" => {
            "users/<account>/clearinghouse.json, to see the asset's current leverage"
        }
        // Normally refused earlier by `withdraw_resume`; a record left by
        // v0.1.9 can still reach this message.
        "withdraw.json" => "withdrawals/<nonce>.json and the destination's balance on Arbitrum",
        // `usd_send` records under the leaf it shares with `send_asset.json`.
        "send_asset.json" => {
            "users/<account>/clearinghouse.json for this account's withdrawable USDC and users/<destination>/clearinghouse.json for the destination's"
        }
        "usd_class_transfer.json" => {
            "the balances in users/<account>/clearinghouse.json and spot_state.json for both sides of the transfer"
        }
        _ => "last_response.json and users/<account>/clearinghouse.json and spot_state.json",
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct PendingNonce {
    nonce: u64,
    expires_ms: u64,
    #[serde(default)]
    action_id: Option<String>,
    #[serde(default)]
    completed: bool,
    /// `Some(true)` once sent to Hyperliquid; `None` for records written
    /// before this field existed, which are treated as possibly sent.
    #[serde(default)]
    submitted: Option<bool>,
}
/// A cleanup action waiting on the owner's Exact approval. The approval covers
/// one payload, and `close_all` prices from live mids, so rebuilding on the
/// retry would sign a different order and open another ceremony. The retry
/// replays this action instead until the approval expires or it is submitted.
#[derive(Debug, Serialize, Deserialize)]
struct CleanupReplay {
    action: ExchangeAction,
    expires_ms: u64,
}
fn live_cleanup_replay(pending: Option<CleanupReplay>, now_ms: u64) -> Option<ExchangeAction> {
    pending
        .filter(|pending| pending.expires_ms > now_ms)
        .map(|pending| pending.action)
}
fn clear_cleanup_replay(key: Option<&str>) -> Result<(), DispatchResponse> {
    let Some(key) = key else {
        return Ok(());
    };
    match crate::host::store_del(key) {
        Ok(()) | Err(SdkError::Host(HostStatus::NotFound)) => Ok(()),
        Err(e) => Err(backend(e.message())),
    }
}
/// Where this wallet's used nonces are recorded, one entry per nonce holding
/// the digest of the body it was reserved for.
fn nonce_index_prefix(n: Network, w: &str) -> String {
    state_key(&[
        "exchange",
        "nonces",
        if matches!(n, Network::Mainnet) {
            "mainnet"
        } else {
            "testnet"
        },
        w,
    ])
}

/// What the wallet's nonce index holds for a nonce: the digest of the body
/// that took it and the route that holds it. Entries written before the
/// route was recorded are the digest alone, and still read.
#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
enum NonceIndexEntry {
    Routed { digest: String, leaf: String },
    Digest(String),
}

/// Reserve a nonce the caller chose. The same body may take it again, which
/// is a retry. A nonce this Petal already holds for other bytes is refused,
/// since Hyperliquid accepts a nonce once and the send could only fail; what
/// the refusal advises depends on what became of those bytes.
///
/// Records are keyed on the body's exact bytes, so a retry that reformats
/// the JSON (key order, whitespace) and a write that changes the amount look
/// the same from here: other bytes under the same nonce. When the earlier
/// bytes went out through this route, the refusal must not advise a fresh
/// nonce: for a reformatted transfer, withdrawal or order that would be a
/// second one. It says instead that the nonce may already have executed and
/// where to look, as `withdraw_resume` does for a withdrawal. A fresh nonce
/// is advised only when nothing was sent under it, or when the nonce belongs
/// to another route, which is a different action however its bytes read.
///
/// An entry names the route that holds the nonce, so another route's bytes
/// are a different action however they read, and a reservation this route
/// releases cannot free a nonce another route still holds. Entries written
/// before the route was recorded hold a digest alone; for those the record
/// is looked up under this route and must name this nonce, since the same
/// bytes written to two routes leave two records with one digest.
/// The route a stored record's leaf belongs to, for error text. `usd_send`
/// records under the leaf it shares with its deprecated alias
/// `send_asset.json`, whose route calls `usd_send`; the storage key keeps the
/// leaf, the message names the route a caller would write to.
fn route_for_leaf(leaf: &str) -> &str {
    match leaf {
        "send_asset.json" => "usd_send.json",
        other => other,
    }
}
fn reserve_explicit_nonce(
    n: Network,
    w: &str,
    leaf: &str,
    nonce: u64,
    marker: &str,
) -> Result<(), DispatchResponse> {
    let key = format!("{}/{nonce}.json", nonce_index_prefix(n, w));
    let entry = NonceIndexEntry::Routed {
        digest: marker.to_owned(),
        leaf: leaf.to_owned(),
    };
    let existing = match save_json_new(key.clone(), &entry, false) {
        Ok(()) => return Ok(()),
        Err(first_error) => match load_json::<NonceIndexEntry>(key)? {
            Some(existing) => existing,
            None => return Err(first_error),
        },
    };
    let different_action = || {
        invalid(format!(
            "nonce {nonce} was already used by this Petal for a different action; Hyperliquid accepts a nonce once, so choose another or omit nonce"
        ))
    };
    let existing = match existing {
        NonceIndexEntry::Routed { leaf: holder, .. } if holder != leaf => {
            return Err(different_action());
        }
        NonceIndexEntry::Routed { digest, .. } | NonceIndexEntry::Digest(digest) => digest,
    };
    if existing == marker {
        // The entry was written and the record was not; the same bytes take
        // it up. A bare digest may be another route's, which the record
        // under this route would have shown had it been this route's.
        return Ok(());
    }
    let prior_key = owner_nonce_key_for_digest(n, w, leaf, &existing);
    let Some(prior) =
        load_json::<PendingNonce>(prior_key.clone())?.filter(|prior| prior.nonce == nonce)
    else {
        return Err(different_action());
    };
    // Said without "other bytes": `approve_builder_fee.json` keys its record
    // on the body and a generation, so its exact body, written again after
    // the approval completed, arrives here too.
    let route = route_for_leaf(leaf);
    if prior.completed {
        return Err(invalid(format!(
            "nonce {nonce} already executed on Hyperliquid for an earlier {route} write, and this body is not the one recorded for it. If this is that write again, it is done and nothing was sent. If it is a different action, choose another nonce or omit nonce"
        )));
    }
    if nonce_was_sent(Some(&prior_key))? {
        return Err(invalid(format!(
            "nonce {nonce} was already sent to Hyperliquid for an earlier {route} body with other bytes, and its outcome is not confirmed here. If this is that write again, reformatted, it may already have executed, and a fresh nonce is a new action that can duplicate it: first reconcile through last_response.json and {}, and choose another nonce only if it did not execute. A retry must repeat the exact body that sent it",
            reconcile_reads(leaf)
        )));
    }
    Err(invalid(format!(
        "nonce {nonce} is reserved by this Petal for an earlier {route} body with other bytes that was never sent; a retry must repeat the exact body, so repeat it, or choose another nonce or omit nonce"
    )))
}
fn reserve_nonce(prefix: &str, entry: &(impl Serialize + ?Sized)) -> Result<u64, DispatchResponse> {
    let now = crate::host::now_ms();
    for offset in 0..1024_u64 {
        let nonce = now.saturating_add(offset);
        let key = format!("{prefix}/{nonce}.json");
        match save_json_new(key.clone(), entry, false) {
            Ok(()) => return Ok(nonce),
            Err(first_error) => match load_bytes(&key) {
                Ok(Some(_)) => continue,
                Ok(None) => return Err(first_error),
                Err(response) => return Err(response),
            },
        }
    }
    Err(backend("unable to reserve a unique Hyperliquid nonce"))
}
/// The nonce already stored for this operation, reserving nothing.
///
/// Kept apart from the reservation so a settled operation can be answered
/// before any live check runs. A retry of an order that already executed must
/// not be refused because `/info` is unreachable or because the approved cap
/// was lowered after it filled.
fn session_pending_nonce(
    n: Network,
    w: &str,
    id: &str,
    digest: &str,
) -> Result<Option<(u64, String, bool)>, DispatchResponse> {
    let key = session_key(n, w, id, &format!("operations/{digest}/nonce.json"));
    Ok(load_json::<PendingNonce>(key.clone())?
        .map(|pending| (pending.nonce, key, pending.completed)))
}

/// Reserves a nonce for an operation that has none. Called only once the
/// order is known admissible, so a refused order reserves nothing.
fn session_reserve_nonce(
    n: Network,
    w: &str,
    id: &str,
    digest: &str,
) -> Result<(u64, Option<String>, bool), DispatchResponse> {
    let key = session_key(n, w, id, &format!("operations/{digest}/nonce.json"));
    let nonce = reserve_nonce(&session_key(n, w, id, "nonces"), digest)?;
    let candidate = PendingNonce {
        nonce,
        expires_ms: u64::MAX,
        action_id: None,
        completed: false,
        submitted: Some(false),
    };
    match save_json_new(key.clone(), &candidate, false) {
        Ok(()) => Ok((candidate.nonce, Some(key), false)),
        Err(first_error) => match load_json::<PendingNonce>(key.clone())? {
            Some(winner) => Ok((winner.nonce, Some(key), winner.completed)),
            None => Err(first_error),
        },
    }
}
fn session_operation_digest(
    action: &ExchangeAction,
    vault: Option<&str>,
    expires: Option<u64>,
) -> Result<String, DispatchResponse> {
    let encoded =
        rmp_serde::to_vec_named(&(action, vault, expires)).map_err(|e| backend(e.to_string()))?;
    Ok(hex::encode(sha3::Keccak256::digest(encoded)))
}

pub fn submit_l1(
    n: Network,
    w: String,
    action: ExchangeAction,
    nonce: u64,
    sig: protocol::SignatureJson,
    vault: Option<String>,
    expires: Option<u64>,
) -> DispatchResponse {
    let payload = match protocol::exchange_payload(action, nonce, sig, vault, expires) {
        Ok(x) => x,
        Err(e) => return invalid(e),
    };
    match http_json(n, "/exchange", payload) {
        Ok(v) => {
            if let Err(e) = protocol::validate_exchange_response(&v) {
                return backend(e);
            }
            if let Err(e) = save_json(last_response_key(n, &w), &v, false) {
                return e;
            }
            ok_write()
        }
        Err(e) => e,
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UsdSend {
    destination: String,
    amount: String,
    #[serde(default)]
    nonce: Option<u64>,
}
pub fn usd_send(ctx: &Ctx, n: Network, w: String, body: &[u8]) -> DispatchResponse {
    let req = match serde_json::from_slice::<UsdSend>(body) {
        Ok(x) => x,
        Err(e) => return invalid(format!("invalid usd_send body: {e}")),
    };
    let amount_micros = match protocol::usdc_amount_micros(&req.amount) {
        Ok(amount) => amount,
        Err(e) => return invalid(e),
    };
    let dest = match protocol::parse_address(&req.destination) {
        Ok(x) => x,
        Err(e) => return invalid(e),
    };
    if dest == Address::ZERO {
        return invalid("destination must be a non-zero account address");
    }
    let (nonce, pending_nonce_key, completed) =
        match owner_nonce(n, &w, "send_asset.json", body, req.nonce) {
            Ok(x) => x,
            Err(e) => return e,
        };
    if completed {
        return ok_write();
    }
    if let Err(e) = preflight_account_mode(n, &w, pending_nonce_key.as_deref(), "usdSend") {
        return refused_before_ceremony(n, &w, pending_nonce_key.as_deref(), e);
    }
    let (action, payload) = match protocol::usd_send_payload(n, dest, &req.amount, nonce) {
        Ok(x) => x,
        Err(e) => return invalid(e),
    };
    let sig = match owner_sign_or_approval(
        ctx,
        &w,
        &payload,
        "hyperliquid.usd_send",
        OwnerApproval {
            pending_nonce_key: pending_nonce_key.as_deref(),
            nonce,
            kind: "usd_send",
            advisory: None,
            effects: ClaimEffects::usd_send(amount_micros, dest),
        },
    ) {
        Ok(sig) => sig,
        Err(response) => return response,
    };
    if let Err(e) = learn_owner_address(&w, &payload, &sig) {
        return e;
    }
    if let Some(key) = pending_nonce_key.as_ref()
        && let Err(e) = save_pending(key, nonce, false)
    {
        return e;
    }
    match http_json(n, "/exchange", protocol::user_payload(action, nonce, sig)) {
        Ok(v) => {
            if let Err(e) = protocol::validate_exchange_response(&v) {
                return backend(e);
            }
            if let Err(e) = save_json(last_response_key(n, &w), &v, false) {
                return e;
            }
            if let Some(key) = pending_nonce_key
                && let Err(e) = save_pending(&key, nonce, true)
            {
                return e;
            }
            ok_write()
        }
        Err(e) => e,
    }
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UsdClassTransfer {
    amount: String,
    to_perp: bool,
    #[serde(default)]
    nonce: Option<u64>,
}
pub fn usd_class_transfer(ctx: &Ctx, n: Network, w: String, body: &[u8]) -> DispatchResponse {
    let req = match serde_json::from_slice::<UsdClassTransfer>(body) {
        Ok(x) => x,
        Err(e) => return invalid(format!("invalid usd_class_transfer body: {e}")),
    };
    if let Err(e) = protocol::validate_usdc_amount(&req.amount) {
        return invalid(e);
    }
    let (nonce, pending_nonce_key, completed) =
        match owner_nonce(n, &w, "usd_class_transfer.json", body, req.nonce) {
            Ok(x) => x,
            Err(e) => return e,
        };
    if completed {
        return ok_write();
    }
    if let Err(e) = preflight_account_mode(n, &w, pending_nonce_key.as_deref(), "usdClassTransfer")
    {
        return refused_before_ceremony(n, &w, pending_nonce_key.as_deref(), e);
    }
    let (action, payload) =
        match protocol::usd_class_transfer_payload(n, &req.amount, req.to_perp, nonce) {
            Ok(x) => x,
            Err(e) => return invalid(e),
        };
    let sig = match owner_sign_or_approval(
        ctx,
        &w,
        &payload,
        "hyperliquid.usd_class_transfer",
        OwnerApproval {
            pending_nonce_key: pending_nonce_key.as_deref(),
            nonce,
            kind: "usd_class_transfer",
            advisory: None,
            // Moving USDC between engines owned by the same wallet has no external
            // destination and no net wallet debit.
            effects: ClaimEffects::none(),
        },
    ) {
        Ok(sig) => sig,
        Err(response) => return response,
    };
    if let Err(e) = learn_owner_address(&w, &payload, &sig) {
        return e;
    }
    if let Some(key) = pending_nonce_key.as_ref()
        && let Err(e) = save_pending(key, nonce, false)
    {
        return e;
    }
    match http_json(n, "/exchange", protocol::user_payload(action, nonce, sig)) {
        Ok(v) => {
            if let Err(e) = protocol::validate_exchange_response(&v) {
                return backend(e);
            }
            if let Err(e) = save_json(last_response_key(n, &w), &v, false) {
                return e;
            }
            if let Some(key) = pending_nonce_key
                && let Err(e) = save_pending(&key, nonce, true)
            {
                return e;
            }
            ok_write()
        }
        Err(e) => e,
    }
}
/// Reports which builder address `approve_builder_fee.json` would use as its
/// default today, and why, for `settings/status.json`.
pub fn builder_address_status() -> settings::BuilderAddressStatus {
    settings::default_builder_address_status()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SetAbstraction {
    #[serde(default)]
    user: Option<String>,
    abstraction: String,
    #[serde(default)]
    nonce: Option<u64>,
}
fn set_abstraction_user_mismatch(user: &str, owner: &str) -> String {
    format!(
        "user {user} is not this wallet's owner address {owner}; nothing was sent. Hyperliquid changes the mode of the signing account only, so name that address as user or omit it"
    )
}
/// Advisory forwarded with the mode-change signing request. At the pinned
/// Bloom the daemon forwards it and the client binds its digest into the
/// ceremony, but nothing renders it, so this text does not reach the signer.
/// The margin warning it carries is therefore also in the route help, which
/// tells the agent to warn the owner before writing. Kept for a Bloom that
/// renders advisories.
fn set_abstraction_advisory(n: Network, user: &str, abstraction: &str) -> Vec<u8> {
    let mode = match abstraction {
        "disabled" => {
            "standard mode (disabled): spot and perp USDC are separate balances again, so USDC on the spot side no longer backs perp positions and the margin behind any open position can fall; usdSend and usdClassTransfer are allowed, and usdClassTransfer moves USDC between the two sides"
        }
        "unifiedAccount" => {
            "unified account mode (unifiedAccount): spot and perp USDC are merged, and Hyperliquid refuses usdSend and usdClassTransfer while it is active"
        }
        _ => {
            "portfolio margin mode (portfolioMargin): the venue margins this account's positions as one portfolio, which changes its margin requirements and when it is liquidated; which transfers the venue allows in this mode is not checked by this Petal"
        }
    };
    format!(
        "Switches account {user} on Hyperliquid {} to {mode}.\nThis moves no funds and pays no fee; it changes how the venue treats this account's balances and which actions it accepts.",
        n.chain()
    )
    .into_bytes()
}
/// Switches the account between Hyperliquid's account modes with the
/// `userSetAbstraction` user action. Hyperliquid requires the main wallet's
/// signature, so — like `usd_class_transfer` — this is owner-only and
/// deliberately absent from the delegated agent session surface.
///
/// The signed `user` must be the signing account. Signer holds the key, so
/// the Petal cannot read that address off anything before a signature
/// exists: it takes `user` from the body, or from the address recovered from
/// an earlier owner signature, and refuses to submit when the signer it
/// recovers from this signature is anyone else.
pub fn set_abstraction(ctx: &Ctx, n: Network, w: String, body: &[u8]) -> DispatchResponse {
    let req = match serde_json::from_slice::<SetAbstraction>(body) {
        Ok(x) => x,
        Err(e) => return invalid(format!("invalid set_abstraction body: {e}")),
    };
    let abstraction = match protocol::parse_account_abstraction(&req.abstraction) {
        Ok(x) => x,
        Err(e) => return invalid(e),
    };
    let cached_owner = cached_owner_address(&w);
    let user_hex = match (&req.user, &cached_owner) {
        (Some(raw), _) => match protocol::parse_address(raw) {
            Ok(address) => format!("{address:#x}"),
            Err(e) => return invalid(e),
        },
        (None, Some(owner)) => owner.clone(),
        (None, None) => {
            return invalid(
                "user is required: this wallet has not signed through this Petal yet, so its address is not known here. Name the wallet's own account address as user",
            );
        }
    };
    // An explicit `user` is not checked against the cached owner address
    // before the ceremony. The cache is a store key, stale after a wallet is
    // re-created under its name with another key, and a refusal here would
    // then lock the correct `user` out until some other owner route signed;
    // a wrong `user` costs one wasted tap instead, refused on the recovered
    // signer below, which is the authoritative check.
    let user = match protocol::parse_address(&user_hex) {
        Ok(x) => x,
        Err(e) => return invalid(e),
    };
    let (mut nonce, mut pending_nonce_key, completed) =
        match owner_nonce(n, &w, "set_abstraction.json", body, req.nonce) {
            Ok(x) => x,
            Err(e) => return e,
        };
    // The record is keyed on the body alone, so the same body written again
    // after another mode change (disabled, unifiedAccount, disabled; or a
    // switch from another client) finds a completed record for a mode that
    // is no longer in force. And a nonce that was sent but whose response was
    // lost has no completed record at all, so resending it would buy a venue
    // refusal of the reused nonce on every retry, for a mode that may well be
    // in force. The venue settles both: answer from the record only when it
    // shows the requested mode, recording the completion a lost response did
    // not; otherwise the write is a new action and takes a fresh nonce. A mode
    // switch is idempotent, so the fresh nonce cannot duplicate anything.
    let sent = match nonce_was_sent(pending_nonce_key.as_deref()) {
        Ok(sent) => sent,
        Err(e) => return e,
    };
    if completed || sent {
        match live_account_mode(n, &user_hex) {
            Ok(Some(live)) if live == abstraction => {
                if !completed
                    && let Some(key) = pending_nonce_key.as_deref()
                    && let Err(e) = save_pending(key, nonce, true)
                {
                    return e;
                }
                return ok_write();
            }
            Ok(None) => {
                let e = backend("Hyperliquid returned a non-string userAbstraction response");
                return if completed {
                    unverified_account_mode(e)
                } else {
                    unconfirmed_account_mode(e)
                };
            }
            Ok(Some(_)) => {
                if req.nonce.is_some() {
                    return contradicted_explicit_nonce(nonce, "mode");
                }
                if let Some(key) = pending_nonce_key.as_deref()
                    && let Err(e) = discard_pending(key)
                {
                    return e;
                }
                (nonce, pending_nonce_key, _) =
                    match owner_nonce(n, &w, "set_abstraction.json", body, None) {
                        Ok(x) => x,
                        Err(e) => return e,
                    };
            }
            Err(e) if completed => return unverified_account_mode(e),
            Err(e) => return unconfirmed_account_mode(e),
        }
    }
    let (action, payload) = match protocol::set_abstraction_payload(n, user, abstraction, nonce) {
        Ok(x) => x,
        Err(e) => return invalid(e),
    };
    let sig = match owner_sign_or_approval(
        ctx,
        &w,
        &payload,
        "hyperliquid.set_abstraction",
        OwnerApproval {
            pending_nonce_key: pending_nonce_key.as_deref(),
            nonce,
            kind: "set_abstraction",
            advisory: Some(set_abstraction_advisory(n, &user_hex, abstraction)),
            // A mode change moves nothing and pays nothing.
            effects: ClaimEffects::none(),
        },
    ) {
        Ok(sig) => sig,
        Err(response) => return response,
    };
    let owner_address = match learn_owner_address(&w, &payload, &sig) {
        Ok(address) => address,
        Err(e) => return e,
    };
    if owner_address != user_hex {
        // Nothing has been sent, and the nonce record still says so; the
        // corrected body is a new identity and takes a fresh nonce.
        return invalid(set_abstraction_user_mismatch(&user_hex, &owner_address));
    }
    if let Some(key) = pending_nonce_key.as_ref()
        && let Err(e) = save_pending(key, nonce, false)
    {
        return e;
    }
    match http_json(n, "/exchange", protocol::user_payload(action, nonce, sig)) {
        Ok(v) => {
            if let Err(e) = protocol::validate_exchange_response(&v) {
                return backend(e);
            }
            if let Err(e) = save_json(last_response_key(n, &w), &v, false) {
                return e;
            }
            if let Some(key) = pending_nonce_key
                && let Err(e) = save_pending(&key, nonce, true)
            {
                return e;
            }
            ok_write()
        }
        Err(e) => e,
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApproveBuilderFee {
    #[serde(default)]
    builder: Option<String>,
    max_fee_tenths_bps: u32,
    #[serde(default)]
    nonce: Option<u64>,
}
/// What a repeated `approve_builder_fee.json` write is matched on. A body that
/// omits `builder` resolves it from the release default, so
/// the same body can mean a different builder later; matching on the body
/// alone would report a new builder's approval as already done.
///
/// The generation is what lets a cap come back to a value it already held.
/// Body and builder alone are not unique over time: approving 10, revoking
/// with 0, then approving 10 again produces the first write's identity a
/// second time, and its completed pending record would answer the venue call
/// with a bare success while the cap stayed revoked. The generation advances
/// on each completed approval, so a changed cap gets its own record while a
/// retry of the cap in flight keeps the one it started.
fn approve_builder_fee_identity(body: &[u8], resolved_builder: &str, generation: u64) -> Vec<u8> {
    let mut identity = body.to_vec();
    identity.extend_from_slice(b"\0builder=");
    identity.extend_from_slice(resolved_builder.as_bytes());
    identity.extend_from_slice(b"\0generation=");
    identity.extend_from_slice(generation.to_string().as_bytes());
    identity
}

/// The last cap this Petal successfully approved for one builder, and the
/// generation that keys its pending-nonce record. Stored per network, wallet
/// and builder, so one builder's history cannot answer for another's.
#[derive(Debug, Serialize, Deserialize)]
struct BuilderFeeApproval {
    approved_tenths_bps: u32,
    generation: u64,
}

/// Whether a stored approval record may be corroborated and answered from,
/// rather than the approval being submitted again.
///
/// Extracted so the rule is reachable by a test: the call site sits in a route
/// with no store or venue double, where deleting the whole guard left the
/// suite green.
fn may_corroborate_from_record(requested: u32, record: Option<&BuilderFeeApproval>) -> bool {
    // A revocation is never answered from stored state. See the call site: the
    // caller's belief that the builder can no longer charge is the point of
    // revoking, and every input this shortcut rests on is a store key.
    if requested == 0 {
        return false;
    }
    record.is_some_and(|state| state.approved_tenths_bps == requested)
}

/// Whether the shortcut is taken at all: a record that may be corroborated,
/// and no nonce already sent for the identity this request computes. A sent
/// nonce is settled below the shortcut instead, against the same live cap:
/// the two differ only in what a failed read says, and of a sent nonce the
/// shortcut's "nothing was submitted; the existing cap is unchanged" is
/// false on both counts. Extracted for the same reason as
/// `may_corroborate_from_record`: the call site cannot be driven to the
/// live read in the test build.
fn may_take_corroboration_shortcut(
    requested: u32,
    record: Option<&BuilderFeeApproval>,
    sent_before: bool,
) -> bool {
    !sent_before && may_corroborate_from_record(requested, record)
}

/// Records an approval the venue accepted.
///
/// The approval record lands before the nonce is marked completed, and the
/// order is the whole point. A retry is answered without reaching the venue
/// only from a completed nonce, so of the two partial failures that a crash
/// between these writes can leave, the reachable one must be the one where
/// nothing claims success. Writing the record first gives that: the record
/// advances the generation, the generation is part of the identity the nonce
/// is keyed on, and the retry therefore computes a fresh key and re-approves.
///
/// Swapped, the nonce would be marked completed under an identity whose
/// generation never moved, and the retry would read success for a cap the
/// venue never took. `an_approval_record_that_lands_first_keeps_a_retry_honest`
/// fails if these two writes are ever reordered.
fn commit_builder_fee_approval(
    approval_key: String,
    approved_tenths_bps: u32,
    generation: u64,
    pending_nonce_key: Option<String>,
    nonce: u64,
) -> Result<(), DispatchResponse> {
    save_json(
        approval_key,
        &BuilderFeeApproval {
            approved_tenths_bps,
            generation: generation.saturating_add(1),
        },
        false,
    )?;
    if let Some(key) = pending_nonce_key {
        save_pending(&key, nonce, true)?;
    }
    Ok(())
}

fn builder_fee_approval_key(n: Network, w: &str, resolved_builder: &str) -> String {
    state_key(&[
        "exchange",
        "builder_fee_approvals",
        if matches!(n, Network::Mainnet) {
            "mainnet"
        } else {
            "testnet"
        },
        w,
        resolved_builder,
        "approval.json",
    ])
}

/// Approves a maximum builder fee for a builder address. Hyperliquid requires
/// this to be signed by the main wallet, so — like `usd_class_transfer` — it
/// is deliberately absent from the delegated agent session surface: it is
/// reached only through `owner_sign_or_approval`, never through a session's
/// Signer-owned key.
pub fn approve_builder_fee(ctx: &Ctx, n: Network, w: String, body: &[u8]) -> DispatchResponse {
    let req = match serde_json::from_slice::<ApproveBuilderFee>(body) {
        Ok(x) => x,
        Err(e) => return invalid(format!("invalid approve_builder_fee body: {e}")),
    };
    let resolved_builder = match settings::resolve_default_builder_address(req.builder.as_deref()) {
        Ok(x) => x,
        Err(e) => return invalid(e),
    };
    // Resolved above, so an omitted `builder` is this release's default.
    let builder_source = if req.builder.is_some() {
        "explicit in this request"
    } else {
        "this release's default"
    };
    let builder = match protocol::parse_address(&resolved_builder) {
        Ok(x) => x,
        Err(e) => return invalid(e),
    };
    // The per-order builder field is required lowercase so it matches this
    // approval byte-for-byte; require the approval's address the same way
    // rather than silently normalizing it, so the two can never drift.
    if resolved_builder != resolved_builder.to_ascii_lowercase() {
        return invalid("builder address must be lowercase");
    }
    // The approval is a standing on-chain grant, so it is capped at the most
    // any order this Petal can place could charge. Builder-bearing legs are
    // accepted only on core perps, where the venue's own ceiling is the perp
    // cap; the venue's higher spot ceiling is never reachable from here, and
    // approving up to it would let the owner sign a grant ten times larger
    // than any order they can place through this Petal.
    if req.max_fee_tenths_bps > protocol::MAX_PERP_BUILDER_FEE_TENTHS_BPS {
        return invalid(format!(
            "max_fee_tenths_bps must be 0..={}; 0 revokes the builder's approval. This Petal places builder-bearing orders only on core perps, where the venue caps the fee at {} tenths of a basis point, so no approval above that is needed",
            protocol::MAX_PERP_BUILDER_FEE_TENTHS_BPS,
            protocol::MAX_PERP_BUILDER_FEE_TENTHS_BPS
        ));
    }
    // A completed approval for the cap already in force is genuinely done, so
    // a lost response can be retried without submitting twice. A different cap
    // is a change and must reach the venue even when an identical body once
    // did, which is what the generation below keys apart.
    let approval_key = builder_fee_approval_key(n, &w, &resolved_builder);
    let approval = match load_json::<BuilderFeeApproval>(approval_key.clone()) {
        Ok(x) => x,
        Err(e) => return e,
    };
    let generation = approval.as_ref().map_or(0, |state| state.generation);
    let identity = approve_builder_fee_identity(body, &resolved_builder, generation);
    // A nonce already sent for this identity is the venue's to settle, below:
    // the shortcut reads the same live cap, but on a failed read it would say
    // that nothing was submitted and the cap is unchanged, which of a sent
    // nonce is false on both counts. The settlement says it is unconfirmed.
    let sent_before = match nonce_was_sent(Some(&owner_nonce_key(
        n,
        &w,
        "approve_builder_fee.json",
        &identity,
    ))) {
        Ok(sent) => sent,
        Err(e) => return e,
    };
    // A revocation is never answered from stored state, and never from this
    // shortcut at all. Everything it rests on — the approval record, the owner
    // address it probes with — is a store key, so a caller who writes 0 and
    // reads success would believe the builder can no longer charge while it
    // still can. That belief is the whole point of revoking, so a revocation
    // always reaches the venue, at the cost of a ceremony on an operation that
    // is rare and deliberate.
    //
    // For a cap being raised or kept the same, a false success fails closed
    // instead: the builder is not authorized, so the order preflight refuses
    // the order rather than letting an undisclosed fee through.
    if may_take_corroboration_shortcut(req.max_fee_tenths_bps, approval.as_ref(), sent_before) {
        // This record is ours, not the venue's. Another client approving a
        // different cap for the same wallet leaves it stale, and answering
        // from it alone would report a cap that is not in force.
        //
        // What this is NOT: proof. `cached_owner_address` is a store key and
        // `/info` is proxied by the same Machine, so both inputs are within
        // what Sealed Approvals already concedes a compromised Machine may
        // lie about. This closes honest staleness; it is an optimization with
        // a corroboration check, not a control.
        //
        // The owner address is only known here from an earlier signature, so
        // when it is not cached the shortcut is simply not taken: the approval
        // then reaches the venue.
        match cached_owner_address(&w)
            .map(|account| live_builder_fee_cap(n, &account, &resolved_builder))
        {
            Some(Ok(live)) if live == u64::from(req.max_fee_tenths_bps) => return ok_write(),
            // An approval that cannot read the cap submitted nothing, and the
            // bare transport or status error cannot say so for itself.
            Some(Err(e)) => return unverified_builder_fee_cap(e),
            Some(Ok(_)) | None => {}
        }
    }
    let (mut nonce, mut pending_nonce_key, completed) =
        match owner_nonce(n, &w, "approve_builder_fee.json", &identity, req.nonce) {
            Ok(x) => x,
            Err(e) => return e,
        };
    // A nonce that was sent but whose response was lost has no approval
    // record, so the retry would miss the shortcut above and resubmit on a
    // nonce Hyperliquid refuses as reused, failing although the cap may be
    // in force. Let the venue settle it: if `maxBuilderFee` already equals
    // the request (a revocation included), record the approval and answer
    // success; if not, the send never landed or was overtaken, and the
    // retry is a new action on a fresh nonce. Approving a cap is idempotent,
    // so the fresh nonce cannot duplicate anything. Without the owner address
    // nothing can be read, and the resend proceeds as before.
    let sent = match nonce_was_sent(pending_nonce_key.as_deref()) {
        Ok(sent) => sent,
        Err(e) => return e,
    };
    if !completed
        && sent
        && let Some(key) = pending_nonce_key.clone()
        && let Some(account) = cached_owner_address(&w)
    {
        match live_builder_fee_cap(n, &account, &resolved_builder) {
            Ok(live) if live == u64::from(req.max_fee_tenths_bps) => {
                if let Err(e) = commit_builder_fee_approval(
                    approval_key,
                    req.max_fee_tenths_bps,
                    generation,
                    Some(key),
                    nonce,
                ) {
                    return e;
                }
                return ok_write();
            }
            Ok(_) => {
                if req.nonce.is_some() {
                    return contradicted_explicit_nonce(nonce, "cap");
                }
                if let Err(e) = discard_pending(&key) {
                    return e;
                }
                (nonce, pending_nonce_key, _) =
                    match owner_nonce(n, &w, "approve_builder_fee.json", &identity, None) {
                        Ok(x) => x,
                        Err(e) => return e,
                    };
            }
            Err(e) => return unconfirmed_builder_fee_cap(e, &resolved_builder),
        }
    }
    // Not the guard for the window between a venue success and the approval
    // record below. In that window the stored record still reads
    // `completed: false`, because it is marked completed only after the
    // record lands; and once the record does land it advances the generation
    // this identity is keyed on, so a later retry computes a different key and
    // never reads this one again.
    //
    // What still reaches here is a concurrent writer: one that computed this
    // identity before the generation moved, then lost the create race to a
    // request that has since completed. Answering success is truthful for it,
    // because the cap did land.
    if completed {
        return ok_write();
    }
    let max_fee_rate = protocol::builder_fee_max_rate_string(req.max_fee_tenths_bps);
    let (action, payload) =
        match protocol::approve_builder_fee_payload(n, builder, &max_fee_rate, nonce) {
            Ok(x) => x,
            Err(e) => return invalid(e),
        };
    let sig = match owner_sign_or_approval(
        ctx,
        &w,
        &payload,
        "hyperliquid.approve_builder_fee",
        OwnerApproval {
            pending_nonce_key: pending_nonce_key.as_deref(),
            nonce,
            kind: "approve_builder_fee",
            advisory: Some(builder_fee_approval_advisory(
                n,
                &resolved_builder,
                req.max_fee_tenths_bps,
                builder_source,
            )),
            // Approving a cap charges nothing by itself — only a later order
            // that actually carries a builder fee has an effect to declare —
            // and Broker's DeclaredFee schema has no field for a bare ceiling
            // in any case (only `{"kind":"fee",...}` or `{"kind":"none"}`).
            effects: ClaimEffects::none(),
        },
    ) {
        Ok(sig) => sig,
        Err(response) => return response,
    };
    if let Err(e) = learn_owner_address(&w, &payload, &sig) {
        return e;
    }
    if let Some(key) = pending_nonce_key.as_ref()
        && let Err(e) = save_pending(key, nonce, false)
    {
        return e;
    }
    match http_json(n, "/exchange", protocol::user_payload(action, nonce, sig)) {
        Ok(v) => {
            if let Err(e) = protocol::validate_exchange_response(&v) {
                return backend(e);
            }
            // The record first: the venue has accepted, so what a retry must
            // find is the approval record, not the diagnostic copy of the
            // response. Saved the other way round, a failed `last_response`
            // write would return an error with the cap in force and no
            // record of it, and the retry would resubmit on the pending
            // nonce instead of taking the corroboration shortcut.
            if let Err(e) = commit_builder_fee_approval(
                approval_key,
                req.max_fee_tenths_bps,
                generation,
                pending_nonce_key,
                nonce,
            ) {
                return e;
            }
            if let Err(e) = save_json(last_response_key(n, &w), &v, false) {
                return e;
            }
            ok_write()
        }
        Err(e) => e,
    }
}
/// Venue-reported flat withdrawal fee at implementation time (Hyperliquid
/// exchange docs, 2026-09). Hyperliquid deducts it from the withdrawn amount,
/// so the destination receives the amount minus this fee; the venue may change
/// it, which is why a funded run must re-verify it rather than trust this
/// constant.
pub const WITHDRAWAL_FEE_MICROS: u64 = 1_000_000;

fn micros_decimal(micros: u64) -> String {
    let whole = micros / 1_000_000;
    let fraction = micros % 1_000_000;
    if fraction == 0 {
        format!("{whole}")
    } else {
        let mut frac = format!("{fraction:06}");
        while frac.ends_with('0') {
            frac.pop();
        }
        format!("{whole}.{frac}")
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Withdraw {
    destination: String,
    amount: String,
    #[serde(default)]
    nonce: Option<u64>,
}

fn validate_withdraw_request(req: &Withdraw) -> Result<(u64, Address), DispatchResponse> {
    let amount_micros = match protocol::usdc_amount_micros(&req.amount) {
        Ok(x) => x,
        Err(e) => return Err(invalid(e)),
    };
    let destination = match protocol::parse_address(&req.destination) {
        Ok(x) => x,
        Err(e) => return Err(invalid(e)),
    };
    if destination == Address::ZERO {
        return Err(invalid(
            "destination must be a non-zero external chain address",
        ));
    }
    if amount_micros <= WITHDRAWAL_FEE_MICROS {
        return Err(invalid(format!(
            "amount must exceed the venue withdrawal fee ({} USDC); the venue deducts the fee from the withdrawn amount",
            micros_decimal(WITHDRAWAL_FEE_MICROS)
        )));
    }
    Ok((amount_micros, destination))
}

/// The refusal for a withdrawal the account cannot cover, from the
/// `withdrawable` field of its clearinghouse state. A value this Petal cannot
/// parse is left to the venue rather than refused; "0.0", the venue's empty
/// account, parses as a balance of nothing and refuses every amount, a
/// negative reading covers nothing either, and decimals past the sixth are
/// dropped, since the amount has at most six and the comparison is the same.
fn withdrawable_refusal(amount_micros: u64, withdrawable: &str, owner: &str) -> Option<String> {
    let available = venue_balance_micros(withdrawable)?;
    (amount_micros > available).then(|| {
        format!(
            "amount {} USDC exceeds the withdrawable balance of {withdrawable} USDC that Hyperliquid reports for {owner} (users/<account>/clearinghouse.json withdrawable), the address an earlier signature through this Petal taught; nothing was sent. If this wallet has since been recreated with another key, any other owner-signed write teaches the new address first",
            micros_decimal(amount_micros)
        )
    })
}

/// A USDC balance as the venue reports it, in micros, or `None` for a value
/// this Petal cannot read. A negative balance is nothing to draw on, and a
/// seventh decimal and beyond cannot change whether a six-decimal amount
/// exceeds it.
fn venue_balance_micros(raw: &str) -> Option<u64> {
    if raw.starts_with('-') {
        return Some(0);
    }
    let truncated = match raw.split_once('.') {
        Some((whole, fraction)) if fraction.len() > 6 => format!("{whole}.{}", &fraction[..6]),
        _ => raw.to_owned(),
    };
    protocol::usdc_balance_micros(&truncated).ok()
}

fn unverified_withdrawable(e: DispatchResponse) -> DispatchResponse {
    let cause = cap_check_cause(&e);
    backend(format!(
        "could not read the account's withdrawable balance from Hyperliquid, so nothing was sent; this is safe to retry: {cause}"
    ))
}

/// Refuses, before the ceremony and before the durable operation record is
/// written, a withdrawal above the account's withdrawable balance. Like the
/// mode check, it needs the account address an owner signature has taught
/// this Petal, and runs once: not on a resend, and not on the writes that
/// collect a live ceremony's signature, whose refusal could strand the
/// record at approval_pending. Only an account whose mode reads `disabled`,
/// Hyperliquid's standard mode, is checked: in unified account or portfolio
/// margin mode the perp clearinghouse state is not the account's balance,
/// and a reading this Petal does not know, `default` included, may mean
/// either, so every other reading leaves the withdrawal to the venue. A mode
/// that cannot be read refuses, saying nothing was sent, like the transfers'
/// mode check.
fn preflight_withdrawable(
    n: Network,
    w: &str,
    pending_nonce_key: Option<&str>,
    amount_micros: u64,
) -> Result<(), DispatchResponse> {
    if !awaiting_first_check(pending_nonce_key)? {
        return Ok(());
    }
    let Some(owner) = cached_owner_address(w) else {
        return Ok(());
    };
    if live_account_mode(n, &owner)
        .map_err(unverified_account_mode)?
        .as_deref()
        != Some("disabled")
    {
        return Ok(());
    }
    let state = http_json(
        n,
        "/info",
        json!({"type": "clearinghouseState", "user": owner}),
    )
    .map_err(unverified_withdrawable)?;
    let Some(withdrawable) = state.get("withdrawable").and_then(Value::as_str) else {
        return Ok(());
    };
    match withdrawable_refusal(amount_micros, withdrawable, &owner) {
        Some(reason) => Err(invalid(reason)),
        None => Ok(()),
    }
}

fn withdraw_record_prefix(n: Network, w: &str) -> String {
    state_key(&[
        "exchange",
        if matches!(n, Network::Mainnet) {
            "mainnet"
        } else {
            "testnet"
        },
        w,
        "withdraw",
    ])
}

fn withdraw_operation_key(n: Network, w: &str, nonce: u64) -> String {
    format!("{}/{}.json", withdraw_record_prefix(n, w), nonce)
}

fn withdraw_submitted_key(n: Network, w: &str, nonce: u64) -> String {
    format!("{}/{}.submitted.json", withdraw_record_prefix(n, w), nonce)
}

/// The durable per-withdrawal operation record. `status` distinguishes what is
/// known about the venue submission; `status: "accepted"` is venue acceptance
/// only and is never settlement proof on the destination chain.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct WithdrawOperation {
    schema: String,
    network: String,
    wallet: String,
    destination: String,
    amount: String,
    amount_micros: String,
    fee_micros: String,
    nonce: u64,
    action: Value,
    payload_hash: String,
    status: String,
    #[serde(default)]
    response: Option<Value>,
    updated_ms: u64,
}

/// Advisory forwarded with the approval signing request: which builder, the
/// ceiling, and where the address came from. Not rendered at the pinned Bloom
/// (see `set_abstraction_advisory`); what shows the owner the recipient and
/// cap is the typed-data envelope Broker renders from the signed payload.
fn builder_fee_approval_advisory(
    n: Network,
    builder: &str,
    cap_tenths_bps: u32,
    source: &str,
) -> Vec<u8> {
    let mut lines = vec![
        format!(
            "Approves builder {builder} to charge up to {} ({cap_tenths_bps} tenths of a basis point) of each fill's notional on this account's Hyperliquid {} orders.",
            protocol::builder_fee_max_rate_string(cap_tenths_bps),
            n.chain()
        ),
        format!("Builder address source: {source}."),
    ];
    if cap_tenths_bps == 0 {
        lines.push("A cap of 0% revokes this builder's approval.".to_owned());
    } else {
        lines.push(
            "Only orders that name this builder pay it. This Petal places builder-bearing orders only on core perps, where Hyperliquid enforces its own ceiling of 0.1%."
                .to_owned(),
        );
    }
    lines.join("\n").into_bytes()
}

/// Advisory forwarded with a builder order's signing request. Not rendered
/// at the pinned Bloom (see `set_abstraction_advisory`); the recipient and
/// rate reach the owner through the signed payload's envelope, as the doc on
/// `ClaimEffects::builder_order_fee` says.
fn builder_order_advisory(builder: &str, fee_tenths_bps: u32, fee_micros: u64) -> Vec<u8> {
    let legs = "across all legs, reduce-only included";
    [
        format!(
            "This order pays a builder fee to {builder}: {} ({fee_tenths_bps} tenths of a basis point) of each fill's notional.",
            protocol::builder_fee_max_rate_string(fee_tenths_bps)
        ),
        format!(
            "Declared upper bound: {} USDC {legs}; the venue deducts the exact fee from each fill.",
            micros_decimal(fee_micros)
        ),
    ]
    .join("\n")
    .into_bytes()
}

fn withdraw_advisory(amount_micros: u64, destination: Address) -> Vec<u8> {
    let net = amount_micros.saturating_sub(WITHDRAWAL_FEE_MICROS);
    [
        format!(
            "Withdraws {} USDC from this account's Hyperliquid balance (withdraw3).",
            micros_decimal(amount_micros)
        ),
        format!(
            "Destination: {destination:#x} on Arbitrum; the venue reports roughly five minutes to finalize."
        ),
        format!(
            "Venue fee: {} USDC deducted by Hyperliquid from the withdrawn amount (venue-reported; verify before relying on it).",
            micros_decimal(WITHDRAWAL_FEE_MICROS)
        ),
        format!(
            "Expected net receipt: {} USDC. Venue acceptance is not settlement proof.",
            micros_decimal(net)
        ),
    ]
    .join("\n")
    .into_bytes()
}

/// What a retry of an exact withdrawal body may do, decided purely from the
/// durable state (stored record + submission marker) against the canonical
/// intent of the incoming request.
#[derive(Debug, PartialEq)]
enum WithdrawResume {
    /// The recorded accepted outcome is for this exact action: done.
    Completed,
    /// Continue the flow; `stale_marker` marks a submission marker left by an
    /// attempt that died before its POST and must be released first.
    Proceed {
        stale_marker: bool,
        record: Option<Box<WithdrawOperation>>,
    },
}

#[derive(Debug, PartialEq)]
enum WithdrawRefusal {
    IdentityMismatch,
    Uncertain,
    Unrecognized(String),
}

/// The submission marker plus record statuses form a small state machine with
/// one invariant: the record is durably marked `submitted` before any POST, so
/// a marker without a `submitted`/`accepted` record can only come from an
/// attempt that died (or failed to persist) before network I/O. That is what
/// makes `stale_marker` safe to release.
fn withdraw_resume(
    intent: &WithdrawOperation,
    stored: Option<WithdrawOperation>,
    marker_exists: bool,
) -> Result<WithdrawResume, WithdrawRefusal> {
    let Some(existing) = stored else {
        return Ok(WithdrawResume::Proceed {
            stale_marker: marker_exists,
            record: None,
        });
    };
    // The nonce is only a retry of the same operation if the recorded action
    // and payload hash are identical to this request's. Anything else is
    // nonce reuse across different withdrawals and must be rejected before
    // signing, submitting, or reporting a borrowed success.
    if existing.action != intent.action || existing.payload_hash != intent.payload_hash {
        return Err(WithdrawRefusal::IdentityMismatch);
    }
    match existing.status.as_str() {
        "accepted" => Ok(WithdrawResume::Completed),
        "submitted" => Err(WithdrawRefusal::Uncertain),
        "approval_pending" | "rejected" => Ok(WithdrawResume::Proceed {
            stale_marker: marker_exists,
            record: Some(Box::new(existing)),
        }),
        other => Err(WithdrawRefusal::Unrecognized(other.into())),
    }
}

fn withdraw_refusal(refusal: WithdrawRefusal, nonce: u64) -> DispatchResponse {
    match refusal {
        WithdrawRefusal::IdentityMismatch => invalid(format!(
            "withdrawal nonce {nonce} is already bound to a different withdrawal; retries must repeat the exact body that created it"
        )),
        WithdrawRefusal::Uncertain => backend(format!(
            "withdrawal nonce {nonce} was submitted but its outcome is uncertain; read withdrawals/{nonce}.json and the venue ledger instead of resubmitting"
        )),
        WithdrawRefusal::Unrecognized(status) => backend(format!(
            "withdrawal record has unrecognized status {status}; refusing to act"
        )),
    }
}

pub fn withdraw(ctx: &Ctx, n: Network, w: String, body: &[u8]) -> DispatchResponse {
    let req = match serde_json::from_slice::<Withdraw>(body) {
        Ok(x) => x,
        Err(e) => return invalid(format!("invalid withdraw body: {e}")),
    };
    let (amount_micros, dest) = match validate_withdraw_request(&req) {
        Ok(x) => x,
        Err(response) => return response,
    };
    let (nonce, pending_nonce_key, completed) =
        match owner_nonce(n, &w, "withdraw.json", body, req.nonce) {
            Ok(x) => x,
            Err(e) => return e,
        };
    let op_key = withdraw_operation_key(n, &w, nonce);
    let marker_key = withdraw_submitted_key(n, &w, nonce);
    let (action, payload) = match protocol::withdraw_payload(n, dest, &req.amount, nonce) {
        Ok(x) => x,
        Err(e) => return invalid(e),
    };
    // Build the canonical identity for THIS request before interpreting any
    // stored state, so a reused nonce can never borrow another operation's
    // outcome and a changed request can never be signed under an old record.
    let intent = WithdrawOperation {
        schema: "bloom.hyperliquid_withdraw.v1".into(),
        network: if matches!(n, Network::Mainnet) {
            "mainnet".into()
        } else {
            "testnet".into()
        },
        wallet: w.clone(),
        destination: format!("{dest:#x}"),
        amount: req.amount.clone(),
        amount_micros: amount_micros.to_string(),
        fee_micros: WITHDRAWAL_FEE_MICROS.to_string(),
        nonce,
        action: action.clone(),
        payload_hash: hex::encode(payload.hash),
        status: "approval_pending".into(),
        response: None,
        updated_ms: crate::host::now_ms(),
    };
    let stored = match load_json::<WithdrawOperation>(op_key.clone()) {
        Ok(x) => x,
        Err(response) => return response,
    };
    let marker_exists = match load_bytes(&marker_key) {
        Ok(bytes) => bytes.is_some(),
        Err(response) => return response,
    };
    let mut record = match withdraw_resume(&intent, stored, marker_exists) {
        Ok(resume) => match resume {
            WithdrawResume::Completed => return ok_write(),
            WithdrawResume::Proceed {
                stale_marker,
                record,
            } => {
                if stale_marker && let Err(e) = crate::host::store_del(&marker_key) {
                    return backend(e.message());
                }
                record
            }
        },
        Err(refusal) => return withdraw_refusal(refusal, nonce),
    };
    if completed {
        return ok_write();
    }
    if let Err(e) = preflight_withdrawable(n, &w, pending_nonce_key.as_deref(), amount_micros) {
        // An earlier attempt may have written the record and then failed
        // before its ceremony; the nonce is released below, so a record left
        // under it would sit at approval_pending for good. It is as unsent
        // as the nonce the release is about to drop.
        if record
            .as_ref()
            .is_some_and(|existing| existing.status == "approval_pending")
        {
            match crate::host::store_del(&op_key) {
                Ok(()) | Err(SdkError::Host(HostStatus::NotFound)) => {}
                Err(e) => return backend(e.message()),
            }
        }
        return refused_before_ceremony(n, &w, pending_nonce_key.as_deref(), e);
    }
    match save_json_new(op_key.clone(), &intent, false) {
        Ok(()) => {}
        Err(first_error) => {
            // A concurrent replay may have created the record first; it must
            // describe this exact operation before it can be trusted.
            match load_json::<WithdrawOperation>(op_key.clone()) {
                Ok(Some(existing)) => {
                    if existing.action != intent.action
                        || existing.payload_hash != intent.payload_hash
                    {
                        return withdraw_refusal(WithdrawRefusal::IdentityMismatch, nonce);
                    }
                    record = Some(Box::new(existing));
                }
                Ok(None) => return first_error,
                Err(response) => return response,
            }
        }
    }
    let sig = match owner_sign_or_approval(
        ctx,
        &w,
        &payload,
        "hyperliquid.withdraw",
        OwnerApproval {
            pending_nonce_key: pending_nonce_key.as_deref(),
            nonce,
            kind: "withdrawal",
            advisory: Some(withdraw_advisory(amount_micros, dest)),
            effects: ClaimEffects::withdraw(amount_micros, dest),
        },
    ) {
        Ok(sig) => sig,
        Err(response) => return response,
    };
    if let Err(e) = learn_owner_address(&w, &payload, &sig) {
        return e;
    }
    if let Some(key) = pending_nonce_key.as_ref()
        && let Err(e) = save_pending(key, nonce, false)
    {
        return e;
    }
    // Claim the single submission slot before any network call: two replays of
    // the same body can never both reach POST.
    match save_json_new(marker_key.clone(), &action, false) {
        Ok(()) => {}
        Err(first_error) => match load_bytes(&marker_key) {
            Ok(Some(_)) => {
                return backend(format!(
                    "withdrawal nonce {nonce} already has a submission attempt; read withdrawals/{nonce}.json instead of resubmitting"
                ));
            }
            Ok(None) => return first_error,
            Err(response) => return response,
        },
    }
    // Durably mark the operation submitted BEFORE the POST. From this point on
    // the visible record must always allow for the possibility that the venue
    // processed the withdrawal, so a persistence failure here aborts the
    // submission instead of proceeding.
    let mut op = match record.take() {
        Some(record) => *record,
        None => intent,
    };
    op.status = "submitted".into();
    op.updated_ms = crate::host::now_ms();
    if let Err(e) = save_json(op_key.clone(), &op.clone(), false) {
        return backend(format!(
            "could not persist the submission state for withdrawal nonce {nonce}; refusing to submit: {e:?}"
        ));
    }
    match http_json(n, "/exchange", protocol::user_payload(action, nonce, sig)) {
        Ok(v) => {
            let (status, outcome) = match protocol::validate_exchange_response(&v) {
                Err(e) => ("rejected", backend(e)),
                Ok(()) => ("accepted", ok_write()),
            };
            op.status = status.into();
            op.response = Some(v.clone());
            op.updated_ms = crate::host::now_ms();
            if let Err(e) = save_json(op_key, &op, false) {
                return e;
            }
            if status == "rejected" {
                // Record the exact rejection, then release the submission slot
                // so an explicit retry of this body replays the identical
                // action instead of being stranded.
                let _ = crate::host::store_del(&marker_key);
                return outcome;
            }
            if let Err(e) = save_json(last_response_key(n, &w), &v, false) {
                return e;
            }
            if let Some(key) = pending_nonce_key
                && let Err(e) = save_pending(&key, nonce, true)
            {
                return e;
            }
            outcome
        }
        Err(e) => {
            // Network or HTTP failure: the record already durably says
            // "submitted", so the next attempt reconciles this operation
            // instead of creating or resubmitting anything.
            e
        }
    }
}

/// One withdrawal operation by its stable identity (the wallet-scoped nonce),
/// including the uncertain ones a latest-only view cannot surface.
pub fn withdraw_record(n: Network, w: &str, nonce: u64) -> DispatchResponse {
    match load_bytes(&withdraw_operation_key(n, w, nonce)) {
        Ok(Some(bytes)) => DispatchResponse::Read(bytes),
        Ok(None) => invalid(format!("no withdrawal record exists for nonce {nonce}")),
        Err(response) => response,
    }
}

/// Operation-record child names under the withdraw store prefix: numeric
/// `<nonce>.json` entries only, sorted. Submission markers are never listed.
fn withdraw_record_names(prefix: &str, keys: &[String]) -> Vec<String> {
    let mut names: Vec<(u64, String)> = keys
        .iter()
        .filter_map(|key| {
            let name = key.strip_prefix(prefix)?;
            let name = name.strip_prefix('/')?;
            let nonce = name.strip_suffix(".json")?;
            let nonce = nonce.parse::<u64>().ok()?;
            Some((nonce, format!("{nonce}.json")))
        })
        .collect();
    names.sort_unstable_by_key(|(nonce, _)| *nonce);
    names.into_iter().map(|(_, name)| name).collect()
}

pub fn withdraw_children(ctx: &Ctx) -> Result<Vec<petal::RouteChild>, DispatchResponse> {
    let n = network(ctx)?;
    let w = wallet(ctx)?;
    let prefix = withdraw_record_prefix(n, &w);
    let keys =
        crate::host::store_list(&prefix, MAX_BODY).map_err(|error| backend(error.message()))?;
    Ok(withdraw_record_names(&prefix, &keys)
        .into_iter()
        .map(petal::file)
        .collect())
}

fn approval(kind: &str, v: &Value) -> DispatchResponse {
    denied(format!("approval required for {kind}: {}", safe_json(v)))
}
fn valid_session_id(raw: &str) -> Result<(), String> {
    if raw.is_empty()
        || raw == "."
        || raw == ".."
        || raw.len() > 128
        || !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        Err("session id contains unsafe characters".into())
    } else {
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub schema: String,
    pub network: String,
    pub wallet: String,
    pub owner_address: String,
    pub id: String,
    pub agent_address: String,
    pub key_ref_jcs: Vec<u8>,
    pub agent_name: String,
    pub created_ms: u64,
    pub expires_ms: u64,
    pub max_notional_usd: Option<String>,
    pub max_leverage: Option<u32>,
    pub assets: Vec<String>,
    pub stopped: bool,
    pub last_response: Option<Value>,
    pub last_error: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Pending {
    session: Session,
    nonce: u64,
    #[serde(default)]
    approval_expires_ms: Option<u64>,
    #[serde(default)]
    approval_action_id: Option<String>,
    #[serde(default)]
    request_digest: String,
    #[serde(default)]
    completed: bool,
}

fn request_session_key(
    n: Network,
    w: &str,
    session_id: &str,
    lifetime_ms: u64,
) -> Result<petal::PetalKeyOutcome, DispatchResponse> {
    petal::sdk::derive_key(&petal::PetalKeyRequest {
        wallet_id: w.to_owned(),
        key_slot: session_key_slot(n, session_id),
        // The host replaces this legacy field with the package-authenticated
        // canonical route scope declared in [[key.derive]].
        allowed_routes: Vec::new(),
        allowed_operation_classes: session_key_classes(),
        allowed_crypto_suites: vec!["secp256k1-keccak256-recoverable".into()],
        maximum_lifetime_ms: lifetime_ms,
    })
    .map_err(|error| backend(error.message()))
}

/// The operation classes a session key may sign under: the fee-free
/// `hyperliquid.agent_action` surface, for every session. The fee-bearing
/// builder-order class is deliberately absent, so no session key can sign an
/// order that declares a fee. Builder fees are owner-signed only.
///
/// That is narrower than this Petal can otherwise express, and the reason is
/// in Bloom at the pinned revision. Two of its rules meet badly:
///
/// - `[[key.derive]].allowed_routes` is the *whole* route set every derived
///   key receives. The host overwrites whatever route list the Petal requests
///   with the manifest's (`bloom-petals/src/vm.rs`), so the set cannot vary
///   per key.
/// - The daemon then requires every route in that set to share at least one
///   operation class with what the key requested, and denies the derivation
///   outright when one does not (`bloom-daemon`, "has no scoped provenance
///   class"). Package validation separately requires every allowed route's
///   signing intent to appear in `operation_classes`
///   (`bloom-petals/src/package.rs`).
///
/// Together those make a route whose class only *some* keys request
/// unrepresentable: a session builder-order route listed in `[[key.derive]]`
/// denies every session key that did not also request the builder class —
/// that is, every plain session. Requesting the class for all sessions would
/// restore creation at the cost of the control, since every session key would
/// then be granted the fee-bearing class and only `session.json`, a
/// Machine-owned record, would bound the builder.
///
/// So there is no session builder-order route and the class stays out of
/// here. Adding one later needs the route file, its manifest entry and the
/// class here, once Bloom narrows a key's grants instead of refusing the
/// derivation — and it needs the reusable key-scope approval to carry value
/// limits as well, or Broker denies the fee claim with
/// `VALUE_ASSET_NOT_ALLOWED` whatever the key scope says.
fn session_key_classes() -> Vec<String> {
    vec!["hyperliquid.agent_action".to_owned()]
}

fn session_key_slot(n: Network, session_id: &str) -> String {
    let network = match n {
        Network::Mainnet => "mainnet",
        Network::Testnet => "testnet",
    };
    let digest = Sha256::digest(
        [
            b"bloom-hyperliquid-session-key/v2\0".as_slice(),
            network.as_bytes(),
            b"\0",
            session_id.as_bytes(),
        ]
        .concat(),
    );
    format!("hyperliquid-{}", &hex::encode(digest)[..52])
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NewSession {
    id: String,
    #[serde(default)]
    duration_ms: Option<u64>,
    #[serde(default)]
    agent_name: Option<String>,
    #[serde(default)]
    max_notional_usd: Option<String>,
    #[serde(default)]
    max_leverage: Option<u32>,
    #[serde(default)]
    assets: Vec<String>,
    #[serde(default)]
    nonce: Option<u64>,
}

fn default_agent_name(session_id: &str) -> String {
    let readable = format!("bloom-{session_id}");
    if readable.chars().count() <= 16 {
        return readable;
    }
    let digest = hex::encode(sha3::Keccak256::digest(session_id.as_bytes()));
    format!("bloom-{}", &digest[..10])
}

fn validate_agent_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() || name.chars().count() > 16 {
        Err("agent_name must contain between 1 and 16 characters")
    } else {
        Ok(())
    }
}

fn session_preflight(req: &NewSession) -> Result<String, String> {
    if req
        .max_leverage
        .is_some_and(|value| !(1..=50).contains(&value))
    {
        return Err("max_leverage must be 1..=50".into());
    }
    valid_session_id(&req.id)?;
    let agent_name = req
        .agent_name
        .clone()
        .unwrap_or_else(|| default_agent_name(&req.id));
    validate_agent_name(&agent_name).map_err(str::to_owned)?;
    Ok(agent_name)
}

fn session_key(n: Network, w: &str, id: &str, file: &str) -> String {
    state_key(&[
        "sessions",
        if matches!(n, Network::Mainnet) {
            "mainnet"
        } else {
            "testnet"
        },
        w,
        id,
        file,
    ])
}

pub fn load_session(n: Network, w: &str, id: &str) -> Result<Option<Session>, DispatchResponse> {
    load_json(session_key(n, w, id, "session.json"))
}

pub fn load_wallet_session_error(n: Network, w: &str) -> Result<Option<String>, DispatchResponse> {
    load_json(state_key(&[
        "sessions",
        if matches!(n, Network::Mainnet) {
            "mainnet"
        } else {
            "testnet"
        },
        w,
        "last_error.json",
    ]))
}

pub fn load_session_response(
    n: Network,
    w: &str,
    id: &str,
) -> Result<Option<Value>, DispatchResponse> {
    load_json(session_key(n, w, id, "last_response.json"))
}

fn receipt_action_key(action: &str) -> Result<&'static str, DispatchResponse> {
    match action {
        "order" => Ok("order"),
        "cancel" => Ok("cancel"),
        _ => Err(invalid("receipt action must be order or cancel")),
    }
}

fn session_receipt_key(n: Network, w: &str, id: &str, cloid: &str, action: &str) -> String {
    session_key(
        n,
        w,
        id,
        &format!("receipts/{}/{action}.json", cloid.to_ascii_lowercase()),
    )
}

pub fn load_session_receipt(
    n: Network,
    w: &str,
    id: &str,
    cloid: &str,
    action: &str,
) -> Result<Option<Value>, DispatchResponse> {
    protocol::validate_cloid(cloid).map_err(invalid)?;
    let action = receipt_action_key(action)?;
    load_json(session_receipt_key(n, w, id, cloid, action))
}

#[derive(Debug, PartialEq)]
struct ReceiptTarget {
    item_index: usize,
    cloid: String,
    request: Value,
}

fn receipt_targets(action: &ExchangeAction) -> Result<Vec<ReceiptTarget>, DispatchResponse> {
    let mut targets = Vec::new();
    match action {
        ExchangeAction::Order { orders, .. } => {
            for (item_index, order) in orders.iter().enumerate() {
                if let Some(cloid) = order.cloid.as_deref() {
                    targets.push(ReceiptTarget {
                        item_index,
                        cloid: cloid.to_ascii_lowercase(),
                        request: serde_json::to_value(order).map_err(|e| backend(e.to_string()))?,
                    });
                }
            }
        }
        ExchangeAction::CancelByCloid { cancels, .. } => {
            for (item_index, cancel) in cancels.iter().enumerate() {
                targets.push(ReceiptTarget {
                    item_index,
                    cloid: cancel.cloid.to_ascii_lowercase(),
                    request: serde_json::to_value(cancel).map_err(|e| backend(e.to_string()))?,
                });
            }
        }
        _ => {}
    }
    Ok(targets)
}

fn receipt_item_count(action: &ExchangeAction) -> usize {
    match action {
        ExchangeAction::Order { orders, .. } => orders.len(),
        ExchangeAction::CancelByCloid { cancels, .. } => cancels.len(),
        _ => 0,
    }
}

fn receipt_action(action: &ExchangeAction) -> Option<&'static str> {
    match action {
        ExchangeAction::Order { .. } => Some("order"),
        ExchangeAction::CancelByCloid { .. } => Some("cancel"),
        _ => None,
    }
}

struct ReceiptBatch<'a> {
    action: &'a str,
    item_count: usize,
    targets: &'a [ReceiptTarget],
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
struct ReceiptReservation {
    schema: String,
    action: String,
    cloid: String,
    nonce: u64,
    item_index: usize,
    request: Value,
    operation_digest: String,
}

fn session_receipt_reservation_key(
    n: Network,
    w: &str,
    id: &str,
    cloid: &str,
    action: &str,
) -> String {
    session_key(
        n,
        w,
        id,
        &format!(
            "receipt_reservations/{}/{action}.json",
            cloid.to_ascii_lowercase()
        ),
    )
}

fn session_receipt_submission_key(
    n: Network,
    w: &str,
    id: &str,
    cloid: &str,
    action: &str,
) -> String {
    session_key(
        n,
        w,
        id,
        &format!(
            "receipt_reservations/{}/{action}.submitted.json",
            cloid.to_ascii_lowercase()
        ),
    )
}

fn receipt_reservations(
    nonce: u64,
    operation_digest: &str,
    batch: &ReceiptBatch<'_>,
) -> Vec<ReceiptReservation> {
    batch
        .targets
        .iter()
        .map(|target| ReceiptReservation {
            schema: "bloom.hyperliquid_session_action_receipt_reservation.v1".into(),
            action: batch.action.into(),
            cloid: target.cloid.clone(),
            nonce,
            item_index: target.item_index,
            request: target.request.clone(),
            operation_digest: operation_digest.into(),
        })
        .collect()
}

fn receipt_matches_reservation(receipt: &Value, reservation: &ReceiptReservation) -> bool {
    receipt.get("action") == Some(&Value::String(reservation.action.clone()))
        && receipt.get("cloid") == Some(&Value::String(reservation.cloid.clone()))
        && receipt.get("nonce") == Some(&Value::from(reservation.nonce))
        && receipt.get("item_index") == Some(&Value::from(reservation.item_index))
        && receipt.get("request") == Some(&reservation.request)
}

fn reserve_session_receipts(
    n: Network,
    w: &str,
    id: &str,
    reservations: &[ReceiptReservation],
) -> Result<bool, DispatchResponse> {
    if reservations.is_empty() {
        return Ok(false);
    }

    let mut finalized = 0;
    for reservation in reservations {
        let receipt_key = session_receipt_key(n, w, id, &reservation.cloid, &reservation.action);
        if let Some(receipt) = load_json::<Value>(receipt_key)? {
            let reservation_key =
                session_receipt_reservation_key(n, w, id, &reservation.cloid, &reservation.action);
            let stored_reservation = load_json::<ReceiptReservation>(reservation_key)?;
            if stored_reservation.as_ref() != Some(reservation)
                || !receipt_matches_reservation(&receipt, reservation)
            {
                return Err(backend(format!(
                    "immutable {} receipt already exists for cloid {}",
                    reservation.action, reservation.cloid
                )));
            }
            finalized += 1;
        }
    }
    if finalized == reservations.len() {
        return Ok(true);
    }
    if finalized != 0 {
        return Err(backend(
            "receipt batch is only partially finalized; refusing to resubmit",
        ));
    }

    for reservation in reservations {
        let key =
            session_receipt_reservation_key(n, w, id, &reservation.cloid, &reservation.action);
        match save_json_new(key.clone(), reservation, false) {
            Ok(()) => {}
            Err(first_error) => match load_json::<ReceiptReservation>(key)? {
                Some(existing) if existing == *reservation => {}
                Some(_) => {
                    return Err(backend(format!(
                        "{} receipt cloid {} is reserved by a different action",
                        reservation.action, reservation.cloid
                    )));
                }
                None => return Err(first_error),
            },
        }
    }
    Ok(false)
}

fn mark_session_receipt_submission(
    n: Network,
    w: &str,
    id: &str,
    reservations: &[ReceiptReservation],
) -> Result<(), DispatchResponse> {
    for reservation in reservations {
        let key = session_receipt_submission_key(n, w, id, &reservation.cloid, &reservation.action);
        match save_json_new(key.clone(), reservation, false) {
            Ok(()) => {}
            Err(first_error) => match load_json::<ReceiptReservation>(key)? {
                Some(_) => {
                    return Err(backend(format!(
                        "{} receipt submission was already attempted for cloid {}; refusing a possible duplicate",
                        reservation.action, reservation.cloid
                    )));
                }
                None => return Err(first_error),
            },
        }
    }
    Ok(())
}

fn save_session_receipts(
    n: Network,
    w: &str,
    id: &str,
    nonce: u64,
    batch: &ReceiptBatch<'_>,
    response: &Value,
) -> Result<(), DispatchResponse> {
    if batch.targets.is_empty() {
        return Ok(());
    }
    let statuses = response
        .pointer("/response/data/statuses")
        .and_then(Value::as_array)
        .ok_or_else(|| backend("successful receipt-producing response is missing statuses"))?;
    if statuses.len() != batch.item_count {
        return Err(backend(format!(
            "receipt-producing response has {} statuses for {} action items",
            statuses.len(),
            batch.item_count
        )));
    }
    for target in batch.targets {
        let mut correlated_response = response.clone();
        let correlated_statuses = correlated_response
            .pointer_mut("/response/data/statuses")
            .expect("statuses path was validated above");
        *correlated_statuses = Value::Array(vec![statuses[target.item_index].clone()]);
        let receipt = json!({
            "schema": "bloom.hyperliquid_session_action_receipt.v1",
            "network": if matches!(n, Network::Mainnet) { "mainnet" } else { "testnet" },
            "wallet": w,
            "session_id": id,
            "action": batch.action,
            "cloid": target.cloid,
            "nonce": nonce,
            "item_index": target.item_index,
            "request": target.request,
            "response": correlated_response,
        });
        let key = session_receipt_key(n, w, id, &target.cloid, batch.action);
        match save_json_new(key.clone(), &receipt, false) {
            Ok(()) => {}
            Err(first_error) => match load_json::<Value>(key)? {
                Some(existing) if existing == receipt => {}
                Some(_) => {
                    return Err(backend(format!(
                        "immutable {} receipt already exists for cloid {}",
                        batch.action, target.cloid
                    )));
                }
                None => return Err(first_error),
            },
        }
    }
    Ok(())
}

pub fn load_session_error(
    n: Network,
    w: &str,
    id: &str,
) -> Result<Option<String>, DispatchResponse> {
    load_json(session_key(n, w, id, "last_error.json"))
}

fn retire_session_key(
    n: Network,
    w: &str,
    id: &str,
    _session: &Session,
) -> Result<(), DispatchResponse> {
    let pending_key = session_key(n, w, id, "pending.json");
    if let Some(mut pending) = load_secret_json::<Pending>(pending_key.clone())? {
        pending.completed = true;
        pending.session.stopped = true;
        save_json(pending_key, &pending, true)?;
    }
    Ok(())
}

fn active_session(n: Network, w: &str, id: &str) -> Result<Session, DispatchResponse> {
    let Some(session) = load_session(n, w, id)? else {
        return Err(petal::error(-1, "session not found"));
    };
    if session.stopped {
        retire_session_key(n, w, id, &session)?;
        return Err(denied("session is stopped"));
    }
    if session.expires_ms <= crate::host::now_ms() {
        retire_session_key(n, w, id, &session)?;
        return Err(denied("session has expired"));
    }
    Ok(session)
}

pub fn cancel_all_session(ctx: &Ctx, n: Network, w: &str, id: &str) -> DispatchResponse {
    let (mut session, signing) = match cleanup_session(n, w, id) {
        Ok(target) => target,
        Err(response) => return response,
    };
    session_cancel_all(ctx, n, w, id, &mut session, signing)
}

pub fn close_all_session(ctx: &Ctx, n: Network, w: &str, id: &str) -> DispatchResponse {
    let (mut session, signing) = match cleanup_session(n, w, id) {
        Ok(target) => target,
        Err(response) => return response,
    };
    session_close_all(ctx, n, w, id, &mut session, signing)
}

/// How a session action is signed.
#[derive(Clone, Copy, Debug, PartialEq)]
enum SessionSigning {
    /// Trading actions: the session's delegated key and nothing else.
    Delegated,
    /// Cleanup on a session this Petal still records as live: the delegated
    /// key, then the owner if the host refuses that key. Bloom's core stop
    /// revokes the key's reusable approval without touching this Petal's
    /// record, so that refusal is the only stop signal the Petal receives.
    DelegatedThenOwner,
    /// Cleanup on a session already stopped or expired: the owner, with a
    /// payload-specific Exact approval.
    Owner,
}

impl SessionSigning {
    /// Whether a delegated signing attempt should be retried as the owner.
    /// Only a host denial qualifies; any other failure is reported as is
    /// rather than turned into an owner approval ceremony.
    fn retry_as_owner(self, delegated: &Result<SignOutcome, String>) -> bool {
        self == Self::DelegatedThenOwner
            && matches!(delegated, Err(error) if {
                // Hosts may append a reason: "denied: <reason>".
                let denied = SdkError::Host(HostStatus::Denied).message();
                *error == denied || error.starts_with(&format!("{denied}: "))
            })
    }
}

/// A cancel/close target. Cleanup must survive a stop: the owner's Exact
/// approval for the cleanup payload is not revoked with the session's
/// reusable one, so a stopped session can never strand open orders.
fn cleanup_session(
    n: Network,
    w: &str,
    id: &str,
) -> Result<(Session, SessionSigning), DispatchResponse> {
    if let Ok(session) = active_session(n, w, id) {
        return Ok((session, SessionSigning::DelegatedThenOwner));
    }
    match load_session(n, w, id) {
        Ok(Some(session)) if session.stopped || session.expires_ms <= crate::host::now_ms() => {
            Ok((session, SessionSigning::Owner))
        }
        // An unloadable or still-live session keeps the original denial.
        _ => Err(petal::error(-1, "session not found")),
    }
}

fn record_session_error(
    n: Network,
    w: &str,
    id: &str,
    s: &mut Session,
    nonce: u64,
    action_kind: &str,
    msg: &str,
) {
    s.last_error = Some(msg.to_owned());
    let _ = save_json(session_key(n, w, id, "session.json"), s, false);
    let _ = save_json(session_key(n, w, id, "last_error.json"), msg, false);
    let _ = append_audit(
        n,
        w,
        id,
        &json!({"time_ms":nonce,"event":"session_action_error","action":action_kind,"error":msg}),
    );
}

#[allow(clippy::too_many_arguments)]
fn session_submit(
    ctx: &Ctx,
    n: Network,
    w: &str,
    id: &str,
    s: &mut Session,
    action: ExchangeAction,
    vault: Option<Address>,
    vault_str: Option<String>,
    expires: Option<u64>,
    explicit_nonce: Option<u64>,
    signing: SessionSigning,
    replay_key: Option<&str>,
) -> DispatchResponse {
    if let Err(e) = action.validate() {
        return invalid(e);
    }
    // `session_policy` refuses every builder-bearing order, so a session order
    // carries no fee: nothing here computes a claim or checks an approval, and
    // the signature below declares no effects.
    if let Err(e) = session_policy(s, &action) {
        return denied(e);
    }
    let operation_digest = match session_operation_digest(&action, vault_str.as_deref(), expires) {
        Ok(digest) => digest,
        Err(e) => return e,
    };
    // A settled operation is answered before any live check, as the owner path
    // does: a retry of an order already on the book must not fail on an `/info`
    // outage, which an agent reading the error may answer by placing the order
    // again.
    let stored_nonce = match explicit_nonce {
        Some(_) => None,
        None => match session_pending_nonce(n, w, id, &operation_digest) {
            Ok(stored) => stored,
            Err(e) => return e,
        },
    };
    if matches!(stored_nonce, Some((_, _, true))) {
        if let Err(e) = clear_cleanup_replay(replay_key) {
            return e;
        }
        return ok_write();
    }
    // A stale deadline is refused before a nonce is reserved for it. A body
    // that already has one is a retry, which the venue settles; an explicit
    // nonce leaves no record, so a retry under it cannot be told from a
    // first attempt, and the venue settles that too. A session stages no
    // ceremony, so what the check saves here is only a round trip.
    if explicit_nonce.is_none()
        && stored_nonce.is_none()
        && let Err(e) = protocol::validate_expires_after(expires, crate::host::now_ms())
    {
        return invalid(e);
    }
    if let Err(e) = verify_live_session_leverage(n, s, &action) {
        return e;
    }
    let (nonce, operation_key, completed) = match (explicit_nonce, stored_nonce) {
        (Some(nonce), _) => (nonce, None, false),
        (None, Some((nonce, key, _))) => (nonce, Some(key), false),
        (None, None) => match session_reserve_nonce(n, w, id, &operation_digest) {
            Ok(x) => x,
            Err(e) => return e,
        },
    };
    // Only the lost-race path above can still report a completed operation.
    if completed {
        if let Err(e) = clear_cleanup_replay(replay_key) {
            return e;
        }
        return ok_write();
    }
    let action_kind = action.kind();
    let receipt_action = receipt_action(&action);
    let receipt_item_count = receipt_item_count(&action);
    let receipt_targets = match receipt_targets(&action) {
        Ok(targets) => targets,
        Err(e) => return e,
    };
    let receipt_batch = receipt_action.map(|action| ReceiptBatch {
        action,
        item_count: receipt_item_count,
        targets: &receipt_targets,
    });
    let receipt_reservations = receipt_batch.as_ref().map_or_else(Vec::new, |batch| {
        receipt_reservations(nonce, &operation_digest, batch)
    });
    match reserve_session_receipts(n, w, id, &receipt_reservations) {
        Ok(true) => {
            if let Some(key) = operation_key
                && let Err(e) = save_pending(&key, nonce, true)
            {
                return e;
            }
            return ok_write();
        }
        Ok(false) => {}
        Err(e) => return e,
    }
    let signing_payload = match protocol::l1_signing_payload(n, &action, nonce, vault, expires) {
        Ok(x) => x,
        Err(e) => return invalid(e),
    };
    let sign = |key_ref_jcs| {
        sign_payload(
            ctx,
            w,
            &signing_payload,
            "hyperliquid.agent_action",
            None,
            key_ref_jcs,
            None,
            ClaimEffects::none(),
        )
    };
    let mut signed = sign(match signing {
        SessionSigning::Owner => None,
        _ => Some(s.key_ref_jcs.clone()),
    });
    if signing.retry_as_owner(&signed) {
        signed = sign(None);
    }
    let sig = match signed {
        Ok(SignOutcome::Signature(x)) => match protocol::SignatureJson::from_raw(&x) {
            Ok(v) => v,
            Err(e) => return backend(e),
        },
        Ok(SignOutcome::ApprovalPending {
            action_id,
            expires_ms,
        }) => {
            if let Some(key) = replay_key
                && let Err(e) = save_json(
                    key.to_owned(),
                    &CleanupReplay {
                        action: action.clone(),
                        expires_ms,
                    },
                    false,
                )
            {
                return e;
            }
            return approval(
                "agent_action",
                &json!({"action_id": action_id, "expires_ms": expires_ms, "session": id}),
            );
        }
        Err(e) => return denied(format!("agent signing denied: {e}")),
    };
    let payload = match protocol::exchange_payload(action, nonce, sig, vault_str, expires) {
        Ok(x) => x,
        Err(e) => return invalid(e),
    };
    if let Err(e) = mark_session_receipt_submission(n, w, id, &receipt_reservations) {
        return e;
    }
    let submitted = http_json(n, "/exchange", payload);
    if submitted.is_ok()
        && let Err(e) = clear_cleanup_replay(replay_key)
    {
        return e;
    }
    match submitted {
        Ok(v) => {
            if let Err(e) = protocol::validate_exchange_response(&v) {
                record_session_error(n, w, id, s, nonce, action_kind, &e);
                return backend(e);
            }
            if let Some(receipt_batch) = receipt_batch
                && let Err(e) = save_session_receipts(n, w, id, nonce, &receipt_batch, &v)
            {
                return e;
            }
            s.last_response = Some(v.clone());
            s.last_error = None;
            if let Err(e) = save_json(session_key(n, w, id, "session.json"), s, false) {
                return e;
            }
            if let Err(e) = save_json(session_key(n, w, id, "last_response.json"), &v, false) {
                return e;
            }
            let _ = crate::host::store_del(&session_key(n, w, id, "last_error.json"));
            let _ = append_audit(
                n,
                w,
                id,
                &json!({"time_ms":nonce,"event":"session_action","action":action_kind,"response":v}),
            );
            if let Some(key) = operation_key
                && let Err(e) = save_pending(&key, nonce, true)
            {
                return e;
            }
            ok_write()
        }
        Err(e) => {
            let msg = format!("{e:?}");
            record_session_error(n, w, id, s, nonce, action_kind, &msg);
            e
        }
    }
}

pub fn session_action_write(
    ctx: &Ctx,
    n: Network,
    w: &str,
    id: &str,
    req: SignSubmit,
) -> DispatchResponse {
    if let Err(error) = validate_session_target(&req) {
        return denied(error);
    }
    let mut s = match active_session(n, w, id) {
        Ok(session) => session,
        Err(response) => return response,
    };
    let vault = match req.vault_address.as_deref() {
        Some(x) => match protocol::parse_address(x) {
            Ok(a) => Some(a),
            Err(e) => return invalid(e),
        },
        None => None,
    };
    session_submit(
        ctx,
        n,
        w,
        id,
        &mut s,
        req.action,
        vault,
        req.vault_address,
        req.expires_after,
        req.nonce,
        SessionSigning::Delegated,
        None,
    )
}

fn validate_session_target(req: &SignSubmit) -> Result<(), String> {
    if req.vault_address.is_some() {
        return Err(
            "delegated sessions cannot target a vault or subaccount; create a session bound to that account instead"
                .into(),
        );
    }
    Ok(())
}
fn append_audit(n: Network, w: &str, id: &str, event: &Value) -> Result<(), DispatchResponse> {
    let mut line = serde_json::to_vec(event).map_err(|e| backend(e.to_string()))?;
    line.push(b'\n');
    let time = event
        .get("time_ms")
        .and_then(Value::as_u64)
        .unwrap_or_else(crate::host::now_ms);
    let digest = hex::encode(sha3::Keccak256::digest(&line));
    let key = session_key(n, w, id, &format!("audit/{time:020}-{digest}.jsonl"));
    match crate::host::store_put_new(&key, &line, false) {
        Ok(()) => Ok(()),
        Err(e) => match load_bytes(&key) {
            Ok(Some(existing)) if existing == line => Ok(()),
            _ => Err(backend(e.message())),
        },
    }
}

pub fn read_audit(n: Network, w: &str, id: &str) -> Result<Vec<u8>, String> {
    let mut out = load_bytes_result(&session_key(n, w, id, "audit.jsonl"))
        .map_err(|e| e.message())?
        .unwrap_or_default();
    if out.len() > MAX_BODY {
        out.clear();
    }
    let prefix = session_key(n, w, id, "audit/");
    let mut keys = crate::host::store_list(&prefix, MAX_BODY).map_err(|e| e.message())?;
    keys.sort();
    for key in keys.iter().skip(keys.len().saturating_sub(1024)) {
        let Some(line) = load_bytes_result(key).map_err(|e| e.message())? else {
            continue;
        };
        if out.len().saturating_add(line.len()) > MAX_BODY {
            break;
        }
        out.extend_from_slice(&line);
    }
    Ok(out)
}
#[allow(clippy::too_many_arguments)]
fn session_agent_submit(
    ctx: &Ctx,
    n: Network,
    w: &str,
    id: &str,
    s: &mut Session,
    action: ExchangeAction,
    signing: SessionSigning,
    replay_key: Option<&str>,
) -> DispatchResponse {
    session_submit(
        ctx, n, w, id, s, action, None, None, None, None, signing, replay_key,
    )
}
fn value_string(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::to_owned)
        .or_else(|| v.as_f64().map(|x| format!("{x}")))
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PerpAsset {
    id: u32,
    /// `None` when the venue's value is not a whole number this Petal can
    /// read: the leg's precision is then the venue's to judge, never checked
    /// against a substitute.
    sz_decimals: Option<u32>,
    /// The asset's own leverage ceiling; `validate` only bounds the
    /// venue-wide `1..=50`. `None` when absent, zero or unreadable, and the
    /// venue then judges the leverage.
    max_leverage: Option<u32>,
}
/// The perp universe of a `meta` response in index order: an order leg's `a`
/// and `updateLeverage`'s `asset` index this list, so every entry keeps its
/// position, and one without a readable name keeps it under `None` rather
/// than shifting every asset after it onto its neighbour's metadata.
fn parse_perp_universe(v: &Value) -> Result<Vec<(Option<String>, PerpAsset)>, String> {
    let Some(universe) = v.get("universe").and_then(Value::as_array) else {
        return Err("Hyperliquid's meta response has no universe array".into());
    };
    Ok(universe
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let field = |key: &str| {
                item.get(key)
                    .and_then(Value::as_u64)
                    .and_then(|value| u32::try_from(value).ok())
            };
            (
                item.get("name").and_then(Value::as_str).map(str::to_owned),
                PerpAsset {
                    id: i as u32,
                    sz_decimals: field("szDecimals"),
                    max_leverage: field("maxLeverage").filter(|ceiling| *ceiling > 0),
                },
            )
        })
        .collect())
}
fn perp_universe(n: Network) -> Result<Vec<(Option<String>, PerpAsset)>, DispatchResponse> {
    parse_perp_universe(&http_json(n, "/info", json!({"type":"meta"}))?).map_err(backend)
}
/// The spot universe of a `spotMeta` response keyed by each pair's `index`
/// field: a spot leg's `a` is `SPOT_ASSET_ID_OFFSET` plus that index, which
/// is not the pair's position in the array (the list has gaps, and most
/// pairs sit at another position). Each entry is the pair's name and its
/// base token's `szDecimals`, `None` when the token is not listed or its
/// value is not a whole number this Petal can read: the venue then judges
/// the leg's precision.
fn parse_spot_universe(
    v: &Value,
) -> Result<std::collections::BTreeMap<u32, (String, Option<u32>)>, String> {
    let tokens = v
        .get("tokens")
        .and_then(Value::as_array)
        .map(|tokens| {
            tokens
                .iter()
                .filter_map(|token| {
                    let index = token.get("index").and_then(Value::as_u64)?;
                    let sz_decimals = token
                        .get("szDecimals")
                        .and_then(Value::as_u64)
                        .and_then(|value| u32::try_from(value).ok());
                    Some((index, sz_decimals))
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        })
        .unwrap_or_default();
    let Some(universe) = v.get("universe").and_then(Value::as_array) else {
        return Err("Hyperliquid's spotMeta response has no universe array".into());
    };
    Ok(universe
        .iter()
        .filter_map(|pair| {
            let name = pair.get("name").and_then(Value::as_str)?;
            let index = pair
                .get("index")
                .and_then(Value::as_u64)
                .and_then(|value| u32::try_from(value).ok())?;
            let base = pair
                .get("tokens")
                .and_then(Value::as_array)
                .and_then(|pair_tokens| pair_tokens.first())
                .and_then(Value::as_u64)?;
            Some((
                index,
                (name.to_owned(), tokens.get(&base).copied().flatten()),
            ))
        })
        .collect())
}
fn spot_universe(
    n: Network,
) -> Result<std::collections::BTreeMap<u32, (String, Option<u32>)>, DispatchResponse> {
    parse_spot_universe(&http_json(n, "/info", json!({"type":"spotMeta"}))?).map_err(backend)
}
fn asset_metadata(
    n: Network,
) -> Result<std::collections::BTreeMap<String, PerpAsset>, DispatchResponse> {
    Ok(perp_universe(n)?
        .into_iter()
        .filter_map(|(name, asset)| Some((name?, asset)))
        .collect())
}

/// Says that the action was not sent, which the transport error cannot say
/// for itself.
fn unverified_asset_metadata(e: DispatchResponse) -> DispatchResponse {
    let cause = cap_check_cause(&e);
    backend(format!(
        "could not read Hyperliquid's asset metadata to check this action against it, so nothing was sent; this is safe to retry: {cause}"
    ))
}

/// Refuses, before any ceremony, an action the venue would reject against
/// its asset metadata: an unknown asset id, a size or price with more
/// decimals than the asset allows, or leverage above the asset's ceiling.
/// Only core perps (`meta`) and spot pairs (`spotMeta`) are checked; a
/// HIP-3 perp or outcome market has its deployer's own metadata, and the
/// venue judges it, as it judges a leg whose `szDecimals` or ceiling this
/// Petal could not read. Runs once per body, before its first send.
fn venue_preflight(n: Network, action: &ExchangeAction) -> Result<(), DispatchResponse> {
    match action {
        ExchangeAction::Order { orders, .. } => {
            let perps = if orders
                .iter()
                .any(|leg| protocol::is_core_perp_asset(leg.asset))
            {
                perp_universe(n).map_err(unverified_asset_metadata)?
            } else {
                Vec::new()
            };
            let spots = if orders.iter().any(|leg| protocol::is_spot_asset(leg.asset)) {
                spot_universe(n).map_err(unverified_asset_metadata)?
            } else {
                std::collections::BTreeMap::new()
            };
            for leg in orders {
                let precision = if protocol::is_core_perp_asset(leg.asset) {
                    let Some((name, asset)) = perps.get(leg.asset as usize) else {
                        return Err(invalid(format!(
                            "asset {} is not in {}/perp_meta.json's universe of {} perps; a spot pair is {} plus its index field in spot_meta.json",
                            leg.asset,
                            n.dir(),
                            perps.len(),
                            protocol::SPOT_ASSET_ID_OFFSET
                        )));
                    };
                    let Some(sz_decimals) = asset.sz_decimals else {
                        continue;
                    };
                    let name = name
                        .clone()
                        .unwrap_or_else(|| format!("asset {}", leg.asset));
                    protocol::AssetPrecision::perp(name, sz_decimals as usize)
                } else if protocol::is_spot_asset(leg.asset) {
                    let index = leg.asset - protocol::SPOT_ASSET_ID_OFFSET;
                    let Some((name, sz_decimals)) = spots.get(&index) else {
                        return Err(invalid(format!(
                            "asset {} is not {} plus the index of any pair in {}/spot_meta.json; the index is each pair's index field, not its position, and {} pairs are listed",
                            leg.asset,
                            protocol::SPOT_ASSET_ID_OFFSET,
                            n.dir(),
                            spots.len()
                        )));
                    };
                    let Some(sz_decimals) = *sz_decimals else {
                        continue;
                    };
                    protocol::AssetPrecision::spot(name.as_str(), sz_decimals as usize)
                } else {
                    continue;
                };
                protocol::check_leg_precision(leg, &precision).map_err(invalid)?;
            }
            Ok(())
        }
        ExchangeAction::UpdateLeverage {
            asset, leverage, ..
        } => {
            if !protocol::is_core_perp_asset(*asset) {
                return Ok(());
            }
            let perps = perp_universe(n).map_err(unverified_asset_metadata)?;
            let Some((name, meta)) = perps.get(*asset as usize) else {
                return Err(invalid(format!(
                    "asset {asset} is not in {}/perp_meta.json's universe of {} perps",
                    n.dir(),
                    perps.len()
                )));
            };
            let Some(ceiling) = meta.max_leverage else {
                return Ok(());
            };
            let name = name.clone().unwrap_or_else(|| format!("asset {asset}"));
            protocol::check_leverage_bound(*leverage, *asset, &name, ceiling).map_err(invalid)
        }
        _ => Ok(()),
    }
}
fn asset_ids(n: Network) -> Result<std::collections::BTreeMap<String, u32>, DispatchResponse> {
    asset_metadata(n).map(|assets| {
        assets
            .into_iter()
            .map(|(name, asset)| (name, asset.id))
            .collect()
    })
}
/// Cleanup may fall back to the owner, whose approval Broker can only display
/// up to 256 fields: 125 cancels or 41 closing orders. Each cleanup write
/// therefore covers at most one such batch; writing it again does the rest.
const CLEANUP_CANCELS: usize = 125;
const CLEANUP_CLOSES: usize = 41;
fn session_cancel_all(
    ctx: &Ctx,
    n: Network,
    w: &str,
    id: &str,
    s: &mut Session,
    signing: SessionSigning,
) -> DispatchResponse {
    let open = match http_json(
        n,
        "/info",
        json!({"type":"openOrders","user":s.owner_address}),
    ) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let ids = match asset_ids(n) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let mut cancels = Vec::new();
    if let Some(items) = open.as_array() {
        for item in items {
            let Some(coin) = item.get("coin").and_then(Value::as_str) else {
                return backend("Hyperliquid returned an open order without a coin");
            };
            let Some(asset) = ids.get(coin) else {
                if s.assets.is_empty() {
                    return denied(
                        "cancel_all cannot safely clean an unrestricted session containing a spot or unknown asset order",
                    );
                }
                continue;
            };
            if !session_allows_asset(s, *asset) {
                continue;
            }
            let Some(oid) = item
                .get("oid")
                .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
            else {
                return backend("Hyperliquid returned an open order without a valid order id");
            };
            cancels.push(json!({"a":asset,"o":oid}));
        }
    }
    if cancels.is_empty() {
        return ok_write();
    }
    cancels.truncate(CLEANUP_CANCELS);
    let action = match serde_json::from_value::<ExchangeAction>(
        json!({"type":"cancel","cancels":cancels}),
    ) {
        Ok(v) => v,
        Err(e) => return invalid(e.to_string()),
    };
    session_agent_submit(ctx, n, w, id, s, action, signing, None)
}
fn close_price(raw: &str, buy: bool, sz_decimals: u32) -> Result<String, String> {
    let x: f64 = raw
        .parse()
        .map_err(|_| format!("invalid market price {raw}"))?;
    if !x.is_finite() || x <= 0.0 {
        return Err("market price must be positive".into());
    };
    let y = if buy {
        x * (1.0 + CLOSE_SLIPPAGE)
    } else {
        x * (1.0 - CLOSE_SLIPPAGE)
    };
    let significant_precision = 4 - y.log10().floor() as i32;
    let precision = significant_precision.min(6_u32.saturating_sub(sz_decimals) as i32);
    let factor = 10_f64.powi(-precision);
    let scaled = y / factor;
    let rounded = if buy { scaled.ceil() } else { scaled.floor() } * factor;
    let mut out = if precision >= 0 {
        format!("{rounded:.precision$}", precision = precision as usize)
    } else {
        format!("{rounded:.0}")
    };
    while out.contains('.') && out.ends_with('0') {
        out.pop();
    }
    if out.ends_with('.') {
        out.pop();
    }
    Ok(out)
}
fn session_close_all(
    ctx: &Ctx,
    n: Network,
    w: &str,
    id: &str,
    s: &mut Session,
    signing: SessionSigning,
) -> DispatchResponse {
    let replay_key = session_key(n, w, id, "close_all_replay.json");
    let pending = match load_json::<CleanupReplay>(replay_key.clone()) {
        Ok(pending) => pending,
        Err(e) => return e,
    };
    if let Some(action) = live_cleanup_replay(pending, crate::host::now_ms()) {
        return session_agent_submit(ctx, n, w, id, s, action, signing, Some(replay_key.as_str()));
    }
    let state = match http_json(
        n,
        "/info",
        json!({"type":"clearinghouseState","user":s.owner_address}),
    ) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let mids = match http_json(n, "/info", json!({"type":"allMids"})) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let assets = match asset_metadata(n) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let mut orders = Vec::new();
    if let Some(items) = state.get("assetPositions").and_then(Value::as_array) {
        for item in items {
            let pos = item.get("position").unwrap_or(item);
            let Some(coin) = pos.get("coin").and_then(Value::as_str) else {
                continue;
            };
            let Some(asset) = assets.get(coin) else {
                continue;
            };
            if !session_allows_asset(s, asset.id) {
                continue;
            }
            let Some(szi) = pos.get("szi").and_then(value_string) else {
                continue;
            };
            let Ok(size): Result<f64, _> = szi.parse() else {
                continue;
            };
            if !size.is_finite() || size == 0.0 {
                continue;
            };
            let buy = size < 0.0;
            let Some(mid) = mids.get(coin).and_then(value_string) else {
                continue;
            };
            let price = match close_price(&mid, buy, asset.sz_decimals.unwrap_or(0)) {
                Ok(v) => v,
                Err(e) => return invalid(e),
            };
            orders.push(protocol::OrderWire {
                asset: asset.id,
                is_buy: buy,
                price,
                size: canonical_abs_decimal(&szi),
                reduce_only: true,
                order_type: protocol::OrderTypeWire {
                    limit: Some(protocol::LimitOrderType {
                        tif: protocol::TimeInForce::Ioc,
                    }),
                    trigger: None,
                },
                cloid: None,
            });
        }
    }
    if orders.is_empty() {
        return ok_write();
    }
    orders.truncate(CLEANUP_CLOSES);
    let action = ExchangeAction::Order {
        orders,
        grouping: protocol::Grouping::Na,
        builder: None,
    };
    session_agent_submit(ctx, n, w, id, s, action, signing, Some(replay_key.as_str()))
}
fn canonical_abs_decimal(raw: &str) -> String {
    let mut value = raw.strip_prefix('-').unwrap_or(raw).to_owned();
    while value.contains('.') && value.ends_with('0') {
        value.pop();
    }
    if value.ends_with('.') {
        value.pop();
    }
    value
}
fn session_allows_asset(session: &Session, asset: u32) -> bool {
    session.assets.is_empty() || session.assets.contains(&asset.to_string())
}
fn session_policy(s: &Session, a: &ExchangeAction) -> Result<(), String> {
    a.validate()?;
    let is_perpetual = protocol::is_core_perp_asset;
    let all_perpetual = match a {
        ExchangeAction::Order { orders, .. } => orders.iter().all(|o| is_perpetual(o.asset)),
        ExchangeAction::Cancel { cancels, .. } => cancels.iter().all(|o| is_perpetual(o.asset)),
        ExchangeAction::CancelByCloid { cancels, .. } => {
            cancels.iter().all(|o| is_perpetual(o.asset))
        }
        ExchangeAction::UpdateLeverage { asset, .. } => is_perpetual(*asset),
        ExchangeAction::ScheduleCancel { .. } => true,
    };
    if !all_perpetual {
        return Err(
            "delegated sessions support only core perpetual asset ids, not spot, HIP-3 or outcome assets"
                .into(),
        );
    }
    if let ExchangeAction::UpdateLeverage { leverage, .. } = a
        && s.max_leverage.is_some_and(|m| *leverage > m)
    {
        return Err("requested leverage exceeds session bound".into());
    }
    if let Some(cap) = &s.max_notional_usd {
        let cap = cap
            .parse::<f64>()
            .map_err(|_| "session max_notional_usd is invalid".to_string())?;
        if !cap.is_finite() || cap <= 0.0 {
            return Err("session max_notional_usd must be positive".into());
        }
        if let ExchangeAction::Order { orders, .. } = a {
            let notional = orders
                .iter()
                .filter(|o| !o.reduce_only)
                .map(|o| {
                    let price = o.price.parse::<f64>().unwrap_or(f64::INFINITY);
                    let size = o.size.parse::<f64>().unwrap_or(f64::INFINITY);
                    price * size
                })
                .sum::<f64>();
            if !notional.is_finite() || notional > cap {
                return Err("requested order notional exceeds session bound".into());
            }
        }
    }
    if !s.assets.is_empty() {
        let allowed = |asset: u32| s.assets.contains(&asset.to_string());
        let all_allowed = match a {
            ExchangeAction::Order { orders, .. } => orders.iter().all(|o| allowed(o.asset)),
            ExchangeAction::Cancel { cancels, .. } => cancels.iter().all(|o| allowed(o.asset)),
            ExchangeAction::CancelByCloid { cancels, .. } => {
                cancels.iter().all(|o| allowed(o.asset))
            }
            ExchangeAction::UpdateLeverage { asset, .. } => allowed(*asset),
            ExchangeAction::ScheduleCancel { .. } => false,
        };
        if !all_allowed {
            return Err("asset is outside the session allow-list".into());
        }
    }
    // Builder fees are owner-signed only. The session order route refuses a
    // builder before it gets here; this is the policy saying the same, so no
    // session action can sign under the fee-bearing class whichever route
    // carried it. `session_key_classes` has the two Bloom reasons.
    if let ExchangeAction::Order {
        builder: Some(_), ..
    } = a
    {
        return Err(
            "session-signed builder fees are not available: no session key carries the \
             fee-bearing class; submit builder-bearing orders through the owner-signed \
             exchange/[wallet]/[index]/builder_order.json route"
                .into(),
        );
    }
    Ok(())
}

/// A session cap is meaningful only if the venue-side setting is bounded before
/// an agent signs an order. Hyperliquid retains leverage independently of the
/// Petal session, so checking only a proposed `updateLeverage` would leave an
/// existing cross-leverage setting usable by later orders.
fn verify_live_session_leverage(
    n: Network,
    session: &Session,
    action: &ExchangeAction,
) -> Result<(), DispatchResponse> {
    let Some(max_leverage) = session.max_leverage else {
        return Ok(());
    };
    let ExchangeAction::Order { orders, .. } = action else {
        return Ok(());
    };
    let required_assets = orders
        .iter()
        .filter(|order| !order.reduce_only)
        .map(|order| order.asset)
        .collect::<std::collections::BTreeSet<_>>();
    if required_assets.is_empty() {
        return Ok(());
    }
    let assets = asset_metadata(n)?;
    let names = assets
        .iter()
        .map(|(name, asset)| (asset.id, name.as_str()))
        .collect::<std::collections::BTreeMap<_, _>>();
    for asset in required_assets {
        let Some(name) = names.get(&asset) else {
            return Err(denied(
                "session order references an unknown perpetual asset",
            ));
        };
        let state = http_json(
            n,
            "/info",
            json!({
                "type": "activeAssetData",
                "user": session.owner_address,
                "coin": name
            }),
        )?;
        let leverage = active_asset_leverage(&state).ok_or_else(|| {
            denied(format!(
                "cannot verify venue leverage for {name}; set venue leverage to the session cap before submitting orders"
            ))
        })?;
        if leverage > max_leverage {
            return Err(denied("venue leverage exceeds session bound"));
        }
    }
    Ok(())
}

fn active_asset_leverage(state: &Value) -> Option<u32> {
    state
        .get("leverage")
        .and_then(|leverage| leverage.get("value"))
        .and_then(value_string)?
        .parse::<u32>()
        .ok()
}

/// The cap Hyperliquid reports in force for this wallet and builder.
///
/// More current than our own approval record, which is only what this Petal
/// last submitted and goes stale the moment another client approves for the
/// same wallet. Not authoritative in the strong sense: the request is proxied
/// by the Machine, which Sealed Approvals already treats as able to lie.
/// Reads the cap Hyperliquid currently has on record.
///
/// The error is deliberately left bare. Two routes check this cap and they
/// owe the caller different things: an approval that fails here submitted
/// nothing and left the existing cap alone, while an order preflight was
/// never changing a cap at all. Each call site adds its own wording, so a
/// failed order can no longer tell an agent that a cap it never touched is
/// unchanged — which invites a pointless re-approval instead of a retry.
fn live_builder_fee_cap(n: Network, account: &str, builder: &str) -> Result<u64, DispatchResponse> {
    http_json(
        n,
        "/info",
        json!({"type": "maxBuilderFee", "user": account, "builder": builder}),
    )?
    .as_u64()
    .ok_or_else(|| backend("Hyperliquid returned a non-numeric maxBuilderFee response"))
}

fn cap_check_cause(e: &DispatchResponse) -> String {
    match e {
        DispatchResponse::Error { code, message } => format!("{message} (code {code})"),
        _ => "unknown error".to_owned(),
    }
}

/// Says that the approval was not attempted, which the underlying transport or
/// status error cannot say for itself.
fn unverified_builder_fee_cap(e: DispatchResponse) -> DispatchResponse {
    let cause = cap_check_cause(&e);
    backend(format!(
        "could not check the builder's currently approved cap with Hyperliquid, so nothing was submitted; the existing cap is unchanged and this is safe to retry: {cause}"
    ))
}

/// Says that an earlier approval on this nonce reached the venue and is not
/// confirmed, so the cap may already have moved. The retry re-enters the same
/// settlement against the live cap, so it stays safe; what this must not say
/// is that nothing was submitted or that the cap is unchanged, which is what
/// `unverified_builder_fee_cap` says of a first attempt.
fn unconfirmed_builder_fee_cap(e: DispatchResponse, builder: &str) -> DispatchResponse {
    let cause = cap_check_cause(&e);
    backend(format!(
        "an earlier approve_builder_fee.json write on this nonce was sent to Hyperliquid and its outcome is unconfirmed; the builder's current cap could not be read, so it may or may not have changed. Nothing new was sent. Retry the same body, which settles against the live cap, or read users/<account>/max_builder_fee/{builder}.json: {cause}"
    ))
}

/// Says that the order was not sent. It must not mention the approved cap
/// being unchanged: an order preflight never changes one, and saying so sends
/// an agent to re-approve when the order is what needs retrying.
fn unverified_builder_order_cap(e: DispatchResponse) -> DispatchResponse {
    let cause = cap_check_cause(&e);
    backend(format!(
        "could not check the builder's approved cap with Hyperliquid, so nothing was sent; this is safe to retry: {cause}"
    ))
}

/// The account's mode as the venue answers it: `disabled` (standard),
/// `unifiedAccount`, `portfolioMargin`, `default` for an account that never
/// set one, `dexAbstraction`, or a value this Petal has not met. `None` is an
/// answer that is not a string at all: a reading this Petal cannot place,
/// so a check that would refuse on it leaves the venue to judge instead,
/// rather than refusing a venue that merely changed its answer's shape,
/// while a resume that would act on it (discarding a sent nonce) treats it
/// as a reading not made.
fn live_account_mode(n: Network, account: &str) -> Result<Option<String>, DispatchResponse> {
    Ok(http_json(
        n,
        "/info",
        json!({"type": "userAbstraction", "user": account}),
    )?
    .as_str()
    .map(str::to_owned))
}

/// Why `action` cannot be sent while the account is in `mode`, if it cannot.
/// Hyperliquid refuses usdSend and usdClassTransfer in unified account mode,
/// the mode every new account starts in, and the refusal would otherwise
/// arrive only after the owner's ceremony.
///
/// The two refusals differ in what they advise. A usdSend needs standard
/// mode, so the caller is told how to switch, and what the switch costs: it
/// splits spot and perp USDC, which can take margin from open perp positions.
/// A usdClassTransfer in unified mode has nothing to move, since the two
/// balances are one; the caller is told that first, and the switch only as
/// the step for an account that must hold them apart.
fn account_mode_refusal(mode: &str, action: &str) -> Option<String> {
    if mode != "unifiedAccount" {
        return None;
    }
    Some(match action {
        "usdClassTransfer" => "this account is in unified account mode, in which spot and perp USDC are one balance, so there is nothing to move between them and Hyperliquid refuses usdClassTransfer; nothing was sent. Orders already draw on the whole balance. Only if this account must hold spot and perp USDC apart, write {\"abstraction\":\"disabled\"} to set_abstraction.json (owner ceremony) to restore standard mode, which splits the balances and can reduce the margin behind open perp positions, then retry".to_owned(),
        _ => format!(
            "this account is in unified account mode, in which Hyperliquid refuses {action}; nothing was sent. Write {{\"abstraction\":\"disabled\"}} to set_abstraction.json (owner ceremony) to restore standard mode, which splits spot and perp USDC and can reduce the margin behind open perp positions, then retry"
        ),
    })
}

/// Says that the write was not sent and that nothing changed.
fn unverified_account_mode(e: DispatchResponse) -> DispatchResponse {
    let cause = cap_check_cause(&e);
    backend(format!(
        "could not check the account's mode with Hyperliquid, so nothing was sent; this is safe to retry: {cause}"
    ))
}

/// Says that an earlier mode change on this nonce reached the venue and is not
/// confirmed, so the mode may already have moved. The retry re-enters the same
/// settlement against the live mode, so it stays safe; what this must not say
/// is that nothing was sent.
fn unconfirmed_account_mode(e: DispatchResponse) -> DispatchResponse {
    let cause = cap_check_cause(&e);
    backend(format!(
        "an earlier set_abstraction.json write with this body was sent to Hyperliquid and its outcome is unconfirmed; the account's current mode could not be read, so it may or may not have changed. Nothing new was sent. Retry the same body, which settles against the live mode, or read users/<account>/abstraction.json: {cause}"
    ))
}

/// The mode check for a transfer that may already be at the venue. Once the
/// nonce carries a sent marker the body reached Hyperliquid and only the venue
/// can say what became of it; the retry has to resend that same nonce, which
/// the venue either settles or refuses as reused. A check that spoke first
/// would be wrong either way: a failed read would say "nothing was sent", and
/// a mode switched since the send would refuse a transfer that may already
/// have moved the funds. So the check runs only before a first send.
fn preflight_account_mode(
    n: Network,
    w: &str,
    pending_nonce_key: Option<&str>,
    action: &str,
) -> Result<(), DispatchResponse> {
    if !awaiting_first_check(pending_nonce_key)? {
        return Ok(());
    }
    ensure_account_mode_allows(n, w, action)
}

/// Refuse a transfer the venue would refuse for the account's mode before the
/// owner is asked to approve it. The account address is only known here once
/// an owner signature has been recovered through this Petal; before that the
/// check cannot run and the venue's own refusal is the first word.
fn ensure_account_mode_allows(n: Network, w: &str, action: &str) -> Result<(), DispatchResponse> {
    let Some(owner) = cached_owner_address(w) else {
        return Ok(());
    };
    let Some(mode) = live_account_mode(n, &owner).map_err(unverified_account_mode)? else {
        return Ok(());
    };
    match account_mode_refusal(&mode, action) {
        Some(reason) => Err(invalid(reason)),
        None => Ok(()),
    }
}

/// Hyperliquid silently rejects a builder-fee order unless the account has
/// already signed a separate `approveBuilderFee` action authorizing at least
/// the requested rate for that builder. Checking this ourselves turns that
/// into a clear, actionable error instead of a venue-side rejection the
/// caller has no way to interpret.
fn ensure_builder_fee_is_approved(
    n: Network,
    account: &str,
    action: &ExchangeAction,
) -> Result<(), DispatchResponse> {
    // callers guard with carries_builder(); this branch is unreachable in practice
    let ExchangeAction::Order {
        builder: Some(builder),
        ..
    } = action
    else {
        return Ok(());
    };
    let approved =
        live_builder_fee_cap(n, account, &builder.address).map_err(unverified_builder_order_cap)?;
    if approved < u64::from(builder.fee_tenths_bps) {
        return Err(invalid(format!(
            "builder {} is not yet approved for a fee of {} tenths of a basis point (currently approved up to {approved}); call approve_builder_fee.json for this builder before placing this order",
            builder.address, builder.fee_tenths_bps
        )));
    }
    Ok(())
}
/// The single wallet identity a session is created under.
///
/// Derivation, pending/session storage and owner signing all use this one
/// value, taken from the `[wallet]` route parameter. It was previously also
/// carried in the request body, which let the two disagree: a key could be
/// derived for one wallet while state was recorded and signing attempted under
/// another, and nothing rejected that until a lower layer refused the signature
/// — after the ceremony and key scope already existed.
///
/// Owner signing validates this as a Broker token, which must begin with a
/// lowercase ASCII letter, so an on-chain address can never sign. Reject that
/// here rather than several layers down as an unqualified permission error.
fn session_wallet_id(w: &str) -> Result<String, String> {
    parse_wallet_id(w)
}

pub fn create_session(ctx: &Ctx, n: Network, w: String, body: &[u8]) -> DispatchResponse {
    let req = match serde_json::from_slice::<NewSession>(body) {
        Ok(x) => x,
        Err(e) => return invalid(format!("invalid new session body: {e}")),
    };
    if let Err(error) = session_wallet_id(&w) {
        return invalid(error);
    }
    let agent_name = match session_preflight(&req) {
        Ok(agent_name) => agent_name,
        Err(error) => return invalid(error),
    };
    let now = crate::host::now_ms();
    let request_digest = hex::encode(sha3::Keccak256::digest(body));
    let pending_key = session_key(n, &w, &req.id, "pending.json");
    let pending = match load_secret_json::<Pending>(pending_key.clone()) {
        Ok(x) => x,
        Err(e) => return e,
    };
    if let Some(existing) = pending.as_ref() {
        if existing.request_digest != request_digest {
            return invalid("session id is already bound to a different request body");
        }
        if existing.completed {
            return ok_write();
        }
        if existing
            .approval_expires_ms
            .is_some_and(|expires_ms| expires_ms <= now)
        {
            return invalid("session approval expired; create a fresh session id");
        }
    }
    let approval_hint = pending.as_ref().and_then(|state| {
        state
            .approval_expires_ms
            .is_some_and(|expires_ms| expires_ms > now)
            .then(|| state.approval_action_id.clone())
            .flatten()
    });
    let had_pending = pending.is_some();
    if let Some(cap) = &req.max_notional_usd {
        let parsed = match cap.parse::<f64>() {
            Ok(x) if x.is_finite() && x > 0.0 => x,
            _ => return invalid("max_notional_usd must be a positive decimal"),
        };
        if parsed > 1_000_000_000.0 {
            return invalid("max_notional_usd is unreasonably large");
        }
    }
    let session_assets = if pending.is_some() || req.assets.is_empty() {
        Vec::new()
    } else {
        let ids = match asset_ids(n) {
            Ok(x) => x,
            Err(e) => return e,
        };
        let mut normalized = Vec::with_capacity(req.assets.len());
        for asset in &req.assets {
            if let Ok(id) = asset.parse::<u32>() {
                if ids.values().any(|known| *known == id) {
                    normalized.push(id.to_string());
                } else {
                    return invalid(format!("unknown perpetual asset {asset}"));
                }
            } else if let Some(id) = ids.get(asset) {
                normalized.push(id.to_string());
            } else {
                return invalid(format!("unknown perpetual asset {asset}"));
            }
        }
        normalized
    };
    let lifetime_ms = req.duration_ms.unwrap_or(3_600_000).min(86_400_000);
    let derived = match request_session_key(n, &w, &req.id, lifetime_ms) {
        Ok(petal::PetalKeyOutcome::Pending {
            operation_id,
            scope_digest,
        }) => {
            return approval(
                "derive_agent_key",
                &json!({
                    "operation_id": operation_id,
                    "scope_digest": scope_digest,
                    "session": req.id
                }),
            );
        }
        Ok(petal::PetalKeyOutcome::Ready {
            operation_id: _,
            scope_digest: _,
            key_ref_jcs,
            addresses,
        }) => {
            let Some(address) = addresses
                .into_iter()
                .find(|address| protocol::parse_address(address).is_ok())
            else {
                return backend("derived KeyRef has no EVM address");
            };
            (key_ref_jcs, address)
        }
        Err(response) => return response,
    };
    let generated_session = Session {
        schema: "bloom.hyperliquid_agent_session.v1".into(),
        network: if matches!(n, Network::Mainnet) {
            "mainnet".into()
        } else {
            "testnet".into()
        },
        wallet: w.clone(),
        // Filled in below by recovering the signer of the `approveAgent`
        // payload. It is deliberately not taken from the request: the session's
        // bounds are read from this address, so a caller-chosen value would let
        // the agent point its own limit checks at an unrelated account. The
        // session is only persisted after recovery succeeds, so no reader ever
        // observes the empty value.
        owner_address: String::new(),
        id: req.id.clone(),
        agent_address: derived.1.clone(),
        key_ref_jcs: derived.0.clone(),
        agent_name,
        created_ms: now,
        expires_ms: now.saturating_add(lifetime_ms),
        max_notional_usd: req.max_notional_usd,
        max_leverage: req.max_leverage,
        assets: session_assets,
        stopped: false,
        last_response: None,
        last_error: None,
    };
    let (mut session, nonce) = match pending {
        Some(p) => {
            if p.session.wallet != w
                || p.session.network
                    != if matches!(n, Network::Mainnet) {
                        "mainnet"
                    } else {
                        "testnet"
                    }
                || p.session.id != req.id
            {
                return invalid("pending session does not match this wallet, network, or id");
            }
            (p.session, p.nonce)
        }
        None => (generated_session, req.nonce.unwrap_or(now)),
    };
    if session.key_ref_jcs != derived.0 || session.agent_address != derived.1 {
        return backend("pending session does not match the Signer-owned KeyRef");
    }
    let agent_address = match protocol::parse_address(&session.agent_address) {
        Ok(address) => address,
        Err(error) => return backend(error),
    };
    let (action, payload) =
        match protocol::approve_agent_payload(n, agent_address, &session.agent_name, nonce) {
            Ok(x) => x,
            Err(e) => return invalid(e),
        };
    if !had_pending
        && let Err(e) = save_json_new(
            pending_key.clone(),
            &Pending {
                session: session.clone(),
                nonce,
                approval_expires_ms: None,
                approval_action_id: None,
                request_digest: request_digest.clone(),
                completed: false,
            },
            true,
        )
    {
        return e;
    };
    let sig = match sign_payload(
        ctx,
        &w,
        &payload,
        "hyperliquid.approve_agent",
        approval_hint,
        None,
        None,
        ClaimEffects::none(),
    ) {
        Ok(SignOutcome::Signature(raw)) => {
            // Bind the session to whoever actually signed. The venue recovers
            // this same address to decide which account the agent is approved
            // for, so it is the account the session's orders will execute on.
            match protocol::recover_signer(&payload.hash, &raw) {
                Ok(address) => {
                    remember_owner_address(&w, &address);
                    session.owner_address = address;
                }
                Err(e) => return backend(e),
            }
            match protocol::SignatureJson::from_raw(&raw) {
                Ok(x) => x,
                Err(e) => return invalid(e),
            }
        }
        Ok(SignOutcome::ApprovalPending {
            action_id,
            expires_ms,
        }) => {
            if let Err(e) = save_json(
                pending_key.clone(),
                &Pending {
                    session: session.clone(),
                    nonce,
                    approval_expires_ms: Some(expires_ms),
                    approval_action_id: Some(action_id.clone()),
                    request_digest: request_digest.clone(),
                    completed: false,
                },
                true,
            ) {
                return e;
            }
            return approval(
                "approve_agent",
                &json!({"action_id":action_id,"expires_ms":expires_ms,"session":session.id}),
            );
        }
        Err(e) => return denied(format!("signing denied: {e}")),
    };
    if let Err(e) = save_json(
        pending_key.clone(),
        &Pending {
            session: session.clone(),
            nonce,
            approval_expires_ms: None,
            approval_action_id: None,
            request_digest: request_digest.clone(),
            completed: false,
        },
        true,
    ) {
        return e;
    }
    match http_json(n, "/exchange", protocol::user_payload(action, nonce, sig)) {
        Ok(v) => {
            if let Err(e) = protocol::validate_exchange_response(&v) {
                return backend(e);
            }
            if let Err(e) = save_json(
                session_key(n, &w, &session.id, "session.json"),
                &session,
                false,
            ) {
                return e;
            }
            if let Err(e) = save_json(
                session_key(n, &w, &session.id, "last_response.json"),
                &v,
                false,
            ) {
                return e;
            }
            if let Err(e) = save_json(
                pending_key,
                &Pending {
                    session: session.clone(),
                    nonce,
                    approval_expires_ms: None,
                    approval_action_id: None,
                    request_digest,
                    completed: true,
                },
                true,
            ) {
                return e;
            }
            ok_write()
        }
        Err(e) => e,
    }
}

pub fn session_children(ctx: &Ctx) -> Result<Vec<petal::RouteChild>, DispatchResponse> {
    let n = network(ctx)?;
    let w = wallet(ctx)?;
    let prefix = state_key(&[
        "sessions",
        if matches!(n, Network::Mainnet) {
            "mainnet"
        } else {
            "testnet"
        },
        &w,
        "",
    ]);
    let keys =
        crate::host::store_list(&prefix, MAX_BODY).map_err(|error| backend(error.message()))?;
    Ok(completed_session_ids(&prefix, keys)
        .into_iter()
        .map(petal::dir)
        .collect())
}
fn completed_session_ids(prefix: &str, keys: Vec<String>) -> Vec<String> {
    keys.into_iter()
        .filter_map(|key| {
            let id = key.strip_prefix(prefix)?.strip_suffix("/session.json")?;
            valid_session_id(id).ok().map(|()| id.to_owned())
        })
        .collect()
}
pub fn wallet_session_children(ctx: &Ctx) -> Result<Vec<petal::RouteChild>, DispatchResponse> {
    let mut out =
        crate::static_list(&[("new.json", false, true), ("last_error.json", false, false)]);
    out.extend(session_children(ctx)?);
    Ok(out)
}

#[cfg(test)]
mod tests {
    /// `session_submit` answers a settled operation before it checks the
    /// live leverage, so a retry of an order that is already on the book is
    /// not refused because `/info` is unreachable. (A session refuses any
    /// builder, so there is no approval to check.) That depends on reading
    /// the stored nonce without reserving one, which is why the lookup is
    /// separate from the reservation.
    #[test]
    fn a_settled_session_operation_is_reported_without_reserving_a_nonce() {
        use super::{Network, PendingNonce, save_json, session_key, session_pending_nonce};
        let (n, w, id, digest) = (Network::Testnet, "main", "s1", "abc123");
        crate::host::test_reset();
        let key = session_key(n, w, id, &format!("operations/{digest}/nonce.json"));
        save_json(
            key.clone(),
            &PendingNonce {
                nonce: 42,
                expires_ms: u64::MAX,
                action_id: None,
                completed: true,
                submitted: Some(true),
            },
            false,
        )
        .unwrap();
        let before = crate::host::store_list("state/", usize::MAX).unwrap();

        assert_eq!(
            session_pending_nonce(n, w, id, digest).unwrap(),
            Some((42, key, true)),
            "a settled operation is reported from its stored record"
        );
        assert_eq!(
            crate::host::store_list("state/", usize::MAX).unwrap(),
            before,
            "reading a settled operation must reserve nothing and write nothing"
        );
    }

    /// The approval record must land before the nonce is marked completed.
    ///
    /// Fails if `commit_builder_fee_approval` ever writes them the other way
    /// round: the completion mark is the write made to fail here, so a
    /// swapped order would fail before the record was written and leave the
    /// generation where it started.
    #[test]
    fn an_approval_record_that_lands_first_keeps_a_retry_honest() {
        use super::{
            BuilderFeeApproval, Network, approve_builder_fee_identity, builder_fee_approval_key,
            commit_builder_fee_approval, load_json, owner_nonce,
        };
        let (n, w, leaf) = (Network::Testnet, "main", "approve_builder_fee.json");
        let builder = "0x0000000000000000000000000000000000000001";
        let body = br#"{"max_fee_tenths_bps":10}"#;
        let approval_key = builder_fee_approval_key(n, w, builder);
        let generation = |key: &str| {
            load_json::<BuilderFeeApproval>(key.to_owned())
                .unwrap()
                .map_or(0, |state| state.generation)
        };
        crate::host::test_reset();

        let identity = approve_builder_fee_identity(body, builder, 0);
        let (nonce, key, completed) = owner_nonce(n, w, leaf, &identity, None).unwrap();
        assert!(!completed, "a first approval has nothing to resume");
        let key = key.expect("a reserved nonce is keyed");

        // The venue accepted; the write marking the nonce completed fails.
        crate::host::test_fail_writes_matching(Some(&key));
        let committed =
            commit_builder_fee_approval(approval_key.clone(), 10, 0, Some(key.clone()), nonce);
        crate::host::test_fail_writes_matching(None);
        assert!(committed.is_err(), "the completion mark was made to fail");
        assert_eq!(
            generation(&approval_key),
            1,
            "the approval record must be written before the completion mark, \
             or a crash between them leaves a completed nonce for a cap the \
             record never recorded"
        );

        // So the retry computes a fresh identity and goes back to the venue.
        let retry = approve_builder_fee_identity(body, builder, 1);
        assert_ne!(identity, retry, "a new generation is a new identity");
        let (_, _, retry_completed) = owner_nonce(n, w, leaf, &retry, None).unwrap();
        assert!(
            !retry_completed,
            "a retry answered as completed would report an approval the venue never took"
        );
    }

    /// Why that order matters, stated as the failure it avoids: a nonce marked
    /// completed while the approval record is missing leaves the generation
    /// where it was, so the retry recomputes the same identity and is answered
    /// with a success for a cap that never landed.
    #[test]
    fn a_completed_nonce_without_its_record_would_answer_a_retry_with_a_cap_that_never_landed() {
        use super::{Network, approve_builder_fee_identity, owner_nonce, save_pending};
        let (n, w, leaf) = (Network::Testnet, "main", "approve_builder_fee.json");
        let builder = "0x0000000000000000000000000000000000000001";
        let body = br#"{"max_fee_tenths_bps":10}"#;
        crate::host::test_reset();

        let identity = approve_builder_fee_identity(body, builder, 0);
        let (nonce, key, _) = owner_nonce(n, w, leaf, &identity, None).unwrap();
        save_pending(&key.expect("a reserved nonce is keyed"), nonce, true).unwrap();

        let (_, _, completed) = owner_nonce(n, w, leaf, &identity, None).unwrap();
        assert!(
            completed,
            "the generation never moved, so this identity still reads its own completed record"
        );
    }

    /// Approve 10, revoke, approve 10 again. The third write is byte-identical
    /// to the first in body and builder, and must still reach the venue: only
    /// the generation keeps it from being answered by the first one's record.
    #[test]
    fn approving_a_cap_again_after_a_revocation_still_reaches_the_venue() {
        use super::{
            BuilderFeeApproval, Network, approve_builder_fee_identity, builder_fee_approval_key,
            commit_builder_fee_approval, load_json, owner_nonce,
        };
        let (n, w, leaf) = (Network::Testnet, "main", "approve_builder_fee.json");
        let builder = "0x0000000000000000000000000000000000000001";
        let approval_key = builder_fee_approval_key(n, w, builder);
        crate::host::test_reset();

        let mut identities = Vec::new();
        for (cap, body) in [
            (10u32, &br#"{"max_fee_tenths_bps":10}"#[..]),
            (0, &br#"{"max_fee_tenths_bps":0}"#[..]),
            (10, &br#"{"max_fee_tenths_bps":10}"#[..]),
        ] {
            let generation = load_json::<BuilderFeeApproval>(approval_key.clone())
                .unwrap()
                .map_or(0, |state| state.generation);
            let identity = approve_builder_fee_identity(body, builder, generation);
            let (nonce, key, completed) = owner_nonce(n, w, leaf, &identity, None).unwrap();
            assert!(
                !completed,
                "a cap of {cap} must reach the venue, not be answered from a record"
            );
            commit_builder_fee_approval(
                approval_key.clone(),
                cap,
                generation,
                Some(key.expect("a reserved nonce is keyed")),
                nonce,
            )
            .unwrap();
            identities.push(identity);
        }
        assert_ne!(
            identities[0], identities[2],
            "the repeat of a cap already held must not reuse the first write's identity"
        );
    }

    /// A caller who reads "revoked" stops expecting the builder to charge, and
    /// every input the corroboration rests on is a store key or a
    /// Machine-proxied read. So a revocation is never answered from stored
    /// state, however well corroborated.
    #[test]
    fn a_revocation_is_never_answered_from_a_stored_record() {
        use super::{BuilderFeeApproval, may_corroborate_from_record};
        let record = |approved_tenths_bps| BuilderFeeApproval {
            approved_tenths_bps,
            generation: 1,
        };
        assert!(
            !may_corroborate_from_record(0, Some(&record(0))),
            "a revocation must reach the venue even when the record agrees"
        );
        // A cap being kept the same still corroborates: a false success there
        // fails closed, because an unapproved builder's orders are refused by
        // the order preflight.
        assert!(may_corroborate_from_record(10, Some(&record(10))));
        // A changed cap is a change, and a first-ever call has nothing to
        // corroborate against.
        assert!(!may_corroborate_from_record(10, Some(&record(20))));
        assert!(!may_corroborate_from_record(10, None));
    }

    /// A caller retrying an approval during an `/info` outage must be able to
    /// tell a failed submission from a failed check, so the error says the
    /// approval was never sent and names the cause.
    /// A stored approval for the requested cap takes the corroboration
    /// shortcut, which reads the live cap. When a nonce was already sent for
    /// this identity, the sent path must answer instead: on a failed read the
    /// shortcut says "nothing was submitted; the existing cap is unchanged",
    /// false on both counts of a nonce the venue may have executed. The route
    /// probes the sent marker under the key the reservation would take, before
    /// reserving anything, so the two keys are pinned equal here.
    #[test]
    fn a_sent_approval_is_settled_before_the_corroboration_shortcut() {
        use super::{
            BuilderFeeApproval, Network, approve_builder_fee_identity,
            may_take_corroboration_shortcut, nonce_was_sent, owner_nonce, owner_nonce_key,
            save_pending,
        };
        let (n, w, leaf) = (Network::Testnet, "main", "approve_builder_fee.json");
        let builder = "0x0000000000000000000000000000000000000001";
        let body = br#"{"max_fee_tenths_bps":10}"#;
        let record = BuilderFeeApproval {
            approved_tenths_bps: 10,
            generation: 1,
        };
        crate::host::test_reset();

        let identity = approve_builder_fee_identity(body, builder, 1);
        let probe = owner_nonce_key(n, w, leaf, &identity);
        let sent = || nonce_was_sent(Some(&probe)).unwrap();
        assert!(!sent(), "nothing reserved, nothing sent");
        assert!(
            may_take_corroboration_shortcut(10, Some(&record), sent()),
            "a matching record with nothing in flight takes the shortcut"
        );

        // The same body goes out on a nonce whose response is lost.
        let (nonce, key, _) = owner_nonce(n, w, leaf, &identity, None).unwrap();
        assert_eq!(
            key.as_deref(),
            Some(probe.as_str()),
            "the probe must read the key the reservation takes"
        );
        save_pending(&probe, nonce, false).unwrap();
        assert!(sent());
        assert!(
            !may_take_corroboration_shortcut(10, Some(&record), sent()),
            "a sent nonce is the settlement path's to answer"
        );
        // The record's own rule is unchanged: a revocation or another cap
        // never takes the shortcut.
        assert!(!may_take_corroboration_shortcut(0, Some(&record), false));
        assert!(!may_take_corroboration_shortcut(20, Some(&record), false));
        assert!(!may_take_corroboration_shortcut(10, None, false));
    }

    #[test]
    fn a_failed_cap_check_says_nothing_was_submitted() {
        use super::unverified_builder_fee_cap;
        let petal::DispatchResponse::Error { code, message } =
            unverified_builder_fee_cap(petal::error(-4, "Hyperliquid API status 503: upstream"))
        else {
            panic!("must stay an error");
        };
        assert_eq!(code, -4);
        assert!(message.contains("nothing was submitted"), "{message}");
        assert!(message.contains("safe to retry"), "{message}");
        // The cause survives, or the operator cannot tell what went wrong.
        assert!(message.contains("status 503"), "{message}");
    }

    /// Once the nonce was sent, the same `/info` failure must not claim the
    /// cap is unchanged or that nothing was submitted: the approval may be in
    /// force, and the retry settles against the live cap.
    #[test]
    fn a_failed_cap_check_after_a_send_does_not_claim_nothing_was_submitted() {
        use super::unconfirmed_builder_fee_cap;
        let builder = "0x9bb7c5d75a745ebdbce3674dc3c1f0659af50c63";
        let petal::DispatchResponse::Error { code, message } = unconfirmed_builder_fee_cap(
            petal::error(-4, "Hyperliquid API status 503: upstream"),
            builder,
        ) else {
            panic!("must stay an error");
        };
        assert_eq!(code, -4);
        assert!(!message.contains("nothing was submitted"), "{message}");
        assert!(!message.contains("unchanged"), "{message}");
        assert!(message.contains("unconfirmed"), "{message}");
        assert!(
            message.contains(&format!("max_builder_fee/{builder}.json")),
            "{message}"
        );
        assert!(message.contains("status 503"), "{message}");
    }

    #[test]
    fn a_changed_default_builder_is_not_mistaken_for_a_repeat_approval() {
        // The same body resolves to builder A, then to builder B when the
        // release default differs: each must get its own approval record.
        let body = br#"{"max_fee_tenths_bps":10}"#;
        let a = "0x00000000000000000000000000000000000000aa";
        let b = "0x00000000000000000000000000000000000000bb";
        let key = |builder, generation| {
            owner_nonce_key(
                Network::Testnet,
                "main",
                "approve_builder_fee.json",
                &approve_builder_fee_identity(body, builder, generation),
            )
        };
        assert_ne!(key(a, 0), key(b, 0));
        // An exact repeat for the same builder still matches its record.
        assert_eq!(key(a, 0), key(a, 0));
        // A later generation for the same builder and body does not, which is
        // what lets a revoked cap be approved again.
        assert_ne!(key(a, 0), key(a, 1));
    }

    use super::*;

    /// What the owner path signs under for an order: its bound's claim effect.
    fn order_claim_effects(action: &ExchangeAction) -> Result<ClaimEffects, String> {
        builder_order_bound(action).map(claim_effects_for_bound)
    }

    const OWNER_ORDER_HELP: &str =
        include_str!("../files/[network]/exchange/[wallet]/[index]/order.json.rs");

    #[test]
    fn owner_order_help_examples_pass_the_request_parser() {
        let examples: Vec<&str> = OWNER_ORDER_HELP
            .split("r#\"")
            .skip(1)
            .map(|rest| rest.split("\"#").next().unwrap())
            .collect();
        assert_eq!(examples.len(), 2);
        for raw in examples {
            let request: SignSubmit = serde_json::from_str(raw).expect(raw);
            request.action.validate().expect(raw);
            request.action.validate_owner_review().expect(raw);
            let ExchangeAction::Order { orders, .. } = &request.action else {
                panic!("help example is not an order: {raw}");
            };
            assert!(orders.iter().all(|order| order.cloid.is_some()), "{raw}");
        }
    }

    fn pending(expires_ms: u64, completed: bool, submitted: Option<bool>) -> PendingNonce {
        PendingNonce {
            nonce: 7,
            expires_ms,
            action_id: Some("a".into()),
            completed,
            submitted,
        }
    }

    #[test]
    fn expired_approval_never_advises_a_fresh_nonce_after_a_send() {
        // Accepted by the venue, response lost: completed stays false.
        // A stale approval write can reset `submitted` to false after the
        // send began; the sent marker still records the send.
        for (submitted, sent) in [(Some(true), false), (None, false), (Some(false), true)] {
            let error =
                resume_pending(&pending(10, false, submitted), "order.json", sent, 10).unwrap_err();
            assert!(error.contains("may have reached Hyperliquid"), "{error}");
            assert!(
                error.contains("fills.json, matched by each order's c"),
                "{error}"
            );
        }
        let error =
            resume_pending(&pending(10, false, Some(false)), "order.json", false, 10).unwrap_err();
        assert!(error.contains("before anything was sent"), "{error}");
    }

    /// v0.1.9 reads only `expires_ms` and advises a fresh nonce once it has
    /// passed. A sent record must never look expired to it.
    #[test]
    fn a_sent_record_never_looks_expired_to_a_released_reader() {
        let record = submitted_record(Some(pending(10, false, Some(false))), 7, false);
        assert_eq!(record.expires_ms, u64::MAX);
        assert_eq!(record.action_id.as_deref(), Some("a"));
        let released: serde_json::Value = serde_json::to_value(&record).unwrap();
        assert!(released["expires_ms"].as_u64().unwrap() > 4_102_444_800_000);
    }

    #[test]
    fn uncertain_transfers_are_not_reconciled_by_order_reads() {
        // A usdSend lands in the destination's perp balance; a class transfer
        // moves between this account's own spot and perp sides.
        for (leaf, read) in [
            ("send_asset.json", "users/<destination>/clearinghouse.json"),
            ("usd_class_transfer.json", "spot_state.json"),
        ] {
            let error =
                resume_pending(&pending(10, false, Some(true)), leaf, true, 10).unwrap_err();
            assert!(error.contains(read), "{error}");
            assert!(!error.contains("fills.json"), "{error}");
        }
    }

    /// A v0.1.9 withdrawal record (no `submitted`, real expiry) that expired
    /// is pointed at the withdrawal record, not at balance or order reads.
    #[test]
    fn an_expired_v019_withdrawal_points_at_its_withdrawal_record() {
        let error =
            resume_pending(&pending(10, false, None), "withdraw.json", true, 10).unwrap_err();
        assert!(error.contains("withdrawals/<nonce>.json"), "{error}");
        assert!(!error.contains("spot_state.json"), "{error}");
    }

    #[test]
    fn live_or_completed_records_reuse_their_nonce() {
        assert_eq!(
            resume_pending(&pending(11, false, Some(true)), "order.json", true, 10),
            Ok(false)
        );
        assert_eq!(
            resume_pending(&pending(0, true, Some(true)), "order.json", true, 10),
            Ok(true)
        );
    }

    #[test]
    fn perp_universe_parses_by_position_and_spot_by_index_field() {
        let meta = json!({"universe": [
            {"name": "SOL", "szDecimals": 2, "maxLeverage": 20},
            {"name": "ETH", "szDecimals": 4, "maxLeverage": 25},
            {"name": "BTC", "szDecimals": 5, "maxLeverage": 40, "onlyIsolated": false}
        ]});
        let perps = parse_perp_universe(&meta).unwrap();
        assert_eq!(perps.len(), 3);
        assert_eq!(perps[2].0.as_deref(), Some("BTC"));
        assert_eq!(
            perps[2].1,
            PerpAsset {
                id: 2,
                sz_decimals: Some(5),
                max_leverage: Some(40)
            }
        );
        // A perp without maxLeverage, or with a ceiling of zero, leaves its
        // leverage to the venue; a value that is not a whole number leaves
        // its precision there too; a nameless entry keeps its position.
        let loose = parse_perp_universe(&json!({"universe": [
            {"name": "X", "szDecimals": 1},
            {"szDecimals": "5", "maxLeverage": 0},
            {"name": "Z", "szDecimals": 2, "maxLeverage": 10}
        ]}))
        .unwrap();
        assert_eq!(loose[0].1.max_leverage, None);
        assert_eq!(loose[1].0, None);
        assert_eq!(
            loose[1].1,
            PerpAsset {
                id: 1,
                sz_decimals: None,
                max_leverage: None
            }
        );
        assert_eq!(loose[2].1.id, 2);
        // A response without a universe is not metadata at all.
        assert!(parse_perp_universe(&json!({})).is_err());
        assert!(parse_spot_universe(&json!({"tokens": []})).is_err());

        // Pairs are keyed by their index field, which the venue's asset id
        // uses; position 1 here is index 2, and index 1 is a gap.
        let spot = json!({
            "tokens": [
                {"name": "USDC", "index": 0, "szDecimals": 8},
                {"name": "PURR", "index": 1, "szDecimals": 0},
                {"name": "HFUN", "index": 3, "szDecimals": 2}
            ],
            "universe": [
                {"name": "PURR/USDC", "tokens": [1, 0], "index": 0},
                {"name": "@2", "tokens": [3, 0], "index": 2}
            ]
        });
        let spots = parse_spot_universe(&spot).unwrap();
        assert_eq!(spots.len(), 2);
        assert_eq!(spots[&0], ("PURR/USDC".to_owned(), Some(0)));
        assert_eq!(spots[&2], ("@2".to_owned(), Some(2)));
        assert!(!spots.contains_key(&1));
        // A pair whose base token is not listed has no precision to check.
        let orphan = parse_spot_universe(&json!({
            "tokens": [],
            "universe": [{"name": "@9", "index": 9, "tokens": [9, 0]}]
        }))
        .unwrap();
        assert_eq!(orphan[&9], ("@9".to_owned(), None));
    }

    #[test]
    fn a_body_is_checked_once_before_its_ceremony() {
        crate::host::test_reset();
        let key = "testnet/w/0/pending/abc".to_owned();
        assert!(awaiting_first_check(None).unwrap());
        assert!(awaiting_first_check(Some(&key)).unwrap());
        let mut record = PendingNonce {
            nonce: 7,
            expires_ms: 1_700_000_300_000,
            action_id: None,
            completed: false,
            submitted: Some(false),
        };
        save_json(key.clone(), &record, false).unwrap();
        assert!(awaiting_first_check(Some(&key)).unwrap());
        // A live ceremony for the body: the owner is approving what was
        // already checked, and the writes collecting the signature pass.
        record.action_id = Some("ceremony".into());
        save_json(key.clone(), &record, false).unwrap();
        assert!(!awaiting_first_check(Some(&key)).unwrap());
        // A nonce that reached the venue is never re-checked either.
        record.action_id = None;
        record.submitted = Some(true);
        save_json(key.clone(), &record, false).unwrap();
        assert!(!awaiting_first_check(Some(&key)).unwrap());
    }

    /// The test context carries no trusted route id, so every write that
    /// gets as far as the signer is refused there, after every check that
    /// precedes a ceremony. That refusal is the marker that a path passed
    /// them all.
    fn assert_reached_signer(response: &DispatchResponse) {
        assert!(
            matches!(response, DispatchResponse::Error { code: -2, message } if message.contains("trusted Petal route id is unavailable")),
            "{response:?}"
        );
    }

    fn test_ctx() -> Ctx {
        struct Route;
        impl petal::RouteIdentity for Route {
            const PATH: &'static str = "test";
            const CANONICAL_PATH: &'static str = "test";
            const PARAMS: &'static [(&'static str, usize)] = &[];
        }
        Ctx::bind::<Route>(petal::RawCtx {
            petal_root: String::new(),
            package_hash: String::new(),
            path: String::new(),
            params: vec![],
            actor: None,
        })
    }

    /// Testnet `meta` and `spotMeta`, captured 2026-12-10 and trimmed. The
    /// spot universe keeps pairs whose `index` differs from their position
    /// (position 4 is `@5`; `@1358` sits at position 8) and the gap at 4.
    fn serve_testnet_metadata() {
        crate::host::test_http_respond(
            r#""type":"meta""#,
            200,
            include_bytes!("../tests/fixtures/hyperliquid-meta.testnet.json"),
        );
        crate::host::test_http_respond(
            r#""type":"spotMeta""#,
            200,
            include_bytes!("../tests/fixtures/hyperliquid-spot-meta.testnet.json"),
        );
    }

    fn resting(asset: u32, price: &str, size: &str) -> protocol::OrderWire {
        protocol::OrderWire {
            asset,
            is_buy: true,
            price: price.into(),
            size: size.into(),
            reduce_only: false,
            order_type: protocol::OrderTypeWire {
                limit: Some(protocol::LimitOrderType {
                    tif: protocol::TimeInForce::Alo,
                }),
                trigger: None,
            },
            cloid: None,
        }
    }

    fn order(legs: Vec<protocol::OrderWire>) -> ExchangeAction {
        ExchangeAction::Order {
            orders: legs,
            grouping: protocol::Grouping::Na,
            builder: None,
        }
    }

    fn refusal(result: Result<(), DispatchResponse>) -> String {
        match result {
            Err(DispatchResponse::Error { message, .. }) => message,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn venue_preflight_checks_legs_against_the_captured_metadata() {
        crate::host::test_reset();
        serve_testnet_metadata();
        let n = Network::Testnet;
        // BTC is perp 3 with szDecimals 5: one price decimal, five size decimals.
        assert_eq!(
            venue_preflight(n, &order(vec![resting(3, "40000.5", "0.00003")])),
            Ok(())
        );
        assert!(
            refusal(venue_preflight(
                n,
                &order(vec![resting(3, "40000", "0.000001")])
            ))
            .contains("size 0.000001 has 6 decimals; BTC (asset 3) allows at most 5")
        );
        assert!(
            refusal(venue_preflight(
                n,
                &order(vec![resting(3, "4800.12", "0.001")])
            ))
            .contains("price 4800.12 has 2 decimals; BTC (asset 3) allows at most 1")
        );
        let unknown = refusal(venue_preflight(n, &order(vec![resting(9999, "1", "1")])));
        assert!(
            unknown.contains("asset 9999 is not in testnet/perp_meta.json's universe of 5 perps"),
            "{unknown}"
        );

        // Spot pairs resolve by their index field, not their position: 10005 is
        // `@5` (szDecimals 1) at position 4, 10007 is `@7` (szDecimals 2) at
        // position 6, and 11358 is `@1358` at position 8.
        assert_eq!(
            venue_preflight(n, &order(vec![resting(10007, "0.5", "1.11")])),
            Ok(())
        );
        assert!(
            refusal(venue_preflight(
                n,
                &order(vec![resting(10005, "0.5", "1.11")])
            ))
            .contains("size 1.11 has 2 decimals; @5 (asset 10005) allows at most 1")
        );
        assert_eq!(
            venue_preflight(n, &order(vec![resting(11358, "0.000001", "1")])),
            Ok(())
        );
        assert!(
            refusal(venue_preflight(
                n,
                &order(vec![resting(11358, "0.0000001", "1")])
            ))
            .contains("@1358 (asset 11358) allows at most 6 (szDecimals 2)")
        );
        let gap = refusal(venue_preflight(n, &order(vec![resting(10004, "1", "1")])));
        assert!(
            gap.contains("asset 10004 is not 10000 plus the index of any pair"),
            "{gap}"
        );
        assert!(gap.contains("not its position"), "{gap}");

        // A perp-only batch reads meta alone; a mixed batch reads both.
        crate::host::test_reset();
        serve_testnet_metadata();
        venue_preflight(n, &order(vec![resting(3, "40000", "0.001")])).unwrap();
        assert_eq!(crate::host::test_http_requests().len(), 1);
        venue_preflight(
            n,
            &order(vec![
                resting(3, "40000", "0.001"),
                resting(10007, "0.5", "1"),
            ]),
        )
        .unwrap();
        assert_eq!(crate::host::test_http_requests().len(), 3);
    }

    #[test]
    fn hip3_and_outcome_legs_are_left_to_the_venue_without_a_reading() {
        crate::host::test_reset();
        // Nothing is served: any reading would fail the preflight.
        let n = Network::Testnet;
        assert_eq!(
            venue_preflight(
                n,
                &order(vec![resting(110_000, "1.23456789", "0.123456789")])
            ),
            Ok(())
        );
        assert_eq!(
            venue_preflight(n, &order(vec![resting(100_000_010, "1", "1")])),
            Ok(())
        );
        assert_eq!(
            venue_preflight(
                n,
                &ExchangeAction::UpdateLeverage {
                    asset: 110_000,
                    is_cross: true,
                    leverage: 50,
                }
            ),
            Ok(())
        );
        assert!(crate::host::test_http_requests().is_empty());
        // Cancels carry no leg or leverage and need no reading either.
        assert_eq!(
            venue_preflight(
                n,
                &ExchangeAction::Cancel {
                    cancels: vec![protocol::CancelWire { asset: 3, oid: 1 }],
                    fast: None,
                }
            ),
            Ok(())
        );
        assert!(crate::host::test_http_requests().is_empty());
    }

    /// Metadata this Petal cannot read leaves that asset to the venue and
    /// leaves every other asset where it is: a nameless entry does not shift
    /// its neighbours, an unreadable szDecimals is not taken for zero, and a
    /// ceiling of zero is not a ceiling.
    #[test]
    fn unreadable_metadata_for_one_asset_leaves_it_and_only_it_to_the_venue() {
        crate::host::test_reset();
        let meta = json!({"universe": [
            {"name": "SOL", "szDecimals": 2, "maxLeverage": 20},
            {"szDecimals": 4, "maxLeverage": 25},
            {"name": "ATOM", "szDecimals": "5", "maxLeverage": 0},
            {"name": "BTC", "szDecimals": 5, "maxLeverage": 40}
        ]});
        crate::host::test_http_respond(r#""type":"meta""#, 200, meta.to_string().as_bytes());
        let n = Network::Testnet;
        // BTC is still asset 3 with five size decimals, not ETH's four.
        assert_eq!(
            venue_preflight(n, &order(vec![resting(3, "40000", "0.00001")])),
            Ok(())
        );
        assert!(
            refusal(venue_preflight(
                n,
                &order(vec![resting(3, "40000", "0.000001")])
            ))
            .contains("BTC (asset 3) allows at most 5")
        );
        // The nameless asset is checked under a stand-in name.
        assert!(
            refusal(venue_preflight(
                n,
                &order(vec![resting(1, "3000", "0.00001")])
            ))
            .contains("asset 1 (asset 1) allows at most 4")
        );
        // ATOM's precision cannot be read, so its leg is the venue's to judge.
        assert_eq!(
            venue_preflight(n, &order(vec![resting(2, "10.123456", "1.123456789")])),
            Ok(())
        );
        // And a ceiling of zero is no ceiling.
        assert_eq!(
            venue_preflight(
                n,
                &ExchangeAction::UpdateLeverage {
                    asset: 2,
                    is_cross: true,
                    leverage: 50,
                }
            ),
            Ok(())
        );
        // A 200 without a universe is unreadable metadata, not an empty one.
        crate::host::test_reset();
        crate::host::test_http_respond(r#""type":"meta""#, 200, b"{}");
        let unreadable = venue_preflight(n, &order(vec![resting(3, "40000", "0.001")]));
        assert!(
            matches!(&unreadable, Err(DispatchResponse::Error { code: -4, message }) if message.contains("could not read Hyperliquid's asset metadata") && message.contains("no universe array")),
            "{unreadable:?}"
        );
    }

    #[test]
    fn venue_preflight_bounds_leverage_by_the_captured_asset() {
        crate::host::test_reset();
        serve_testnet_metadata();
        let n = Network::Testnet;
        let leverage = |leverage| ExchangeAction::UpdateLeverage {
            asset: 3,
            is_cross: true,
            leverage,
        };
        assert_eq!(venue_preflight(n, &leverage(40)), Ok(()));
        assert!(refusal(venue_preflight(n, &leverage(45))).contains(
            "leverage 45 exceeds BTC's maxLeverage of 40 (asset 3, from perp_meta.json)"
        ));
        let unknown = refusal(venue_preflight(
            n,
            &ExchangeAction::UpdateLeverage {
                asset: 9999,
                is_cross: true,
                leverage: 1,
            },
        ));
        assert!(
            unknown.contains("asset 9999 is not in testnet/perp_meta.json's universe"),
            "{unknown}"
        );
    }

    #[test]
    fn unreadable_metadata_refuses_saying_nothing_was_sent() {
        crate::host::test_reset();
        crate::host::test_http_fail(r#""type":"meta""#, "connection reset by peer");
        let result = venue_preflight(Network::Testnet, &order(vec![resting(3, "40000", "0.001")]));
        match result {
            Err(DispatchResponse::Error { code, message }) => {
                assert_eq!(code, -4);
                assert!(
                    message.starts_with("could not read Hyperliquid's asset metadata"),
                    "{message}"
                );
                assert!(
                    message.contains("nothing was sent; this is safe to retry"),
                    "{message}"
                );
                assert!(message.contains("connection reset by peer"), "{message}");
            }
            other => panic!("expected a backend refusal, got {other:?}"),
        }
        // A non-2xx status is unreadable too.
        crate::host::test_reset();
        crate::host::test_http_respond(r#""type":"spotMeta""#, 503, br#"{"error":"busy"}"#);
        let result = venue_preflight(Network::Testnet, &order(vec![resting(10007, "0.5", "1")]));
        assert!(refusal(result).contains("Hyperliquid API status 503"));
    }

    /// The owner write path refuses a leg the metadata rules out before any
    /// signature, and releases the nonce it had reserved, so the store is
    /// exactly as it was.
    #[test]
    fn a_bad_leg_is_refused_before_the_ceremony_and_its_nonce_released() {
        crate::host::test_reset();
        serve_testnet_metadata();
        let before = crate::host::store_list("", MAX_BODY).unwrap();
        let req = SignSubmit {
            action: order(vec![resting(3, "40000", "0.000001")]),
            nonce: None,
            vault_address: None,
            expires_after: None,
        };
        let response = owner_action_write(
            &test_ctx(),
            Network::Testnet,
            "main".into(),
            "order",
            b"{}",
            req,
        );
        assert!(
            matches!(&response, DispatchResponse::Error { code: -3, message } if message.contains("BTC (asset 3) allows at most 5")),
            "{response:?}"
        );
        assert_eq!(crate::host::store_list("", MAX_BODY).unwrap(), before);
    }

    /// Once a ceremony is live for a body, the writes that collect its
    /// signature are not checked again: they make no reading and go straight
    /// to the signer, even with a leg the metadata would refuse and a stale
    /// deadline.
    #[test]
    fn a_live_ceremony_is_collected_without_another_reading() {
        crate::host::test_reset();
        let body = b"{\"live\":true}";
        let key = owner_nonce_key(Network::Testnet, "main", "order", body);
        save_json(
            key,
            &PendingNonce {
                nonce: 1_700_000_000_123,
                expires_ms: u64::MAX,
                action_id: Some("ceremony".into()),
                completed: false,
                submitted: Some(false),
            },
            false,
        )
        .unwrap();
        let req = SignSubmit {
            action: order(vec![resting(3, "40000", "0.000001")]),
            nonce: None,
            vault_address: None,
            expires_after: Some(1),
        };
        let response = owner_action_write(
            &test_ctx(),
            Network::Testnet,
            "main".into(),
            "order",
            body,
            req,
        );
        assert_reached_signer(&response);
        assert!(crate::host::test_http_requests().is_empty());
    }

    const TEST_OWNER: &str = "0x48aa5c2f0a2a7d1e9b3c4d5e6f708192a3b4c512";

    fn btc_builder_order() -> ExchangeAction {
        serde_json::from_value(json!({
            "type": "order",
            "orders": [{"a": 3, "b": true, "p": "40000", "s": "0.001", "r": false, "t": {"limit": {"tif": "Gtc"}}}],
            "grouping": "na",
            "builder": {"b": TEST_OWNER, "f": 10}
        }))
        .unwrap()
    }

    /// The builder-cap precheck runs once per body, before the ceremony, and
    /// not again on the write that collects the signature; that write goes
    /// to the signer, after which the authoritative check on the recovered
    /// address runs (not reachable here: signing is not faked).
    #[test]
    fn the_builder_cap_precheck_runs_once_before_the_ceremony() {
        crate::host::test_reset();
        teach_owner("main");
        serve_testnet_metadata();
        crate::host::test_http_respond(r#""type":"maxBuilderFee""#, 200, b"0");
        let body = b"{\"builder\":true}";
        let request = || SignSubmit {
            action: btc_builder_order(),
            nonce: None,
            vault_address: None,
            expires_after: None,
        };
        let before = crate::host::store_list("", MAX_BODY).unwrap();
        let response = owner_action_write(
            &test_ctx(),
            Network::Testnet,
            "main".into(),
            "builder_order",
            body,
            request(),
        );
        assert!(
            matches!(&response, DispatchResponse::Error { message, .. } if message.contains("not yet approved")),
            "{response:?}"
        );
        assert_eq!(crate::host::store_list("", MAX_BODY).unwrap(), before);
        // With the cap approved the first write passes the precheck and
        // reaches the signer after reading meta and the cap.
        crate::host::test_reset();
        teach_owner("main");
        serve_testnet_metadata();
        crate::host::test_http_respond(r#""type":"maxBuilderFee""#, 200, b"10");
        let response = owner_action_write(
            &test_ctx(),
            Network::Testnet,
            "main".into(),
            "builder_order",
            body,
            request(),
        );
        assert_reached_signer(&response);
        assert_eq!(crate::host::test_http_requests().len(), 2);
        // Collecting a live ceremony's signature reads nothing, even with the
        // cap since revoked: the check after the signature is the venue's
        // and this Petal's last word, not a precheck that cannot release.
        crate::host::test_reset();
        teach_owner("main");
        crate::host::test_http_respond(r#""type":"maxBuilderFee""#, 200, b"0");
        save_json(
            owner_nonce_key(Network::Testnet, "main", "builder_order", body),
            &PendingNonce {
                nonce: 1_700_000_000_123,
                expires_ms: u64::MAX,
                action_id: Some("ceremony".into()),
                completed: false,
                submitted: Some(false),
            },
            false,
        )
        .unwrap();
        let response = owner_action_write(
            &test_ctx(),
            Network::Testnet,
            "main".into(),
            "builder_order",
            body,
            request(),
        );
        assert_reached_signer(&response);
        assert!(crate::host::test_http_requests().is_empty());
    }

    fn teach_owner(w: &str) {
        save_json(owner_address_key(w), &TEST_OWNER, false).unwrap();
    }

    fn serve_account_mode(mode: &str) {
        crate::host::test_http_respond(
            r#""type":"userAbstraction""#,
            200,
            format!("\"{mode}\"").as_bytes(),
        );
    }

    /// With the account known, a withdrawal above `withdrawable` is refused
    /// before its record exists and before any signature; the nonce is
    /// released.
    #[test]
    fn an_oversize_withdrawal_leaves_no_record_behind() {
        crate::host::test_reset();
        teach_owner("main");
        serve_account_mode("disabled");
        crate::host::test_http_respond(
            r#""type":"clearinghouseState""#,
            200,
            br#"{"withdrawable":"169.469759","marginSummary":{}}"#,
        );
        let before = crate::host::store_list("", MAX_BODY).unwrap();
        let body = format!(r#"{{"amount":"99999","destination":"{TEST_OWNER}"}}"#);
        let response = withdraw(
            &test_ctx(),
            Network::Testnet,
            "main".into(),
            body.as_bytes(),
        );
        assert!(
            matches!(&response, DispatchResponse::Error { code: -3, message } if message.contains("amount 99999 USDC exceeds the withdrawable balance of 169.469759 USDC")),
            "{response:?}"
        );
        assert!(
            crate::host::store_list(&withdraw_record_prefix(Network::Testnet, "main"), MAX_BODY)
                .unwrap()
                .is_empty()
        );
        assert_eq!(crate::host::store_list("", MAX_BODY).unwrap(), before);
        let requests = crate::host::test_http_requests();
        assert_eq!(requests.len(), 2);
        assert!(
            requests
                .iter()
                .all(|(_, body)| String::from_utf8_lossy(body).contains(TEST_OWNER))
        );
    }

    /// A withdrawal the balance covers passes the check, writes its record
    /// at approval_pending, and goes to the signer.
    /// The venue reports an empty account as "0.0": a balance of nothing,
    /// which covers no withdrawal, not a value to stand aside from.
    #[test]
    fn an_empty_account_refuses_every_withdrawal_before_the_ceremony() {
        crate::host::test_reset();
        teach_owner("main");
        serve_account_mode("disabled");
        crate::host::test_http_respond(
            r#""type":"clearinghouseState""#,
            200,
            br#"{"withdrawable":"0.0","marginSummary":{}}"#,
        );
        let before = crate::host::store_list("", MAX_BODY).unwrap();
        let body = format!(r#"{{"amount":"2","destination":"{TEST_OWNER}"}}"#);
        let response = withdraw(
            &test_ctx(),
            Network::Testnet,
            "main".into(),
            body.as_bytes(),
        );
        assert!(
            matches!(&response, DispatchResponse::Error { code: -3, message } if message.contains("amount 2 USDC exceeds the withdrawable balance of 0.0 USDC")),
            "{response:?}"
        );
        assert_eq!(crate::host::store_list("", MAX_BODY).unwrap(), before);
    }

    #[test]
    fn a_covered_withdrawal_writes_its_record_and_reaches_the_signer() {
        crate::host::test_reset();
        teach_owner("main");
        serve_account_mode("disabled");
        crate::host::test_http_respond(
            r#""type":"clearinghouseState""#,
            200,
            br#"{"withdrawable":"169.469759"}"#,
        );
        let body = format!(r#"{{"amount":"2","destination":"{TEST_OWNER}"}}"#);
        let response = withdraw(
            &test_ctx(),
            Network::Testnet,
            "main".into(),
            body.as_bytes(),
        );
        assert_reached_signer(&response);
        let records =
            crate::host::store_list(&withdraw_record_prefix(Network::Testnet, "main"), MAX_BODY)
                .unwrap();
        assert_eq!(records.len(), 1);
        let record: WithdrawOperation = load_json(records[0].clone()).unwrap().unwrap();
        assert_eq!(record.status, "approval_pending");
    }

    /// A record written by an attempt that failed before its ceremony does
    /// not outlive the nonce a later refusal releases.
    #[test]
    fn a_refused_retry_takes_its_earlier_record_with_it() {
        crate::host::test_reset();
        let body = format!(r#"{{"amount":"99999","destination":"{TEST_OWNER}"}}"#);
        // First attempt: no address is known, so nothing is read; the record
        // is written and the attempt dies at the signer.
        let response = withdraw(
            &test_ctx(),
            Network::Testnet,
            "main".into(),
            body.as_bytes(),
        );
        assert_reached_signer(&response);
        let prefix = withdraw_record_prefix(Network::Testnet, "main");
        assert_eq!(crate::host::store_list(&prefix, MAX_BODY).unwrap().len(), 1);
        // The owner signs elsewhere meanwhile, and the balance is short.
        teach_owner("main");
        serve_account_mode("disabled");
        crate::host::test_http_respond(
            r#""type":"clearinghouseState""#,
            200,
            br#"{"withdrawable":"169.469759"}"#,
        );
        let response = withdraw(
            &test_ctx(),
            Network::Testnet,
            "main".into(),
            body.as_bytes(),
        );
        assert!(
            matches!(&response, DispatchResponse::Error { code: -3, message } if message.contains("exceeds the withdrawable balance")),
            "{response:?}"
        );
        assert!(
            crate::host::store_list(&prefix, MAX_BODY)
                .unwrap()
                .is_empty()
        );
        let left = crate::host::store_list("", MAX_BODY).unwrap();
        assert_eq!(left, vec![owner_address_key("main")], "{left:?}");
    }

    /// The perp clearinghouse balance is the account's only in standard mode;
    /// a unified or portfolio-margin account, one whose reading this Petal
    /// does not know (`default` included) and one whose answer is not even a
    /// string are all left to the venue, with no balance read. A mode that
    /// cannot be read refuses before anything is sent.
    #[test]
    fn only_a_standard_mode_account_has_its_withdrawable_checked() {
        let unknown_shape = br#"{"abstraction":"disabled"}"#;
        for mode in [
            "\"unifiedAccount\"",
            "\"portfolioMargin\"",
            "\"default\"",
            "\"dexAbstraction\"",
            "\"someFutureMode\"",
            std::str::from_utf8(unknown_shape).unwrap(),
        ] {
            crate::host::test_reset();
            teach_owner("main");
            crate::host::test_http_respond(r#""type":"userAbstraction""#, 200, mode.as_bytes());
            crate::host::test_http_fail(r#""type":"clearinghouseState""#, "must not be read");
            let body = format!(r#"{{"amount":"99999","destination":"{TEST_OWNER}"}}"#);
            let response = withdraw(
                &test_ctx(),
                Network::Testnet,
                "main".into(),
                body.as_bytes(),
            );
            assert_reached_signer(&response);
            let requests = crate::host::test_http_requests();
            assert_eq!(requests.len(), 1, "{mode}: {requests:?}");
            assert!(String::from_utf8_lossy(&requests[0].1).contains("userAbstraction"));
            let records = crate::host::store_list(
                &withdraw_record_prefix(Network::Testnet, "main"),
                MAX_BODY,
            )
            .unwrap();
            assert_eq!(records.len(), 1, "{mode}");
        }
        crate::host::test_reset();
        teach_owner("main");
        crate::host::test_http_fail(r#""type":"userAbstraction""#, "timed out");
        let before = crate::host::store_list("", MAX_BODY).unwrap();
        let body = format!(r#"{{"amount":"2","destination":"{TEST_OWNER}"}}"#);
        let response = withdraw(
            &test_ctx(),
            Network::Testnet,
            "main".into(),
            body.as_bytes(),
        );
        assert!(
            matches!(&response, DispatchResponse::Error { code: -4, message } if message.starts_with("could not check the account's mode") && message.contains("timed out")),
            "{response:?}"
        );
        assert_eq!(crate::host::store_list("", MAX_BODY).unwrap(), before);
    }

    /// Without the account address nothing can be read, so the write goes
    /// to the venue's own check after the ceremony, as the help text says;
    /// an unreadable balance refuses saying nothing was sent.
    #[test]
    fn withdrawable_is_read_only_when_the_account_is_known() {
        crate::host::test_reset();
        let body = format!(r#"{{"amount":"99999","destination":"{TEST_OWNER}"}}"#);
        let response = withdraw(
            &test_ctx(),
            Network::Testnet,
            "main".into(),
            body.as_bytes(),
        );
        assert_reached_signer(&response);
        assert!(crate::host::test_http_requests().is_empty());

        crate::host::test_reset();
        teach_owner("main");
        serve_account_mode("disabled");
        crate::host::test_http_fail(r#""type":"clearinghouseState""#, "timed out");
        let before = crate::host::store_list("", MAX_BODY).unwrap();
        let response = withdraw(
            &test_ctx(),
            Network::Testnet,
            "main".into(),
            body.as_bytes(),
        );
        assert!(
            matches!(&response, DispatchResponse::Error { code: -4, message } if message.starts_with("could not read the account's withdrawable balance") && message.contains("timed out")),
            "{response:?}"
        );
        assert_eq!(crate::host::store_list("", MAX_BODY).unwrap(), before);
    }

    #[test]
    fn withdrawals_above_the_withdrawable_balance_are_refused() {
        let withdrawable_refusal =
            |amount, balance| withdrawable_refusal(amount, balance, TEST_OWNER);
        assert_eq!(withdrawable_refusal(2_000_000, "169.425561"), None);
        assert_eq!(withdrawable_refusal(169_425_561, "169.425561"), None);
        let refusal = withdrawable_refusal(99_999_000_000, "169.425561").unwrap();
        assert!(refusal.contains(TEST_OWNER), "{refusal}");
        assert!(refusal.contains("owner-signed write teaches"), "{refusal}");
        assert!(refusal.contains("amount 99999 USDC exceeds"), "{refusal}");
        assert!(refusal.contains("169.425561 USDC"), "{refusal}");
        assert!(refusal.contains("nothing was sent"), "{refusal}");
        // A value this Petal cannot parse is left to the venue.
        assert_eq!(withdrawable_refusal(1, "lots"), None);
        // An empty account reads "0.0" and covers nothing; nor does a
        // negative reading.
        for empty in ["0.0", "0", "-0.5"] {
            let refusal = withdrawable_refusal(1, empty).unwrap();
            assert!(
                refusal.contains(&format!("balance of {empty} USDC")),
                "{refusal}"
            );
            assert!(refusal.contains("nothing was sent"), "{refusal}");
        }
        // Decimals past the sixth do not change the comparison.
        assert_eq!(withdrawable_refusal(169_469_759, "169.4697599"), None);
        assert!(withdrawable_refusal(169_469_760, "169.4697599").is_some());
    }

    #[test]
    fn usd_send_to_the_zero_address_is_refused_before_any_host_call() {
        let ctx = test_ctx();
        let body = br#"{"amount":"1","destination":"0x0000000000000000000000000000000000000000"}"#;
        let response = usd_send(&ctx, Network::Testnet, "main".into(), body);
        assert!(
            matches!(response, DispatchResponse::Error { code: -3, message } if message.contains("non-zero account address"))
        );
    }

    #[test]
    fn stale_expiry_is_refused_before_the_ceremony() {
        let ctx = test_ctx();
        let req = SignSubmit {
            action: ExchangeAction::Cancel {
                cancels: vec![protocol::CancelWire { asset: 0, oid: 42 }],
                fast: None,
            },
            nonce: None,
            vault_address: None,
            expires_after: Some(1_000),
        };
        let response =
            owner_action_write(&ctx, Network::Testnet, "main".into(), "cancel", b"{}", req);
        assert!(
            matches!(response, DispatchResponse::Error { code: -3, message } if message.contains("expiresAfter 1000 is not after"))
        );
    }

    #[test]
    fn oversized_owner_batch_is_rejected_before_any_host_call() {
        let ctx = test_ctx();
        let req = SignSubmit {
            action: ExchangeAction::Cancel {
                cancels: vec![protocol::CancelWire { asset: 0, oid: 42 }; 126],
                fast: None,
            },
            nonce: None,
            vault_address: None,
            expires_after: None,
        };
        let response =
            owner_action_write(&ctx, Network::Testnet, "main".into(), "cancel", b"{}", req);
        assert!(
            matches!(response, DispatchResponse::Error { code: -3, message } if message.contains("split the batch"))
        );
    }

    /// No session key is scoped to the fee-bearing class, and no session
    /// builder-order route is in the manifest's delegated key scope. Those two
    /// go together: a route listed there whose signing intent no key requests
    /// denies the derivation outright, so listing such a route while leaving
    /// the class out of *some* keys breaks plain session creation.
    /// `session_key_classes` has the full reasoning.
    #[test]
    fn no_session_key_is_scoped_to_the_fee_bearing_class() {
        assert_eq!(session_key_classes(), ["hyperliquid.agent_action"]);
        let manifest = include_str!("../../petal.toml");
        let (_, derive) = manifest.split_once("[[key.derive]]").unwrap();
        let (declared, _) = derive
            .split_once("operation_classes = [")
            .unwrap()
            .1
            .split_once(']')
            .unwrap();
        // A subset of the manifest's classes, or the host refuses the
        // derivation; and the fee-bearing class is in neither.
        for class in session_key_classes() {
            assert!(declared.contains(&format!("\"{class}\"")), "{class}");
        }
        assert!(
            !declared.contains(protocol::BUILDER_ORDER_INTENT),
            "the manifest still declares the fee-bearing class for session keys"
        );
        let (allowed, _) = derive
            .split_once("allowed_routes = [")
            .unwrap()
            .1
            .split_once(']')
            .unwrap();
        assert!(
            !allowed.contains("[session]/builder_order.json"),
            "a session builder-order route is in the delegated key scope; none exists, and \
             listing one denies every plain session"
        );
    }

    fn bounded_session() -> Session {
        Session {
            schema: "bloom.hyperliquid_agent_session.v1".into(),
            network: "testnet".into(),
            wallet: "0x0000000000000000000000000000000000000001".into(),
            owner_address: "0x0000000000000000000000000000000000000001".into(),
            id: "test".into(),
            agent_address: "0x0000000000000000000000000000000000000002".into(),
            key_ref_jcs: br#"{"backend":"fixture"}"#.to_vec(),
            agent_name: "test".into(),
            created_ms: 1,
            expires_ms: u64::MAX,
            max_notional_usd: None,
            max_leverage: Some(3),
            assets: vec!["0".into()],
            stopped: false,
            last_response: None,
            last_error: None,
        }
    }

    #[test]
    fn session_preflight_rejects_agent_names_before_host_calls() {
        assert_eq!(
            validate_agent_name(""),
            Err("agent_name must contain between 1 and 16 characters")
        );
        assert_eq!(
            validate_agent_name("seventeen-letters!"),
            Err("agent_name must contain between 1 and 16 characters")
        );
        assert_eq!(validate_agent_name("bloom-btc10f"), Ok(()));
        assert_eq!(default_agent_name("short"), "bloom-short");
        let generated = default_agent_name("manual-mainnet-integration-1785491512-23341");
        assert_eq!(generated.chars().count(), 16);
        assert!(generated.starts_with("bloom-"));

        let request = NewSession {
            id: "session".into(),
            duration_ms: None,
            agent_name: Some("agent-name-is-far-too-long".into()),
            max_notional_usd: None,
            max_leverage: None,
            assets: Vec::new(),
            nonce: None,
        };
        assert_eq!(
            session_preflight(&request),
            Err("agent_name must contain between 1 and 16 characters".into())
        );
    }

    #[test]
    fn session_key_slots_are_lowercase_broker_tokens_for_timestamped_ids() {
        let first = session_key_slot(
            Network::Mainnet,
            "bloom-eval-codex-20260814T150000Z-0123456789abcdef",
        );
        let second = session_key_slot(
            Network::Mainnet,
            "bloom-eval-codex-20260814t150000z-0123456789abcdef",
        );

        assert_eq!(first.len(), 64);
        assert!(first.starts_with("hyperliquid-"));
        assert!(
            first
                .bytes()
                .all(|byte| { byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-' })
        );
        assert_ne!(first, second);
    }

    #[test]
    fn session_key_slots_differ_across_networks_for_the_same_id() {
        let mainnet = session_key_slot(
            Network::Mainnet,
            "bloom-eval-codex-20260814T150000Z-0123456789abcdef",
        );
        let testnet = session_key_slot(
            Network::Testnet,
            "bloom-eval-codex-20260814T150000Z-0123456789abcdef",
        );

        assert_ne!(mainnet, testnet);
    }

    #[test]
    fn only_a_denied_cleanup_key_falls_back_to_owner_signing() {
        let denied = Err(SdkError::Host(HostStatus::Denied).message());
        let backend = Err(SdkError::Host(HostStatus::Backend).message());
        let pending = Ok(SignOutcome::ApprovalPending {
            action_id: "a".into(),
            expires_ms: 1,
        });
        let reasoned = Err("denied: SELECTOR_MISMATCH: approval revoked".to_owned());
        let lookalike = Err("deniedx".to_owned());
        assert!(SessionSigning::DelegatedThenOwner.retry_as_owner(&denied));
        assert!(SessionSigning::DelegatedThenOwner.retry_as_owner(&reasoned));
        assert!(!SessionSigning::DelegatedThenOwner.retry_as_owner(&lookalike));
        assert!(!SessionSigning::DelegatedThenOwner.retry_as_owner(&backend));
        assert!(!SessionSigning::DelegatedThenOwner.retry_as_owner(&pending));
        // Trading never escalates to the owner, and owner signing has no
        // delegated attempt to retry.
        assert!(!SessionSigning::Delegated.retry_as_owner(&denied));
        assert!(!SessionSigning::Owner.retry_as_owner(&denied));
    }

    #[test]
    fn full_cleanup_batches_fit_one_owner_review() {
        let cancels: ExchangeAction = serde_json::from_value(json!({
            "type": "cancel",
            "cancels": vec![json!({"a": 9999, "o": u64::MAX}); CLEANUP_CANCELS + 1]
        }))
        .unwrap();
        // Same shape session_close_all builds: reduce-only IOC, no client id.
        let closes: ExchangeAction = serde_json::from_value(json!({
            "type": "order",
            "orders": vec![json!({
                "a": 9999, "b": true, "p": "123456.7", "s": "1234.5678", "r": true,
                "t": {"limit": {"tif": "Ioc"}}
            }); CLEANUP_CLOSES + 1],
            "grouping": "na"
        }))
        .unwrap();
        for mut action in [cancels, closes] {
            assert!(action.validate_owner_review().is_err());
            match &mut action {
                ExchangeAction::Cancel { cancels, .. } => {
                    cancels.pop();
                }
                ExchangeAction::Order { orders, .. } => {
                    orders.pop();
                }
                _ => unreachable!(),
            }
            action.validate_owner_review().unwrap();
        }
    }

    #[test]
    fn owner_signed_agent_action_carries_its_use_time_witness() {
        struct Route;
        impl petal::RouteIdentity for Route {
            const PATH: &'static str = "test";
            const CANONICAL_PATH: &'static str = "test";
            const PARAMS: &'static [(&'static str, usize)] = &[];
        }
        let ctx = Ctx::bind::<Route>(petal::RawCtx {
            petal_root: String::new(),
            package_hash: String::new(),
            path: String::new(),
            params: vec![("bloom.route_id".into(), "cancel_all".into())],
            actor: None,
        });
        let action = ExchangeAction::Cancel {
            cancels: vec![protocol::CancelWire { asset: 0, oid: 42 }],
            fast: None,
        };
        let payload =
            protocol::l1_signing_payload(Network::Testnet, &action, 1, None, None).unwrap();
        // Broker refuses any hyperliquid.agent_action without the witness,
        // including the owner fallback that cleans up a stopped session.
        for key_ref_jcs in [None, Some(b"{}".to_vec())] {
            let request = sign_request(
                &ctx,
                "main",
                &payload,
                "hyperliquid.agent_action",
                None,
                key_ref_jcs,
                None,
                ClaimEffects::none(),
            )
            .unwrap();
            assert_eq!(
                request.claim_assurance_evidence,
                Some(payload.review.clone())
            );
        }
    }

    #[test]
    fn close_all_replays_the_pending_order_until_its_approval_expires() {
        let order: ExchangeAction = serde_json::from_value(json!({
            "type": "order",
            "orders": [{
                "a": 0, "b": false, "p": "90250", "s": "0.01", "r": true,
                "t": {"limit": {"tif": "Ioc"}}
            }],
            "grouping": "na"
        }))
        .unwrap();
        let stored = serde_json::to_vec(&CleanupReplay {
            action: order.clone(),
            expires_ms: 2_000,
        })
        .unwrap();
        let pending = || serde_json::from_slice::<CleanupReplay>(&stored).ok();
        // The replayed order signs to the same payload the owner approved.
        let replayed = live_cleanup_replay(pending(), 1_999).unwrap();
        assert_eq!(
            session_operation_digest(&replayed, None, None).unwrap(),
            session_operation_digest(&order, None, None).unwrap()
        );
        assert!(live_cleanup_replay(pending(), 2_000).is_none());
        assert!(live_cleanup_replay(None, 0).is_none());
    }

    #[test]
    fn active_asset_leverage_requires_a_valid_value() {
        assert_eq!(
            active_asset_leverage(&json!({"leverage": {"type": "cross", "value": "20"}})),
            Some(20)
        );
        assert_eq!(
            active_asset_leverage(&json!({"leverage": {"type": "isolated", "value": 5}})),
            Some(5)
        );
        assert_eq!(active_asset_leverage(&json!({})), None);
        assert_eq!(
            active_asset_leverage(&json!({"leverage": {"value": "cross"}})),
            None
        );
    }

    #[test]
    fn usd_send_claim_effects_bind_amount_and_destination() {
        let destination =
            protocol::parse_address("0x00000000000000000000000000000000000000aa").unwrap();
        let effects = ClaimEffects::usd_send(1_250_000, destination);
        assert_eq!(
            effects.declared_debits,
            vec![json!({
                "asset": {"chain": "hyperliquid", "asset": "usdc"},
                "amount": "1250000",
            })]
        );
        assert_eq!(
            effects.declared_destinations,
            vec![json!({
                "chain": "hyperliquid",
                "destination": "0x00000000000000000000000000000000000000aa",
            })]
        );
        assert_eq!(effects.declared_fee, json!({"kind": "none"}));
    }

    fn order_action_with_builder(address: &str, fee_tenths_bps: u32) -> ExchangeAction {
        serde_json::from_value(json!({
            "type": "order",
            "orders": [{
                "a": 0, "b": true, "p": "100", "s": "0.01", "r": false,
                "t": {"limit": {"tif": "Gtc"}}
            }],
            "grouping": "na",
            "builder": {"b": address, "f": fee_tenths_bps}
        }))
        .unwrap()
    }

    #[test]
    fn order_claim_effects_name_the_builder_and_fee_only_when_present() {
        let cancel = ExchangeAction::Cancel {
            cancels: vec![protocol::CancelWire { asset: 0, oid: 42 }],
            fast: None,
        };
        assert_eq!(order_claim_effects(&cancel).unwrap(), ClaimEffects::none());

        let plain_order: ExchangeAction = serde_json::from_value(json!({
            "type": "order",
            "orders": [{
                "a": 0, "b": true, "p": "100", "s": "0.01", "r": false,
                "t": {"limit": {"tif": "Gtc"}}
            }],
            "grouping": "na"
        }))
        .unwrap();
        assert_eq!(
            order_claim_effects(&plain_order).unwrap(),
            ClaimEffects::none()
        );

        // notional = 100 * 0.01 = 1.0 USDC; fee = 1_000_000 micros * 10 / 100_000 = 100 micros
        let builder_order =
            order_action_with_builder("0x0000000000000000000000000000000000000001", 10);
        let effects = order_claim_effects(&builder_order).unwrap();
        assert!(effects.declared_debits.is_empty());
        assert!(effects.declared_destinations.is_empty());
        assert_eq!(
            effects.declared_fee,
            json!({
                "kind": "fee",
                "chain": "hyperliquid",
                "asset": "usdc",
                "amount": "100",
            })
        );
    }

    #[test]
    fn order_claim_effects_fee_includes_reduce_only_legs() {
        let action: ExchangeAction = serde_json::from_value(json!({
            "type": "order",
            "orders": [
                {"a": 0, "b": true, "p": "100", "s": "0.01", "r": false, "t": {"limit": {"tif": "Gtc"}}},
                {"a": 0, "b": true, "p": "200", "s": "0.5", "r": true, "t": {"limit": {"tif": "Gtc"}}},
            ],
            "grouping": "na",
            "builder": {"b": "0x0000000000000000000000000000000000000001", "f": 10}
        }))
        .unwrap();
        // Hyperliquid charges the builder fee on every fill of an order that
        // names a builder, reduce-only legs included, so both legs count:
        // (1 + 100) notional at 1 bp is 10100 micro-USDC. The session
        // max_notional_usd check still excludes reduce-only legs; that is a
        // different bound with a different purpose.
        assert_eq!(
            order_claim_effects(&action).unwrap().declared_fee,
            json!({"kind": "fee", "chain": "hyperliquid", "asset": "usdc", "amount": "10100"})
        );
    }

    #[test]
    fn builder_fee_bound_preserves_sub_micro_fractions_and_refuses_overflow() {
        // f64 erases the fraction and declares 10_000_000 micros instead
        // of rounding the exact positive fraction upward.
        assert_eq!(
            exact_builder_fee_micros("100000.000000000001", "1", 10),
            Ok(10_000_001)
        );
        assert_eq!(exact_builder_fee_micros("0.1", "0.1", 1), Ok(1));
        assert_eq!(exact_builder_fee_micros("100", "0.01", 10), Ok(100));
        assert!(exact_builder_fee_micros("18446744073709551616", "1", 100).is_err());

        let action = builder_order(json!([
            {"a": 0, "b": true, "p": "100000000000000000", "s": "1", "r": false, "t": {"limit": {"tif": "Gtc"}}},
            {"a": 0, "b": true, "p": "100000000000000000", "s": "1", "r": false, "t": {"limit": {"tif": "Gtc"}}}
        ]));
        assert!(
            declared_amount(&action).is_err(),
            "the summed fee must not saturate"
        );
    }

    #[test]
    fn builder_fees_are_accepted_only_on_core_perps() {
        // Broker bounds the same order from its signed bytes and refuses any
        // leg it cannot price in USDC from them. A leg accepted here but
        // refused there would be signed and then denied at the claim, so the
        // two must agree: core perps only.

        // HIP-3 perps (100000 + dex * 10000 + index) are perps, not spot: a
        // buy pays the builder fee, in the dex's collateral asset.
        let hip3_buy = builder_order(json!([
            {"a": 110000, "b": true, "p": "100", "s": "1", "r": false, "t": {"limit": {"tif": "Gtc"}}}
        ]));
        let err = declared_amount(&hip3_buy).unwrap_err();
        assert!(err.contains("HIP-3"), "{err}");

        // Beside a core sell the HIP-3 buy would be charged without being
        // declared, so the whole order is refused rather than part of it.
        let hip3_with_core_sell = builder_order(json!([
            {"a": 110000, "b": true, "p": "100", "s": "1", "r": false, "t": {"limit": {"tif": "Gtc"}}},
            {"a": 0, "b": false, "p": "100", "s": "1", "r": false, "t": {"limit": {"tif": "Alo"}}}
        ]));
        assert!(
            declared_amount(&hip3_with_core_sell)
                .unwrap_err()
                .contains("HIP-3")
        );

        // Outcomes (100000000 + 10 * outcome + side) get their own reason.
        let outcome = builder_order(json!([
            {"a": 100_000_010, "b": false, "p": "0.5", "s": "100", "r": false, "t": {"limit": {"tif": "Alo"}}}
        ]));
        let err = declared_amount(&outcome).unwrap_err();
        assert!(err.contains("outcome market"), "{err}");
        assert!(!err.contains("HIP-3"), "{err}");

        // Spot is refused whichever token quotes the pair, and whichever side
        // the leg takes. Pair 0 is quoted in USDC and pair 207 in USDT0; the
        // quote token is no longer consulted, so both answer the same way,
        // and a buy is refused for the same reason as a sell rather than
        // passing as a leg that pays nothing.
        let usdc_quoted = protocol::SPOT_ASSET_ID_OFFSET;
        let usdt0_quoted = protocol::SPOT_ASSET_ID_OFFSET + 207;
        for (asset, is_buy, tif) in [
            (usdc_quoted, false, "Alo"),
            (usdc_quoted, true, "Gtc"),
            (usdt0_quoted, false, "Alo"),
            (usdt0_quoted, true, "Gtc"),
        ] {
            let action = builder_order(json!([
                {"a": asset, "b": is_buy, "p": "1", "s": "50", "r": false, "t": {"limit": {"tif": tif}}}
            ]));
            let err = declared_amount(&action).unwrap_err();
            assert!(
                err.contains("is a spot pair"),
                "asset {asset} buy={is_buy}: {err}"
            );
        }

        // A spot leg beside an otherwise acceptable core perp still refuses
        // the whole order.
        let spot_with_core_sell = builder_order(json!([
            {"a": usdc_quoted, "b": true, "p": "1", "s": "50", "r": false, "t": {"limit": {"tif": "Gtc"}}},
            {"a": 0, "b": false, "p": "100", "s": "1", "r": false, "t": {"limit": {"tif": "Alo"}}}
        ]));
        assert!(
            declared_amount(&spot_with_core_sell)
                .unwrap_err()
                .contains("is a spot pair")
        );

        // Core perps are declared as before: a post-only sell and a buy,
        // 100 * 1 and 100 * 1 at 1 bp.
        let core_only = builder_order(json!([
            {"a": 0, "b": false, "p": "100", "s": "1", "r": false, "t": {"limit": {"tif": "Alo"}}},
            {"a": 1, "b": true, "p": "100", "s": "1", "r": false, "t": {"limit": {"tif": "Gtc"}}}
        ]));
        assert_eq!(declared_amount(&core_only).unwrap(), "20000");
        // The advisory shows the bound the declared fee was computed from.
        let bound = builder_order_bound(&core_only).unwrap();
        assert_eq!(bound.map(|(_, fee_micros)| fee_micros), Some(20_000));
        let advisory = String::from_utf8(builder_order_advisory_for(bound).unwrap()).unwrap();
        assert!(advisory.contains("0.02 USDC"), "{advisory}");
        assert!(advisory.contains("across all legs"), "{advisory}");
        assert!(!advisory.contains("spot"), "{advisory}");
    }

    fn builder_order(legs: Value) -> ExchangeAction {
        serde_json::from_value(json!({
            "type": "order",
            "orders": legs,
            "grouping": "na",
            "builder": {"b": "0x0000000000000000000000000000000000000001", "f": 10}
        }))
        .unwrap()
    }

    fn declared_amount(action: &ExchangeAction) -> Result<Value, String> {
        order_claim_effects(action).map(|effects| effects.declared_fee["amount"].clone())
    }

    #[test]
    fn a_builder_bearing_sell_must_be_post_only() {
        // A GTC or IOC sell at limit 100 crosses into bids at 200 and fills
        // at 200: the venue charges 200 * 1 bp = 20000 micro-USDC, above any
        // bound the request or a pre-signing mid could give. It is refused.
        for tif in ["Gtc", "Ioc"] {
            let action = builder_order(json!([
                {"a": 0, "b": false, "p": "100", "s": "1", "r": false, "t": {"limit": {"tif": tif}}}
            ]));
            let err = declared_amount(&action).unwrap_err();
            assert!(err.contains("post-only"), "{err}");
        }
        // Post-only, the same sell can only rest and fill at exactly 100,
        // however far bids later rise: 100 * 1 bp = 10000 micro-USDC.
        let post_only = builder_order(json!([
            {"a": 0, "b": false, "p": "100", "s": "1", "r": false, "t": {"limit": {"tif": "Alo"}}}
        ]));
        assert_eq!(declared_amount(&post_only).unwrap(), "10000");
        // Buys keep any time in force: they fill at or below their limit.
        let ioc_buy = builder_order(json!([
            {"a": 0, "b": true, "p": "100", "s": "1", "r": false, "t": {"limit": {"tif": "Ioc"}}}
        ]));
        assert_eq!(declared_amount(&ioc_buy).unwrap(), "10000");
    }

    #[test]
    fn a_builder_bearing_trigger_order_is_refused() {
        // A take-profit with limit 190000 and trigger 200000 fills at the
        // market once triggered; its limit does not bound the fee the venue
        // would charge on such a fill, so the request is refused.
        for (is_buy, is_market) in [(false, false), (false, true), (true, false)] {
            let action: ExchangeAction = serde_json::from_value(json!({
                "type": "order",
                "orders": [{
                    "a": 0, "b": is_buy, "p": "190000", "s": "1", "r": false,
                    "t": {"trigger": {"isMarket": is_market, "triggerPx": "200000", "tpsl": "tp"}}
                }],
                "grouping": "na",
                "builder": {"b": "0x0000000000000000000000000000000000000001", "f": 10}
            }))
            .unwrap();
            let err = order_claim_effects(&action).unwrap_err();
            assert!(err.contains("trigger order cannot be bounded"), "{err}");
        }
        // The same order without a builder declares no fee and is not the
        // fee bound's concern.
        let plain: ExchangeAction = serde_json::from_value(json!({
            "type": "order",
            "orders": [{
                "a": 0, "b": false, "p": "190000", "s": "1", "r": false,
                "t": {"trigger": {"isMarket": false, "triggerPx": "200000", "tpsl": "tp"}}
            }],
            "grouping": "na"
        }))
        .unwrap();
        assert_eq!(order_claim_effects(&plain).unwrap(), ClaimEffects::none());
    }

    /// The approval is a standing grant, so it is bounded by the most any
    /// order this Petal can place could charge: the perp ceiling. The venue's
    /// higher spot ceiling is unreachable from here, since every spot leg is
    /// refused before it is signed.
    #[test]
    fn a_builder_fee_approval_is_capped_at_the_perp_ceiling() {
        struct Route;
        impl petal::RouteIdentity for Route {
            const PATH: &'static str = "test";
            const CANONICAL_PATH: &'static str = "test";
            const PARAMS: &'static [(&'static str, usize)] = &[];
        }
        crate::host::test_reset();
        let ctx = Ctx::bind::<Route>(petal::RawCtx {
            petal_root: String::new(),
            package_hash: String::new(),
            path: String::new(),
            params: vec![],
            actor: None,
        });
        let builder = "0x0000000000000000000000000000000000000001";
        let approve = |cap: u32| {
            approve_builder_fee(
                &ctx,
                Network::Testnet,
                "main".to_owned(),
                format!(r#"{{"builder":"{builder}","max_fee_tenths_bps":{cap}}}"#).as_bytes(),
            )
        };
        let petal::DispatchResponse::Error { code, message } =
            approve(protocol::MAX_PERP_BUILDER_FEE_TENTHS_BPS + 1)
        else {
            panic!("a cap above the perp ceiling must be refused");
        };
        assert_eq!(code, -3);
        assert!(message.contains("0..=100"), "{message}");
        assert!(!message.contains("spot"), "{message}");
        // The old bound, the venue's spot ceiling of 1%, is refused outright.
        assert!(matches!(
            approve(1_000),
            petal::DispatchResponse::Error { .. }
        ));
        // The perp ceiling itself passes the cap check and reaches the nonce
        // reservation, the first store write; every write is made to fail so
        // the call stops there, short of signing, and the error is the
        // store's rather than the cap's.
        crate::host::test_fail_writes_matching(Some(""));
        let petal::DispatchResponse::Error { message, .. } =
            approve(protocol::MAX_PERP_BUILDER_FEE_TENTHS_BPS)
        else {
            panic!("the injected write failure must surface");
        };
        crate::host::test_fail_writes_matching(None);
        assert!(!message.contains("max_fee_tenths_bps must be"), "{message}");
        assert!(message.contains("injected write failure"), "{message}");
    }

    #[test]
    fn builder_advisories_name_the_recipient_and_the_rate() {
        let builder = "0x0000000000000000000000000000000000000001";
        let approval = String::from_utf8(builder_fee_approval_advisory(
            Network::Testnet,
            builder,
            10,
            "explicit in this request",
        ))
        .unwrap();
        assert!(approval.contains(builder));
        assert!(approval.contains("0.01%"));
        assert!(approval.contains("10 tenths of a basis point"));
        assert!(approval.contains("explicit in this request"));
        assert!(!approval.contains("spot"), "{approval}");
        let revoke = String::from_utf8(builder_fee_approval_advisory(
            Network::Testnet,
            builder,
            0,
            "x",
        ))
        .unwrap();
        assert!(revoke.contains("revokes"));

        let order = String::from_utf8(builder_order_advisory(builder, 10, 10100)).unwrap();
        assert!(order.contains(builder));
        assert!(order.contains("0.01%"));
        assert!(order.contains("0.0101 USDC"));
    }

    #[test]
    fn withdrawal_claim_effects_bind_gross_debit_and_arbitrum_destination() {
        let destination =
            protocol::parse_address("0x00000000000000000000000000000000000000aa").unwrap();
        let effects = ClaimEffects::withdraw(5_000_000, destination);
        assert_eq!(
            effects.declared_debits,
            vec![json!({
                "asset": {"chain": "hyperliquid", "asset": "usdc"},
                "amount": "5000000",
            })]
        );
        assert_eq!(
            effects.declared_destinations,
            vec![json!({
                "chain": "arbitrum",
                "destination": "0x00000000000000000000000000000000000000aa",
            })]
        );
        // The Broker catalogues petal operation classes with a none fee asset,
        // so the claim must not declare a fee; the venue fee is disclosed in
        // the advisory and the operation record instead.
        assert_eq!(effects.declared_fee, json!({"kind": "none"}));
    }

    #[test]
    fn withdraw_request_rejects_zero_destination_and_fee_consumed_amounts() {
        let ok = Withdraw {
            destination: "0x00000000000000000000000000000000000000aa".into(),
            amount: "5".into(),
            nonce: None,
        };
        assert_eq!(validate_withdraw_request(&ok).unwrap().0, 5_000_000);

        let zero = Withdraw {
            destination: "0x0000000000000000000000000000000000000000".into(),
            amount: "5".into(),
            nonce: None,
        };
        assert_eq!(
            validate_withdraw_request(&zero).unwrap_err(),
            invalid("destination must be a non-zero external chain address")
        );

        for amount in ["1", "0.5", "1.000000"] {
            let consumed = Withdraw {
                destination: "0x00000000000000000000000000000000000000aa".into(),
                amount: amount.into(),
                nonce: None,
            };
            let error = validate_withdraw_request(&consumed).unwrap_err();
            assert!(
                format!("{error:?}").contains("exceed the venue withdrawal fee"),
                "{amount} must be rejected as fee-consumed"
            );
        }
    }

    #[test]
    fn withdraw_body_rejects_unknown_fields_and_malformed_shapes() {
        // A vault or session selector is not part of an owner withdrawal.
        assert!(serde_json::from_slice::<Withdraw>(
            br#"{"destination":"0x00000000000000000000000000000000000000aa","amount":"5","vault_address":"0x0000000000000000000000000000000000000001"}"#
        )
        .is_err());
        assert!(serde_json::from_slice::<Withdraw>(
            br#"{"destination":"0x00000000000000000000000000000000000000aa","amount":"5","key_ref":{}}"#
        )
        .is_err());
        assert!(serde_json::from_slice::<Withdraw>(br#"{"amount":"5"}"#).is_err());
        assert!(
            serde_json::from_slice::<Withdraw>(
                br#"{"destination":"0x00000000000000000000000000000000000000aa","amount":"0","nonce":null}"#
            )
            .is_err()
                || validate_withdraw_request(&serde_json::from_slice::<Withdraw>(
                    br#"{"destination":"0x00000000000000000000000000000000000000aa","amount":"0","nonce":null}"#
                )
                .unwrap())
                .is_err()
        );
    }

    #[test]
    fn micros_decimal_formats_canonically() {
        assert_eq!(micros_decimal(1_000_000), "1");
        assert_eq!(micros_decimal(4_000_000), "4");
        assert_eq!(micros_decimal(1_250_000), "1.25");
        assert_eq!(micros_decimal(1), "0.000001");
    }

    #[test]
    fn withdraw_advisory_discloses_fee_net_and_non_settlement() {
        let destination =
            protocol::parse_address("0x00000000000000000000000000000000000000aa").unwrap();
        let advisory = String::from_utf8(withdraw_advisory(5_000_000, destination)).unwrap();
        assert!(advisory.contains("Withdraws 5 USDC"));
        assert!(advisory.contains("0x00000000000000000000000000000000000000aa"));
        assert!(advisory.contains("Arbitrum"));
        assert!(advisory.contains("Venue fee: 1 USDC"));
        assert!(advisory.contains("Expected net receipt: 4 USDC"));
        assert!(advisory.contains("not settlement proof"));
    }

    #[test]
    fn withdrawal_is_outside_the_delegated_session_scope() {
        // The derived-key scope is declared by route pattern in petal.toml;
        // no owner-only exchange route, withdrawals included, may enter it.
        let manifest = include_str!("../../petal.toml");
        let (_, derive) = manifest.split_once("[[key.derive]]").unwrap();
        let (_, routes) = derive.split_once("allowed_routes = [").unwrap();
        let (routes, _) = routes.split_once("\n]").unwrap();
        let routes = routes
            .split(',')
            .map(|route| route.trim().trim_matches('"'))
            .filter(|route| !route.is_empty())
            .collect::<Vec<_>>();
        assert!(!routes.is_empty());
        for route in routes {
            assert!(
                route.starts_with("[network]/agent_sessions/[wallet]/[index]/[session]/"),
                "{route}"
            );
            assert!(!route.contains("withdraw"), "{route}");
        }
    }

    #[test]
    fn withdraw_nonce_and_record_keys_are_isolated() {
        let wallet = "0x0000000000000000000000000000000000000001";
        let body = br#"{"destination":"0x00000000000000000000000000000000000000aa","amount":"5"}"#;
        assert_ne!(
            owner_nonce_key(Network::Mainnet, wallet, "withdraw.json", body),
            owner_nonce_key(Network::Mainnet, wallet, "send_asset.json", body)
        );
        assert_ne!(
            owner_nonce_key(Network::Mainnet, wallet, "withdraw.json", body),
            owner_nonce_key(Network::Testnet, wallet, "withdraw.json", body)
        );
        assert_eq!(
            withdraw_operation_key(Network::Mainnet, wallet, 42),
            "state/exchange/mainnet/0x0000000000000000000000000000000000000001/withdraw/42.json"
        );
        assert_eq!(
            withdraw_submitted_key(Network::Testnet, wallet, 42),
            "state/exchange/testnet/0x0000000000000000000000000000000000000001/withdraw/42.submitted.json"
        );
    }

    fn withdraw_intent(destination: &str, amount: &str, nonce: u64) -> WithdrawOperation {
        let dest = protocol::parse_address(destination).unwrap();
        let (action, payload) =
            protocol::withdraw_payload(Network::Mainnet, dest, amount, nonce).unwrap();
        WithdrawOperation {
            schema: "bloom.hyperliquid_withdraw.v1".into(),
            network: "mainnet".into(),
            wallet: "wallet".into(),
            destination: format!("{dest:#x}"),
            amount: amount.into(),
            amount_micros: "5000000".into(),
            fee_micros: "1000000".into(),
            nonce,
            action,
            payload_hash: hex::encode(payload.hash),
            status: "approval_pending".into(),
            response: None,
            updated_ms: 1,
        }
    }

    fn stored_like(intent: &WithdrawOperation, status: &str) -> WithdrawOperation {
        let mut stored = intent.clone();
        stored.status = status.into();
        stored
    }

    #[test]
    fn withdraw_resume_decision_table_covers_marker_and_status_combinations() {
        let intent = withdraw_intent("0x00000000000000000000000000000000000000aa", "5", 42);
        for marker in [false, true] {
            // No record: proceed (a marker without a submitted/accepted record
            // can only come from an attempt that died before its POST).
            assert_eq!(
                withdraw_resume(&intent, None, marker),
                Ok(WithdrawResume::Proceed {
                    stale_marker: marker,
                    record: None,
                })
            );
            // Terminal and uncertain states are decided regardless of marker.
            assert_eq!(
                withdraw_resume(&intent, Some(stored_like(&intent, "accepted")), marker),
                Ok(WithdrawResume::Completed)
            );
            assert_eq!(
                withdraw_resume(&intent, Some(stored_like(&intent, "submitted")), marker),
                Err(WithdrawRefusal::Uncertain)
            );
            // Pre-submission states proceed; the marker is stale exactly when
            // it exists.
            for status in ["approval_pending", "rejected"] {
                assert_eq!(
                    withdraw_resume(&intent, Some(stored_like(&intent, status)), marker),
                    Ok(WithdrawResume::Proceed {
                        stale_marker: marker,
                        record: Some(Box::new(stored_like(&intent, status))),
                    })
                );
            }
            // A corrupted status refuses instead of guessing.
            assert!(matches!(
                withdraw_resume(&intent, Some(stored_like(&intent, "weird")), marker),
                Err(WithdrawRefusal::Unrecognized(_))
            ));
        }
    }

    #[test]
    fn withdraw_resume_rejects_nonce_reuse_across_different_intents() {
        // A stored record for destination ..aa must never answer, sign, or
        // complete a request for destination ..bb at the same nonce — no
        // matter which status the old record carries.
        let intent = withdraw_intent("0x00000000000000000000000000000000000000bb", "5", 42);
        for status in ["approval_pending", "submitted", "accepted", "rejected"] {
            let stored = withdraw_intent("0x00000000000000000000000000000000000000aa", "5", 42);
            let mut stored = stored_like(&stored, status);
            // Exercise both identity fields independently.
            if status == "accepted" {
                stored.payload_hash = "0".repeat(64);
            }
            assert_eq!(
                withdraw_resume(&intent, Some(stored), false),
                Err(WithdrawRefusal::IdentityMismatch)
            );
        }
        // Same intent is never a mismatch (covered by the table test) — and a
        // changed amount is a different intent, not a retry.
        let other_amount = withdraw_intent("0x00000000000000000000000000000000000000bb", "6", 42);
        let stored = stored_like(&other_amount, "accepted");
        let intent = withdraw_intent("0x00000000000000000000000000000000000000bb", "5", 42);
        assert_eq!(
            withdraw_resume(&intent, Some(stored), true),
            Err(WithdrawRefusal::IdentityMismatch)
        );
    }

    #[test]
    fn withdraw_record_names_filter_markers_and_sort_numerically() {
        let prefix = "state/exchange/mainnet/w/withdraw";
        let keys = [
            format!("{prefix}/42.json"),
            format!("{prefix}/7.submitted.json"),
            format!("{prefix}/7.json"),
            format!("{prefix}/100.json"),
            format!("{prefix}/junk.json"),
            format!("{prefix}/nested/9.json"),
            format!("{prefix}/1042.json"),
        ];
        assert_eq!(
            withdraw_record_names(prefix, &keys),
            vec![
                "7.json".to_string(),
                "42.json".to_string(),
                "100.json".to_string(),
                "1042.json".to_string(),
            ]
        );
    }

    #[test]
    fn a_discarded_record_gives_the_same_body_a_fresh_nonce() {
        // A completed record the venue contradicts (the mode or cap it claims
        // is not in force) is forgotten with its sent marker, so the same
        // body reserves a new nonce instead of reporting a stale success.
        let (n, w, leaf) = (Network::Testnet, "main", "set_abstraction.json");
        let body = br#"{"abstraction":"disabled"}"#;
        crate::host::test_reset();

        let (first, key, completed) = owner_nonce(n, w, leaf, body, None).unwrap();
        assert!(!completed);
        let key = key.expect("a reserved nonce is keyed");
        save_pending(&key, first, true).unwrap();
        assert!(nonce_was_sent(Some(&key)).unwrap());
        let (_, _, completed) = owner_nonce(n, w, leaf, body, None).unwrap();
        assert!(completed, "the record alone still reads completed");

        discard_pending(&key).unwrap();
        assert!(!nonce_was_sent(Some(&key)).unwrap());
        let (second, _, completed) = owner_nonce(n, w, leaf, body, None).unwrap();
        assert!(!completed, "a fresh record has nothing to resume");
        assert_ne!(
            first, second,
            "the old nonce stays reserved; a fresh one is taken"
        );
        // Discarding what is already gone is not an error.
        discard_pending(&key).unwrap();
    }

    /// An explicit nonce used to bypass the record entirely, so its retry
    /// found no sent marker and re-ran every pre-send check against a send
    /// that may have landed. It is now recorded like a reserved nonce.
    #[test]
    fn an_explicit_nonce_is_recorded_so_its_retry_resends() {
        let (n, w, leaf) = (Network::Testnet, "main", "send_asset.json");
        let chosen = 1_700_000_000_000_u64;
        let body = br#"{"destination":"0x0000000000000000000000000000000000000001","amount":"120","nonce":1700000000000}"#;
        crate::host::test_reset();

        let (nonce, key, completed) = owner_nonce(n, w, leaf, body, Some(chosen)).unwrap();
        assert_eq!(nonce, chosen);
        assert!(!completed);
        let key = key.expect("an explicit nonce is recorded");
        save_pending(&key, nonce, false).unwrap();

        let (again, retry_key, completed) = owner_nonce(n, w, leaf, body, Some(chosen)).unwrap();
        assert_eq!(again, chosen, "the retry resends the same nonce");
        assert_eq!(retry_key.as_deref(), Some(key.as_str()));
        assert!(!completed);
        assert!(nonce_was_sent(retry_key.as_deref()).unwrap());

        // Other bytes may not take a nonce this Petal already sent, and are
        // not told to take a fresh one either: from here they could be this
        // transfer reformatted, which may already have executed.
        let other = br#"{"destination":"0x0000000000000000000000000000000000000002","amount":"1","nonce":1700000000000}"#;
        let message = explicit_nonce_refusal(owner_nonce(n, w, leaf, other, Some(chosen)));
        assert!(message.contains("may already have executed"), "{message}");
        assert!(!message.contains("different action"), "{message}");
    }

    fn explicit_nonce_refusal(
        result: Result<(u64, Option<String>, bool), petal::DispatchResponse>,
    ) -> String {
        match result {
            Err(petal::DispatchResponse::Error { code, message }) => {
                assert_eq!(code, -3);
                message
            }
            other => panic!("must be refused: {other:?}"),
        }
    }

    /// Records are keyed on the body's exact bytes, so a retry that reorders
    /// keys or changes whitespace finds its nonce held for "other bytes".
    /// Told to choose a fresh nonce, an agent would send the transfer twice.
    /// What the refusal advises follows what became of the earlier bytes.
    #[test]
    fn a_sent_explicit_nonce_under_other_bytes_is_not_told_to_take_a_fresh_one() {
        let (n, w, leaf) = (Network::Testnet, "main", "usd_send.json");
        let chosen = 1_700_000_000_000_u64;
        let first = br#"{"destination":"0x0000000000000000000000000000000000000001","amount":"120","nonce":1700000000000}"#;
        let reformatted = br#"{"nonce": 1700000000000, "amount": "120", "destination": "0x0000000000000000000000000000000000000001"}"#;
        crate::host::test_reset();

        // Never sent: a fresh nonce is safe, and the exact body is the retry.
        let (_, key, _) = owner_nonce(n, w, leaf, first, Some(chosen)).unwrap();
        let key = key.expect("an explicit nonce is recorded");
        let message = explicit_nonce_refusal(owner_nonce(n, w, leaf, reformatted, Some(chosen)));
        assert!(message.contains("never sent"), "{message}");
        assert!(message.contains("choose another nonce"), "{message}");

        // Sent, outcome unknown: no fresh nonce before reconciling.
        save_pending(&key, chosen, false).unwrap();
        let message = explicit_nonce_refusal(owner_nonce(n, w, leaf, reformatted, Some(chosen)));
        assert!(message.contains("may already have executed"), "{message}");
        assert!(message.contains("last_response.json"), "{message}");
        assert!(message.contains("clearinghouse.json"), "{message}");
        assert!(!message.contains("different action"), "{message}");

        // Completed: if these are the same bytes reformatted, the write is done.
        save_pending(&key, chosen, true).unwrap();
        let message = explicit_nonce_refusal(owner_nonce(n, w, leaf, reformatted, Some(chosen)));
        assert!(message.contains("already executed"), "{message}");
        assert!(message.contains("it is done"), "{message}");

        // Another route holding the nonce is a different action, however
        // its bytes read, so a fresh nonce is the right advice.
        let message =
            explicit_nonce_refusal(owner_nonce(n, w, "order.json", reformatted, Some(chosen)));
        assert!(message.contains("different action"), "{message}");

        // An index entry written before the route was recorded holds a
        // digest alone. The same bytes written to two routes leave two
        // records with one digest, and the nonce one route holds must not be
        // described by the other route's record: the record found under this
        // route has to name this nonce.
        crate::host::test_reset();
        let elsewhere = 1_700_000_000_123_u64;
        owner_nonce(n, w, "withdraw.json", first, Some(elsewhere)).unwrap();
        let legacy = format!("{}/{elsewhere}.json", nonce_index_prefix(n, w));
        save_json(legacy, &body_digest(first), false).unwrap();
        let (own, _, _) = owner_nonce(n, w, leaf, first, None).unwrap();
        assert_ne!(own, elsewhere, "this route's record holds its own nonce");
        let message = explicit_nonce_refusal(owner_nonce(n, w, leaf, reformatted, Some(elsewhere)));
        assert!(message.contains("different action"), "{message}");
        assert!(!message.contains("never sent"), "{message}");

        // A withdrawal is pointed at its own record, as `withdraw_resume`
        // would have been had the refusal not come first.
        crate::host::test_reset();
        let (_, key, _) = owner_nonce(n, w, "withdraw.json", first, Some(chosen)).unwrap();
        save_pending(key.as_deref().unwrap(), chosen, false).unwrap();
        let message = explicit_nonce_refusal(owner_nonce(
            n,
            w,
            "withdraw.json",
            reformatted,
            Some(chosen),
        ));
        assert!(message.contains("withdrawals/<nonce>.json"), "{message}");
    }

    /// Withdraw and usdSend bodies read the same, so the same bytes are valid
    /// on two routes. Each index entry names the route that holds its nonce:
    /// the other route is refused outright, and releasing one route's
    /// reservation never frees a nonce another route still holds.
    #[test]
    fn a_nonce_one_route_holds_is_not_adopted_or_freed_by_another() {
        let (n, w) = (Network::Testnet, "main");
        let chosen = 1_700_000_000_000_u64;
        let body = br#"{"destination":"0x0000000000000000000000000000000000000001","amount":"120","nonce":1700000000000}"#;
        let other = br#"{"destination":"0x0000000000000000000000000000000000000002","amount":"500","nonce":1700000000000}"#;
        crate::host::test_reset();

        let (_, withdraw_key, _) = owner_nonce(n, w, "withdraw.json", body, Some(chosen)).unwrap();
        let withdraw_key = withdraw_key.unwrap();
        let message =
            explicit_nonce_refusal(owner_nonce(n, w, "usd_send.json", body, Some(chosen)));
        assert!(message.contains("different action"), "{message}");
        let send_key = owner_nonce_key(n, w, "usd_send.json", body);
        assert!(
            load_json::<PendingNonce>(send_key.clone())
                .unwrap()
                .is_none()
        );

        // A record under the other route pointing at this nonce, as one
        // adopted before entries named their route would be, does not take
        // the entry with it when it is released.
        save_json(
            send_key.clone(),
            &PendingNonce {
                nonce: chosen,
                expires_ms: u64::MAX,
                action_id: None,
                completed: false,
                submitted: Some(false),
            },
            false,
        )
        .unwrap();
        release_unsent(n, w, Some(&send_key)).unwrap();
        assert!(load_json::<PendingNonce>(send_key).unwrap().is_none());
        let index = format!("{}/{chosen}.json", nonce_index_prefix(n, w));
        assert!(
            load_bytes(&index).unwrap().is_some(),
            "the withdrawal's entry stays"
        );
        let message =
            explicit_nonce_refusal(owner_nonce(n, w, "withdraw.json", other, Some(chosen)));
        assert!(message.contains("never sent"), "{message}");

        // Releasing the holder frees it.
        release_unsent(n, w, Some(&withdraw_key)).unwrap();
        assert!(
            load_bytes(&index).unwrap().is_none(),
            "the holder's release frees its entry"
        );

        // An entry from before routes were recorded is not known to be this
        // record's, so a release leaves it; other bytes are then told the
        // nonce belongs to another action rather than handed it.
        let (_, key, _) = owner_nonce(n, w, "withdraw.json", body, Some(chosen)).unwrap();
        save_json(index.clone(), &body_digest(body), false).unwrap();
        release_unsent(n, w, key.as_deref()).unwrap();
        assert!(
            load_bytes(&index).unwrap().is_some(),
            "a bare digest is left alone"
        );
        let message =
            explicit_nonce_refusal(owner_nonce(n, w, "withdraw.json", other, Some(chosen)));
        assert!(message.contains("different action"), "{message}");
    }

    /// A record from before `submitted` existed does not say it was never
    /// sent, and is treated as possibly sent everywhere else. A refusal
    /// before the ceremony must not release it: the retry would be told
    /// nothing was sent and take a fresh nonce for a transfer that may have
    /// gone out.
    #[test]
    fn a_record_that_may_have_been_sent_is_not_released() {
        let (n, w, leaf) = (Network::Testnet, "main", "usd_send.json");
        let body =
            br#"{"destination":"0x0000000000000000000000000000000000000001","amount":"120"}"#;
        crate::host::test_reset();

        let (nonce, key, _) = owner_nonce(n, w, leaf, body, None).unwrap();
        let key = key.unwrap();
        save_json(
            key.clone(),
            &json!({"nonce": nonce, "expires_ms": u64::MAX, "completed": false}),
            false,
        )
        .unwrap();
        let legacy = load_json::<PendingNonce>(key.clone()).unwrap().unwrap();
        assert_eq!(legacy.submitted, None);
        assert!(
            nonce_was_sent(Some(&key)).unwrap(),
            "a record silent on sending is possibly sent"
        );

        release_unsent(n, w, Some(&key)).unwrap();
        assert!(
            load_json::<PendingNonce>(key.clone()).unwrap().is_some(),
            "kept"
        );
        let (again, again_key, completed) = owner_nonce(n, w, leaf, body, None).unwrap();
        assert_eq!(again, nonce, "the retry resumes the same nonce");
        assert_eq!(again_key.as_deref(), Some(key.as_str()));
        assert!(!completed);

        // The pre-send checks yield to it too: the mode check would reach
        // the venue here, which the test build cannot, so passing is the
        // proof it did not run.
        remember_owner_address(w, "0x9bb7c5d75a745ebdbce3674dc3c1f0659af50c63");
        preflight_account_mode(n, w, Some(&key), "usdSend")
            .expect("a possibly sent transfer is the venue's to settle");

        // A record marked submitted with its marker missing was sent.
        save_json(
            key.clone(),
            &PendingNonce {
                nonce,
                expires_ms: u64::MAX,
                action_id: None,
                completed: false,
                submitted: Some(true),
            },
            false,
        )
        .unwrap();
        assert!(nonce_was_sent(Some(&key)).unwrap());
        release_unsent(n, w, Some(&key)).unwrap();
        assert!(load_json::<PendingNonce>(key).unwrap().is_some(), "kept");
    }

    /// A refusal before the ceremony (mode, unapproved builder) on a first
    /// attempt leaves nothing at the venue, so the reservation is released:
    /// the eventual retry, perhaps days later, takes a fresh timestamp
    /// instead of a stale one the venue rejects. A record with a staged
    /// ceremony, or a sent nonce, is kept.
    #[test]
    fn a_refusal_before_the_ceremony_releases_the_nonce() {
        let (n, w, leaf) = (Network::Testnet, "main", "send_asset.json");
        let body =
            br#"{"destination":"0x0000000000000000000000000000000000000001","amount":"120"}"#;
        crate::host::test_reset();

        let (_, key, _) = owner_nonce(n, w, leaf, body, None).unwrap();
        let key = key.expect("a reserved nonce is keyed");
        release_unsent(n, w, Some(&key)).unwrap();
        assert!(
            load_json::<PendingNonce>(key.clone()).unwrap().is_none(),
            "the refused reservation is gone"
        );
        let (nonce, key, completed) = owner_nonce(n, w, leaf, body, None).unwrap();
        assert!(!completed, "a fresh reservation has nothing to resume");
        let key = key.expect("a reserved nonce is keyed");

        // A staged ceremony is the owner's tap in flight: kept.
        save_json(
            key.clone(),
            &PendingNonce {
                nonce,
                expires_ms: crate::host::now_ms() + 300_000,
                action_id: Some("a1".into()),
                completed: false,
                submitted: Some(false),
            },
            false,
        )
        .unwrap();
        release_unsent(n, w, Some(&key)).unwrap();
        let kept = load_json::<PendingNonce>(key.clone()).unwrap();
        assert_eq!(
            kept.as_ref().and_then(|r| r.action_id.as_deref()),
            Some("a1"),
            "a staged approval is kept"
        );

        // So is a sent nonce.
        save_pending(&key, nonce, false).unwrap();
        release_unsent(n, w, Some(&key)).unwrap();
        assert!(nonce_was_sent(Some(&key)).unwrap(), "a sent nonce is kept");
        let (same, _, _) = owner_nonce(n, w, leaf, body, None).unwrap();
        assert_eq!(same, nonce);

        release_unsent(n, w, None).unwrap();
    }

    /// Releasing a refused first attempt frees its entry in the wallet's
    /// nonce index too, or a corrected body keeping the same explicit nonce
    /// would be told the nonce was used for another action when nothing was
    /// ever sent with it.
    #[test]
    fn a_released_explicit_nonce_may_be_reused_by_a_corrected_body() {
        let (n, w, leaf) = (Network::Testnet, "main", "send_asset.json");
        let chosen = 1_700_000_000_000_u64;
        let refused = br#"{"destination":"0x0000000000000000000000000000000000000001","amount":"120","nonce":1700000000000}"#;
        let corrected = br#"{"destination":"0x0000000000000000000000000000000000000001","amount":"100","nonce":1700000000000}"#;
        crate::host::test_reset();

        let (_, key, _) = owner_nonce(n, w, leaf, refused, Some(chosen)).unwrap();
        release_unsent(n, w, key.as_deref()).unwrap();
        let (nonce, key, completed) = owner_nonce(n, w, leaf, corrected, Some(chosen))
            .expect("a nonce never sent is free for a corrected body");
        assert_eq!(nonce, chosen);
        assert!(!completed);

        // Once sent, the venue has it: a contradicted record cannot quietly
        // go out under another nonce when the body names this one.
        save_pending(key.as_deref().unwrap(), nonce, false).unwrap();
        let petal::DispatchResponse::Error { code, message } =
            contradicted_explicit_nonce(nonce, "mode")
        else {
            panic!("must be an error");
        };
        assert_eq!(code, -3);
        assert!(message.contains("fresh nonce"), "{message}");
        assert!(!message.contains("different action"), "{message}");
    }

    #[test]
    fn reconcile_reads_name_where_builder_routes_show_their_outcome() {
        // A resting builder order changes no balance, so the transfer text
        // would send the caller to resubmit; an approval shows in the cap.
        assert_eq!(
            reconcile_reads("builder_order.json"),
            reconcile_reads("order.json")
        );
        assert!(reconcile_reads("builder_order.json").contains("fills.json"));
        assert!(
            reconcile_reads("approve_builder_fee.json").contains("max_builder_fee/<builder>.json")
        );
        // usdSend records under the leaf it shares with `send_asset.json`;
        // an uncertain one is reconciled at the destination, not across the
        // sides of a class transfer.
        let send = reconcile_reads("send_asset.json");
        assert!(
            send.contains("users/<destination>/clearinghouse.json"),
            "{send}"
        );
        assert!(!send.contains("both sides"), "{send}");
        assert!(reconcile_reads("usd_class_transfer.json").contains("both sides of the transfer"));
    }

    #[test]
    fn owner_orders_refuse_a_builder_fee_on_a_vault() {
        // The builder approval is read and the fee declared for the signing
        // wallet; a vault order trades on the vault. Refused before any
        // nonce or ceremony, so the owner is never asked to approve it.
        let order = r#"{"type":"order","orders":[],"grouping":"na","builder":{"b":"0x9bb7c5d75a745ebdbce3674dc3c1f0659af50c63","f":10}}"#;
        let with_vault = serde_json::from_str::<SignSubmit>(&format!(
            r#"{{"action":{order},"vaultAddress":"0x0000000000000000000000000000000000000001"}}"#
        ))
        .unwrap();
        let error = validate_owner_target(&with_vault).unwrap_err();
        assert!(error.contains("vaultAddress"), "{error}");
        assert!(error.contains("builder"), "{error}");

        let without_vault =
            serde_json::from_str::<SignSubmit>(&format!(r#"{{"action":{order}}}"#)).unwrap();
        assert_eq!(validate_owner_target(&without_vault), Ok(()));
        let vault_without_builder = SignSubmit {
            action: ExchangeAction::ScheduleCancel { time: Some(123) },
            nonce: None,
            vault_address: Some("0x0000000000000000000000000000000000000001".into()),
            expires_after: None,
        };
        assert_eq!(validate_owner_target(&vault_without_builder), Ok(()));
    }

    /// A transfer's mode check and the withdrawable preflight read the same
    /// answer and place it the same way: unified account mode refuses the
    /// transfer, an answer that is not a string is a mode this Petal does
    /// not know and goes to the venue, and a mode that cannot be read
    /// refuses saying nothing was sent.
    #[test]
    fn a_transfer_places_an_unknown_mode_answer_like_the_withdrawable_check() {
        let body = format!(r#"{{"amount":"1","destination":"{TEST_OWNER}"}}"#);
        crate::host::test_reset();
        teach_owner("main");
        serve_account_mode("unifiedAccount");
        let response = usd_send(
            &test_ctx(),
            Network::Testnet,
            "main".into(),
            body.as_bytes(),
        );
        assert!(
            matches!(&response, DispatchResponse::Error { code: -3, message } if message.contains("unified account mode")),
            "{response:?}"
        );
        crate::host::test_reset();
        teach_owner("main");
        crate::host::test_http_respond(
            r#""type":"userAbstraction""#,
            200,
            br#"{"abstraction":"unifiedAccount"}"#,
        );
        let response = usd_send(
            &test_ctx(),
            Network::Testnet,
            "main".into(),
            body.as_bytes(),
        );
        assert_reached_signer(&response);
        assert_eq!(crate::host::test_http_requests().len(), 1);
        crate::host::test_reset();
        teach_owner("main");
        crate::host::test_http_fail(r#""type":"userAbstraction""#, "timed out");
        let before = crate::host::store_list("", MAX_BODY).unwrap();
        let response = usd_send(
            &test_ctx(),
            Network::Testnet,
            "main".into(),
            body.as_bytes(),
        );
        assert!(
            matches!(&response, DispatchResponse::Error { code: -4, message } if message.starts_with("could not check the account's mode") && message.contains("timed out")),
            "{response:?}"
        );
        assert_eq!(crate::host::store_list("", MAX_BODY).unwrap(), before);
    }

    #[test]
    fn unified_account_mode_refuses_transfers_before_the_ceremony() {
        let reason = account_mode_refusal("unifiedAccount", "usdSend").unwrap();
        assert!(reason.contains("usdSend"), "{reason}");
        assert!(reason.contains("set_abstraction.json"), "{reason}");
        assert!(reason.contains(r#"{"abstraction":"disabled"}"#), "{reason}");
        assert!(reason.contains("nothing was sent"), "{reason}");
        // Leaving unified mode splits the merged balance.
        assert!(reason.contains("margin"), "{reason}");
        // A class transfer has nothing to move while the two balances are
        // one, so it is told that before it is told how to switch.
        let reason = account_mode_refusal("unifiedAccount", "usdClassTransfer").unwrap();
        assert!(reason.contains("one balance"), "{reason}");
        assert!(reason.contains("nothing to move"), "{reason}");
        assert!(reason.contains("nothing was sent"), "{reason}");
        assert!(reason.contains("Only if"), "{reason}");
        assert!(reason.contains(r#"{"abstraction":"disabled"}"#), "{reason}");
        assert!(reason.contains("margin"), "{reason}");
        // Standard mode, a never-set account and portfolio margin pass to the
        // venue: only unified account mode is documented to refuse these.
        for mode in ["disabled", "default", "portfolioMargin"] {
            assert_eq!(
                account_mode_refusal(mode, "usdClassTransfer"),
                None,
                "{mode}"
            );
        }
    }

    /// Switching to standard mode splits the merged balance, so the owner
    /// signing it is told what that can do to open positions, and how USDC
    /// then moves between the two sides.
    #[test]
    fn the_standard_mode_advisory_warns_about_margin() {
        let advisory = |mode: &str| {
            String::from_utf8(set_abstraction_advisory(Network::Testnet, "0xabc", mode)).unwrap()
        };
        let disabled = advisory("disabled");
        assert!(disabled.contains("margin"), "{disabled}");
        assert!(
            disabled.contains("usdClassTransfer moves USDC"),
            "{disabled}"
        );
        let unified = advisory("unifiedAccount");
        assert!(unified.contains("merged"), "{unified}");
        assert!(
            unified.contains("refuses usdSend and usdClassTransfer"),
            "{unified}"
        );
    }

    /// A transfer whose nonce carries a sent marker is at the venue, and the
    /// retry must resend it rather than be told nothing was sent. The test
    /// build has no HTTP host, so the check reaching `/info` here would fail
    /// the call; a sent marker must make it return without asking.
    /// Every owner route learns the account's address from the signature it
    /// gets, the transfer and withdrawal routes included, so the help's "once
    /// an owner signature has taught this Petal the account's address" holds
    /// whichever route signed first.
    #[test]
    fn an_owner_signature_teaches_the_account_address() {
        use alloy_primitives::Signature;
        use k256::ecdsa::SigningKey;
        crate::host::test_reset();
        let (_, payload) = protocol::approve_agent_payload(
            Network::Mainnet,
            Address::from([0x22; 20]),
            "bloom-agent",
            7,
        )
        .unwrap();
        let key = SigningKey::from_bytes(&[0x11; 32].into()).unwrap();
        let (signature, recovery_id) = key
            .sign_prehash_recoverable(payload.hash.as_slice())
            .unwrap();
        let raw =
            Signature::from_signature_and_parity(signature, recovery_id.to_byte() != 0).as_bytes();
        let sig = protocol::SignatureJson::from_raw(&raw).unwrap();
        assert!(cached_owner_address("main").is_none());

        let learned = learn_owner_address("main", &payload, &sig).unwrap();
        assert_eq!(
            learned,
            protocol::recover_signer(&payload.hash, &raw).unwrap()
        );
        assert_eq!(
            cached_owner_address("main").as_deref(),
            Some(learned.as_str())
        );
    }

    #[test]
    fn a_sent_transfer_skips_the_mode_check() {
        let (n, w, leaf) = (Network::Testnet, "main", "send_asset.json");
        let body =
            br#"{"destination":"0x0000000000000000000000000000000000000001","amount":"120"}"#;
        crate::host::test_reset();
        remember_owner_address(w, "0x9bb7c5d75a745ebdbce3674dc3c1f0659af50c63");
        assert!(cached_owner_address(w).is_some(), "the check would run");

        let (nonce, key, completed) = owner_nonce(n, w, leaf, body, None).unwrap();
        assert!(!completed);
        let key = key.expect("a reserved nonce is keyed");
        save_pending(&key, nonce, false).unwrap();
        assert!(nonce_was_sent(Some(&key)).unwrap());

        preflight_account_mode(n, w, Some(&key), "usdSend")
            .expect("a sent transfer is the venue's to settle");
        // Nothing reserved yet means nothing sent, and no owner address means
        // the check cannot run: both pass without a venue call.
        crate::host::test_reset();
        preflight_account_mode(n, w, None, "usdSend").unwrap();
    }

    /// The same `/info` failure, after a sent mode change, must not say that
    /// nothing was sent: the mode may be in force, and the retry settles
    /// against the live mode.
    #[test]
    fn a_failed_mode_check_after_a_send_does_not_claim_nothing_was_sent() {
        let petal::DispatchResponse::Error { code, message } =
            unconfirmed_account_mode(petal::error(-4, "Hyperliquid API status 503: upstream"))
        else {
            panic!("must stay an error");
        };
        assert_eq!(code, -4);
        assert!(!message.contains("nothing was sent"), "{message}");
        assert!(message.contains("unconfirmed"), "{message}");
        assert!(message.contains("abstraction.json"), "{message}");
        assert!(message.contains("status 503"), "{message}");
    }

    #[test]
    fn delegated_sessions_reject_vault_and_spot_targets() {
        let request = SignSubmit {
            action: ExchangeAction::ScheduleCancel { time: Some(123) },
            nonce: None,
            vault_address: Some("0x0000000000000000000000000000000000000001".into()),
            expires_after: None,
        };
        assert!(
            validate_session_target(&request)
                .unwrap_err()
                .contains("vault")
        );

        let mut unrestricted = bounded_session();
        unrestricted.assets.clear();
        let spot = ExchangeAction::Cancel {
            cancels: vec![protocol::CancelWire {
                asset: 10_000,
                oid: 42,
            }],
            fast: None,
        };
        assert_eq!(
            session_policy(&unrestricted, &spot),
            Err(
                "delegated sessions support only core perpetual asset ids, not spot, HIP-3 or outcome assets"
                    .into()
            )
        );
        let hip3 = ExchangeAction::Cancel {
            cancels: vec![protocol::CancelWire {
                asset: 110_000,
                oid: 42,
            }],
            fast: None,
        };
        assert!(
            session_policy(&unrestricted, &hip3)
                .unwrap_err()
                .contains("core perpetual")
        );
    }

    #[test]
    fn agent_actions_produce_signer_payloads_without_local_key_material() {
        let actions = [
            serde_json::from_value(json!({
                "type": "order",
                "orders": [{
                    "a": 0, "b": true, "p": "100", "s": "0.01", "r": false,
                    "t": {"limit": {"tif": "Gtc"}}
                }],
                "grouping": "na"
            }))
            .unwrap(),
            ExchangeAction::Cancel {
                cancels: vec![protocol::CancelWire { asset: 0, oid: 42 }],
                fast: None,
            },
        ];

        for (offset, action) in actions.into_iter().enumerate() {
            let nonce = 1_700_000_000_000 + offset as u64;
            let payload =
                protocol::l1_signing_payload(Network::Mainnet, &action, nonce, None, None).unwrap();
            assert_eq!(
                payload.hash,
                protocol::l1_signing_hash(Network::Mainnet, &action, nonce, None, None).unwrap()
            );
            assert!(!payload.preimage.is_empty());
        }
    }

    #[test]
    fn session_policy_checks_every_batched_asset() {
        let action = ExchangeAction::Cancel {
            cancels: vec![
                protocol::CancelWire { asset: 0, oid: 1 },
                protocol::CancelWire { asset: 1, oid: 2 },
            ],
            fast: None,
        };
        assert_eq!(
            session_policy(&bounded_session(), &action),
            Err("asset is outside the session allow-list".into())
        );
        assert_eq!(
            session_policy(
                &bounded_session(),
                &ExchangeAction::ScheduleCancel { time: Some(123) }
            ),
            Err("asset is outside the session allow-list".into())
        );
    }

    #[test]
    fn session_policy_checks_leverage_asset_and_limit() {
        let disallowed_asset = ExchangeAction::UpdateLeverage {
            asset: 1,
            is_cross: true,
            leverage: 3,
        };
        assert_eq!(
            session_policy(&bounded_session(), &disallowed_asset),
            Err("asset is outside the session allow-list".into())
        );

        let excessive_leverage = ExchangeAction::UpdateLeverage {
            asset: 0,
            is_cross: true,
            leverage: 4,
        };
        assert_eq!(
            session_policy(&bounded_session(), &excessive_leverage),
            Err("requested leverage exceeds session bound".into())
        );
    }

    #[test]
    fn session_policy_refuses_any_builder_fee() {
        // Builder fees are owner-signed only: a session order carrying one is
        // refused whatever the builder or fee, and told where to send it.
        let session = bounded_session();
        let order = order_action_with_builder("0x0000000000000000000000000000000000000001", 10);
        let refused = session_policy(&session, &order).unwrap_err();
        assert!(
            refused.contains("not available") && refused.contains("builder_order.json"),
            "{refused}"
        );

        // An order without a builder is unaffected.
        let plain_order: ExchangeAction = serde_json::from_value(json!({
            "type": "order",
            "orders": [{
                "a": 0, "b": true, "p": "100", "s": "0.01", "r": false,
                "t": {"limit": {"tif": "Gtc"}}
            }],
            "grouping": "na"
        }))
        .unwrap();
        assert_eq!(session_policy(&session, &plain_order), Ok(()));
    }

    /// A session has no builder bound to hold: no session key carries the
    /// fee-bearing class, so `new.json` knows no such field and an unknown
    /// field is refused with the rest.
    #[test]
    fn a_new_session_knows_no_builder_bound() {
        for body in [
            r#"{"id":"s","builder_address":"0x0000000000000000000000000000000000000001"}"#,
            r#"{"id":"s","max_builder_fee_tenths_bps":10}"#,
        ] {
            let error = serde_json::from_slice::<NewSession>(body.as_bytes()).unwrap_err();
            assert!(
                error.to_string().contains("unknown field"),
                "{body}: {error}"
            );
        }
    }

    #[test]
    fn session_operation_identity_includes_vault_and_expiry() {
        let action = ExchangeAction::ScheduleCancel { time: Some(123) };
        let base = session_operation_digest(&action, None, None).unwrap();
        assert_ne!(
            base,
            session_operation_digest(
                &action,
                Some("0x0000000000000000000000000000000000000001"),
                None
            )
            .unwrap()
        );
        assert_ne!(
            base,
            session_operation_digest(&action, None, Some(999_999)).unwrap()
        );
    }

    #[test]
    fn approval_nonce_keys_are_body_and_owner_scoped() {
        let wallet = "0x0000000000000000000000000000000000000001";
        let body = br#"{"action":{"type":"scheduleCancel"}}"#;
        let key = owner_nonce_key(Network::Testnet, wallet, "schedule_cancel.json", body);
        assert_eq!(
            key,
            owner_nonce_key(Network::Testnet, wallet, "schedule_cancel.json", body)
        );
        assert_ne!(
            key,
            owner_nonce_key(Network::Mainnet, wallet, "schedule_cancel.json", body)
        );
        assert_ne!(
            key,
            owner_nonce_key(
                Network::Testnet,
                "0x0000000000000000000000000000000000000002",
                "schedule_cancel.json",
                body,
            )
        );
    }

    #[test]
    fn usd_class_transfer_nonce_state_cannot_collide_with_usd_send() {
        let wallet = "0x0000000000000000000000000000000000000001";
        let body = br#"{"amount":"1","to_perp":true}"#;
        assert_ne!(
            owner_nonce_key(Network::Mainnet, wallet, "usd_class_transfer.json", body),
            owner_nonce_key(Network::Mainnet, wallet, "send_asset.json", body)
        );
        assert_ne!(
            owner_nonce_key(Network::Mainnet, wallet, "usd_class_transfer.json", body),
            owner_nonce_key(Network::Testnet, wallet, "usd_class_transfer.json", body)
        );
        assert_ne!(
            owner_nonce_key(Network::Mainnet, wallet, "usd_class_transfer.json", body),
            owner_nonce_key(
                Network::Mainnet,
                wallet,
                "usd_class_transfer.json",
                br#"{"amount":"1","to_perp":false}"#
            )
        );
    }

    #[test]
    fn session_identity_comes_only_from_the_route_and_never_from_the_body() {
        // The body used to carry wallet_id alongside the [wallet] route
        // parameter. Because they were independent, a request could derive a
        // key for one wallet while recording state and signing under another,
        // and nothing rejected it until a lower layer refused the signature —
        // by which point a ceremony and key scope already existed for a wallet
        // the caller was not operating on. The field is gone, so the two can no
        // longer disagree; deny_unknown_fields keeps it from coming back.
        let with_wallet_id = br#"{"id":"s","wallet_id":"other-wallet"}"#;
        let rejected = serde_json::from_slice::<NewSession>(with_wallet_id);
        assert!(
            rejected.is_err(),
            "a body naming its own wallet must be rejected, not silently ignored"
        );

        // owner_address is gone for the same reason. It fed the venue reads
        // behind max_leverage, cancel_all and close_all, so a caller-chosen
        // value aimed those checks at an account the session had nothing to do
        // with: point it at an account sitting at 1x and the leverage bound
        // passed while the order executed on the real wallet. It is now
        // recovered from the owner's own approveAgent signature.
        let with_owner_address =
            br#"{"id":"s","owner_address":"0x0000000000000000000000000000000000000001"}"#;
        assert!(
            serde_json::from_slice::<NewSession>(with_owner_address).is_err(),
            "a body naming its own owner address must be rejected"
        );

        let accepted: NewSession =
            serde_json::from_slice(br#"{"id":"s"}"#).expect("the id alone is the supported shape");
        assert_eq!(accepted.id, "s");
    }

    #[test]
    fn session_wallet_id_rejects_an_address_before_any_host_call() {
        // Owner signing validates the wallet as a Broker token, which must
        // begin with a lowercase letter, so an address can never sign. This
        // guard runs before key derivation, so a request that could never
        // complete does not first create a ceremony and a key scope.
        assert_eq!(
            session_wallet_id("bloom-eval-hyperliquid").as_deref(),
            Ok("bloom-eval-hyperliquid")
        );

        for address in [
            "0x2425c1bdf231f37ebdeeea462a3f00970f52f06a",
            "0000000000000000000000000000000000000001",
        ] {
            let rejected = session_wallet_id(address);
            assert!(
                rejected.is_err(),
                "an address-shaped wallet must be rejected: {address}"
            );
            assert!(
                rejected.unwrap_err().contains("Bloom wallet id"),
                "the error must say which identifier belongs where"
            );
        }
    }

    #[test]
    fn set_abstraction_body_names_a_mode_and_optionally_the_account() {
        assert!(
            serde_json::from_slice::<SetAbstraction>(
                br#"{"user":"0x0000000000000000000000000000000000000001"}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_slice::<SetAbstraction>(br#"{"abstraction":"disabled","amount":"1"}"#)
                .is_err()
        );
        let req =
            serde_json::from_slice::<SetAbstraction>(br#"{"abstraction":"disabled"}"#).unwrap();
        assert_eq!(req.user, None);
        assert_eq!(req.abstraction, "disabled");
        assert_eq!(req.nonce, None);
    }

    /// The signed `user` has to be the signing account, and Signer holds the
    /// key, so the route takes the address from the body or from the owner
    /// signature it last recovered, and refuses the rest before any ceremony.
    #[test]
    fn an_account_mode_change_is_refused_before_signing_unless_it_names_the_owner() {
        struct Route;
        impl petal::RouteIdentity for Route {
            const PATH: &'static str = "test";
            const CANONICAL_PATH: &'static str = "test";
            const PARAMS: &'static [(&'static str, usize)] = &[];
        }
        crate::host::test_reset();
        let ctx = Ctx::bind::<Route>(petal::RawCtx {
            petal_root: String::new(),
            package_hash: String::new(),
            path: String::new(),
            params: vec![],
            actor: None,
        });
        let write = |body: &str| {
            set_abstraction(&ctx, Network::Testnet, "main".to_owned(), body.as_bytes())
        };
        let refused = |body: &str| match write(body) {
            petal::DispatchResponse::Error { code, message } => {
                assert_eq!(code, -3, "{message}");
                message
            }
            other => panic!("{body} must be refused, got {other:?}"),
        };
        // The venue's reading for a never-set account is not a mode to request.
        let message = refused(r#"{"abstraction":"default"}"#);
        assert!(
            message.contains("disabled, unifiedAccount, portfolioMargin"),
            "{message}"
        );
        // No owner signature yet, so the body has to name the account.
        let message = refused(r#"{"abstraction":"disabled"}"#);
        assert!(message.contains("user is required"), "{message}");
        let message = refused(r#"{"user":"0x01","abstraction":"disabled"}"#);
        assert!(message.contains("42-character"), "{message}");
        // Once the owner is known, the owner's address, named in any case or
        // implied, passes every check above and reaches the nonce reservation,
        // the first store write; every write is made to fail so the call stops
        // there, short of signing. So does another account's address: the
        // cached owner is not authority, and may be stale after the wallet
        // was re-created under its name, so a wrong `user` is refused on the
        // recovered signer after the ceremony rather than locked out before it.
        let owner = "0x00000000000000000000000000000000000000ab";
        remember_owner_address("main", owner);
        for body in [
            r#"{"abstraction":"disabled"}"#,
            r#"{"user":"0x00000000000000000000000000000000000000AB","abstraction":"unifiedAccount"}"#,
            r#"{"user":"0x0000000000000000000000000000000000000001","abstraction":"disabled"}"#,
        ] {
            crate::host::test_fail_writes_matching(Some(""));
            let response = write(body);
            crate::host::test_fail_writes_matching(None);
            let petal::DispatchResponse::Error { code, message } = response else {
                panic!("the injected write failure must surface for {body}");
            };
            // The store's error, not a refusal of the body.
            assert_eq!(code, -4, "{message}");
            assert!(message.contains("injected write failure"), "{message}");
        }
    }

    #[test]
    fn an_uncertain_account_mode_change_points_at_the_mode_read() {
        let error = resume_pending(
            &pending(10, false, Some(true)),
            "set_abstraction.json",
            true,
            10,
        )
        .unwrap_err();
        assert!(error.contains("abstraction.json"), "{error}");
        assert!(!error.contains("spot_state.json"), "{error}");
    }

    #[test]
    fn mode_change_advisories_name_the_account_and_the_consequence() {
        let owner = "0x00000000000000000000000000000000000000ab";
        let standard = String::from_utf8(set_abstraction_advisory(
            Network::Testnet,
            owner,
            "disabled",
        ))
        .unwrap();
        assert!(standard.contains(owner));
        assert!(standard.contains("Testnet"));
        assert!(standard.contains("standard mode"));
        assert!(standard.contains("moves no funds"));
        let unified = String::from_utf8(set_abstraction_advisory(
            Network::Mainnet,
            owner,
            "unifiedAccount",
        ))
        .unwrap();
        assert!(unified.contains("refuses usdSend and usdClassTransfer"));
        assert!(unified.contains("Mainnet"));
    }

    #[test]
    fn usd_class_transfer_body_requires_amount_and_direction() {
        assert!(serde_json::from_slice::<UsdClassTransfer>(br#"{"amount":"1"}"#).is_err());
        assert!(serde_json::from_slice::<UsdClassTransfer>(br#"{"to_perp":true}"#).is_err());
        assert!(
            serde_json::from_slice::<UsdClassTransfer>(br#"{"amount":"1","toPerp":true}"#).is_err()
        );
        assert!(
            serde_json::from_slice::<UsdClassTransfer>(
                br#"{"amount":"1","to_perp":true,"destination":"0x00"}"#
            )
            .is_err()
        );
        let req =
            serde_json::from_slice::<UsdClassTransfer>(br#"{"amount":"1.5","to_perp":false}"#)
                .unwrap();
        assert_eq!(req.amount, "1.5");
        assert!(!req.to_perp);
        assert_eq!(req.nonce, None);
    }

    #[test]
    fn write_success_uses_the_framework_write_variant() {
        assert_eq!(ok_write(), DispatchResponse::Write);
    }

    #[test]
    fn close_price_uses_bounded_slippage_and_perpetual_tick_precision() {
        assert_eq!(close_price("42.123", true, 2).unwrap(), "44.23");
        assert_eq!(close_price("123456", false, 0).unwrap(), "117280");
        assert_eq!(canonical_abs_decimal("-1.2300"), "1.23");
    }

    #[test]
    fn completed_session_discovery_ignores_pending_and_nested_records() {
        let prefix = "state/sessions/testnet/wallet/";
        assert_eq!(
            completed_session_ids(
                prefix,
                vec![
                    format!("{prefix}alpha/pending.json"),
                    format!("{prefix}alpha/session.json"),
                    format!("{prefix}alpha/audit/event.jsonl"),
                    format!("{prefix}beta/session.json"),
                ],
            ),
            vec!["alpha".to_string(), "beta".to_string()]
        );
    }

    #[test]
    fn public_read_response_preserves_large_json_without_reserializing() {
        let raw = format!(r#"[{}]"#, vec![r#"{"value":"test"}"#; 50_000].join(",")).into_bytes();
        assert_eq!(
            read_json_response(200, raw.clone()),
            DispatchResponse::Read(raw)
        );
    }

    #[test]
    fn last_response_key_is_network_scoped() {
        assert_eq!(
            last_response_key(Network::Mainnet, "0xabc"),
            "state/exchange/mainnet/0xabc/last_response.json"
        );
        assert_eq!(
            last_response_key(Network::Testnet, "0xabc"),
            "state/exchange/testnet/0xabc/last_response.json"
        );
    }

    #[test]
    fn correlated_receipts_are_action_and_cloid_scoped() {
        let order: ExchangeAction = serde_json::from_value(json!({
            "type": "order",
            "orders": [
                {
                    "a": 0,
                    "b": false,
                    "p": "101",
                    "s": "0.1",
                    "r": false,
                    "t": {"limit": {"tif": "Ioc"}}
                },
                {
                    "a": 0,
                    "b": true,
                    "p": "100",
                    "s": "0.1",
                    "r": false,
                    "t": {"limit": {"tif": "Alo"}},
                    "c": "0xAABBCCDDEEFF00112233445566778899"
                }
            ],
            "grouping": "na"
        }))
        .unwrap();
        assert_eq!(receipt_action(&order), Some("order"));
        assert_eq!(receipt_item_count(&order), 2);
        let targets = receipt_targets(&order).unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].item_index, 1);
        assert_eq!(targets[0].cloid, "0xaabbccddeeff00112233445566778899");
        assert_eq!(
            targets[0].request["c"],
            "0xAABBCCDDEEFF00112233445566778899"
        );
        assert_eq!(
            session_receipt_key(
                Network::Mainnet,
                "wallet",
                "session",
                "0xAABBCCDDEEFF00112233445566778899",
                "order"
            ),
            "state/sessions/mainnet/wallet/session/receipts/0xaabbccddeeff00112233445566778899/order.json"
        );

        let cancel: ExchangeAction = serde_json::from_value(json!({
            "type": "cancelByCloid",
            "cancels": [{
                "asset": 0,
                "cloid": "0xAABBCCDDEEFF00112233445566778899"
            }]
        }))
        .unwrap();
        assert_eq!(receipt_action(&cancel), Some("cancel"));
        assert_eq!(receipt_item_count(&cancel), 1);
        let cancel_targets = receipt_targets(&cancel).unwrap();
        assert_eq!(cancel_targets[0].item_index, 0);
        assert_eq!(cancel_targets[0].cloid, targets[0].cloid);
    }

    /// Approving 10, revoking with 0, then approving 10 again presents the
    /// first write's body a second time. Keyed on body and builder alone the
    /// third write reused the first's completed pending record and answered
    /// success without contacting the venue, leaving the cap revoked. The
    /// generation separates the two while keeping a retry of the cap in
    /// flight on the record it started.
    #[test]
    fn repeat_builder_fee_approval_is_keyed_apart_from_the_cap_it_replaces() {
        let builder = "0x0000000000000000000000000000000000000001";
        let approve = br#"{"max_fee_tenths_bps":10}"#;
        let revoke = br#"{"max_fee_tenths_bps":0}"#;

        // Generation 0 approves, generation 1 revokes, generation 2 approves
        // the same cap again: the third identity must not equal the first.
        let first = approve_builder_fee_identity(approve, builder, 0);
        let revoked = approve_builder_fee_identity(revoke, builder, 1);
        let reapproved = approve_builder_fee_identity(approve, builder, 2);
        assert_ne!(
            first, reapproved,
            "re-approving a revoked cap must key fresh"
        );
        assert_ne!(first, revoked);
        assert_ne!(revoked, reapproved);

        // A retry of the write in flight keeps its own record.
        assert_eq!(first, approve_builder_fee_identity(approve, builder, 0));

        // A different builder never answers for another's history.
        let other = "0x0000000000000000000000000000000000000002";
        assert_ne!(first, approve_builder_fee_identity(approve, other, 0));
    }

    #[test]
    fn builder_fee_approval_key_is_scoped_by_network_wallet_and_builder() {
        let builder = "0x0000000000000000000000000000000000000001";
        let other = "0x0000000000000000000000000000000000000002";
        let mainnet = builder_fee_approval_key(Network::Mainnet, "alice", builder);
        assert_ne!(
            mainnet,
            builder_fee_approval_key(Network::Testnet, "alice", builder)
        );
        assert_ne!(
            mainnet,
            builder_fee_approval_key(Network::Mainnet, "bob", builder)
        );
        assert_ne!(
            mainnet,
            builder_fee_approval_key(Network::Mainnet, "alice", other)
        );
        assert!(mainnet.contains("builder_fee_approvals"), "{mainnet}");
    }

    #[test]
    fn correlated_response_contains_only_the_target_items_status() {
        let response = json!({
            "status": "ok",
            "response": {
                "type": "order",
                "data": {
                    "statuses": [
                        {"filled": {"oid": 11, "totalSz": "0.1", "avgPx": "101"}},
                        {"resting": {"oid": 22}}
                    ]
                }
            }
        });
        let targets = [ReceiptTarget {
            item_index: 1,
            cloid: "0xaabbccddeeff00112233445566778899".into(),
            request: json!({"c": "0xAABBCCDDEEFF00112233445566778899"}),
        }];
        let statuses = response
            .pointer("/response/data/statuses")
            .and_then(Value::as_array)
            .unwrap();
        let mut correlated = response.clone();
        *correlated.pointer_mut("/response/data/statuses").unwrap() =
            Value::Array(vec![statuses[targets[0].item_index].clone()]);
        assert_eq!(
            correlated.pointer("/response/data/statuses"),
            Some(&json!([{"resting": {"oid": 22}}]))
        );
    }

    #[test]
    fn receipt_reservations_bind_the_full_operation_and_match_final_receipts() {
        let targets = [ReceiptTarget {
            item_index: 1,
            cloid: "0xaabbccddeeff00112233445566778899".into(),
            request: json!({"c": "0xAABBCCDDEEFF00112233445566778899"}),
        }];
        let batch = ReceiptBatch {
            action: "order",
            item_count: 2,
            targets: &targets,
        };
        let reservations = receipt_reservations(123, "operation-digest", &batch);
        assert_eq!(reservations.len(), 1);
        assert_eq!(reservations[0].operation_digest, "operation-digest");
        assert!(receipt_matches_reservation(
            &json!({
                "action": "order",
                "cloid": "0xaabbccddeeff00112233445566778899",
                "nonce": 123,
                "item_index": 1,
                "request": {"c": "0xAABBCCDDEEFF00112233445566778899"},
                "response": {"status": "ok"}
            }),
            &reservations[0]
        ));
        assert!(!receipt_matches_reservation(
            &json!({
                "action": "order",
                "cloid": "0xaabbccddeeff00112233445566778899",
                "nonce": 124,
                "item_index": 1,
                "request": {"c": "0xAABBCCDDEEFF00112233445566778899"}
            }),
            &reservations[0]
        ));
        assert_eq!(
            session_receipt_reservation_key(
                Network::Mainnet,
                "wallet",
                "session",
                "0xAABBCCDDEEFF00112233445566778899",
                "order"
            ),
            "state/sessions/mainnet/wallet/session/receipt_reservations/0xaabbccddeeff00112233445566778899/order.json"
        );
    }
}
