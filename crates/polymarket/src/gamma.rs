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
        // Gamma caps page size at 500; stay below by default. Callers can
        // raise `limit` above 500 and we'll paginate, but most users don't
        // need that.
        let mut out: Vec<PredictionOutcome> = Vec::with_capacity(limit);
        let mut offset = 0usize;
        let page_size = cmp::min(limit, 500);

        while out.len() < limit {
            // `order=volume24hr&ascending=false` makes the cap meaningful: the
            // first N markets we pull are the most-active ones, not whatever
            // Gamma happens to return in insertion order.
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

        // Gamma orders by `volume24hr`, which drifts between page fetches, so
        // offset pagination can surface the same market on two pages. Dedup by
        // instrument (keeping the first, highest-volume occurrence) so we don't
        // carry duplicate outcomes into the mapping / token index / metadata.
        let mut seen = HashSet::with_capacity(out.len());
        out.retain(|o| seen.insert(o.instrument.clone()));

        Ok(out)
    }

    /// Fetch a specific set of markets by `condition_id` and convert to
    /// outcomes. Used by the runtime "add this market to the engine"
    /// endpoint — the UI sends just the `condition_ids` it wants and we
    /// pull fresh data from Gamma rather than trusting stale fields the
    /// browser carried around.
    pub async fn fetch_by_condition_ids(
        &self,
        condition_ids: &[String],
    ) -> Result<Vec<PredictionOutcome>> {
        if condition_ids.is_empty() {
            return Ok(Vec::new());
        }
        let url = format!("{}/markets", self.base_url.trim_end_matches('/'));
        // Gamma supports repeated `condition_ids` query params for batched
        // lookup. Limit kept generous; if a caller requests >500 ids we
        // page (rare).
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

    /// Free-text search against Gamma's public-search endpoint. Returns the
    /// top-`limit` outcomes whose event/market title matches `query`. Useful
    /// when the startup catalogue (capped at `max_markets`) doesn't contain a
    /// market the user wants to inspect — they can search for it by name in
    /// English instead of guessing the slug.
    ///
    /// The search response groups markets under `events`; we flatten to
    /// outcomes the same way `discover_outcomes` does.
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

    /// Like [`search_outcomes`] but tags each outcome with its Gamma event
    /// slug (e.g. `btc-updown-5m-1782389700`). The slug — not the title —
    /// carries the series/cadence, so `track` rules use it to isolate, say,
    /// the 5-minute BTC up/down series from the 15m / 4h / daily ones that
    /// share the title "Bitcoin Up or Down …".
    pub async fn search_outcomes_tagged(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<(String, PredictionOutcome)>> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        // `limit_per_type` is what the search endpoint understands; cap at 500.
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
                // Skip resolved/closed and resolution-pending markets —
                // they're noisy in search and not actionable.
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
    #[serde(default)]
    active: Option<bool>,
    #[serde(default)]
    closed: Option<bool>,
    /// Stringified JSON array like `"[\"proposed\",\"disputed\"]"`. Non-empty
    /// means the market is in UMA resolution flow — Polymarket still flags
    /// `active=true&acceptingOrders=true` but realistically nobody is going to
    /// trade against an outcome that's pending dispute. We treat these as
    /// non-live and skip them.
    #[serde(rename = "umaResolutionStatuses", default)]
    uma_resolution_statuses: Option<String>,
}

/// True if the market is in UMA resolution flow (proposed / disputed). These
/// stay `active=true` in Gamma but aren't actually tradable, so we skip them
/// in both discovery and search.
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

/// Shape of `GET /public-search?q=...`. Only the fields we need.
#[derive(Debug, Deserialize)]
struct GammaSearchResponse {
    #[serde(default)]
    events: Option<Vec<GammaSearchEvent>>,
}

#[derive(Debug, Deserialize)]
struct GammaSearchEvent {
    /// Event slug, e.g. `btc-updown-5m-1782389700`. The series + cadence live
    /// here, not in the (human) title, so it's what `track` rules filter on.
    #[serde(default)]
    slug: Option<String>,
    #[serde(default)]
    markets: Option<Vec<GammaMarket>>,
}
