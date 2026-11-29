use anyhow::Result;
use async_trait::async_trait;
use integration_tests::{
    fixtures::{
        hl_eth_usdc_spot_market, hl_spot_account, hl_spot_instrument, hl_spot_venue_book_key,
    },
    mapping::eth_usdc_mapping_inner,
};
use mock_exchange::{
    exchange::Exchange as MockExchangeCore,
    synthetic::{
        apply_synthetic_tick, SyntheticMarketConfig, SyntheticMarketGenerator, SyntheticRegime,
    },
    types::{
        LatencyConfig, MarginHealth, Market, MarketType as MockMarketType, ModifyOrder, OrderState,
        OrderType as MockOrderType, PlaceOrder, Side as MockSide, TimeInForce as MockTif,
    },
};
use rengine_core::{
    AccountDispatchHandle, ExecutionError, InstrumentIdx, ReactiveContext, ReactiveEngine,
    ReactiveStrategy, ReactiveSub, ReactiveWake, ShardedState,
};
use rengine_interfaces::{ExchangeExecution, PaperExecution};
use rengine_types::{
    Account, AccountId, CanonicalInstrument, Clock, Decimal, ExecutionType, IndicatorKey,
    Instrument, InstrumentDetails, Level, Mapping, MappingInner, MarketType, NonNegativeDecimal,
    OrderActions, OrderBook, OrderInfo, OrderReference, OrderType, PermitDenied, PerpAccount,
    PerpPosition, PositiveDecimal, ReportedStatus, ServiceHealth, Side, SimRng, SimulatedClock,
    SplitMix64, SpotAccount, StrategyId, Symbol, TimeInForce, TopBookUpdate, ValidatedOrderInfo,
    Venue, VenueBookKey,
};
use rust_decimal_macros::dec;
use std::{
    collections::HashMap,
    fs,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{Notify, RwLock as TokioRwLock},
    time::{sleep, timeout},
};

struct InMemoryPaperAdapter {
    account: Account,
    exchange: Arc<TokioRwLock<MockExchangeCore>>,
    markets: HashMap<Instrument, Market>,
    posted: Arc<AtomicU64>,
    cancelled: Arc<AtomicU64>,
    modified: Arc<AtomicU64>,
    errors: Arc<AtomicU64>,
}

impl InMemoryPaperAdapter {
    fn new(
        account: Account,
        exchange: Arc<TokioRwLock<MockExchangeCore>>,
        markets: HashMap<Instrument, Market>,
    ) -> Self {
        Self {
            account,
            exchange,
            markets,
            posted: Arc::new(AtomicU64::new(0)),
            cancelled: Arc::new(AtomicU64::new(0)),
            modified: Arc::new(AtomicU64::new(0)),
            errors: Arc::new(AtomicU64::new(0)),
        }
    }

    fn map_side(side: Side) -> MockSide {
        match side {
            Side::Bid => MockSide::Buy,
            Side::Ask => MockSide::Sell,
        }
    }

    fn map_order_type(info: &OrderInfo) -> MockOrderType {
        match info.order_type {
            OrderType::Market => match info.tif {
                TimeInForce::ReduceOnly => MockOrderType::ReduceOnlyMarket,
                _ => MockOrderType::Market,
            },
            OrderType::Limit | OrderType::Pegged => {
                let tif = match info.tif {
                    TimeInForce::GoodUntilCancelled => MockTif::Gtc,
                    TimeInForce::ImmediateOrCancel => MockTif::Ioc,
                    TimeInForce::PostOnly => MockTif::PostOnly,
                    TimeInForce::ReduceOnly => MockTif::ReduceOnly,
                    TimeInForce::Unknown => MockTif::Gtc,
                };
                MockOrderType::Limit {
                    price: info.price,
                    tif,
                }
            }
        }
    }
}

impl PaperExecution for InMemoryPaperAdapter {}

#[async_trait]
impl ExchangeExecution for InMemoryPaperAdapter {
    async fn post_orders(&self, orders: Vec<(Instrument, OrderInfo)>) -> Result<()> {
        let mut ex = self.exchange.write().await;
        for (instrument, info) in orders {
            let Some(market) = self.markets.get(&instrument) else {
                self.errors.fetch_add(1, Ordering::Relaxed);
                continue;
            };
            let place = PlaceOrder {
                account: self.account.account_id.to_string(),
                side: Self::map_side(info.side),
                order_type: Self::map_order_type(&info),
                quantity: info.size,
                cloid: info.client_order_id.as_ref().map(|c| c.to_string()),
            };
            match ex.execute_order(market, place) {
                Ok(_) => {
                    self.posted.fetch_add(1, Ordering::Relaxed);
                }
                Err(_) => {
                    self.errors.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        Ok(())
    }

    async fn cancel_orders(&self, cancels: Vec<(Instrument, OrderReference)>) -> Result<()> {
        let mut ex = self.exchange.write().await;
        for (_, reference) in cancels {
            let id_opt = match reference {
                OrderReference::ExternalOrderId(ext) => ext.as_str().parse::<u64>().ok(),
                OrderReference::ClientOrderId(_) => None,
            };
            if let Some(id) = id_opt {
                if ex.cancel_order(self.account.account_id.as_str(), id) {
                    self.cancelled.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        Ok(())
    }

    async fn modify_orders(
        &self,
        modifies: Vec<(Instrument, OrderReference, OrderInfo)>,
    ) -> Result<()> {
        let mut ex = self.exchange.write().await;
        for (_, reference, info) in modifies {
            let id_opt = match reference {
                OrderReference::ExternalOrderId(ext) => ext.as_str().parse::<u64>().ok(),
                OrderReference::ClientOrderId(_) => None,
            };
            if let Some(order_id) = id_opt {
                let modify = ModifyOrder {
                    order_id,
                    order: PlaceOrder {
                        account: self.account.account_id.to_string(),
                        side: Self::map_side(info.side),
                        order_type: Self::map_order_type(&info),
                        quantity: info.size,
                        cloid: info.client_order_id.as_ref().map(|c| c.to_string()),
                    },
                };
                if ex.modify_order(modify).is_ok() {
                    self.modified.fetch_add(1, Ordering::Relaxed);
                } else {
                    self.errors.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        Ok(())
    }

    fn max_response_duration(&self) -> Duration {
        Duration::from_secs(5)
    }
}

struct BlockingPaperAdapter {
    gate: Arc<Notify>,
    entered: Arc<Notify>,
    processed: Arc<AtomicU64>,
}

impl PaperExecution for BlockingPaperAdapter {}

#[async_trait]
impl ExchangeExecution for BlockingPaperAdapter {
    async fn post_orders(&self, _orders: Vec<(Instrument, OrderInfo)>) -> Result<()> {
        self.entered.notify_one();
        self.gate.notified().await;
        self.processed.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    async fn cancel_orders(&self, _cancels: Vec<(Instrument, OrderReference)>) -> Result<()> {
        Ok(())
    }

    async fn modify_orders(
        &self,
        _modifies: Vec<(Instrument, OrderReference, OrderInfo)>,
    ) -> Result<()> {
        Ok(())
    }

    fn max_response_duration(&self) -> Duration {
        Duration::from_secs(5)
    }
}

fn reactive_mapping() -> Mapping {
    let venue = Venue::from("hyperliquid");
    let entries = [
        ("eth/usdc-perp", "eth", "usdc", MarketType::Perp),
        ("sol/usdc-perp", "sol", "usdc", MarketType::Perp),
        ("btc/usdc-perp", "btc", "usdc", MarketType::Perp),
        ("eth/usdc-spot", "eth", "usdc", MarketType::Spot),
    ];
    let mut instruments = HashMap::new();
    let mut tokens = HashMap::new();
    for (native, base, quote, market_type) in entries {
        let details = InstrumentDetails {
            base: Symbol::from(base),
            quote: Symbol::from(quote),
            market_type,
        };
        instruments.insert(Instrument::from(native), details.clone());
        tokens.insert(details.base.clone(), details.base.clone());
        tokens.insert(details.quote.clone(), details.quote.clone());
    }
    let mut inner = MappingInner::from_venue_parts(venue, instruments, tokens);
    inner.backfill_token_aliases();
    Mapping::new(inner)
}

fn perp_account(name: &str) -> Account {
    Account {
        venue: Venue::from("hyperliquid"),
        market_type: MarketType::Perp,
        account_id: AccountId::from(name),
    }
}

fn venue_key(inst: &str) -> VenueBookKey {
    VenueBookKey {
        venue: Venue::from("hyperliquid"),
        instrument: Instrument::from(inst),
    }
}

fn perp_market(base: &str) -> Market {
    Market {
        base: base.to_string(),
        quote: "USDC".to_string(),
        market_type: MockMarketType::Perp,
    }
}

fn spot_market(base: &str) -> Market {
    Market {
        base: base.to_string(),
        quote: "USDC".to_string(),
        market_type: MockMarketType::Spot,
    }
}

fn make_top_book(bid: Decimal, ask: Decimal, size: Decimal) -> TopBookUpdate {
    TopBookUpdate {
        top_bid: Level { price: bid, size },
        top_ask: Level { price: ask, size },
    }
}

fn read_top_book(ex: &MockExchangeCore, market: &Market) -> Option<TopBookUpdate> {
    let book = ex.state.engine.get_book(market)?;
    let bids = book.get_top_levels(MockSide::Buy, 1);
    let asks = book.get_top_levels(MockSide::Sell, 1);
    let &(bp, bs) = bids.first()?;
    let &(ap, asz) = asks.first()?;
    if bp > ap {
        return None;
    }
    Some(TopBookUpdate {
        top_bid: Level { price: bp, size: bs },
        top_ask: Level { price: ap, size: asz },
    })
}

fn make_exchange(clock: Arc<dyn Clock>, seed_id: u64) -> Arc<TokioRwLock<MockExchangeCore>> {
    let latency = Arc::new(TokioRwLock::new(LatencyConfig::default()));
    let (ex, _rx) = MockExchangeCore::new_deterministic_with_clock(latency, seed_id, clock);
    Arc::new(TokioRwLock::new(ex))
}

fn make_limit_buy(price: Decimal, size: Decimal) -> OrderInfo {
    OrderInfo::new(Side::Bid, price, size, TimeInForce::GoodUntilCancelled)
}

fn make_reduce_only_sell(price: Decimal, size: Decimal) -> OrderInfo {
    OrderInfo::new(Side::Ask, price, size, TimeInForce::ReduceOnly)
}

fn validated_limit_buy(inst: &str, price: Decimal, size: Decimal) -> (CanonicalInstrument, ValidatedOrderInfo) {
    (
        CanonicalInstrument::parse(inst).unwrap(),
        ValidatedOrderInfo::try_from(make_limit_buy(price, size)).unwrap(),
    )
}

async fn wait_until<F: Fn() -> bool>(label: &str, max: Duration, f: F) {
    let res = timeout(max, async {
        loop {
            if f() {
                return;
            }
            sleep(Duration::from_millis(2)).await;
        }
    })
    .await;
    assert!(res.is_ok(), "timed out waiting for {label}");
}

fn load_wasm_artifact(name: &str) -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("strategies-wasm")
        .join(format!("{name}.cwasm"));
    fs::read(&path).unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()))
}

struct SlowBlockingStrategy {
    delay: Duration,
    started: Arc<Notify>,
    finished: Arc<AtomicBool>,
}

impl ReactiveStrategy for SlowBlockingStrategy {
    fn on_wake(&mut self, _wake: &ReactiveWake, _ctx: &ReactiveContext<'_>) -> Vec<OrderActions> {
        self.started.notify_one();
        std::thread::sleep(self.delay);
        self.finished.store(true, Ordering::SeqCst);
        Vec::new()
    }
}

struct ImmediateBidStrategy {
    account: Account,
    instrument: Instrument,
    qty: Decimal,
    done: Arc<AtomicU64>,
}

impl ReactiveStrategy for ImmediateBidStrategy {
    fn on_wake(&mut self, wake: &ReactiveWake, _ctx: &ReactiveContext<'_>) -> Vec<OrderActions> {
        let ReactiveWake::TopBook(_, top) = wake else {
            return Vec::new();
        };
        self.done.fetch_add(1, Ordering::SeqCst);
        vec![OrderActions::BulkPost((
            self.account.clone(),
            vec![(
                self.instrument.clone(),
                make_limit_buy(top.top_bid.price - dec!(1), self.qty),
            )],
            ExecutionType::Managed,
        ))]
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dst_01_head_of_line_isolation_eth_reacts_while_sol_stalled() -> Result<()> {
    let clock = Arc::new(SimulatedClock::new(1_700_000_000_000));
    let ex = make_exchange(clock.clone(), 100);
    let eth_mkt = perp_market("ETH");
    let sol_mkt = perp_market("SOL");
    let acc = perp_account("trader1");
    {
        let mut g = ex.write().await;
        g.state.engine.register_market(eth_mkt.clone(), None);
        g.state.engine.register_market(sol_mkt.clone(), None);
        g.set_balance("trader1".into(), "USDC".into(), dec!(100_000));
    }

    let mut markets = HashMap::new();
    markets.insert(Instrument::from("eth/usdc-perp"), eth_mkt);
    markets.insert(Instrument::from("sol/usdc-perp"), sol_mkt);
    let adapter = Arc::new(InMemoryPaperAdapter::new(acc.clone(), ex.clone(), markets));

    let mut engine = ReactiveEngine::new_paper(reactive_mapping(), clock);
    let eth_idx = engine.register_market(venue_key("eth/usdc-perp"))?;
    let sol_idx = engine.register_market(venue_key("sol/usdc-perp"))?;
    engine.register_paper_account(acc.clone(), adapter.clone())?;

    let sol_started = Arc::new(Notify::new());
    let sol_finished = Arc::new(AtomicBool::new(false));
    let eth_done = Arc::new(AtomicU64::new(0));

    engine.spawn_native_strategy(
        StrategyId::from("sol_slow"),
        vec![ReactiveSub::TopBook(sol_idx)],
        Box::new(SlowBlockingStrategy {
            delay: Duration::from_millis(250),
            started: sol_started.clone(),
            finished: sol_finished.clone(),
        }),
    )?;
    engine.spawn_native_strategy(
        StrategyId::from("eth_fast"),
        vec![ReactiveSub::TopBook(eth_idx)],
        Box::new(ImmediateBidStrategy {
            account: acc,
            instrument: Instrument::from("eth/usdc-perp"),
            qty: dec!(0.1),
            done: eth_done,
        }),
    )?;

    sleep(Duration::from_millis(10)).await;
    engine.publish_top_book(sol_idx, make_top_book(dec!(150), dec!(151), dec!(5)));
    timeout(Duration::from_millis(200), sol_started.notified()).await?;

    let t0 = Instant::now();
    engine.publish_top_book(eth_idx, make_top_book(dec!(3_000), dec!(3_001), dec!(5)));
    wait_until("eth fast order posted while sol still stalled", Duration::from_millis(150), || {
        adapter.posted.load(Ordering::Relaxed) >= 1
    })
    .await;
    let eth_elapsed = t0.elapsed();

    assert!(
        !sol_finished.load(Ordering::SeqCst),
        "ETH must react and post before SOL's 250ms stall completes (elapsed={eth_elapsed:?})"
    );
    assert!(eth_elapsed < Duration::from_millis(150));

    engine.shutdown().await;
    ex.read().await.assert_invariants();
    Ok(())
}

struct CounterStrategy {
    count: Arc<AtomicU64>,
}

impl ReactiveStrategy for CounterStrategy {
    fn on_wake(&mut self, _wake: &ReactiveWake, _ctx: &ReactiveContext<'_>) -> Vec<OrderActions> {
        self.count.fetch_add(1, Ordering::Relaxed);
        Vec::new()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dst_02_sixteen_market_selective_fanout_zero_spurious_wakeups() -> Result<()> {
    let clock = Arc::new(SimulatedClock::new(1_700_000_000_000));
    let mut engine = ReactiveEngine::new_paper(reactive_mapping(), clock);

    let mut idxs = Vec::new();
    for i in 0..16 {
        idxs.push(engine.register_market(venue_key(&format!("MKT{i}-PERP")))?);
    }

    let mut counters = Vec::new();
    for (i, &idx) in idxs.iter().enumerate() {
        let count = Arc::new(AtomicU64::new(0));
        counters.push(count.clone());
        engine.spawn_native_strategy(
            StrategyId::from(format!("strat_{i}")),
            vec![ReactiveSub::TopBook(idx)],
            Box::new(CounterStrategy { count }),
        )?;
    }

    sleep(Duration::from_millis(10)).await;
    let active = [0usize, 3, 7, 15];
    let mut rng = SplitMix64::new(42);
    for round in 1..=20u64 {
        let target = active[(rng.next_u64() as usize) % active.len()];
        let px = Decimal::from(100 + round);
        engine.publish_top_book(idxs[target], make_top_book(px, px + dec!(1), dec!(10)));
        sleep(Duration::from_millis(2)).await;
    }

    wait_until("active actors woke", Duration::from_secs(1), || {
        active.iter().all(|&i| counters[i].load(Ordering::Relaxed) > 0)
    })
    .await;

    for (i, c) in counters.iter().enumerate() {
        if active.contains(&i) {
            assert!(c.load(Ordering::Relaxed) > 0, "active market {i} never woke");
        } else {
            assert_eq!(
                c.load(Ordering::Relaxed),
                0,
                "unsubscribed market {i} had spurious wakeup"
            );
        }
    }

    engine.state().assert_invariants();
    engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dst_03_parallel_compiled_wasm_strategies_on_mock_exchange() -> Result<()> {
    let clock = Arc::new(SimulatedClock::new(1_700_000_000_000));
    let ex = make_exchange(clock.clone(), 300);
    let eth_spot = hl_eth_usdc_spot_market();
    let acc = hl_spot_account();
    {
        let mut g = ex.write().await;
        g.state.engine.register_market(eth_spot.clone(), None);
        g.set_balance("hotwallet".into(), "usdc".into(), dec!(50_000));
        g.set_balance("hotwallet".into(), "eth".into(), dec!(10));
    }

    let mut markets = HashMap::new();
    markets.insert(hl_spot_instrument(), eth_spot.clone());
    let adapter = Arc::new(InMemoryPaperAdapter::new(acc.clone(), ex.clone(), markets));

    let mut engine = ReactiveEngine::new_paper(Mapping::new(eth_usdc_mapping_inner()), clock);
    let eth_idx = engine.register_market(hl_spot_venue_book_key())?;
    let acc_slot = engine.register_paper_account(acc, adapter)?;
    acc_slot.set_balance(Symbol::from("usdc"), dec!(50_000));
    acc_slot.set_balance(Symbol::from("eth"), dec!(10));
    acc_slot.set_spot_exposure(Symbol::from("eth"), dec!(10));

    let quote_wasm = load_wasm_artifact("one_ask_one_bid_with_spread");
    let band_wasm = load_wasm_artifact("exposure_band");

    let quote_metrics = engine.spawn_wasm_strategy(
        StrategyId::from("wasm_quote"),
        &quote_wasm,
        concat!(
            "account = \"hyperliquid|spot|hotwallet\"\n",
            "instrument = \"eth/usdc-spot\"\n",
            "usd_size = \"30\"\n",
            "spread_in_usd = \"20\"\n",
        )
        .to_string(),
    )?;
    let band_metrics = engine.spawn_wasm_strategy(
        StrategyId::from("wasm_band"),
        &band_wasm,
        concat!(
            "account = \"hyperliquid|spot|hotwallet\"\n",
            "instrument = \"eth/usdc-spot\"\n",
            "base = \"eth\"\n",
            "lower_bound = \"-5\"\n",
            "upper_bound = \"5\"\n",
        )
        .to_string(),
    )?;

    sleep(Duration::from_millis(10)).await;
    engine.publish_top_book(eth_idx, make_top_book(dec!(3_000), dec!(3_002), dec!(5)));

    wait_until("both wasm strategies wake and dispatch", Duration::from_secs(2), || {
        quote_metrics.dispatched.load(Ordering::Relaxed) >= 1
            && band_metrics.dispatched.load(Ordering::Relaxed) >= 1
    })
    .await;
    engine.flush().await;

    let open = ex.read().await.get_open_orders_in_market("hotwallet", &eth_spot);
    assert!(
        open.len() >= 2,
        "expected resting orders from both WASM strategies, got {}",
        open.len()
    );
    ex.read().await.assert_invariants();
    engine.state().assert_invariants();
    engine.shutdown().await;
    Ok(())
}

struct HealthTestStrategy {
    account: Account,
    instrument: Instrument,
    send_reduce_only: Arc<AtomicBool>,
}

impl ReactiveStrategy for HealthTestStrategy {
    fn on_wake(&mut self, wake: &ReactiveWake, _ctx: &ReactiveContext<'_>) -> Vec<OrderActions> {
        let ReactiveWake::TopBook(_, top) = wake else {
            return Vec::new();
        };
        let order = if self.send_reduce_only.load(Ordering::SeqCst) {
            make_reduce_only_sell(top.top_bid.price, dec!(1))
        } else {
            make_limit_buy(top.top_ask.price, dec!(1))
        };
        vec![OrderActions::BulkPost((
            self.account.clone(),
            vec![(self.instrument.clone(), order)],
            ExecutionType::Managed,
        ))]
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dst_04_service_health_pause_blocks_entries_allows_reduce_only_and_stale_fail_closed()
-> Result<()> {
    let clock = Arc::new(SimulatedClock::new(10_000));
    let ex = make_exchange(clock.clone(), 400);
    let eth_mkt = perp_market("ETH");
    let acc = perp_account("trader4");
    {
        let mut g = ex.write().await;
        g.state.engine.register_market(eth_mkt.clone(), None);
        g.set_balance("trader4".into(), "USDC".into(), dec!(100_000));
        g.set_balance("mm".into(), "USDC".into(), dec!(100_000));
        g.execute_order(
            &eth_mkt,
            PlaceOrder {
                account: "mm".into(),
                side: MockSide::Sell,
                order_type: MockOrderType::Limit {
                    price: dec!(3_000),
                    tif: MockTif::Gtc,
                },
                quantity: dec!(10),
                cloid: None,
            },
        )?;
        g.execute_order(
            &eth_mkt,
            PlaceOrder {
                account: "mm".into(),
                side: MockSide::Buy,
                order_type: MockOrderType::Limit {
                    price: dec!(2_999),
                    tif: MockTif::Gtc,
                },
                quantity: dec!(10),
                cloid: None,
            },
        )?;
    }

    let mut markets = HashMap::new();
    markets.insert(Instrument::from("eth/usdc-perp"), eth_mkt);
    let adapter = Arc::new(InMemoryPaperAdapter::new(acc.clone(), ex.clone(), markets));
    let mut engine = ReactiveEngine::new_paper(reactive_mapping(), clock.clone());
    let eth_idx = engine.register_market(venue_key("eth/usdc-perp"))?;
    engine.register_paper_account(acc.clone(), adapter.clone())?;

    let send_ro = Arc::new(AtomicBool::new(false));
    let metrics = engine.spawn_native_strategy(
        StrategyId::from("health_strat"),
        vec![ReactiveSub::TopBook(eth_idx)],
        Box::new(HealthTestStrategy {
            account: acc.clone(),
            instrument: Instrument::from("eth/usdc-perp"),
            send_reduce_only: send_ro.clone(),
        }),
    )?;

    sleep(Duration::from_millis(10)).await;
    engine.set_service_health(
        &acc,
        "risk_guard".into(),
        ServiceHealth {
            status: ReportedStatus::Healthy,
            message: "ok".into(),
            observed_at_ms: 10_000,
            valid_until_ms: 15_000,
            account: Some(acc.clone()),
            trading_enabled: true,
        },
    )?;

    engine.publish_top_book(eth_idx, make_top_book(dec!(2_999), dec!(3_000), dec!(5)));
    wait_until("healthy entry fills", Duration::from_secs(1), || {
        adapter.posted.load(Ordering::Relaxed) == 1
    })
    .await;
    engine.flush().await;

    engine.set_service_health(
        &acc,
        "risk_guard".into(),
        ServiceHealth {
            status: ReportedStatus::Paused,
            message: "circuit breaker".into(),
            observed_at_ms: 10_500,
            valid_until_ms: 20_000,
            account: Some(acc.clone()),
            trading_enabled: false,
        },
    )?;
    engine.publish_top_book(eth_idx, make_top_book(dec!(2_999), dec!(3_001), dec!(5)));
    wait_until("paused entry denied", Duration::from_secs(1), || {
        metrics.permit_denied.load(Ordering::Relaxed) >= 1
    })
    .await;
    assert_eq!(adapter.posted.load(Ordering::Relaxed), 1);

    send_ro.store(true, Ordering::SeqCst);
    engine.publish_top_book(eth_idx, make_top_book(dec!(2_999), dec!(3_002), dec!(5)));
    wait_until("reduce-only succeeds while paused", Duration::from_secs(1), || {
        adapter.posted.load(Ordering::Relaxed) == 2
    })
    .await;
    engine.flush().await;

    send_ro.store(false, Ordering::SeqCst);
    engine.set_service_health(
        &acc,
        "risk_guard".into(),
        ServiceHealth {
            status: ReportedStatus::Healthy,
            message: "resumed".into(),
            observed_at_ms: 11_000,
            valid_until_ms: 15_000,
            account: Some(acc.clone()),
            trading_enabled: true,
        },
    )?;
    clock.advance_ms(6_000);
    engine.publish_top_book(eth_idx, make_top_book(dec!(2_999), dec!(3_003), dec!(5)));
    wait_until("stale heartbeat fails closed", Duration::from_secs(1), || {
        metrics.permit_denied.load(Ordering::Relaxed) >= 2
    })
    .await;
    assert_eq!(adapter.posted.load(Ordering::Relaxed), 2);

    engine.set_service_health(
        &acc,
        "risk_guard".into(),
        ServiceHealth {
            status: ReportedStatus::Healthy,
            message: "fresh".into(),
            observed_at_ms: clock.now_ms(),
            valid_until_ms: clock.now_ms() + 10_000,
            account: Some(acc.clone()),
            trading_enabled: true,
        },
    )?;
    engine.publish_top_book(eth_idx, make_top_book(dec!(2_999), dec!(3_004), dec!(5)));
    wait_until("fresh heartbeat resumes entries", Duration::from_secs(1), || {
        adapter.posted.load(Ordering::Relaxed) == 3
    })
    .await;

    engine.shutdown().await;
    ex.read().await.assert_invariants();
    Ok(())
}

struct MidComputePauseStrategy {
    account: Account,
    instrument: Instrument,
}

impl ReactiveStrategy for MidComputePauseStrategy {
    fn on_wake(&mut self, wake: &ReactiveWake, ctx: &ReactiveContext<'_>) -> Vec<OrderActions> {
        let ReactiveWake::TopBook(_, top) = wake else {
            return Vec::new();
        };
        if let Some(slot) = ctx.account(&self.account) {
            slot.set_service_health(
                "race_guard".into(),
                ServiceHealth {
                    status: ReportedStatus::Paused,
                    message: "pause during compute".into(),
                    observed_at_ms: ctx.clock().now_ms(),
                    valid_until_ms: ctx.clock().now_ms() + 10_000,
                    account: Some(self.account.clone()),
                    trading_enabled: false,
                },
                ctx.clock().now_ms(),
            );
            slot.set_service_health(
                "race_guard".into(),
                ServiceHealth {
                    status: ReportedStatus::Healthy,
                    message: "resumed after rev bump".into(),
                    observed_at_ms: ctx.clock().now_ms(),
                    valid_until_ms: ctx.clock().now_ms() + 10_000,
                    account: Some(self.account.clone()),
                    trading_enabled: true,
                },
                ctx.clock().now_ms(),
            );
        }
        vec![OrderActions::BulkPost((
            self.account.clone(),
            vec![(
                self.instrument.clone(),
                make_limit_buy(top.top_bid.price, dec!(0.5)),
            )],
            ExecutionType::Managed,
        ))]
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dst_05_stale_health_revision_race_rejected() -> Result<()> {
    let clock = Arc::new(SimulatedClock::new(20_000));
    let ex = make_exchange(clock.clone(), 500);
    let eth_mkt = perp_market("ETH");
    let acc = perp_account("trader5");
    {
        let mut g = ex.write().await;
        g.state.engine.register_market(eth_mkt.clone(), None);
        g.set_balance("trader5".into(), "USDC".into(), dec!(50_000));
    }

    let mut markets = HashMap::new();
    markets.insert(Instrument::from("eth/usdc-perp"), eth_mkt);
    let adapter = Arc::new(InMemoryPaperAdapter::new(acc.clone(), ex.clone(), markets));
    let mut engine = ReactiveEngine::new_paper(reactive_mapping(), clock);
    let eth_idx = engine.register_market(venue_key("eth/usdc-perp"))?;
    let slot = engine.register_paper_account(acc.clone(), adapter.clone())?;

    let rev0 = slot.health_revision();
    let rev1 = slot.set_service_health(
        "guard".into(),
        ServiceHealth {
            status: ReportedStatus::Paused,
            message: "pause".into(),
            observed_at_ms: 20_000,
            valid_until_ms: 30_000,
            account: Some(acc.clone()),
            trading_enabled: false,
        },
        20_000,
    );
    let rev2 = slot.set_service_health(
        "guard".into(),
        ServiceHealth {
            status: ReportedStatus::Healthy,
            message: "ok".into(),
            observed_at_ms: 20_001,
            valid_until_ms: 30_000,
            account: Some(acc.clone()),
            trading_enabled: true,
        },
        20_001,
    );
    assert!(rev2 > rev1 && rev1 > rev0);
    let err = slot.mint_entry_permit(rev0, 20_002).unwrap_err();
    assert_eq!(
        err,
        PermitDenied::StaleHealthRevision {
            account: acc.clone(),
            expected: rev0,
            actual: rev2,
        }
    );

    let metrics = engine.spawn_native_strategy(
        StrategyId::from("race_strat"),
        vec![ReactiveSub::TopBook(eth_idx)],
        Box::new(MidComputePauseStrategy {
            account: acc,
            instrument: Instrument::from("eth/usdc-perp"),
        }),
    )?;

    sleep(Duration::from_millis(10)).await;
    engine.publish_top_book(eth_idx, make_top_book(dec!(3_000), dec!(3_001), dec!(5)));
    wait_until("stale revision denied in actor", Duration::from_secs(1), || {
        metrics.permit_denied.load(Ordering::Relaxed) >= 1
    })
    .await;
    engine.flush().await;
    assert_eq!(adapter.posted.load(Ordering::Relaxed), 0);

    engine.shutdown().await;
    Ok(())
}

struct MeanRevertStrategy {
    account: Account,
    instrument: Instrument,
    anchor: Decimal,
}

impl ReactiveStrategy for MeanRevertStrategy {
    fn on_wake(&mut self, wake: &ReactiveWake, _ctx: &ReactiveContext<'_>) -> Vec<OrderActions> {
        let ReactiveWake::TopBook(_, top) = wake else {
            return Vec::new();
        };
        let mid = top.mid();
        let order = if mid < self.anchor {
            make_limit_buy(top.top_ask.price, dec!(0.05))
        } else {
            OrderInfo::new(
                Side::Ask,
                top.top_bid.price,
                dec!(0.05),
                TimeInForce::ImmediateOrCancel,
            )
        };
        vec![OrderActions::BulkPost((
            self.account.clone(),
            vec![(self.instrument.clone(), order)],
            ExecutionType::Managed,
        ))]
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dst_06_multi_seed_chaos_20_seeds_all_seven_regimes() -> Result<()> {
    let regimes = [
        SyntheticRegime::Normal,
        SyntheticRegime::TrendingUp,
        SyntheticRegime::TrendingDown,
        SyntheticRegime::Volatile,
        SyntheticRegime::FlashCrash,
        SyntheticRegime::LiquidityGap,
        SyntheticRegime::MeanReverting,
    ];

    for seed in 1u64..=20 {
        let clock = Arc::new(SimulatedClock::new(1_700_000_000_000 + seed * 1_000));
        let ex = make_exchange(clock.clone(), seed * 10_000);
        let eth = perp_market("ETH");
        let btc = perp_market("BTC");
        let acc = perp_account("chaos_trader");
        {
            let mut g = ex.write().await;
            g.state.engine.register_market(eth.clone(), None);
            g.state.engine.register_market(btc.clone(), None);
            g.set_balance("chaos_trader".into(), "USDC".into(), dec!(500_000));
            g.set_balance("mm".into(), "USDC".into(), dec!(5_000_000));
        }

        let mut sim = SyntheticMarketGenerator::new(
            seed,
            vec![
                SyntheticMarketConfig {
                    market: eth.clone(),
                    initial_price: dec!(3_000),
                    tick_size: dec!(0.5),
                    lot_size: dec!(0.01),
                    base_spread_bps: 5,
                    levels_per_side: 5,
                    volatility_bps: 30,
                    funding_rate_bps: 1,
                },
                SyntheticMarketConfig {
                    market: btc.clone(),
                    initial_price: dec!(90_000),
                    tick_size: dec!(1),
                    lot_size: dec!(0.001),
                    base_spread_bps: 4,
                    levels_per_side: 5,
                    volatility_bps: 25,
                    funding_rate_bps: 1,
                },
            ],
            1_000,
        );

        let mut markets = HashMap::new();
        markets.insert(Instrument::from("eth/usdc-perp"), eth.clone());
        markets.insert(Instrument::from("btc/usdc-perp"), btc.clone());
        let adapter = Arc::new(InMemoryPaperAdapter::new(acc.clone(), ex.clone(), markets));
        let mut engine = ReactiveEngine::new_paper(reactive_mapping(), clock);
        let eth_idx = engine.register_market(venue_key("eth/usdc-perp"))?;
        let btc_idx = engine.register_market(venue_key("btc/usdc-perp"))?;
        engine.register_paper_account(acc.clone(), adapter)?;

        engine.spawn_native_strategy(
            StrategyId::from("eth_mr"),
            vec![ReactiveSub::TopBook(eth_idx)],
            Box::new(MeanRevertStrategy {
                account: acc.clone(),
                instrument: Instrument::from("eth/usdc-perp"),
                anchor: dec!(3_000),
            }),
        )?;
        engine.spawn_native_strategy(
            StrategyId::from("btc_mr"),
            vec![ReactiveSub::TopBook(btc_idx)],
            Box::new(MeanRevertStrategy {
                account: acc,
                instrument: Instrument::from("btc/usdc-perp"),
                anchor: dec!(90_000),
            }),
        )?;

        for &regime in &regimes {
            sim.set_regime_all(regime, 2);
            for _ in 0..2 {
                let ticks = sim.step();
                let (eth_top, btc_top) = {
                    let mut g = ex.write().await;
                    for t in &ticks {
                        apply_synthetic_tick(&mut g, t)?;
                    }
                    g.assert_invariants();
                    (read_top_book(&g, &eth), read_top_book(&g, &btc))
                };
                if let Some(tb) = eth_top {
                    engine.publish_top_book(eth_idx, tb);
                }
                if let Some(tb) = btc_top {
                    engine.publish_top_book(btc_idx, tb);
                }
                engine.state().assert_invariants();
            }
        }
        engine.flush().await;
        ex.read().await.assert_invariants();
        engine.state().assert_invariants();
        engine.shutdown().await;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dst_07_order_lifecycle_open_partial_fill_modify_cancel_double_cancel_post_only()
-> Result<()> {
    let clock = Arc::new(SimulatedClock::new(1_700_000_000_000));
    let ex = make_exchange(clock, 700);
    let eth = perp_market("ETH");
    {
        let mut g = ex.write().await;
        g.state.engine.register_market(eth.clone(), None);
        g.set_balance("maker".into(), "USDC".into(), dec!(100_000));
        g.set_balance("taker".into(), "USDC".into(), dec!(100_000));
    }

    let resting_id = {
        let mut g = ex.write().await;
        let id = g.execute_order(
            &eth,
            PlaceOrder {
                account: "maker".into(),
                side: MockSide::Buy,
                order_type: MockOrderType::Limit {
                    price: dec!(3_000),
                    tif: MockTif::Gtc,
                },
                quantity: dec!(5),
                cloid: Some("c1".into()),
            },
        )?;
        let ord = g.state.engine.get_order_from_id_and_market(&eth, id).unwrap();
        assert!(matches!(ord.state, OrderState::Resting { .. }));
        assert_eq!(ord.remaining_size(), dec!(5));
        id
    };

    {
        let mut g = ex.write().await;
        g.execute_order(
            &eth,
            PlaceOrder {
                account: "taker".into(),
                side: MockSide::Sell,
                order_type: MockOrderType::Limit {
                    price: dec!(3_000),
                    tif: MockTif::Ioc,
                },
                quantity: dec!(2),
                cloid: None,
            },
        )?;
        let ord = g.state.engine.get_order_from_id_and_market(&eth, resting_id).unwrap();
        assert!(matches!(ord.state, OrderState::PartiallyFilled { .. }));
        assert_eq!(ord.remaining_size(), dec!(3));
        assert_eq!(ord.state.filled().get(), dec!(2));
        assert_eq!(
            ord.state.remaining().get() + ord.state.filled().get(),
            ord.original_size()
        );
    }

    {
        let mut g = ex.write().await;
        g.modify_order(ModifyOrder {
            order_id: resting_id,
            order: PlaceOrder {
                account: "maker".into(),
                side: MockSide::Buy,
                order_type: MockOrderType::Limit {
                    price: dec!(2_995),
                    tif: MockTif::Gtc,
                },
                quantity: dec!(4),
                cloid: Some("c1-mod".into()),
            },
        })?;
        let open = g.get_open_orders_in_market("maker", &eth);
        assert_eq!(open.len(), 1);
        assert!(matches!(
            open[0].order_type,
            MockOrderType::Limit { price, .. } if price == dec!(2_995)
        ));
        assert_eq!(open[0].remaining_size(), dec!(4));

        let mod_id = open[0].id;
        assert!(g.cancel_order("maker", mod_id));
        assert!(!g.cancel_order("maker", mod_id));
        assert!(g.get_open_orders_in_market("maker", &eth).is_empty());
    }

    {
        let mut g = ex.write().await;
        g.execute_order(
            &eth,
            PlaceOrder {
                account: "maker".into(),
                side: MockSide::Sell,
                order_type: MockOrderType::Limit {
                    price: dec!(3_010),
                    tif: MockTif::Gtc,
                },
                quantity: dec!(3),
                cloid: None,
            },
        )?;
        let post_only_res = g.execute_order(
            &eth,
            PlaceOrder {
                account: "taker".into(),
                side: MockSide::Buy,
                order_type: MockOrderType::Limit {
                    price: dec!(3_010),
                    tif: MockTif::PostOnly,
                },
                quantity: dec!(1),
                cloid: None,
            },
        );
        assert!(post_only_res.is_err(), "crossing PostOnly order must be rejected");

        let mkt_detail = g.execute_order_detailed(
            &eth,
            PlaceOrder {
                account: "taker".into(),
                side: MockSide::Buy,
                order_type: MockOrderType::Market,
                quantity: dec!(2),
                cloid: None,
            },
        )?;
        assert_eq!(mkt_detail.filled_size, dec!(2));
        assert!(!mkt_detail.resting);
        g.assert_invariants();
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dst_08_flash_crash_liquidation_cascade_three_leverage_tiers() -> Result<()> {
    let clock = Arc::new(SimulatedClock::new(1_700_000_000_000));
    let ex = make_exchange(clock, 800);
    let eth = perp_market("ETH");
    {
        let mut g = ex.write().await;
        g.state.engine.register_market(eth.clone(), None);
        g.set_balance("mm".into(), "USDC".into(), dec!(10_000_000));
        g.set_balance("low_lev".into(), "USDC".into(), dec!(15_000));
        g.set_balance("mid_lev".into(), "USDC".into(), dec!(3_750));
        g.set_balance("high_lev".into(), "USDC".into(), dec!(1_600));

        g.execute_order(
            &eth,
            PlaceOrder {
                account: "mm".into(),
                side: MockSide::Sell,
                order_type: MockOrderType::Limit {
                    price: dec!(3_000),
                    tif: MockTif::Gtc,
                },
                quantity: dec!(30),
                cloid: None,
            },
        )?;
        for trader in ["low_lev", "mid_lev", "high_lev"] {
            g.execute_order(
                &eth,
                PlaceOrder {
                    account: trader.into(),
                    side: MockSide::Buy,
                    order_type: MockOrderType::Limit {
                        price: dec!(3_000),
                        tif: MockTif::Ioc,
                    },
                    quantity: dec!(10),
                    cloid: None,
                },
            )?;
        }
        g.assert_invariants();
    }

    let crash_prices = [dec!(2_860), dec!(2_650), dec!(2_400)];
    let mut high_liq_step = None;
    let mut mid_liq_step = None;

    for (step, &px) in crash_prices.iter().enumerate() {
        let mut g = ex.write().await;
        let high_health = g
            .state
            .accounts
            .get("high_lev")
            .unwrap()
            .margin_health_for_quote("USDC", "USDC", |m| (m == &eth).then_some(px));
        let mid_health = g
            .state
            .accounts
            .get("mid_lev")
            .unwrap()
            .margin_health_for_quote("USDC", "USDC", |m| (m == &eth).then_some(px));
        let low_health = g
            .state
            .accounts
            .get("low_lev")
            .unwrap()
            .margin_health_for_quote("USDC", "USDC", |m| (m == &eth).then_some(px));

        if matches!(high_health, MarginHealth::Liquidating { .. }) && high_liq_step.is_none() {
            high_liq_step = Some(step);
        }
        if matches!(mid_health, MarginHealth::Liquidating { .. }) && mid_liq_step.is_none() {
            mid_liq_step = Some(step);
        }
        assert!(
            matches!(low_health, MarginHealth::Solvent { .. }),
            "low_lev should remain solvent at price {px}"
        );

        g.cancel_all_orders("mm", Some(eth.clone()));
        g.execute_order(
            &eth,
            PlaceOrder {
                account: "mm".into(),
                side: MockSide::Buy,
                order_type: MockOrderType::Limit {
                    price: px - dec!(5),
                    tif: MockTif::Gtc,
                },
                quantity: dec!(100),
                cloid: None,
            },
        )?;
        g.execute_order(
            &eth,
            PlaceOrder {
                account: "mm".into(),
                side: MockSide::Sell,
                order_type: MockOrderType::Limit {
                    price: px + dec!(5),
                    tif: MockTif::Gtc,
                },
                quantity: dec!(100),
                cloid: None,
            },
        )?;

        g.check_liquidations()?;
        g.assert_invariants();
    }

    assert!(high_liq_step.is_some(), "20x account must liquidate in flash crash");
    assert!(mid_liq_step.is_some(), "8x account must liquidate in deeper flash crash");
    assert!(
        high_liq_step.unwrap() <= mid_liq_step.unwrap(),
        "higher leverage must liquidate no later than medium leverage"
    );

    let g = ex.read().await;
    let pos_size = |name: &str| {
        g.state
            .accounts
            .get(name)
            .and_then(|a| a.positions.get(&eth))
            .map(|p| p.size)
            .unwrap_or(Decimal::ZERO)
    };
    assert!(pos_size("high_lev").is_zero(), "high_lev must be flat after liquidation");
    assert!(pos_size("mid_lev").is_zero(), "mid_lev must be flat after liquidation");
    assert_eq!(pos_size("low_lev"), dec!(10), "low_lev must keep its 10 ETH long");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dst_09_multi_epoch_funding_settlement_zero_sum_conservation() -> Result<()> {
    let clock = Arc::new(SimulatedClock::new(1_700_000_000_000));
    let ex = make_exchange(clock.clone(), 900);
    let eth = perp_market("ETH");
    {
        let mut g = ex.write().await;
        g.state.engine.register_market(eth.clone(), None);
        g.set_balance("long_a".into(), "USDC".into(), dec!(100_000));
        g.set_balance("short_b".into(), "USDC".into(), dec!(100_000));
        g.set_balance("short_c".into(), "USDC".into(), dec!(100_000));

        g.execute_order(
            &eth,
            PlaceOrder {
                account: "short_b".into(),
                side: MockSide::Sell,
                order_type: MockOrderType::Limit {
                    price: dec!(3_000),
                    tif: MockTif::Gtc,
                },
                quantity: dec!(6),
                cloid: None,
            },
        )?;
        g.execute_order(
            &eth,
            PlaceOrder {
                account: "short_c".into(),
                side: MockSide::Sell,
                order_type: MockOrderType::Limit {
                    price: dec!(3_000),
                    tif: MockTif::Gtc,
                },
                quantity: dec!(4),
                cloid: None,
            },
        )?;
        g.execute_order(
            &eth,
            PlaceOrder {
                account: "long_a".into(),
                side: MockSide::Buy,
                order_type: MockOrderType::Limit {
                    price: dec!(3_000),
                    tif: MockTif::Ioc,
                },
                quantity: dec!(10),
                cloid: None,
            },
        )?;
        g.execute_order(
            &eth,
            PlaceOrder {
                account: "short_b".into(),
                side: MockSide::Buy,
                order_type: MockOrderType::Limit {
                    price: dec!(2_999),
                    tif: MockTif::Gtc,
                },
                quantity: dec!(1),
                cloid: None,
            },
        )?;
        g.execute_order(
            &eth,
            PlaceOrder {
                account: "short_c".into(),
                side: MockSide::Sell,
                order_type: MockOrderType::Limit {
                    price: dec!(3_001),
                    tif: MockTif::Gtc,
                },
                quantity: dec!(1),
                cloid: None,
            },
        )?;
    }

    let sum_usdc = |g: &MockExchangeCore| -> Decimal {
        ["long_a", "short_b", "short_c"]
            .iter()
            .map(|a| {
                g.state
                    .accounts
                    .get(*a)
                    .and_then(|acc| acc.balances.get("USDC"))
                    .copied()
                    .unwrap_or(Decimal::ZERO)
            })
            .sum()
    };

    let initial_total = sum_usdc(&*ex.read().await);
    let mut rng = SplitMix64::new(909);
    for _ in 0..12 {
        clock.advance_ms(3_600_000);
        let rate_bps = (rng.next_range(41) as i64) - 20;
        let rate = Decimal::new(rate_bps, 4);
        let mut g = ex.write().await;
        g.set_funding(eth.clone(), rate)?;
        g.settle_funding();
        let now_total = sum_usdc(&g);
        assert_eq!(
            now_total, initial_total,
            "funding settlement must conserve total USDC across opposing positions"
        );
        g.assert_invariants();
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dst_10_mailbox_backpressure_isolates_saturated_account_from_healthy_account() -> Result<()>
{
    let clock = Arc::new(SimulatedClock::new(1_700_000_000_000));
    let ex = make_exchange(clock.clone(), 1000);
    let eth = perp_market("ETH");
    let slow_acc = perp_account("slow_acc");
    let fast_acc = perp_account("fast_acc");
    {
        let mut g = ex.write().await;
        g.state.engine.register_market(eth.clone(), None);
        g.set_balance("fast_acc".into(), "USDC".into(), dec!(100_000));
    }

    let gate = Arc::new(Notify::new());
    let entered = Arc::new(Notify::new());
    let slow_processed = Arc::new(AtomicU64::new(0));
    let slow_adapter = Arc::new(BlockingPaperAdapter {
        gate: gate.clone(),
        entered: entered.clone(),
        processed: slow_processed,
    });

    let mut markets = HashMap::new();
    markets.insert(Instrument::from("eth/usdc-perp"), eth);
    let fast_adapter = Arc::new(InMemoryPaperAdapter::new(
        fast_acc.clone(),
        ex.clone(),
        markets,
    ));

    let mut engine = ReactiveEngine::new_paper(reactive_mapping(), clock.clone());
    let slow_slot = engine.register_paper_account(slow_acc.clone(), slow_adapter)?;
    let fast_slot = engine.register_paper_account(fast_acc.clone(), fast_adapter.clone())?;

    let slow_handle: AccountDispatchHandle = engine.account_dispatch_handle(&slow_acc).unwrap();
    let fast_handle: AccountDispatchHandle = engine.account_dispatch_handle(&fast_acc).unwrap();

    let first_permit = slow_slot.mint_entry_permit(slow_slot.health_revision(), clock.now_ms())?;
    slow_handle.submit_entry(
        first_permit,
        vec![validated_limit_buy("eth/usdc-perp", dec!(3_000), dec!(0.1))],
    )?;
    timeout(Duration::from_millis(500), entered.notified()).await?;

    let mut hit_full = false;
    for _ in 0..1_100 {
        let p = slow_slot.mint_entry_permit(slow_slot.health_revision(), clock.now_ms())?;
        match slow_handle.submit_entry(
            p,
            vec![validated_limit_buy("eth/usdc-perp", dec!(3_000), dec!(0.1))],
        ) {
            Ok(()) => {}
            Err(ExecutionError::MailboxFull(acc)) => {
                assert_eq!(acc, slow_acc);
                hit_full = true;
                break;
            }
            Err(other) => panic!("unexpected error: {other:?}"),
        }
    }
    assert!(hit_full, "slow account must saturate bounded mailbox cleanly");

    let fast_permit = fast_slot.mint_entry_permit(fast_slot.health_revision(), clock.now_ms())?;
    fast_handle.submit_entry(
        fast_permit,
        vec![validated_limit_buy("eth/usdc-perp", dec!(3_000), dec!(0.2))],
    )?;
    fast_handle.flush().await;
    assert_eq!(
        fast_adapter.posted.load(Ordering::Relaxed),
        1,
        "healthy account must execute immediately even while neighbor mailbox is full"
    );

    for _ in 0..1_100 {
        gate.notify_waiters();
        tokio::task::yield_now().await;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dst_11_boundary_and_invalid_payload_rejections() -> Result<()> {
    assert!(PositiveDecimal::new(Decimal::ZERO).is_err());
    assert!(PositiveDecimal::new(dec!(-1)).is_err());
    assert!(PositiveDecimal::new(dec!(0.0001)).is_ok());

    assert!(NonNegativeDecimal::new(dec!(-0.01)).is_err());
    assert!(NonNegativeDecimal::new(Decimal::ZERO).is_ok());

    assert!(CanonicalInstrument::parse("   ").is_err());
    assert_eq!(CanonicalInstrument::parse("  eth-perp ")?.as_str(), "eth-perp");

    let bad_zero_price = make_limit_buy(Decimal::ZERO, dec!(1));
    assert!(ValidatedOrderInfo::try_from(bad_zero_price).is_err());
    let bad_zero_size = make_limit_buy(dec!(3_000), Decimal::ZERO);
    assert!(ValidatedOrderInfo::try_from(bad_zero_size).is_err());
    let bad_neg_size = make_limit_buy(dec!(3_000), dec!(-5));
    assert!(ValidatedOrderInfo::try_from(bad_neg_size).is_err());

    let resting = OrderState::from_wire(dec!(5), dec!(5))?;
    assert!(resting.apply_fill(PositiveDecimal::new(dec!(6))?).is_err());
    let filled = resting.apply_fill(PositiveDecimal::new(dec!(5))?)?;
    assert!(filled.cancel().is_err());
    assert!(OrderState::from_wire(dec!(5), dec!(6)).is_err());

    let clock = Arc::new(SimulatedClock::new(1_000));
    let ex = make_exchange(clock.clone(), 1100);
    let acc_a = perp_account("acc_a");
    let acc_b = perp_account("acc_b");
    let adapter_a = Arc::new(InMemoryPaperAdapter::new(acc_a.clone(), ex.clone(), HashMap::new()));
    let adapter_b = Arc::new(InMemoryPaperAdapter::new(acc_b.clone(), ex, HashMap::new()));

    let mut engine = ReactiveEngine::new_paper(reactive_mapping(), clock.clone());
    let slot_a = engine.register_paper_account(acc_a.clone(), adapter_a)?;
    let _slot_b = engine.register_paper_account(acc_b.clone(), adapter_b)?;
    let handle_a = engine.account_dispatch_handle(&acc_a).unwrap();
    let handle_b = engine.account_dispatch_handle(&acc_b).unwrap();

    let ro_permit = slot_a.mint_reduce_only_permit();
    let non_ro_err = handle_a
        .submit_reduce_only(
            ro_permit,
            vec![validated_limit_buy("eth/usdc-perp", dec!(3_000), dec!(1))],
        )
        .unwrap_err();
    assert!(matches!(non_ro_err, ExecutionError::NotReduceOnly));

    let permit_a = slot_a.mint_entry_permit(slot_a.health_revision(), clock.now_ms())?;
    let mismatch_err = handle_b
        .submit_entry(
            permit_a,
            vec![validated_limit_buy("eth/usdc-perp", dec!(3_000), dec!(1))],
        )
        .unwrap_err();
    assert!(matches!(mismatch_err, ExecutionError::PermitAccountMismatch { .. }));

    engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dst_12_spot_and_perp_mixed_account_isolation() -> Result<()> {
    let clock = Arc::new(SimulatedClock::new(1_700_000_000_000));
    let ex = make_exchange(clock.clone(), 1200);
    let eth_spot = spot_market("ETH");
    let eth_perp = perp_market("ETH");

    let spot_typed = SpotAccount::new(Venue::from("hyperliquid"), AccountId::from("spot_desk"));
    let perp_typed = PerpAccount::new(Venue::from("hyperliquid"), AccountId::from("perp_desk"));
    let spot_acc: Account = spot_typed.into_account();
    let perp_acc: Account = perp_typed.into_account();
    assert_eq!(spot_acc.market_type, MarketType::Spot);
    assert_eq!(perp_acc.market_type, MarketType::Perp);

    {
        let mut g = ex.write().await;
        g.state.engine.register_market(eth_spot.clone(), None);
        g.state.engine.register_market(eth_perp.clone(), None);
        g.set_balance("spot_desk".into(), "USDC".into(), dec!(50_000));
        g.set_balance("perp_desk".into(), "USDC".into(), dec!(50_000));
    }

    let spot_adapter = Arc::new(InMemoryPaperAdapter::new(
        spot_acc.clone(),
        ex.clone(),
        [(Instrument::from("eth/usdc-spot"), eth_spot.clone())].into_iter().collect(),
    ));
    let perp_adapter = Arc::new(InMemoryPaperAdapter::new(
        perp_acc.clone(),
        ex.clone(),
        [(Instrument::from("eth/usdc-perp"), eth_perp.clone())].into_iter().collect(),
    ));

    let mut engine = ReactiveEngine::new_paper(reactive_mapping(), clock);
    let spot_idx = engine.register_market(venue_key("eth/usdc-spot"))?;
    let perp_idx = engine.register_market(venue_key("eth/usdc-perp"))?;
    engine.register_paper_account(spot_acc.clone(), spot_adapter.clone())?;
    engine.register_paper_account(perp_acc.clone(), perp_adapter.clone())?;

    let spot_done = Arc::new(AtomicU64::new(0));
    let perp_done = Arc::new(AtomicU64::new(0));
    engine.spawn_native_strategy(
        StrategyId::from("spot_strat"),
        vec![ReactiveSub::TopBook(spot_idx)],
        Box::new(ImmediateBidStrategy {
            account: spot_acc,
            instrument: Instrument::from("eth/usdc-spot"),
            qty: dec!(0.5),
            done: spot_done,
        }),
    )?;
    engine.spawn_native_strategy(
        StrategyId::from("perp_strat"),
        vec![ReactiveSub::TopBook(perp_idx)],
        Box::new(ImmediateBidStrategy {
            account: perp_acc,
            instrument: Instrument::from("eth/usdc-perp"),
            qty: dec!(1.0),
            done: perp_done,
        }),
    )?;

    sleep(Duration::from_millis(10)).await;
    engine.publish_top_book(spot_idx, make_top_book(dec!(3_000), dec!(3_001), dec!(5)));
    engine.publish_top_book(perp_idx, make_top_book(dec!(3_005), dec!(3_006), dec!(5)));

    wait_until("both spot and perp posted independently", Duration::from_secs(1), || {
        spot_adapter.posted.load(Ordering::Relaxed) >= 1
            && perp_adapter.posted.load(Ordering::Relaxed) >= 1
    })
    .await;
    engine.flush().await;

    let g = ex.read().await;
    assert_eq!(g.get_open_orders_in_market("spot_desk", &eth_spot).len(), 1);
    assert!(g.get_open_orders_in_market("spot_desk", &eth_perp).is_empty());
    assert_eq!(g.get_open_orders_in_market("perp_desk", &eth_perp).len(), 1);
    assert!(g.get_open_orders_in_market("perp_desk", &eth_spot).is_empty());
    g.assert_invariants();
    drop(g);

    engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dst_13_cold_snapshot_aggregator_consistency_under_concurrent_writes() -> Result<()> {
    let clock = Arc::new(SimulatedClock::new(1_700_000_000_000));
    let ex = make_exchange(clock.clone(), 1300);
    let mut engine = ReactiveEngine::new_paper(reactive_mapping(), clock);

    let mut idxs = Vec::new();
    for i in 0..8 {
        idxs.push(engine.register_market(venue_key(&format!("MKT{i}")))?);
    }
    let mut acc_slots = Vec::new();
    for i in 0..4 {
        let acc = perp_account(&format!("snap_acc_{i}"));
        let ad = Arc::new(InMemoryPaperAdapter::new(acc.clone(), ex.clone(), HashMap::new()));
        acc_slots.push(engine.register_paper_account(acc, ad)?);
    }

    let state = engine.state().clone();
    let stop = Arc::new(AtomicBool::new(false));

    let state_w = state.clone();
    let stop_w = stop.clone();
    let writer = tokio::spawn(async move {
        let mut seq = 1u64;
        while !stop_w.load(Ordering::Relaxed) {
            for (i, &idx) in idxs.iter().enumerate() {
                let bid = Decimal::from(1_000 + (seq % 500) + i as u64);
                let ask = bid + dec!(1);
                state_w.publish_top_book(idx, make_top_book(bid, ask, dec!(10)));
                state_w.publish_orderbook(
                    idx,
                    OrderBook {
                        bids: vec![Level { price: bid, size: dec!(5) }],
                        asks: vec![Level { price: ask, size: dec!(5) }],
                        sequence: seq,
                        received_at_ms: seq * 10,
                    },
                );
                state_w.publish_indicator(&IndicatorKey::from(format!("ema_{i}")), bid);
            }
            for (i, slot) in acc_slots.iter().enumerate() {
                slot.set_balance(Symbol::from("USDC"), Decimal::from(10_000 + seq + i as u64));
                slot.set_position(
                    Instrument::from("MKT0"),
                    PerpPosition {
                        size: dec!(1),
                        entry_price: dec!(1_000),
                        mark_price: Decimal::from(1_000 + (seq % 100)),
                        leverage: dec!(3),
                        liquidation_price: dec!(700),
                        unrealized_pnl: Decimal::ZERO,
                    },
                );
            }
            seq += 1;
            tokio::task::yield_now().await;
        }
    });

    for _ in 0..100 {
        let snap = engine.snapshot();
        snap.assert_invariants();
        tokio::task::yield_now().await;
    }

    stop.store(true, Ordering::Relaxed);
    writer.await?;
    engine.state().assert_invariants();
    engine.shutdown().await;
    Ok(())
}

async fn run_deterministic_sim_once(seed: u64) -> Result<(Decimal, u64, Decimal)> {
    let clock = Arc::new(SimulatedClock::new(1_700_000_000_000));
    let ex = make_exchange(clock.clone(), 14_000);
    let eth = perp_market("ETH");
    let acc = perp_account("det_trader");
    {
        let mut g = ex.write().await;
        g.state.engine.register_market(eth.clone(), None);
        g.set_balance("det_trader".into(), "USDC".into(), dec!(100_000));
        g.set_balance("mm".into(), "USDC".into(), dec!(1_000_000));
    }

    let mut sim = SyntheticMarketGenerator::new(
        seed,
        vec![SyntheticMarketConfig {
            market: eth.clone(),
            initial_price: dec!(3_000),
            tick_size: dec!(0.5),
            lot_size: dec!(0.01),
            base_spread_bps: 4,
            levels_per_side: 4,
            volatility_bps: 20,
            funding_rate_bps: 1,
        }],
        1_000,
    );

    let mut markets = HashMap::new();
    markets.insert(Instrument::from("eth/usdc-perp"), eth.clone());
    let adapter = Arc::new(InMemoryPaperAdapter::new(acc.clone(), ex.clone(), markets));
    let mut engine = ReactiveEngine::new_paper(reactive_mapping(), clock.clone());
    let eth_idx = engine.register_market(venue_key("eth/usdc-perp"))?;
    let slot = engine.register_paper_account(acc.clone(), adapter.clone())?;
    let handle = engine.account_dispatch_handle(&acc).unwrap();

    for step in 0..30 {
        if step == 10 {
            sim.set_regime_all(SyntheticRegime::FlashCrash, 5);
        } else if step == 20 {
            sim.set_regime_all(SyntheticRegime::TrendingUp, 5);
        }
        clock.advance_ms(1_000);
        let ticks = sim.step();
        let top = {
            let mut g = ex.write().await;
            for t in &ticks {
                apply_synthetic_tick(&mut g, t)?;
            }
            read_top_book(&g, &eth)
        };
        if let Some(tb) = top {
            engine.publish_top_book(eth_idx, tb.clone());
            let order = if tb.mid() < dec!(3_000) {
                make_limit_buy(tb.top_ask.price, dec!(0.05))
            } else {
                OrderInfo::new(
                    Side::Ask,
                    tb.top_bid.price,
                    dec!(0.05),
                    TimeInForce::ImmediateOrCancel,
                )
            };
            let act = OrderActions::BulkPost((
                acc.clone(),
                vec![(Instrument::from("eth/usdc-perp"), order)],
                ExecutionType::Managed,
            ));
            let permit = slot.mint_order_permit(&act, slot.health_revision(), clock.now_ms())?;
            handle.dispatch_authorized(permit, act)?;
            handle.flush().await;
        }
    }

    let g = ex.read().await;
    g.assert_invariants();
    let usdc = g
        .state
        .accounts
        .get("det_trader")
        .and_then(|a| a.balances.get("USDC"))
        .copied()
        .unwrap_or(Decimal::ZERO);
    let pos_size = g
        .state
        .accounts
        .get("det_trader")
        .and_then(|a| a.positions.get(&eth))
        .map(|p| p.size)
        .unwrap_or(Decimal::ZERO);
    let posted = adapter.posted.load(Ordering::Relaxed);
    drop(g);
    engine.shutdown().await;
    Ok((usdc, posted, pos_size))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dst_14_deterministic_replay_bit_for_bit_identical_across_runs() -> Result<()> {
    let run_a = run_deterministic_sim_once(77_742).await?;
    let run_b = run_deterministic_sim_once(77_742).await?;
    assert_eq!(run_a, run_b, "identical seeds must replay bit-for-bit identically");
    assert!(run_a.1 > 0, "simulation must execute real orders");
    Ok(())
}

struct CaptureLastPriceStrategy {
    last_bid: Arc<parking_lot::Mutex<Decimal>>,
    wakes: Arc<AtomicU64>,
}

impl ReactiveStrategy for CaptureLastPriceStrategy {
    fn on_wake(&mut self, wake: &ReactiveWake, _ctx: &ReactiveContext<'_>) -> Vec<OrderActions> {
        if let ReactiveWake::TopBook(_, top) = wake {
            *self.last_bid.lock() = top.top_bid.price;
            self.wakes.fetch_add(1, Ordering::Relaxed);
        }
        Vec::new()
    }
}

#[tokio::test(flavor = "current_thread")]
async fn dst_15_burst_conflation_1000_ticks_latest_price_no_queue_explosion() -> Result<()> {
    let clock = Arc::new(SimulatedClock::new(1_700_000_000_000));
    let mut engine = ReactiveEngine::new_paper(reactive_mapping(), clock);
    let idx = engine.register_market(venue_key("eth/usdc-perp"))?;

    let last_bid = Arc::new(parking_lot::Mutex::new(Decimal::ZERO));
    let wakes = Arc::new(AtomicU64::new(0));
    engine.spawn_native_strategy(
        StrategyId::from("conflate"),
        vec![ReactiveSub::TopBook(idx)],
        Box::new(CaptureLastPriceStrategy {
            last_bid: last_bid.clone(),
            wakes: wakes.clone(),
        }),
    )?;

    sleep(Duration::from_millis(10)).await;
    for i in 1..=1_000u64 {
        let px = Decimal::from(3_000 + i);
        engine.publish_top_book(idx, make_top_book(px, px + dec!(1), dec!(10)));
    }

    wait_until("latest burst price observed", Duration::from_secs(1), || {
        *last_bid.lock() == dec!(4_000)
    })
    .await;

    assert_eq!(engine.state().market(idx).unwrap().top_update_count(), 1_000);
    assert!(
        wakes.load(Ordering::Relaxed) < 500,
        "watch conflation should collapse burst ticks instead of processing all 1000"
    );
    engine.shutdown().await;
    Ok(())
}

struct IndicatorConsumerStrategy {
    account: Account,
    instrument: Instrument,
    threshold: Decimal,
}

impl ReactiveStrategy for IndicatorConsumerStrategy {
    fn on_wake(&mut self, wake: &ReactiveWake, _ctx: &ReactiveContext<'_>) -> Vec<OrderActions> {
        let ReactiveWake::Indicator(_, val) = wake else {
            return Vec::new();
        };
        if *val > self.threshold {
            vec![OrderActions::BulkPost((
                self.account.clone(),
                vec![(self.instrument.clone(), make_limit_buy(dec!(2_990), dec!(0.25)))],
                ExecutionType::Managed,
            ))]
        } else {
            Vec::new()
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dst_16_indicator_chain_triggering_reactive_strategy() -> Result<()> {
    let clock = Arc::new(SimulatedClock::new(1_700_000_000_000));
    let ex = make_exchange(clock.clone(), 1600);
    let eth = perp_market("ETH");
    let acc = perp_account("ind_trader");
    {
        let mut g = ex.write().await;
        g.state.engine.register_market(eth.clone(), None);
        g.set_balance("ind_trader".into(), "USDC".into(), dec!(50_000));
    }

    let adapter = Arc::new(InMemoryPaperAdapter::new(
        acc.clone(),
        ex.clone(),
        [(Instrument::from("eth/usdc-perp"), eth.clone())].into_iter().collect(),
    ));
    let mut engine = ReactiveEngine::new_paper(reactive_mapping(), clock);
    let eth_idx = engine.register_market(venue_key("eth/usdc-perp"))?;
    engine.register_paper_account(acc.clone(), adapter.clone())?;

    let ind_key = IndicatorKey::from("eth_spread");
    let state_ref = engine.state().clone();

    struct PubSpread {
        key: IndicatorKey,
        state: Arc<ShardedState>,
    }
    impl ReactiveStrategy for PubSpread {
        fn on_wake(&mut self, wake: &ReactiveWake, _ctx: &ReactiveContext<'_>) -> Vec<OrderActions> {
            if let ReactiveWake::TopBook(_, top) = wake {
                self.state
                    .publish_indicator(&self.key, top.top_ask.price - top.top_bid.price);
            }
            Vec::new()
        }
    }

    engine.spawn_native_strategy(
        StrategyId::from("spread_transformer"),
        vec![ReactiveSub::TopBook(eth_idx)],
        Box::new(PubSpread {
            key: ind_key.clone(),
            state: state_ref,
        }),
    )?;
    engine.spawn_native_strategy(
        StrategyId::from("spread_consumer"),
        vec![ReactiveSub::Indicator(ind_key)],
        Box::new(IndicatorConsumerStrategy {
            account: acc,
            instrument: Instrument::from("eth/usdc-perp"),
            threshold: dec!(5),
        }),
    )?;

    sleep(Duration::from_millis(10)).await;
    engine.publish_top_book(eth_idx, make_top_book(dec!(3_000), dec!(3_002), dec!(5)));
    sleep(Duration::from_millis(20)).await;
    assert_eq!(adapter.posted.load(Ordering::Relaxed), 0);

    engine.publish_top_book(eth_idx, make_top_book(dec!(3_000), dec!(3_010), dec!(5)));
    wait_until("indicator chain triggered order", Duration::from_secs(1), || {
        adapter.posted.load(Ordering::Relaxed) == 1
    })
    .await;
    engine.flush().await;
    assert_eq!(ex.read().await.get_open_orders_in_market("ind_trader", &eth).len(), 1);

    engine.shutdown().await;
    Ok(())
}

struct L2ImbalanceStrategy {
    account: Account,
    instrument: Instrument,
    idx: InstrumentIdx,
    seen_seqs: Arc<AtomicU64>,
}

impl ReactiveStrategy for L2ImbalanceStrategy {
    fn on_wake(&mut self, wake: &ReactiveWake, ctx: &ReactiveContext<'_>) -> Vec<OrderActions> {
        let ReactiveWake::OrderBook(idx, _) = wake else {
            return Vec::new();
        };
        if *idx != self.idx {
            return Vec::new();
        }
        let Some(guard) = ctx.market(*idx).map(|s| s.load_orderbook()) else {
            return Vec::new();
        };
        let Some(book) = guard.as_ref() else {
            return Vec::new();
        };
        self.seen_seqs.fetch_add(1, Ordering::Relaxed);
        let bid_vol: Decimal = book.bids.iter().map(|l| l.size).sum();
        let ask_vol: Decimal = book.asks.iter().map(|l| l.size).sum();
        if bid_vol > ask_vol * dec!(2) {
            let bid_px = book.bids[0].price;
            vec![OrderActions::BulkPost((
                self.account.clone(),
                vec![(self.instrument.clone(), make_limit_buy(bid_px, dec!(0.1)))],
                ExecutionType::Managed,
            ))]
        } else {
            Vec::new()
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dst_17_orderbook_l2_wake_and_arcswap_wait_free_reads() -> Result<()> {
    let clock = Arc::new(SimulatedClock::new(1_700_000_000_000));
    let ex = make_exchange(clock.clone(), 1700);
    let eth = perp_market("ETH");
    let acc = perp_account("l2_trader");
    {
        let mut g = ex.write().await;
        g.state.engine.register_market(eth.clone(), None);
        g.set_balance("l2_trader".into(), "USDC".into(), dec!(50_000));
    }

    let adapter = Arc::new(InMemoryPaperAdapter::new(
        acc.clone(),
        ex.clone(),
        [(Instrument::from("eth/usdc-perp"), eth)].into_iter().collect(),
    ));
    let mut engine = ReactiveEngine::new_paper(reactive_mapping(), clock);
    let eth_idx = engine.register_market(venue_key("eth/usdc-perp"))?;
    engine.register_paper_account(acc.clone(), adapter.clone())?;

    let seen_seqs = Arc::new(AtomicU64::new(0));
    engine.spawn_native_strategy(
        StrategyId::from("l2_imb"),
        vec![ReactiveSub::OrderBook(eth_idx)],
        Box::new(L2ImbalanceStrategy {
            account: acc,
            instrument: Instrument::from("eth/usdc-perp"),
            idx: eth_idx,
            seen_seqs: seen_seqs.clone(),
        }),
    )?;

    sleep(Duration::from_millis(10)).await;
    for seq in 1..=20u64 {
        let bid_sz = if seq == 20 { dec!(50) } else { dec!(5) };
        engine.publish_orderbook(
            eth_idx,
            OrderBook {
                bids: vec![
                    Level { price: dec!(3_000), size: bid_sz },
                    Level { price: dec!(2_999), size: bid_sz },
                ],
                asks: vec![
                    Level { price: dec!(3_001), size: dec!(5) },
                    Level { price: dec!(3_002), size: dec!(5) },
                ],
                sequence: seq,
                received_at_ms: seq * 100,
            },
        );
        sleep(Duration::from_millis(2)).await;
    }

    wait_until("l2 imbalance posted order", Duration::from_secs(1), || {
        adapter.posted.load(Ordering::Relaxed) >= 1
    })
    .await;
    assert!(seen_seqs.load(Ordering::Relaxed) > 0);
    assert_eq!(engine.state().market(eth_idx).unwrap().l2_update_count(), 20);
    engine.state().assert_invariants();
    engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dst_18_duplicate_tick_deduplication_suppresses_spurious_wakes() -> Result<()> {
    let clock = Arc::new(SimulatedClock::new(1_700_000_000_000));
    let mut engine = ReactiveEngine::new_paper(reactive_mapping(), clock);
    let idx = engine.register_market(venue_key("eth/usdc-perp"))?;

    let count = Arc::new(AtomicU64::new(0));
    engine.spawn_native_strategy(
        StrategyId::from("dedup"),
        vec![ReactiveSub::TopBook(idx)],
        Box::new(CounterStrategy {
            count: count.clone(),
        }),
    )?;

    sleep(Duration::from_millis(10)).await;
    let tick = make_top_book(dec!(3_000), dec!(3_001), dec!(5));
    assert!(engine.publish_top_book(idx, tick.clone()));
    for _ in 0..49 {
        assert!(!engine.publish_top_book(idx, tick.clone()));
    }

    wait_until("dedup actor woke once", Duration::from_secs(1), || {
        count.load(Ordering::Relaxed) == 1
    })
    .await;
    sleep(Duration::from_millis(30)).await;
    assert_eq!(count.load(Ordering::Relaxed), 1);
    assert_eq!(engine.state().market(idx).unwrap().top_update_count(), 1);
    engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dst_19_multi_strategy_same_account_concurrent_contention_and_order_conservation()
-> Result<()> {
    let clock = Arc::new(SimulatedClock::new(1_700_000_000_000));
    let ex = make_exchange(clock.clone(), 1900);
    let acc = perp_account("shared_desk");

    let venue = Venue::from("hyperliquid");
    let mut instruments = HashMap::new();
    let mut tokens = HashMap::new();
    let mut markets_map = HashMap::new();
    let mut mock_markets = Vec::new();
    tokens.insert(Symbol::from("usdc"), Symbol::from("usdc"));

    {
        let mut g = ex.write().await;
        g.set_balance("shared_desk".into(), "USDC".into(), dec!(10_000_000));
        for i in 0..8 {
            let base = format!("m{i}");
            let native = format!("{base}/usdc-perp");
            let mkt = Market {
                base: base.to_uppercase(),
                quote: "USDC".to_string(),
                market_type: MockMarketType::Perp,
            };
            g.state.engine.register_market(mkt.clone(), None);
            let details = InstrumentDetails {
                base: Symbol::from(base.as_str()),
                quote: Symbol::from("usdc"),
                market_type: MarketType::Perp,
            };
            instruments.insert(Instrument::from(native.as_str()), details);
            tokens.insert(Symbol::from(base.as_str()), Symbol::from(base.as_str()));
            markets_map.insert(Instrument::from(native), mkt.clone());
            mock_markets.push(mkt);
        }
    }

    let mut inner = MappingInner::from_venue_parts(venue, instruments, tokens);
    inner.backfill_token_aliases();
    let adapter = Arc::new(InMemoryPaperAdapter::new(acc.clone(), ex.clone(), markets_map));
    let mut engine = ReactiveEngine::new_paper(Mapping::new(inner), clock);
    let mut idxs = Vec::new();
    for i in 0..8 {
        idxs.push(engine.register_market(venue_key(&format!("m{i}/usdc-perp")))?);
    }
    engine.register_paper_account(acc.clone(), adapter.clone())?;

    let mut handles = Vec::new();
    for (i, &idx) in idxs.iter().enumerate() {
        let done = Arc::new(AtomicU64::new(0));
        handles.push(done.clone());
        engine.spawn_native_strategy(
            StrategyId::from(format!("shared_s_{i}")),
            vec![ReactiveSub::TopBook(idx)],
            Box::new(ImmediateBidStrategy {
                account: acc.clone(),
                instrument: Instrument::from(format!("m{i}/usdc-perp")),
                qty: dec!(0.1),
                done,
            }),
        )?;
    }

    sleep(Duration::from_millis(10)).await;
    for step in 1..=25u64 {
        for &idx in &idxs {
            let px = Decimal::from(500 + step);
            engine.publish_top_book(idx, make_top_book(px, px + dec!(1), dec!(5)));
        }
        sleep(Duration::from_millis(2)).await;
    }

    wait_until("all 8 shared-account actors posted", Duration::from_secs(2), || {
        handles.iter().all(|h| h.load(Ordering::Relaxed) >= 5)
    })
    .await;
    engine.flush().await;

    let total_wakes: u64 = handles.iter().map(|h| h.load(Ordering::Relaxed)).sum();
    assert_eq!(adapter.posted.load(Ordering::Relaxed), total_wakes);
    assert_eq!(adapter.errors.load(Ordering::Relaxed), 0);
    let g = ex.read().await;
    let total_open: usize = mock_markets
        .iter()
        .map(|m| g.get_open_orders_in_market("shared_desk", m).len())
        .sum();
    assert_eq!(total_open as u64, total_wakes);
    g.assert_invariants();
    drop(g);

    engine.shutdown().await;
    Ok(())
}

struct CrossVenueArbStrategy {
    hl_idx: InstrumentIdx,
    bn_idx: InstrumentIdx,
    hl_acc: Account,
    bn_acc: Account,
    min_edge: Decimal,
    triggered: Arc<AtomicBool>,
}

impl ReactiveStrategy for CrossVenueArbStrategy {
    fn on_wake(&mut self, _wake: &ReactiveWake, ctx: &ReactiveContext<'_>) -> Vec<OrderActions> {
        if self.triggered.load(Ordering::SeqCst) {
            return Vec::new();
        }
        let Some(hl_top) = ctx.market(self.hl_idx).and_then(|s| s.latest_top_book()) else {
            return Vec::new();
        };
        let Some(bn_top) = ctx.market(self.bn_idx).and_then(|s| s.latest_top_book()) else {
            return Vec::new();
        };
        if bn_top.top_bid.price - hl_top.top_ask.price >= self.min_edge {
            self.triggered.store(true, Ordering::SeqCst);
            return vec![
                OrderActions::BulkPost((
                    self.hl_acc.clone(),
                    vec![(
                        Instrument::from("eth/usdc-perp"),
                        OrderInfo::new(
                            Side::Bid,
                            hl_top.top_ask.price,
                            dec!(1),
                            TimeInForce::ImmediateOrCancel,
                        ),
                    )],
                    ExecutionType::Managed,
                )),
                OrderActions::BulkPost((
                    self.bn_acc.clone(),
                    vec![(
                        Instrument::from("eth/usdc-perp"),
                        OrderInfo::new(
                            Side::Ask,
                            bn_top.top_bid.price,
                            dec!(1),
                            TimeInForce::ImmediateOrCancel,
                        ),
                    )],
                    ExecutionType::Managed,
                )),
            ];
        }
        Vec::new()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dst_20_multi_venue_cross_exchange_arbitrage_reactive_pair() -> Result<()> {
    let clock = Arc::new(SimulatedClock::new(1_700_000_000_000));
    let ex_hl = make_exchange(clock.clone(), 2000);
    let ex_bn = make_exchange(clock.clone(), 2001);
    let eth = perp_market("ETH");

    let hl_acc = Account {
        venue: Venue::from("hyperliquid"),
        market_type: MarketType::Perp,
        account_id: AccountId::from("hl_arb"),
    };
    let bn_acc = Account {
        venue: Venue::from("binance"),
        market_type: MarketType::Perp,
        account_id: AccountId::from("bn_arb"),
    };

    {
        let mut g = ex_hl.write().await;
        g.state.engine.register_market(eth.clone(), None);
        g.set_balance("hl_arb".into(), "USDC".into(), dec!(100_000));
        g.set_balance("mm".into(), "USDC".into(), dec!(1_000_000));
        g.execute_order(
            &eth,
            PlaceOrder {
                account: "mm".into(),
                side: MockSide::Sell,
                order_type: MockOrderType::Limit {
                    price: dec!(3_000),
                    tif: MockTif::Gtc,
                },
                quantity: dec!(5),
                cloid: None,
            },
        )?;
    }
    {
        let mut g = ex_bn.write().await;
        g.state.engine.register_market(eth.clone(), None);
        g.set_balance("bn_arb".into(), "USDC".into(), dec!(100_000));
        g.set_balance("mm".into(), "USDC".into(), dec!(1_000_000));
        g.execute_order(
            &eth,
            PlaceOrder {
                account: "mm".into(),
                side: MockSide::Buy,
                order_type: MockOrderType::Limit {
                    price: dec!(3_012),
                    tif: MockTif::Gtc,
                },
                quantity: dec!(5),
                cloid: None,
            },
        )?;
    }

    let mut inner = MappingInner::default();
    for v in ["hyperliquid", "binance"] {
        let mut insts = HashMap::new();
        let mut toks = HashMap::new();
        let details = InstrumentDetails {
            base: Symbol::from("eth"),
            quote: Symbol::from("usdc"),
            market_type: MarketType::Perp,
        };
        insts.insert(Instrument::from("eth/usdc-perp"), details);
        toks.insert(Symbol::from("eth"), Symbol::from("eth"));
        toks.insert(Symbol::from("usdc"), Symbol::from("usdc"));
        let mut venue_inner = MappingInner::from_venue_parts(Venue::from(v), insts, toks);
        venue_inner.backfill_token_aliases();
        inner.merge(venue_inner);
    }

    let hl_adapter = Arc::new(InMemoryPaperAdapter::new(
        hl_acc.clone(),
        ex_hl.clone(),
        [(Instrument::from("eth/usdc-perp"), eth.clone())].into_iter().collect(),
    ));
    let bn_adapter = Arc::new(InMemoryPaperAdapter::new(
        bn_acc.clone(),
        ex_bn.clone(),
        [(Instrument::from("eth/usdc-perp"), eth.clone())].into_iter().collect(),
    ));

    let mut engine = ReactiveEngine::new_paper(Mapping::new(inner), clock);
    let hl_idx = engine.register_market(VenueBookKey {
        venue: Venue::from("hyperliquid"),
        instrument: Instrument::from("eth/usdc-perp"),
    })?;
    let bn_idx = engine.register_market(VenueBookKey {
        venue: Venue::from("binance"),
        instrument: Instrument::from("eth/usdc-perp"),
    })?;
    engine.register_paper_account(hl_acc.clone(), hl_adapter.clone())?;
    engine.register_paper_account(bn_acc.clone(), bn_adapter.clone())?;

    let triggered = Arc::new(AtomicBool::new(false));
    engine.spawn_native_strategy(
        StrategyId::from("cross_arb"),
        vec![ReactiveSub::TopBook(hl_idx), ReactiveSub::TopBook(bn_idx)],
        Box::new(CrossVenueArbStrategy {
            hl_idx,
            bn_idx,
            hl_acc,
            bn_acc,
            min_edge: dec!(5),
            triggered,
        }),
    )?;

    sleep(Duration::from_millis(10)).await;
    engine.publish_top_book(hl_idx, make_top_book(dec!(2_999), dec!(3_000), dec!(5)));
    engine.publish_top_book(bn_idx, make_top_book(dec!(3_012), dec!(3_013), dec!(5)));

    wait_until("both arb legs executed", Duration::from_secs(1), || {
        hl_adapter.posted.load(Ordering::Relaxed) == 1
            && bn_adapter.posted.load(Ordering::Relaxed) == 1
    })
    .await;
    engine.flush().await;

    let hl_pos = ex_hl
        .read()
        .await
        .state
        .accounts
        .get("hl_arb")
        .unwrap()
        .positions
        .get(&eth)
        .unwrap()
        .size;
    let bn_pos = ex_bn
        .read()
        .await
        .state
        .accounts
        .get("bn_arb")
        .unwrap()
        .positions
        .get(&eth)
        .unwrap()
        .size;
    assert_eq!(hl_pos, dec!(1));
    assert_eq!(bn_pos, dec!(-1));
    assert_eq!(hl_pos + bn_pos, Decimal::ZERO);
    ex_hl.read().await.assert_invariants();
    ex_bn.read().await.assert_invariants();
    engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dst_21_rapid_cancel_replace_churn_100_cycles_zero_orphan_orders() -> Result<()> {
    let clock = Arc::new(SimulatedClock::new(1_700_000_000_000));
    let ex = make_exchange(clock.clone(), 2100);
    let eth = perp_market("ETH");
    let acc = perp_account("churn_mm");
    {
        let mut g = ex.write().await;
        g.state.engine.register_market(eth.clone(), None);
        g.set_balance("churn_mm".into(), "USDC".into(), dec!(100_000));
    }

    let adapter = Arc::new(InMemoryPaperAdapter::new(
        acc.clone(),
        ex.clone(),
        [(Instrument::from("eth/usdc-perp"), eth.clone())].into_iter().collect(),
    ));
    let mut engine = ReactiveEngine::new_paper(reactive_mapping(), clock.clone());
    let slot = engine.register_paper_account(acc.clone(), adapter.clone())?;
    let handle = engine.account_dispatch_handle(&acc).unwrap();

    for cycle in 0..100u64 {
        let px = Decimal::from(2_900 + cycle);
        let p = slot.mint_entry_permit(slot.health_revision(), clock.now_ms())?;
        handle.submit_entry(p, vec![validated_limit_buy("eth/usdc-perp", px, dec!(0.5))])?;
        handle.flush().await;

        let open_id = ex
            .read()
            .await
            .get_open_orders_in_market("churn_mm", &eth)[0]
            .id;

        let p2 = slot.mint_entry_permit(slot.health_revision(), clock.now_ms())?;
        let mod_order = ValidatedOrderInfo::try_from(make_limit_buy(px + dec!(1), dec!(0.6)))?;
        handle.submit_modifies(
            p2,
            vec![(
                CanonicalInstrument::parse("eth/usdc-perp")?,
                OrderReference::ExternalOrderId(open_id.to_string().into()),
                mod_order,
            )],
        )?;
        handle.flush().await;

        let mod_id = ex
            .read()
            .await
            .get_open_orders_in_market("churn_mm", &eth)[0]
            .id;
        let ro = slot.mint_reduce_only_permit();
        handle.submit_cancels(
            ro,
            vec![(
                CanonicalInstrument::parse("eth/usdc-perp")?,
                OrderReference::ExternalOrderId(mod_id.to_string().into()),
            )],
        )?;
        handle.flush().await;
    }

    assert_eq!(adapter.posted.load(Ordering::Relaxed), 100);
    assert_eq!(adapter.modified.load(Ordering::Relaxed), 100);
    assert_eq!(adapter.cancelled.load(Ordering::Relaxed), 100);
    let g = ex.read().await;
    assert!(g.get_open_orders_in_market("churn_mm", &eth).is_empty());
    g.assert_invariants();
    drop(g);
    engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dst_22_cascading_circuit_breaker_multi_service_degraded_paused_healthy() -> Result<()> {
    let clock = Arc::new(SimulatedClock::new(50_000));
    let ex = make_exchange(clock.clone(), 2200);
    let acc = perp_account("multi_guard");
    let adapter = Arc::new(InMemoryPaperAdapter::new(acc.clone(), ex, HashMap::new()));
    let mut engine = ReactiveEngine::new_paper(reactive_mapping(), clock.clone());
    let slot = engine.register_paper_account(acc.clone(), adapter)?;

    let mk = |status, enabled| ServiceHealth {
        status,
        message: "check".into(),
        observed_at_ms: 50_000,
        valid_until_ms: 60_000,
        account: Some(acc.clone()),
        trading_enabled: enabled,
    };

    engine.set_service_health(&acc, "ws_feed".into(), mk(ReportedStatus::Healthy, true))?;
    engine.set_service_health(&acc, "risk_guard".into(), mk(ReportedStatus::Healthy, true))?;
    assert!(slot.mint_entry_permit(slot.health_revision(), 50_000).is_ok());

    engine.set_service_health(&acc, "ws_feed".into(), mk(ReportedStatus::Degraded, true))?;
    assert!(matches!(
        slot.mint_entry_permit(slot.health_revision(), 50_000),
        Err(PermitDenied::BlockedByService { ref service, .. }) if service == "ws_feed"
    ));

    engine.set_service_health(&acc, "risk_guard".into(), mk(ReportedStatus::Paused, false))?;
    assert!(slot.mint_entry_permit(slot.health_revision(), 50_000).is_err());

    let cancel_action = OrderActions::BulkCancel((acc.clone(), Vec::new(), ExecutionType::Managed));
    assert!(slot
        .mint_order_permit(&cancel_action, slot.health_revision(), 50_000)
        .is_ok());

    engine.set_service_health(&acc, "ws_feed".into(), mk(ReportedStatus::Healthy, true))?;
    assert!(
        slot.mint_entry_permit(slot.health_revision(), 50_000).is_err(),
        "must stay blocked while risk_guard is still paused"
    );

    engine.set_service_health(&acc, "risk_guard".into(), mk(ReportedStatus::Healthy, true))?;
    assert!(slot.mint_entry_permit(slot.health_revision(), 50_000).is_ok());

    engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dst_23_l2_orderbook_induced_price_matches_mock_exchange_sweep_vwap() -> Result<()> {
    let clock = Arc::new(SimulatedClock::new(1_700_000_000_000));
    let ex = make_exchange(clock.clone(), 2300);
    let eth = perp_market("ETH");
    let levels = vec![
        (dec!(3_000), dec!(2)),
        (dec!(3_002), dec!(3)),
        (dec!(3_005), dec!(5)),
    ];
    {
        let mut g = ex.write().await;
        g.state.engine.register_market(eth.clone(), None);
        g.set_balance("mm".into(), "USDC".into(), dec!(1_000_000));
        g.set_balance("sweeper".into(), "USDC".into(), dec!(1_000_000));
        for &(px, qty) in &levels {
            g.execute_order(
                &eth,
                PlaceOrder {
                    account: "mm".into(),
                    side: MockSide::Sell,
                    order_type: MockOrderType::Limit {
                        price: px,
                        tif: MockTif::Gtc,
                    },
                    quantity: qty,
                    cloid: None,
                },
            )?;
        }
    }

    let mut engine = ReactiveEngine::new_paper(reactive_mapping(), clock);
    let idx = engine.register_market(venue_key("eth/usdc-perp"))?;
    engine.publish_orderbook(
        idx,
        OrderBook {
            bids: vec![Level { price: dec!(2_999), size: dec!(10) }],
            asks: levels
                .iter()
                .map(|&(price, size)| Level { price, size })
                .collect(),
            sequence: 1,
            received_at_ms: 100,
        },
    );

    let l2 = engine.state().market(idx).unwrap().latest_orderbook().unwrap();
    let expected_vwap = l2.induced_price(Side::Bid, dec!(6)).unwrap();

    let detail = ex.write().await.execute_order_detailed(
        &eth,
        PlaceOrder {
            account: "sweeper".into(),
            side: MockSide::Buy,
            order_type: MockOrderType::Market,
            quantity: dec!(6),
            cloid: None,
        },
    )?;

    assert_eq!(detail.filled_size, dec!(6));
    assert_eq!(detail.average_price, expected_vwap);
    ex.read().await.assert_invariants();
    engine.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dst_24_long_horizon_100_seed_fuzz_invariants_across_random_regime_switches() -> Result<()>
{
    let all_regimes = [
        SyntheticRegime::Normal,
        SyntheticRegime::TrendingUp,
        SyntheticRegime::TrendingDown,
        SyntheticRegime::Volatile,
        SyntheticRegime::FlashCrash,
        SyntheticRegime::LiquidityGap,
        SyntheticRegime::MeanReverting,
    ];

    for seed in 100u64..200 {
        let clock = Arc::new(SimulatedClock::new(1_700_000_000_000 + seed * 10_000));
        let ex = make_exchange(clock.clone(), seed * 1_000);
        let eth = perp_market("ETH");
        {
            let mut g = ex.write().await;
            g.state.engine.register_market(eth.clone(), None);
            g.set_balance("mm".into(), "USDC".into(), dec!(10_000_000));
            g.set_balance("fuzzer_a".into(), "USDC".into(), dec!(50_000));
            g.set_balance("fuzzer_b".into(), "USDC".into(), dec!(50_000));
        }

        let mut sim = SyntheticMarketGenerator::new(
            seed,
            vec![SyntheticMarketConfig {
                market: eth.clone(),
                initial_price: dec!(3_000),
                tick_size: dec!(0.5),
                lot_size: dec!(0.01),
                base_spread_bps: 6,
                levels_per_side: 4,
                volatility_bps: 35,
                funding_rate_bps: 2,
            }],
            1_000,
        );

        let mut rng = SplitMix64::new(seed ^ 0xA5A5_5A5A);
        let mut engine = ReactiveEngine::new_paper(reactive_mapping(), clock.clone());
        let eth_idx = engine.register_market(venue_key("eth/usdc-perp"))?;

        for step in 0..10 {
            if step % 3 == 0 {
                let r = all_regimes[(rng.next_u64() as usize) % all_regimes.len()];
                sim.set_regime_all(r, 3);
            }
            clock.advance_ms(1_000);
            let ticks = sim.step();
            let mut g = ex.write().await;
            for t in &ticks {
                apply_synthetic_tick(&mut g, t)?;
            }
            if let Some(tb) = read_top_book(&g, &eth) {
                engine.publish_top_book(eth_idx, tb.clone());
                let trader = if rng.next_u64() % 2 == 0 { "fuzzer_a" } else { "fuzzer_b" };
                let side = if rng.next_u64() % 2 == 0 { MockSide::Buy } else { MockSide::Sell };
                let px = if side == MockSide::Buy { tb.top_ask.price } else { tb.top_bid.price };
                let qty = Decimal::new((rng.next_range(20) + 1) as i64, 2);
                let _ = g.execute_order(
                    &eth,
                    PlaceOrder {
                        account: trader.into(),
                        side,
                        order_type: MockOrderType::Limit {
                            price: px,
                            tif: MockTif::Ioc,
                        },
                        quantity: qty,
                        cloid: None,
                    },
                );
            }
            if step == 5 {
                let rate = Decimal::new((rng.next_range(21) as i64) - 10, 4);
                let _ = g.set_funding(eth.clone(), rate);
                g.settle_funding();
            }
            g.check_liquidations()?;
            g.assert_invariants();
            engine.state().assert_invariants();
        }
        engine.shutdown().await;
    }
    Ok(())
}
