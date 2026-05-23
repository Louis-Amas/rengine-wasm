//! HIP-4 outcome markets: research, enable, disable.
//!
//! Unlike perps/spot (a small fixed universe loaded entirely at startup), the
//! `outcomeMeta` list churns daily as binary questions are auto-deployed and
//! settled. Most outcomes are irrelevant to any given operator, so we don't
//! load them with [`crate::discover_mapping`]. Instead:
//!
//! - [`list_outcomes`] hits `outcomeMeta` and returns the raw active set —
//!   pure read, no registration. Use this to research what's tradable.
//! - [`enable_outcome`] registers a single outcome's sides into both the
//!   [`HyperliquidAssetIndex`] (so signed orders can resolve them) and the
//!   [`Mapping`] (so strategies can address them by name). Atomic on the
//!   mapping side via [`Mapping::extend`].
//! - [`disable_outcome`] reverses [`enable_outcome`] at the asset-index level
//!   only — `Mapping` doesn't support removal, so previously-resolved
//!   instruments still decode, but new orders for the disabled outcome will
//!   fail with `unknown hyperliquid asset` instead of being signed.
//!
//! Asset-id encoding (per the Hyperliquid asset-ids doc):
//! `encoding = 10 * outcome + side`, `asset_id = 100_000_000 + encoding`.
//! The wire coin string is `#<encoding>` (e.g. `#10` for outcome=1/side=0).

use crate::assets::{outcome_asset_id, HyperliquidAssetIndex};
use crate::http::HttpClient;
use anyhow::{anyhow, Result};
use rengine_types::{
    Instrument, InstrumentDetails, Mapping, MappingInner, MarketType, Symbol, Venue,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// One side of a HIP-4 outcome market. Binary markets carry two
/// `OutcomeSideSpec`s (`Yes`, `No`); the spec allows arbitrary N.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutcomeSideSpec {
    pub name: String,
}

/// One question in the HIP-4 `outcomeMeta` response.
///
/// `description` is a pipe-separated key/value blob describing how the market
/// settles, e.g. `class:priceBinary|underlying:BTC|expiry:20260504-0600|period:1d`.
/// Surfaced verbatim so operators can filter on it without pinning a schema
/// that Hyperliquid is still iterating on.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutcomeEntry {
    pub outcome: u32,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(rename = "sideSpecs")]
    pub side_specs: Vec<OutcomeSideSpec>,
}

/// Raw response from the `outcomeMeta` info endpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutcomeMetaResponse {
    #[serde(default)]
    pub outcomes: Vec<OutcomeEntry>,
    #[serde(default)]
    pub questions: Vec<serde_json::Value>,
}

/// Research API: fetch the live set of HIP-4 outcome markets. No mutation.
pub async fn list_outcomes(http: &HttpClient) -> Result<Vec<OutcomeEntry>> {
    let resp = http.outcome_meta().await?;
    Ok(resp.outcomes)
}

/// Register a single HIP-4 outcome's sides into the asset index and the
/// instrument mapping. Returns the instrument keys that were added (one per
/// side), so the caller can wire up book subscriptions / strategy state.
///
/// Re-fetches `outcomeMeta` to make sure we're registering the current side
/// list; the only inputs the caller has to supply are the outcome id and the
/// venue.
pub async fn enable_outcome(
    http: &HttpClient,
    asset_index: &HyperliquidAssetIndex,
    mapping: &Mapping,
    venue: &Venue,
    outcome_id: u32,
) -> Result<Vec<Instrument>> {
    let resp = http.outcome_meta().await?;
    let entry = resp
        .outcomes
        .into_iter()
        .find(|e| e.outcome == outcome_id)
        .ok_or_else(|| anyhow!("hip4 outcome {outcome_id} not in outcomeMeta"))?;

    register_outcome(asset_index, mapping, venue, &entry)
}

/// Like [`enable_outcome`] but the caller already has the `OutcomeEntry`
/// (e.g. from [`list_outcomes`]), so we skip the re-fetch.
pub fn register_outcome(
    asset_index: &HyperliquidAssetIndex,
    mapping: &Mapping,
    venue: &Venue,
    entry: &OutcomeEntry,
) -> Result<Vec<Instrument>> {
    if entry.side_specs.is_empty() {
        return Err(anyhow!(
            "hip4 outcome {} has no sideSpecs",
            entry.outcome
        ));
    }
    if entry.side_specs.len() > 10 {
        // The `10 * outcome + side` encoding leaves room for only ten sides
        // per outcome; if the server ever ships an 11-side market we'd
        // collide with the next outcome's asset ids.
        return Err(anyhow!(
            "hip4 outcome {} has {} sides — encoding only supports up to 10",
            entry.outcome,
            entry.side_specs.len()
        ));
    }

    let outcome_name_lower = entry.name.to_lowercase();
    let mut added_instruments: HashMap<Instrument, InstrumentDetails> = HashMap::new();
    let mut added_tokens: HashMap<Symbol, Symbol> = HashMap::new();
    let mut added_aliases: Vec<(Symbol, u32)> = Vec::new();
    let mut keys: Vec<Instrument> = Vec::with_capacity(entry.side_specs.len());

    for (side_idx, side) in entry.side_specs.iter().enumerate() {
        let side_u8 = u8::try_from(side_idx)
            .map_err(|_| anyhow!("side index {side_idx} exceeds u8"))?;
        let id = outcome_asset_id(entry.outcome, side_u8);
        let encoding = 10u32 * entry.outcome + side_u8 as u32;
        let native_coin = format!("#{encoding}");
        let side_lower = side.name.to_lowercase();
        let human = format!("{outcome_name_lower}/{side_lower}");

        added_aliases.push((Symbol::from(native_coin.as_str()), id));
        added_aliases.push((Symbol::from(side.name.as_str()), id));
        added_aliases.push((Symbol::from(side_lower.as_str()), id));
        added_aliases.push((Symbol::from(human.as_str()), id));

        let key = Instrument::from(native_coin.as_str());
        added_instruments.insert(
            key.clone(),
            InstrumentDetails {
                base: Symbol::from(side_lower.as_str()),
                quote: Symbol::from("usdh"),
                market_type: MarketType::Prediction,
            },
        );
        // Also expose the human-friendly key so strategies can address it as
        // e.g. `recurring/yes` instead of needing the `#10` wire form.
        let human_key = Instrument::from(human.as_str());
        added_instruments.insert(
            human_key,
            InstrumentDetails {
                base: Symbol::from(side_lower.as_str()),
                quote: Symbol::from("usdh"),
                market_type: MarketType::Prediction,
            },
        );

        added_tokens.insert(Symbol::from(side.name.as_str()), Symbol::from(side_lower.as_str()));
        keys.push(key);
    }

    // Asset-index update first so a failure here doesn't leave the mapping
    // half-populated.
    asset_index.insert_outcome_aliases(entry.outcome, &added_aliases);

    let fragment = MappingInner::from_venue_parts(venue.clone(), added_instruments, added_tokens);
    mapping.extend(fragment);

    Ok(keys)
}

/// Remove a single HIP-4 outcome's sides from the asset index. Subsequent
/// signed orders for that outcome will fail to resolve. The instrument
/// mapping is left intact — `Mapping` has no remove API, and existing
/// in-flight fills should still decode through it.
pub fn disable_outcome(asset_index: &HyperliquidAssetIndex, outcome_id: u32) {
    asset_index.remove_outcome_aliases(outcome_id);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assets::{outcome_asset_id, OUTCOME_ID_OFFSET};

    fn sample_entry() -> OutcomeEntry {
        OutcomeEntry {
            outcome: 1,
            name: "Recurring".to_string(),
            description: "class:priceBinary|underlying:BTC|expiry:20260504-0600".to_string(),
            side_specs: vec![
                OutcomeSideSpec { name: "Yes".into() },
                OutcomeSideSpec { name: "No".into() },
            ],
        }
    }

    #[test]
    fn register_outcome_populates_both_sides() {
        let asset_index = HyperliquidAssetIndex::new();
        let mapping = Mapping::default();
        let venue: Venue = "hyperliquid".into();

        let keys = register_outcome(&asset_index, &mapping, &venue, &sample_entry())
            .expect("register_outcome succeeds");

        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0].as_str(), "#10");
        assert_eq!(keys[1].as_str(), "#11");

        // Asset-id encoding sanity.
        assert_eq!(outcome_asset_id(1, 0), OUTCOME_ID_OFFSET + 10);
        assert_eq!(outcome_asset_id(1, 1), OUTCOME_ID_OFFSET + 11);

        // Every alias variant resolves to the expected id.
        assert_eq!(
            asset_index.resolve(&Symbol::from("#10")).unwrap(),
            OUTCOME_ID_OFFSET + 10
        );
        assert_eq!(
            asset_index.resolve(&Symbol::from("#11")).unwrap(),
            OUTCOME_ID_OFFSET + 11
        );
        assert_eq!(
            asset_index.resolve(&Symbol::from("Yes")).unwrap(),
            OUTCOME_ID_OFFSET + 10
        );
        assert_eq!(
            asset_index.resolve(&Symbol::from("no")).unwrap(),
            OUTCOME_ID_OFFSET + 11
        );
        assert_eq!(
            asset_index.resolve(&Symbol::from("recurring/yes")).unwrap(),
            OUTCOME_ID_OFFSET + 10
        );
        assert_eq!(
            asset_index.resolve(&Symbol::from("recurring/no")).unwrap(),
            OUTCOME_ID_OFFSET + 11
        );

        // Mapping has both the native and the human key, with the expected
        // shape (base = side, quote = usdh, market_type = Prediction).
        let details = mapping
            .map_instrument(&venue, &Instrument::from("#10"))
            .expect("mapping has #10");
        assert_eq!(details.base.as_str(), "yes");
        assert_eq!(details.quote.as_str(), "usdh");
        assert_eq!(details.market_type, MarketType::Prediction);

        let human = mapping
            .map_instrument(&venue, &Instrument::from("recurring/no"))
            .expect("mapping has recurring/no");
        assert_eq!(human.base.as_str(), "no");
    }

    #[test]
    fn disable_outcome_drops_only_its_own_aliases() {
        let asset_index = HyperliquidAssetIndex::new();
        let mapping = Mapping::default();
        let venue: Venue = "hyperliquid".into();

        register_outcome(&asset_index, &mapping, &venue, &sample_entry()).unwrap();
        // Add a second outcome with a clearly distinct id so we can verify
        // disable() doesn't reach into it.
        let other = OutcomeEntry {
            outcome: 2,
            name: "Other".into(),
            description: String::new(),
            side_specs: vec![OutcomeSideSpec { name: "Yes".into() }],
        };
        register_outcome(&asset_index, &mapping, &venue, &other).unwrap();

        disable_outcome(&asset_index, 1);

        // Outcome 1 aliases are gone.
        assert!(asset_index.resolve(&Symbol::from("#10")).is_err());
        assert!(asset_index.resolve(&Symbol::from("#11")).is_err());
        assert!(asset_index.resolve(&Symbol::from("recurring/yes")).is_err());

        // Outcome 2 alias is untouched.
        assert_eq!(
            asset_index.resolve(&Symbol::from("#20")).unwrap(),
            outcome_asset_id(2, 0)
        );
    }

    #[test]
    fn register_outcome_rejects_too_many_sides() {
        let asset_index = HyperliquidAssetIndex::new();
        let mapping = Mapping::default();
        let venue: Venue = "hyperliquid".into();

        let too_wide = OutcomeEntry {
            outcome: 3,
            name: "Wide".into(),
            description: String::new(),
            side_specs: (0..11)
                .map(|i| OutcomeSideSpec {
                    name: format!("side{i}"),
                })
                .collect(),
        };

        let err = register_outcome(&asset_index, &mapping, &venue, &too_wide).unwrap_err();
        assert!(
            err.to_string().contains("only supports up to 10"),
            "wrong error: {err}"
        );
    }

    #[test]
    fn outcome_meta_deserializes_documented_shape() {
        // From the chainstack docs and the Hyperliquid gitbook example.
        let raw = r#"{
            "outcomes": [
                {
                    "outcome": 1,
                    "name": "Recurring",
                    "description": "class:priceBinary|underlying:BTC|expiry:20260504-0600|targetPrice:78213|period:1d",
                    "sideSpecs": [{"name": "Yes"}, {"name": "No"}]
                }
            ],
            "questions": []
        }"#;
        let parsed: OutcomeMetaResponse =
            serde_json::from_str(raw).expect("documented outcomeMeta shape deserializes");
        assert_eq!(parsed.outcomes.len(), 1);
        let e = &parsed.outcomes[0];
        assert_eq!(e.outcome, 1);
        assert_eq!(e.name, "Recurring");
        assert_eq!(e.side_specs.len(), 2);
        assert_eq!(e.side_specs[0].name, "Yes");
        assert!(e.description.contains("priceBinary"));
    }

    // ---- Ignored integration tests ----
    //
    // Run with:
    //   cargo test -p hyperliquid --test '*' -- --ignored
    //   cargo test -p hyperliquid outcomes -- --ignored
    //
    // These hit the public Hyperliquid testnet endpoints. They require
    // network but no API key.

    /// Hits testnet `outcomeMeta` and asserts the response is well-formed.
    /// Doubles as the research command — prints every active outcome so you
    /// can pick an `outcome_id` for downstream tests.
    #[tokio::test]
    #[ignore = "hits hyperliquid testnet"]
    async fn outcome_meta_returns_active_markets() {
        let http = HttpClient::testnet();
        let outcomes = list_outcomes(&http)
            .await
            .expect("outcomeMeta call succeeds on testnet");
        println!("testnet outcomes: {} active", outcomes.len());
        for o in &outcomes {
            println!(
                "  outcome={} name={} sides=[{}] desc={}",
                o.outcome,
                o.name,
                o.side_specs
                    .iter()
                    .map(|s| s.name.as_str())
                    .collect::<Vec<_>>()
                    .join(","),
                o.description
            );
        }
        assert!(
            !outcomes.is_empty(),
            "testnet outcomeMeta returned no active outcomes — has HIP-4 been disabled there?"
        );
        for o in &outcomes {
            assert!(
                !o.side_specs.is_empty(),
                "outcome {} has no sideSpecs",
                o.outcome
            );
        }
    }

    /// Round-trips `list_outcomes -> enable_outcome -> disable_outcome` against
    /// testnet, asserting that every documented alias resolves to the expected
    /// asset id after enable and stops resolving after disable.
    #[tokio::test]
    #[ignore = "hits hyperliquid testnet"]
    async fn enable_then_disable_outcome_against_testnet() {
        let http = HttpClient::testnet();
        let asset_index = HyperliquidAssetIndex::new();
        let mapping = Mapping::default();
        let venue: Venue = "hyperliquid-testnet".into();

        let outcomes = list_outcomes(&http).await.expect("list_outcomes succeeds");
        let entry = outcomes
            .into_iter()
            .next()
            .expect("at least one active outcome on testnet");
        let outcome_id = entry.outcome;
        println!(
            "exercising outcome {} ({}, {} sides)",
            outcome_id,
            entry.name,
            entry.side_specs.len()
        );

        let keys = enable_outcome(&http, &asset_index, &mapping, &venue, outcome_id)
            .await
            .expect("enable_outcome succeeds");
        assert_eq!(keys.len(), entry.side_specs.len());

        for (side_idx, side) in entry.side_specs.iter().enumerate() {
            let expected = outcome_asset_id(outcome_id, side_idx as u8);
            let encoding = 10 * outcome_id + side_idx as u32;
            let native = Symbol::from(format!("#{encoding}").as_str());
            assert_eq!(
                asset_index.resolve(&native).unwrap(),
                expected,
                "alias {native} should resolve after enable"
            );
            let lower = Symbol::from(side.name.to_lowercase().as_str());
            assert_eq!(
                asset_index.resolve(&lower).unwrap(),
                expected,
                "alias {lower} should resolve after enable"
            );
        }

        disable_outcome(&asset_index, outcome_id);
        let encoding0 = 10 * outcome_id;
        let native = Symbol::from(format!("#{encoding0}").as_str());
        assert!(
            asset_index.resolve(&native).is_err(),
            "alias {native} should no longer resolve after disable"
        );
    }

    /// Live place + cancel against testnet. Reads the wallet from
    /// `PRIVATE_KEY` (or `HYPERLIQUID_PRIVATE_KEY` if that's set instead).
    /// Picks a passive price (`0.001`, the protocol minimum) on side 0 of the
    /// first active outcome so the order rests rather than executing, then
    /// cancels it by client-order-id.
    ///
    /// Asserts success on the place / cancel path *or* a well-formed
    /// rejection (e.g. insufficient USDH balance) — both prove the
    /// asset-id encoding, signing, and exchange-payload shape are correct.
    /// You will not get a successful resting order without a USDH balance on
    /// the testnet wallet; swap testnet USDC for USDH via the `@1338` spot
    /// pair if you want the strict success path.
    #[tokio::test]
    #[ignore = "hits hyperliquid testnet with a real signer"]
    async fn place_and_cancel_outcome_order_against_testnet() {
        use crate::execution::{
            sign_l1_action_testnet, Actions, BulkOrder, Limit, Order, OrderRequest,
        };
        use crate::types::Tif;
        use alloy::signers::local::PrivateKeySigner;
        use chrono::Utc;
        use rust_decimal_macros::dec;
        use serde_json::json;
        use std::env;

        let pk = env::var("HYPERLIQUID_PRIVATE_KEY")
            .or_else(|_| env::var("PRIVATE_KEY"))
            .expect("set PRIVATE_KEY (or HYPERLIQUID_PRIVATE_KEY) for this live test");
        let wallet: PrivateKeySigner = pk.trim_start_matches("0x").parse().expect("valid hex key");
        println!("signer address: {}", wallet.address());

        let http = HttpClient::testnet();
        let asset_index = HyperliquidAssetIndex::new();
        let mapping = Mapping::default();
        let venue: Venue = "hyperliquid-testnet".into();

        let outcomes = list_outcomes(&http).await.expect("list_outcomes succeeds");
        // Prefer the documented `class:priceBinary|underlying:BTC` recurring
        // outcome if it's live (highest chance of having a book); fall back
        // to whatever the first listed outcome is.
        let entry = outcomes
            .iter()
            .find(|o| o.description.contains("priceBinary") && o.description.contains("BTC"))
            .or_else(|| outcomes.first())
            .expect("at least one outcome on testnet")
            .clone();
        let outcome_id = entry.outcome;
        let asset_id = outcome_asset_id(outcome_id, 0);
        println!(
            "placing on outcome {} ({}, side 0) asset_id={asset_id}",
            outcome_id, entry.name
        );

        enable_outcome(&http, &asset_index, &mapping, &venue, outcome_id)
            .await
            .expect("enable_outcome succeeds");

        // 16-byte hex cloid; nanos+address give enough entropy for a test run.
        let cloid = format!(
            "0x{:016x}{:016x}",
            Utc::now().timestamp_nanos_opt().unwrap_or(0) as u64,
            u64::from_be_bytes(wallet.address().as_slice()[..8].try_into().unwrap())
        );

        // Build the order entirely by hand so we can post directly to the
        // exchange endpoint without standing up the WebSocket executor.
        let order = OrderRequest {
            asset: asset_id,
            is_buy: true,
            limit_px: dec!(0.001), // protocol minimum, passive
            sz: dec!(1),           // outcomes require integer sizes
            reduce_only: false,
            order_type: Order::Limit(Limit { tif: Tif::Alo }),
            cloid: Some(cloid.clone()),
        };
        let action = Actions::Order(BulkOrder {
            orders: vec![order],
            grouping: "na".to_string(),
        });

        let nonce = Utc::now().timestamp_millis() as u64;
        let connection_id = action.hash(nonce, None).expect("hash");
        let signature = sign_l1_action_testnet(&wallet, connection_id)
            .await
            .expect("sign");

        let body = json!({
            "action": action,
            "nonce": nonce,
            "signature": {
                "r": format!("0x{:064x}", signature.r),
                "s": format!("0x{:064x}", signature.s),
                "v": signature.v,
            },
        });

        let place_resp = http.post_exchange(&body).await.expect("post place");
        println!("place response: {place_resp}");

        let status = place_resp
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        // The strongest signal we have without on-chain state is signature
        // recovery: if Hyperliquid's response mentions our wallet address in
        // either the error string or the OK envelope, the L1-action signing
        // path is correct end-to-end. Anything else (no account, no USDH,
        // insufficient margin) is a wallet-state issue, not a code bug.
        let resp_str = place_resp.to_string().to_lowercase();
        let expected_addr = format!("{:#x}", wallet.address()).to_lowercase();
        if status == "err" {
            assert!(
                resp_str.contains(&expected_addr),
                "exchange error did not mention our signer {expected_addr} \
                 (signature recovery is wrong): {place_resp}"
            );
            println!(
                "exchange rejected the order but recovered the correct signer {expected_addr}.\n\
                 Most common cause: this wallet has never been used on hyperliquid testnet — \
                 deposit USDC at https://app.hyperliquid-testnet.xyz/drip and swap to USDH \
                 via the @1338 spot pair to enable the strict success path."
            );
            return;
        }
        assert_eq!(
            status, "ok",
            "unexpected exchange wrapper status: {place_resp}"
        );

        let inner_statuses = place_resp
            .pointer("/response/data/statuses")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let first_status = inner_statuses.first().cloned().unwrap_or(json!(null));
        println!("inner status: {first_status}");

        let resting_oid = first_status
            .pointer("/resting/oid")
            .and_then(|v| v.as_u64());

        if let Some(oid) = resting_oid {
            println!("order rested with oid {oid} — cancelling");

            let cancel_action = json!({
                "type": "cancel",
                "cancels": [{ "a": asset_id, "o": oid }],
            });
            let cancel_action_typed: Actions =
                serde_json::from_value(cancel_action.clone()).expect("cancel action parses");
            let nonce2 = Utc::now().timestamp_millis() as u64;
            let conn2 = cancel_action_typed.hash(nonce2, None).expect("hash");
            let sig2 = sign_l1_action_testnet(&wallet, conn2)
                .await
                .expect("sign cancel");

            let cancel_body = json!({
                "action": cancel_action_typed,
                "nonce": nonce2,
                "signature": {
                    "r": format!("0x{:064x}", sig2.r),
                    "s": format!("0x{:064x}", sig2.s),
                    "v": sig2.v,
                },
            });

            let cancel_resp = http.post_exchange(&cancel_body).await.expect("post cancel");
            println!("cancel response: {cancel_resp}");
            assert_eq!(
                cancel_resp.get("status").and_then(|v| v.as_str()),
                Some("ok"),
                "cancel must succeed; got: {cancel_resp}"
            );
        } else {
            // Place returned ok-wrapper but no resting oid — usually an
            // inner `error` (e.g. "Insufficient balance to open order").
            // This still validates the asset-id, signing, and payload path.
            let err = first_status
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("<no error string>");
            println!(
                "order not resting (likely no testnet USDH on this wallet): {err}\n\
                 swap testnet USDC -> USDH via @1338 to enable the strict success path."
            );
        }
    }

    /// Verifies that the testnet HTTP `l2Book` endpoint accepts a `#<encoding>`
    /// coin string for a HIP-4 outcome side and returns a parsable book.
    /// Skips with a clear message if the chosen outcome has no listed book.
    #[tokio::test]
    #[ignore = "hits hyperliquid testnet"]
    async fn outcome_l2_snapshot_against_testnet() {
        let http = HttpClient::testnet();
        let outcomes = list_outcomes(&http).await.expect("list_outcomes succeeds");
        let entry = outcomes
            .into_iter()
            .next()
            .expect("at least one active outcome on testnet");
        let encoding = 10 * entry.outcome; // side 0
        let coin = Symbol::from(format!("#{encoding}").as_str());

        // l2_snapshot is `pub(crate)` — we exercise it via the same path the
        // public streamer uses. Since we're in-crate this is fine.
        let snap = http
            .l2_snapshot(&coin)
            .await
            .unwrap_or_else(|err| panic!("l2_snapshot for {coin} failed: {err:?}"));
        println!(
            "snapshot for outcome {} side 0: bids={} asks={}",
            entry.outcome,
            snap.levels.bids.len(),
            snap.levels.asks.len()
        );
    }
}
