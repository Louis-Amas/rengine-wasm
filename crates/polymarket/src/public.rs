use crate::{config::PolymarketPublicConfig, gamma::GammaClient, ws::PolymarketPublicStreamer};
use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use parking_lot::RwLock;
use prediction_markets::{
    mapping_and_metadata_from_outcomes, slugify, PredictionMarketReader, PredictionOutcome,
};
use rengine_interfaces::PublicExchangeReader;
use rengine_non_wasm_types::{ChangesTx, MarketDataRegistry};
use rengine_types::{
    db::MarketMetadataDb, Action, Instrument, Level, Mapping, MarketSpec, MarketType, OrderBook,
    Symbol, TopBookUpdate, Venue, VenueBookKey,
};


fn parse_series_slug(slug: &str) -> Option<(&str, DateTime<Utc>)> {
    let (prefix, ts) = slug.rsplit_once('-')?;
    let unix: i64 = ts.parse().ok()?;


    if unix < 1_000_000_000 {
        return None;
    }
    let start = DateTime::<Utc>::from_timestamp(unix, 0)?;
    Some((prefix, start))
}


fn compact_stamp(dt: DateTime<Utc>) -> String {
    dt.format("%Y%m%dt%H%M%Sz").to_string()
}


fn time_alias_base(slug: &str, outcome_label: &str) -> Option<String> {
    let (prefix, start) = parse_series_slug(slug)?;
    Some(format!(
        "{prefix}-{}-{}",
        compact_stamp(start),
        slugify(outcome_label, 16)
    ))
}
use rust_decimal::Decimal;
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    str::FromStr,
    sync::Arc,
    time::Duration,
};
use tokio::task::JoinHandle;
use tracing::{info, warn};


pub struct PolymarketPublic {
    pub venue: Venue,
    pub http: Arc<PolymarketPublicHttp>,


    pub handles: Vec<JoinHandle<()>>,
}

impl PolymarketPublic {
    pub fn new(
        venue: Venue,
        config: PolymarketPublicConfig,
        changes_tx: ChangesTx,
        md_registry: MarketDataRegistry,
        mapping: Mapping,
    ) -> Self {
        let ws_disabled = config.ws_disabled;
        let ws_url = config.ws_base_url.clone();
        let ws_idle = config.ws_idle_timeout;
        let http = Arc::new(PolymarketPublicHttp::new(
            venue.clone(),
            config,
            changes_tx,
            md_registry,
            mapping,
        ));
        let mut handles: Vec<JoinHandle<()>> = Vec::new();
        if !ws_disabled {
            let streamer =
                PolymarketPublicStreamer::new(venue.clone(), http.clone(), ws_url, ws_idle);
            handles.push(tokio::spawn(streamer.run()));
        }
        Self {
            venue,
            http,
            handles,
        }
    }
}


pub struct PolymarketPublicHttp {
    venue: Venue,
    config: PolymarketPublicConfig,
    changes_tx: ChangesTx,
    md_registry: MarketDataRegistry,
    client: reqwest::Client,
    gamma: GammaClient,


    token_index: RwLock<HashMap<Instrument, String>>,


    tracked_token_index: RwLock<HashMap<Instrument, String>>,


    mapping: Mapping,


    injected_aliases: RwLock<HashSet<Instrument>>,
}

impl PolymarketPublicHttp {
    fn new(
        venue: Venue,
        config: PolymarketPublicConfig,
        changes_tx: ChangesTx,
        md_registry: MarketDataRegistry,
        mapping: Mapping,
    ) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .expect("reqwest client");
        let gamma = GammaClient::new(config.gamma_base_url.clone());
        Self {
            venue,
            config,
            changes_tx,
            md_registry,
            client,
            gamma,
            token_index: RwLock::new(HashMap::new()),
            tracked_token_index: RwLock::new(HashMap::new()),
            mapping,
            injected_aliases: RwLock::new(HashSet::new()),
        }
    }

    fn clob_url(&self, path: &str) -> String {
        format!(
            "{}/{}",
            self.config.clob_base_url.trim_end_matches('/'),
            path.trim_start_matches('/')
        )
    }


    fn target_instruments(&self) -> Vec<Instrument> {
        let mut set: Vec<Instrument> = self
            .config
            .markets
            .as_deref()
            .map_or_else(Vec::new, <[_]>::to_vec);


        for instrument in self.tracked_token_index.read().keys() {
            if !set.contains(instrument) {
                set.push(instrument.clone());
            }
        }
        set
    }


    pub(crate) async fn refresh_tracked_index(&self) -> Result<()> {
        if self.config.track.is_empty() {
            return Ok(());
        }
        let mut next: HashMap<Instrument, String> = HashMap::new();
        let mut outcomes: Vec<PredictionOutcome> = Vec::new();
        for rule in &self.config.track {
            let slug_needle = rule
                .slug_contains
                .as_deref()
                .map(str::to_ascii_lowercase);
            match self
                .gamma
                .search_outcomes_tagged(&rule.query, self.config.max_markets)
                .await
            {
                Ok(tagged) => {
                    for (slug, mut outcome) in tagged {


                        if let Some(needle) = &slug_needle {
                            if !slug.to_ascii_lowercase().contains(needle.as_str()) {
                                continue;
                            }
                        }


                        if let Some(alias) = time_alias_base(&slug, &outcome.outcome_label) {
                            outcome.instrument = alias.into();
                        }
                        next.insert(outcome.instrument.clone(), outcome.token_id.0.to_string());
                        outcomes.push(outcome);
                    }
                }
                Err(err) => warn!(?err, query = %rule.query, "polymarket: tracked search failed"),
            }
        }
        *self.tracked_token_index.write() = next;


        let fresh: Vec<PredictionOutcome> = {
            let injected = self.injected_aliases.read();
            outcomes
                .into_iter()
                .filter(|o| !injected.contains(&o.instrument))
                .collect()
        };
        if !fresh.is_empty() {
            let (fragment, _metadata) =
                mapping_and_metadata_from_outcomes(self.venue.clone(), &fresh);
            self.mapping.extend(fragment);
            let mut injected = self.injected_aliases.write();
            for outcome in &fresh {
                injected.insert(outcome.instrument.clone());
            }
            info!(
                venue = %self.venue,
                count = fresh.len(),
                "polymarket: injected tracked markets into mapping",
            );
        }
        Ok(())
    }

    pub(crate) async fn refresh_token_index(&self) -> Result<()> {
        let mut outcomes = self
            .gamma
            .discover_outcomes(self.config.max_markets)
            .await?;


        if !self.config.pinned_condition_ids.is_empty() {
            let already: HashSet<&str> =
                outcomes.iter().map(|o| o.condition_id.0.as_str()).collect();
            let missing: Vec<String> = self
                .config
                .pinned_condition_ids
                .iter()
                .filter(|id| !already.contains(id.as_str()))
                .cloned()
                .collect();
            if !missing.is_empty() {
                match self.gamma.fetch_by_condition_ids(&missing).await {
                    Ok(extra) => outcomes.extend(extra),
                    Err(err) => {
                        warn!(?err, "polymarket: pinned condition_ids fetch failed")
                    }
                }
            }
        }

        let mut guard = self.token_index.write();
        guard.clear();
        for outcome in &outcomes {
            guard.insert(outcome.instrument.clone(), outcome.token_id.0.to_string());
        }
        Ok(())
    }

    async fn token_id_for(&self, instrument: &Instrument) -> Option<String> {
        if let Some(id) = self.token_index.read().get(instrument).cloned() {
            return Some(id);
        }
        if let Some(id) = self.tracked_token_index.read().get(instrument).cloned() {
            return Some(id);
        }
        if let Err(err) = self.refresh_token_index().await {
            warn!(?err, "polymarket: token index refresh failed");
        }
        self.token_index.read().get(instrument).cloned()
    }


    pub(crate) fn asset_to_instrument_snapshot(&self) -> HashMap<String, Instrument> {
        let allow: HashSet<&Instrument> =
            self.config.markets.as_deref().unwrap_or(&[]).iter().collect();


        let mut out: HashMap<String, Instrument> = self
            .token_index
            .read()
            .iter()
            .filter(|(instrument, _)| allow.contains(instrument))
            .map(|(instrument, token)| (token.clone(), instrument.clone()))
            .collect();
        for (instrument, token) in self.tracked_token_index.read().iter() {
            out.insert(token.clone(), instrument.clone());
        }
        out
    }


    pub(crate) fn has_configured_markets(&self) -> bool {
        self.config
            .markets
            .as_deref()
            .is_some_and(|m| !m.is_empty())
            || !self.config.track.is_empty()
    }

    pub(crate) const fn md_registry(&self) -> &MarketDataRegistry {
        &self.md_registry
    }

    pub(crate) const fn changes_tx(&self) -> &ChangesTx {
        &self.changes_tx
    }

    fn publish_book(&self, instrument: Instrument, book: OrderBook) {
        let key = VenueBookKey {
            venue: self.venue.clone(),
            instrument,
        };


        let _ = self
            .md_registry
            .l2
            .get_sender(key.clone())
            .send(book.clone());
        if let Some(top) = top_from_book(&book) {
            let _ = self.md_registry.top.get_sender(key.clone()).send(top);
        }


        let _ = self
            .changes_tx
            .send(vec![Action::SetOrderbook(key, book)]);
    }
}

#[async_trait]
impl PublicExchangeReader for PolymarketPublicHttp {
    async fn fetch_book(&self) -> Result<()> {
        if self.token_index.read().is_empty() {
            self.refresh_token_index().await?;
        }
        for instrument in self.target_instruments() {
            let Some(token_id) = self.token_id_for(&instrument).await else {
                continue;
            };
            let url = self.clob_url(&format!("book?token_id={token_id}"));
            let body = match self.client.get(&url).send().await {
                Ok(resp) => match resp.error_for_status() {
                    Ok(r) => r.text().await.unwrap_or_default(),
                    Err(err) => {
                        warn!(%instrument, ?err, "clob book http error");
                        continue;
                    }
                },
                Err(err) => {
                    warn!(%instrument, ?err, "clob book request failed");
                    continue;
                }
            };
            let parsed: ClobBook = match serde_json::from_str(&body) {
                Ok(b) => b,
                Err(err) => {
                    warn!(%instrument, ?err, "could not decode clob book");
                    continue;
                }
            };
            self.publish_book(instrument, parsed.into_order_book());
        }
        Ok(())
    }

    async fn fetch_funding(&self) -> Result<()> {

        Ok(())
    }

    async fn fetch_market_specs(&self) -> Result<()> {


        for instrument in self.target_instruments() {
            let key = VenueBookKey {
                venue: self.venue.clone(),
                instrument: instrument.clone(),
            };
            let spec = MarketSpec {
                symbol: Symbol::from(instrument.as_str()),
                size_decimals: 2,
                min_size: Decimal::new(5, 0),
                size_increment: Decimal::new(1, 2),
                price_decimals: 3,
                min_price: Decimal::new(1, 3),
                price_increment: Decimal::new(1, 3),
                contract_size: Decimal::ONE,
                market_type: MarketType::Prediction,
                max_leverage: None,
                min_notional: None,
            };
            let _ = self
                .changes_tx
                .send(vec![Action::SetMarketSpec(key, spec)]);
        }
        Ok(())
    }

    async fn fetch_market_metadata(&self) -> Result<Vec<MarketMetadataDb>> {
        let outcomes = self
            .gamma
            .discover_outcomes(self.config.max_markets)
            .await
            .context("polymarket gamma refresh")?;


        {
            let mut guard = self.token_index.write();
            guard.clear();
            for outcome in &outcomes {
                guard.insert(outcome.instrument.clone(), outcome.token_id.0.to_string());
            }
        }
        let (_mapping, metadata) =
            mapping_and_metadata_from_outcomes(self.venue.clone(), &outcomes);
        Ok(metadata)
    }
}

#[async_trait]
impl PredictionMarketReader for PolymarketPublicHttp {
    async fn discover_outcomes(&self) -> Result<Vec<prediction_markets::PredictionOutcome>> {
        self.gamma.discover_outcomes(self.config.max_markets).await
    }
}

fn top_from_book(book: &OrderBook) -> Option<TopBookUpdate> {
    Some(TopBookUpdate {
        top_bid: book.bids.first()?.clone(),
        top_ask: book.asks.first()?.clone(),
    })
}

#[derive(Debug, Deserialize)]
struct ClobBook {
    #[serde(default)]
    bids: Vec<ClobLevel>,
    #[serde(default)]
    asks: Vec<ClobLevel>,
}

#[derive(Debug, Deserialize)]
struct ClobLevel {
    price: String,
    size: String,
}

impl ClobBook {
    fn into_order_book(self) -> OrderBook {
        let bids = self
            .bids
            .into_iter()
            .filter_map(level_from_clob)
            .collect::<Vec<_>>();
        let asks = self
            .asks
            .into_iter()
            .filter_map(level_from_clob)
            .collect::<Vec<_>>();
        OrderBook {
            bids,
            asks,
            sequence: 0,
            received_at_ms: u64::try_from(Utc::now().timestamp_millis()).unwrap_or(0),
        }
    }
}

fn level_from_clob(l: ClobLevel) -> Option<Level> {
    let price = Decimal::from_str(&l.price).ok()?;
    let size = Decimal::from_str(&l.size).ok()?;
    Some(Level { price, size })
}
