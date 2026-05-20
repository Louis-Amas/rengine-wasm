//! Concrete [`LiveBookSource`] implementations for real venues.
//!
//! Each source wraps an existing rengine public reader — no parallel WS
//! stack — and converts its full-depth output into
//! [`LiveBookEvent::Snapshot`] frames that the mock exchange mirrors onto
//! its internal book.
use anyhow::Result;
use async_trait::async_trait;
use hyperliquid::{
    hyperliquid::{HyperLiquidPublicConfig, MarketConfig},
    public::{BookDepthUpdate, HyperLiquidPublic},
};
use mock_exchange::{
    live_replay::{LiveBookEvent, LiveBookFeed, LiveBookSource, LiveSourceConnection},
    types::{BookLevel, Market, MarketType, Side as MockSide},
};
use rengine_non_wasm_types::{ChangesTx, MarketDataRegistry};
use rengine_types::{Action, Instrument, Mapping, Venue, VenueBookKey};
use std::collections::HashMap;
use tokio::{sync::mpsc, task::JoinHandle};
use tracing::{info, warn};

/// Replay hyperliquid L2 books into the mock exchange.
///
/// Each `markets` entry is the native hyperliquid coin (e.g. `"ETH"` for
/// the perp, `"@151"` for the UETH/USDC spot pair) paired with the mock
/// [`Market`] the book should land in. Unknown markets that appear on the
/// wire are ignored.
pub struct HyperliquidLiveSource {
    pub venue: Venue,
    pub markets: Vec<(Instrument, Market)>,
    pub changes_tx: ChangesTx,
    pub mapping: Mapping,
    pub md: MarketDataRegistry,
}

impl HyperliquidLiveSource {
    pub const fn new(
        venue: Venue,
        markets: Vec<(Instrument, Market)>,
        changes_tx: ChangesTx,
        mapping: Mapping,
        md: MarketDataRegistry,
    ) -> Self {
        Self {
            venue,
            markets,
            changes_tx,
            mapping,
            md,
        }
    }
}

#[async_trait]
impl LiveBookSource for HyperliquidLiveSource {
    async fn connect(self: Box<Self>) -> Result<LiveSourceConnection> {
        let Self {
            venue,
            markets,
            changes_tx: _user_changes_tx,
            mapping,
            md,
        } = *self;

        let mut feeds = Vec::with_capacity(markets.len());
        let mut senders: HashMap<VenueBookKey, mpsc::UnboundedSender<LiveBookEvent>> =
            HashMap::with_capacity(markets.len());
        let mut market_configs = Vec::with_capacity(markets.len());

        for (instrument, market) in markets {
            let (tx, rx) = mpsc::unbounded_channel::<LiveBookEvent>();
            feeds.push(LiveBookFeed::new(market.clone(), rx));

            let key = VenueBookKey {
                venue: venue.clone(),
                instrument: instrument.clone(),
            };
            senders.insert(key, tx);

            market_configs.push(MarketConfig {
                symbol: instrument.as_str().into(),
                market_type: match market.market_type {
                    MarketType::Perp => rengine_types::MarketType::Perp,
                    MarketType::Spot => rengine_types::MarketType::Spot,
                },
            });
        }

        let (depth_tx, depth_rx) = mpsc::unbounded_channel::<BookDepthUpdate>();
        // We don't share an Action channel with any caller — `HyperLiquidPublic`
        // wants somewhere to push `Action::SetTradeFlow` etc. We grab those
        // ourselves so we can fan trade events into the per-market `LiveBookEvent`
        // streams. Buffer is generous because trade bursts arrive in HL chunks.
        let (internal_changes_tx, internal_changes_rx) =
            tokio::sync::mpsc::channel::<Vec<Action>>(4096);

        let config = HyperLiquidPublicConfig {
            markets: market_configs,
            ..Default::default()
        };

        let public = HyperLiquidPublic::new_with_depth(
            venue.clone(),
            config,
            internal_changes_tx,
            mapping,
            md,
            depth_tx,
        );

        let depth_router = tokio::spawn(route_depth_updates(depth_rx, senders.clone()));
        let trade_router = tokio::spawn(route_trade_actions(internal_changes_rx, senders));

        let mut handles: Vec<JoinHandle<Result<()>>> = public.handles;
        handles.push(depth_router);
        handles.push(trade_router);

        info!(%venue, "hyperliquid live source connected");
        Ok(LiveSourceConnection::new(feeds, handles))
    }
}

/// Drain `Action::SetTradeFlow` items and forward each contained
/// [`PublicTrade`] to the matching market's `LiveBookEvent::Trade` channel.
/// Other action variants are dropped — the mock only cares about trade flow
/// at this layer.
async fn route_trade_actions(
    mut rx: tokio::sync::mpsc::Receiver<Vec<rengine_types::Action>>,
    senders: HashMap<VenueBookKey, mpsc::UnboundedSender<LiveBookEvent>>,
) -> Result<()> {
    while let Some(actions) = rx.recv().await {
        for action in actions {
            let Action::SetTradeFlow(key, trades) = action else {
                continue;
            };
            let Some(sender) = senders.get(&key) else {
                continue;
            };
            for trade in trades.data {
                // rengine_types::Side uses orderbook semantics (Bid/Ask).
                // The taker side of a public trade matches the side the
                // aggressor lifted: a `Bid` trade was a buy (lifted the ask),
                // an `Ask` trade was a sell (hit the bid).
                let side = match trade.side {
                    rengine_types::Side::Bid => MockSide::Buy,
                    rengine_types::Side::Ask => MockSide::Sell,
                };
                let trade_id_u64 = trade.trade_id.parse::<u64>().unwrap_or(0);
                let evt = LiveBookEvent::Trade {
                    side,
                    price: trade.price,
                    size: trade.size,
                    time_ms: trade.time,
                    trade_id: trade_id_u64,
                };
                if sender.send(evt).is_err() {
                    warn!(?key, "live trade feed dropped");
                    break;
                }
            }
        }
    }
    Ok(())
}

/// Fan out `BookDepthUpdate` frames to the per-market channels built in
/// [`HyperliquidLiveSource::connect`].
async fn route_depth_updates(
    mut rx: mpsc::UnboundedReceiver<BookDepthUpdate>,
    senders: HashMap<VenueBookKey, mpsc::UnboundedSender<LiveBookEvent>>,
) -> Result<()> {
    while let Some(update) = rx.recv().await {
        let Some(sender) = senders.get(&update.key) else {
            continue;
        };
        let bids = update
            .bids
            .into_iter()
            .map(|l| BookLevel {
                price: l.price,
                size: l.size,
            })
            .collect();
        let asks = update
            .asks
            .into_iter()
            .map(|l| BookLevel {
                price: l.price,
                size: l.size,
            })
            .collect();

        if sender.send(LiveBookEvent::Snapshot { bids, asks }).is_err() {
            warn!(?update.key, "live feed dropped for key");
        }
    }
    Ok(())
}
