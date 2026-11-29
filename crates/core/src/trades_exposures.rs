use anyhow::Result;
use rengine_interfaces::db::TradesRepository;
use rengine_types::{db::TradeDb, Account, BalanceKey, Side, Timestamp, Trade, TradeId};
use rust_decimal::Decimal;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
};
use tokio::task;
use tracing::{debug, error, info, warn};

fn add_delta(map: &mut HashMap<BalanceKey, Decimal>, key: BalanceKey, delta: Decimal) {
    let entry = map.entry(key).or_insert(Decimal::ZERO);
    *entry = entry.saturating_add(delta);
}

/// Upper bound on retained `(account, trade_id)` dedup entries. The dedup set
/// only needs to cover the connectors' bounded replay window (`fetch_trades`
/// re-polls a recent window); without a cap it grows for the whole process
/// lifetime. 100k is far larger than any realistic replay window, so evicting
/// the oldest ids past this point cannot resurrect an already-counted trade.
const MAX_SEEN_TRADES: usize = 100_000;

#[derive(Default, Debug, Clone)]
struct State {
    /// Session-local dedup by `(account, trade_id)` — authoritative for "have
    /// we already counted this trade?" while the engine is up. Exchange trade
    /// ids are only unique per venue/account, so the account must be part of
    /// the key, otherwise a fill on one account would be silently dropped when
    /// its `trade_id` collides with an already-seen fill on another account.
    seen_trade: HashSet<(Account, TradeId)>,
    /// Insertion-order companion to `seen_trade`, used to evict the oldest ids
    /// once `seen_trade` exceeds [`MAX_SEEN_TRADES`], keeping memory bounded.
    seen_trade_order: VecDeque<(Account, TradeId)>,
    /// One-time floor seeded from `load_exposures` at startup: the highest
    /// `emitted_at` already reflected in the persisted exposure for that key.
    /// Live trades whose timestamp is `<= initial_cutoff` are assumed to be
    /// replays already baked into `initial` and are skipped. **Never** updated
    /// after the initial load — updating it per-trade silently drops live
    /// trades that share a timestamp at ns precision.
    initial_cutoff: HashMap<BalanceKey, Timestamp>,
    deltas: HashMap<BalanceKey, Decimal>, // cumulative trade-driven deltas
    initial: HashMap<BalanceKey, Decimal>, // initial balances snapshot
}

/// Accumulates spot exposure deltas per (account, symbol) from trades,
/// handling base/quote legs and fees. You can feed it new trades over time.
/// Now supports seeding initial balances and computing exposure = initial + deltas.
pub(crate) struct TradesExposure {
    trades_repo: Arc<dyn TradesRepository>,
    state: State,
}

impl TradesExposure {
    pub(crate) fn new(trades_repo: Arc<dyn TradesRepository>) -> Self {
        Self {
            trades_repo,
            state: <_>::default(),
        }
    }

    pub(crate) async fn load_account_exposure(
        &mut self,
        account: Account,
    ) -> Result<HashMap<BalanceKey, Decimal>> {
        let exposures = self.trades_repo.load_exposures(account.clone()).await?;

        for exposure in exposures {
            if exposure.account != account {
                continue;
            }
            let base_key = BalanceKey {
                account: account.clone(),
                symbol: exposure.base.clone(),
            };
            let quote_key = BalanceKey {
                account: account.clone(),
                symbol: exposure.quote.clone(),
            };

            add_delta(&mut self.state.initial, base_key.clone(), exposure.base_exposure);
            add_delta(&mut self.state.initial, quote_key.clone(), exposure.quote_exposure);

            self.state
                .initial_cutoff
                .entry(base_key)
                .and_modify(|ts| {
                    if exposure.latest_emitted_at > *ts {
                        *ts = exposure.latest_emitted_at;
                    }
                })
                .or_insert(exposure.latest_emitted_at);
            self.state
                .initial_cutoff
                .entry(quote_key)
                .and_modify(|ts| {
                    if exposure.latest_emitted_at > *ts {
                        *ts = exposure.latest_emitted_at;
                    }
                })
                .or_insert(exposure.latest_emitted_at);
        }

        // Subtract manual (non-trade) deposits so they don't count as
        // trade-driven exposure. Strategies then see exposure relative to
        // whatever balance was in the account before the engine took over.
        let overrides = self
            .trades_repo
            .load_initial_cex_balances(account.clone())
            .await
            .unwrap_or_default();
        if !overrides.is_empty() {
            for row in &overrides {
                let key = BalanceKey {
                    account: row.account.clone(),
                    symbol: row.symbol.clone(),
                };
                *self.state.initial.entry(key).or_insert(Decimal::ZERO) -= row.amount;
            }
            info!(
                count = overrides.len(),
                "Applied initial CEX balance overrides for account {account}",
            );
        }

        info!(?self.state,  "Initialize exposure for account {account}");

        Ok(self.state.initial.clone())
    }

    pub(crate) fn apply_trades<'a, I>(
        &mut self,
        trades: I,
    ) -> (HashMap<BalanceKey, Decimal>, Vec<TradeDb>)
    where
        I: IntoIterator<Item = &'a Trade>,
    {
        let mut batch: HashMap<BalanceKey, Decimal> = HashMap::new();

        // FIXME: ensure it's sorted before ?
        let mut trades_vec: Vec<&Trade> = trades.into_iter().collect();
        trades_vec.sort_by_key(|t| t.emitted_at);
        let trades = trades_vec;

        let mut new_trades = vec![];
        let mut updated_keys = HashSet::new();

        for trade in trades {
            if self
                .state
                .seen_trade
                .contains(&(trade.account.clone(), trade.trade_id))
            {
                debug!(?trade, "already handled trade");
                continue;
            }

            let base_key = BalanceKey {
                account: trade.account.clone(),
                symbol: trade.base.clone(),
            };
            let quote_key = BalanceKey {
                account: trade.account.clone(),
                symbol: trade.quote.clone(),
            };

            // Skip trades already baked into the initial exposure from
            // `load_exposures`. Check both legs because either could have
            // been loaded with a different cutoff (pair (eth, usdc) and
            // (eth, btc) share the `eth` balance key).
            let below_cutoff = [&base_key, &quote_key].iter().any(|k| {
                self.state
                    .initial_cutoff
                    .get(*k)
                    .is_some_and(|c| trade.emitted_at <= *c)
            });
            if below_cutoff {
                debug!(?trade, "trade below initial cutoff");
                continue;
            }

            let Some(notional) = trade.price.checked_mul(trade.size) else {
                warn!(?trade, "trade notional overflowed Decimal range; skipping");
                continue;
            };

            let seen_key = (trade.account.clone(), trade.trade_id);
            self.state.seen_trade.insert(seen_key.clone());
            self.state.seen_trade_order.push_back(seen_key);
            while self.state.seen_trade_order.len() > MAX_SEEN_TRADES {
                if let Some(evicted) = self.state.seen_trade_order.pop_front() {
                    self.state.seen_trade.remove(&evicted);
                }
            }
            info!(?trade, "handle trade");

            match trade.side {
                Side::Bid => {
                    // Buy base, pay quote
                    add_delta(&mut batch, base_key.clone(), trade.size);
                    add_delta(&mut batch, quote_key.clone(), -notional);
                }
                Side::Ask => {
                    // Sell base, receive quote
                    add_delta(&mut batch, base_key.clone(), -trade.size);
                    add_delta(&mut batch, quote_key.clone(), notional);
                }
            }

            // Negative fees (maker rebates) are intentionally not credited
            // here; only positive fees reduce exposure.
            if trade.fee > Decimal::ZERO {
                if trade.fee_symbol == trade.base {
                    add_delta(&mut batch, base_key.clone(), -trade.fee);
                } else if trade.fee_symbol == trade.quote {
                    add_delta(&mut batch, quote_key.clone(), -trade.fee);
                } else {
                    let fee_key = BalanceKey {
                        account: trade.account.clone(),
                        symbol: trade.fee_symbol.clone(),
                    };
                    add_delta(&mut batch, fee_key.clone(), -trade.fee);
                    updated_keys.insert(fee_key);
                }
            }

            updated_keys.insert(base_key);
            updated_keys.insert(quote_key);
            new_trades.push(TradeDb::from_trade(trade.clone()));
        }

        if new_trades.is_empty() {
            return <_>::default();
        }

        // Recompute exposure only for modified keys
        let mut exposure_after = HashMap::new();
        for key in &updated_keys {
            // Start from initial (default 0)
            let mut total = *self.state.initial.get(key).unwrap_or(&Decimal::ZERO);

            // Add past cumulative deltas (default 0)
            total += *self.state.deltas.get(key).unwrap_or(&Decimal::ZERO);

            // Add current batch delta (default 0)
            total += *batch.get(key).unwrap_or(&Decimal::ZERO);

            // Update exposure_after snapshot
            exposure_after.insert(key.clone(), total);

            // Persist this batch delta into cumulative state
            if let Some(batch_delta) = batch.get(key) {
                add_delta(&mut self.state.deltas, key.clone(), *batch_delta);
            }
        }

        let repo = self.trades_repo.clone();

        // FIXME: improve writing to local db
        let new_trades_cloned = new_trades.clone();
        task::spawn(async move {
            if let Err(err) = repo.record_trades(new_trades_cloned).await {
                error!(?err, "couldn't record trades");
            }
        });

        (exposure_after, new_trades)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Duration, TimeZone, Utc};
    use rengine_interfaces::db::MockTradesRepository;
    use rengine_types::{
        db::{Exposure, InitialCexBalance},
        Account, MarketType,
    };
    use rust_decimal_macros::dec;
    use std::sync::Arc;

    fn expect_no_overrides(repo: &mut MockTradesRepository) {
        repo.expect_load_initial_cex_balances()
            .returning(|_| Box::pin(async { Ok(vec![]) }));
    }

    fn acc() -> Account {
        Account {
            venue: "binance".into(),
            market_type: MarketType::Spot,
            account_id: "hotwallet".into(),
        }
    }

    fn key(account: &Account, sym: &str) -> BalanceKey {
        BalanceKey {
            account: account.clone(),
            symbol: sym.into(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn mk_trade(
        t: DateTime<Utc>,
        trade_id: i64,
        side: Side,
        price: Decimal,
        size: Decimal,
        fee: Decimal,
        fee_sym: &str,
        market_type: MarketType,
        base: &str,
        quote: &str,
    ) -> Trade {
        Trade {
            emitted_at: t.into(),
            received_at: t.into(),
            order_id: 1,
            trade_id,
            account: acc(),
            base: base.into(),
            quote: quote.into(),
            side,
            market_type,
            price,
            size,
            fee,
            fee_symbol: fee_sym.into(),
        }
    }

    #[tokio::test]
    async fn buy_then_sell_with_quote_fee_updates_exposure() {
        let account = acc();
        let account2 = Account {
            venue: "hyperliquid".into(),
            market_type: MarketType::Perp,
            account_id: "hotwallet".into(),
        };
        let eth = key(&account, "eth");
        let usdc = key(&account, "usdc");

        let t0 = Utc.with_ymd_and_hms(2045, 1, 1, 0, 0, 0).unwrap();
        let t1 = t0 + Duration::seconds(1);
        let t2 = t1 + Duration::seconds(1);

        let mut repo = MockTradesRepository::default();
        let account_clone = account.clone();
        let base_sym = eth.clone().symbol;
        let quote_sym = usdc.clone().symbol;
        repo.expect_load_exposures().return_once(move |_| {
            Box::pin(async move {
                Ok(vec![Exposure {
                    account: account_clone,
                    base: base_sym,
                    quote: quote_sym,
                    base_exposure: dec!(10),
                    quote_exposure: dec!(5000),
                    at: Utc::now().into(),
                    latest_emitted_at: Utc::now().into(),
                }])
            })
        });
        expect_no_overrides(&mut repo);
        let trades_repo = Arc::new(repo);

        let mut exp = TradesExposure::new(trades_repo);

        exp.load_account_exposure(account.clone()).await.unwrap();

        // Buy 2 ETH @ 1000 USDC
        let buy = mk_trade(
            t1,
            2,
            Side::Bid,
            dec!(1000),
            dec!(2),
            dec!(0),
            "usdc",
            MarketType::Spot,
            "eth",
            "usdc",
        );
        let (after_buy, _trades) = exp.apply_trades([&buy]);
        assert_eq!(after_buy[&eth], dec!(12));
        assert_eq!(after_buy[&usdc], dec!(3000));

        // Sell 1 ETH @ 1100 USDC, fee 0.1 USDC
        let sell = mk_trade(
            t2,
            3,
            Side::Ask,
            dec!(1100),
            dec!(1),
            dec!(0.1),
            "usdc",
            MarketType::Spot,
            "eth",
            "usdc",
        );
        let (after_sell, _trades) = exp.apply_trades([&sell]);
        assert_eq!(after_sell[&eth], dec!(11));
        assert_eq!(after_sell[&usdc], dec!(4099.9));
    }

    #[tokio::test]
    async fn base_fee_and_third_token_fee_are_accounted() {
        let account = acc();
        let eth = key(&account, "eth");
        let usdc = key(&account, "usdc");
        let bnb = key(&account, "bnb");

        let t0 = Utc.with_ymd_and_hms(2045, 1, 1, 0, 0, 0).unwrap();
        let t1 = t0 + Duration::seconds(1);
        let t2 = t1 + Duration::seconds(1);

        let trades_repo = Arc::new(MockTradesRepository::default());

        let mut exp = TradesExposure::new(trades_repo);

        // Buy 1 ETH @ 1000 USDC, fee 0.01 ETH
        let buy = mk_trade(
            t1,
            1,
            Side::Bid,
            dec!(1000),
            dec!(1),
            dec!(0.01),
            "eth",
            MarketType::Spot,
            "eth",
            "usdc",
        );
        let (after_1, _trades) = exp.apply_trades([&buy]);
        assert_eq!(after_1[&eth], dec!(0.99));
        assert_eq!(after_1[&usdc], dec!(-1000));

        // Sell 1 ETH @ 1000 USDC, fee 0.5 BNB
        let sell = mk_trade(
            t2,
            2,
            Side::Ask,
            dec!(1000),
            dec!(1),
            dec!(0.5),
            "bnb",
            MarketType::Spot,
            "eth",
            "usdc",
        );
        let (after_2, _trades) = exp.apply_trades([&sell]);
        assert_eq!(after_2[&eth], dec!(-0.01));
        assert_eq!(after_2[&usdc], dec!(0));
        assert_eq!(after_2[&bnb], dec!(-0.5));
    }

    #[tokio::test]
    async fn duplicate_trade_id_is_ignored() {
        let account = acc();
        let eth = key(&account, "eth");

        let t0 = Utc.with_ymd_and_hms(2045, 1, 1, 0, 0, 0).unwrap();

        let mut repo = MockTradesRepository::default();
        let account_clone = account.clone();
        let base_sym = eth.clone().symbol;
        repo.expect_load_exposures().return_once(move |_| {
            Box::pin(async move {
                Ok(vec![Exposure {
                    account: account_clone,
                    base: base_sym,
                    quote: "usdc".into(),
                    base_exposure: dec!(5),
                    quote_exposure: dec!(0),
                    at: Utc::now().into(),
                    latest_emitted_at: Utc::now().into(),
                }])
            })
        });
        expect_no_overrides(&mut repo);

        let mut exp = TradesExposure::new(Arc::new(repo));
        exp.load_account_exposure(account.clone()).await.unwrap();

        let trade = mk_trade(
            t0,
            2,
            Side::Bid,
            dec!(1000),
            dec!(1),
            dec!(0),
            "usdc",
            MarketType::Spot,
            "eth",
            "usdc",
        );
        let (result, _trades) = exp.apply_trades([&trade]);
        assert_eq!(result[&eth], dec!(6));
        let (after_dup, _trades) = exp.apply_trades([&trade]);

        // Second application should not change anything
        assert!(after_dup.is_empty());
    }

    /// Exchange trade ids are only unique per venue/account, so two different
    /// accounts can legitimately emit the same `trade_id`. The dedup set is
    /// keyed on `(account, trade_id)`, so the second account's fill must not
    /// be dropped as a duplicate.
    #[tokio::test]
    async fn cross_account_same_trade_id_not_deduped() {
        let acc_a = acc(); // binance / spot
        let acc_b = Account {
            venue: "hyperliquid".into(),
            market_type: MarketType::Perp,
            account_id: "hotwallet".into(),
        };
        let t0 = Utc.with_ymd_and_hms(2045, 1, 1, 0, 0, 0).unwrap();

        let trades_repo = Arc::new(MockTradesRepository::default());
        let mut exp = TradesExposure::new(trades_repo);

        let mk = |account: Account| Trade {
            emitted_at: t0.into(),
            received_at: t0.into(),
            order_id: 1,
            trade_id: 777, // identical id across both accounts
            account,
            base: "eth".into(),
            quote: "usdc".into(),
            side: Side::Bid,
            market_type: MarketType::Spot,
            price: dec!(1000),
            size: dec!(1),
            fee: dec!(0),
            fee_symbol: "usdc".into(),
        };

        let trade_a = mk(acc_a.clone());
        let (after_a, trades_a) = exp.apply_trades([&trade_a]);
        assert_eq!(trades_a.len(), 1);
        assert_eq!(after_a[&key(&acc_a, "eth")], dec!(1));

        let trade_b = mk(acc_b.clone());
        let (after_b, trades_b) = exp.apply_trades([&trade_b]);
        // Keyed only on `trade_id`, this fill would be dropped as a duplicate
        // and `after_b` would be empty.
        assert_eq!(
            trades_b.len(),
            1,
            "second account's fill must not be deduped"
        );
        assert_eq!(after_b[&key(&acc_b, "eth")], dec!(1));
    }

    /// A notional that overflows `Decimal`'s range must skip the offending
    /// trade instead of panicking the crank loop.
    #[tokio::test]
    async fn notional_overflow_is_skipped_not_panicked() {
        let trades_repo = Arc::new(MockTradesRepository::default());
        let mut exp = TradesExposure::new(trades_repo);

        let t0 = Utc.with_ymd_and_hms(2045, 1, 1, 0, 0, 0).unwrap();
        // price * size overflows the ~7.9e28 Decimal range.
        let huge = Decimal::MAX;
        let bad = mk_trade(
            t0,
            1,
            Side::Bid,
            huge,
            huge,
            dec!(0),
            "usdc",
            MarketType::Spot,
            "eth",
            "usdc",
        );
        let (after, trades) = exp.apply_trades([&bad]);
        assert!(trades.is_empty(), "overflowing trade should be skipped");
        assert!(after.is_empty());
    }

    /// An `initial_cex_balance` row for (account, symbol) is subtracted from the
    /// trade-driven exposure seed, so a manual deposit doesn't show up as
    /// strategy exposure.
    #[tokio::test]
    async fn initial_cex_balance_is_subtracted_from_seed() {
        let account = acc();
        let eth = key(&account, "eth");
        let usdc = key(&account, "usdc");

        let mut repo = MockTradesRepository::default();
        let account_clone = account.clone();
        repo.expect_load_exposures().return_once(move |_| {
            Box::pin(async move {
                Ok(vec![Exposure {
                    account: account_clone,
                    base: "eth".into(),
                    quote: "usdc".into(),
                    base_exposure: dec!(10),
                    quote_exposure: dec!(-5000),
                    at: Utc::now().into(),
                    latest_emitted_at: Utc::now().into(),
                }])
            })
        });
        let account_overrides = account.clone();
        repo.expect_load_initial_cex_balances()
            .return_once(move |_| {
                Box::pin(async move {
                    Ok(vec![InitialCexBalance {
                        account: account_overrides,
                        symbol: "eth".into(),
                        amount: dec!(4),
                    }])
                })
            });

        let mut exp = TradesExposure::new(Arc::new(repo));
        let initial = exp.load_account_exposure(account.clone()).await.unwrap();

        // Trades show 10 ETH of exposure; 4 were a manual deposit, so
        // strategy-visible exposure is 10 - 4 = 6.
        assert_eq!(initial[&eth], dec!(6));
        // usdc has no override — untouched.
        assert_eq!(initial[&usdc], dec!(-5000));
    }

    /// An override for a symbol that has no trade-driven exposure still shows
    /// up as a negative seed — the strategy should see "you owe the account
    /// this much before any trading started".
    #[tokio::test]
    async fn initial_cex_balance_seeds_unseen_symbol() {
        let account = acc();
        let sol = key(&account, "sol");

        let mut repo = MockTradesRepository::default();
        repo.expect_load_exposures()
            .return_once(move |_| Box::pin(async move { Ok(vec![]) }));
        let account_overrides = account.clone();
        repo.expect_load_initial_cex_balances()
            .return_once(move |_| {
                Box::pin(async move {
                    Ok(vec![InitialCexBalance {
                        account: account_overrides,
                        symbol: "sol".into(),
                        amount: dec!(3),
                    }])
                })
            });

        let mut exp = TradesExposure::new(Arc::new(repo));
        let initial = exp.load_account_exposure(account.clone()).await.unwrap();

        // 0 trade exposure - 3 manual = -3.
        assert_eq!(initial[&sol], dec!(-3));
    }
}
