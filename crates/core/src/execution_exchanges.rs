use anyhow::Result;
use rengine_interfaces::ExchangeExecution;
use rengine_metrics::counters::increment_counter;
use rengine_types::{
    Account, BookKey, BulkPostResult, BulkPostStatus, ExecutionRequest, ExecutionType, Instrument,
    Mapping, OpenOrder, OrderActions, OrderInfo, OrderReference,
};
use std::{
    any::Any,
    collections::HashMap,
    fmt,
    hash::Hash,
    sync::Arc,
    time::{Duration, Instant},
};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, error};

#[derive(Debug, Error)]
pub(crate) enum ExecutionError {
    #[error("no exchange registered for venue {0:?}")]
    UnknownAccount(Account),
    #[error(transparent)]
    Exchange(#[from] anyhow::Error),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct OrderCacheKey {
    instrument: Instrument,
    info: OrderInfo,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CancelCacheKey {
    instrument: Instrument,
    order_id: OrderReference,
}

type InflightGuard = Box<dyn Any + Send>;

enum AccountCmd {
    Post {
        orders: Vec<(Instrument, OrderInfo)>,
        _guard: Option<InflightGuard>,
    },
    Cancel {
        cancels: Vec<(Instrument, OrderReference)>,
        _guard: Option<InflightGuard>,
    },
    Modify {
        modifies: Vec<(Instrument, OrderReference, OrderInfo)>,
        _guard: Option<InflightGuard>,
    },
    Flush(oneshot::Sender<()>),
}

struct AccountActor {
    max_response_duration: Duration,
    tx: mpsc::UnboundedSender<AccountCmd>,
}

pub(crate) struct ExecutionExchanges {
    mappings: Mapping,
    actors: HashMap<Account, AccountActor>,
    post_cache: HashMap<Account, HashMap<OrderCacheKey, Instant>>,
    cancel_cache: HashMap<Account, HashMap<CancelCacheKey, Instant>>,
}

impl ExecutionExchanges {
    pub(crate) fn new(mapping: Mapping) -> Self {
        Self {
            mappings: mapping,
            actors: HashMap::new(),
            post_cache: HashMap::new(),
            cancel_cache: HashMap::new(),
        }
    }

    pub(crate) fn register<E>(&mut self, account: Account, exec: Arc<E>)
    where
        E: ExchangeExecution + Send + Sync + 'static,
    {
        let max_response_duration = exec.max_response_duration();
        let exec: Arc<dyn ExchangeExecution + Send + Sync> = exec;
        let counter_key: rengine_types::SharedStr =
            format!("{}|execution", account.venue.as_str()).into();
        let (tx, mut rx) = mpsc::unbounded_channel::<AccountCmd>();
        let actor_account = account.clone();

        tokio::spawn(async move {
            while let Some(cmd) = rx.recv().await {
                match cmd {
                    AccountCmd::Post { orders, _guard } => {
                        if let Err(err) = exec.post_orders(orders).await {
                            error!(account = %actor_account, ?err, "error posting orders");
                        }
                        increment_counter(counter_key.clone());
                        drop(_guard);
                    }
                    AccountCmd::Cancel { cancels, _guard } => {
                        if let Err(err) = exec.cancel_orders(cancels).await {
                            error!(account = %actor_account, ?err, "error cancelling orders");
                        }
                        increment_counter(counter_key.clone());
                        drop(_guard);
                    }
                    AccountCmd::Modify { modifies, _guard } => {
                        if let Err(err) = exec.modify_orders(modifies).await {
                            error!(account = %actor_account, ?err, "error modifying orders");
                        }
                        increment_counter(counter_key.clone());
                        drop(_guard);
                    }
                    AccountCmd::Flush(reply) => {
                        let _ = reply.send(());
                    }
                }
            }
        });

        self.actors.insert(
            account,
            AccountActor {
                max_response_duration,
                tx,
            },
        );
    }

    pub(crate) async fn flush(&self) {
        let mut waiters = Vec::with_capacity(self.actors.len());
        for actor in self.actors.values() {
            let (tx, rx) = oneshot::channel();
            if actor.tx.send(AccountCmd::Flush(tx)).is_ok() {
                waiters.push(rx);
            }
        }
        for rx in waiters {
            let _ = rx.await;
        }
    }

    fn filter_new<K, T, F>(
        cache: &mut HashMap<K, Instant>,
        max_dur: Duration,
        items: Vec<T>,
        make_key: F,
    ) -> Vec<T>
    where
        K: Eq + Hash + Clone + fmt::Debug,
        F: Fn(&T) -> K,
    {
        let now = Instant::now();
        cache.retain(|_, &mut ts| now.duration_since(ts) < max_dur);

        if !cache.is_empty() {
            debug!(pending = cache.len(), "throttled managed order batch while prior submission pending");
            return Vec::new();
        }

        let mut to_send = Vec::with_capacity(items.len());
        for item in items {
            let key = make_key(&item);
            cache.insert(key, now);
            to_send.push(item);
        }

        to_send
    }

    pub(crate) fn remove_open_order(
        &mut self,
        book_key: &BookKey,
        open_order: &OpenOrder,
    ) -> Result<()> {
        let Some(map) = self.post_cache.get_mut(&book_key.account) else {
            return Ok(());
        };

        let native_instrument = self
            .mappings
            .reverse_map_instrument(&book_key.account.venue, &book_key.instrument)?;

        let key = OrderCacheKey {
            instrument: native_instrument,
            info: open_order.info.clone(),
        };
        if map.remove(&key).is_some() {
            debug!(?key, ?open_order, "remove open order from cache");
        } else {
            debug!(?key, "open order has no pending managed submission");
        }

        Ok(())
    }

    pub(crate) fn release_post_results(&mut self, results: &[BulkPostResult]) {
        for post in results {
            let settled_without_resting = matches!(
                post.status,
                BulkPostStatus::Error(_) | BulkPostStatus::Filled { .. }
            );
            if !settled_without_resting {
                continue;
            }
            if let Some(cloid) = &post.order.client_order_id {
                for map in self.post_cache.values_mut() {
                    map.retain(|k, _| k.info.client_order_id.as_ref() != Some(cloid));
                }
            } else {
                for map in self.post_cache.values_mut() {
                    map.clear();
                }
            }
        }
    }

    pub(crate) fn dispatch_order_action(
        &mut self,
        mut action: OrderActions,
        guard: Option<InflightGuard>,
    ) -> Result<(), ExecutionError> {
        match &mut action {
            OrderActions::BulkPost((account, orders, execution_type)) => {
                for (instrument, _order) in &mut *orders {
                    let mapping = self
                        .mappings
                        .reverse_map_instrument(&account.venue, instrument)?;
                    *instrument = mapping;
                }

                let actor = self
                    .actors
                    .get(account)
                    .ok_or_else(|| ExecutionError::UnknownAccount(account.clone()))?;
                let max_dur = actor.max_response_duration;
                let tx = actor.tx.clone();

                let to_send = if *execution_type == ExecutionType::Unmanaged {
                    std::mem::take(orders)
                } else {
                    let cache = self.post_cache.entry(account.clone()).or_default();
                    Self::filter_new(cache, max_dur, std::mem::take(orders), |(inst, info)| {
                        OrderCacheKey {
                            instrument: inst.clone(),
                            info: info.clone(),
                        }
                    })
                };

                if to_send.is_empty() {
                    return Ok(());
                }

                tx.send(AccountCmd::Post {
                    orders: to_send,
                    _guard: guard,
                })
                .map_err(|_| ExecutionError::UnknownAccount(account.clone()))
            }

            OrderActions::BulkCancel((account, cancels, execution_type)) => {
                for (instrument, _order) in &mut *cancels {
                    let mapping = self
                        .mappings
                        .reverse_map_instrument(&account.venue, instrument)?;
                    *instrument = mapping;
                }

                let actor = self
                    .actors
                    .get(account)
                    .ok_or_else(|| ExecutionError::UnknownAccount(account.clone()))?;
                let max_dur = actor.max_response_duration;
                let tx = actor.tx.clone();

                let to_send = if *execution_type == ExecutionType::Unmanaged {
                    std::mem::take(cancels)
                } else {
                    let cache = self.cancel_cache.entry(account.clone()).or_default();
                    Self::filter_new(
                        cache,
                        max_dur,
                        std::mem::take(cancels),
                        |(inst, order_id)| CancelCacheKey {
                            instrument: inst.clone(),
                            order_id: order_id.clone(),
                        },
                    )
                };

                if to_send.is_empty() {
                    return Ok(());
                }

                tx.send(AccountCmd::Cancel {
                    cancels: to_send,
                    _guard: guard,
                })
                .map_err(|_| ExecutionError::UnknownAccount(account.clone()))
            }

            OrderActions::BulkModify((account, modifies, _execution_type)) => {
                for (instrument, _, _) in &mut *modifies {
                    let mapping = self
                        .mappings
                        .reverse_map_instrument(&account.venue, instrument)?;
                    *instrument = mapping;
                }

                let actor = self
                    .actors
                    .get(account)
                    .ok_or_else(|| ExecutionError::UnknownAccount(account.clone()))?;
                let tx = actor.tx.clone();

                let to_send = std::mem::take(modifies);
                if to_send.is_empty() {
                    return Ok(());
                }

                tx.send(AccountCmd::Modify {
                    modifies: to_send,
                    _guard: guard,
                })
                .map_err(|_| ExecutionError::UnknownAccount(account.clone()))
            }
        }
    }

    #[allow(dead_code)]
    pub(crate) async fn handle_execution_request(
        &mut self,
        req: ExecutionRequest,
    ) -> Result<(), ExecutionError> {
        if let ExecutionRequest::Orderbook(action) = req {
            self.dispatch_order_action(action, None)?;
            self.flush().await;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rengine_interfaces::test_utils::MockExchange;
    use rengine_types::{
        Instrument, InstrumentDetails, Mapping, MappingInner, MarketType, OrderInfo,
        OrderReference, Side, Symbol, TimeInForce, Venue,
    };
    use rust_decimal_macros::dec;
    use std::{collections::HashMap, sync::Arc, time::Duration};
    use tokio::time;

    fn test_mapping(venue: &Venue, instrument: &Instrument) -> Mapping {
        let details = InstrumentDetails {
            base: Symbol::from("eth"),
            quote: Symbol::from("usdc"),
            market_type: MarketType::Spot,
        };
        let mut instruments = HashMap::new();
        instruments.insert(instrument.clone(), details);
        let inner = MappingInner::from_venue_parts(venue.clone(), instruments, HashMap::new());
        Mapping::new(inner)
    }

    #[tokio::test]
    async fn test_bulk_post_filters_and_ttl() {
        let venue: Venue = "test".into();
        let instrument: Instrument = "eth/usdc-spot".into();
        let mut execs = ExecutionExchanges::new(test_mapping(&venue, &instrument));
        let account = Account {
            venue,
            account_id: "test".into(),
            market_type: MarketType::Spot,
        };

        let info = OrderInfo {
            size: dec!(10),
            price: dec!(100.0),
            side: Side::Ask,
            tif: TimeInForce::PostOnly,
            client_order_id: None,
            order_type: Default::default(),
        };

        let max_dur = Duration::from_millis(50);

        let instrument_mappings = Mapping::default();
        let mock = Arc::new(MockExchange::new(instrument_mappings, max_dur));
        execs.register(account.clone(), mock.clone());

        // Private streams also report unmanaged/external orders. Their absence
        // from the managed submission cache is normal, not a reconciliation error.
        execs
            .remove_open_order(
                &BookKey {
                    account: account.clone(),
                    instrument: instrument.clone(),
                },
                &OpenOrder {
                    info: info.clone(),
                    original_size: info.size,
                    is_snapshot: false,
                },
            )
            .unwrap();

        // First post: should go through.
        let req = ExecutionRequest::Orderbook(OrderActions::BulkPost((
            account.clone(),
            vec![(instrument.clone(), info.clone())],
            ExecutionType::Managed,
        )));
        execs.handle_execution_request(req).await.unwrap();
        {
            let posted = mock.posted_orders.lock().unwrap();
            assert_eq!(posted.len(), 1);
            assert_eq!(posted[0], (instrument.clone(), info.clone()));
        }

        // Immediate second post: filtered by TTL, so no new call.
        let req2 = ExecutionRequest::Orderbook(OrderActions::BulkPost((
            account.clone(),
            vec![(instrument.clone(), info.clone())],
            ExecutionType::Managed,
        )));
        execs.handle_execution_request(req2).await.unwrap();
        {
            let posted = mock.posted_orders.lock().unwrap();
            assert_eq!(posted.len(), 1, "Second post should be filtered");
        }

        // Wait for TTL to expire...
        time::sleep(max_dur).await;

        // Third post after TTL: should go through again.
        let req3 = ExecutionRequest::Orderbook(OrderActions::BulkPost((
            account.clone(),
            vec![(instrument.clone(), info.clone())],
            ExecutionType::Managed,
        )));
        execs.handle_execution_request(req3).await.unwrap();
        {
            let posted = mock.posted_orders.lock().unwrap();
            assert_eq!(posted.len(), 2);
        }

        let open_order = OpenOrder {
            info: info.clone(),
            original_size: info.size,
            is_snapshot: false,
        };

        execs
            .remove_open_order(
                &BookKey {
                    account: account.clone(),
                    instrument,
                },
                &open_order,
            )
            .unwrap();

        let map = execs.post_cache.get(&account).unwrap();
        assert_eq!(map.len(), 0);
    }

    #[tokio::test]
    async fn test_bulk_cancel_filters_and_ttl() {
        let venue: Venue = "test".into();
        let instrument: Instrument = "eth/usdc-spot".into();
        let mut execs = ExecutionExchanges::new(test_mapping(&venue, &instrument));
        let order_id = 42;
        let max_dur = Duration::from_millis(50);
        let instrument_mappings = Mapping::default();
        let mock = Arc::new(MockExchange::new(instrument_mappings, max_dur));
        let account = Account {
            venue,
            account_id: "test".into(),
            market_type: MarketType::Spot,
        };

        execs.register(account.clone(), mock.clone());

        // First cancel: should go through.
        execs
            .handle_execution_request(ExecutionRequest::Orderbook(OrderActions::BulkCancel((
                account.clone(),
                vec![(
                    instrument.clone(),
                    OrderReference::ExternalOrderId(order_id.to_string().into()),
                )],
                ExecutionType::Managed,
            ))))
            .await
            .unwrap();
        assert_eq!(mock.cancelled_orders.lock().unwrap().len(), 1);

        // Immediate second cancel: filtered by TTL.
        execs
            .handle_execution_request(ExecutionRequest::Orderbook(OrderActions::BulkCancel((
                account.clone(),
                vec![(
                    instrument.clone(),
                    OrderReference::ExternalOrderId(order_id.to_string().into()),
                )],
                ExecutionType::Managed,
            ))))
            .await
            .unwrap();
        assert_eq!(mock.cancelled_orders.lock().unwrap().len(), 1);

        time::sleep(max_dur).await;
        // After TTL: should go through again.
        execs
            .handle_execution_request(ExecutionRequest::Orderbook(OrderActions::BulkCancel((
                account.clone(),
                vec![(
                    instrument.clone(),
                    OrderReference::ExternalOrderId(order_id.to_string().into()),
                )],
                ExecutionType::Managed,
            ))))
            .await
            .unwrap();
        assert_eq!(mock.cancelled_orders.lock().unwrap().len(), 2);
    }

    /// Regression for the post-gate key mismatch: `filter_new` keys the cache
    /// by the venue-native instrument, but `remove_open_order` is called with
    /// the canonical book key. When native != canonical (every real venue),
    /// the early release must still match — otherwise the one-in-flight gate
    /// stays closed until the TTL expires. We use a long TTL so the only way
    /// the third post can go through is an effective `remove_open_order`.
    #[tokio::test]
    async fn test_post_gate_releases_after_remove_with_native_canonical_divergence() {
        let venue: Venue = "test".into();
        let native: Instrument = "ETH".into();
        let canonical: Instrument = "eth/usdc-spot".into();

        // Native "ETH" maps to canonical "eth/usdc-spot": the keys differ.
        let details = InstrumentDetails {
            base: Symbol::from("eth"),
            quote: Symbol::from("usdc"),
            market_type: MarketType::Spot,
        };
        let mut instruments = HashMap::new();
        instruments.insert(native.clone(), details);
        let inner = MappingInner::from_venue_parts(venue.clone(), instruments, HashMap::new());
        let mut execs = ExecutionExchanges::new(Mapping::new(inner));

        let account = Account {
            venue: venue.clone(),
            account_id: "test".into(),
            market_type: MarketType::Spot,
        };
        let info = OrderInfo {
            size: dec!(10),
            price: dec!(100.0),
            side: Side::Ask,
            tif: TimeInForce::PostOnly,
            client_order_id: None,
            order_type: Default::default(),
        };

        // Long TTL: only an explicit remove can release the gate in this test.
        let max_dur = Duration::from_secs(60);
        let mock = Arc::new(MockExchange::new(Mapping::default(), max_dur));
        execs.register(account.clone(), mock.clone());

        let post = || {
            ExecutionRequest::Orderbook(OrderActions::BulkPost((
                account.clone(),
                vec![(canonical.clone(), info.clone())],
                ExecutionType::Managed,
            )))
        };

        // First post (strategy speaks canonical) goes through; the handler
        // reverse-maps to native before caching, and posts in native form.
        execs.handle_execution_request(post()).await.unwrap();
        {
            let posted = mock.posted_orders.lock().unwrap();
            assert_eq!(posted.len(), 1);
            assert_eq!(posted[0].0, native, "order should be posted in native form");
        }

        // Second post within TTL: gate is closed, filtered.
        execs.handle_execution_request(post()).await.unwrap();
        assert_eq!(
            mock.posted_orders.lock().unwrap().len(),
            1,
            "second post must be gated"
        );

        // The order rests: the engine calls remove_open_order with the
        // CANONICAL book key.
        let open_order = OpenOrder {
            info: info.clone(),
            original_size: info.size,
            is_snapshot: false,
        };
        execs
            .remove_open_order(
                &BookKey {
                    account: account.clone(),
                    instrument: canonical.clone(),
                },
                &open_order,
            )
            .unwrap();

        // Gate released immediately (no TTL wait): third post goes through.
        execs.handle_execution_request(post()).await.unwrap();
        assert_eq!(
            mock.posted_orders.lock().unwrap().len(),
            2,
            "gate should release after remove_open_order"
        );
    }
}
