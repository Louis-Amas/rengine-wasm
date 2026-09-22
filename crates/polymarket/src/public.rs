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

/// Parse a Polymarket recurring-series slug (`"<prefix>-<unix>"`, e.g.
/// `btc-updown-5m-1782389700`) into its series prefix and window start time.
/// Returns `None` when the slug doesn't end in a unix timestamp.
fn parse_series_slug(slug: &str) -> Option<(&str, DateTime<Utc>)> {
    let (prefix, ts) = slug.rsplit_once('-')?;
    let unix: i64 = ts.parse().ok()?;
    // Guard against trailing numbers that aren't timestamps — e.g. the daily
    // slug `bitcoin-up-or-down-on-june-25-2026` ends in `-2026`, which would
    // otherwise parse as 1970. Require a plausible recent unix time (> 2001).
    if unix < 1_000_000_000 {
        return None;
    }
    let start = DateTime::<Utc>::from_timestamp(unix, 0)?;
    Some((prefix, start))
}

/// Text-sortable compact UTC stamp used in the tracked alias key, e.g.
/// `20260625t121500z`. Lexicographic order == chronological order.
fn compact_stamp(dt: DateTime<Utc>) -> String {
    dt.format("%Y%m%dt%H%M%Sz").to_string()
}

/// Stable, time-encoded instrument base for a tracked recurring-market outcome:
/// `"<prefix>-<compact-stamp>-<outcome>"`, e.g.
/// `btc-updown-5m-20260625t121500z-up`. Derived from the event slug's window
/// start (not the title hash), so every window of a series shares one greppable
/// prefix and sorts chronologically — books/trades/metadata become directly
/// queryable by time. Returns `None` if the slug carries no parseable start.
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

/// Polling half of the public adapter. Implements
/// [`PublicExchangeReader`] against the CLOB + Gamma APIs.
pub struct PolymarketPublicHttp {
    venue: Venue,
    config: PolymarketPublicConfig,
    changes_tx: ChangesTx,
    md_registry: MarketDataRegistry,
    client: reqwest::Client,
    gamma: GammaClient,
    /// Instrument → CLOB token id. Populated on the first metadata poll
    /// and refreshed whenever `fetch_market_metadata` runs.
    token_index: RwLock<HashMap<Instrument, String>>,
    /// Instrument → CLOB token id for markets matched by `config.track` rules
    /// (resolved via Gamma search). Kept separate from `token_index` because
    /// the metadata poll rebuilds `token_index` from the volume top-N and
    /// would otherwise wipe a tracked market that ranks below it. Refreshed on
    /// a timer so rolling short-duration markets (e.g. 5-min BTC up/down) stay
    /// current as each window opens and the previous one expires.
    tracked_token_index: RwLock<HashMap<Instrument, String>>,
    /// Shared engine instrument mapping. Tracked markets are injected here as
    /// they're discovered so `handle_set_orderbook`'s `map_instrument` resolves
    /// their books (it hard-errors on unmapped instruments). Cloneable handle
    /// over an `ArcSwap`, so writes are visible to the engine immediately.
    mapping: Mapping,
    /// Alias instruments already merged into `mapping`, so we only pay the
    /// (whole-map) `Mapping::extend` clone when a genuinely new window opens.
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

    /// Return the instrument list the reader should stream. Only the
    /// explicit allow-list from the config is subscribed to. A missing
    /// allow-list means "nothing" — matching how other venues (binance
    /// spot/perp, hyperliquid) behave. Gamma discovery populates the
    /// mapping with every active outcome so the UI can offer the full
    /// superset to pick from, but we must not silently poll every one of
    /// them.
    fn target_instruments(&self) -> Vec<Instrument> {
        let mut set: Vec<Instrument> = self
            .config
            .markets
            .as_deref()
            .map_or_else(Vec::new, <[_]>::to_vec);
        // Auto-tracked markets are streamed by the WS path; include them here
        // too so the HTTP book poller (the slower safety net) covers them when
        // the socket is down.
        for instrument in self.tracked_token_index.read().keys() {
            if !set.contains(instrument) {
                set.push(instrument.clone());
            }
        }
        set
    }

    /// Resolve `config.track` rules to live markets via Gamma search and
    /// rebuild [`tracked_token_index`]. Search (rather than filtering the
    /// volume-ranked discovery) is what makes low-volume, short-duration
    /// markets findable. Rebuilt wholesale each call so an expired window
    /// drops out and the freshly opened one takes its place.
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
                        // Narrow by event slug — that's where the cadence lives
                        // (e.g. keep only `btc-updown-5m-…`, not 15m/4h/daily).
                        if let Some(needle) = &slug_needle {
                            if !slug.to_ascii_lowercase().contains(needle.as_str()) {
                                continue;
                            }
                        }
                        // Re-key by a stable, time-encoded alias from the slug's
                        // window start so books / DB rows are queryable by time
                        // (`btc-updown-5m-20260625t121500z-up`). Fall back to the
                        // original key if the slug has no parseable timestamp.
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

        // Inject newly-seen tracked instruments into the shared engine mapping
        // so their books resolve — `handle_set_orderbook` errors on unmapped
        // keys. Gated on the injected set: `Mapping::extend` clones the whole
        // map, so we only pay it when a window genuinely opens. NOTE: the
        // mapping is append-only, so it grows by the tracked window count over
        // the process lifetime (cleared on restart); a prune is a follow-up.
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

        // Same supplemental-fetch as `discover_mapping`: pull pinned
        // condition_ids (set by the engine from persisted metadata) so
        // user-added markets keep streaming after restart.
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

    /// Snapshot of the `asset_id → Instrument` map rebuilt from the
    /// current [`token_index`], filtered to the config's allow-list. Used
    /// by the WS streamer to decide which assets to subscribe to and to
    /// resolve asset ids back to instruments on every frame.
    ///
    /// A missing (or empty) allow-list returns an empty map — we must not
    /// silently stream every Polymarket market. This mirrors
    /// [`target_instruments`] on the HTTP side.
    pub(crate) fn asset_to_instrument_snapshot(&self) -> HashMap<String, Instrument> {
        let allow: HashSet<&Instrument> =
            self.config.markets.as_deref().unwrap_or(&[]).iter().collect();
        // Manual allow-list ∩ discovered token_index, plus everything in the
        // auto-tracked index (already query-filtered). A token id can serve
        // both; the map dedups by asset id.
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

    /// Whether the reader is configured with a non-empty markets allow-list.
    /// The WS streamer uses this to short-circuit on startup: with no
    /// markets configured there is nothing to subscribe to, and the engine
    /// respawns the reader on `set_enabled_markets`, so the streamer
    /// doesn't need to keep retrying.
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
            .send(vec![Action::SetOrderbook(key, book)].into());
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
                .send(vec![Action::SetMarketSpec(key, spec)].into());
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

#[cfg(test)]
mod tracking_tests {
    use super::*;
    use crate::config::TrackRule;
    use rengine_non_wasm_types::MarketDataRegistry;
    use std::{env, time::Instant};
    use tokio::{sync::mpsc, time::sleep};

    fn http_with(config: PolymarketPublicConfig) -> PolymarketPublicHttp {
        let (changes_tx, _rx) = mpsc::unbounded_channel();
        let (md, _receivers) = MarketDataRegistry::new();
        PolymarketPublicHttp::new(
            "polymarket".into(),
            config,
            changes_tx,
            md,
            Mapping::default(),
        )
    }

    /// The slug's trailing unix ts becomes a text-sortable, time-encoded
    /// instrument base; the outcome label is slugified onto the end.
    #[test]
    fn time_alias_encodes_window_start() {
        // 1782389700 == 2026-06-25 12:15:00 UTC.
        assert_eq!(
            time_alias_base("btc-updown-5m-1782389700", "Up").as_deref(),
            Some("btc-updown-5m-20260625t121500z-up"),
        );
        assert_eq!(
            time_alias_base("btc-updown-5m-1782390000", "Down").as_deref(),
            Some("btc-updown-5m-20260625t122000z-down"),
        );
        // Consecutive windows sort chronologically as plain strings.
        assert!(
            time_alias_base("btc-updown-5m-1782389700", "Up")
                < time_alias_base("btc-updown-5m-1782390000", "Up")
        );
        // A slug with no trailing timestamp yields no alias (caller keeps the
        // original key).
        assert_eq!(time_alias_base("bitcoin-up-or-down-on-june-25-2026", "Yes"), None);
    }

    /// The WS subscription snapshot must include both the manual allow-list
    /// (intersected with the discovered token index) and everything in the
    /// auto-tracked index, while excluding discovered-but-unselected markets.
    #[test]
    fn snapshot_merges_allow_list_and_tracked() {
        let config = PolymarketPublicConfig {
            markets: Some(vec!["manual-mkt".into()]),
            track: vec![TrackRule {
                query: "bitcoin up or down".into(),
                slug_contains: Some("btc-updown-5m".into()),
            }],
            ..Default::default()
        };
        let http = http_with(config);

        {
            let mut idx = http.token_index.write();
            idx.insert("manual-mkt".into(), "tok-manual".to_string());
            idx.insert("other-mkt".into(), "tok-other".to_string());
        }
        http.tracked_token_index
            .write()
            .insert("bitcoin-up-or-down-up-abc".into(), "tok-btc".to_string());

        let snap = http.asset_to_instrument_snapshot();

        assert_eq!(snap.get("tok-manual").map(|i| i.as_str()), Some("manual-mkt"));
        assert_eq!(
            snap.get("tok-btc").map(|i| i.as_str()),
            Some("bitcoin-up-or-down-up-abc"),
            "auto-tracked market must be subscribed"
        );
        assert!(
            !snap.contains_key("tok-other"),
            "discovered-but-unselected market must not be subscribed"
        );
    }

    /// A `track` rule alone (no manual `markets`) is enough to keep the
    /// streamer active.
    #[test]
    fn track_rule_enables_streamer() {
        let only_tracked = PolymarketPublicConfig {
            markets: None,
            track: vec![TrackRule {
                query: "bitcoin up or down".into(),
                slug_contains: Some("btc-updown-5m".into()),
            }],
            ..Default::default()
        };
        assert!(http_with(only_tracked).has_configured_markets());

        let neither = PolymarketPublicConfig::default();
        assert!(!http_with(neither).has_configured_markets());
    }

    /// Live: one `refresh_tracked_index` against real Gamma, then assert every
    /// tracked 5m market got a time-encoded alias AND was injected into the
    /// shared mapping (so its books would resolve in `handle_set_orderbook`).
    /// Quick (~one HTTP round-trip), so a fast end-to-end check of the whole
    /// search → alias → mapping path. Run with:
    ///
    /// ```text
    /// DYLD_LIBRARY_PATH=/opt/duckdb cargo test -p polymarket --lib \
    ///   live_tracked_injects_time_aliases_into_mapping -- --ignored --nocapture
    /// ```
    #[tokio::test]
    #[ignore = "live network"]
    async fn live_tracked_injects_time_aliases_into_mapping() {
        let config = PolymarketPublicConfig {
            track: vec![TrackRule {
                query: "bitcoin up or down".into(),
                slug_contains: Some("btc-updown-5m".into()),
            }],
            ..Default::default()
        };
        let http = http_with(config);
        http.refresh_tracked_index().await.expect("refresh failed");

        let venue: Venue = "polymarket".into();
        let tracked: Vec<Instrument> = http.tracked_token_index.read().keys().cloned().collect();
        assert!(!tracked.is_empty(), "no 5m markets tracked");
        for inst in &tracked {
            let s = inst.as_str();
            assert!(s.starts_with("btc-updown-5m-"), "not series-prefixed: {s}");
            assert!(
                s.contains("z-up") || s.contains("z-down"),
                "alias missing time-stamp + outcome suffix: {s}"
            );
            // Must resolve in the shared mapping, else its books get dropped.
            http.mapping
                .map_instrument(&venue, inst)
                .unwrap_or_else(|e| panic!("tracked alias {s} not injected into mapping: {e}"));
        }
        eprintln!(
            "OK: {} tracked 5m aliases, all time-encoded and resolvable in the mapping",
            tracked.len()
        );
    }

    /// Live soak test against the real Polymarket Gamma API. Configures a
    /// `track` rule for the 5-minute BTC up/down series and drives the same
    /// `refresh_tracked_index` the streamer uses, on a 30s cadence, for
    /// `POLYMARKET_TRACK_TEST_SECS` (default 600 = 10 min). Asserts the rule
    /// (a) finds the live series and (b) rolls over — new windows appear as
    /// old ones expire. Network + slow, hence `#[ignore]`. Run with:
    ///
    /// ```text
    /// DYLD_LIBRARY_PATH=/opt/duckdb cargo test -p polymarket --lib \
    ///   live_btc_updown_5m_tracks_and_rolls_over -- --ignored --nocapture
    /// ```
    #[tokio::test]
    #[ignore = "live network, ~10 min — run explicitly with --ignored"]
    async fn live_btc_updown_5m_tracks_and_rolls_over() {
        let secs: u64 = env::var("POLYMARKET_TRACK_TEST_SECS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(600);

        let config = PolymarketPublicConfig {
            track: vec![TrackRule {
                query: "bitcoin up or down".into(),
                slug_contains: Some("btc-updown-5m".into()),
            }],
            ..Default::default()
        };
        let http = http_with(config);

        let start = Instant::now();
        let budget = Duration::from_secs(secs);
        let mut first_seen: Option<HashSet<Instrument>> = None;
        let mut all_seen: HashSet<Instrument> = HashSet::new();
        let mut appeared: HashSet<Instrument> = HashSet::new(); // new since the first poll
        let mut disappeared: HashSet<Instrument> = HashSet::new(); // gone since the first poll
        let mut polls = 0usize;

        loop {
            http.refresh_tracked_index()
                .await
                .expect("refresh_tracked_index failed");
            let snap: HashSet<Instrument> =
                http.tracked_token_index.read().keys().cloned().collect();
            polls += 1;
            for inst in &snap {
                all_seen.insert(inst.clone());
            }
            if let Some(first) = &first_seen {
                // Rollover = the live set drifts from the first observation:
                // a new window opened, or an old one expired out. Either one
                // is what forces the streamer to resubscribe.
                for inst in &snap {
                    if !first.contains(inst) {
                        appeared.insert(inst.clone());
                    }
                }
                for inst in first {
                    if !snap.contains(inst) {
                        disappeared.insert(inst.clone());
                    }
                }
            }
            eprintln!(
                "[{:>3}s poll {polls}] live 5m markets: {} | +{} new / -{} expired since first | cumulative {}",
                start.elapsed().as_secs(),
                snap.len(),
                appeared.len(),
                disappeared.len(),
                all_seen.len(),
            );
            if first_seen.is_none() && !snap.is_empty() {
                for inst in &snap {
                    eprintln!("        {inst}");
                }
                first_seen = Some(snap);
            }
            if start.elapsed() + Duration::from_secs(30) >= budget {
                break;
            }
            sleep(Duration::from_secs(30)).await;
        }

        let first = first_seen.expect(
            "never matched any btc-updown-5m market — is the 5-min series live right now, \
             and does the Gamma title search still return it?",
        );
        assert!(!first.is_empty(), "found no 5m markets");
        let rollovers = appeared.len() + disappeared.len();
        assert!(
            rollovers > 0,
            "no rollover in {secs}s: the live 5m set never drifted from the initial {} markets — \
             expected a window to open or expire",
            first.len(),
        );
        eprintln!(
            "OK: {polls} polls; first set {} markets; {} appeared + {} expired since then; {} distinct total",
            first.len(),
            appeared.len(),
            disappeared.len(),
            all_seen.len(),
        );
    }
}
