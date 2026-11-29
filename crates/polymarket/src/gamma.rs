use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use prediction_markets::{
    build_instrument_slug, ConditionId, OutcomeSide, PredictionOutcome, ResolutionSource, TokenId,
};
use rengine_types::Instrument;
use rust_decimal::Decimal;
use serde::Deserialize;
use std::{cmp, collections::HashSet, str::FromStr, time::Duration};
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


        let mut out: Vec<PredictionOutcome> = Vec::with_capacity(limit);
        let mut offset = 0usize;
        let page_size = cmp::min(limit, 500);

        while out.len() < limit {


            let url = format!(
                "{}/markets?active=true&closed=false&archived=false&order=volume24hr&ascending=false&limit={}&offset={}",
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
                if is_in_resolution(&market) {
                    continue;
                }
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


        let mut seen = HashSet::with_capacity(out.len());
        out.retain(|o| seen.insert(o.instrument.clone()));

        Ok(out)
    }


    pub async fn fetch_by_condition_ids(
        &self,
        condition_ids: &[String],
    ) -> Result<Vec<PredictionOutcome>> {
        if condition_ids.is_empty() {
            return Ok(Vec::new());
        }
        let url = format!("{}/markets", self.base_url.trim_end_matches('/'));


        let mut out: Vec<PredictionOutcome> = Vec::with_capacity(condition_ids.len() * 2);
        for chunk in condition_ids.chunks(100) {
            let mut query: Vec<(&str, String)> = chunk
                .iter()
                .map(|id| ("condition_ids", id.clone()))
                .collect();
            query.push(("limit", chunk.len().to_string()));
            let resp = self
                .client
                .get(&url)
                .query(&query)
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
            for market in markets {
                if let Err(err) = push_outcomes(&market, &mut out) {
                    warn!(?err, market = %market.condition_id.as_deref().unwrap_or("?"), "skipping unparseable gamma market");
                }
            }
        }
        Ok(out)
    }


    pub async fn search_outcomes(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<PredictionOutcome>> {
        Ok(self
            .search_outcomes_tagged(query, limit)
            .await?
            .into_iter()
            .map(|(_slug, outcome)| outcome)
            .collect())
    }


    pub async fn search_outcomes_tagged(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<(String, PredictionOutcome)>> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }

        let per_type = cmp::min(limit.max(1), 500);
        let url = format!("{}/public-search", self.base_url.trim_end_matches('/'));
        let per_type_str = per_type.to_string();
        let resp = self
            .client
            .get(&url)
            .query(&[
                ("q", trimmed),
                ("limit_per_type", per_type_str.as_str()),
                ("events_status", "active"),
            ])
            .send()
            .await
            .with_context(|| format!("GET {url}"))?;
        let status = resp.status();
        let body = resp.text().await.context("gamma search body")?;
        if !status.is_success() {
            anyhow::bail!("gamma search {status}: {body}");
        }
        let parsed: GammaSearchResponse = serde_json::from_str(&body)
            .with_context(|| format!("decode gamma search ({} bytes)", body.len()))?;

        let mut out: Vec<(String, PredictionOutcome)> = Vec::new();
        for event in parsed.events.unwrap_or_default() {
            let slug = event.slug.unwrap_or_default();
            for market in event.markets.unwrap_or_default() {


                if market.closed.unwrap_or(false) || !market.active.unwrap_or(true) {
                    continue;
                }
                if is_in_resolution(&market) {
                    continue;
                }
                let mut market_outcomes: Vec<PredictionOutcome> = Vec::new();
                if let Err(err) = push_outcomes(&market, &mut market_outcomes) {
                    warn!(?err, market = %market.condition_id.as_deref().unwrap_or("?"), "skipping unparseable gamma search market");
                }
                for outcome in market_outcomes {
                    out.push((slug.clone(), outcome));
                    if out.len() >= limit {
                        return Ok(out);
                    }
                }
            }
        }
        Ok(out)
    }
}

fn push_outcomes(market: &GammaMarket, out: &mut Vec<PredictionOutcome>) -> Result<()> {
    let condition_id = market
        .condition_id
        .as_deref()
        .context("missing condition_id")?;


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


    let quote = smol_str::SmolStr::from("usdc");

    let question = market.question.as_deref().unwrap_or("");

    for (idx, (token_id, label)) in token_ids.iter().zip(outcomes.iter()).enumerate() {
        let side = classify_side(label, idx, outcomes.len());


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
    #[serde(default)]
    active: Option<bool>,
    #[serde(default)]
    closed: Option<bool>,


    #[serde(rename = "umaResolutionStatuses", default)]
    uma_resolution_statuses: Option<String>,
}


fn is_in_resolution(market: &GammaMarket) -> bool {
    let Some(raw) = market.uma_resolution_statuses.as_deref() else {
        return false;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "[]" {
        return false;
    }
    serde_json::from_str::<Vec<String>>(trimmed)
        .map(|v| !v.is_empty())
        .unwrap_or(false)
}


#[derive(Debug, Deserialize)]
struct GammaSearchResponse {
    #[serde(default)]
    events: Option<Vec<GammaSearchEvent>>,
}

#[derive(Debug, Deserialize)]
struct GammaSearchEvent {


    #[serde(default)]
    slug: Option<String>,
    #[serde(default)]
    markets: Option<Vec<GammaMarket>>,
}
