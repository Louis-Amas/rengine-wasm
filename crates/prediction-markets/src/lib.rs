//! Shared abstractions for prediction-market venues (Polymarket today,
//! Kalshi / Limitless / Thales tomorrow). The goal is that a new venue crate
//! only has to implement these traits + the engine's `PublicExchangeReader`
//! to light up in the trader — mapping, outcome semantics, and metadata
//! shapes live here so downstream code doesn't have to special-case each
//! venue.
//!
//! Non-goals: this crate deliberately does **not** try to unify order flow
//! or execution. Each venue's CLOB / AMM is different enough that a single
//! trait would leak abstractions. Execution still goes through the engine's
//! `ExchangeExecution` trait.

use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rengine_types::{db::MarketMetadataDb, Instrument, MappingInner, Venue};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use smol_str::SmolStr;

/// Which side of a binary (yes/no) outcome a token represents. Multi-outcome
/// markets (e.g. "which candidate wins") are modelled as one `OutcomeSide`
/// per outcome with a human-readable label stored alongside in the
/// `MarketMetadataDb::extra_json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeSide {
    Yes,
    No,
    /// Multi-outcome markets use this variant; the real label lives in
    /// `extra_json.outcome_label`.
    Other,
}

impl OutcomeSide {
    pub const fn as_slug(self) -> &'static str {
        match self {
            Self::Yes => "yes",
            Self::No => "no",
            Self::Other => "other",
        }
    }
}

/// Opaque identifier for a resolvable condition — e.g. the Polymarket
/// `condition_id`, a Kalshi series ticker, etc. We keep it as a string because
/// every venue's encoding is different (0x-hex, KSHS/TICKER, UUIDs).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ConditionId(pub SmolStr);

impl From<&str> for ConditionId {
    fn from(s: &str) -> Self {
        Self(SmolStr::from(s))
    }
}

/// On-venue tradable token (ERC-1155 token id on Polymarket, order book id
/// on Kalshi, etc). Stored as a string for the same reason as
/// [`ConditionId`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TokenId(pub SmolStr);

impl From<&str> for TokenId {
    fn from(s: &str) -> Self {
        Self(SmolStr::from(s))
    }
}

/// Canonical descriptor for what resolves a market. Not exhaustive — the
/// `Other(_)` escape hatch carries whatever free-form tag a venue publishes
/// so we don't have to gate new variants on this enum growing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "source", rename_all = "snake_case")]
pub enum ResolutionSource {
    /// UMA Optimistic Oracle — the default Polymarket source.
    Uma,
    /// Chainlink feed keyed by pair / aggregator address.
    Chainlink(String),
    /// Operator-resolved (Kalshi's compliance desk, etc.).
    Manual(String),
    /// Anything else the venue reports verbatim.
    Other(String),
}

impl ResolutionSource {
    pub fn as_tag(&self) -> String {
        match self {
            Self::Uma => "uma".into(),
            Self::Chainlink(s) => format!("chainlink:{s}"),
            Self::Manual(s) => format!("manual:{s}"),
            Self::Other(s) => s.clone(),
        }
    }
}

/// Per-outcome descriptor produced by a venue's discovery step. The engine
/// turns these into `InstrumentDetails` + `MarketMetadataDb` rows: the
/// former feeds the instrument mapping (so strategies see canonical keys
/// like `trump-wins-2028-yes-f3a24b91/usdc-prediction`, built via
/// [`build_instrument_slug`]), the latter populates the metadata table.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PredictionOutcome {
    pub condition_id: ConditionId,
    pub token_id: TokenId,
    pub side: OutcomeSide,
    /// Canonical instrument key this outcome resolves to (what
    /// `InstrumentDetails::key()` would produce). Keeping the key derivation
    /// inside each venue lets them tweak casing / prefixes without touching
    /// the engine.
    pub instrument: Instrument,
    /// Quote asset — USDC today on Polymarket, can differ on others.
    pub quote: SmolStr,
    /// Human-readable market question. Stored verbatim in `extra_json`.
    pub question: String,
    /// Free-form outcome label (e.g. "Harris", "Trump", "Yes"). Useful when
    /// `side == Other`.
    pub outcome_label: String,
    pub expiry: Option<DateTime<Utc>>,
    pub resolution_source: Option<ResolutionSource>,
    /// Cumulative 24h volume in quote units.
    pub quote_volume_24h: Option<Decimal>,
    /// Open interest in base units.
    pub open_interest: Option<Decimal>,
}

/// Trait implemented by each prediction-market venue's public adapter. Kept
/// intentionally narrow: discovery + metadata refresh. Order flow stays on
/// the engine's `ExchangeExecution` trait.
#[async_trait]
pub trait PredictionMarketReader: Send + Sync {
    /// Query the venue, return every outcome it wants the engine to know
    /// about. Typically called once at startup (via
    /// [`discover_mapping_from_outcomes`]) and periodically for refresh.
    async fn discover_outcomes(&self) -> Result<Vec<PredictionOutcome>>;
}

/// Helper: build a [`MappingInner`] fragment + the matching
/// [`MarketMetadataDb`] rows from a flat list of
/// [`PredictionOutcome`]s. Venues call this from their own
/// `discover_mapping` / `fetch_market_metadata` code so they don't each
/// reimplement the conversion.
///
/// The canonical base mirrors `outcome.instrument` (produced by
/// [`build_instrument_slug`] in practice), so strategies reference
/// prediction markets with human-readable keys like
/// `trump-wins-2028-yes-f3a24b91/usdc-prediction` — same shape as
/// `BTC/USDC-perp`.
pub fn mapping_and_metadata_from_outcomes(
    venue: Venue,
    outcomes: &[PredictionOutcome],
) -> (MappingInner, Vec<MarketMetadataDb>) {
    use rengine_types::{InstrumentDetails, MarketType, Symbol};
    use std::collections::HashMap;

    let now = Utc::now();
    let mut instruments: HashMap<Instrument, InstrumentDetails> = HashMap::new();
    let tokens: HashMap<Symbol, Symbol> = HashMap::new();
    let mut metadata = Vec::with_capacity(outcomes.len());

    for outcome in outcomes {
        // Canonical base == the venue-native instrument. The venue chose the
        // slug (via `build_instrument_slug`) to be both stable (cond-id
        // suffix) and human-readable (question + outcome prefix); re-using it
        // as the base keeps `native` and `canonical` aligned so strategies
        // and MCP tools see the same key.
        let base = Symbol::from(outcome.instrument.as_str());
        let quote = Symbol::from(outcome.quote.as_str());
        let details = InstrumentDetails {
            base,
            quote,
            market_type: MarketType::Prediction,
        };
        instruments.insert(outcome.instrument.clone(), details);

        let extra = serde_json::json!({
            "condition_id": outcome.condition_id.0,
            "token_id": outcome.token_id.0,
            "outcome_label": outcome.outcome_label,
            "question": outcome.question,
            "side": outcome.side.as_slug(),
        });
        metadata.push(MarketMetadataDb {
            venue: venue.clone(),
            instrument: outcome.instrument.clone(),
            market_type: MarketType::Prediction,
            base_volume_24h: None,
            quote_volume_24h: outcome.quote_volume_24h,
            open_interest: outcome.open_interest,
            expiry: outcome.expiry,
            resolution_source: outcome
                .resolution_source
                .as_ref()
                .map(ResolutionSource::as_tag),
            extra_json: extra.to_string(),
            updated_at: now,
        });
    }

    (
        MappingInner::from_venue_parts(venue, instruments, tokens),
        metadata,
    )
}

/// Build a stable, LLM-friendly instrument slug for a prediction-market
/// outcome. The shape is `<question-slug>-<outcome>-<cond_id_prefix>` —
/// enough of the question to be greppable, the outcome side in plain text,
/// and a short condition-id suffix so stability survives question rewording.
///
/// Example: question `"Will Trump win the 2028 election?"`, side `Yes`,
/// condition `0xf3a24b91...` → `trump-win-2028-election-yes-f3a24b91`.
///
/// The result is safe to use as an [`Instrument`] base; callers feed it into
/// `PredictionOutcome::instrument` and the mapping helper reuses it as the
/// canonical base.
pub fn build_instrument_slug(
    question: &str,
    outcome_label: &str,
    side: OutcomeSide,
    idx: usize,
    condition_id: &str,
) -> String {
    const MAX_QUESTION_LEN: usize = 40;
    const MAX_LABEL_LEN: usize = 16;
    const COND_SUFFIX_LEN: usize = 8;

    let q = slugify(question, MAX_QUESTION_LEN);
    let outcome = match side {
        OutcomeSide::Yes => "yes".to_string(),
        OutcomeSide::No => "no".to_string(),
        OutcomeSide::Other => {
            let s = slugify(outcome_label, MAX_LABEL_LEN);
            if s.is_empty() {
                format!("o{idx}")
            } else {
                s
            }
        }
    };
    let suffix = short_condition_id(condition_id, COND_SUFFIX_LEN);

    // If the question slug is empty (e.g. the venue gave us no prose), fall
    // back to the full cond-id so the instrument is still unique.
    let question_part = if q.is_empty() {
        condition_id.trim_start_matches("0x").to_string()
    } else {
        q
    };

    let mut parts = Vec::with_capacity(3);
    parts.push(question_part);
    parts.push(outcome);
    if !suffix.is_empty() {
        parts.push(suffix.to_string());
    }
    parts.join("-")
}

/// Lowercase ASCII slug: letters + digits preserved, everything else becomes
/// a `-`, consecutive dashes collapsed, trimmed, then hard-truncated to
/// `max_len`.
pub fn slugify(input: &str, max_len: usize) -> String {
    let mut out = String::with_capacity(input.len().min(max_len));
    let mut last_dash = true;
    for ch in input.chars() {
        if out.len() >= max_len {
            break;
        }
        let c = ch.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() {
            out.push(c);
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

/// First `len` hex chars of a condition id, skipping any `0x` prefix. Empty
/// if the id itself is empty.
fn short_condition_id(cond: &str, len: usize) -> &str {
    let trimmed = cond.strip_prefix("0x").unwrap_or(cond);
    let end = trimmed
        .char_indices()
        .nth(len)
        .map(|(i, _)| i)
        .unwrap_or(trimmed.len());
    &trimmed[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugify_drops_punctuation_and_collapses_dashes() {
        assert_eq!(
            slugify("Will Trump win the 2028 election?", 40),
            "will-trump-win-the-2028-election"
        );
        assert_eq!(slugify("  spaces   everywhere   ", 40), "spaces-everywhere");
        assert_eq!(slugify("", 40), "");
        assert_eq!(slugify("---", 40), "");
    }

    #[test]
    fn slugify_truncates_at_limit() {
        // Truncation is hard — callers pick limits that don't split words
        // too aggressively.
        let s = slugify("an extremely long question that goes on and on", 10);
        assert!(s.len() <= 10);
        assert!(!s.ends_with('-'));
    }

    #[test]
    fn build_slug_yes_no_with_short_cond() {
        let slug = build_instrument_slug(
            "Will Trump win the 2028 election?",
            "Yes",
            OutcomeSide::Yes,
            0,
            "0xf3a24b911234567890",
        );
        assert_eq!(slug, "will-trump-win-the-2028-election-yes-f3a24b91");
    }

    #[test]
    fn build_slug_other_uses_label() {
        let slug = build_instrument_slug(
            "Who wins the election?",
            "Kamala Harris",
            OutcomeSide::Other,
            2,
            "0xdeadbeefcafebabe",
        );
        assert_eq!(slug, "who-wins-the-election-kamala-harris-deadbeef");
    }

    #[test]
    fn build_slug_other_falls_back_to_index_on_empty_label() {
        let slug = build_instrument_slug(
            "Multi-outcome market",
            "",
            OutcomeSide::Other,
            3,
            "abc123ff",
        );
        assert_eq!(slug, "multi-outcome-market-o3-abc123ff");
    }

    #[test]
    fn build_slug_falls_back_to_cond_when_no_question() {
        let slug = build_instrument_slug("", "Yes", OutcomeSide::Yes, 0, "0xf3a24b91aa");
        assert_eq!(slug, "f3a24b91aa-yes-f3a24b91");
    }
}
