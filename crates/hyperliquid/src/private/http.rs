use crate::{http::HttpClient, types::Direction};
use alloy::primitives::Address;
use anyhow::Result;
use async_trait::async_trait;
use chrono::Utc;
use futures::future::join_all;
use rengine_interfaces::ExchangePrivateReader;
use rengine_non_wasm_types::{send_changes, ChangesTx};
use rengine_types::{
    Account, Action, BalanceKey, BookKey, InstrumentDetails, Mapping, MarketType, OpenOrder,
    OrderInfo, PerpPosition, Symbol, TimeInForce, Trade,
};
use rust_decimal::Decimal;
use std::{
    collections::{HashMap, HashSet},
    iter,
    sync::{Arc, Mutex},
};
use tokio::sync::broadcast;
use tracing::{error, warn};

/// Per-`BookKey` cache of the last fully-populated [`PerpPosition`] this
/// reader observed. The WS user-fill stream only carries fresh size, so the
/// streamer merges its delta onto the cached snapshot before emitting.
pub(crate) type PerpPositionCache = Arc<Mutex<HashMap<BookKey, PerpPosition>>>;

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
            Arc::new(Mutex::new(HashMap::new())),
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
    ) -> Self {
        Self {
            client: HttpClient::default(),
            account,
            changes_tx,
            account_address,
            mapping: instrument_mapping,
            hip3_dexes,
            position_cache,
        }
    }

    pub(crate) async fn run_on_reconnect(
        self,
        mut reconnect_rx: broadcast::Receiver<()>,
    ) -> Result<()> {
        while reconnect_rx.recv().await.is_ok() {
            let _ = self.sync_state(&self.changes_tx).await;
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

#[async_trait]
impl ExchangePrivateReader for HyperLiquidPrivateReader {
    async fn fetch_open_orders(&self) -> Result<()> {
        let mut actions: Vec<Action> = Vec::new();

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
                let key = BookKey {
                    account: self.account.clone(),
                    instrument: o.coin.clone(),
                };
                let size = o.sz;
                let mut info =
                    OrderInfo::new(o.side.into(), o.limit_px, o.sz, TimeInForce::Unknown);
                if let Some(cloid) = o.cloid {
                    info = info.with_client_order_id(cloid);
                }

                let open_order = OpenOrder {
                    info,
                    original_size: size,
                    is_snapshot: false,
                };
                actions.push(Action::SetOpenOrder(key, o.oid.to_string(), open_order));
            }
        }

        send_changes(&self.changes_tx, actions);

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

        // REST is authoritative only for the slow-changing fields the WS
        // user-fill stream doesn't carry: `mark_price`, `liquidation_price`,
        // `leverage`. WS is authoritative for `size`, `entry_price`,
        // `unrealized_pnl`. Without this split, an in-flight REST request
        // could race a WS fill — the venue's snapshot was taken before the
        // fill, so applying it wholesale would clobber the post-fill size
        // with a stale one (neither venue exposes a sequence number to
        // disambiguate).
        //
        // We collect what REST sees into `rest_rows` outside the lock, then
        // under the lock we merge REST's slow fields onto whatever WS has
        // written and drop cache rows the venue no longer reports.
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

                // For an open position the venue must publish entry,
                // liquidation, and a mark. Skip on missing fields so we
                // don't pollute the cache with zeros; the next poll retries.
                // Size==0 with missing fields are flat slots and silently
                // ignored.
                let Some(entry_price) = pos.position.entry_px else {
                    if !size.is_zero() {
                        warn!(%coin, "skipping position update: missing entry_px");
                    }
                    continue;
                };
                let Some(liquidation_price) = pos.position.liquidation_px else {
                    if !size.is_zero() {
                        warn!(%coin, "skipping position update: missing liquidation_px");
                    }
                    continue;
                };
                let Some(mark_price) = mark_by_coin.get(coin.as_str()).copied() else {
                    if !size.is_zero() {
                        warn!(
                            %coin,
                            "skipping position update: coin missing from perp_meta_and_asset_ctxs",
                        );
                    }
                    continue;
                };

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

        // Merge REST's slow fields onto the cache. For each REST row:
        //
        // - If the cache already has the key (WS has been writing fills),
        //   preserve WS's `size` / `entry_price` / `unrealized_pnl`; refresh
        //   `mark_price` / `liquidation_price` / `leverage` from REST.
        // - Otherwise, insert the REST row wholesale — first-time observation.
        //
        // The emitted action carries the post-merge value, so strategies see
        // the same struct that's in the cache.
        let actions = {
            let mut cache = self.position_cache.lock().unwrap();
            // Use references — no per-row clone for the keyset; `retain`
            // borrows the cache key, so this is enough.
            let rest_keys: HashSet<&BookKey> = rest_rows.iter().map(|(k, _)| k).collect();
            cache.retain(|k, _| rest_keys.contains(k));
            drop(rest_keys);

            let mut actions = Vec::with_capacity(rest_rows.len());
            for (key, rest) in rest_rows {
                let merged = match cache.get(&key) {
                    Some(ws) => PerpPosition {
                        size: ws.size,
                        entry_price: ws.entry_price,
                        unrealized_pnl: ws.unrealized_pnl,
                        mark_price: rest.mark_price,
                        liquidation_price: rest.liquidation_price,
                        leverage: rest.leverage,
                    },
                    None => rest,
                };
                // One clone is unavoidable here: the cache needs lasting
                // ownership for the next merge, and the action payload
                // moves the value out. Clone the smaller one (merged) into
                // the cache and let the key go through unchanged into the
                // action.
                cache.insert(key.clone(), merged.clone());
                actions.push(Action::SetPerpPosition(key, merged));
            }
            actions
        };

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
    use tokio::sync::mpsc::unbounded_channel;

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
