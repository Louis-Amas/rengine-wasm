use crate::{
    engine::MatchingEngine,
    types::{
        Account, BookLevel, EngineOrder, EngineTrade, EventReceiver, EventSender, ExchangeEvent,
        FeeSchedule, LatencyConfig, Market, MarketType, ModifyOrder, Order, OrderStatus, OrderType,
        PlaceOrder, Position, Side, TimeInForce, Trade,
    },
    DEFAULT_ACCOUNT, PUBLIC_TRADE_ACCOUNT,
};
use anyhow::{anyhow, bail, Result};
use chrono::Utc;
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
    pub events_tx: EventSender,
    pub latency_events_tx: EventSender,
    pub is_initialized: bool,
    pub suppress_book_events: bool,
    pub latency_config: Arc<RwLock<LatencyConfig>>,
}

impl Exchange {
    pub fn new(latency_config: Arc<RwLock<LatencyConfig>>) -> (Self, EventReceiver) {
        Self::from_engine(MatchingEngine::new_seeded(), latency_config)
    }

    pub fn new_deterministic(
        latency_config: Arc<RwLock<LatencyConfig>>,
        initial_id: u64,
    ) -> (Self, EventReceiver) {
        Self::from_engine(MatchingEngine::new_deterministic(initial_id), latency_config)
    }

    fn from_engine(
        engine: MatchingEngine,
        latency_config: Arc<RwLock<LatencyConfig>>,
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

    /// Validate without touching the book, including before a cancel/replace.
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
            .get_book_data(market, Utc::now(), usize::MAX);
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
                "no executable liquidity for reduce-only limit"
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
                            old.size * price * (Decimal::ONE + self.reserve_rate())
                        } else {
                            old.size
                        };
                    }
                }
            }
            anyhow::ensure!(available >= required, "insufficient available balance");
        }
        Ok(())
    }

    /// Recompute reservations from remaining orders; a taker fill must never
    /// release collateral locked by another order from the same account.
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
                        (market.quote, price * order.size * (Decimal::ONE + rate))
                    } else {
                        (market.base, order.size)
                    };
                    *account.used_balances.entry(token).or_default() += amount;
                }
            }
        }
    }

    /// Combined balance + max-leverage gate, replacing the older
    /// `has_enough_balance`. Two gates:
    ///
    /// 1. Quote-collateral availability — perps and spot buys need quote to
    ///    cover notional; spot sells need base.
    /// 2. Max-leverage cap — for perp orders from non-`DEFAULT_ACCOUNT`
    ///    accounts (and outside an in-flight liquidation sweep), the
    ///    projected `notional / equity` must stay under
    ///    `MarketRisk::max_leverage`.
    fn pre_trade_check(&mut self, market: &Market, order: &PlaceOrder) -> bool {
        // validate_request has already proved this only reduces an existing
        // position. Closing a leveraged position does not require depositing
        // the full closing notional again.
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
        // The balance gate writes through `or_default`, so the account row
        // exists when we read it again for the leverage check below.
        let balance_ok = {
            let account = self
                .state
                .accounts
                .entry(order.account.clone())
                .or_default();

            match (market.market_type, order.side, &order.order_type) {
                // Perps are margined: the leverage gate below sizes them, as
                // for market orders, instead of requiring the full notional.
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

            let wallet_balance = account
                .and_then(|a| {
                    a.balances
                        .get(&market.quote)
                        .copied()
                        .or_else(|| a.balances.get(DEFAULT_PERP_COLLATERAL).copied())
                })
                .unwrap_or_default();

            let mut total_upnl = Decimal::ZERO;
            let mut total_prospective_notional = new_size.abs() * mid;
            if let Some(acc) = account {
                for (pos_market, pos) in &acc.positions {
                    if pos.size.is_zero()
                        || pos_market.market_type != MarketType::Perp
                        || pos_market.quote != market.quote
                    {
                        continue;
                    }
                    let pos_mid = self
                        .state
                        .engine
                        .get_mid_price(pos_market)
                        .unwrap_or(pos.entry_price);
                    total_upnl += pos.size * (pos_mid - pos.entry_price);
                    if pos_market != market {
                        total_prospective_notional += pos.size.abs() * pos_mid;
                    }
                }
            }

            let equity = wallet_balance + total_upnl;
            if equity <= Decimal::ZERO || total_prospective_notional / equity > risk.max_leverage {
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
            let time = Utc::now();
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
            let time = Utc::now();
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
            let mut per_quote: HashMap<String, Vec<(Market, Decimal, Decimal, Decimal, Decimal)>> =
                HashMap::new();
            for (market, position) in &account.positions {
                if position.size.is_zero() || market.market_type != MarketType::Perp {
                    continue;
                }
                let Some(mid) = self.state.engine.get_mid_price(market) else {
                    continue;
                };
                let upnl = position.size * (mid - position.entry_price);
                let mm = position.mm_rate * position.size.abs() * mid;
                per_quote.entry(market.quote.clone()).or_default().push((
                    market.clone(),
                    position.size,
                    mid,
                    upnl,
                    mm,
                ));
            }
            let mut quotes: Vec<String> = per_quote.keys().cloned().collect();
            quotes.sort();
            for quote in quotes {
                let Some(mut positions) = per_quote.remove(&quote) else {
                    continue;
                };
                let wallet_balance = account
                    .balances
                    .get(&quote)
                    .copied()
                    .or_else(|| account.balances.get(DEFAULT_PERP_COLLATERAL).copied())
                    .unwrap_or_default();
                let total_upnl: Decimal = positions.iter().map(|(_, _, _, upnl, _)| *upnl).sum();
                let total_mm: Decimal = positions.iter().map(|(_, _, _, _, mm)| *mm).sum();
                let equity = wallet_balance + total_upnl;
                if equity <= total_mm {
                    positions.sort_by(|a, b| a.0.to_string().cmp(&b.0.to_string()));
                    for (market, size, mid, _, _) in positions {
                        candidates.push((account_id.clone(), market, size, mid));
                    }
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

        // The exchange write lock covers validation, cancellation and insertion.
        // Do not re-run risk checks after removing the old order: that can move
        // the mid and turn a rejected replacement into a destructive cancel.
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
        // Ownership is needed for every fill in this batch, but not after a
        // terminal fill. Account fill history remains the historical record.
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
        // After `process_order` reconciliation, the order is in `order_map` iff it still
        // has remaining size. `None` means it was fully filled.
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

        let open_order_event = build_open_order_event(
            order_id,
            cloid,
            is_buy,
            is_taker,
            trade,
            market,
            resting_order.as_ref(),
        );

        if let Some(open_order) = open_order_event {
            if account_id != DEFAULT_ACCOUNT {
                self.send_with_latency(ExchangeEvent::OpenOrders(
                    account_id.to_string(),
                    open_order,
                ));
            }
        }

        let mut trade_msg = trade
            .clone()
            .into_trade(market.to_string(), Utc::now(), is_buy);
        trade_msg.fee = fee;
        trade_msg.fee_token = market.quote.clone();
        self.state
            .accounts
            .get_mut(account_id)
            .unwrap()
            .fills
            .push(trade_msg.clone());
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

        // mm_rate sourced from the per-market `MarketRisk` registry. We pull
        // it out before borrowing the account mutably so we don't clash with
        // the `state.engine` borrow on the line below.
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
            // Adding to an existing position on the same side: weighted-
            // average entry. Only the *added* notional contributes — the
            // existing entry stays anchored on its share of the position.
            let abs_old = old_size.abs();
            let abs_new = new_size.abs();
            pos.entry_price = (pos.entry_price * abs_old + trade.price * delta.abs()) / abs_new;
        } else if same_sign {
            // Same-sign reduction (partial close): entry price is unchanged.
            // The closed slice realises PnL at `trade.price`; the rest of the
            // position keeps its original cost basis.
        } else {
            // Direction flip: the residual position is entirely on the new
            // side at the fill price.
            pos.entry_price = trade.price;
        }

        pos.size = new_size;
        *account.balances.entry(market.quote.clone()).or_default() += realized - fee;
        push_bounded(&mut account.trades, trade.clone(), MAX_ACCOUNT_HISTORY);
        let mut trade_msg = trade
            .clone()
            .into_trade(market.to_string(), Utc::now(), is_buy);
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
        );

        if account_id != DEFAULT_ACCOUNT {
            // `DEFAULT_ACCOUNT` holds `Decimal::MAX / 2` collateral to back the
            // replay book; feeding that into `Position::metrics` blows up the
            // liquidation-price division when `pos.size` is small. The metrics
            // are only used for the Positions event, so compute them here.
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
        let remaining_quantity = order.size - filled_quantity;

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

        // The taker's order now rests on the book at `remaining_quantity`; downstream
        // consumers need that size, not the pre-trade original.
        order.size = remaining_quantity;

        let user = self.state.accounts.get_mut(account_id).unwrap();
        match (order.side, &order.order_type) {
            (Side::Buy, OrderType::Limit { price, .. }) => {
                let reserve = price * remaining_quantity;

                if market.market_type == MarketType::Spot {
                    *user.used_balances.entry(market.quote.clone()).or_default() += reserve;
                }
                user.open_orders.insert(order.id);

                if let Ok(open_order) =
                    order.into_order(market.to_string(), Utc::now(), OrderStatus::New)
                {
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
                if let Ok(open_order) =
                    order.into_order(market.to_string(), Utc::now(), OrderStatus::New)
                {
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

        let Some(order) = self
            .state
            .engine
            .get_order_from_id_and_market(&market, order_id)
        else {
            return false;
        };

        if self.state.engine.cancel_order(&market, order_id) {
            let mut balance_changed = false;
            match order.side {
                Side::Sell => {
                    if market.market_type == MarketType::Spot {
                        let entry = account
                            .used_balances
                            .entry(market.base.clone())
                            .or_default();
                        *entry -= order.size;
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
                            *entry -= price * order.size;
                            balance_changed = true;
                        }
                    }
                }
            }

            self.state.orders_to_account.remove(&order_id);
            account.open_orders.remove(&order_id);

            let Ok(open_order) =
                order.into_order(market.to_string(), Utc::now(), OrderStatus::Cancelled)
            else {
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
                let time = Utc::now();
                if let Some(book) = self
                    .state
                    .engine
                    .get_book_data(&market, time, BOOK_LEVEL_DEPTH)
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

    /// Broadcast a public-tape trade for `market` to any WS subscribers of
    /// the `PUBLIC_TRADE_ACCOUNT` sentinel. Used by the live-replay path to
    /// mirror an upstream venue's public trade stream into the mock so
    /// downstream readers (and transformers) can observe trade flow.
    ///
    /// The trade is *not* attributed to any real account — no balance or
    /// position deltas are applied. `trade_id` is used as both `tid` and
    /// `oid`; `cloid` is `None`; fees are zero.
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

    /// Ensure `DEFAULT_ACCOUNT` has effectively-unbounded reserves of both
    /// sides of `market` so it can post resting liquidity on behalf of a
    /// replay feed without ever tripping the balance checks.
    fn top_up_replay_balances(&mut self, market: &Market) {
        let half = Decimal::MAX / Decimal::TWO;
        self.set_balance(DEFAULT_ACCOUNT.to_string(), market.base.clone(), half);
        self.set_balance(DEFAULT_ACCOUNT.to_string(), market.quote.clone(), half);
    }

    /// Cancel every resting order owned by `DEFAULT_ACCOUNT` in `market` —
    /// the replay-account sweep that precedes a snapshot refresh.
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

    /// Resync a market's book to match a snapshot of bids and asks, posted
    /// by `DEFAULT_ACCOUNT`. Any existing replay-account liquidity in the
    /// market is cancelled first so repeated snapshots don't stack.
    ///
    /// The clear-then-repopulate sequence happens under a book-event
    /// suppression guard so subscribers never observe the transient empty
    /// book — only a single consolidated Book event is emitted at the end.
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

    /// Apply a single live depth delta: replace the level at `(side, price)`
    /// with `size` units. The implementation mirrors the approach used by the
    /// npz replay in `anera/venue`: it first sweeps any liquidity that would
    /// cross the new level on the opposite side, then wipes same-side
    /// liquidity at-or-inside-of the target price, and finally posts the new
    /// resting order. `size == 0` is a pure removal and skips the final post.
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

    /// Run `op` with `suppress_book_events` set, then emit a single Book
    /// event reflecting the final state of `market` iff the book actually
    /// changed (tracked via the engine sequence number). Restores the prior
    /// suppression flag so nested calls compose correctly.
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
            let time = Utc::now();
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

/// Build the `OpenOrders` event for an account whose order participated in `trade`.
///
/// Returns:
/// - `Filled` with size 0 when the order is fully consumed (no longer in the book).
/// - `Updated` with the remaining size when a **maker** order still has size left.
/// - `None` for a taker with remaining size: `update_open_orders` emits the
///   post-trade `New` event for that case.
fn build_open_order_event(
    order_id: u64,
    cloid: Option<String>,
    is_buy: bool,
    is_taker: bool,
    trade: &EngineTrade,
    market: &Market,
    resting_order: Option<&EngineOrder>,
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
            timestamp: Utc::now(),
            status: OrderStatus::Filled,
        }),
        Some(eo) if !is_taker => {
            let OrderType::Limit { price, tif } = eo.order_type else {
                return None;
            };
            Some(Order {
                cloid,
                oid: order_id,
                size: eo.size,
                original_size: eo.original_size,
                tif,
                coin: market.to_string(),
                side,
                price,
                timestamp: Utc::now(),
                status: OrderStatus::Updated,
            })
        }
        Some(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        types::{OrderType, Side, TimeInForce},
        DEFAULT_ACCOUNT,
    };
    use rust_decimal_macros::dec;

    #[tokio::test]
    async fn test_cancel_order_removes_open_order() {
        let (mut exchange, _rx) = Exchange::new(Default::default());
        let market: Market = "btc/usd-spot".parse().unwrap();
        exchange.is_initialized = true;

        exchange.set_balance("user1".into(), "btc".into(), dec!(1));

        let place_order = PlaceOrder {
            account: "user1".to_string(),
            side: Side::Sell,
            order_type: OrderType::Limit {
                price: dec!(25000),
                tif: TimeInForce::Gtc,
            },
            quantity: dec!(1),
            cloid: None,
        };
        exchange.execute_order(&market, place_order).unwrap();

        let order_id = *exchange
            .state
            .accounts
            .get("user1")
            .unwrap()
            .open_orders
            .iter()
            .next()
            .unwrap();
        assert!(exchange.cancel_order("user1", order_id));

        assert_eq!(
            exchange
                .state
                .accounts
                .get("user1")
                .unwrap()
                .open_orders
                .len(),
            0
        );
        assert!(!exchange.state.orders_to_account.contains_key(&order_id));
    }

    #[tokio::test]
    async fn test_market_order_executes() {
        let (mut exchange, _rx) = Exchange::new(Default::default());
        exchange.is_initialized = true;
        exchange.set_balance("user1".to_string(), "usd".to_string(), dec!(50000));
        exchange.set_balance("user2".to_string(), "btc".to_string(), dec!(1));

        let market: Market = "btc/usd-spot".parse().unwrap();
        exchange
            .execute_order(
                &market,
                PlaceOrder {
                    account: "user2".to_string(),
                    side: Side::Sell,
                    order_type: OrderType::Limit {
                        price: dec!(25000),
                        tif: TimeInForce::Gtc,
                    },
                    quantity: dec!(1),
                    cloid: None,
                },
            )
            .unwrap();
        exchange
            .execute_order(
                &market,
                PlaceOrder {
                    account: "user1".to_string(),
                    side: Side::Buy,
                    order_type: OrderType::Market,
                    quantity: dec!(1),
                    cloid: None,
                },
            )
            .unwrap();

        let buyer = exchange.state.accounts.get("user1").unwrap();
        let seller = exchange.state.accounts.get("user2").unwrap();

        assert_eq!(buyer.balances.get("btc").unwrap(), &dec!(1));
        assert_eq!(buyer.balances.get("usd").unwrap(), &dec!(25000));
        assert_eq!(seller.balances.get("btc").unwrap(), &dec!(0));
        assert_eq!(seller.balances.get("usd").unwrap(), &dec!(25000));
    }

    #[tokio::test]
    async fn test_perp_position_long() {
        let (mut exchange, _rx) = Exchange::new(Default::default());
        let market: Market = "eth/usdc-perp".parse().unwrap();

        exchange.set_balance(
            DEFAULT_ACCOUNT.to_string(),
            "usdc".into(),
            Decimal::MAX / Decimal::TWO,
        );
        exchange
            .execute_order(
                &market,
                PlaceOrder {
                    account: DEFAULT_ACCOUNT.to_string(),
                    side: Side::Sell,
                    order_type: OrderType::Limit {
                        price: dec!(3001),
                        tif: TimeInForce::PostOnly,
                    },
                    quantity: dec!(1000),
                    cloid: None,
                },
            )
            .unwrap();
        exchange
            .execute_order(
                &market,
                PlaceOrder {
                    account: DEFAULT_ACCOUNT.to_string(),
                    side: Side::Buy,
                    order_type: OrderType::Limit {
                        price: dec!(2999),
                        tif: TimeInForce::PostOnly,
                    },
                    quantity: dec!(1000),
                    cloid: None,
                },
            )
            .unwrap();

        exchange.set_balance("user1".to_string(), "usdc".into(), dec!(30000));
        exchange
            .execute_order(
                &market,
                PlaceOrder {
                    account: "user1".to_string(),
                    side: Side::Buy,
                    order_type: OrderType::Market,
                    quantity: dec!(100),
                    cloid: None,
                },
            )
            .unwrap();

        let account = exchange.state.accounts.get("user1").unwrap();
        let position = account.positions.get(&market).unwrap();

        assert_eq!(position.size, dec!(100));
        assert_eq!(position.entry_price, dec!(3001));
    }

    #[tokio::test]
    async fn perp_limit_entries_are_margined_by_leverage_not_full_notional() {
        let (mut exchange, _rx) = Exchange::new(Default::default());
        let market: Market = "eth/usdc-perp".parse().unwrap();
        exchange.set_balance(
            DEFAULT_ACCOUNT.to_string(),
            "usdc".into(),
            Decimal::MAX / Decimal::TWO,
        );
        for (side, price) in [(Side::Buy, dec!(2999)), (Side::Sell, dec!(3001))] {
            exchange
                .execute_order(
                    &market,
                    PlaceOrder {
                        account: DEFAULT_ACCOUNT.to_string(),
                        side,
                        order_type: OrderType::Limit {
                            price,
                            tif: TimeInForce::PostOnly,
                        },
                        quantity: dec!(1000),
                        cloid: None,
                    },
                )
                .unwrap();
        }
        exchange.set_balance("user1".to_string(), "usdc".into(), dec!(10000));
        let sell = |quantity| PlaceOrder {
            account: "user1".to_string(),
            side: Side::Sell,
            order_type: OrderType::Limit {
                price: dec!(2999),
                tif: TimeInForce::Gtc,
            },
            quantity,
            cloid: None,
        };
        // ~1.5x equity: more than the cash balance, well inside 20x.
        exchange.execute_order(&market, sell(dec!(5))).unwrap();
        let position = &exchange.state.accounts["user1"].positions[&market];
        assert_eq!(position.size, dec!(-5));
        // Beyond the market's leverage cap is still rejected.
        assert!(exchange.execute_order(&market, sell(dec!(70))).is_err());
    }
}
