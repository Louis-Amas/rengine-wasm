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

/// Per-`BookKey` cache of the last fully-populated [`PerpPosition`] this
/// reader observed. The WS user-fill stream only carries fresh size, so the
/// streamer merges its delta onto the cached snapshot before emitting.
pub(crate) type PerpPositionCache = PositionCache;

pub struct HyperLiquidPrivateReader {
    client: HttpClient,
    account: Account,
    changes_tx: ChangesTx,
    account_address: Address,
    mapping: Mapping,
    /// HIP-3 builder-deployed dex names whose isolated clearinghouse/
    /// openOrders/userFills should be polled alongside the canonical dex.
    hip3_dexes: Vec<String>,
    pub position_cache: PerpPositionCache,
    pub order_cache: OrderCache,
}

impl HyperLiquidPrivateReader {
    /// Convenience constructor that builds a fresh per-reader cache. Used by
    /// tests; production code calls [`Self::new_with_cache`] so the WS
    /// streamer and the polling reader share state.
    #[cfg(test)]
    pub(crate) fn new(
        account: Account,
        changes_tx: ChangesTx,
        account_address: Address,
        instrument_mapping: Mapping,
        hip3_dexes: Vec<String>,
    ) -> Self {
        Self::new_with_cache(
            account,
            changes_tx,
            account_address,
            instrument_mapping,
            hip3_dexes,
            Default::default(),
            Default::default(),
        )
    }

    /// Like [`Self::new`] but allows the caller to inject a pre-built cache —
    /// used by [`crate::private::HyperLiquidPrivate`] so the WS streamer and
    /// the two `HyperLiquidPrivateReader` clones it owns all see the same
    /// merge state.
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

    /// HIP-3 dexes keep their USDC in isolated clearinghouses. Using the
    /// plain "USDC" key for every dex would make them overwrite each other
    /// on every poll, so we namespace each balance by the dex.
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
        // Canonical perp dex + each configured HIP-3 dex: each has its own
        // order book, so we must ask per-dex. Spot accounts only have the
        // canonical book.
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
                if !self
                    .mapping
                    .map_instrument(&self.account.venue, &o.coin)
                    .is_ok_and(|details| details.market_type == self.account.market_type)
                {
                    continue;
                }
                let key = BookKey {
                    account: self.account.clone(),
                    instrument: o.coin.clone(),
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

            // Canonical perp dex.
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

            // Each HIP-3 dex has its own isolated USDC balance; namespace
            // them so they don't overwrite the canonical entry or each
            // other.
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
                let instrument = self
                    .mapping
                    .map_instrument(&self.account.venue, &trade.coin)
                    .unwrap_or_else(|_| InstrumentDetails {
                        base: trade.coin.as_str().to_ascii_lowercase().into(),
                        quote: "usdc".into(),
                        market_type: self.account.market_type,
                    });

                let book_key = BookKey {
                    account: self.account.clone(),
                    instrument: trade.coin.clone(),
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

        // Each dex's clearinghouseState + asset-ctxs roundtrip is independent,
        // so we parallelize over the dex list. With N HIP-3 dexes this turns
        // 2N sequential awaits into 2N concurrent ones — roughly an N-fold
        // tail-latency improvement when the venue has multiple dexes
        // configured.
        let dexes: Vec<Option<&str>> = iter::once(None)
            .chain(self.hip3_dexes.iter().map(|d| Some(d.as_str())))
            .collect();
        let per_dex = join_all(dexes.iter().map(|dex| async move {
            let dex = *dex;
            let user_state = self
                .client
                .user_state_for_dex(self.account_address, dex)
                .await;
            // `perp_meta_and_asset_ctxs` is only useful when there's at least
            // one non-flat position to attach a mark to — short-circuit when
            // the user has nothing open on this dex.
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

        // `asset_positions` is keyed by the HIP-3 dex-prefixed coin name,
        // so positions across dexes never collide.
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
                    instrument: coin.clone(),
                };

                let size = pos.position.szi;

                if size.is_zero() {
                    continue;
                }
                let entry_price = pos.position.entry_px.unwrap_or_default();
                let liquidation_price = pos.position.liquidation_px.unwrap_or_default();
                // Missing risk metadata must not hide a real exposure.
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

#[cfg(test)]
mod test {
    use crate::private::http::HyperLiquidPrivateReader;
    use alloy::primitives::address;
    use rengine_interfaces::ExchangePrivateReader;
    use rengine_types::{Mapping, MappingInner};
    use tokio::{net::TcpListener, sync::mpsc::unbounded_channel, task::JoinHandle};

    async fn fixture_server(responses: Vec<(u16, serde_json::Value)>) -> (String, JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            for (status, value) in responses {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buf = [0; 4096];
                loop {
                    let n = socket.read(&mut buf).await.unwrap();
                    assert!(n > 0);
                    request.extend_from_slice(&buf[..n]);
                    if request.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let body = value.to_string();
                let response = format!("HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        (url, handle)
    }

    #[tokio::test]
    async fn http_empty_snapshots_clear_only_successful_dex_and_repair_position() {
        use super::*;
        use rust_decimal_macros::dec;
        let (url, server) = fixture_server(vec![
            (200, serde_json::json!([])),
            (500, serde_json::json!({"error":"dex unavailable"})),
            // Positions are fetched concurrently, so use the canonical dex only below.
            (
                200,
                serde_json::json!({"assetPositions":[],"withdrawable":"100"}),
            ),
        ])
        .await;
        let (tx, mut rx) = unbounded_channel();
        let account: Account = "hyperliquid|perp|test".parse().unwrap();
        let mut reader = HyperLiquidPrivateReader::new(
            account.clone(),
            tx,
            Address::ZERO,
            Mapping::default(),
            vec!["xyz".into()],
        );
        reader.client = HttpClient::with_test_url(url);
        let canonical = BookKey {
            account: account.clone(),
            instrument: "ETH".into(),
        };
        let other_dex = BookKey {
            account,
            instrument: "xyz:XYZ".into(),
        };
        let order = OpenOrder {
            info: OrderInfo::new(
                rengine_types::Side::Bid,
                dec!(100),
                dec!(1),
                TimeInForce::PostOnly,
            ),
            original_size: dec!(1),
            is_snapshot: false,
        };
        reader
            .order_cache
            .lock()
            .unwrap()
            .insert((canonical.clone(), "1".into()), order.clone());
        reader
            .order_cache
            .lock()
            .unwrap()
            .insert((other_dex.clone(), "2".into()), order);
        reader.fetch_open_orders().await.unwrap();
        assert!(
            matches!(&rx.try_recv().unwrap()[0], Action::RemoveOpenOrder(k, id) if k == &canonical && id == "1")
        );
        assert!(reader
            .order_cache
            .lock()
            .unwrap()
            .contains_key(&(other_dex.clone(), "2".into())));
        assert!(rx.try_recv().is_err());
        reader.hip3_dexes.clear();
        reader.position_cache.lock().unwrap().insert(
            canonical.clone(),
            PerpPosition {
                size: dec!(1),
                ..Default::default()
            },
        );
        reader.position_cache.lock().unwrap().insert(
            other_dex.clone(),
            PerpPosition {
                size: dec!(2),
                ..Default::default()
            },
        );
        reader.fetch_positions().await.unwrap();
        assert!(
            matches!(&rx.try_recv().unwrap()[0], Action::SetPerpPosition(k, p) if k == &canonical && p.size.is_zero())
        );
        assert!(reader
            .position_cache
            .lock()
            .unwrap()
            .contains_key(&other_dex));
        server.await.unwrap();
    }

    #[tokio::test]
    #[ignore]
    async fn test_fetch_trades() {
        let (tx, _rx) = unbounded_channel();

        let account = "hyperliquid|perp|account".parse().unwrap();
        let addr = address!("0xa6F1eF0733FC462627f280053040f5f47D7fA0c6");
        let toml_str = r#"
[instrument_mapping.hyperliquid.ETH]
base = "eth"
quote = "usd"
marketType = "perp"

[instrument_mapping.hyperliquid."@151"]
base = "eth"
quote = "usd"
marketType = "spot"

[token_mapping]
"#;

        let mapping: MappingInner =
            toml::from_str(toml_str).expect("should deserialize InstrumentMapping from TOML");
        let mapping = Mapping::new(mapping);

        let client = HyperLiquidPrivateReader::new(account, tx, addr, mapping, Vec::new());

        let trades = client.fetch_trades().await.unwrap();

        println!("{trades:?}");
    }

    #[tokio::test]
    #[ignore]
    async fn test_fetch_balances() {
        let (tx, _rx) = unbounded_channel();

        let account = "hyperliquid|perp|account".parse().unwrap();
        let addr = address!("0xa6F1eF0733FC462627f280053040f5f47D7fA0c6");
        let toml_str = r#"
[instrument_mapping.hyperliquid.ETH]
base = "eth"
quote = "usd"
marketType = "perp"

[instrument_mapping.hyperliquid."@151"]
base = "eth"
quote = "usd"
marketType = "spot"

[token_mapping]
"#;

        let mapping: MappingInner =
            toml::from_str(toml_str).expect("should deserialize InstrumentMapping from TOML");
        let mapping = Mapping::new(mapping);

        let client = HyperLiquidPrivateReader::new(account, tx, addr, mapping, Vec::new());

        let balances = client.fetch_balances().await.unwrap();

        println!("{balances:?}");
    }
}
