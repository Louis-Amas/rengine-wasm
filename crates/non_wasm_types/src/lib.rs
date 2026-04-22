use rengine_types::{Action, Level, OrderBook, TopBookUpdate, VenueBookKey};
use rust_decimal::Decimal;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::sync::{
    mpsc::{self, error::TrySendError, UnboundedReceiver, UnboundedSender},
    watch,
};
use tracing::error;

pub type ChangesTx = mpsc::Sender<Vec<Action>>;

pub fn send_changes(tx: &ChangesTx, actions: Vec<Action>) {
    if let Err(TrySendError::Full(_msg)) = tx.try_send(actions) {
        error!("couldn't send action channel full");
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
