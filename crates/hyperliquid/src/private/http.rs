use crate::{http::HttpClient, types::Direction};
use alloy::primitives::Address;
use anyhow::Result;
use async_trait::async_trait;
use chrono::Utc;
use futures::future::join_all;
use rengine_interfaces::ExchangePrivateReader;
use rengine_non_wasm_types::reconciliation::{reconcile_orders, OrderCache, PositionCache};
use rengine_non_wasm_types::{send_changes, ChangesTx};
use rengine_types::{
    Account, Action, BalanceKey, BookKey, InstrumentDetails, Mapping, MarketType, OpenOrder,
    OrderInfo, PerpPosition, Symbol, TimeInForce, Trade,
};
use rust_decimal::Decimal;
use std::{collections::HashMap, iter};
use tokio::sync::broadcast;
use tracing::{error, warn};


pub(crate) type PerpPositionCache = PositionCache;

pub struct HyperLiquidPrivateReader {
    client: HttpClient,
    account: Account,
    changes_tx: ChangesTx,
    account_address: Address,
    mapping: Mapping,


    hip3_dexes: Vec<String>,
    pub position_cache: PerpPositionCache,
    pub order_cache: OrderCache,
}

impl HyperLiquidPrivateReader {


    pub(crate) fn new_with_cache(
        account: Account,
        changes_tx: ChangesTx,
        account_address: Address,
        instrument_mapping: Mapping,
        hip3_dexes: Vec<String>,
        position_cache: PerpPositionCache,
        order_cache: OrderCache,
    ) -> Self {
        Self {
            client: HttpClient::default(),
            account,
            changes_tx,
            account_address,
            mapping: instrument_mapping,
            hip3_dexes,
            position_cache,
            order_cache,
        }
    }

    pub(crate) async fn run_on_reconnect(
        self,
        mut reconnect_rx: broadcast::Receiver<()>,
    ) -> Result<()> {
        let _ = self.sync_state(&self.changes_tx).await;
        loop {
            match reconnect_rx.recv().await {
                Ok(()) => {
                    let _ = self.sync_state(&self.changes_tx).await;
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    warn!(skipped, "[hyperliquid] reconnect channel lagged; resyncing");
                    let _ = self.sync_state(&self.changes_tx).await;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
        Ok(())
    }


    fn hip3_usdc_symbol(dex: &str) -> Symbol {
        Symbol::from(format!("usdc@{dex}").as_str())
    }
}

fn instrument_in_dex(key: &BookKey, dex: Option<&str>) -> bool {
    key.instrument
        .as_str()
        .split_once(':')
        .map(|(prefix, _)| prefix)
        == dex
}

#[async_trait]
impl ExchangePrivateReader for HyperLiquidPrivateReader {
    async fn fetch_open_orders(&self) -> Result<()> {


        let dexes: Vec<Option<&str>> = if self.account.market_type == MarketType::Perp {
            iter::once(None)
                .chain(self.hip3_dexes.iter().map(|d| Some(d.as_str())))
                .collect()
        } else {
            vec![None]
        };

        for dex in dexes {
            let snapshot = self.order_cache.lock().unwrap().begin();
            let mut actions = Vec::new();
            let results = match self
                .client
                .open_orders_for_dex(self.account_address, dex)
                .await
            {
                Ok(results) => results,
                Err(err) => {
                    warn!(?err, dex = ?dex, "open_orders fetch failed");
                    continue;
                }
            };

            for o in results {
                let coin_instrument = rengine_types::Instrument::new(o.coin.as_str());
                if !self
                    .mapping
                    .map_instrument(&self.account.venue, &coin_instrument)
                    .is_ok_and(|details| details.market_type == self.account.market_type)
                {
                    continue;
                }
                let key = BookKey {
                    account: self.account.clone(),
                    instrument: coin_instrument,
                };
                let mut info =
                    OrderInfo::new(o.side.into(), o.limit_px, o.sz, TimeInForce::Unknown);
                if let Some(cloid) = o.cloid {
                    info = info.with_client_order_id(cloid);
                }

                let open_order = OpenOrder {
                    info,
                    original_size: o.sz,
                    is_snapshot: true,
                };
                actions.push(Action::SetOpenOrder(key, o.oid.to_string(), open_order));
            }
            reconcile_orders(
                &self.order_cache,
                &self.changes_tx,
                snapshot,
                actions,
                |key| key.account == self.account && instrument_in_dex(key, dex),
            );
        }

        Ok(())
    }

    async fn fetch_balances(&self) -> Result<Vec<(BalanceKey, Decimal)>> {
        if self.account.market_type == MarketType::Spot {
            let result = self
                .client
                .user_token_balances(self.account_address)
                .await?;

            let balances: Vec<_> = result
                .balances
                .into_iter()
                .filter_map(|balance| {
                    let symbol = match self.mapping.map_symbol(&self.account.venue, &balance.coin) {
                        Ok(symbol) => symbol,
                        Err(err) => {
                            error!(?err);
                            return None;
                        }
                    };

                    let key = BalanceKey {
                        symbol,
                        account: self.account.clone(),
                    };
                    Some((key, balance.total - balance.hold))
                })
                .collect();

            Ok(balances)
        } else {
            let usdc = "USDC".into();
            let canonical_symbol = self
                .mapping
                .map_symbol(&self.account.venue, &usdc)
                .unwrap_or_else(|_| "usdc".into());

            let mut balances: Vec<(BalanceKey, Decimal)> = Vec::new();


            match self
                .client
                .user_state_for_dex(self.account_address, None)
                .await
            {
                Ok(result) => {
                    balances.push((
                        BalanceKey {
                            symbol: canonical_symbol,
                            account: self.account.clone(),
                        },
                        result.withdrawable,
                    ));
                }
                Err(err) => warn!(?err, "canonical clearinghouseState fetch failed"),
            }


            for dex in &self.hip3_dexes {
                match self
                    .client
                    .user_state_for_dex(self.account_address, Some(dex))
                    .await
                {
                    Ok(result) => {
                        balances.push((
                            BalanceKey {
                                symbol: Self::hip3_usdc_symbol(dex),
                                account: self.account.clone(),
                            },
                            result.withdrawable,
                        ));
                    }
                    Err(err) => {
                        warn!(?err, %dex, "hip3 clearinghouseState fetch failed")
                    }
                }
            }

            Ok(balances)
        }
    }

    async fn fetch_trades(&self) -> Result<Vec<(BookKey, Trade)>> {
        let time = Utc::now();
        let mut out: Vec<(BookKey, Trade)> = Vec::new();

        let dexes: Vec<Option<&str>> = if self.account.market_type == MarketType::Perp {
            iter::once(None)
                .chain(self.hip3_dexes.iter().map(|d| Some(d.as_str())))
                .collect()
        } else {
            vec![None]
        };

        for dex in dexes {
            let trades = match self.client.trades_for_dex(self.account_address, dex).await {
                Ok(t) => t,
                Err(err) => {
                    warn!(?err, dex = ?dex, "userFills fetch failed");
                    continue;
                }
            };

            for trade in trades {
                let coin_instrument = rengine_types::Instrument::new(trade.coin.as_str());
                let instrument = self
                    .mapping
                    .map_instrument(&self.account.venue, &coin_instrument)
                    .unwrap_or_else(|_| InstrumentDetails {
                        base: trade.coin.as_str().to_ascii_lowercase().into(),
                        quote: "usdc".into(),
                        market_type: self.account.market_type,
                    });

                let book_key = BookKey {
                    account: self.account.clone(),
                    instrument: coin_instrument,
                };

                if instrument.market_type != self.account.market_type {
                    continue;
                }

                let keep = if self.account.market_type == MarketType::Spot {
                    matches!(trade.dir, Direction::Buy | Direction::Sell)
                } else {
                    !matches!(trade.dir, Direction::Buy | Direction::Sell)
                };

                if keep {
                    out.push((
                        book_key,
                        trade.to_engine_trade(&instrument, self.account.clone(), time),
                    ));
                }
            }
        }

        Ok(out)
    }

    async fn fetch_positions(&self) -> Result<()> {
        if self.account.market_type == MarketType::Spot {
            return Ok(());
        }

        let snapshot = self.position_cache.lock().unwrap().begin();
        let mut successful_dexes = Vec::new();
        let mut rest_rows: Vec<(BookKey, PerpPosition)> = Vec::new();


        let dexes: Vec<Option<&str>> = iter::once(None)
            .chain(self.hip3_dexes.iter().map(|d| Some(d.as_str())))
            .collect();
        let per_dex = join_all(dexes.iter().map(|dex| async move {
            let dex = *dex;
            let user_state = self
                .client
                .user_state_for_dex(self.account_address, dex)
                .await;


            let needs_marks = user_state
                .as_ref()
                .ok()
                .is_some_and(|s| s.asset_positions.iter().any(|p| !p.position.szi.is_zero()));
            let asset_ctxs = if needs_marks {
                self.client.perp_meta_and_asset_ctxs(dex).await.ok()
            } else {
                None
            };
            (dex.map(str::to_string), user_state, asset_ctxs)
        }))
        .await;


        for (dex, user_state, asset_ctxs) in per_dex {
            let result = match user_state {
                Ok(r) => r,
                Err(err) => {
                    warn!(?err, ?dex, "clearinghouseState fetch failed (positions)");
                    continue;
                }
            };

            successful_dexes.push(dex.clone());
            let mark_by_coin: HashMap<String, Decimal> = asset_ctxs
                .map(|ctxs| {
                    ctxs.0
                        .universe
                        .iter()
                        .zip(ctxs.1.iter())
                        .map(|(u, ctx)| (u.name.to_string(), ctx.mark_px))
                        .collect()
                })
                .unwrap_or_default();

            for pos in result.asset_positions {
                let coin = &pos.position.coin;
                let key = BookKey {
                    account: self.account.clone(),
                    instrument: rengine_types::Instrument::new(coin.as_str()),
                };

                let size = pos.position.szi;

                if size.is_zero() {
                    continue;
                }
                let entry_price = pos.position.entry_px.unwrap_or_default();
                let liquidation_price = pos.position.liquidation_px.unwrap_or_default();

                let mark_price = mark_by_coin.get(coin.as_str()).copied().unwrap_or_default();

                rest_rows.push((
                    key,
                    PerpPosition {
                        size,
                        entry_price,
                        mark_price,
                        leverage: Decimal::from(pos.position.leverage.value),
                        liquidation_price,
                        unrealized_pnl: pos.position.unrealized_pnl,
                    },
                ));
            }
        }

        let mut cache = self.position_cache.lock().unwrap();
        let actions = cache
            .reconcile(snapshot, rest_rows, |key| {
                key.account == self.account
                    && successful_dexes
                        .iter()
                        .any(|dex| instrument_in_dex(key, dex.as_deref()))
            })
            .into_iter()
            .map(|(key, position)| Action::SetPerpPosition(key, position.unwrap_or_default()))
            .collect();
        send_changes(&self.changes_tx, actions);

        Ok(())
    }
}
