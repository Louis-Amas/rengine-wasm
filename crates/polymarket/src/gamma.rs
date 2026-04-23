//! Gamma catalogue client. Minimal: just what the engine needs to turn the
//! Polymarket market list into [`PredictionOutcome`]s so downstream code
//! (mapping + `market_metadata` rows) has something to chew on.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use prediction_markets::{
    build_instrument_slug, ConditionId, OutcomeSide, PredictionOutcome, ResolutionSource, TokenId,
};
use rengine_types::Instrument;
use rust_decimal::Decimal;
use serde::Deserialize;
use std::{cmp, str::FromStr, time::Duration};
use tracing::warn;

#[derive(Debug)]
pub struct GammaClient {
    base_url: String,
    client: reqwest::Client,
}

impl GammaClient {
    pub fn new(base_url: String) -> Self {
        Self {
            base_url,
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(15))
                .build()
                .expect("reqwest client"),
        }
    }

    pub async fn discover_outcomes(&self, limit: usize) -> Result<Vec<PredictionOutcome>> {
        // Gamma caps page size at 500; stay below by default. Callers can
        // raise `limit` above 500 and we'll paginate, but most users don't
        // need that.
        let mut out: Vec<PredictionOutcome> = Vec::with_capacity(limit);
        let mut offset = 0usize;
        let page_size = cmp::min(limit, 500);

        while out.len() < limit {
            let url = format!(
                "{}/markets?active=true&closed=false&archived=false&limit={}&offset={}",
                self.base_url.trim_end_matches('/'),
                page_size,
                offset
            );
            let resp = self
                .client
                .get(&url)
                .send()
                .await
                .with_context(|| format!("GET {url}"))?;
            let status = resp.status();
            let body = resp.text().await.context("gamma body")?;
            if !status.is_success() {
                anyhow::bail!("gamma {status}: {body}");
            }
            let markets: Vec<GammaMarket> = serde_json::from_str(&body)
                .with_context(|| format!("decode gamma body ({} bytes)", body.len()))?;
            let fetched = markets.len();
            for market in markets {
                if let Err(err) = push_outcomes(&market, &mut out) {
                    warn!(?err, market = %market.condition_id.as_deref().unwrap_or("?"), "skipping unparseable gamma market");
                }
                if out.len() >= limit {
                    break;
                }
            }
            if fetched < page_size {
                break;
            }
            offset += fetched;
        }

        Ok(out)
    }
}

fn push_outcomes(market: &GammaMarket, out: &mut Vec<PredictionOutcome>) -> Result<()> {
    let condition_id = market
        .condition_id
        .as_deref()
        .context("missing condition_id")?;
    // Gamma publishes token ids as a stringified JSON array for historical
    // reasons. Same for outcomes labels.
    let token_ids: Vec<String> = parse_json_string_array(&market.clob_token_ids)?;
    let outcomes: Vec<String> = parse_json_string_array(&market.outcomes)?;
    if token_ids.len() != outcomes.len() || token_ids.is_empty() {
        anyhow::bail!(
            "token_ids ({}) / outcomes ({}) length mismatch",
            token_ids.len(),
            outcomes.len()
        );
    }

    let expiry = market
        .end_date_iso
        .as_deref()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc));

    let resolution_source = Some(ResolutionSource::Uma);

    // Polymarket trades everything against USDC on Polygon. Keep the quote
    // consistent with the other venues ("usdc" lowercase) so balance
    // tracking doesn't split between `USDC` and `usdc`.
    let quote = smol_str::SmolStr::from("usdc");

    let question = market.question.as_deref().unwrap_or("");

    for (idx, (token_id, label)) in token_ids.iter().zip(outcomes.iter()).enumerate() {
        let side = classify_side(label, idx, outcomes.len());
        // Slug-form instrument: `<question>-<outcome>-<cond_id_prefix>`. Makes
        // the key grep-friendly for LLMs (MCP's token matcher splits on `-`)
        // and for humans reading configs, while the short cond-id suffix
        // preserves stability across catalogue refreshes — enabling/
        // disabling doesn't churn on cosmetic question edits because the
        // suffix still matches.
        let instrument: Instrument =
            build_instrument_slug(question, label, side, idx, condition_id).into();

        out.push(PredictionOutcome {
            condition_id: ConditionId::from(condition_id),
            token_id: TokenId::from(token_id.as_str()),
            side,
            instrument,
            quote: quote.clone(),
            question: market.question.clone().unwrap_or_default(),
            outcome_label: label.clone(),
            expiry,
            resolution_source: resolution_source.clone(),
            quote_volume_24h: market
                .volume_24hr
                .and_then(|v| Decimal::from_str(&v.to_string()).ok()),
            open_interest: None,
        });
    }

    Ok(())
}

/// `["0xaa","0xbb"]` strings are stringly-typed by Gamma. Parse twice.
fn parse_json_string_array(raw: &Option<String>) -> Result<Vec<String>> {
    let Some(raw) = raw.as_deref() else {
        return Ok(Vec::new());
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let parsed: Vec<String> =
        serde_json::from_str(trimmed).with_context(|| format!("parse array {trimmed}"))?;
    Ok(parsed)
}

fn classify_side(label: &str, idx: usize, count: usize) -> OutcomeSide {
    if count == 2 {
        let lower = label.to_ascii_lowercase();
        if lower == "yes" || lower == "true" {
            return OutcomeSide::Yes;
        }
        if lower == "no" || lower == "false" {
            return OutcomeSide::No;
        }
        // Binary but non-Yes/No (e.g. "Harris" / "Trump"): first outcome
        // gets Yes by convention, second No. Human-readable label is
        // preserved in `outcome_label`.
        return if idx == 0 {
            OutcomeSide::Yes
        } else {
            OutcomeSide::No
        };
    }
    OutcomeSide::Other
}

#[derive(Debug, Deserialize)]
struct GammaMarket {
    #[serde(rename = "conditionId")]
    condition_id: Option<String>,
    question: Option<String>,
    #[serde(rename = "clobTokenIds")]
    clob_token_ids: Option<String>,
    outcomes: Option<String>,
    #[serde(rename = "endDateIso")]
    end_date_iso: Option<String>,
    #[serde(rename = "volume24hr")]
    volume_24hr: Option<f64>,
}
