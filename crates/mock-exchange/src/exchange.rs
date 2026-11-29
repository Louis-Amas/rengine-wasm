use crate::{
    engine::MatchingEngine,
    types::{
        Account, BookLevel, EngineOrder, EngineTrade, EventReceiver, EventSender, ExchangeEvent,
        FeeSchedule, LatencyConfig, MarginHealth, Market, MarketType, ModifyOrder, Order,
        OrderStatus, OrderType, PlaceOrder, Position, Side, TimeInForce, Trade,
    },
    DEFAULT_ACCOUNT, PUBLIC_TRADE_ACCOUNT,
};
use anyhow::{anyhow, bail, Result};
use chrono::{DateTime, Utc};
use rengine_types::{Clock, PositiveDecimal, SystemClock};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap},
    fs::{self, File},
    io::{BufWriter, Write},
    path::Path,
    sync::Arc,
};
use tokio::sync::{mpsc, RwLock};
use tracing::{error, info, warn};

const BOOK_LEVEL_DEPTH: usize = 10;
const MAX_ACCOUNT_HISTORY: usize = 10_000;
pub(crate) const DEFAULT_PERP_COLLATERAL: &str = "usdc";

fn push_bounded<T>(buf: &mut Vec<T>, item: T, cap: usize) {
    if buf.len() >= cap {
        let drop_count = buf.len() - cap + 1;
        buf.drain(..drop_count);
    }
    buf.push(item);
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderExecutionSummary {
    pub id: u64,
    pub filled_size: Decimal,
    pub average_price: Decimal,
    pub resting: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ExchangeState {
    #[serde(default)]
    pub fees: FeeSchedule,
    pub accounts: HashMap<String, Account>,
    pub orders_to_account: HashMap<u64, String>,
    pub engine: MatchingEngine,
    pub updated_account: BTreeSet<String>,
}

#[derive(Debug)]
pub struct Exchange {
    pub state: ExchangeState,
    pub clock: Arc<dyn Clock>,
    pub events_tx: EventSender,
    pub latency_events_tx: EventSender,
    pub is_initialized: bool,
    pub suppress_book_events: bool,
    pub latency_config: Arc<RwLock<LatencyConfig>>,
}

impl Exchange {
    pub fn new(latency_config: Arc<RwLock<LatencyConfig>>) -> (Self, EventReceiver) {
        Self::new_with_clock(latency_config, SystemClock::shared())
    }

    pub fn new_with_clock(
        latency_config: Arc<RwLock<LatencyConfig>>,
        clock: Arc<dyn Clock>,
    ) -> (Self, EventReceiver) {
        Self::from_engine(MatchingEngine::new_seeded(), latency_config, clock)
    }

    pub fn new_deterministic(
        latency_config: Arc<RwLock<LatencyConfig>>,
        initial_id: u64,
    ) -> (Self, EventReceiver) {
        Self::new_deterministic_with_clock(latency_config, initial_id, SystemClock::shared())
    }

    pub fn new_deterministic_with_clock(
        latency_config: Arc<RwLock<LatencyConfig>>,
        initial_id: u64,
        clock: Arc<dyn Clock>,
    ) -> (Self, EventReceiver) {
        Self::from_engine(MatchingEngine::new_deterministic(initial_id), latency_config, clock)
    }

    pub fn clock(&self) -> Arc<dyn Clock> {
        self.clock.clone()
    }

    fn from_engine(
        engine: MatchingEngine,
        latency_config: Arc<RwLock<LatencyConfig>>,
        clock: Arc<dyn Clock>,
    ) -> (Self, EventReceiver) {
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (latency_events_tx, latency_events_rx) = mpsc::unbounded_channel();

        tokio::spawn(Self::send_with_latency_task(
            latency_config.clone(),
            events_tx.clone(),
            latency_events_rx,
        ));

        let exchange = Self {
            state: ExchangeState {
                engine,
                ..Default::default()
            },
            clock,
            events_tx,
            latency_events_tx,
            is_initialized: false,
            suppress_book_events: false,
            latency_config,
        };

        (exchange, events_rx)
    }

    pub fn load_from_file<P: AsRef<Path>>(
        path: P,
        latency_config: Arc<RwLock<LatencyConfig>>,
    ) -> Result<(Self, EventReceiver)> {
        let file =
            fs::read_to_string(&path).map_err(|err| anyhow!("couldn't read file {err:?}"))?;
        let mut state: ExchangeState =
            serde_json::from_str(&file).map_err(|err| anyhow!("couldn't deserialize {err:?}"))?;
        state.engine.restore_indexes();
        let max_fill_tid = state
            .accounts
            .values()
            .flat_map(|a| a.fills.iter().map(|f| f.tid))
            .max()
            .map_or(0, |id| id.saturating_add(1));
        let max_fill_oid = state
            .accounts
            .values()
            .flat_map(|a| a.fills.iter().map(|f| f.oid))
            .max()
            .map_or(0, |id| id.saturating_add(1));
        state.engine.ensure_min_ids(max_fill_oid, max_fill_tid);
        state
            .orders_to_account
            .retain(|id, _| state.engine.get_market_from_order_id(*id).is_some());
        state.orders_to_account.shrink_to_fit();

        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (latency_events_tx, latency_events_rx) = mpsc::unbounded_channel();

        tokio::spawn(Self::send_with_latency_task(
            latency_config.clone(),
            events_tx.clone(),
            latency_events_rx,
        ));

        info!("loaded exchange state from file");

        Ok((
            Self {
                state,
                clock: SystemClock::shared(),
                events_tx,
                latency_events_tx,
                is_initialized: false,
                suppress_book_events: false,
                latency_config,
            },
            events_rx,
        ))
    }

    pub fn save_to_file<P: AsRef<Path>>(&self, path: P) -> Result<()> {
        let path = path.as_ref();
        let tmp_path = path.with_extension(format!(
            "tmp.{}",
            std::process::id()
        ));
        let file = File::create(&tmp_path)
            .map_err(|err| anyhow!("save to temp file failed {err:?}"))?;
        let mut writer = BufWriter::new(file);

        serde_json::to_writer_pretty(&mut writer, &self.state)
            .map_err(|err| anyhow!("couldn't serialize exchange {err:?}"))?;
        writer
            .flush()
            .map_err(|err| anyhow!("couldn't flush exchange temp file {err:?}"))?;
        let file = writer
            .into_inner()
            .map_err(|err| anyhow!("couldn't finalize exchange temp writer {err:?}"))?;
        file.sync_all()
            .map_err(|err| anyhow!("couldn't sync exchange temp file {err:?}"))?;
        drop(file);

        fs::rename(&tmp_path, path)
            .map_err(|err| anyhow!("couldn't atomically replace exchange file {err:?}"))?;

        Ok(())
    }

    async fn send_with_latency_task(
        latency_config: Arc<RwLock<LatencyConfig>>,
        events_tx: EventSender,
        mut rx: mpsc::UnboundedReceiver<ExchangeEvent>,
    ) {
        while let Some(event) = rx.recv().await {
            latency_config.read().await.wait_ws_latency().await;

            if let Err(err) = events_tx.send(event) {
                error!("couldn't send event {err:?}");
            }
        }
    }

    pub fn send_with_latency(&self, event: ExchangeEvent) {
        if let Err(err) = self.latency_events_tx.send(event) {
            warn!("couldn't send latency event {err}");
        }
    }

    pub fn set_balance(&mut self, account_id: String, token: String, amount: Decimal) {
        if account_id != crate::DEFAULT_ACCOUNT {
            info!("[{account_id}][{token}] set balance to {amount}");
        }
        let account = self.state.accounts.entry(account_id.clone()).or_default();
        *account.balances.entry(token).or_insert(Decimal::ZERO) = amount;
        self.state.updated_account.insert(account_id);

        self.emit_balance_events();
    }

    pub fn get_open_orders_in_market(&self, account_id: &str, market: &Market) -> Vec<EngineOrder> {
        let Some(account) = self.state.accounts.get(account_id) else {
            return Vec::new();
        };
        self.state
            .engine
            .collect_open_orders_clone_for_market(market, &account.open_orders)
    }

    pub fn assert_invariants(&self) {
        for (acct_id, account) in &self.state.accounts {
            assert!(
                account.trades.len() <= MAX_ACCOUNT_HISTORY,
                "account {acct_id} trades exceeded cap: {}",
                account.trades.len()
            );
            assert!(
                account.fills.len() <= MAX_ACCOUNT_HISTORY,
                "account {acct_id} fills exceeded cap: {}",
                account.fills.len()
            );
            for (token, &locked) in &account.used_balances {
                assert!(
                    locked >= Decimal::ZERO,
                    "account {acct_id} negative locked balance on {token}: {locked}"
                );
            }
            for (market, pos) in &account.positions {
                if !pos.size.is_zero() {
                    assert!(
                        pos.entry_price > Decimal::ZERO,
                        "account {acct_id} nonzero position on {market} has non-positive entry_price {}",
                        pos.entry_price
                    );
                }
            }
        }
        for (market, book) in &self.state.engine.markets {
            let best_bid = book.get_top_levels(Side::Buy, 1).first().map(|l| l.0);
            let best_ask = book.get_top_levels(Side::Sell, 1).first().map(|l| l.0);
            if let (Some(bid), Some(ask)) = (best_bid, best_ask) {
                assert!(
                    bid <= ask,
                    "crossed book on {market}: bid {bid} > ask {ask}"
                );
            }
            if let Some(mid) = book.get_mid_price() {
                assert!(mid > Decimal::ZERO, "non-positive mid {mid} on {market}");
            }
        }
        for order in self.state.engine.all_resting_orders() {
            assert!(
                !order.state.is_terminal(),
                "terminal order {} left resting in book",
                order.id
            );
            assert!(
                order.remaining_size() > Decimal::ZERO,
                "non-positive resting order {} remaining size {}",
                order.id,
                order.remaining_size()
            );
        }
    }

    fn emit_balance_events(&mut self) {
        for account_id in &self.state.updated_account {
            if let Some(account) = self.state.accounts.get(account_id) {
                let balances = account.get_balances();

                if !balances.is_empty() && self.is_initialized && account_id != DEFAULT_ACCOUNT {
                    let event = ExchangeEvent::Balances(account_id.clone(), balances);
                    self.send_with_latency(event);
                }
            }
        }
        self.state.updated_account.clear();
    }

    fn fee_rate(&self, is_taker: bool) -> Decimal {
        if is_taker {
            self.state.fees.taker
        } else {
            self.state.fees.maker
        }
    }

    fn reserve_rate(&self) -> Decimal {
        self.state.fees.maker.max(self.state.fees.taker)
    }


    fn validate_request(
        &self,
        market: &Market,
        order: &PlaceOrder,
        replacing: Option<u64>,
    ) -> Result<()> {
        anyhow::ensure!(order.quantity > Decimal::ZERO, "quantity must be positive");
        if let OrderType::Limit { price, .. } = order.order_type {
            anyhow::ensure!(price > Decimal::ZERO, "price must be positive");
        }
        let reduce_only = matches!(
            order.order_type,
            OrderType::ReduceOnlyMarket
                | OrderType::Limit {
                    tif: TimeInForce::ReduceOnly,
                    ..
                }
        );
        let account = self.state.accounts.get(&order.account);
        if reduce_only {
            anyhow::ensure!(
                market.market_type == MarketType::Perp,
                "reduce-only requires perps"
            );
            let size = account
                .and_then(|a| a.positions.get(market))
                .map(|p| p.size)
                .unwrap_or_default();
            anyhow::ensure!(
                (size > Decimal::ZERO && order.side == Side::Sell)
                    || (size < Decimal::ZERO && order.side == Side::Buy),
                "reduce-only would increase exposure"
            );
            anyhow::ensure!(
                order.quantity <= size.abs(),
                "reduce-only would reverse position"
            );
        }
        let book = self
            .state
            .engine
            .get_book_data(market, self.clock.now_utc(), usize::MAX);
        let opposite = if order.side == Side::Buy { 1 } else { 0 };
        let mut remaining = order.quantity;
        let mut cost = Decimal::ZERO;
        if let Some(book) = book {
            for level in &book.levels[opposite] {
                if let OrderType::Limit { price, .. } = order.order_type {
                    if (order.side == Side::Buy && level.price > price)
                        || (order.side == Side::Sell && level.price < price)
                    {
                        break;
                    }
                }
                let size = remaining.min(level.size);
                cost += size * level.price;
                remaining -= size;
                if remaining.is_zero() {
                    break;
                }
            }
        }
        if let OrderType::Limit { price, tif } = order.order_type {
            anyhow::ensure!(
                tif != TimeInForce::PostOnly || remaining == order.quantity,
                "PostOnly order would cross"
            );
            anyhow::ensure!(
                tif != TimeInForce::ReduceOnly || remaining < order.quantity,
                "no executable liquidity for resting reduce-only limit"
            );
            if matches!(tif, TimeInForce::Gtc | TimeInForce::PostOnly) {
                cost = price * order.quantity;
            }
        } else {
            anyhow::ensure!(remaining < order.quantity, "no executable liquidity");
        }
        if market.market_type == MarketType::Spot && order.account != DEFAULT_ACCOUNT {
            let account = account.ok_or_else(|| anyhow!("unfunded account"))?;
            let (token, required) = if order.side == Side::Buy {
                (&market.quote, cost * (Decimal::ONE + self.reserve_rate()))
            } else {
                (&market.base, order.quantity)
            };
            let mut available = account.balances.get(token).copied().unwrap_or_default()
                - account
                    .used_balances
                    .get(token)
                    .copied()
                    .unwrap_or_default();
            if let Some(old) =
                replacing.and_then(|id| self.state.engine.get_order_from_id_and_market(market, id))
            {
                if let OrderType::Limit { price, .. } = old.order_type {
                    if old.side == order.side {
                        available += if old.side == Side::Buy {
                            old.remaining_size() * price * (Decimal::ONE + self.reserve_rate())
                        } else {
                            old.remaining_size()
                        };
                    }
                }
            }
            anyhow::ensure!(available >= required, "insufficient available balance");
        }
        Ok(())
    }


    fn refresh_spot_reservations(&mut self) {
        let rate = self.reserve_rate();
        for account in self.state.accounts.values_mut() {
            account.used_balances.clear();
            for id in &account.open_orders {
                let Some(market) = self.state.engine.get_market_from_order_id(*id) else {
                    continue;
                };
                if market.market_type != MarketType::Spot {
                    continue;
                }
                let Some(order) = self.state.engine.get_order_from_id_and_market(&market, *id)
                else {
                    continue;
                };
                if let OrderType::Limit { price, .. } = order.order_type {
                    let (token, amount) = if order.side == Side::Buy {
                        (
                            market.quote,
                            price * order.remaining_size() * (Decimal::ONE + rate),
                        )
                    } else {
                        (market.base, order.remaining_size())
                    };
                    *account.used_balances.entry(token).or_default() += amount;
                }
            }
        }
    }


    fn pre_trade_check(&mut self, market: &Market, order: &PlaceOrder) -> bool {


        if matches!(
            order.order_type,
            OrderType::ReduceOnlyMarket
                | OrderType::Limit {
                    tif: TimeInForce::ReduceOnly,
                    ..
                }
        ) {
            return true;
        }


        let balance_ok = {
            let account = self
                .state
                .accounts
                .entry(order.account.clone())
                .or_default();

            match (market.market_type, order.side, &order.order_type) {


                (MarketType::Perp, _, _) => {
                    account
                        .balances
                        .get(&market.quote)
                        .copied()
                        .unwrap_or_default()
                        > Decimal::ZERO
                }
                (_, Side::Buy, OrderType::Limit { price, .. }) => {
                    let cost = price * order.quantity;
                    account
                        .balances
                        .get(&market.quote)
                        .copied()
                        .unwrap_or_default()
                        >= cost
                }
                (_, Side::Buy, OrderType::Market | OrderType::ReduceOnlyMarket) => {
                    account
                        .balances
                        .get(&market.quote)
                        .copied()
                        .unwrap_or_default()
                        > Decimal::ZERO
                }
                (MarketType::Spot, Side::Sell, _) => {
                    account
                        .balances
                        .get(&market.base)
                        .copied()
                        .unwrap_or_default()
                        >= order.quantity
                }
            }
        };

        if !balance_ok {
            return false;
        }

        if market.market_type == MarketType::Perp
            && order.account != DEFAULT_ACCOUNT
            && order.account != PUBLIC_TRADE_ACCOUNT
        {
            let risk = self.state.engine.market_risk(market);
            let mid = self.state.engine.get_mid_price(market).unwrap_or_default();
            let account = self.state.accounts.get(&order.account);
            let curr_size = account
                .and_then(|a| a.positions.get(market))
                .map(|p| p.size)
                .unwrap_or_default();
            let delta = if order.side == Side::Buy {
                order.quantity
            } else {
                -order.quantity
            };
            let new_size = curr_size + delta;
            let strictly_reducing = !curr_size.is_zero()
                && (new_size.is_zero()
                    || (curr_size.is_sign_positive() == new_size.is_sign_positive()
                        && new_size.abs() < curr_size.abs()));
            if strictly_reducing {
                return true;
            }

            let mut total_prospective_notional = new_size.abs() * mid;
            let health = if let Some(acc) = account {
                for (pos_market, pos) in &acc.positions {
                    if pos.size.is_zero()
                        || pos_market.market_type != MarketType::Perp
                        || pos_market.quote != market.quote
                        || pos_market == market
                    {
                        continue;
                    }
                    let pos_mid = self
                        .state
                        .engine
                        .get_mid_price(pos_market)
                        .unwrap_or(pos.entry_price);
                    total_prospective_notional += pos.size.abs() * pos_mid;
                }
                acc.margin_health_for_quote(&market.quote, DEFAULT_PERP_COLLATERAL, |pos_market| {
                    self.state
                        .engine
                        .get_mid_price(pos_market)
                        .or_else(|| acc.positions.get(pos_market).map(|p| p.entry_price))
                })
            } else {
                MarginHealth::Flat {
                    cash: Decimal::ZERO,
                }
            };

            let equity = match health {
                MarginHealth::Liquidating { .. } => return false,
                MarginHealth::Solvent { equity, .. } => equity.get(),
                MarginHealth::Flat { cash } => {
                    if cash <= Decimal::ZERO {
                        return false;
                    }
                    cash
                }
            };
            if total_prospective_notional / equity > risk.max_leverage {
                return false;
            }
        }

        true
    }

    pub fn internal_execute_order(
        &mut self,
        market: &Market,
        order: PlaceOrder,
        order_id: Option<u64>,
    ) -> Result<u64> {
        Ok(self
            .internal_execute_order_detailed(market, order, order_id)?
            .id)
    }

    pub fn internal_execute_order_detailed(
        &mut self,
        market: &Market,
        order: PlaceOrder,
        order_id: Option<u64>,
    ) -> Result<OrderExecutionSummary> {
        if order.account != crate::DEFAULT_ACCOUNT {
            info!("execute_order {market} {order:?}");
        }
        self.validate_request(market, &order, order_id)?;
        if !self.pre_trade_check(market, &order) {
            bail!("[{market}][{order:?}] order rejected by pre-trade check");
        }

        self.execute_validated_order(market, order, order_id)
    }

    fn execute_validated_order(
        &mut self,
        market: &Market,
        order: PlaceOrder,
        order_id: Option<u64>,
    ) -> Result<OrderExecutionSummary> {
        let account_id = order.account.clone();

        let before_sequence_number = self.state.engine.sequence_number(market);

        let (order, trades) = self.state.engine.submit_order(
            market,
            order.side,
            order.order_type,
            order.quantity,
            order.cloid,
            order_id,
        )?;
        let id = order.id;
        let filled_size: Decimal = trades.iter().map(|t| t.quantity).sum();
        let average_price = if filled_size > Decimal::ZERO {
            let notional: Decimal = trades.iter().map(|t| t.price * t.quantity).sum();
            notional / filled_size
        } else {
            Decimal::ZERO
        };
        let resting = self
            .state
            .engine
            .get_order_from_id_and_market(market, id)
            .is_some();

        self.state
            .orders_to_account
            .insert(order.id, account_id.clone());

        self.apply_trades(&account_id, order, &trades, market)?;

        let after_sequence_number = self.state.engine.sequence_number(market);

        if before_sequence_number != after_sequence_number {
            let time = self.clock.now_utc();
            let book = self
                .state
                .engine
                .get_book_data(market, time, BOOK_LEVEL_DEPTH)
                .ok_or_else(|| anyhow!("couldn't find book"))?;

            if self.is_initialized && !self.suppress_book_events {
                self.send_with_latency(ExchangeEvent::Book(book));
            }
        }

        if market.market_type == MarketType::Spot {
            self.refresh_spot_reservations();
        }
        self.emit_balance_events();

        if !self.suppress_book_events {
            if let Err(err) = self.check_liquidations() {
                warn!("liquidation sweep failed {err:?}");
            }
        }

        Ok(OrderExecutionSummary {
            id,
            filled_size,
            average_price,
            resting,
        })
    }

    fn force_execute_order(&mut self, market: &Market, order: PlaceOrder) -> Result<u64> {
        let account_id = order.account.clone();

        let before_sequence_number = self.state.engine.sequence_number(market);

        let (order, trades) = self.state.engine.submit_order(
            market,
            order.side,
            order.order_type,
            order.quantity,
            order.cloid,
            None,
        )?;
        let id = order.id;
        self.state
            .orders_to_account
            .insert(order.id, account_id.clone());

        self.apply_trades(&account_id, order, &trades, market)?;

        let after_sequence_number = self.state.engine.sequence_number(market);

        if before_sequence_number != after_sequence_number {
            let time = self.clock.now_utc();
            if let Some(book) = self
                .state
                .engine
                .get_book_data(market, time, BOOK_LEVEL_DEPTH)
            {
                if self.is_initialized && !self.suppress_book_events {
                    self.send_with_latency(ExchangeEvent::Book(book));
                }
            }
        }

        self.emit_balance_events();
        Ok(id)
    }

    pub fn check_liquidations(&mut self) -> Result<()> {
        let mut account_ids: Vec<String> = self
            .state
            .accounts
            .keys()
            .filter(|id| id.as_str() != DEFAULT_ACCOUNT && id.as_str() != PUBLIC_TRADE_ACCOUNT)
            .cloned()
            .collect();
        account_ids.sort();

        let mut candidates: Vec<(String, Market, Decimal, Decimal)> = Vec::new();
        for account_id in account_ids {
            let Some(account) = self.state.accounts.get(&account_id) else {
                continue;
            };
            let mut per_quote: HashMap<String, Vec<(Market, Decimal, Decimal)>> = HashMap::new();
            for (market, position) in &account.positions {
                if position.size.is_zero() || market.market_type != MarketType::Perp {
                    continue;
                }
                let Some(mid) = self.state.engine.get_mid_price(market) else {
                    continue;
                };
                per_quote.entry(market.quote.clone()).or_default().push((
                    market.clone(),
                    position.size,
                    mid,
                ));
            }
            let mut quotes: Vec<String> = per_quote.keys().cloned().collect();
            quotes.sort();
            for quote in quotes {
                let Some(mut positions) = per_quote.remove(&quote) else {
                    continue;
                };
                match account.margin_health_for_quote(
                    &quote,
                    DEFAULT_PERP_COLLATERAL,
                    |market| self.state.engine.get_mid_price(market),
                ) {
                    MarginHealth::Liquidating { .. } => {
                        positions.sort_by(|a, b| a.0.to_string().cmp(&b.0.to_string()));
                        for (market, size, mid) in positions {
                            candidates.push((account_id.clone(), market, size, mid));
                        }
                    }
                    MarginHealth::Flat { .. } | MarginHealth::Solvent { .. } => {}
                }
            }
        }

        if candidates.is_empty() {
            return Ok(());
        }

        for (account_id, market, size, mid) in candidates {
            let opposite = if size.is_sign_positive() {
                Side::Sell
            } else {
                Side::Buy
            };
            let close = PlaceOrder {
                account: account_id.clone(),
                side: opposite,
                order_type: OrderType::Market,
                quantity: size.abs(),
                cloid: None,
            };
            match self.force_execute_order(&market, close) {
                Ok(_) => {
                    self.send_with_latency(ExchangeEvent::Liquidation {
                        account: account_id,
                        market,
                        size,
                        mark_price: mid,
                    });
                }
                Err(err) => {
                    warn!(?err, "couldn't force-close liquidated position");
                }
            }
        }

        Ok(())
    }

    pub fn emit_position_snapshots(&self) {
        if !self.is_initialized {
            return;
        }
        let mut account_ids: Vec<&String> = self
            .state
            .accounts
            .keys()
            .filter(|id| id.as_str() != DEFAULT_ACCOUNT && id.as_str() != PUBLIC_TRADE_ACCOUNT)
            .collect();
        account_ids.sort();

        for account_id in account_ids {
            let Some(account) = self.state.accounts.get(account_id) else {
                continue;
            };
            let mut markets: Vec<&Market> = account.positions.keys().collect();
            markets.sort_by_key(|m| m.to_string());
            for market in markets {
                let position = &account.positions[market];
                if position.size.is_zero() || market.market_type != MarketType::Perp {
                    continue;
                }
                let Some(mark) = self.state.engine.get_mid_price(market) else {
                    continue;
                };
                let wallet_balance = account
                    .balances
                    .get(&market.quote)
                    .copied()
                    .or_else(|| account.balances.get(DEFAULT_PERP_COLLATERAL).copied())
                    .unwrap_or_default();
                let metrics = position.metrics(mark, wallet_balance);
                self.send_with_latency(ExchangeEvent::Positions(account_id.clone(), metrics));
            }
        }
    }

    pub fn execute_order(&mut self, market: &Market, order: PlaceOrder) -> Result<u64> {
        self.internal_execute_order(market, order, None)
    }

    pub fn execute_order_detailed(
        &mut self,
        market: &Market,
        order: PlaceOrder,
    ) -> Result<OrderExecutionSummary> {
        self.internal_execute_order_detailed(market, order, None)
    }

    pub fn modify_order(&mut self, modify: ModifyOrder) -> Result<()> {
        let market = self
            .state
            .engine
            .get_market_from_order_id(modify.order_id)
            .ok_or_else(|| anyhow!("unknown order id"))?;
        anyhow::ensure!(
            self.state.orders_to_account.get(&modify.order_id) == Some(&modify.order.account),
            "order belongs to another account"
        );
        self.validate_request(&market, &modify.order, Some(modify.order_id))?;
        anyhow::ensure!(
            self.pre_trade_check(&market, &modify.order),
            "order rejected by pre-trade check"
        );
        if !self.cancel_order(&modify.order.account, modify.order_id) {
            bail!("couldn't cancel order {modify:?}");
        }


        self.execute_validated_order(&market, modify.order, Some(modify.order_id))?;

        Ok(())
    }

    fn apply_trades(
        &mut self,
        account_id: &str,
        order: EngineOrder,
        trades: &[EngineTrade],
        market: &Market,
    ) -> Result<()> {
        for trade in trades {
            let buyer_id = self
                .state
                .orders_to_account
                .get(&trade.buy_id)
                .ok_or_else(|| anyhow!("missing buyer account"))?
                .clone();
            let seller_id = self
                .state
                .orders_to_account
                .get(&trade.sell_id)
                .ok_or_else(|| anyhow!("missing seller account"))?
                .clone();

            let buyer_is_taker = trade.buy_id == order.id;
            let seller_is_taker = trade.sell_id == order.id;

            if market.market_type == MarketType::Spot {
                self.apply_spot_trade_to_account(&buyer_id, trade, market, true, buyer_is_taker);
                self.apply_spot_trade_to_account(&seller_id, trade, market, false, seller_is_taker);
            } else {
                self.apply_perp_trade_to_account(&buyer_id, trade, market, true, buyer_is_taker);
                self.apply_perp_trade_to_account(&seller_id, trade, market, false, seller_is_taker);
            }
        }
        let incoming_id = order.id;
        self.update_open_orders(account_id, order, market, trades);


        for id in std::iter::once(incoming_id).chain(
            trades
                .iter()
                .flat_map(|trade| [trade.buy_id, trade.sell_id]),
        ) {
            if self.state.engine.get_market_from_order_id(id).is_none() {
                self.state.orders_to_account.remove(&id);
            }
        }
        Ok(())
    }

    fn apply_spot_trade_to_account(
        &mut self,
        account_id: &str,
        trade: &EngineTrade,
        market: &Market,
        is_buy: bool,
        is_taker: bool,
    ) {
        self.state.updated_account.insert(account_id.to_string());

        let order_id = if is_buy { trade.buy_id } else { trade.sell_id };


        let resting_order = self
            .state
            .engine
            .get_order_from_id_and_market(market, order_id);
        let is_finished = resting_order.is_none();

        let fee = trade.price * trade.quantity * self.fee_rate(is_taker);
        let account = self.state.accounts.get_mut(account_id).unwrap();

        let quote_size = trade.price * trade.quantity;

        let (add_token, add_amount, sub_token, sub_amount) = if is_buy {
            (&market.base, trade.quantity, &market.quote, quote_size)
        } else {
            (&market.quote, quote_size, &market.base, trade.quantity)
        };

        *account.balances.entry(add_token.clone()).or_default() += add_amount;
        *account.balances.entry(sub_token.clone()).or_default() -= sub_amount;
        *account.balances.entry(market.quote.clone()).or_default() -= fee;

        if let Some(used) = account.used_balances.get_mut(sub_token) {
            *used = (*used - sub_amount).max(Decimal::ZERO);
        }

        push_bounded(&mut account.trades, trade.clone(), MAX_ACCOUNT_HISTORY);

        let cloid = if is_buy {
            trade.buy_cloid.clone()
        } else {
            trade.sell_cloid.clone()
        };

        if is_finished {
            account.open_orders.remove(&order_id);
        }

        let now = self.clock.now_utc();
        let open_order_event = build_open_order_event(
            order_id,
            cloid,
            is_buy,
            is_taker,
            trade,
            market,
            resting_order.as_ref(),
            now,
        );

        if let Some(open_order) = open_order_event {
            if account_id != DEFAULT_ACCOUNT {
                self.send_with_latency(ExchangeEvent::OpenOrders(
                    account_id.to_string(),
                    open_order,
                ));
            }
        }

        let mut trade_msg = trade.clone().into_trade(market.to_string(), now, is_buy);
        trade_msg.fee = fee;
        trade_msg.fee_token = market.quote.clone();
        push_bounded(
            &mut self.state.accounts.get_mut(account_id).unwrap().fills,
            trade_msg.clone(),
            MAX_ACCOUNT_HISTORY,
        );
        if self.is_initialized && account_id != DEFAULT_ACCOUNT {
            self.send_with_latency(ExchangeEvent::Trades(account_id.to_string(), trade_msg));
        }
    }

    fn apply_perp_trade_to_account(
        &mut self,
        account_id: &str,
        trade: &EngineTrade,
        market: &Market,
        is_buy: bool,
        is_taker: bool,
    ) {
        self.state.updated_account.insert(account_id.to_string());
        let fee = trade.price * trade.quantity * self.fee_rate(is_taker);
        let order_id = if is_buy { trade.buy_id } else { trade.sell_id };
        let resting_order = self
            .state
            .engine
            .get_order_from_id_and_market(market, order_id);
        let is_finished = resting_order.is_none();


        let mm_rate = self.state.engine.market_risk(market).mm_rate;
        let account = self.state.accounts.get_mut(account_id).unwrap();
        let pos = account
            .positions
            .entry(market.clone())
            .or_insert_with(|| Position::with_mm_rate(market.clone(), mm_rate));

        let delta = if is_buy {
            trade.quantity
        } else {
            -trade.quantity
        };
        let old_size = pos.size;
        let new_size = old_size + delta;
        let realized =
            if !old_size.is_zero() && old_size.is_sign_positive() != delta.is_sign_positive() {
                old_size.abs().min(delta.abs())
                    * (trade.price - pos.entry_price)
                    * if old_size > Decimal::ZERO {
                        Decimal::ONE
                    } else {
                        -Decimal::ONE
                    }
            } else {
                Decimal::ZERO
            };

        let same_sign = (old_size.is_sign_positive() && new_size.is_sign_positive())
            || (old_size.is_sign_negative() && new_size.is_sign_negative());
        let is_increase = new_size.abs() > old_size.abs();

        if new_size.is_zero() {
            pos.entry_price = Decimal::ZERO;
        } else if same_sign && is_increase {


            let abs_old = old_size.abs();
            let abs_new = new_size.abs();
            pos.entry_price = (pos.entry_price * abs_old + trade.price * delta.abs()) / abs_new;
        } else if same_sign {


        } else {


            pos.entry_price = trade.price;
        }

        pos.size = new_size;
        *account.balances.entry(market.quote.clone()).or_default() += realized - fee;
        push_bounded(&mut account.trades, trade.clone(), MAX_ACCOUNT_HISTORY);
        let now = self.clock.now_utc();
        let mut trade_msg = trade.clone().into_trade(market.to_string(), now, is_buy);
        trade_msg.fee = fee;
        trade_msg.fee_token = market.quote.clone();
        push_bounded(&mut account.fills, trade_msg.clone(), MAX_ACCOUNT_HISTORY);

        if is_finished {
            account.open_orders.remove(&order_id);
        }

        let cloid = if is_buy {
            trade.buy_cloid.clone()
        } else {
            trade.sell_cloid.clone()
        };
        let open_order_event = build_open_order_event(
            order_id,
            cloid,
            is_buy,
            is_taker,
            trade,
            market,
            resting_order.as_ref(),
            now,
        );

        if account_id != DEFAULT_ACCOUNT {


            let wallet_balance = account
                .balances
                .get(&market.quote)
                .copied()
                .or_else(|| account.balances.get(DEFAULT_PERP_COLLATERAL).copied())
                .unwrap_or_default();
            let mark_price = self.state.engine.get_mid_price(market).unwrap_or_default();
            let position_metrics = pos.metrics(mark_price, wallet_balance);

            self.send_with_latency(ExchangeEvent::Positions(
                account_id.to_string(),
                position_metrics,
            ));

            if let Some(open_order) = open_order_event {
                self.send_with_latency(ExchangeEvent::OpenOrders(
                    account_id.to_string(),
                    open_order,
                ));
            }

            if self.is_initialized {
                self.send_with_latency(ExchangeEvent::Trades(account_id.to_string(), trade_msg));
            }
        }
    }

    fn update_open_orders(
        &mut self,
        account_id: &str,
        mut order: EngineOrder,
        market: &Market,
        trades: &[EngineTrade],
    ) {
        let filled_quantity: Decimal = trades.iter().map(|t| t.quantity).sum();
        if let Ok(filled_pos) = PositiveDecimal::new(filled_quantity) {
            if order.apply_fill(filled_pos).is_err() {
                return;
            }
        }
        let remaining_quantity = order.remaining_size();

        if remaining_quantity <= Decimal::ZERO {
            return;
        }
        if self
            .state
            .engine
            .get_order_from_id_and_market(market, order.id)
            .is_none()
        {
            return;
        }

        let now = self.clock.now_utc();
        let status = order.state.status();
        let user = self.state.accounts.get_mut(account_id).unwrap();
        match (order.side, &order.order_type) {
            (Side::Buy, OrderType::Limit { price, .. }) => {
                let reserve = price * remaining_quantity;

                if market.market_type == MarketType::Spot {
                    *user.used_balances.entry(market.quote.clone()).or_default() += reserve;
                }
                user.open_orders.insert(order.id);

                if let Ok(open_order) = order.into_order(market.to_string(), now, status) {
                    if market.market_type == MarketType::Spot {
                        self.state.updated_account.insert(account_id.to_string());
                    }
                    if self.is_initialized && account_id != DEFAULT_ACCOUNT {
                        self.send_with_latency(ExchangeEvent::OpenOrders(
                            account_id.to_string(),
                            open_order,
                        ));
                    }
                }
            }
            (Side::Sell, OrderType::Limit { .. }) => {
                if market.market_type == MarketType::Spot {
                    self.state.updated_account.insert(account_id.to_string());
                    *user.used_balances.entry(market.base.clone()).or_default() +=
                        remaining_quantity;
                }
                user.open_orders.insert(order.id);
                if let Ok(open_order) = order.into_order(market.to_string(), now, status) {
                    if self.is_initialized && account_id != DEFAULT_ACCOUNT {
                        self.send_with_latency(ExchangeEvent::OpenOrders(
                            account_id.to_string(),
                            open_order,
                        ));
                    }
                }
            }
            _ => {}
        }
    }

    pub fn cancel_order(&mut self, account_id: &str, order_id: u64) -> bool {
        let Some(market) = self.state.engine.get_market_from_order_id(order_id) else {
            return false;
        };

        let Some(account) = self.state.accounts.get_mut(account_id) else {
            return false;
        };

        if !account.open_orders.contains(&order_id) {
            return false;
        }

        let Some(mut order) = self
            .state
            .engine
            .get_order_from_id_and_market(&market, order_id)
        else {
            return false;
        };

        if self.state.engine.cancel_order(&market, order_id) {
            let remaining = order.remaining_size();
            let mut balance_changed = false;
            match order.side {
                Side::Sell => {
                    if market.market_type == MarketType::Spot {
                        let entry = account
                            .used_balances
                            .entry(market.base.clone())
                            .or_default();
                        *entry -= remaining;
                        balance_changed = true;
                    }
                }
                Side::Buy => {
                    if market.market_type == MarketType::Spot {
                        if let OrderType::Limit { price, .. } = order.order_type {
                            let entry = account
                                .used_balances
                                .entry(market.quote.clone())
                                .or_default();
                            *entry -= price * remaining;
                            balance_changed = true;
                        }
                    }
                }
            }

            self.state.orders_to_account.remove(&order_id);
            account.open_orders.remove(&order_id);

            if order.cancel().is_err() {
                return false;
            }
            let now = self.clock.now_utc();
            let status = order.state.status();
            let Ok(open_order) = order.into_order(market.to_string(), now, status) else {
                return false;
            };

            if account_id != DEFAULT_ACCOUNT {
                let event = ExchangeEvent::OpenOrders(account_id.to_string(), open_order);
                self.send_with_latency(event);
            }

            if balance_changed {
                self.state.updated_account.insert(account_id.to_string());
                self.refresh_spot_reservations();
                self.emit_balance_events();
            }

            if !self.suppress_book_events {
                if let Some(book) = self
                    .state
                    .engine
                    .get_book_data(&market, now, BOOK_LEVEL_DEPTH)
                {
                    self.send_with_latency(ExchangeEvent::Book(book));
                }
            }

            true
        } else {
            false
        }
    }

    pub fn cancel_all_orders(&mut self, account: &str, market: Option<Market>) -> bool {
        let Some(acc) = self.state.accounts.get_mut(account) else {
            return false;
        };

        let open_orders: Vec<u64> = acc.open_orders.iter().copied().collect();

        let mut canceled_something = false;
        for order_id in open_orders {
            match &market {
                Some(market_name) => {
                    if self
                        .state
                        .engine
                        .get_order_from_id_and_market(market_name, order_id)
                        .is_some()
                        && self.cancel_order(account, order_id)
                    {
                        canceled_something = true;
                    }
                }
                None => {
                    if self.cancel_order(account, order_id) {
                        canceled_something = true;
                    }
                }
            };
        }

        canceled_something
    }

    pub fn set_funding(&mut self, market: Market, funding: Decimal) -> Result<()> {
        if market.market_type != MarketType::Perp {
            bail!("to set funding market should be perp {market:?}");
        }

        self.state.engine.set_funding_rate(&market, funding);
        self.send_with_latency(ExchangeEvent::FundingRate(market, funding));

        Ok(())
    }

    pub fn settle_funding(&mut self) {
        let mut account_ids: Vec<String> = self
            .state
            .accounts
            .keys()
            .filter(|id| id.as_str() != DEFAULT_ACCOUNT && id.as_str() != PUBLIC_TRADE_ACCOUNT)
            .cloned()
            .collect();
        account_ids.sort();

        for account_id in account_ids {
            let mut payments: Vec<(Market, Decimal, Decimal)> = Vec::new();
            if let Some(account) = self.state.accounts.get(&account_id) {
                let mut markets: Vec<Market> = account.positions.keys().cloned().collect();
                markets.sort_by_key(|m| m.to_string());
                for market in markets {
                    if market.market_type != MarketType::Perp {
                        continue;
                    }
                    let pos = &account.positions[&market];
                    if pos.size.is_zero() {
                        continue;
                    }
                    let Some(rate) = self.state.engine.funding_rate(&market) else {
                        continue;
                    };
                    if rate.is_zero() {
                        continue;
                    }
                    let Some(mark) = self.state.engine.get_mid_price(&market) else {
                        continue;
                    };
                    let payment = -pos.size * mark * rate;
                    payments.push((market, mark, payment));
                }
            }
            if payments.is_empty() {
                continue;
            }
            self.state.updated_account.insert(account_id.clone());
            for (market, mark, payment) in payments {
                let metrics = {
                    let Some(account) = self.state.accounts.get_mut(&account_id) else {
                        continue;
                    };
                    *account.balances.entry(market.quote.clone()).or_default() += payment;
                    let wallet = account
                        .balances
                        .get(&market.quote)
                        .copied()
                        .or_else(|| account.balances.get(DEFAULT_PERP_COLLATERAL).copied())
                        .unwrap_or_default();
                    account
                        .positions
                        .get(&market)
                        .map(|p| p.metrics(mark, wallet))
                };
                if let Some(metrics) = metrics {
                    if self.is_initialized {
                        self.send_with_latency(ExchangeEvent::Positions(
                            account_id.clone(),
                            metrics,
                        ));
                    }
                }
            }
        }
        self.emit_balance_events();
        if let Err(err) = self.check_liquidations() {
            warn!("post-funding liquidation sweep failed {err:?}");
        }
    }


    pub fn publish_public_trade(
        &self,
        market: &Market,
        side: Side,
        price: Decimal,
        size: Decimal,
        time: chrono::DateTime<chrono::Utc>,
        trade_id: u64,
    ) {
        let trade = Trade {
            coin: market.to_string(),
            side,
            price,
            size,
            time,
            oid: trade_id,
            cloid: None,
            fee: Decimal::ZERO,
            fee_token: "usd".to_string(),
            tid: trade_id,
        };
        self.send_with_latency(ExchangeEvent::Trades(
            PUBLIC_TRADE_ACCOUNT.to_string(),
            trade,
        ));
    }


    fn top_up_replay_balances(&mut self, market: &Market) {
        let half = Decimal::MAX / Decimal::TWO;
        self.set_balance(DEFAULT_ACCOUNT.to_string(), market.base.clone(), half);
        self.set_balance(DEFAULT_ACCOUNT.to_string(), market.quote.clone(), half);
    }


    fn clear_replay_orders(&mut self, market: &Market) {
        let open: Vec<u64> = self
            .state
            .accounts
            .get(DEFAULT_ACCOUNT)
            .map(|account| {
                self.state
                    .engine
                    .collect_open_orders_clone_for_market(market, &account.open_orders)
                    .into_iter()
                    .map(|order| order.id)
                    .collect()
            })
            .unwrap_or_default();

        for order_id in open {
            self.cancel_order(DEFAULT_ACCOUNT, order_id);
        }
    }


    pub fn resync_live_market(
        &mut self,
        market: &Market,
        bids: &[BookLevel],
        asks: &[BookLevel],
    ) -> Result<()> {
        self.with_suppressed_book_events(market, |exchange| {
            exchange.top_up_replay_balances(market);
            exchange.clear_replay_orders(market);

            for bid in bids {
                if bid.price.is_zero() || bid.size.is_zero() {
                    continue;
                }
                let order = PlaceOrder {
                    account: DEFAULT_ACCOUNT.to_string(),
                    side: Side::Buy,
                    order_type: OrderType::Limit {
                        price: bid.price,
                        tif: TimeInForce::Gtc,
                    },
                    quantity: bid.size,
                    cloid: None,
                };
                exchange.execute_order(market, order)?;
            }

            for ask in asks {
                if ask.price.is_zero() || ask.size.is_zero() {
                    continue;
                }
                let order = PlaceOrder {
                    account: DEFAULT_ACCOUNT.to_string(),
                    side: Side::Sell,
                    order_type: OrderType::Limit {
                        price: ask.price,
                        tif: TimeInForce::Gtc,
                    },
                    quantity: ask.size,
                    cloid: None,
                };
                exchange.execute_order(market, order)?;
            }

            Ok(())
        })
    }


    pub fn replay_depth(
        &mut self,
        market: &Market,
        side: Side,
        price: Decimal,
        size: Decimal,
    ) -> Result<()> {
        self.with_suppressed_book_events(market, |exchange| {
            let reversed_side = side.reverse();

            let same_book_liquidity = exchange
                .state
                .engine
                .available_liquidity_until_price(market, side, price);
            let other_book_liquidity =
                exchange
                    .state
                    .engine
                    .available_liquidity_until_price(market, reversed_side, price);

            exchange.top_up_replay_balances(market);

            let mut orders: Vec<PlaceOrder> = Vec::new();

            if let Some(other_book_qty) = other_book_liquidity {
                if other_book_qty > Decimal::ZERO {
                    orders.push(PlaceOrder {
                        side,
                        account: DEFAULT_ACCOUNT.to_string(),
                        order_type: OrderType::Market,
                        quantity: other_book_qty,
                        cloid: None,
                    });
                }
            }

            if let Some(same_book_qty) = same_book_liquidity {
                if same_book_qty > Decimal::ZERO {
                    orders.push(PlaceOrder {
                        side: reversed_side,
                        account: DEFAULT_ACCOUNT.to_string(),
                        order_type: OrderType::Market,
                        quantity: same_book_qty,
                        cloid: None,
                    });
                }
            }

            if !price.is_zero() && !size.is_zero() {
                orders.push(PlaceOrder {
                    side,
                    account: DEFAULT_ACCOUNT.to_string(),
                    order_type: OrderType::Limit {
                        price,
                        tif: TimeInForce::Gtc,
                    },
                    quantity: size,
                    cloid: None,
                });
            }

            for order in orders {
                exchange.execute_order(market, order)?;
            }

            Ok(())
        })
    }


    fn with_suppressed_book_events<F>(&mut self, market: &Market, op: F) -> Result<()>
    where
        F: FnOnce(&mut Self) -> Result<()>,
    {
        let before_sequence_number = self.state.engine.sequence_number(market);
        let previous_suppressed = self.suppress_book_events;
        self.suppress_book_events = true;

        let result = op(self);

        self.suppress_book_events = previous_suppressed;

        result?;

        let after_sequence_number = self.state.engine.sequence_number(market);
        if before_sequence_number != after_sequence_number
            && self.is_initialized
            && !self.suppress_book_events
        {
            let time = self.clock.now_utc();
            if let Some(book) = self
                .state
                .engine
                .get_book_data(market, time, BOOK_LEVEL_DEPTH)
            {
                self.send_with_latency(ExchangeEvent::Book(book));
            }
        }

        if !self.suppress_book_events {
            if let Err(err) = self.check_liquidations() {
                warn!("post-replay liquidation sweep failed {err:?}");
            }
        }

        Ok(())
    }
}


fn build_open_order_event(
    order_id: u64,
    cloid: Option<String>,
    is_buy: bool,
    is_taker: bool,
    trade: &EngineTrade,
    market: &Market,
    resting_order: Option<&EngineOrder>,
    now: DateTime<Utc>,
) -> Option<Order> {
    let side = if is_buy { Side::Buy } else { Side::Sell };
    match resting_order {
        None => Some(Order {
            cloid,
            oid: order_id,
            size: Decimal::ZERO,
            original_size: trade.quantity,
            tif: TimeInForce::PostOnly,
            coin: market.to_string(),
            side,
            price: trade.price,
            timestamp: now,
            status: OrderStatus::Filled,
        }),
        Some(eo) if !is_taker => {
            let OrderType::Limit { price, tif } = eo.order_type else {
                return None;
            };
            Some(Order {
                cloid,
                oid: order_id,
                size: eo.remaining_size(),
                original_size: eo.original_size(),
                tif,
                coin: market.to_string(),
                side,
                price,
                timestamp: now,
                status: OrderStatus::Updated,
            })
        }
        Some(_) => None,
    }
}
