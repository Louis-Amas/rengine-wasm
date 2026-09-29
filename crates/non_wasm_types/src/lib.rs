pub mod reconciliation;

use rengine_types::{Action, Level, OrderBook, TopBookUpdate, VenueBookKey};
use rust_decimal::Decimal;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::sync::{
    mpsc::{self, UnboundedReceiver, UnboundedSender},
    watch,
};
use tracing::error;

/// Channel carrying engine `Action` batches from connectors/executors into the
/// crank. It is **unbounded** on purpose: it multiplexes high-rate telemetry
/// with must-not-lose private state (fills → `RecordTrades`, open-order
/// add/remove, perp positions, `EndExecution` which clears the strategy
/// pending-gate). A bounded `try_send` would, under a crank stall, silently
/// drop those and leave exposures/gates permanently diverged until restart.
/// FIFO ordering is preserved; the crank drains in batches, so steady-state
/// depth stays shallow.
/// Runtime-only envelope: never serialized or written to recovery.
#[derive(Debug)]
pub struct ChangeBatch {
    pub enqueued_at: std::time::Instant,
    pub actions: Vec<Action>,
    pub ticket: Arc<rengine_metrics::queue::Ticket>,
}
impl From<Vec<Action>> for ChangeBatch {
    fn from(actions: Vec<Action>) -> Self {
        let ticket = rengine_metrics::queue::Ticket::new(
            "crank",
            actions.capacity() * std::mem::size_of::<Action>(),
        );
        Self {
            enqueued_at: ticket.at,
            actions,
            ticket,
        }
    }
}
impl FromIterator<Action> for ChangeBatch {
    fn from_iter<T: IntoIterator<Item = Action>>(iter: T) -> Self {
        iter.into_iter().collect::<Vec<_>>().into()
    }
}
impl std::ops::Deref for ChangeBatch {
    type Target = Vec<Action>;
    fn deref(&self) -> &Self::Target {
        &self.actions
    }
}
impl IntoIterator for ChangeBatch {
    type Item = Action;
    type IntoIter = std::vec::IntoIter<Action>;
    fn into_iter(self) -> Self::IntoIter {
        self.actions.into_iter()
    }
}
pub type ChangesTx = UnboundedSender<ChangeBatch>;
pub type ChangesRx = UnboundedReceiver<ChangeBatch>;

pub fn send_changes(tx: &ChangesTx, actions: Vec<Action>) {
    // `send` on an unbounded channel only fails if the receiver (the crank) is
    // gone, i.e. during shutdown — nothing actionable, so just record it.
    if tx.send(actions.into()).is_err() {
        error!("couldn't send actions: crank receiver dropped");
    }
}

pub struct TopBookRegistry {
    senders: Mutex<HashMap<VenueBookKey, watch::Sender<TopBookUpdate>>>,
    register_tx: UnboundedSender<(VenueBookKey, watch::Receiver<TopBookUpdate>)>,
}

impl TopBookRegistry {
    pub fn new() -> (
        Arc<Self>,
        UnboundedReceiver<(VenueBookKey, watch::Receiver<TopBookUpdate>)>,
    ) {
        let (register_tx, register_rx) = mpsc::unbounded_channel();
        (
            Arc::new(Self {
                senders: Mutex::new(HashMap::new()),
                register_tx,
            }),
            register_rx,
        )
    }

    pub fn get_sender(&self, key: VenueBookKey) -> watch::Sender<TopBookUpdate> {
        let mut senders = self.senders.lock().unwrap();
        if let Some(sender) = senders.get(&key) {
            sender.clone()
        } else {
            let default_update = TopBookUpdate {
                top_bid: Level {
                    price: Decimal::ZERO,
                    size: Decimal::ZERO,
                },
                top_ask: Level {
                    price: Decimal::ZERO,
                    size: Decimal::ZERO,
                },
            };
            let (tx, rx) = watch::channel(default_update);
            let _ = self.register_tx.send((key.clone(), rx));
            senders.insert(key, tx.clone());
            tx
        }
    }
}

/// Default number of price levels retained per side when publishing
/// [`OrderBook`] snapshots through [`L2DepthRegistry`]. Connectors may keep
/// deeper internal state but only this many levels are emitted to the
/// engine / strategies.
pub const DEFAULT_L2_MAX_DEPTH: usize = 20;

/// Watch-channel registry of L2 order books per [`VenueBookKey`], mirroring
/// [`TopBookRegistry`]. Connectors publish trimmed [`OrderBook`] snapshots
/// (best-first, `max_depth` levels per side); the engine subscribes via
/// `register_rx` and fans updates into its crank loop.
///
/// The registry itself does not buffer history — watch channels drop stale
/// values on slow readers, which is the desired behaviour for a fast-path
/// market data bus (strategies always see the latest book state).
pub struct L2DepthRegistry {
    senders: Mutex<HashMap<VenueBookKey, watch::Sender<OrderBook>>>,
    register_tx: UnboundedSender<(VenueBookKey, watch::Receiver<OrderBook>)>,
    max_depth: usize,
}

impl L2DepthRegistry {
    pub fn new() -> (
        Arc<Self>,
        UnboundedReceiver<(VenueBookKey, watch::Receiver<OrderBook>)>,
    ) {
        Self::with_max_depth(DEFAULT_L2_MAX_DEPTH)
    }

    pub fn with_max_depth(
        max_depth: usize,
    ) -> (
        Arc<Self>,
        UnboundedReceiver<(VenueBookKey, watch::Receiver<OrderBook>)>,
    ) {
        let (register_tx, register_rx) = mpsc::unbounded_channel();
        (
            Arc::new(Self {
                senders: Mutex::new(HashMap::new()),
                register_tx,
                max_depth,
            }),
            register_rx,
        )
    }

    pub const fn max_depth(&self) -> usize {
        self.max_depth
    }

    pub fn get_sender(&self, key: VenueBookKey) -> watch::Sender<OrderBook> {
        let mut senders = self.senders.lock().unwrap();
        if let Some(sender) = senders.get(&key) {
            sender.clone()
        } else {
            let (tx, rx) = watch::channel(OrderBook::default());
            let _ = self.register_tx.send((key.clone(), rx));
            senders.insert(key, tx.clone());
            tx
        }
    }

    /// Fetch the latest orderbook for `key` if the publisher has produced
    /// at least one. Returns `None` if nothing has been registered yet.
    pub fn snapshot(&self, key: &VenueBookKey) -> Option<OrderBook> {
        let senders = self.senders.lock().unwrap();
        senders.get(key).map(|tx| tx.borrow().clone())
    }
}

/// Bundle of the two market-data registries connectors publish into.
///
/// Top-of-book and L2 depth are deliberately kept as separate watch
/// channels because their cadences diverge at the venue — Binance's
/// `@bookTicker` stream fires faster than `@depth@100ms`, and the
/// top-of-book payload is ~16× smaller. Bundling them here is a
/// signature-cleanup, not a semantic merge.
///
/// Cheap to clone — both fields are `Arc`s.
#[derive(Clone)]
pub struct MarketDataRegistry {
    pub top: Arc<TopBookRegistry>,
    pub l2: Arc<L2DepthRegistry>,
}

/// The consumer side of [`MarketDataRegistry`]. The engine owns these
/// receivers and feeds them into its crank-loop `StreamMap`s.
pub struct MarketDataReceivers {
    pub top_rx: UnboundedReceiver<(VenueBookKey, watch::Receiver<TopBookUpdate>)>,
    pub l2_rx: UnboundedReceiver<(VenueBookKey, watch::Receiver<OrderBook>)>,
}

impl MarketDataRegistry {
    /// Build both registries with the [`L2DepthRegistry`] default depth.
    pub fn new() -> (Self, MarketDataReceivers) {
        Self::with_max_depth(DEFAULT_L2_MAX_DEPTH)
    }

    pub fn with_max_depth(max_depth: usize) -> (Self, MarketDataReceivers) {
        let (top, top_rx) = TopBookRegistry::new();
        let (l2, l2_rx) = L2DepthRegistry::with_max_depth(max_depth);
        (Self { top, l2 }, MarketDataReceivers { top_rx, l2_rx })
    }
}
