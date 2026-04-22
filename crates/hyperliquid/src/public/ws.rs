use crate::{
    public::BookDepthUpdate,
    types::{HyperliquidTrades, L2Book},
    ws::{ExtraData, Message},
};
use anyhow::Result;
use chrono::Utc;
use rengine_metrics::latencies::{record_latency, LatencyId};
use rengine_non_wasm_types::{send_changes, ChangesTx, L2DepthRegistry, TopBookRegistry};
use rengine_types::{
    Action, Level, OrderBook, PublicTrade, PublicTrades, TopBookUpdate, Venue, VenueBookKey,
};
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tracing::{debug, error, warn};

pub(crate) struct HyperLiquidPublicStreamer {
    venue: Venue,
    changes_tx: ChangesTx,
    registry: Arc<TopBookRegistry>,
    depth_tx: Option<UnboundedSender<BookDepthUpdate>>,
    l2_registry: Option<Arc<L2DepthRegistry>>,
    sequence: AtomicU64,
}

impl HyperLiquidPublicStreamer {
    pub(crate) const fn new(
        venue: Venue,
        changes_tx: ChangesTx,
        registry: Arc<TopBookRegistry>,
    ) -> Self {
        Self {
            venue,
            changes_tx,
            registry,
            depth_tx: None,
            l2_registry: None,
            sequence: AtomicU64::new(0),
        }
    }

    pub(crate) fn with_depth_channel(mut self, depth_tx: UnboundedSender<BookDepthUpdate>) -> Self {
        self.depth_tx = Some(depth_tx);
        self
    }

    pub(crate) fn with_l2_registry(mut self, l2_registry: Arc<L2DepthRegistry>) -> Self {
        self.l2_registry = Some(l2_registry);
        self
    }

    fn handle_book_message(&self, l2: L2Book) -> Result<()> {
        let mut levels = l2.data.levels.into_iter();
        let bids = levels.next().ok_or_else(|| anyhow::anyhow!("no bids"))?;
        let asks = levels.next().ok_or_else(|| anyhow::anyhow!("no asks"))?;
        let top_bid = bids
            .first()
            .map(|b| Level {
                price: b.px,
                size: b.sz,
            })
            .ok_or_else(|| anyhow::anyhow!("empty bids"))?;
        let top_ask = asks
            .first()
            .map(|a| Level {
                price: a.px,
                size: a.sz,
            })
            .ok_or_else(|| anyhow::anyhow!("empty asks"))?;
        let upd = TopBookUpdate { top_bid, top_ask };
        let key = VenueBookKey {
            venue: self.venue.clone(),
            instrument: l2.data.coin,
        };

        let sender = self.registry.get_sender(key.clone());
        if let Err(e) = sender.send(upd) {
            debug!("Failed to send TopBookUpdate for {:?}: {:?}", key, e);
        }

        // Hyperliquid WS frames are full snapshots, so we can build the
        // BookDepthUpdate + OrderBook straight from the frame without
        // maintaining book state ourselves.
        let bids_out: Vec<Level> = bids
            .into_iter()
            .map(|b| Level {
                price: b.px,
                size: b.sz,
            })
            .collect();
        let asks_out: Vec<Level> = asks
            .into_iter()
            .map(|a| Level {
                price: a.px,
                size: a.sz,
            })
            .collect();

        if let Some(depth_tx) = &self.depth_tx {
            let update = BookDepthUpdate {
                key: key.clone(),
                bids: bids_out.clone(),
                asks: asks_out.clone(),
            };
            if depth_tx.send(update).is_err() {
                warn!("depth channel closed for {:?}", key);
            }
        }

        if let Some(l2_registry) = &self.l2_registry {
            let max_depth = l2_registry.max_depth();
            let mut bids_trim = bids_out;
            let mut asks_trim = asks_out;
            bids_trim.truncate(max_depth);
            asks_trim.truncate(max_depth);
            let sequence = self.sequence.fetch_add(1, Ordering::Relaxed) + 1;
            let book = OrderBook {
                bids: bids_trim,
                asks: asks_trim,
                sequence,
                received_at_ms: Utc::now().timestamp_millis() as u64,
            };
            let sender = l2_registry.get_sender(key.clone());
            if sender.send(book).is_err() {
                debug!("failed to publish OrderBook for {:?}", key);
            }
        }
        Ok(())
    }

    fn handle_trades_message(&self, trades: HyperliquidTrades) -> Result<()> {
        if let Some(first) = trades.data.first() {
            let key = VenueBookKey {
                venue: self.venue.clone(),
                instrument: first.coin.clone(),
            };

            let data: Vec<PublicTrade> = trades
                .data
                .into_iter()
                .map(|trade| PublicTrade {
                    price: trade.px,
                    size: trade.sz,
                    side: trade.side.into(),
                    time: trade.time.timestamp_millis() as u64,
                    trade_id: trade.tid.to_string(),
                    book_key: key.clone(),
                })
                .collect();

            let action = Action::SetTradeFlow(key, PublicTrades { data });

            send_changes(&self.changes_tx, vec![action]);
        }

        Ok(())
    }

    pub(crate) async fn handle_connection(
        self,
        mut receiver: UnboundedReceiver<(Message, Option<ExtraData>)>,
    ) -> Result<()> {
        let mut book_instant = Instant::now();
        while let Some((msg, _)) = receiver.recv().await {
            match msg {
                Message::L2Book(book) => {
                    if let Err(err) = self.handle_book_message(book) {
                        warn!(?err);
                    }

                    if book_instant.elapsed() > Duration::from_millis(11) {
                        record_latency(LatencyId::HyperliquidMarketUpdateWs, book_instant);
                    }
                    book_instant = Instant::now();
                }
                Message::Trades(trades) => {
                    if let Err(err) = self.handle_trades_message(trades) {
                        warn!(?err);
                    }
                }

                Message::Unknown | Message::Pong | Message::SubscriptionResponse => {}
                _ => {
                    error!("couldn't handle message {:?}", msg);
                }
            }
        }

        Ok(())
    }
}
