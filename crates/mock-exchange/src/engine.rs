use crate::{
    types::{
        BookData, BookLevel, EngineOrder, EngineTrade, Market, MarketRisk, Order, OrderStatus,
        OrderType, Side, TimeInForce,
    },
    utils::serde_atomic_u64,
};
use anyhow::{bail, Result};
use chrono::{DateTime, Utc};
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
    /// Per-market risk parameters. Missing entries fall back to
    /// [`MarketRisk::default()`] via [`MatchingEngine::market_risk`]. The map
    /// is populated by [`MatchingEngine::register_market`] (called from
    /// `lib.rs` for live-replay markets and from tests).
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

    /// Ensure a market exists in the engine's book registry with an empty
    /// book. Used by live-replay startup to pre-register markets the
    /// upstream feed will eventually populate, so HTTP `/markets` and
    /// downstream readers see the full list immediately instead of waiting
    /// for the first L2 snapshot.
    ///
    /// `risk` overrides the per-market `mm_rate` / `max_leverage` defaults.
    /// `None` leaves the market on [`MarketRisk::default()`]. Calling
    /// `register_market` again with a fresh `Some(risk)` overwrites whatever
    /// was previously stored — useful in tests that want to adjust the cap
    /// mid-run.
    pub fn register_market(&mut self, market: Market, risk: Option<MarketRisk>) {
        self.markets
            .entry(market.clone())
            .or_insert_with(|| MarketBook::new(self.next_trade_id.clone()));
        if let Some(r) = risk {
            self.market_risk.insert(market, r);
        }
    }

    /// Risk parameters for `market`. Falls back to the default config when no
    /// override has been registered.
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

    pub fn collect_open_orders_clone(&self, open_ids: &HashSet<u64>) -> Vec<Order> {
        self.markets
            .iter()
            .flat_map(|(market, book)| {
                book.order_map
                    .iter()
                    .filter(|(&order_id, _)| open_ids.contains(&order_id))
                    .filter_map(|(_, order)| {
                        order
                            .clone()
                            .into_order(market.to_string(), Utc::now(), OrderStatus::New)
                            .ok()
                    })
            })
            .collect::<Vec<_>>()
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

        let order = EngineOrder {
            id: order_id,
            cloid,
            side,
            order_type,
            original_size: quantity,
            size: quantity,
        };

        let trades = market_book.process_order(order.clone())?;
        // Includes replacements reusing an ID after cancel. Rejected and
        // immediately filled orders must not accumulate in the live index.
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
                let total = orders.iter().fold(Decimal::ZERO, |acc, o| acc + o.size);
                (*price, total)
            })
            .collect();

        let asks: Vec<(Decimal, Decimal)> = self
            .asks
            .iter()
            .take(n)
            .map(|(price, orders)| {
                let total = orders.iter().fold(Decimal::ZERO, |acc, o| acc + o.size);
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
            .flat_map(|(_, orders)| orders.iter().map(|o| o.size))
            .sum()
    }

    pub fn get_top_levels(&self, side: Side, depth: usize) -> Vec<(Decimal, Decimal)> {
        let book_iter: Box<dyn Iterator<Item = (&Decimal, &VecDeque<EngineOrder>)>> = match side {
            Side::Buy => Box::new(self.bids.iter().rev()),
            Side::Sell => Box::new(self.asks.iter()),
        };

        let mut result = Vec::new();
        for (price, orders) in book_iter.take(depth) {
            let total_size = orders.iter().map(|o| o.size).sum();
            result.push((*price, total_size));
        }

        result
    }

    pub fn process_order(&mut self, mut incoming: EngineOrder) -> Result<Vec<EngineTrade>> {
        let mut trades = Vec::new();
        let incoming_side = incoming.side;

        match incoming.order_type {
            OrderType::Market | OrderType::ReduceOnlyMarket => {
                let trades_executed = self.match_against_book(&mut incoming);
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
                let trades_executed = self.match_against_book(&mut incoming);
                let had_trades = !trades_executed.is_empty();
                trades.extend(trades_executed);
                let rests = matches!(tif, TimeInForce::Gtc | TimeInForce::PostOnly);
                if rests && incoming.size > Decimal::ZERO {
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
                entry.size -= trade.quantity;
                if entry.size.is_zero() {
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

    fn match_against_book(&mut self, incoming: &mut EngineOrder) -> Vec<EngineTrade> {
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

                let trade_qty = incoming.size.min(head.size);
                incoming.size -= trade_qty;
                head.size -= trade_qty;

                let current_trade_id = self.next_trade_id.fetch_add(1, Ordering::SeqCst);

                let (buy_id, buy_cloid, sell_id, sell_cloid, buy_is_finished, sell_is_finished) =
                    if incoming.side == Side::Buy {
                        (
                            incoming.id,
                            incoming.cloid.clone(),
                            head.id,
                            head.cloid.clone(),
                            incoming.size.is_zero(),
                            head.size.is_zero(),
                        )
                    } else {
                        (
                            head.id,
                            head.cloid.clone(),
                            incoming.id,
                            incoming.cloid.clone(),
                            head.size.is_zero(),
                            incoming.size.is_zero(),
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
                    quantity: trade_qty,
                });

                if head.size.is_zero() {
                    orders_at_price.pop_front();
                    if orders_at_price.is_empty() {
                        to_remove.push(price);
                    }
                }
                if incoming.size.is_zero() {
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

        trades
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

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    const MARKET: &str = "BTC/USD-spot";

    fn limit(price: Decimal) -> OrderType {
        OrderType::Limit {
            price,
            tif: TimeInForce::Gtc,
        }
    }

    #[test]
    fn test_cancel_nonexistent_order_returns_false() {
        let market: Market = MARKET.parse().unwrap();
        let mut engine = MatchingEngine::default();
        assert!(!engine.cancel_order(&market, 999));
    }

    #[test]
    fn test_cancel_order_removes_order_from_book() {
        let market: Market = MARKET.parse().unwrap();
        let mut engine = MatchingEngine::default();
        let (order, _) = engine
            .submit_order(&market, Side::Buy, limit(dec!(100)), dec!(1.0), None, None)
            .unwrap();

        assert!(engine.cancel_order(&market, order.id));

        let book = engine.get_book(&market).unwrap();
        assert!(book.bids.is_empty());
        assert_eq!(engine.get_market_from_order_id(order.id), None);
        // Cancel/replace reuses the ID and must restore its routing.
        engine
            .submit_order(
                &market,
                Side::Buy,
                limit(dec!(99)),
                dec!(2),
                None,
                Some(order.id),
            )
            .unwrap();
        assert_eq!(
            engine.get_market_from_order_id(order.id),
            Some(market.clone())
        );
        assert!(engine.cancel_order(&market, order.id));
    }

    #[test]
    fn restored_and_repeated_replay_orders_keep_only_live_routes() {
        let market: Market = MARKET.parse().unwrap();
        let mut engine = MatchingEngine::default();
        let (resting, _) = engine
            .submit_order(&market, Side::Sell, limit(dec!(102)), dec!(3), None, None)
            .unwrap();
        for _ in 0..1000 {
            let (order, _) = engine
                .submit_order(&market, Side::Buy, limit(dec!(99)), dec!(1), None, None)
                .unwrap();
            assert!(engine.cancel_order(&market, order.id));
        }
        // Reproduce legacy persisted index drift without changing the book.
        engine.orders_to_market.insert(100_000, market.clone());
        let bytes = serde_json::to_vec(&engine).unwrap();
        let mut restored: MatchingEngine = serde_json::from_slice(&bytes).unwrap();
        restored.restore_indexes();
        assert_eq!(restored.orders_to_market.len(), 1);
        assert_eq!(
            restored.get_market_from_order_id(resting.id),
            Some(market.clone())
        );
        assert_eq!(restored.next_order_id, engine.next_order_id);
        let (taker, fills) = restored
            .submit_order(&market, Side::Buy, OrderType::Market, dec!(3), None, None)
            .unwrap();
        assert_eq!(fills[0].quantity, dec!(3));
        assert_eq!(restored.get_market_from_order_id(resting.id), None);
        assert_eq!(restored.get_market_from_order_id(taker.id), None);
        assert!(restored.orders_to_market.is_empty());
        // The running engine also stays bounded, without waiting for restore.
        engine.orders_to_market.remove(&100_000);
        assert_eq!(engine.orders_to_market.len(), 1);
    }

    #[test]
    fn test_market_order_no_match() {
        let market: Market = MARKET.parse().unwrap();
        let mut engine = MatchingEngine::default();
        let (_, trades) = engine
            .submit_order(&market, Side::Buy, OrderType::Market, dec!(1.0), None, None)
            .unwrap();
        assert!(trades.is_empty());
    }

    #[test]
    fn restored_markets_share_one_monotonic_fill_sequence() {
        let markets: Vec<Market> = ["btc/usdc-perp", "sol/usdc-perp"]
            .iter()
            .map(|name| name.parse().unwrap())
            .collect();
        let mut engine = MatchingEngine::default();
        for market in &markets {
            engine
                .submit_order(market, Side::Sell, limit(dec!(101)), dec!(3), None, None)
                .unwrap();
        }
        let bytes = serde_json::to_vec(&engine).unwrap();
        let mut restored: MatchingEngine = serde_json::from_slice(&bytes).unwrap();
        // Old restores deserialized independent Arcs. Preserve the highest
        // already-issued sequence if a persisted book has advanced further.
        restored
            .markets
            .get_mut(&markets[1])
            .unwrap()
            .next_trade_id
            .store(42, Ordering::SeqCst);
        restored.restore_indexes();
        let mut ids = Vec::new();
        for market in &markets {
            let (_, trades) = restored
                .submit_order(market, Side::Buy, OrderType::Market, dec!(1), None, None)
                .unwrap();
            ids.push(trades[0].trade_id);
        }
        assert_eq!(ids, vec![42, 43]);
    }

    #[test]
    fn test_multiple_price_levels_match() {
        let market: Market = MARKET.parse().unwrap();
        let mut engine = MatchingEngine::default();

        engine
            .submit_order(&market, Side::Sell, limit(dec!(100)), dec!(1.0), None, None)
            .unwrap();
        engine
            .submit_order(&market, Side::Sell, limit(dec!(101)), dec!(1.0), None, None)
            .unwrap();

        let (_, trades) = engine
            .submit_order(&market, Side::Buy, OrderType::Market, dec!(2.0), None, None)
            .unwrap();
        assert_eq!(trades.len(), 2);
        assert_eq!(trades[0].price, dec!(100));
        assert_eq!(trades[1].price, dec!(101));
    }

    #[test]
    fn test_limit_match_between_buy_and_sell() {
        let market: Market = MARKET.parse().unwrap();
        let mut engine = MatchingEngine::default();

        engine
            .submit_order(&market, Side::Sell, limit(dec!(100)), dec!(1.0), None, None)
            .unwrap();

        let (_, trades) = engine
            .submit_order(&market, Side::Buy, limit(dec!(100)), dec!(1.0), None, None)
            .unwrap();

        assert_eq!(trades.len(), 1);
        assert_eq!(trades[0].price, dec!(100));

        let book = engine.get_book(&market).unwrap();
        assert!(!book.asks.contains_key(&dec!(100)));
    }

    #[test]
    fn test_post_only_rejected_when_crossing() {
        let market: Market = MARKET.parse().unwrap();
        let mut engine = MatchingEngine::default();

        engine
            .submit_order(&market, Side::Sell, limit(dec!(100)), dec!(1.0), None, None)
            .unwrap();

        let res = engine.submit_order(
            &market,
            Side::Buy,
            OrderType::Limit {
                tif: TimeInForce::PostOnly,
                price: dec!(100),
            },
            dec!(1.0),
            None,
            None,
        );
        assert!(res.is_err());
    }
}
