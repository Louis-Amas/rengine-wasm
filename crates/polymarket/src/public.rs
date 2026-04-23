use crate::{config::PolymarketPublicConfig, gamma::GammaClient, ws::PolymarketPublicStreamer};
use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::Utc;
use parking_lot::RwLock;
use prediction_markets::{mapping_and_metadata_from_outcomes, PredictionMarketReader};
use rengine_interfaces::PublicExchangeReader;
use rengine_non_wasm_types::{ChangesTx, MarketDataRegistry};
use rengine_types::{
    db::MarketMetadataDb, Action, Instrument, Level, Mapping, MarketSpec, MarketType, OrderBook,
    Symbol, TopBookUpdate, Venue, VenueBookKey,
};
use rust_decimal::Decimal;
use serde::Deserialize;
use std::{collections::HashMap, str::FromStr, sync::Arc, time::Duration};
use tokio::task::JoinHandle;
use tracing::warn;

/// Read-only Polymarket connector. Owns the Gamma + CLOB HTTP clients and
/// caches the `token_id` → instrument mapping so book polls don't have to
/// re-query the catalogue.
pub struct PolymarketPublic {
    pub venue: Venue,
    pub http: Arc<PolymarketPublicHttp>,
    /// One handle per spawned background task. Currently the CLOB market-data
    /// websocket; the vec keeps its shape so the engine can abort all
    /// adapter-owned tasks uniformly on shutdown.
    pub handles: Vec<JoinHandle<()>>,
}

impl PolymarketPublic {
    pub fn new(
        venue: Venue,
        config: PolymarketPublicConfig,
        changes_tx: ChangesTx,
        mappings: Mapping,
        md_registry: MarketDataRegistry,
    ) -> Self {
        let ws_disabled = config.ws_disabled;
        let ws_url = config.ws_base_url.clone();
        let ws_idle = config.ws_idle_timeout;
        let http = Arc::new(PolymarketPublicHttp::new(
            venue.clone(),
            config,
            mappings,
            changes_tx,
            md_registry,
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

/// Polling half of the public adapter. Implements
/// [`PublicExchangeReader`] against the CLOB + Gamma APIs.
pub struct PolymarketPublicHttp {
    venue: Venue,
    config: PolymarketPublicConfig,
    mappings: Mapping,
    changes_tx: ChangesTx,
    md_registry: MarketDataRegistry,
    client: reqwest::Client,
    gamma: GammaClient,
    /// Instrument → CLOB token id. Populated on the first metadata poll
    /// and refreshed whenever `fetch_market_metadata` runs.
    token_index: RwLock<HashMap<Instrument, String>>,
}

impl PolymarketPublicHttp {
    fn new(
        venue: Venue,
        config: PolymarketPublicConfig,
        mappings: Mapping,
        changes_tx: ChangesTx,
        md_registry: MarketDataRegistry,
    ) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .expect("reqwest client");
        let gamma = GammaClient::new(config.gamma_base_url.clone());
        Self {
            venue,
            config,
            mappings,
            changes_tx,
            md_registry,
            client,
            gamma,
            token_index: RwLock::new(HashMap::new()),
        }
    }

    fn clob_url(&self, path: &str) -> String {
        format!(
            "{}/{}",
            self.config.clob_base_url.trim_end_matches('/'),
            path.trim_start_matches('/')
        )
    }

    /// Return the instrument list the reader should stream. Either the
    /// explicit allow-list from the config, or every instrument the
    /// mapping currently knows about for this venue.
    fn target_instruments(&self) -> Vec<Instrument> {
        if let Some(list) = self.config.markets.as_deref() {
            return list.to_vec();
        }
        match self.mappings.instruments(&self.venue) {
            Some(map) => map.keys().cloned().collect(),
            None => Vec::new(),
        }
    }

    pub(crate) async fn refresh_token_index(&self) -> Result<()> {
        let outcomes = self
            .gamma
            .discover_outcomes(self.config.max_markets)
            .await?;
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
        if let Err(err) = self.refresh_token_index().await {
            warn!(?err, "polymarket: token index refresh failed");
        }
        self.token_index.read().get(instrument).cloned()
    }

    /// Snapshot of the `asset_id → Instrument` map rebuilt from the
    /// current [`token_index`]. Used by the WS streamer to resolve the
    /// asset ids that Polymarket echoes on every frame.
    pub(crate) fn asset_to_instrument_snapshot(&self) -> HashMap<String, Instrument> {
        self.token_index
            .read()
            .iter()
            .map(|(instrument, token)| (token.clone(), instrument.clone()))
            .collect()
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
        // Fan out through the shared L2 + top registries so strategies that
        // subscribe via `MarketDataRegistry` see updates without going
        // through `ChangesTx`.
        let _ = self
            .md_registry
            .l2
            .get_sender(key.clone())
            .send(book.clone());
        if let Some(top) = top_from_book(&book) {
            let _ = self.md_registry.top.get_sender(key.clone()).send(top);
        }
        // Also drive the engine's state via the canonical `SetOrderbook`
        // action so persisted analytics / UI stay in sync.
        let _ = self
            .changes_tx
            .try_send(vec![Action::SetOrderbook(key, book)]);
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
        // Prediction markets don't have funding. No-op.
        Ok(())
    }

    async fn fetch_market_specs(&self) -> Result<()> {
        // All Polymarket CLOB outcome tokens share the same tick layout:
        // price granularity 0.001 on [0.001, 0.999], minimum 5-share order
        // size, 1-share size increment. Publish a uniform MarketSpec per
        // discovered instrument so strategies can rely on the same shape
        // they get from CEX venues.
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
                .try_send(vec![Action::SetMarketSpec(key, spec)]);
        }
        Ok(())
    }

    async fn fetch_market_metadata(&self) -> Result<Vec<MarketMetadataDb>> {
        let outcomes = self
            .gamma
            .discover_outcomes(self.config.max_markets)
            .await
            .context("polymarket gamma refresh")?;
        // Keep the cached token index in sync so the book poller doesn't
        // miss newly added markets.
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
