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
    types::{BookLevel, Market, MarketType},
};
use rengine_non_wasm_types::{ChangesTx, TopBookRegistry};
use rengine_types::{Instrument, Mapping, Venue, VenueBookKey};
use std::{collections::HashMap, sync::Arc};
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
    pub registry: Arc<TopBookRegistry>,
}

impl HyperliquidLiveSource {
    pub const fn new(
        venue: Venue,
        markets: Vec<(Instrument, Market)>,
        changes_tx: ChangesTx,
        mapping: Mapping,
        registry: Arc<TopBookRegistry>,
    ) -> Self {
        Self {
            venue,
            markets,
            changes_tx,
            mapping,
            registry,
        }
    }
}

#[async_trait]
impl LiveBookSource for HyperliquidLiveSource {
    async fn connect(self: Box<Self>) -> Result<LiveSourceConnection> {
        let Self {
            venue,
            markets,
            changes_tx,
            mapping,
            registry,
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
        let config = HyperLiquidPublicConfig {
            markets: market_configs,
            ..Default::default()
        };

        let public = HyperLiquidPublic::new_with_depth(
            venue.clone(),
            config,
            changes_tx,
            mapping,
            registry,
            depth_tx,
        );

        let router = tokio::spawn(route_depth_updates(depth_rx, senders));

        let mut handles: Vec<JoinHandle<Result<()>>> = public.handles;
        handles.push(router);

        info!(%venue, "hyperliquid live source connected");
        Ok(LiveSourceConnection::new(feeds, handles))
    }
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
