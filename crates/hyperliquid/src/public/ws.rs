use crate::{
    public::BookDepthUpdate,
    types::{HyperliquidTrades, L2Book},
    ws::Message,
};
use anyhow::Result;
use chrono::Utc;
use rengine_metrics::latencies::{record_latency, LatencyId};
use rengine_non_wasm_types::{send_changes, ChangesTx, L2DepthRegistry, TopBookRegistry};
use rengine_types::{
    Action, Level, OrderBook, PublicTrade, PublicTrades, TopBookUpdate, Venue, VenueBookKey,
};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::sync::{
    mpsc::{UnboundedReceiver, UnboundedSender},
    watch,
};
use tracing::{error, warn};

pub(crate) struct HyperLiquidPublicStreamer {
    venue: Venue,
    changes_tx: ChangesTx,
    registry: Arc<TopBookRegistry>,
    top_senders: HashMap<VenueBookKey, watch::Sender<TopBookUpdate>>,
    depth_tx: Option<UnboundedSender<BookDepthUpdate>>,
    l2_registry: Option<Arc<L2DepthRegistry>>,
    l2_senders: HashMap<VenueBookKey, watch::Sender<OrderBook>>,
    sequence: AtomicU64,
}

impl HyperLiquidPublicStreamer {
    pub(crate) fn new(
        venue: Venue,
        changes_tx: ChangesTx,
        registry: Arc<TopBookRegistry>,
    ) -> Self {
        Self {
            venue,
            changes_tx,
            registry,
            top_senders: HashMap::new(),
            depth_tx: None,
            l2_registry: None,
            l2_senders: HashMap::new(),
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

    fn handle_book_message(&mut self, l2: L2Book) -> Result<()> {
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
            instrument: rengine_types::Instrument::new(l2.data.coin.as_str()),
        };

        let top_sender = self
            .top_senders
            .entry(key.clone())
            .or_insert_with(|| self.registry.get_sender(key.clone()));
        top_sender.send_if_modified(|current| {
            if *current == upd {
                false
            } else {
                *current = upd;
                true
            }
        });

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
            let l2_sender = self
                .l2_senders
                .entry(key.clone())
                .or_insert_with(|| l2_registry.get_sender(key.clone()));
            let _ = l2_sender.send(book);
        }
        Ok(())
    }

    fn handle_trades_message(&self, trades: HyperliquidTrades) -> Result<()> {
        if let Some(first) = trades.data.first() {
            let key = VenueBookKey {
                venue: self.venue.clone(),
                instrument: rengine_types::Instrument::new(first.coin.as_str()),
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
        mut self,
        mut receiver: UnboundedReceiver<Message>,
    ) -> Result<()> {
        let mut book_instant = Instant::now();
        while let Some(msg) = receiver.recv().await {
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
