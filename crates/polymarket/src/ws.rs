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
    #[serde(rename = "tick_size_change")]
    TickSizeChange { asset_id: String },
    #[serde(rename = "last_trade_price")]
    LastTradePrice { asset_id: String },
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
    asset_id: String,
    #[serde(default)]
    changes: Vec<ClobChange>,
}

#[derive(Debug, Clone, Deserialize)]
struct ClobLevel {
    price: String,
    size: String,
}

#[derive(Debug, Clone, Deserialize)]
struct ClobChange {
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
        loop {
            // Refresh at the top of every connect attempt so a reconnect
            // after a long drop picks up any markets that rotated in.
            if let Err(err) = self.http.refresh_token_index().await {
                warn!(?err, "[polymarket-ws] token index refresh failed");
                sleep(RECONNECT_BACKOFF).await;
                continue;
            }

            let asset_to_instrument = self.http.asset_to_instrument_snapshot();
            if asset_to_instrument.is_empty() {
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

        loop {
            select! {
                _ = &mut idle => {
                    bail!("idle timeout after {:?}", self.idle_timeout);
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
        let asset_id = match &ev {
            MarketEvent::Book(e) => e.asset_id.clone(),
            MarketEvent::PriceChange(e) => e.asset_id.clone(),
            MarketEvent::TickSizeChange { asset_id }
            | MarketEvent::LastTradePrice { asset_id } => asset_id.clone(),
        };
        let Some(instrument) = map.get(&asset_id).cloned() else {
            debug!("[polymarket-ws] event for unknown asset_id {asset_id}");
            return;
        };
        match ev {
            MarketEvent::Book(e) => {
                let state = BookState::from_snapshot(&e.bids, &e.asks);
                books.insert(asset_id.clone(), state);
            }
            MarketEvent::PriceChange(e) => {
                let state = books.entry(asset_id.clone()).or_default();
                state.apply_changes(&e.changes);
            }
            MarketEvent::TickSizeChange { .. } | MarketEvent::LastTradePrice { .. } => {
                // No book impact; fall through without republishing.
                return;
            }
        }
        if let Some(state) = books.get(&asset_id) {
            let book = state.to_orderbook(self.next_sequence());
            self.publish(instrument, book);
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
            .try_send(vec![Action::SetOrderbook(key, book)]);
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
    fn parse_price_change_uppercase_side() {
        let raw = r#"[{
            "event_type":"price_change",
            "asset_id":"tok1",
            "market":"m1",
            "changes":[{"price":"0.4","size":"0","side":"BUY"},
                       {"price":"0.41","size":"100","side":"SELL"}],
            "timestamp":"1700000000000",
            "hash":"abc"
        }]"#;
        let events: Vec<MarketEvent> = serde_json::from_str(raw).expect("parse");
        match &events[0] {
            MarketEvent::PriceChange(p) => {
                assert_eq!(p.changes.len(), 2);
                assert_eq!(p.changes[0].side, ClobSide::Buy);
                assert_eq!(p.changes[1].side, ClobSide::Sell);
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
                price: "0.4".into(),
                size: "0".into(),
                side: ClobSide::Buy,
            },
            // New level inserts.
            ClobChange {
                price: "0.39".into(),
                size: "500".into(),
                side: ClobSide::Buy,
            },
        ]);
        let book = state.to_orderbook(1);
        assert_eq!(book.bids.len(), 1);
        assert_eq!(
            book.bids[0].price,
            Decimal::from_str("0.39").unwrap()
        );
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
        use crate::{config::PolymarketPublicConfig, public::PolymarketPublic};
        use rengine_non_wasm_types::MarketDataRegistry;
        use rengine_types::{Mapping, MappingInner};
        use std::time::Duration;
        use tokio::{sync::mpsc, time::timeout};

        let (changes_tx, _changes_rx) = mpsc::channel(1024);
        let (md, mut receivers) = MarketDataRegistry::new();
        let mapping = Mapping::new(MappingInner::default());
        let venue: rengine_types::Venue = "polymarket".into();

        // Cap the subscription set so we don't hammer the server or pull
        // the whole Gamma catalogue during a smoke test.
        let config = PolymarketPublicConfig {
            max_markets: 25,
            ..PolymarketPublicConfig::default()
        };

        let public = PolymarketPublic::new(venue.clone(), config, changes_tx, mapping, md.clone());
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
