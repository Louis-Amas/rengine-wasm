//! Apply a live (or pre-recorded) top-of-book feed to the in-process exchange.
//!
//! The primitives here let a driver subscribe to a real exchange, forward
//! snapshot + diff events through an [`mpsc`] channel, and have the mock
//! exchange mirror the book as if the `DEFAULT_ACCOUNT` were posting all the
//! resting liquidity.  The design mirrors the approach used by the npz replay
//! in `anera/venue`: an initial snapshot seeds the book, then every diff is
//! applied via [`Exchange::replay_depth`] which clears enough liquidity on
//! both sides to keep the book consistent before posting the new level.
//!
//! Feeders implement the [`LiveBookSource`] trait — one concrete impl per
//! external venue — so a Binance, Hyperliquid, or npz-replay driver all
//! plug into the mock exchange the same way.
use crate::{
    exchange::Exchange,
    types::{BookLevel, Market, Side},
    DEFAULT_ACCOUNT,
};
use anyhow::Result;
use async_trait::async_trait;
use rust_decimal::Decimal;
use std::sync::Arc;
use tokio::{
    sync::{mpsc, RwLock},
    task::JoinHandle,
};
use tracing::{error, info, warn};

/// How many levels of book depth a subscription keeps populated. Real feeds
/// often publish dozens of levels but the mock only needs the top of book
/// for meaningful routing; everything below that is wasted work.
pub const DEFAULT_MAX_DEPTH: usize = 20;

/// One event flowing from a live feeder into the mock exchange.
#[derive(Debug, Clone)]
pub enum LiveBookEvent {
    /// Full replacement of the visible book — the exchange clears existing
    /// resting liquidity from `DEFAULT_ACCOUNT` for the market and repopulates
    /// it from the levels supplied. `bids` must be sorted best-first (highest
    /// price first) and `asks` worst-last (lowest price first) so that the
    /// top of book aligns with slot 0 of each vector.
    Snapshot {
        bids: Vec<BookLevel>,
        asks: Vec<BookLevel>,
    },
    /// Price-level delta. `size == 0` means "remove the level at `price`".
    Depth {
        side: Side,
        price: Decimal,
        size: Decimal,
    },
    /// Perp funding rate update. Silently ignored for spot markets.
    FundingRate { rate: Decimal },
    /// Public trade-tape event from the upstream venue. Forwarded to
    /// WS subscribers via [`Exchange::publish_public_trade`] under the
    /// `PUBLIC_TRADE_ACCOUNT` sentinel; no balance / position state
    /// changes. `time_ms` is a unix-millisecond timestamp.
    Trade {
        side: Side,
        price: Decimal,
        size: Decimal,
        time_ms: u64,
        trade_id: u64,
    },
}

/// A single market's live feed: the market it describes, the maximum depth
/// the mock will honour, and the receiver the driver pushes events to.
pub struct LiveBookFeed {
    pub market: Market,
    pub max_depth: usize,
    pub rx: mpsc::UnboundedReceiver<LiveBookEvent>,
}

impl LiveBookFeed {
    pub const fn new(market: Market, rx: mpsc::UnboundedReceiver<LiveBookEvent>) -> Self {
        Self {
            market,
            max_depth: DEFAULT_MAX_DEPTH,
            rx,
        }
    }

    #[must_use]
    pub const fn with_max_depth(mut self, max_depth: usize) -> Self {
        self.max_depth = max_depth;
        self
    }
}

/// Spawn a task that owns the receiver and applies every event to `exchange`
/// until the sender is dropped. The handle resolves when the feed ends.
pub fn spawn_live_replay(
    exchange: Arc<RwLock<Exchange>>,
    feed: LiveBookFeed,
) -> JoinHandle<anyhow::Result<()>> {
    tokio::spawn(run_live_replay(exchange, feed))
}

/// Drive the replay loop inline. Exposed separately from [`spawn_live_replay`]
/// for callers that want to own the task themselves (e.g. integration tests).
pub async fn run_live_replay(
    exchange: Arc<RwLock<Exchange>>,
    feed: LiveBookFeed,
) -> anyhow::Result<()> {
    let LiveBookFeed {
        market,
        max_depth,
        mut rx,
    } = feed;

    info!(%market, max_depth, "starting live replay");

    while let Some(event) = rx.recv().await {
        let mut exchange = exchange.write().await;
        match event {
            LiveBookEvent::Snapshot { bids, asks } => {
                let bids = bids.into_iter().take(max_depth).collect::<Vec<_>>();
                let asks = asks.into_iter().take(max_depth).collect::<Vec<_>>();
                let valid_two_sided = bids
                    .first()
                    .zip(asks.first())
                    .is_some_and(|(b, a)| b.price > Decimal::ZERO && b.price < a.price);
                if !valid_two_sided {
                    warn!(%market, bids = bids.len(), asks = asks.len(), "ignoring crossed or incomplete live snapshot");
                    continue;
                }
                if let Err(err) = exchange.resync_live_market(&market, &bids, &asks) {
                    error!(%market, ?err, "failed to apply live snapshot");
                }
            }
            LiveBookEvent::Depth { side, price, size } => {
                if price.is_zero() && size.is_zero() {
                    continue;
                }
                if let Err(err) = exchange.replay_depth(&market, side, price, size) {
                    warn!(%market, ?err, "failed to replay depth update");
                }
            }
            LiveBookEvent::FundingRate { rate } => {
                if let Err(err) = exchange.set_funding(market.clone(), rate) {
                    warn!(%market, ?err, "failed to apply funding update");
                }
            }
            LiveBookEvent::Trade {
                side,
                price,
                size,
                time_ms,
                trade_id,
            } => {
                use chrono::{DateTime, Utc};
                let time =
                    DateTime::<Utc>::from_timestamp_millis(time_ms as i64).unwrap_or_else(Utc::now);
                exchange.publish_public_trade(&market, side, price, size, time, trade_id);
            }
        }
    }

    info!(%market, "live replay feed closed");
    Ok(())
}

/// Default account under which all replayed resting liquidity is posted.
/// The mock exchange gives this account effectively-infinite balances so the
/// book can be populated without per-fill accounting.
pub const REPLAY_ACCOUNT: &str = DEFAULT_ACCOUNT;

/// A driver for one or more live markets — an external exchange connector,
/// an npz replayer, or any other source that can be coaxed into producing
/// [`LiveBookEvent`]s per market.
///
/// `connect` must return one [`LiveBookFeed`] per market it intends to
/// maintain. Any background tasks the source spawns (WebSocket loops,
/// reconnect handlers, etc.) should be kept alive via [`LiveSourceHandles`]
/// so the mock exchange can tear them down alongside the replay tasks.
#[async_trait]
pub trait LiveBookSource: Send {
    /// Connect to the upstream venue and return the per-market feeds plus
    /// the handles that keep the connection alive.
    async fn connect(self: Box<Self>) -> Result<LiveSourceConnection>;
}

/// Everything a source needs to hand back so the mock exchange can drive
/// the feeds and later tear everything down.
pub struct LiveSourceConnection {
    pub feeds: Vec<LiveBookFeed>,
    pub handles: Vec<JoinHandle<Result<()>>>,
}

impl LiveSourceConnection {
    pub const fn new(feeds: Vec<LiveBookFeed>, handles: Vec<JoinHandle<Result<()>>>) -> Self {
        Self { feeds, handles }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn level(price: Decimal, size: Decimal) -> BookLevel {
        BookLevel { price, size }
    }

    #[tokio::test]
    async fn snapshot_and_depth_events_update_the_book() {
        let (exchange, _rx) = Exchange::new(Default::default());
        let exchange = Arc::new(RwLock::new(exchange));

        let market: Market = "eth/usdc-perp".parse().unwrap();
        let (tx, rx) = mpsc::unbounded_channel::<LiveBookEvent>();
        let feed = LiveBookFeed::new(market.clone(), rx).with_max_depth(3);

        let replay = spawn_live_replay(exchange.clone(), feed);

        tx.send(LiveBookEvent::Snapshot {
            bids: vec![
                level(dec!(2999), dec!(1)),
                level(dec!(2998), dec!(2)),
                level(dec!(2997), dec!(3)),
            ],
            asks: vec![
                level(dec!(3001), dec!(1)),
                level(dec!(3002), dec!(2)),
                level(dec!(3003), dec!(3)),
            ],
        })
        .unwrap();

        tx.send(LiveBookEvent::Depth {
            side: Side::Buy,
            price: dec!(2999),
            size: dec!(5),
        })
        .unwrap();

        drop(tx);
        replay.await.unwrap().unwrap();

        let exchange = exchange.read().await;
        let book = exchange
            .state
            .engine
            .get_book_data(&market, chrono::Utc::now(), 5)
            .expect("market populated");

        assert_eq!(book.levels[0][0].price, dec!(2999));
        assert_eq!(book.levels[0][0].size, dec!(5));
        assert_eq!(book.levels[1][0].price, dec!(3001));
    }

    #[tokio::test]
    async fn snapshot_resync_never_exposes_empty_book() {
        use crate::types::ExchangeEvent;
        use std::time::Duration;
        use tokio::time::sleep;

        let (mut exchange, mut rx) = Exchange::new(Default::default());
        exchange.is_initialized = true;

        let market: Market = "eth/usdc-perp".parse().unwrap();

        // Seed the book with an initial snapshot.
        exchange
            .resync_live_market(
                &market,
                &[level(dec!(2999), dec!(1)), level(dec!(2998), dec!(2))],
                &[level(dec!(3001), dec!(1)), level(dec!(3002), dec!(2))],
            )
            .unwrap();

        // Replace the book with a fresh snapshot — internally this cancels
        // every existing level and re-posts the new ones.
        exchange
            .resync_live_market(
                &market,
                &[level(dec!(2990), dec!(5))],
                &[level(dec!(3010), dec!(5))],
            )
            .unwrap();

        sleep(Duration::from_millis(50)).await;

        let mut book_events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let ExchangeEvent::Book(book) = event {
                book_events.push(book);
            }
        }

        assert!(!book_events.is_empty(), "expected at least one Book event");
        for book in &book_events {
            assert!(
                !book.levels[0].is_empty() && !book.levels[1].is_empty(),
                "observed transient empty book during replay: {book:?}"
            );
        }

        let last = book_events.last().unwrap();
        assert_eq!(last.levels[0][0].price, dec!(2990));
        assert_eq!(last.levels[1][0].price, dec!(3010));
    }

    #[tokio::test]
    async fn snapshot_wipes_stale_replay_levels() {
        let (exchange, _rx) = Exchange::new(Default::default());
        let exchange = Arc::new(RwLock::new(exchange));

        let market: Market = "btc/usdc-perp".parse().unwrap();
        let (tx, rx) = mpsc::unbounded_channel::<LiveBookEvent>();
        let feed = LiveBookFeed::new(market.clone(), rx);
        let replay = spawn_live_replay(exchange.clone(), feed);

        tx.send(LiveBookEvent::Snapshot {
            bids: vec![level(dec!(100), dec!(1))],
            asks: vec![level(dec!(110), dec!(1))],
        })
        .unwrap();

        tx.send(LiveBookEvent::Snapshot {
            bids: vec![level(dec!(200), dec!(1))],
            asks: vec![level(dec!(210), dec!(1))],
        })
        .unwrap();

        drop(tx);
        replay.await.unwrap().unwrap();

        let exchange = exchange.read().await;
        let book = exchange
            .state
            .engine
            .get_book_data(&market, chrono::Utc::now(), 5)
            .unwrap();

        assert_eq!(book.levels[0].len(), 1);
        assert_eq!(book.levels[0][0].price, dec!(200));
        assert_eq!(book.levels[1].len(), 1);
        assert_eq!(book.levels[1][0].price, dec!(210));
    }
}
