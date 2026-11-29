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

const ACCOUNT_MAILBOX_CAPACITY: usize = 1024;
const MAX_CACHE_ENTRIES_PER_ACCOUNT: usize = 4096;

#[derive(Debug, Error)]
pub(crate) enum ExecutionError {
    #[error("no exchange registered for venue {0:?}")]
    UnknownAccount(Account),
    #[error("execution mailbox full for account {0:?}")]
    MailboxFull(Account),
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
    tx: mpsc::Sender<AccountCmd>,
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
        let (tx, mut rx) = mpsc::channel::<AccountCmd>(ACCOUNT_MAILBOX_CAPACITY);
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
            if actor.tx.send(AccountCmd::Flush(tx)).await.is_ok() {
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

        let mut to_send = Vec::with_capacity(items.len().min(MAX_CACHE_ENTRIES_PER_ACCOUNT));
        for item in items.into_iter().take(MAX_CACHE_ENTRIES_PER_ACCOUNT) {
            let key = make_key(&item);
            cache.insert(key, now);
            to_send.push(item);
        }
        debug_assert!(cache.len() <= MAX_CACHE_ENTRIES_PER_ACCOUNT);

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

                tx.try_send(AccountCmd::Post {
                    orders: to_send,
                    _guard: guard,
                })
                .map_err(|err| match err {
                    mpsc::error::TrySendError::Full(_) => {
                        ExecutionError::MailboxFull(account.clone())
                    }
                    mpsc::error::TrySendError::Closed(_) => {
                        ExecutionError::UnknownAccount(account.clone())
                    }
                })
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

                tx.try_send(AccountCmd::Cancel {
                    cancels: to_send,
                    _guard: guard,
                })
                .map_err(|err| match err {
                    mpsc::error::TrySendError::Full(_) => {
                        ExecutionError::MailboxFull(account.clone())
                    }
                    mpsc::error::TrySendError::Closed(_) => {
                        ExecutionError::UnknownAccount(account.clone())
                    }
                })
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

                tx.try_send(AccountCmd::Modify {
                    modifies: to_send,
                    _guard: guard,
                })
                .map_err(|err| match err {
                    mpsc::error::TrySendError::Full(_) => {
                        ExecutionError::MailboxFull(account.clone())
                    }
                    mpsc::error::TrySendError::Closed(_) => {
                        ExecutionError::UnknownAccount(account.clone())
                    }
                })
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
