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


const MAX_SEEN_TRADES: usize = 100_000;

#[derive(Default, Debug, Clone)]
struct State {


    seen_trade: HashSet<(Account, TradeId)>,


    seen_trade_order: VecDeque<(Account, TradeId)>,


    initial_cutoff: HashMap<BalanceKey, Timestamp>,
    deltas: HashMap<BalanceKey, Decimal>,
    initial: HashMap<BalanceKey, Decimal>,
}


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
                symbol: rengine_types::Symbol::from(exposure.base.clone()),
            };
            let quote_key = BalanceKey {
                account: account.clone(),
                symbol: rengine_types::Symbol::from(exposure.quote.clone()),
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

                    add_delta(&mut batch, base_key.clone(), trade.size);
                    add_delta(&mut batch, quote_key.clone(), -notional);
                }
                Side::Ask => {

                    add_delta(&mut batch, base_key.clone(), -trade.size);
                    add_delta(&mut batch, quote_key.clone(), notional);
                }
            }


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


        let mut exposure_after = HashMap::new();
        for key in &updated_keys {

            let mut total = *self.state.initial.get(key).unwrap_or(&Decimal::ZERO);


            total += *self.state.deltas.get(key).unwrap_or(&Decimal::ZERO);


            total += *batch.get(key).unwrap_or(&Decimal::ZERO);


            exposure_after.insert(key.clone(), total);


            if let Some(batch_delta) = batch.get(key) {
                add_delta(&mut self.state.deltas, key.clone(), *batch_delta);
            }
        }

        let repo = self.trades_repo.clone();


        let new_trades_cloned = new_trades.clone();
        task::spawn(async move {
            if let Err(err) = repo.record_trades(new_trades_cloned).await {
                error!(?err, "couldn't record trades");
            }
        });

        (exposure_after, new_trades)
    }
}
