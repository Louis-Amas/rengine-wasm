pub mod order;
pub mod reconciliation;
pub mod snapshots;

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


pub type ChangesTx = UnboundedSender<Vec<Action>>;
pub type ChangesRx = UnboundedReceiver<Vec<Action>>;

pub fn send_changes(tx: &ChangesTx, actions: Vec<Action>) {


    if tx.send(actions).is_err() {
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


pub const DEFAULT_L2_MAX_DEPTH: usize = 20;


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


    pub fn snapshot(&self, key: &VenueBookKey) -> Option<OrderBook> {
        let senders = self.senders.lock().unwrap();
        senders.get(key).map(|tx| tx.borrow().clone())
    }
}


#[derive(Clone)]
pub struct MarketDataRegistry {
    pub top: Arc<TopBookRegistry>,
    pub l2: Arc<L2DepthRegistry>,
}


pub struct MarketDataReceivers {
    pub top_rx: UnboundedReceiver<(VenueBookKey, watch::Receiver<TopBookUpdate>)>,
    pub l2_rx: UnboundedReceiver<(VenueBookKey, watch::Receiver<OrderBook>)>,
}

impl MarketDataRegistry {

    pub fn new() -> (Self, MarketDataReceivers) {
        Self::with_max_depth(DEFAULT_L2_MAX_DEPTH)
    }

    pub fn with_max_depth(max_depth: usize) -> (Self, MarketDataReceivers) {
        let (top, top_rx) = TopBookRegistry::new();
        let (l2, l2_rx) = L2DepthRegistry::with_max_depth(max_depth);
        (Self { top, l2 }, MarketDataReceivers { top_rx, l2_rx })
    }
}
