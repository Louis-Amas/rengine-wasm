//! Polymarket CLOB market-data websocket adapter.
//!
//! Polymarket exposes a public WS endpoint that serves book snapshots and
//! per-level diffs for each outcome token. The overall shape mirrors the
//! hyperliquid adapter: one long-running connect/subscribe/heartbeat loop
//! that forwards decoded frames through an mpsc channel, plus a streamer
//! task that rebuilds full [`OrderBook`]s and publishes them via the
//! shared market-data registry.
//!
//! Two wrinkles compared to hyperliquid:
//!
//! * Polymarket subscribes per-asset, keyed on the CLOB token id rather
//!   than a human-readable symbol. The streamer therefore keeps a
//!   `asset_id → Instrument` reverse map built from the HTTP token index.
//! * The WS only sends full book frames on subscribe / reconnect — all
//!   subsequent updates are `price_change` deltas. We maintain per-asset
//!   book state locally and re-emit the full book on every update.
use crate::public::PolymarketPublicHttp;
use anyhow::{bail, Result};
use chrono::Utc;
use futures::{SinkExt, StreamExt};
use rengine_types::{Action, Instrument, Level, OrderBook, TopBookUpdate, Venue, VenueBookKey};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    str::FromStr,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    select,
    time::{self, sleep, Instant as InstantTokio},
};
use tokio_tungstenite::{connect_async, tungstenite::Message as WsMessage};
use tracing::{debug, info, warn};

pub const DEFAULT_WS_URL: &str = "wss://ws-subscriptions-clob.polymarket.com/ws/market";

const PING_INTERVAL: Duration = Duration::from_secs(10);
const RECONNECT_BACKOFF: Duration = Duration::from_secs(1);
const EMPTY_RETRY_DELAY: Duration = Duration::from_secs(10);
/// How often the streamer re-resolves `track` rules and, if the matched set
/// changed (a short-duration market rolled over), reconnects to resubscribe.
/// Short enough to pick up a new 5-min window within a fraction of its life.
const RESUBSCRIBE_INTERVAL: Duration = Duration::from_secs(30);

/// Subscription handshake — Polymarket accepts the full asset list in a
/// single JSON message sent immediately after the socket opens.
#[derive(Debug, Serialize)]
struct Subscribe<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    assets_ids: &'a [String],
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "event_type")]
enum MarketEvent {
    #[serde(rename = "book")]
    Book(BookEvent),
    #[serde(rename = "price_change")]
    PriceChange(PriceChangeEvent),
    // Events with no book impact — consumed so parsing succeeds, payload
    // ignored.
    #[serde(rename = "tick_size_change")]
    TickSizeChange {},
    #[serde(rename = "last_trade_price")]
    LastTradePrice {},
}

#[derive(Debug, Clone, Deserialize)]
struct BookEvent {
    asset_id: String,
    #[serde(default)]
    bids: Vec<ClobLevel>,
    #[serde(default)]
    asks: Vec<ClobLevel>,
}

#[derive(Debug, Clone, Deserialize)]
struct PriceChangeEvent {
    #[serde(default)]
    price_changes: Vec<ClobChange>,
}

#[derive(Debug, Clone, Deserialize)]
struct ClobLevel {
    price: String,
    size: String,
}

#[derive(Debug, Clone, Deserialize)]
struct ClobChange {
    asset_id: String,
    price: String,
    size: String,
    #[serde(deserialize_with = "deserialize_side")]
    side: ClobSide,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClobSide {
    Buy,
    Sell,
}

fn deserialize_side<'de, D>(d: D) -> Result<ClobSide, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    let raw = String::deserialize(d)?;
    match raw.to_ascii_uppercase().as_str() {
        "BUY" | "BID" => Ok(ClobSide::Buy),
        "SELL" | "ASK" => Ok(ClobSide::Sell),
        other => Err(D::Error::custom(format!(
            "unknown polymarket side: {other}"
        ))),
    }
}

/// Long-running public WS task. Owns the HTTP reader so it can refresh the
/// token index on every connect attempt (which keeps the subscription
/// aligned with the catalogue as markets rotate in and out).
pub(crate) struct PolymarketPublicStreamer {
    venue: Venue,
    http: Arc<PolymarketPublicHttp>,
    ws_url: String,
    idle_timeout: Duration,
    sequence: AtomicU64,
}

impl PolymarketPublicStreamer {
    pub(crate) const fn new(
        venue: Venue,
        http: Arc<PolymarketPublicHttp>,
        ws_url: String,
        idle_timeout: Duration,
    ) -> Self {
        Self {
            venue,
            http,
            ws_url,
            idle_timeout,
            sequence: AtomicU64::new(0),
        }
    }

    pub(crate) async fn run(self) {
        // Nothing to do when no markets are configured. The engine respawns
        // the reader on `set_enabled_markets`, so the streamer doesn't need
        // to spin in a retry loop waiting for config to appear.
        if !self.http.has_configured_markets() {
            info!("[polymarket-ws] no markets configured, streamer idle");
            return;
        }

        loop {
            // Refresh at the top of every connect attempt so a reconnect
            // after a long drop picks up any markets that rotated in.
            if let Err(err) = self.http.refresh_token_index().await {
                warn!(?err, "[polymarket-ws] token index refresh failed");
                sleep(RECONNECT_BACKOFF).await;
                continue;
            }
            // Best-effort: resolve `track` rules to the current live markets.
            // A failure just leaves the previous tracked set in place.
            if let Err(err) = self.http.refresh_tracked_index().await {
                warn!(?err, "[polymarket-ws] tracked index refresh failed");
            }

            let asset_to_instrument = self.http.asset_to_instrument_snapshot();
            if asset_to_instrument.is_empty() {
                // Configured markets aren't in the catalogue yet — could be
                // a transient Gamma hiccup or a pinned id rotating back in.
                warn!("[polymarket-ws] no markets to subscribe, retrying");
                sleep(EMPTY_RETRY_DELAY).await;
                continue;
            }

            let asset_ids: Vec<String> = asset_to_instrument.keys().cloned().collect();
            info!(
                "[polymarket-ws] connecting to {} ({} assets)",
                self.ws_url,
                asset_ids.len()
            );

            if let Err(err) = self.run_connection(&asset_ids, &asset_to_instrument).await {
                warn!(?err, "[polymarket-ws] connection ended, reconnecting");
            }
            sleep(RECONNECT_BACKOFF).await;
        }
    }

    async fn run_connection(
        &self,
        asset_ids: &[String],
        asset_to_instrument: &HashMap<String, Instrument>,
    ) -> Result<()> {
        let (mut stream, _) = connect_async(&self.ws_url).await?;

        let subscribe = serde_json::to_string(&Subscribe {
            kind: "market",
            assets_ids: asset_ids,
        })?;
        stream.send(WsMessage::text(subscribe)).await?;
        info!("[polymarket-ws] subscribed");

        let mut books: HashMap<String, BookState> = HashMap::new();
        let mut idle = Box::pin(sleep(self.idle_timeout));
        let mut ping = time::interval(PING_INTERVAL);
        // Skip the immediate first tick so we don't ping before the server
        // has had a chance to acknowledge the subscription.
        ping.tick().await;
        let mut resubscribe = time::interval(RESUBSCRIBE_INTERVAL);
        resubscribe.tick().await; // skip the immediate tick

        loop {
            select! {
                _ = &mut idle => {
                    bail!("idle timeout after {:?}", self.idle_timeout);
                }
                _ = resubscribe.tick() => {
                    // Re-resolve tracked queries; if the matched asset set
                    // changed (a short-duration market rolled over), end this
                    // connection so the outer loop resubscribes to the new set.
                    // Polymarket sends full books on subscribe, so a reconnect
                    // is a clean way to swap the subscription.
                    if let Err(err) = self.http.refresh_tracked_index().await {
                        warn!(?err, "[polymarket-ws] tracked index refresh failed");
                    }
                    let next = self.http.asset_to_instrument_snapshot();
                    let changed = next.len() != asset_to_instrument.len()
                        || next.keys().any(|k| !asset_to_instrument.contains_key(k));
                    if changed {
                        info!(
                            prev = asset_to_instrument.len(),
                            next = next.len(),
                            "[polymarket-ws] tracked subscription set changed, reconnecting"
                        );
                        return Ok(());
                    }
                }
                _ = ping.tick() => {
                    if let Err(err) = stream.send(WsMessage::text("PING")).await {
                        bail!("ping send failed: {err}");
                    }
                }
                maybe_msg = stream.next() => {
                    let Some(msg) = maybe_msg else {
                        bail!("stream ended");
                    };
                    let msg = msg?;
                    idle.as_mut().reset(InstantTokio::now() + self.idle_timeout);
                    match msg {
                        WsMessage::Text(text) => {
                            let trimmed = text.trim();
                            if trimmed.is_empty()
                                || trimmed.eq_ignore_ascii_case("pong")
                                || trimmed.eq_ignore_ascii_case("ping")
                            {
                                continue;
                            }
                            self.process_frame(&text, &mut books, asset_to_instrument);
                        }
                        WsMessage::Ping(payload) => {
                            let _ = stream.send(WsMessage::Pong(payload)).await;
                        }
                        WsMessage::Close(_) => bail!("server closed socket"),
                        _ => {}
                    }
                }
            }
        }
    }

    fn process_frame(
        &self,
        text: &str,
        books: &mut HashMap<String, BookState>,
        map: &HashMap<String, Instrument>,
    ) {
        // Polymarket batches events as a JSON array — even a single event
        // arrives wrapped. Fall back to parsing a single object so minor
        // protocol tweaks don't kill the stream.
        let events: Vec<MarketEvent> = match serde_json::from_str::<Vec<MarketEvent>>(text) {
            Ok(v) => v,
            Err(_) => match serde_json::from_str::<MarketEvent>(text) {
                Ok(one) => vec![one],
                Err(err) => {
                    warn!(?err, "[polymarket-ws] could not parse frame: {text}");
                    return;
                }
            },
        };
        for ev in events {
            self.handle_event(ev, books, map);
        }
    }

    fn handle_event(
        &self,
        ev: MarketEvent,
        books: &mut HashMap<String, BookState>,
        map: &HashMap<String, Instrument>,
    ) {
        match ev {
            MarketEvent::Book(e) => {
                let Some(instrument) = map.get(&e.asset_id).cloned() else {
                    debug!("[polymarket-ws] event for unknown asset_id {}", e.asset_id);
                    return;
                };
                let state = BookState::from_snapshot(&e.bids, &e.asks);
                books.insert(e.asset_id.clone(), state);
                if let Some(state) = books.get(&e.asset_id) {
                    let book = state.to_orderbook(self.next_sequence());
                    self.publish(instrument, book);
                }
            }
            MarketEvent::PriceChange(e) => {
                // A single frame can carry changes for multiple asset_ids
                // (the two outcome tokens of a market typically travel
                // together). Group by asset_id, apply, then publish each
                // affected book once.
                let mut grouped: HashMap<String, Vec<ClobChange>> = HashMap::new();
                for c in e.price_changes {
                    grouped.entry(c.asset_id.clone()).or_default().push(c);
                }
                for (asset_id, changes) in grouped {
                    let Some(instrument) = map.get(&asset_id).cloned() else {
                        debug!("[polymarket-ws] event for unknown asset_id {asset_id}");
                        continue;
                    };
                    let state = books.entry(asset_id.clone()).or_default();
                    state.apply_changes(&changes);
                    let book = state.to_orderbook(self.next_sequence());
                    self.publish(instrument, book);
                }
            }
            MarketEvent::TickSizeChange {} | MarketEvent::LastTradePrice {} => {
                // No book impact.
            }
        }
    }

    fn next_sequence(&self) -> u64 {
        self.sequence.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn publish(&self, instrument: Instrument, book: OrderBook) {
        let key = VenueBookKey {
            venue: self.venue.clone(),
            instrument,
        };
        let md = self.http.md_registry();
        let _ = md.l2.get_sender(key.clone()).send(book.clone());
        if let Some(top) = top_from_book(&book) {
            let _ = md.top.get_sender(key.clone()).send(top);
        }
        let _ = self
            .http
            .changes_tx()
            .send(vec![Action::SetOrderbook(key, book)].into());
    }
}

#[derive(Default)]
struct BookState {
    bids: BTreeMap<Decimal, Decimal>,
    asks: BTreeMap<Decimal, Decimal>,
}

impl BookState {
    fn from_snapshot(bids: &[ClobLevel], asks: &[ClobLevel]) -> Self {
        let mut state = Self::default();
        for lvl in bids {
            if let Some((price, size)) = parse_level(lvl) {
                if !size.is_zero() {
                    state.bids.insert(price, size);
                }
            }
        }
        for lvl in asks {
            if let Some((price, size)) = parse_level(lvl) {
                if !size.is_zero() {
                    state.asks.insert(price, size);
                }
            }
        }
        state
    }

    fn apply_changes(&mut self, changes: &[ClobChange]) {
        for c in changes {
            let Some(price) = Decimal::from_str(&c.price).ok() else {
                continue;
            };
            let Some(size) = Decimal::from_str(&c.size).ok() else {
                continue;
            };
            let side_map = match c.side {
                ClobSide::Buy => &mut self.bids,
                ClobSide::Sell => &mut self.asks,
            };
            if size.is_zero() {
                side_map.remove(&price);
            } else {
                side_map.insert(price, size);
            }
        }
    }

    fn to_orderbook(&self, sequence: u64) -> OrderBook {
        // Bids: highest price first. Asks: lowest price first.
        let bids: Vec<Level> = self
            .bids
            .iter()
            .rev()
            .map(|(price, size)| Level {
                price: *price,
                size: *size,
            })
            .collect();
        let asks: Vec<Level> = self
            .asks
            .iter()
            .map(|(price, size)| Level {
                price: *price,
                size: *size,
            })
            .collect();
        OrderBook {
            bids,
            asks,
            sequence,
            received_at_ms: u64::try_from(Utc::now().timestamp_millis()).unwrap_or(0),
        }
    }
}

fn parse_level(l: &ClobLevel) -> Option<(Decimal, Decimal)> {
    let price = Decimal::from_str(&l.price).ok()?;
    let size = Decimal::from_str(&l.size).ok()?;
    Some((price, size))
}

fn top_from_book(book: &OrderBook) -> Option<TopBookUpdate> {
    Some(TopBookUpdate {
        top_bid: book.bids.first()?.clone(),
        top_ask: book.asks.first()?.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_book_snapshot_array() {
        let raw = r#"[{
            "event_type":"book",
            "asset_id":"tok1",
            "market":"m1",
            "bids":[{"price":"0.4","size":"1000"},{"price":"0.39","size":"500"}],
            "asks":[{"price":"0.41","size":"200"}],
            "timestamp":"1700000000000",
            "hash":"abc"
        }]"#;
        let events: Vec<MarketEvent> = serde_json::from_str(raw).expect("parse");
        assert_eq!(events.len(), 1);
        match &events[0] {
            MarketEvent::Book(b) => {
                assert_eq!(b.asset_id, "tok1");
                assert_eq!(b.bids.len(), 2);
                assert_eq!(b.asks.len(), 1);
            }
            _ => panic!("expected book"),
        }
    }

    #[test]
    fn parse_price_change_multi_asset() {
        // The wire shape: a single `price_change` frame can carry entries
        // for multiple asset_ids (both outcome tokens of a market tend to
        // travel together).
        let raw = r#"{
            "market":"m1",
            "price_changes":[
                {"asset_id":"tok1","price":"0.4","size":"0","side":"BUY","hash":"h1","best_bid":"0.3","best_ask":"0.41"},
                {"asset_id":"tok2","price":"0.59","size":"100","side":"SELL","hash":"h2","best_bid":"0.58","best_ask":"0.6"}
            ],
            "timestamp":"1700000000000",
            "event_type":"price_change"
        }"#;
        let ev: MarketEvent = serde_json::from_str(raw).expect("parse");
        match ev {
            MarketEvent::PriceChange(p) => {
                assert_eq!(p.price_changes.len(), 2);
                assert_eq!(p.price_changes[0].asset_id, "tok1");
                assert_eq!(p.price_changes[0].side, ClobSide::Buy);
                assert_eq!(p.price_changes[1].asset_id, "tok2");
                assert_eq!(p.price_changes[1].side, ClobSide::Sell);
            }
            _ => panic!("expected price_change"),
        }
    }

    #[test]
    fn book_state_applies_delta_removal_and_insert() {
        let mut state = BookState::from_snapshot(
            &[ClobLevel {
                price: "0.4".into(),
                size: "1000".into(),
            }],
            &[ClobLevel {
                price: "0.41".into(),
                size: "200".into(),
            }],
        );
        state.apply_changes(&[
            // Zero size removes the level.
            ClobChange {
                asset_id: "tok1".into(),
                price: "0.4".into(),
                size: "0".into(),
                side: ClobSide::Buy,
            },
            // New level inserts.
            ClobChange {
                asset_id: "tok1".into(),
                price: "0.39".into(),
                size: "500".into(),
                side: ClobSide::Buy,
            },
        ]);
        let book = state.to_orderbook(1);
        assert_eq!(book.bids.len(), 1);
        assert_eq!(book.bids[0].price, Decimal::from_str("0.39").unwrap());
        assert_eq!(book.asks.len(), 1);
        assert_eq!(book.sequence, 1);
    }

    #[test]
    fn book_state_bids_descending_asks_ascending() {
        let state = BookState::from_snapshot(
            &[
                ClobLevel {
                    price: "0.3".into(),
                    size: "10".into(),
                },
                ClobLevel {
                    price: "0.4".into(),
                    size: "20".into(),
                },
                ClobLevel {
                    price: "0.35".into(),
                    size: "15".into(),
                },
            ],
            &[
                ClobLevel {
                    price: "0.6".into(),
                    size: "10".into(),
                },
                ClobLevel {
                    price: "0.55".into(),
                    size: "5".into(),
                },
            ],
        );
        let book = state.to_orderbook(0);
        let bid_prices: Vec<Decimal> = book.bids.iter().map(|l| l.price).collect();
        let ask_prices: Vec<Decimal> = book.asks.iter().map(|l| l.price).collect();
        assert_eq!(
            bid_prices,
            vec![
                Decimal::from_str("0.4").unwrap(),
                Decimal::from_str("0.35").unwrap(),
                Decimal::from_str("0.3").unwrap(),
            ]
        );
        assert_eq!(
            ask_prices,
            vec![
                Decimal::from_str("0.55").unwrap(),
                Decimal::from_str("0.6").unwrap(),
            ]
        );
    }

    /// Live network check: open the public Polymarket CLOB websocket,
    /// subscribe to every market Gamma reports, and wait for at least one
    /// `book` frame to land in the L2 registry. `#[ignore]` because it
    /// needs network; run with
    ///   `cargo test -p polymarket --lib -- --ignored live_ws_streams_book`.
    #[tokio::test]
    #[ignore]
    async fn live_ws_streams_book() {
        use crate::{
            config::{PolymarketPublicConfig, DEFAULT_GAMMA_BASE_URL},
            gamma::GammaClient,
            public::PolymarketPublic,
        };
        use rengine_non_wasm_types::MarketDataRegistry;
        use std::time::Duration;
        use tokio::{sync::mpsc, time::timeout};

        let (changes_tx, _changes_rx) = mpsc::unbounded_channel();
        let (md, mut receivers) = MarketDataRegistry::new();
        let venue: rengine_types::Venue = "polymarket".into();

        // The WS subscription respects the config allow-list, so first
        // discover a handful of live outcomes via Gamma and pin them as
        // `markets`. Cap small so we don't hammer the server.
        let gamma = GammaClient::new(DEFAULT_GAMMA_BASE_URL.into());
        let outcomes = gamma.discover_outcomes(25).await.expect("gamma discovery");
        let markets: Vec<_> = outcomes.iter().map(|o| o.instrument.clone()).collect();
        assert!(!markets.is_empty(), "gamma returned no outcomes");

        let config = PolymarketPublicConfig {
            max_markets: 25,
            markets: Some(markets),
            ..PolymarketPublicConfig::default()
        };

        let public = PolymarketPublic::new(
            venue.clone(),
            config,
            changes_tx,
            md.clone(),
            rengine_types::Mapping::default(),
        );
        assert!(
            !public.handles.is_empty(),
            "expected at least one background handle for the WS streamer"
        );

        // Wait up to 60s for the first book publish — allows time for the
        // gamma refresh, ws handshake, subscribe, and snapshot delivery.
        let registered = timeout(Duration::from_secs(60), receivers.l2_rx.recv())
            .await
            .expect("timed out waiting for first L2 registration")
            .expect("l2 register channel closed");

        let (key, mut rx) = registered;
        assert_eq!(key.venue, venue);

        // Wait for the watch channel to move off of the default (empty)
        // OrderBook that the registry inserts at registration time.
        timeout(Duration::from_secs(60), async {
            loop {
                assert!(rx.changed().await.is_ok(), "watch channel closed");
                let book = rx.borrow_and_update().clone();
                if !book.bids.is_empty() || !book.asks.is_empty() {
                    return book;
                }
            }
        })
        .await
        .expect("timed out waiting for first non-empty book update");

        for h in &public.handles {
            h.abort();
        }
    }
}
