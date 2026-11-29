use anyhow::Result;
use rengine_interfaces::{ExchangeExecution, LiveExecution, PaperExecution};
use rengine_metrics::counters::increment_counter;
use rengine_types::{
    Account, BookKey, BulkPostResult, BulkPostStatus, CanonicalInstrument, Clock, EntryPermit,
    ExecutionType, Instrument, Mapping, OpenOrder, OrderActions, OrderInfo, OrderPermit,
    OrderReference, ReduceOnlyPermit, SystemClock, ValidatedOrderInfo, ValidationError,
};
use std::{
    any::Any,
    collections::HashMap,
    fmt,
    hash::Hash,
    marker::PhantomData,
    sync::Arc,
    time::Duration,
};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, error};

const ACCOUNT_MAILBOX_CAPACITY: usize = 1024;
const MAX_CACHE_ENTRIES_PER_ACCOUNT: usize = 4096;

pub trait ExecutionMode: Send + Sync + 'static {}

#[derive(Debug, Clone, Copy, Default)]
pub struct PaperMode;

#[derive(Debug, Clone, Copy, Default)]
pub struct LiveMode;

#[derive(Debug, Clone, Copy, Default)]
pub struct MixedMode;

impl ExecutionMode for PaperMode {}
impl ExecutionMode for LiveMode {}
impl ExecutionMode for MixedMode {}

#[derive(Debug, Error)]
pub enum ExecutionError {
    #[error("no exchange registered for venue {0:?}")]
    UnknownAccount(Account),
    #[error("execution mailbox full for account {0:?}")]
    MailboxFull(Account),
    #[error("permit account {permit} does not match order account {target}")]
    PermitAccountMismatch { permit: Account, target: Account },
    #[error("reduce-only permit cannot authorize non-reduce-only action on {0}")]
    InsufficientPermit(Account),
    #[error("reduce-only submission contains non-reduce-only order")]
    NotReduceOnly,
    #[error("invalid order payload: {0}")]
    InvalidOrder(#[from] ValidationError),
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

pub(crate) type InflightGuard = Box<dyn Any + Send>;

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

#[derive(Clone)]
pub struct AccountDispatchHandle {
    account: Account,
    mappings: Mapping,
    tx: mpsc::Sender<AccountCmd>,
}

impl AccountDispatchHandle {
    pub fn account(&self) -> &Account {
        &self.account
    }

    pub async fn flush(&self) {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(AccountCmd::Flush(tx)).await.is_ok() {
            let _ = rx.await;
        }
    }

    pub fn submit_entry(
        &self,
        permit: EntryPermit,
        orders: Vec<(CanonicalInstrument, ValidatedOrderInfo)>,
    ) -> Result<(), ExecutionError> {
        if permit.account() != &self.account {
            return Err(ExecutionError::PermitAccountMismatch {
                permit: permit.account().clone(),
                target: self.account.clone(),
            });
        }
        drop(permit);
        self.send_posts(orders)
    }

    pub fn submit_reduce_only(
        &self,
        permit: ReduceOnlyPermit,
        orders: Vec<(CanonicalInstrument, ValidatedOrderInfo)>,
    ) -> Result<(), ExecutionError> {
        if permit.account() != &self.account {
            return Err(ExecutionError::PermitAccountMismatch {
                permit: permit.account().clone(),
                target: self.account.clone(),
            });
        }
        if orders.iter().any(|(_, info)| !info.is_reduce_only()) {
            return Err(ExecutionError::NotReduceOnly);
        }
        drop(permit);
        self.send_posts(orders)
    }

    fn send_posts(
        &self,
        orders: Vec<(CanonicalInstrument, ValidatedOrderInfo)>,
    ) -> Result<(), ExecutionError> {
        if orders.is_empty() {
            return Ok(());
        }
        let mut mapped = Vec::with_capacity(orders.len());
        for (instrument, order) in orders {
            let canonical_inst = Instrument::from(instrument);
            let native = self
                .mappings
                .reverse_map_instrument(&self.account.venue, &canonical_inst)?;
            mapped.push((native, order.into_order_info()));
        }
        self.tx
            .try_send(AccountCmd::Post {
                orders: mapped,
                _guard: None,
            })
            .map_err(|err| match err {
                mpsc::error::TrySendError::Full(_) => {
                    ExecutionError::MailboxFull(self.account.clone())
                }
                mpsc::error::TrySendError::Closed(_) => {
                    ExecutionError::UnknownAccount(self.account.clone())
                }
            })
    }

    pub fn submit_cancels(
        &self,
        permit: ReduceOnlyPermit,
        cancels: Vec<(CanonicalInstrument, OrderReference)>,
    ) -> Result<(), ExecutionError> {
        if permit.account() != &self.account {
            return Err(ExecutionError::PermitAccountMismatch {
                permit: permit.account().clone(),
                target: self.account.clone(),
            });
        }
        drop(permit);
        if cancels.is_empty() {
            return Ok(());
        }
        let mut mapped = Vec::with_capacity(cancels.len());
        for (instrument, order_ref) in cancels {
            let canonical_inst = Instrument::from(instrument);
            let native = self
                .mappings
                .reverse_map_instrument(&self.account.venue, &canonical_inst)?;
            mapped.push((native, order_ref));
        }
        self.tx
            .try_send(AccountCmd::Cancel {
                cancels: mapped,
                _guard: None,
            })
            .map_err(|err| match err {
                mpsc::error::TrySendError::Full(_) => {
                    ExecutionError::MailboxFull(self.account.clone())
                }
                mpsc::error::TrySendError::Closed(_) => {
                    ExecutionError::UnknownAccount(self.account.clone())
                }
            })
    }

    pub fn submit_modifies(
        &self,
        permit: EntryPermit,
        modifies: Vec<(CanonicalInstrument, OrderReference, ValidatedOrderInfo)>,
    ) -> Result<(), ExecutionError> {
        if permit.account() != &self.account {
            return Err(ExecutionError::PermitAccountMismatch {
                permit: permit.account().clone(),
                target: self.account.clone(),
            });
        }
        drop(permit);
        if modifies.is_empty() {
            return Ok(());
        }
        let mut mapped = Vec::with_capacity(modifies.len());
        for (instrument, order_ref, order) in modifies {
            let canonical_inst = Instrument::from(instrument);
            let native = self
                .mappings
                .reverse_map_instrument(&self.account.venue, &canonical_inst)?;
            mapped.push((native, order_ref, order.into_order_info()));
        }
        self.tx
            .try_send(AccountCmd::Modify {
                modifies: mapped,
                _guard: None,
            })
            .map_err(|err| match err {
                mpsc::error::TrySendError::Full(_) => {
                    ExecutionError::MailboxFull(self.account.clone())
                }
                mpsc::error::TrySendError::Closed(_) => {
                    ExecutionError::UnknownAccount(self.account.clone())
                }
            })
    }

    pub fn dispatch_authorized(
        &self,
        permit: OrderPermit,
        action: OrderActions,
    ) -> Result<(), ExecutionError> {
        match action {
            OrderActions::BulkPost((account, orders, _)) => {
                if account != self.account || permit.account() != &self.account {
                    return Err(ExecutionError::PermitAccountMismatch {
                        permit: permit.account().clone(),
                        target: account,
                    });
                }
                let validated: Vec<(CanonicalInstrument, ValidatedOrderInfo)> = orders
                    .into_iter()
                    .map(|(inst, info)| {
                        Ok((CanonicalInstrument::try_from(inst)?, info.validate()?))
                    })
                    .collect::<Result<_, ValidationError>>()?;
                match permit {
                    OrderPermit::Entry(p) => self.submit_entry(p, validated),
                    OrderPermit::ReduceOnly(p) => self.submit_reduce_only(p, validated),
                }
            }
            OrderActions::BulkCancel((account, cancels, _)) => {
                if account != self.account || permit.account() != &self.account {
                    return Err(ExecutionError::PermitAccountMismatch {
                        permit: permit.account().clone(),
                        target: account,
                    });
                }
                let validated: Vec<(CanonicalInstrument, OrderReference)> = cancels
                    .into_iter()
                    .map(|(inst, order_ref)| Ok((CanonicalInstrument::try_from(inst)?, order_ref)))
                    .collect::<Result<_, ValidationError>>()?;
                let ro = match permit {
                    OrderPermit::ReduceOnly(p) => p,
                    OrderPermit::Entry(p) => {
                        let acc = p.account().clone();
                        drop(p);
                        rengine_types::State::mint_reduce_only_permit(&acc)
                    }
                };
                self.submit_cancels(ro, validated)
            }
            OrderActions::BulkModify((account, modifies, _)) => {
                if account != self.account || permit.account() != &self.account {
                    return Err(ExecutionError::PermitAccountMismatch {
                        permit: permit.account().clone(),
                        target: account,
                    });
                }
                let entry = match permit {
                    OrderPermit::Entry(p) => p,
                    OrderPermit::ReduceOnly(_) => {
                        return Err(ExecutionError::InsufficientPermit(account));
                    }
                };
                let validated: Vec<(CanonicalInstrument, OrderReference, ValidatedOrderInfo)> =
                    modifies
                        .into_iter()
                        .map(|(inst, order_ref, info)| {
                            Ok((
                                CanonicalInstrument::try_from(inst)?,
                                order_ref,
                                info.validate()?,
                            ))
                        })
                        .collect::<Result<_, ValidationError>>()?;
                self.submit_modifies(entry, validated)
            }
        }
    }
}

pub struct ExecutionExchanges<M: ExecutionMode = MixedMode> {
    mappings: Mapping,
    clock: Arc<dyn Clock>,
    actors: HashMap<Account, AccountActor>,
    post_cache: HashMap<Account, HashMap<OrderCacheKey, u64>>,
    cancel_cache: HashMap<Account, HashMap<CancelCacheKey, u64>>,
    _mode: PhantomData<M>,
}

impl<M: ExecutionMode> ExecutionExchanges<M> {
    pub fn new(mapping: Mapping) -> Self {
        Self::new_with_clock(mapping, SystemClock::shared())
    }

    pub fn new_with_clock(mapping: Mapping, clock: Arc<dyn Clock>) -> Self {
        Self {
            mappings: mapping,
            clock,
            actors: HashMap::new(),
            post_cache: HashMap::new(),
            cancel_cache: HashMap::new(),
            _mode: PhantomData,
        }
    }

    pub fn register_paper<E>(&mut self, account: Account, exec: Arc<E>)
    where
        E: PaperExecution + Send + Sync + 'static,
    {
        self.register_actor(account, exec);
    }

    fn register_actor(&mut self, account: Account, exec: Arc<dyn ExchangeExecution + Send + Sync>) {
        let max_response_duration = exec.max_response_duration();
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

    pub fn account_handle(&self, account: &Account) -> Option<AccountDispatchHandle> {
        let actor = self.actors.get(account)?;
        Some(AccountDispatchHandle {
            account: account.clone(),
            mappings: self.mappings.clone(),
            tx: actor.tx.clone(),
        })
    }

    pub async fn flush(&self) {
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
        now_ms: u64,
        cache: &mut HashMap<K, u64>,
        max_dur: Duration,
        items: Vec<T>,
        make_key: F,
    ) -> Vec<T>
    where
        K: Eq + Hash + Clone + fmt::Debug,
        F: Fn(&T) -> K,
    {
        let max_dur_ms = max_dur.as_millis().min(u64::MAX as u128) as u64;
        cache.retain(|_, &mut ts| now_ms.saturating_sub(ts) < max_dur_ms);

        if !cache.is_empty() {
            debug!(
                pending = cache.len(),
                "throttled managed order batch while prior submission pending"
            );
            return Vec::new();
        }

        let mut to_send = Vec::with_capacity(items.len().min(MAX_CACHE_ENTRIES_PER_ACCOUNT));
        for item in items.into_iter().take(MAX_CACHE_ENTRIES_PER_ACCOUNT) {
            let key = make_key(&item);
            cache.insert(key, now_ms);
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

    fn dispatch_posts(
        &mut self,
        account: &Account,
        orders: Vec<(CanonicalInstrument, ValidatedOrderInfo)>,
        execution_type: ExecutionType,
        guard: Option<InflightGuard>,
    ) -> Result<(), ExecutionError> {
        let mut mapped = Vec::with_capacity(orders.len());
        for (instrument, order) in orders {
            let canonical_inst = Instrument::from(instrument);
            let native = self
                .mappings
                .reverse_map_instrument(&account.venue, &canonical_inst)?;
            mapped.push((native, order.into_order_info()));
        }

        let actor = self
            .actors
            .get(account)
            .ok_or_else(|| ExecutionError::UnknownAccount(account.clone()))?;
        let max_dur = actor.max_response_duration;
        let tx = actor.tx.clone();
        let now_ms = self.clock.monotonic_ms();

        let to_send = if execution_type == ExecutionType::Unmanaged {
            mapped
        } else {
            let cache = self.post_cache.entry(account.clone()).or_default();
            Self::filter_new(now_ms, cache, max_dur, mapped, |(inst, info)| {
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
            mpsc::error::TrySendError::Full(_) => ExecutionError::MailboxFull(account.clone()),
            mpsc::error::TrySendError::Closed(_) => ExecutionError::UnknownAccount(account.clone()),
        })
    }

    pub fn submit_entry(
        &mut self,
        permit: EntryPermit,
        orders: Vec<(CanonicalInstrument, ValidatedOrderInfo)>,
        execution_type: ExecutionType,
        guard: Option<InflightGuard>,
    ) -> Result<(), ExecutionError> {
        let account = permit.account().clone();
        drop(permit);
        self.dispatch_posts(&account, orders, execution_type, guard)
    }

    pub fn submit_reduce_only(
        &mut self,
        permit: ReduceOnlyPermit,
        orders: Vec<(CanonicalInstrument, ValidatedOrderInfo)>,
        execution_type: ExecutionType,
        guard: Option<InflightGuard>,
    ) -> Result<(), ExecutionError> {
        if orders.iter().any(|(_, info)| !info.is_reduce_only()) {
            return Err(ExecutionError::NotReduceOnly);
        }
        let account = permit.account().clone();
        drop(permit);
        self.dispatch_posts(&account, orders, execution_type, guard)
    }

    pub fn submit_cancels(
        &mut self,
        permit: ReduceOnlyPermit,
        cancels: Vec<(CanonicalInstrument, OrderReference)>,
        execution_type: ExecutionType,
        guard: Option<InflightGuard>,
    ) -> Result<(), ExecutionError> {
        let account = permit.account().clone();
        drop(permit);

        let mut mapped = Vec::with_capacity(cancels.len());
        for (instrument, order_id) in cancels {
            let canonical_inst = Instrument::from(instrument);
            let native = self
                .mappings
                .reverse_map_instrument(&account.venue, &canonical_inst)?;
            mapped.push((native, order_id));
        }

        let actor = self
            .actors
            .get(&account)
            .ok_or_else(|| ExecutionError::UnknownAccount(account.clone()))?;
        let max_dur = actor.max_response_duration;
        let tx = actor.tx.clone();
        let now_ms = self.clock.monotonic_ms();

        let to_send = if execution_type == ExecutionType::Unmanaged {
            mapped
        } else {
            let cache = self.cancel_cache.entry(account.clone()).or_default();
            Self::filter_new(now_ms, cache, max_dur, mapped, |(inst, order_id)| {
                CancelCacheKey {
                    instrument: inst.clone(),
                    order_id: order_id.clone(),
                }
            })
        };

        if to_send.is_empty() {
            return Ok(());
        }

        tx.try_send(AccountCmd::Cancel {
            cancels: to_send,
            _guard: guard,
        })
        .map_err(|err| match err {
            mpsc::error::TrySendError::Full(_) => ExecutionError::MailboxFull(account),
            mpsc::error::TrySendError::Closed(_) => ExecutionError::UnknownAccount(account),
        })
    }

    pub fn submit_modifies(
        &mut self,
        permit: EntryPermit,
        modifies: Vec<(CanonicalInstrument, OrderReference, ValidatedOrderInfo)>,
        guard: Option<InflightGuard>,
    ) -> Result<(), ExecutionError> {
        let account = permit.account().clone();
        drop(permit);

        let mut mapped = Vec::with_capacity(modifies.len());
        for (instrument, order_ref, order) in modifies {
            let canonical_inst = Instrument::from(instrument);
            let native = self
                .mappings
                .reverse_map_instrument(&account.venue, &canonical_inst)?;
            mapped.push((native, order_ref, order.into_order_info()));
        }

        let actor = self
            .actors
            .get(&account)
            .ok_or_else(|| ExecutionError::UnknownAccount(account.clone()))?;
        let tx = actor.tx.clone();

        if mapped.is_empty() {
            return Ok(());
        }

        tx.try_send(AccountCmd::Modify {
            modifies: mapped,
            _guard: guard,
        })
        .map_err(|err| match err {
            mpsc::error::TrySendError::Full(_) => ExecutionError::MailboxFull(account),
            mpsc::error::TrySendError::Closed(_) => ExecutionError::UnknownAccount(account),
        })
    }

    pub fn dispatch_authorized(
        &mut self,
        permit: OrderPermit,
        action: OrderActions,
        guard: Option<InflightGuard>,
    ) -> Result<(), ExecutionError> {
        match action {
            OrderActions::BulkPost((account, orders, execution_type)) => {
                if permit.account() != &account {
                    return Err(ExecutionError::PermitAccountMismatch {
                        permit: permit.account().clone(),
                        target: account,
                    });
                }
                let validated: Vec<(CanonicalInstrument, ValidatedOrderInfo)> = orders
                    .into_iter()
                    .map(|(inst, info)| {
                        Ok((CanonicalInstrument::try_from(inst)?, info.validate()?))
                    })
                    .collect::<Result<_, ValidationError>>()?;
                match permit {
                    OrderPermit::Entry(entry_permit) => {
                        self.submit_entry(entry_permit, validated, execution_type, guard)
                    }
                    OrderPermit::ReduceOnly(ro_permit) => {
                        self.submit_reduce_only(ro_permit, validated, execution_type, guard)
                    }
                }
            }
            OrderActions::BulkCancel((account, cancels, execution_type)) => {
                if permit.account() != &account {
                    return Err(ExecutionError::PermitAccountMismatch {
                        permit: permit.account().clone(),
                        target: account,
                    });
                }
                let validated: Vec<(CanonicalInstrument, OrderReference)> = cancels
                    .into_iter()
                    .map(|(inst, order_ref)| Ok((CanonicalInstrument::try_from(inst)?, order_ref)))
                    .collect::<Result<_, ValidationError>>()?;
                let ro_permit = match permit {
                    OrderPermit::ReduceOnly(p) => p,
                    OrderPermit::Entry(p) => {
                        let acc = p.account().clone();
                        drop(p);
                        rengine_types::State::mint_reduce_only_permit(&acc)
                    }
                };
                self.submit_cancels(ro_permit, validated, execution_type, guard)
            }
            OrderActions::BulkModify((account, modifies, _execution_type)) => {
                if permit.account() != &account {
                    return Err(ExecutionError::PermitAccountMismatch {
                        permit: permit.account().clone(),
                        target: account,
                    });
                }
                let entry_permit = match permit {
                    OrderPermit::Entry(p) => p,
                    OrderPermit::ReduceOnly(_) => {
                        return Err(ExecutionError::InsufficientPermit(account));
                    }
                };
                let validated: Vec<(CanonicalInstrument, OrderReference, ValidatedOrderInfo)> =
                    modifies
                        .into_iter()
                        .map(|(inst, order_ref, info)| {
                            Ok((
                                CanonicalInstrument::try_from(inst)?,
                                order_ref,
                                info.validate()?,
                            ))
                        })
                        .collect::<Result<_, ValidationError>>()?;
                self.submit_modifies(entry_permit, validated, guard)
            }
        }
    }
}

impl ExecutionExchanges<LiveMode> {
    pub fn register_live<E>(&mut self, account: Account, exec: Arc<E>)
    where
        E: LiveExecution + Send + Sync + 'static,
    {
        self.register_actor(account, exec);
    }
}

impl ExecutionExchanges<MixedMode> {
    pub fn register_live<E>(&mut self, account: Account, exec: Arc<E>)
    where
        E: LiveExecution + Send + Sync + 'static,
    {
        self.register_actor(account, exec);
    }
}
