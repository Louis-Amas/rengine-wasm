//! Small owned views, never a clone of State or a handle to its live lock.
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

/// No strategy storage, EVM state, history, or other accounts. Sent by move;
/// there is no second consumer requiring an Arc or another copy of this view.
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

    /// Decision context: scoped account/markets, top quotes, and indicator values.
    pub async fn read(&self, account: &Account, instruments: &[Instrument]) -> Option<Snapshot> {
        self.request(account, instruments, View::Portfolio).await
    }

    /// Order validation: one book's depth/spec, ALL account positions/orders and
    /// balances, and exact indicators. Other markets' depth is never copied.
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

    /// Wake polling: only watched top quotes and exact indicator values.
    pub async fn read_wake(
        &self,
        account: &Account,
        instruments: &[Instrument],
        indicators: Vec<IndicatorKey>,
    ) -> Option<Snapshot> {
        self.request(account, instruments, View::Wake(indicators))
            .await
    }

    /// Only the consumer waits. Overload, a busy crank, or shutdown fails closed;
    /// a late reply is discarded rather than retained as a stale trading cache.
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
    /// Called synchronously by the crank. No consumer-owned lock, I/O, or await.
    /// The receiver owns the copy; dropping/holding it cannot pin live state.
    pub fn respond(self, state: Option<&State>) {
        if self.reply.is_closed() {
            return;
        }
        let snapshot = state.map(|state| {
            // Measure only the work performed on crank, not queueing, model I/O
            // or JSON serialization. Busy/cancelled requests perform no copy.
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

#[cfg(test)]
mod tests {
    use super::*;
    use rengine_metrics::latencies::get_all_nonempty_stats;

    #[tokio::test]
    async fn copy_metrics_distinguish_views_and_skip_requests_without_a_copy() {
        let (client, mut requests) = SnapshotClient::channel();
        let account: Account = "mock-exchange|perp|demo".parse().unwrap();
        let instruments = vec![Instrument::from("btc/usdc-perp")];
        let mut state = State::default();
        state.indicators.insert("watched".into(), Decimal::ONE);
        for instrument in [&instruments[0], &Instrument::from("eth/usdc-perp")] {
            let key = BookKey {
                account: account.clone(),
                instrument: instrument.clone(),
            };
            state.positions.insert(
                key.clone(),
                PerpPosition {
                    size: Decimal::ONE,
                    ..Default::default()
                },
            );
            state.open_orders.insert(
                key,
                HashMap::from([(
                    "order".into(),
                    OrderInfo::new(
                        rengine_types::Side::Bid,
                        Decimal::ONE,
                        Decimal::ONE,
                        rengine_types::TimeInForce::ImmediateOrCancel,
                    ),
                )]),
            );
            state.orderbooks.insert(
                VenueBookKey {
                    venue: account.venue.clone(),
                    instrument: instrument.clone(),
                },
                OrderBook {
                    bids: vec![
                        rengine_types::Level {
                            price: Decimal::ONE,
                            size: Decimal::ONE
                        };
                        3
                    ],
                    asks: vec![
                        rengine_types::Level {
                            price: Decimal::ONE,
                            size: Decimal::ONE
                        };
                        3
                    ],
                    sequence: 1,
                    received_at_ms: 1,
                },
            );
        }
        let other = BookKey {
            account: "mock-exchange|perp|other".parse().unwrap(),
            instrument: instruments[0].clone(),
        };
        state.positions.insert(
            other.clone(),
            PerpPosition {
                size: Decimal::ONE,
                ..Default::default()
            },
        );
        state.open_orders.insert(other, HashMap::new());
        let ids = [
            "agent_snapshot_copy_portfolio",
            "agent_snapshot_copy_order",
            "agent_snapshot_copy_wake",
        ];
        for (view, id) in ids.iter().enumerate() {
            let read = async {
                match view {
                    0 => client.read(&account, &instruments).await,
                    1 => {
                        client
                            .read_order(&account, &instruments[0], vec!["watched".into()])
                            .await
                    }
                    _ => {
                        client
                            .read_wake(&account, &instruments, vec!["watched".into()])
                            .await
                    }
                }
            };
            let (snapshot, ()) = tokio::join!(read, async {
                requests.recv().await.unwrap().respond(Some(&state));
            });
            let snapshot = snapshot.unwrap();
            assert_eq!(snapshot.indicators.get("watched"), Some(&Decimal::ONE));
            assert_eq!(snapshot.positions.len(), if view == 2 { 0 } else { 2 });
            assert_eq!(snapshot.open_orders.len(), if view == 2 { 0 } else { 2 });
            assert!(snapshot.positions.keys().all(|key| key.account == account));
            assert!(snapshot
                .open_orders
                .keys()
                .all(|key| key.account == account));
            assert_eq!(snapshot.orderbooks.len(), 1);
            let (key, book) = snapshot.orderbooks.iter().next().unwrap();
            assert_eq!(key.instrument, instruments[0]);
            assert_eq!(book.bids.len(), if view == 1 { 3 } else { 1 });
            assert_eq!(book.asks.len(), if view == 1 { 3 } else { 1 });
            let stats = get_all_nonempty_stats();
            let row = stats.iter().find(|row| row.latency_id == *id).unwrap();
            assert_eq!(row.count, 1);
            assert_eq!(row.min_us, row.max_us);
            assert_eq!(row.total_us, row.max_us);
        }

        let (busy, ()) = tokio::join!(client.read(&account, &instruments), async {
            requests.recv().await.unwrap().respond(None);
        });
        assert!(busy.is_none());

        let pending = tokio::spawn(async move { client.read(&account, &instruments).await });
        let abandoned = requests.recv().await.unwrap();
        pending.abort();
        assert!(matches!(pending.await, Err(error) if error.is_cancelled()));
        abandoned.respond(Some(&state));
        for id in ids {
            let stats = get_all_nonempty_stats();
            assert_eq!(
                stats.iter().find(|row| row.latency_id == id).unwrap().count,
                1
            );
        }
    }
}
