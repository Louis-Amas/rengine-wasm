use crate::{
    types::{
        BookData, BookLevel, EngineOrder, EngineTrade, Market, MarketRisk, Order, OrderType, Side,
        TimeInForce,
    },
    utils::serde_atomic_u64,
};
use anyhow::{anyhow, bail, Result};
use chrono::{DateTime, Utc};
use rengine_types::PositiveDecimal;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{SystemTime, UNIX_EPOCH},
};
use tracing::debug;

#[derive(Debug, Default, Deserialize, Serialize)]
pub struct MatchingEngine {
    pub markets: HashMap<Market, MarketBook>,


    #[serde(default)]
    pub market_risk: HashMap<Market, MarketRisk>,
    orders_to_market: HashMap<u64, Market>,
    next_order_id: u64,
    #[serde(with = "serde_atomic_u64")]
    next_trade_id: Arc<AtomicU64>,
}

impl MatchingEngine {
    pub fn new_seeded() -> Self {
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        Self::new_deterministic(seed)
    }

    pub fn new_deterministic(initial_id: u64) -> Self {
        Self {
            next_order_id: initial_id,
            next_trade_id: Arc::new(AtomicU64::new(initial_id)),
            ..Default::default()
        }
    }

    pub fn print_book(&self, market: &Market, n: usize) {
        match self.markets.get(market) {
            Some(book) => {
                debug!("Order book for market \"{market}\" (top {n} levels):");
                book.print_book(n);
            }
            None => {
                debug!("Market \"{market}\" not found");
            }
        }
    }


    pub fn register_market(&mut self, market: Market, risk: Option<MarketRisk>) {
        self.markets
            .entry(market.clone())
            .or_insert_with(|| MarketBook::new(self.next_trade_id.clone()));
        if let Some(r) = risk {
            self.market_risk.insert(market, r);
        }
    }


    pub fn market_risk(&self, market: &Market) -> MarketRisk {
        self.market_risk.get(market).cloned().unwrap_or_default()
    }

    pub fn sequence_number(&mut self, market: &Market) -> u64 {
        self.markets
            .entry(market.clone())
            .or_insert_with(|| MarketBook::new(self.next_trade_id.clone()))
            .sequence_number
    }

    pub fn get_order_from_id_and_market(&self, market: &Market, id: u64) -> Option<EngineOrder> {
        let market = self.markets.get(market)?;
        market.order_map.get(&id).cloned()
    }

    pub fn get_market_from_order_id(&self, order_id: u64) -> Option<Market> {
        self.orders_to_market.get(&order_id).cloned()
    }

    pub(crate) fn restore_indexes(&mut self) {
        self.orders_to_market = self
            .markets
            .iter()
            .flat_map(|(market, book)| book.order_map.keys().map(move |id| (*id, market.clone())))
            .collect();
        let max_order_id = self
            .orders_to_market
            .keys()
            .copied()
            .max()
            .map_or(0, |id| id.saturating_add(1));
        self.next_order_id = self.next_order_id.max(max_order_id);
        let next = self
            .markets
            .values()
            .map(|book| book.next_trade_id.load(Ordering::SeqCst))
            .chain(std::iter::once(self.next_trade_id.load(Ordering::SeqCst)))
            .max()
            .unwrap();
        self.next_trade_id.store(next, Ordering::SeqCst);
        for book in self.markets.values_mut() {
            book.next_trade_id = self.next_trade_id.clone();
            book.update_last_mid();
        }
    }

    pub(crate) fn ensure_min_ids(&mut self, min_order_id: u64, min_trade_id: u64) {
        self.next_order_id = self.next_order_id.max(min_order_id);
        let next = self.next_trade_id.load(Ordering::SeqCst).max(min_trade_id);
        self.next_trade_id.store(next, Ordering::SeqCst);
    }

    pub fn get_book_data(
        &self,
        market: &Market,
        time: DateTime<Utc>,
        depth: usize,
    ) -> Option<BookData> {
        let book = self.markets.get(market)?;

        let to_levels = |levels: Vec<(Decimal, Decimal)>| {
            levels
                .into_iter()
                .map(|(price, size)| BookLevel { price, size })
                .collect()
        };

        Some(BookData {
            coin: market.to_string(),
            sequence_number: book.sequence_number,
            time,
            levels: [
                to_levels(book.get_top_levels(Side::Buy, depth)),
                to_levels(book.get_top_levels(Side::Sell, depth)),
            ],
        })
    }

    pub fn collect_open_orders_clone_for_market(
        &self,
        market: &Market,
        open_ids: &HashSet<u64>,
    ) -> Vec<EngineOrder> {
        self.markets
            .get(market)
            .map(|book| {
                book.order_map
                    .iter()
                    .filter(|(&order_id, _)| open_ids.contains(&order_id))
                    .map(|(_, order)| order.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn collect_open_orders_clone_at(
        &self,
        open_ids: &HashSet<u64>,
        now: DateTime<Utc>,
    ) -> Vec<Order> {
        self.markets
            .iter()
            .flat_map(|(market, book)| {
                book.order_map
                    .iter()
                    .filter(|(&order_id, _)| open_ids.contains(&order_id))
                    .filter_map(|(_, order)| {
                        let status = order.state.status();
                        order
                            .clone()
                            .into_order(market.to_string(), now, status)
                            .ok()
                    })
            })
            .collect::<Vec<_>>()
    }

    pub fn collect_open_orders_clone(&self, open_ids: &HashSet<u64>) -> Vec<Order> {
        self.collect_open_orders_clone_at(open_ids, Utc::now())
    }

    pub fn submit_order(
        &mut self,
        market: &Market,
        side: Side,
        order_type: OrderType,
        quantity: Decimal,
        cloid: Option<String>,
        order_id: Option<u64>,
    ) -> Result<(EngineOrder, Vec<EngineTrade>)> {
        let positive_qty = PositiveDecimal::new(quantity)
            .map_err(|err| anyhow!("invalid order quantity: {err}"))?;
        if let OrderType::Limit { price, .. } = order_type {
            PositiveDecimal::new(price)
                .map_err(|err| anyhow!("invalid limit order price: {err}"))?;
        }
        let order_id = if let Some(id) = order_id {
            id
        } else {
            let order_id = self.next_order_id;
            self.next_order_id += 1;
            order_id
        };

        let market_book = self
            .markets
            .entry(market.clone())
            .or_insert_with(|| MarketBook::new(self.next_trade_id.clone()));

        let order = EngineOrder::new(order_id, cloid, side, order_type, positive_qty);

        let trades = market_book.process_order(order.clone())?;


        if market_book.order_map.contains_key(&order_id) {
            self.orders_to_market.insert(order_id, market.clone());
        } else {
            self.orders_to_market.remove(&order_id);
        }
        for trade in &trades {
            for id in [trade.buy_id, trade.sell_id] {
                if !market_book.order_map.contains_key(&id) {
                    self.orders_to_market.remove(&id);
                }
            }
        }
        Ok((order, trades))
    }

    pub fn all_resting_orders(&self) -> impl Iterator<Item = &EngineOrder> {
        self.markets
            .values()
            .flat_map(|book| book.order_map.values())
    }

    pub fn cancel_order(&mut self, market: &Market, order_id: u64) -> bool {
        let cancelled = self
            .markets
            .get_mut(market)
            .map(|book| book.cancel_order(order_id))
            .unwrap_or(false);
        if cancelled {
            self.orders_to_market.remove(&order_id);
        }
        cancelled
    }

    pub fn get_book(&self, market: &Market) -> Option<&MarketBook> {
        self.markets.get(market)
    }

    pub fn available_liquidity_until_price(
        &self,
        market: &Market,
        side: Side,
        price: Decimal,
    ) -> Option<Decimal> {
        self.markets
            .get(market)
            .map(|book| book.available_liquidity_until_price(side, price))
    }

    pub fn get_mid_price(&self, market: &Market) -> Option<Decimal> {
        let book = self.markets.get(market)?;
        book.get_mid_price()
    }

    pub fn set_funding_rate(&mut self, market: &Market, funding_rate: Decimal) {
        let book = self
            .markets
            .entry(market.clone())
            .or_insert_with(|| MarketBook::new(self.next_trade_id.clone()));
        book.funding_rate = Some(funding_rate);
    }

    pub fn funding_rate(&self, market: &Market) -> Option<Decimal> {
        self.markets.get(market).and_then(|book| book.funding_rate)
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub struct MarketBook {
    bids: BTreeMap<Decimal, VecDeque<EngineOrder>>,
    asks: BTreeMap<Decimal, VecDeque<EngineOrder>>,
    order_map: HashMap<u64, EngineOrder>,
    #[serde(with = "serde_atomic_u64")]
    next_trade_id: Arc<AtomicU64>,
    sequence_number: u64,
    funding_rate: Option<Decimal>,
    #[serde(default)]
    last_mid: Option<Decimal>,
}

impl MarketBook {
    fn new(trade_id: Arc<AtomicU64>) -> Self {
        Self {
            asks: Default::default(),
            bids: Default::default(),
            order_map: Default::default(),
            next_trade_id: trade_id,
            sequence_number: 0,
            funding_rate: Default::default(),
            last_mid: None,
        }
    }

    pub fn print_book(&self, n: usize) {
        let bids: Vec<(Decimal, Decimal)> = self
            .bids
            .iter()
            .rev()
            .take(n)
            .map(|(price, orders)| {
                let total = orders
                    .iter()
                    .fold(Decimal::ZERO, |acc, o| acc + o.remaining_size());
                (*price, total)
            })
            .collect();

        let asks: Vec<(Decimal, Decimal)> = self
            .asks
            .iter()
            .take(n)
            .map(|(price, orders)| {
                let total = orders
                    .iter()
                    .fold(Decimal::ZERO, |acc, o| acc + o.remaining_size());
                (*price, total)
            })
            .collect();

        println!(
            "{:>10} | {:>10}    {:>10} | {:>10}",
            "BidPx", "BidSz", "AskPx", "AskSz"
        );
        println!("-----------+-----------    -----------+-----------");

        for i in 0..n {
            if let Some((px, sz)) = bids.get(i) {
                print!("{px:>10} | {sz:>10}");
            } else {
                print!("{:>10} | {:>10}", "-", "-");
            }

            print!("    ");

            if let Some((px, sz)) = asks.get(i) {
                println!("{px:>10} | {sz:>10}");
            } else {
                println!("{:>10} | {:>10}", "-", "-");
            }
        }
    }

    pub fn available_liquidity_until_price(&self, side: Side, price: Decimal) -> Decimal {
        let book = if side == Side::Sell {
            &self.asks
        } else {
            &self.bids
        };

        book.iter()
            .filter(|(&px, _)| {
                if side == Side::Buy {
                    px >= price
                } else {
                    px <= price
                }
            })
            .flat_map(|(_, orders)| orders.iter().map(EngineOrder::remaining_size))
            .sum()
    }

    pub fn get_top_levels(&self, side: Side, depth: usize) -> Vec<(Decimal, Decimal)> {
        let book_iter: Box<dyn Iterator<Item = (&Decimal, &VecDeque<EngineOrder>)>> = match side {
            Side::Buy => Box::new(self.bids.iter().rev()),
            Side::Sell => Box::new(self.asks.iter()),
        };

        let mut result = Vec::new();
        for (price, orders) in book_iter.take(depth) {
            let total_size = orders.iter().map(EngineOrder::remaining_size).sum();
            result.push((*price, total_size));
        }

        result
    }

    pub fn process_order(&mut self, mut incoming: EngineOrder) -> Result<Vec<EngineTrade>> {
        let mut trades = Vec::new();
        let incoming_side = incoming.side;

        match incoming.order_type {
            OrderType::Market | OrderType::ReduceOnlyMarket => {
                let trades_executed = self.match_against_book(&mut incoming)?;
                if !trades_executed.is_empty() {
                    self.sequence_number += 1;
                    trades.extend(trades_executed);
                }
            }
            OrderType::Limit { price, tif } => {
                let would_cross = self.would_match(&incoming);
                if tif == TimeInForce::PostOnly && would_cross {
                    bail!("PostOnly order would cross {incoming:?}");
                }
                let trades_executed = self.match_against_book(&mut incoming)?;
                let had_trades = !trades_executed.is_empty();
                trades.extend(trades_executed);
                let rests = matches!(tif, TimeInForce::Gtc | TimeInForce::PostOnly);
                if rests && !incoming.state.is_terminal() {
                    self.add_to_book(incoming, price);
                    self.sequence_number += 1;
                } else if had_trades {
                    self.sequence_number += 1;
                }
            }
        }

        for trade in &trades {
            let resting_id = match incoming_side {
                Side::Buy => trade.sell_id,
                Side::Sell => trade.buy_id,
            };
            if let Some(entry) = self.order_map.get_mut(&resting_id) {
                let fill_qty = PositiveDecimal::new(trade.quantity)
                    .map_err(|err| anyhow!("invalid trade quantity: {err}"))?;
                entry.apply_fill(fill_qty)?;
                if entry.state.is_terminal() {
                    self.order_map.remove(&resting_id);
                }
            }
        }

        self.update_last_mid();

        Ok(trades)
    }

    fn would_match(&self, order: &EngineOrder) -> bool {
        if let OrderType::Limit { price, .. } = order.order_type {
            match order.side {
                Side::Buy => self
                    .asks
                    .first_key_value()
                    .map(|(&ask, _)| price >= ask)
                    .unwrap_or(false),
                Side::Sell => self
                    .bids
                    .last_key_value()
                    .map(|(&bid, _)| price <= bid)
                    .unwrap_or(false),
            }
        } else {
            false
        }
    }

    fn match_against_book(&mut self, incoming: &mut EngineOrder) -> Result<Vec<EngineTrade>> {
        let mut trades = Vec::new();
        let book = match incoming.side {
            Side::Buy => &mut self.asks,
            Side::Sell => &mut self.bids,
        };

        let mut to_remove = Vec::new();
        let iter: Box<dyn Iterator<Item = (&Decimal, &mut VecDeque<EngineOrder>)>> =
            if incoming.side == Side::Buy {
                Box::new(book.iter_mut())
            } else {
                Box::new(book.iter_mut().rev())
            };

        'outer: for (&price, orders_at_price) in iter {
            while let Some(head) = orders_at_price.front_mut() {
                if let OrderType::Limit { price: p, .. } = incoming.order_type {
                    if (incoming.side == Side::Buy && p < price)
                        || (incoming.side == Side::Sell && p > price)
                    {
                        break 'outer;
                    }
                }

                let raw_qty = incoming.remaining_size().min(head.remaining_size());
                let trade_qty = PositiveDecimal::new(raw_qty)
                    .map_err(|err| anyhow!("zero match quantity: {err}"))?;
                incoming.apply_fill(trade_qty)?;
                head.apply_fill(trade_qty)?;

                let current_trade_id = self.next_trade_id.fetch_add(1, Ordering::SeqCst);

                let (buy_id, buy_cloid, sell_id, sell_cloid, buy_is_finished, sell_is_finished) =
                    if incoming.side == Side::Buy {
                        (
                            incoming.id,
                            incoming.cloid.clone(),
                            head.id,
                            head.cloid.clone(),
                            incoming.state.is_terminal(),
                            head.state.is_terminal(),
                        )
                    } else {
                        (
                            head.id,
                            head.cloid.clone(),
                            incoming.id,
                            incoming.cloid.clone(),
                            head.state.is_terminal(),
                            incoming.state.is_terminal(),
                        )
                    };

                trades.push(EngineTrade {
                    trade_id: current_trade_id,
                    buy_id,
                    buy_cloid,
                    buy_is_finished,
                    sell_id,
                    sell_cloid,
                    sell_is_finished,
                    price,
                    quantity: trade_qty.get(),
                });

                if head.state.is_terminal() {
                    orders_at_price.pop_front();
                    if orders_at_price.is_empty() {
                        to_remove.push(price);
                    }
                }
                if incoming.state.is_terminal() {
                    break 'outer;
                }
            }
            if orders_at_price.is_empty() {
                to_remove.push(price);
            }
        }

        for price in to_remove {
            book.remove(&price);
        }

        Ok(trades)
    }

    fn add_to_book(&mut self, order: EngineOrder, price: Decimal) {
        let book = match order.side {
            Side::Buy => &mut self.bids,
            Side::Sell => &mut self.asks,
        };
        self.order_map.insert(order.id, order.clone());
        book.entry(price).or_default().push_back(order);
    }

    pub fn cancel_order(&mut self, order_id: u64) -> bool {
        if let Some(order) = self.order_map.remove(&order_id) {
            let OrderType::Limit { price, tif: _ } = order.order_type else {
                return false;
            };
            let book = match order.side {
                Side::Buy => &mut self.bids,
                Side::Sell => &mut self.asks,
            };
            if let Some(queue) = book.get_mut(&price) {
                if let Some(pos) = queue.iter().position(|o| o.id == order_id) {
                    queue.remove(pos);
                    self.sequence_number += 1;
                    if queue.is_empty() {
                        book.remove(&price);
                    }
                    self.update_last_mid();
                    return true;
                }
            }
        }
        false
    }

    fn update_last_mid(&mut self) {
        if let (Some((best_bid, _)), Some((best_ask, _))) =
            (self.bids.iter().next_back(), self.asks.iter().next())
        {
            self.last_mid = Some((*best_bid + *best_ask) / Decimal::TWO);
        }
    }

    pub fn get_mid_price(&self) -> Option<Decimal> {
        if let (Some((best_bid, _)), Some((best_ask, _))) =
            (self.bids.iter().next_back(), self.asks.iter().next())
        {
            return Some((*best_bid + *best_ask) / Decimal::TWO);
        }
        self.last_mid
    }
}
