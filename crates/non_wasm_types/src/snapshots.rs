use rengine_metrics::latencies::{record_latency, LatencyId};
use rengine_types::{
    Account, BalanceKey, BookKey, Decimal, IndicatorKey, Instrument, MarketSpec, OrderBook,
    OrderInfo, PerpPosition, ServiceHealth, State, TopBookUpdate, VenueBookKey,
};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};


#[derive(Default)]
pub struct Snapshot {
    pub book: HashMap<VenueBookKey, TopBookUpdate>,
    pub orderbooks: HashMap<VenueBookKey, OrderBook>,
    pub market_specs: HashMap<VenueBookKey, MarketSpec>,
    pub positions: HashMap<BookKey, PerpPosition>,
    pub open_orders: HashMap<BookKey, HashMap<String, OrderInfo>>,
    pub balances: HashMap<BalanceKey, Decimal>,
    pub indicators: HashMap<IndicatorKey, Decimal>,
    pub service_health: HashMap<String, ServiceHealth>,
}

#[derive(Clone)]
pub struct SnapshotClient {
    tx: mpsc::Sender<SnapshotRequest>,
}

enum View {
    Portfolio,
    Order(Vec<IndicatorKey>),
    Wake(Vec<IndicatorKey>),
}

pub struct SnapshotRequest {
    account: Account,
    instruments: Vec<Instrument>,
    view: View,
    reply: oneshot::Sender<Option<Snapshot>>,
}

impl SnapshotClient {
    pub fn channel() -> (Self, mpsc::Receiver<SnapshotRequest>) {
        let (tx, rx) = mpsc::channel(16);
        (Self { tx }, rx)
    }


    pub async fn read(&self, account: &Account, instruments: &[Instrument]) -> Option<Snapshot> {
        self.request(account, instruments, View::Portfolio).await
    }


    pub async fn read_order(
        &self,
        account: &Account,
        instrument: &Instrument,
        indicators: Vec<IndicatorKey>,
    ) -> Option<Snapshot> {
        self.request(
            account,
            std::slice::from_ref(instrument),
            View::Order(indicators),
        )
        .await
    }


    pub async fn read_wake(
        &self,
        account: &Account,
        instruments: &[Instrument],
        indicators: Vec<IndicatorKey>,
    ) -> Option<Snapshot> {
        self.request(account, instruments, View::Wake(indicators))
            .await
    }


    async fn request(
        &self,
        account: &Account,
        instruments: &[Instrument],
        view: View,
    ) -> Option<Snapshot> {
        let (reply, result) = oneshot::channel();
        self.tx
            .try_send(SnapshotRequest {
                account: account.clone(),
                instruments: instruments.to_vec(),
                view,
                reply,
            })
            .ok()?;
        tokio::time::timeout(Duration::from_millis(250), result)
            .await
            .ok()?
            .ok()?
    }
}

impl SnapshotRequest {


    pub fn respond(self, state: Option<&State>) {
        if self.reply.is_closed() {
            return;
        }
        let snapshot = state.map(|state| {


            let metric = match &self.view {
                View::Portfolio => LatencyId::AgentSnapshotCopyPortfolio,
                View::Order(_) => LatencyId::AgentSnapshotCopyOrder,
                View::Wake(_) => LatencyId::AgentSnapshotCopyWake,
            };
            let started = Instant::now();
            let mut snapshot = Snapshot::default();
            match &self.view {
                View::Portfolio => {
                    snapshot.indicators = state.indicators.clone();
                    snapshot.service_health = state
                        .service_health
                        .iter()
                        .filter(|(_, health)| {
                            health
                                .account
                                .as_ref()
                                .is_none_or(|account| account == &self.account)
                        })
                        .map(|(name, health)| (name.clone(), health.clone()))
                        .collect();
                }
                View::Order(keys) | View::Wake(keys) => {
                    for key in keys {
                        if let Some(value) = state.indicators.get(key) {
                            snapshot.indicators.insert(key.clone(), *value);
                        }
                    }
                }
            }
            if !matches!(self.view, View::Wake(_)) {
                snapshot.balances = state
                    .balances
                    .iter()
                    .filter(|(key, _)| key.account == self.account)
                    .map(|(key, value)| (key.clone(), *value))
                    .collect();
                snapshot.positions = state
                    .positions
                    .iter()
                    .filter(|(key, _)| key.account == self.account)
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect();
                snapshot.open_orders = state
                    .open_orders
                    .iter()
                    .filter(|(key, _)| key.account == self.account)
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect();
            }
            for instrument in self.instruments {
                let public = VenueBookKey {
                    venue: self.account.venue.clone(),
                    instrument: instrument.clone(),
                };
                if let Some(book) = state.orderbooks.get(&public) {
                    let depth = if matches!(self.view, View::Order(_)) {
                        book.clone()
                    } else {
                        OrderBook {
                            bids: book.bids.first().cloned().into_iter().collect(),
                            asks: book.asks.first().cloned().into_iter().collect(),
                            sequence: book.sequence,
                            received_at_ms: book.received_at_ms,
                        }
                    };
                    snapshot.orderbooks.insert(public.clone(), depth);
                }
                if matches!(self.view, View::Wake(_)) {
                    continue;
                }
                if let Some(spec) = state.market_specs.get(&public) {
                    snapshot.market_specs.insert(public.clone(), spec.clone());
                }
                if !matches!(self.view, View::Portfolio) {
                    continue;
                }
                if let Some(book) = state.book.get(&public) {
                    snapshot.book.insert(public, book.clone());
                }
            }
            record_latency(metric, started);
            snapshot
        });
        let _ = self.reply.send(snapshot);
    }
}
