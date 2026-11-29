use crate::execution_exchanges::{
    AccountDispatchHandle, ExecutionError, ExecutionExchanges, ExecutionMode, LiveMode, MixedMode,
    PaperMode,
};
use anyhow::{anyhow, Result};
use arc_swap::ArcSwap;
use futures_util::StreamExt;
use parking_lot::RwLock;
use rengine_interfaces::{LiveExecution, PaperExecution};
use rengine_types::{
    Account, AccountHealthTracker, BalanceKey, BookKey, Clock, Decimal, EntryPermit,
    ExecutionRequest, IndicatorKey, Instrument, Mapping, MarketSpec, OrderActions, OrderBook,
    OrderInfo, OrderPermit, PermitDenied, PerpPosition, ReduceOnlyPermit, ServiceHealth, State,
    StateUpdateKey, StrategyId, Symbol, SystemClock, TopBookUpdate, VenueBookKey,
};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    sync::{oneshot, watch},
    task::JoinHandle,
};
use tokio_stream::{wrappers::WatchStream, StreamMap};
use tracing::{error, warn};
use wasm_runtime::{
    strategy::{LatencyIds, StrategyRuntime},
    FuelConfig, Runtime,
};

const MAX_SHARDED_MARKETS: usize = u16::MAX as usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InstrumentIdx(u16);

impl InstrumentIdx {
    pub const fn index(self) -> usize {
        self.0 as usize
    }

    pub const fn raw(self) -> u16 {
        self.0
    }
}

pub struct MarketSlot {
    idx: InstrumentIdx,
    key: VenueBookKey,
    top_book: watch::Sender<Option<TopBookUpdate>>,
    orderbook: ArcSwap<Option<OrderBook>>,
    orderbook_seq: watch::Sender<u64>,
    market_spec: ArcSwap<Option<MarketSpec>>,
    top_updates: AtomicU64,
    l2_updates: AtomicU64,
}

impl MarketSlot {
    fn new(idx: InstrumentIdx, key: VenueBookKey) -> Self {
        let (top_book, _) = watch::channel(None);
        let (orderbook_seq, _) = watch::channel(0u64);
        Self {
            idx,
            key,
            top_book,
            orderbook: ArcSwap::from_pointee(None),
            orderbook_seq,
            market_spec: ArcSwap::from_pointee(None),
            top_updates: AtomicU64::new(0),
            l2_updates: AtomicU64::new(0),
        }
    }

    pub const fn idx(&self) -> InstrumentIdx {
        self.idx
    }

    pub fn key(&self) -> &VenueBookKey {
        &self.key
    }

    pub fn publish_top_book(&self, update: TopBookUpdate) -> bool {
        let changed = self.top_book.send_if_modified(|current| {
            if current.as_ref() == Some(&update) {
                false
            } else {
                *current = Some(update);
                true
            }
        });
        if changed {
            self.top_updates.fetch_add(1, Ordering::Relaxed);
        }
        changed
    }

    pub fn publish_orderbook(&self, book: OrderBook) {
        let seq = book.sequence;
        self.orderbook.store(Arc::new(Some(book)));
        let next = self.l2_updates.fetch_add(1, Ordering::Relaxed) + 1;
        let _ = self.orderbook_seq.send(seq.max(next));
    }

    pub fn publish_market_spec(&self, spec: MarketSpec) {
        self.market_spec.store(Arc::new(Some(spec)));
    }

    pub fn latest_top_book(&self) -> Option<TopBookUpdate> {
        self.top_book.borrow().clone()
    }

    pub fn latest_orderbook(&self) -> Option<OrderBook> {
        self.orderbook.load().as_ref().clone()
    }

    pub fn load_orderbook(&self) -> Arc<Option<OrderBook>> {
        self.orderbook.load_full()
    }

    pub fn latest_market_spec(&self) -> Option<MarketSpec> {
        self.market_spec.load().as_ref().clone()
    }

    pub fn load_market_spec(&self) -> Arc<Option<MarketSpec>> {
        self.market_spec.load_full()
    }

    pub fn subscribe_top_book(&self) -> watch::Receiver<Option<TopBookUpdate>> {
        self.top_book.subscribe()
    }

    pub fn subscribe_orderbook(&self) -> watch::Receiver<u64> {
        self.orderbook_seq.subscribe()
    }

    pub fn top_update_count(&self) -> u64 {
        self.top_updates.load(Ordering::Relaxed)
    }

    pub fn l2_update_count(&self) -> u64 {
        self.l2_updates.load(Ordering::Relaxed)
    }
}

pub struct AccountSlot {
    account: Account,
    health: RwLock<AccountHealthTracker>,
    health_rev_tx: watch::Sender<u64>,
    balances: ArcSwap<HashMap<Symbol, Decimal>>,
    spot_exposures: ArcSwap<HashMap<Symbol, Decimal>>,
    positions: ArcSwap<HashMap<Instrument, PerpPosition>>,
    open_orders: ArcSwap<HashMap<Instrument, HashMap<String, OrderInfo>>>,
}

impl AccountSlot {
    fn new(account: Account) -> Self {
        let (health_rev_tx, _) = watch::channel(0u64);
        Self {
            health: RwLock::new(AccountHealthTracker::new(account.clone())),
            account,
            health_rev_tx,
            balances: ArcSwap::from_pointee(HashMap::new()),
            spot_exposures: ArcSwap::from_pointee(HashMap::new()),
            positions: ArcSwap::from_pointee(HashMap::new()),
            open_orders: ArcSwap::from_pointee(HashMap::new()),
        }
    }

    pub fn account(&self) -> &Account {
        &self.account
    }

    pub fn set_service_health(
        &self,
        service: String,
        report: ServiceHealth,
        now_ms: u64,
    ) -> u64 {
        let rev = self
            .health
            .write()
            .set_service_health(service, report, now_ms);
        let _ = self.health_rev_tx.send(rev);
        rev
    }

    pub fn health_revision(&self) -> u64 {
        self.health.read().revision()
    }

    pub fn subscribe_health_revision(&self) -> watch::Receiver<u64> {
        self.health_rev_tx.subscribe()
    }

    pub fn mint_entry_permit(
        &self,
        expected_revision: u64,
        now_ms: u64,
    ) -> Result<EntryPermit, PermitDenied> {
        self.health.read().mint_entry_permit(expected_revision, now_ms)
    }

    pub fn mint_reduce_only_permit(&self) -> ReduceOnlyPermit {
        State::mint_reduce_only_permit(&self.account)
    }

    pub fn mint_order_permit(
        &self,
        actions: &OrderActions,
        expected_revision: u64,
        now_ms: u64,
    ) -> Result<OrderPermit, PermitDenied> {
        self.health
            .read()
            .mint_order_permit(actions, expected_revision, now_ms)
    }

    pub fn set_balance(&self, symbol: Symbol, amount: Decimal) {
        let mut next = (**self.balances.load()).clone();
        next.insert(symbol, amount);
        self.balances.store(Arc::new(next));
    }

    pub fn set_spot_exposure(&self, symbol: Symbol, amount: Decimal) {
        let mut next = (**self.spot_exposures.load()).clone();
        next.insert(symbol, amount);
        self.spot_exposures.store(Arc::new(next));
    }

    pub fn spot_exposure(&self, symbol: &Symbol) -> Option<Decimal> {
        self.spot_exposures.load().get(symbol).copied()
    }

    pub fn set_position(&self, instrument: Instrument, position: PerpPosition) {
        let mut next = (**self.positions.load()).clone();
        if position.size.is_zero() {
            next.remove(&instrument);
        } else {
            next.insert(instrument, position);
        }
        self.positions.store(Arc::new(next));
    }

    pub fn set_open_order(&self, instrument: Instrument, order_id: String, info: OrderInfo) {
        let mut next = (**self.open_orders.load()).clone();
        next.entry(instrument).or_default().insert(order_id, info);
        self.open_orders.store(Arc::new(next));
    }

    pub fn remove_open_order(&self, instrument: &Instrument, order_id: &str) {
        let mut next = (**self.open_orders.load()).clone();
        if let Some(orders) = next.get_mut(instrument) {
            orders.remove(order_id);
            if orders.is_empty() {
                next.remove(instrument);
            }
        }
        self.open_orders.store(Arc::new(next));
    }

    pub fn balance(&self, symbol: &Symbol) -> Option<Decimal> {
        self.balances.load().get(symbol).copied()
    }

    pub fn position(&self, instrument: &Instrument) -> Option<PerpPosition> {
        self.positions.load().get(instrument).cloned()
    }

    pub fn open_orders(&self, instrument: &Instrument) -> HashMap<String, OrderInfo> {
        self.open_orders
            .load()
            .get(instrument)
            .cloned()
            .unwrap_or_default()
    }
}

pub struct IndicatorSlot {
    key: IndicatorKey,
    value: watch::Sender<Option<Decimal>>,
}

impl IndicatorSlot {
    fn new(key: IndicatorKey) -> Self {
        let (value, _) = watch::channel(None);
        Self { key, value }
    }

    pub fn key(&self) -> &IndicatorKey {
        &self.key
    }

    pub fn publish(&self, value: Decimal) -> bool {
        self.value.send_if_modified(|cur| {
            if *cur == Some(value) {
                false
            } else {
                *cur = Some(value);
                true
            }
        })
    }

    pub fn latest(&self) -> Option<Decimal> {
        *self.value.borrow()
    }

    pub fn subscribe(&self) -> watch::Receiver<Option<Decimal>> {
        self.value.subscribe()
    }
}

#[derive(Default)]
pub struct ShardedState {
    markets: Vec<Arc<MarketSlot>>,
    market_indices: HashMap<VenueBookKey, InstrumentIdx>,
    accounts: HashMap<Account, Arc<AccountSlot>>,
    indicators: RwLock<HashMap<IndicatorKey, Arc<IndicatorSlot>>>,
}

impl ShardedState {
    pub fn register_market(&mut self, key: VenueBookKey) -> Result<InstrumentIdx> {
        if let Some(&idx) = self.market_indices.get(&key) {
            return Ok(idx);
        }
        if self.markets.len() >= MAX_SHARDED_MARKETS {
            return Err(anyhow!("sharded market capacity exceeded"));
        }
        let idx = InstrumentIdx(self.markets.len() as u16);
        let slot = Arc::new(MarketSlot::new(idx, key.clone()));
        self.markets.push(slot);
        self.market_indices.insert(key, idx);
        Ok(idx)
    }

    pub fn register_account(&mut self, account: Account) -> Arc<AccountSlot> {
        self.accounts
            .entry(account.clone())
            .or_insert_with(|| Arc::new(AccountSlot::new(account)))
            .clone()
    }

    pub fn register_indicator(&self, key: IndicatorKey) -> Arc<IndicatorSlot> {
        if let Some(existing) = self.indicators.read().get(&key) {
            return existing.clone();
        }
        let mut guard = self.indicators.write();
        guard
            .entry(key.clone())
            .or_insert_with(|| Arc::new(IndicatorSlot::new(key)))
            .clone()
    }

    pub fn market_idx(&self, key: &VenueBookKey) -> Option<InstrumentIdx> {
        self.market_indices.get(key).copied()
    }

    pub fn market(&self, idx: InstrumentIdx) -> Option<&Arc<MarketSlot>> {
        self.markets.get(idx.index())
    }

    pub fn market_by_key(&self, key: &VenueBookKey) -> Option<&Arc<MarketSlot>> {
        self.market_idx(key).and_then(|idx| self.market(idx))
    }

    pub fn account(&self, account: &Account) -> Option<&Arc<AccountSlot>> {
        self.accounts.get(account)
    }

    pub fn publish_top_book(&self, idx: InstrumentIdx, update: TopBookUpdate) -> bool {
        self.markets
            .get(idx.index())
            .is_some_and(|slot| slot.publish_top_book(update))
    }

    pub fn publish_orderbook(&self, idx: InstrumentIdx, book: OrderBook) {
        if let Some(slot) = self.markets.get(idx.index()) {
            slot.publish_orderbook(book);
        }
    }

    pub fn publish_indicator(&self, key: &IndicatorKey, value: Decimal) -> bool {
        let slot = self.register_indicator(key.clone());
        slot.publish(value)
    }

    pub fn snapshot_to_state(&self) -> State {
        let mut state = State::default();
        for slot in &self.markets {
            if let Some(top) = slot.latest_top_book() {
                state.book.insert(slot.key.clone(), top);
            }
            if let Some(l2) = slot.latest_orderbook() {
                state.orderbooks.insert(slot.key.clone(), l2);
            }
            if let Some(spec) = slot.latest_market_spec() {
                state.market_specs.insert(slot.key.clone(), spec);
            }
        }
        for (account, slot) in &self.accounts {
            {
                let health = slot.health.read();
                state
                    .order_health_revisions
                    .insert(account.clone(), health.revision());
                for (service, report) in health.services() {
                    state
                        .service_health
                        .insert(format!("{account}:{service}"), report.clone());
                }
            }
            for (symbol, balance) in slot.balances.load().iter() {
                state.balances.insert(
                    BalanceKey {
                        account: account.clone(),
                        symbol: symbol.clone(),
                    },
                    *balance,
                );
            }
            for (symbol, exposure) in slot.spot_exposures.load().iter() {
                state.spot_exposures.insert(
                    BalanceKey {
                        account: account.clone(),
                        symbol: symbol.clone(),
                    },
                    *exposure,
                );
            }
            for (instrument, pos) in slot.positions.load().iter() {
                state.positions.insert(
                    BookKey {
                        account: account.clone(),
                        instrument: instrument.clone(),
                    },
                    pos.clone(),
                );
            }
            for (instrument, orders) in slot.open_orders.load().iter() {
                state.open_orders.insert(
                    BookKey {
                        account: account.clone(),
                        instrument: instrument.clone(),
                    },
                    orders.clone(),
                );
            }
        }
        for (key, slot) in self.indicators.read().iter() {
            if let Some(val) = slot.latest() {
                state.indicators.insert(key.clone(), val);
            }
        }
        state
    }

    pub fn assert_invariants(&self) {
        for (i, slot) in self.markets.iter().enumerate() {
            assert_eq!(slot.idx.index(), i, "dense slot index drift at {i}");
            if let Some(top) = slot.latest_top_book() {
                if top.top_bid.price > Decimal::ZERO && top.top_ask.price > Decimal::ZERO {
                    assert!(
                        top.top_bid.price <= top.top_ask.price,
                        "crossed top book in slot {:?}: {} > {}",
                        slot.key,
                        top.top_bid.price,
                        top.top_ask.price
                    );
                }
            }
            if let Some(l2) = slot.latest_orderbook() {
                if let (Some(bid), Some(ask)) = (l2.bids.first(), l2.asks.first()) {
                    assert!(
                        bid.price <= ask.price,
                        "crossed L2 book in slot {:?}: {} > {}",
                        slot.key,
                        bid.price,
                        ask.price
                    );
                }
            }
        }
        for (account, slot) in &self.accounts {
            for (inst, pos) in slot.positions.load().iter() {
                if !pos.size.is_zero() {
                    assert!(
                        pos.entry_price > Decimal::ZERO,
                        "nonzero position on {account} {inst} has non-positive entry_price {}",
                        pos.entry_price
                    );
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ReactiveSub {
    TopBook(InstrumentIdx),
    OrderBook(InstrumentIdx),
    Indicator(IndicatorKey),
    Timer(Duration),
}

#[derive(Debug, Clone)]
pub enum ReactiveWake {
    TopBook(InstrumentIdx, TopBookUpdate),
    OrderBook(InstrumentIdx, u64),
    Indicator(IndicatorKey, Decimal),
    Timer,
}

pub struct ReactiveContext<'a> {
    state: &'a ShardedState,
    clock: &'a dyn Clock,
}

impl<'a> ReactiveContext<'a> {
    pub fn market(&self, idx: InstrumentIdx) -> Option<&Arc<MarketSlot>> {
        self.state.market(idx)
    }

    pub fn account(&self, account: &Account) -> Option<&Arc<AccountSlot>> {
        self.state.account(account)
    }

    pub fn clock(&self) -> &dyn Clock {
        self.clock
    }
}

pub trait ReactiveStrategy: Send + 'static {
    fn on_wake(&mut self, wake: &ReactiveWake, ctx: &ReactiveContext<'_>) -> Vec<OrderActions>;
}

#[derive(Debug, Default)]
pub struct ActorMetrics {
    pub wakes: AtomicU64,
    pub dispatched: AtomicU64,
    pub permit_denied: AtomicU64,
    pub dispatch_errors: AtomicU64,
}

pub struct StrategyActorHandle {
    pub id: StrategyId,
    pub metrics: Arc<ActorMetrics>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    join: Option<JoinHandle<()>>,
}

impl StrategyActorHandle {
    pub fn wakes(&self) -> u64 {
        self.metrics.wakes.load(Ordering::Relaxed)
    }

    pub fn dispatched(&self) -> u64 {
        self.metrics.dispatched.load(Ordering::Relaxed)
    }

    pub fn permit_denied(&self) -> u64 {
        self.metrics.permit_denied.load(Ordering::Relaxed)
    }

    pub fn dispatch_errors(&self) -> u64 {
        self.metrics.dispatch_errors.load(Ordering::Relaxed)
    }

    pub async fn stop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(join) = self.join.take() {
            let _ = join.await;
        }
    }
}

pub struct ReactiveEngine<M: ExecutionMode = PaperMode> {
    state: Arc<ShardedState>,
    executions: ExecutionExchanges<M>,
    clock: Arc<dyn Clock>,
    actors: Vec<StrategyActorHandle>,
}

impl ReactiveEngine<PaperMode> {
    pub fn new_paper(mapping: Mapping, clock: Arc<dyn Clock>) -> Self {
        Self::new_with_clock(mapping, clock)
    }
}

impl ReactiveEngine<LiveMode> {
    pub fn register_live_account<E>(&mut self, account: Account, exec: Arc<E>) -> Arc<AccountSlot>
    where
        E: LiveExecution + Send + Sync + 'static,
    {
        self.executions.register_live(account.clone(), exec);
        Arc::get_mut(&mut self.state)
            .expect("register accounts before spawning reactive actors")
            .register_account(account)
    }
}

impl ReactiveEngine<MixedMode> {
    pub fn register_live_account<E>(&mut self, account: Account, exec: Arc<E>) -> Arc<AccountSlot>
    where
        E: LiveExecution + Send + Sync + 'static,
    {
        self.executions.register_live(account.clone(), exec);
        Arc::get_mut(&mut self.state)
            .expect("register accounts before spawning reactive actors")
            .register_account(account)
    }
}

impl<M: ExecutionMode> ReactiveEngine<M> {
    pub fn new(mapping: Mapping) -> Self {
        Self::new_with_clock(mapping, SystemClock::shared())
    }

    pub fn new_with_clock(mapping: Mapping, clock: Arc<dyn Clock>) -> Self {
        Self {
            state: Arc::new(ShardedState::default()),
            executions: ExecutionExchanges::new_with_clock(mapping, clock.clone()),
            clock,
            actors: Vec::new(),
        }
    }

    pub fn state(&self) -> &Arc<ShardedState> {
        &self.state
    }

    pub fn clock(&self) -> Arc<dyn Clock> {
        self.clock.clone()
    }

    pub fn register_market(&mut self, key: VenueBookKey) -> Result<InstrumentIdx> {
        Arc::get_mut(&mut self.state)
            .ok_or_else(|| anyhow!("register markets before spawning reactive actors"))?
            .register_market(key)
    }

    pub fn register_paper_account<E>(
        &mut self,
        account: Account,
        exec: Arc<E>,
    ) -> Result<Arc<AccountSlot>>
    where
        E: PaperExecution + Send + Sync + 'static,
    {
        self.executions.register_paper(account.clone(), exec);
        let slot = Arc::get_mut(&mut self.state)
            .ok_or_else(|| anyhow!("register accounts before spawning reactive actors"))?
            .register_account(account);
        Ok(slot)
    }

    pub fn account_dispatch_handle(&self, account: &Account) -> Option<AccountDispatchHandle> {
        self.executions.account_handle(account)
    }

    pub fn set_service_health(
        &self,
        account: &Account,
        service: String,
        report: ServiceHealth,
    ) -> Result<u64> {
        let slot = self
            .state
            .account(account)
            .ok_or_else(|| anyhow!("unknown reactive account {account}"))?;
        Ok(slot.set_service_health(service, report, self.clock.now_ms()))
    }

    pub fn publish_top_book(&self, idx: InstrumentIdx, update: TopBookUpdate) -> bool {
        self.state.publish_top_book(idx, update)
    }

    pub fn publish_orderbook(&self, idx: InstrumentIdx, book: OrderBook) {
        self.state.publish_orderbook(idx, book);
    }

    pub fn publish_indicator(&self, key: &IndicatorKey, value: Decimal) -> bool {
        self.state.publish_indicator(key, value)
    }

    pub fn snapshot(&self) -> State {
        self.state.snapshot_to_state()
    }

    pub fn spawn_native_strategy(
        &mut self,
        id: StrategyId,
        subscriptions: Vec<ReactiveSub>,
        mut strategy: Box<dyn ReactiveStrategy>,
    ) -> Result<Arc<ActorMetrics>> {
        let state = self.state.clone();
        let clock = self.clock.clone();
        let metrics = Arc::new(ActorMetrics::default());
        let metrics_clone = metrics.clone();

        let mut dispatch_handles: HashMap<Account, AccountDispatchHandle> = HashMap::new();
        for account in state.accounts.keys() {
            if let Some(handle) = self.executions.account_handle(account) {
                dispatch_handles.insert(account.clone(), handle);
            }
        }

        let mut top_streams: StreamMap<InstrumentIdx, WatchStream<Option<TopBookUpdate>>> =
            StreamMap::new();
        let mut l2_streams: StreamMap<InstrumentIdx, WatchStream<u64>> = StreamMap::new();
        let mut ind_streams: StreamMap<IndicatorKey, WatchStream<Option<Decimal>>> = StreamMap::new();
        let mut timer_dur: Option<Duration> = None;

        for sub in subscriptions {
            match sub {
                ReactiveSub::TopBook(idx) => {
                    let slot = state
                        .market(idx)
                        .ok_or_else(|| anyhow!("unknown market idx {}", idx.raw()))?;
                    let mut rx = slot.subscribe_top_book();
                    let _ = rx.borrow_and_update();
                    top_streams.insert(idx, WatchStream::from_changes(rx));
                }
                ReactiveSub::OrderBook(idx) => {
                    let slot = state
                        .market(idx)
                        .ok_or_else(|| anyhow!("unknown market idx {}", idx.raw()))?;
                    let mut rx = slot.subscribe_orderbook();
                    let _ = rx.borrow_and_update();
                    l2_streams.insert(idx, WatchStream::from_changes(rx));
                }
                ReactiveSub::Indicator(key) => {
                    let slot = state.register_indicator(key.clone());
                    let mut rx = slot.subscribe();
                    let _ = rx.borrow_and_update();
                    ind_streams.insert(key, WatchStream::from_changes(rx));
                }
                ReactiveSub::Timer(dur) => {
                    timer_dur = Some(dur);
                }
            }
        }

        let (shutdown_tx, mut shutdown_rx) = oneshot::channel();
        let actor_id = id.clone();

        let join = tokio::spawn(async move {
            let mut interval = timer_dur.map(tokio::time::interval);
            if let Some(iv) = &mut interval {
                iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            }
            let mut seen_revisions: HashMap<Account, u64> = state
                .accounts
                .iter()
                .map(|(acc, slot)| (acc.clone(), slot.health_revision()))
                .collect();

            loop {
                let wake = tokio::select! {
                    _ = &mut shutdown_rx => break,
                    Some((idx, maybe_book)) = top_streams.next(), if !top_streams.is_empty() => {
                        match maybe_book {
                            Some(book) => ReactiveWake::TopBook(idx, book),
                            None => continue,
                        }
                    }
                    Some((idx, seq)) = l2_streams.next(), if !l2_streams.is_empty() => {
                        ReactiveWake::OrderBook(idx, seq)
                    }
                    Some((key, maybe_val)) = ind_streams.next(), if !ind_streams.is_empty() => {
                        match maybe_val {
                            Some(v) => ReactiveWake::Indicator(key, v),
                            None => continue,
                        }
                    }
                    _ = async {
                        if let Some(iv) = &mut interval {
                            iv.tick().await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    }, if interval.is_some() => ReactiveWake::Timer,
                };

                for (acc, slot) in &state.accounts {
                    let cur = slot.health_revision();
                    seen_revisions.insert(acc.clone(), cur);
                }

                metrics_clone.wakes.fetch_add(1, Ordering::Relaxed);
                let ctx = ReactiveContext {
                    state: state.as_ref(),
                    clock: clock.as_ref(),
                };
                let actions = strategy.on_wake(&wake, &ctx);
                dispatch_actor_actions(
                    &actor_id,
                    &state,
                    &dispatch_handles,
                    &seen_revisions,
                    clock.as_ref(),
                    &metrics_clone,
                    actions,
                );
            }
        });

        self.actors.push(StrategyActorHandle {
            id,
            metrics: metrics.clone(),
            shutdown_tx: Some(shutdown_tx),
            join: Some(join),
        });
        Ok(metrics)
    }

    pub fn spawn_wasm_strategy(
        &mut self,
        id: StrategyId,
        wasm: &[u8],
        config_toml: String,
    ) -> Result<Arc<ActorMetrics>> {
        let local_state = Arc::new(RwLock::new(self.state.snapshot_to_state()));
        let mut runtime = Runtime::new_with_fuel(local_state.clone(), FuelConfig::default())?;
        let strategy = runtime.instantiate_strategy(wasm)?;
        let config = runtime.subscriptions(&strategy, &config_toml)?;

        let mut subs = Vec::new();
        let mut watched_markets: Vec<InstrumentIdx> = Vec::new();
        let mut watched_indicators: HashSet<IndicatorKey> = HashSet::new();
        for key in &config.triggers_keys {
            match key {
                StateUpdateKey::SetTopBook(vk) => {
                    if let Some(idx) = self.state.market_idx(vk) {
                        subs.push(ReactiveSub::TopBook(idx));
                        watched_markets.push(idx);
                    }
                }
                StateUpdateKey::SetOrderbook(vk) => {
                    if let Some(idx) = self.state.market_idx(vk) {
                        subs.push(ReactiveSub::OrderBook(idx));
                        watched_markets.push(idx);
                    }
                }
                StateUpdateKey::SetIndicator(ik) => {
                    subs.push(ReactiveSub::Indicator(ik.clone()));
                    watched_indicators.insert(ik.clone());
                }
                StateUpdateKey::Timer { interval } | StateUpdateKey::UtcTimer { interval } => {
                    subs.push(ReactiveSub::Timer(*interval));
                }
                _ => {}
            }
        }

        let latency_ids = LatencyIds::new("reactive_strategy", id.as_str());
        let adapter = WasmReactiveAdapter {
            local_state,
            runtime,
            strategy,
            latency_ids,
            watched_markets,
            watched_indicators,
        };
        self.spawn_native_strategy(id, subs, Box::new(adapter))
    }

    pub async fn flush(&self) {
        self.executions.flush().await;
    }

    pub async fn shutdown(mut self) {
        for actor in &mut self.actors {
            actor.stop().await;
        }
        self.executions.flush().await;
    }
}

struct WasmReactiveAdapter {
    local_state: Arc<RwLock<State>>,
    runtime: Runtime,
    strategy: wasm_runtime::strategy::Strategy,
    latency_ids: LatencyIds,
    watched_markets: Vec<InstrumentIdx>,
    watched_indicators: HashSet<IndicatorKey>,
}

impl ReactiveStrategy for WasmReactiveAdapter {
    fn on_wake(&mut self, _wake: &ReactiveWake, ctx: &ReactiveContext<'_>) -> Vec<OrderActions> {
        {
            let mut st = self.local_state.write();
            for &idx in &self.watched_markets {
                if let Some(slot) = ctx.state.market(idx) {
                    if let Some(top) = slot.latest_top_book() {
                        st.book.insert(slot.key.clone(), top);
                    }
                    if let Some(l2) = slot.latest_orderbook() {
                        st.orderbooks.insert(slot.key.clone(), l2);
                    }
                    if let Some(spec) = slot.latest_market_spec() {
                        st.market_specs.insert(slot.key.clone(), spec);
                    }
                }
            }
            for (account, slot) in &ctx.state.accounts {
                for (symbol, bal) in slot.balances.load().iter() {
                    st.balances.insert(
                        BalanceKey {
                            account: account.clone(),
                            symbol: symbol.clone(),
                        },
                        *bal,
                    );
                }
                for (symbol, exp) in slot.spot_exposures.load().iter() {
                    st.spot_exposures.insert(
                        BalanceKey {
                            account: account.clone(),
                            symbol: symbol.clone(),
                        },
                        *exp,
                    );
                }
                for (inst, pos) in slot.positions.load().iter() {
                    st.positions.insert(
                        BookKey {
                            account: account.clone(),
                            instrument: inst.clone(),
                        },
                        pos.clone(),
                    );
                }
                for (inst, orders) in slot.open_orders.load().iter() {
                    st.open_orders.insert(
                        BookKey {
                            account: account.clone(),
                            instrument: inst.clone(),
                        },
                        orders.clone(),
                    );
                }
            }
            for key in &self.watched_indicators {
                if let Some(slot) = ctx.state.indicators.read().get(key) {
                    if let Some(val) = slot.latest() {
                        st.indicators.insert(key.clone(), val);
                    }
                }
            }
        }

        match self
            .runtime
            .execute(&self.strategy, Some(&self.latency_ids))
        {
            Ok(out) => out
                .requests
                .into_iter()
                .filter_map(|req| match req {
                    ExecutionRequest::Orderbook(actions) => Some(actions),
                    ExecutionRequest::SetIndicator(k, v) => {
                        ctx.state.publish_indicator(&k, v);
                        None
                    }
                    ExecutionRequest::EvmTx(_) | ExecutionRequest::Nothing => None,
                })
                .collect(),
            Err(err) => {
                warn!(?err, "reactive wasm strategy execution failed");
                Vec::new()
            }
        }
    }
}

fn action_account(action: &OrderActions) -> &Account {
    match action {
        OrderActions::BulkPost((acc, ..))
        | OrderActions::BulkCancel((acc, ..))
        | OrderActions::BulkModify((acc, ..)) => acc,
    }
}

fn dispatch_actor_actions(
    actor_id: &StrategyId,
    state: &ShardedState,
    handles: &HashMap<Account, AccountDispatchHandle>,
    seen_revisions: &HashMap<Account, u64>,
    clock: &dyn Clock,
    metrics: &ActorMetrics,
    actions: Vec<OrderActions>,
) {
    let now_ms = clock.now_ms();
    for action in actions {
        let account = action_account(&action);
        let Some(slot) = state.account(account) else {
            metrics.dispatch_errors.fetch_add(1, Ordering::Relaxed);
            warn!(strategy = %actor_id, %account, "reactive actor targeted unregistered account");
            continue;
        };
        let Some(handle) = handles.get(account) else {
            metrics.dispatch_errors.fetch_add(1, Ordering::Relaxed);
            warn!(strategy = %actor_id, %account, "missing dispatch handle for account");
            continue;
        };
        let expected_rev = seen_revisions.get(account).copied().unwrap_or(0);
        let permit = match slot.mint_order_permit(&action, expected_rev, now_ms) {
            Ok(permit) => permit,
            Err(err) => {
                metrics.permit_denied.fetch_add(1, Ordering::Relaxed);
                warn!(strategy = %actor_id, ?err, "reactive actor permit denied");
                continue;
            }
        };
        match handle.dispatch_authorized(permit, action) {
            Ok(()) => {
                metrics.dispatched.fetch_add(1, Ordering::Relaxed);
            }
            Err(ExecutionError::MailboxFull(acc)) => {
                metrics.dispatch_errors.fetch_add(1, Ordering::Relaxed);
                error!(strategy = %actor_id, %acc, "reactive account mailbox full");
            }
            Err(err) => {
                metrics.dispatch_errors.fetch_add(1, Ordering::Relaxed);
                error!(strategy = %actor_id, ?err, "reactive actor dispatch error");
            }
        }
    }
}
