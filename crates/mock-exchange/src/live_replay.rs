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


pub const DEFAULT_MAX_DEPTH: usize = 20;


#[derive(Debug, Clone)]
pub enum LiveBookEvent {


    Snapshot {
        bids: Vec<BookLevel>,
        asks: Vec<BookLevel>,
    },

    Depth {
        side: Side,
        price: Decimal,
        size: Decimal,
    },

    FundingRate { rate: Decimal },


    Trade {
        side: Side,
        price: Decimal,
        size: Decimal,
        time_ms: u64,
        trade_id: u64,
    },
}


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


pub fn spawn_live_replay(
    exchange: Arc<RwLock<Exchange>>,
    feed: LiveBookFeed,
) -> JoinHandle<anyhow::Result<()>> {
    tokio::spawn(run_live_replay(exchange, feed))
}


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


pub const REPLAY_ACCOUNT: &str = DEFAULT_ACCOUNT;


#[async_trait]
pub trait LiveBookSource: Send {


    async fn connect(self: Box<Self>) -> Result<LiveSourceConnection>;
}


pub struct LiveSourceConnection {
    pub feeds: Vec<LiveBookFeed>,
    pub handles: Vec<JoinHandle<Result<()>>>,
}

impl LiveSourceConnection {
    pub const fn new(feeds: Vec<LiveBookFeed>, handles: Vec<JoinHandle<Result<()>>>) -> Self {
        Self { feeds, handles }
    }
}
