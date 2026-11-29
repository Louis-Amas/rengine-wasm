use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rengine_types::{db::MarketMetadataDb, Instrument, MappingInner, Venue};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use smol_str::SmolStr;


#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeSide {
    Yes,
    No,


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


#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ConditionId(pub SmolStr);

impl From<&str> for ConditionId {
    fn from(s: &str) -> Self {
        Self(SmolStr::from(s))
    }
}


#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TokenId(pub SmolStr);

impl From<&str> for TokenId {
    fn from(s: &str) -> Self {
        Self(SmolStr::from(s))
    }
}


#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "source", rename_all = "snake_case")]
pub enum ResolutionSource {

    Uma,

    Chainlink(String),

    Manual(String),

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


#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PredictionOutcome {
    pub condition_id: ConditionId,
    pub token_id: TokenId,
    pub side: OutcomeSide,


    pub instrument: Instrument,

    pub quote: SmolStr,

    pub question: String,


    pub outcome_label: String,
    pub expiry: Option<DateTime<Utc>>,
    pub resolution_source: Option<ResolutionSource>,

    pub quote_volume_24h: Option<Decimal>,

    pub open_interest: Option<Decimal>,
}


#[async_trait]
pub trait PredictionMarketReader: Send + Sync {


    async fn discover_outcomes(&self) -> Result<Vec<PredictionOutcome>>;
}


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


fn short_condition_id(cond: &str, len: usize) -> &str {
    let trimmed = cond.strip_prefix("0x").unwrap_or(cond);
    let end = trimmed
        .char_indices()
        .nth(len)
        .map(|(i, _)| i)
        .unwrap_or(trimmed.len());
    &trimmed[..end]
}
