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


const RESUBSCRIBE_INTERVAL: Duration = Duration::from_secs(30);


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


        if !self.http.has_configured_markets() {
            info!("[polymarket-ws] no markets configured, streamer idle");
            return;
        }

        loop {


            if let Err(err) = self.http.refresh_token_index().await {
                warn!(?err, "[polymarket-ws] token index refresh failed");
                sleep(RECONNECT_BACKOFF).await;
                continue;
            }


            if let Err(err) = self.http.refresh_tracked_index().await {
                warn!(?err, "[polymarket-ws] tracked index refresh failed");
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


        ping.tick().await;
        let mut resubscribe = time::interval(RESUBSCRIBE_INTERVAL);
        resubscribe.tick().await;

        loop {
            select! {
                _ = &mut idle => {
                    bail!("idle timeout after {:?}", self.idle_timeout);
                }
                _ = resubscribe.tick() => {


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
            .send(vec![Action::SetOrderbook(key, book)]);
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
