use crate::{private::http::PerpPositionCache, types::*, ws::Message};
use anyhow::{bail, Result};
use chrono::Utc;
use rengine_non_wasm_types::reconciliation::{send_order_changes, OrderCache};
use rengine_non_wasm_types::{send_changes, ChangesTx};
use rengine_types::{
    Account, Action, BookKey, Mapping, OpenOrder, OrderInfo, PerpPosition, TimeInForce,
};
use rust_decimal::Decimal;
use std::{
    collections::{HashSet, VecDeque},
    sync::{Arc, Mutex},
};
use tokio::sync::broadcast;
use tracing::{error, info, warn};

pub(crate) struct HyperLiquidPrivateStreamer {
    account: Account,
    instrument_mapping: Mapping,
    changes_tx: ChangesTx,
    position_cache: PerpPositionCache,
    order_cache: OrderCache,
    seen_fills: Mutex<(HashSet<u64>, VecDeque<u64>)>,
    reconnect_tx: broadcast::Sender<()>,
}

fn order_update_to_action(account: Account, order: OrderUpdate) -> Option<Action> {
    let status = order.status;
    let order = order.order;
    let size = order.sz;
    let key = BookKey {
        account,
        instrument: order.coin,
    };

    match status {
        OrderStatus::Open => Some(Action::SetOpenOrder(
            key,
            order.oid.to_string(),
            OpenOrder {
                info: OrderInfo {
                    side: order.side.into(),
                    price: order.limit_px,
                    size,
                    tif: TimeInForce::Unknown,
                    client_order_id: order.cloid,
                    order_type: Default::default(),
                },
                original_size: order.orig_sz,
                is_snapshot: false,
            },
        )),
        OrderStatus::Filled
        | OrderStatus::Canceled
        | OrderStatus::MarginCanceled
        | OrderStatus::Rejected => Some(Action::RemoveOpenOrder(key, order.oid.to_string())),
        OrderStatus::Triggered | OrderStatus::Unknown => None,
    }
}

fn entry_after_fill(start: Decimal, end: Decimal, entry: Decimal, price: Decimal) -> Decimal {
    if end.is_zero() {
        Decimal::ZERO
    } else if start.is_zero() || start.is_sign_positive() != end.is_sign_positive() {
        price
    } else if entry.is_zero() {
        Decimal::ZERO
    } else if end.abs() > start.abs() {
        (start.abs() * entry + (end.abs() - start.abs()) * price) / end.abs()
    } else {
        entry
    }
}

impl HyperLiquidPrivateStreamer {
    pub(crate) fn new(
        account: Account,
        instrument_mapping: Mapping,
        changes_tx: ChangesTx,
        position_cache: PerpPositionCache,
        order_cache: OrderCache,
        reconnect_tx: broadcast::Sender<()>,
    ) -> Self {
        Self {
            account,
            instrument_mapping,
            changes_tx,
            position_cache,
            order_cache,
            seen_fills: Default::default(),
            reconnect_tx,
        }
    }

    fn handle_order_updates(&self, updates: OrderUpdates) -> Result<()> {
        let results: Vec<Action> = updates
            .data
            .into_iter()
            .filter(|order| {
                // why: same wallet may stream both spot + perp on shared ws;
                // each streamer must only emit actions for instruments matching its account
                match self
                    .instrument_mapping
                    .map_instrument(&self.account.venue, &order.order.coin)
                {
                    Ok(details) => details.market_type == self.account.market_type,
                    Err(_) => false,
                }
            })
            .filter_map(|order| order_update_to_action(self.account.clone(), order))
            .collect();

        send_order_changes(&self.order_cache, &self.changes_tx, results);

        Ok(())
    }

    fn position_value(trade: &Trade) -> Result<Decimal> {
        match trade.dir {
            Direction::OpenLong | Direction::CloseShort | Direction::ShortGreaterLong => {
                Ok(trade.start_position + trade.sz)
            }
            Direction::CloseLong | Direction::OpenShort | Direction::LongGreaterShort => {
                Ok(trade.start_position - trade.sz)
            }
            _ => bail!("couldn't decode position dir {:?}", trade.dir),
        }
    }

    fn handle_user(&self, user: User) -> Result<()> {
        match user.data {
            UserData::Fills(fills) => {
                if fills.is_empty() {
                    return Ok(());
                }

                let time = Utc::now();
                let mut trades = Vec::with_capacity(fills.len());
                let mut position_actions = Vec::new();
                // Publish under the cache lock so HTTP cannot enqueue an older
                // position after this batch, or vice versa.
                let mut cache = self.position_cache.lock().unwrap();

                for fill in &fills {
                    let Ok(instrument) = self
                        .instrument_mapping
                        .map_instrument(&self.account.venue, &fill.coin)
                    else {
                        continue;
                    };

                    if self.account.market_type != instrument.market_type {
                        continue;
                    }

                    let mut seen = self.seen_fills.lock().unwrap();
                    if !seen.0.insert(fill.tid) {
                        continue;
                    }
                    seen.1.push_back(fill.tid);
                    if seen.1.len() > 100_000 {
                        if let Some(old) = seen.1.pop_front() {
                            seen.0.remove(&old);
                        }
                    }
                    drop(seen);

                    let book_key = BookKey {
                        account: self.account.clone(),
                        instrument: fill.coin.clone(),
                    };

                    let trade = fill.to_engine_trade(&instrument, self.account.clone(), time);
                    trades.push((book_key.clone(), trade));

                    if fill.dir.is_perp() {
                        let value = Self::position_value(fill)?;
                        // Merge against cached REST snapshot. Only `size` is
                        // and cost basis come from fills; mark/leverage/liq_price
                        // carry over from the last poll. The lock is held
                        // exclusively by tokio tasks (WS handler + REST
                        // poller) — never by the crank loop — so it's not
                        // on the strategy hot path.

                        // Read the cached scalars by copy (Decimal is Copy)
                        // instead of cloning the whole struct — keeps the
                        // critical section to just the fields we need.
                        let (cached_entry, cached_mark, cached_leverage, cached_liq) = cache
                            .get(&book_key)
                            .map(|p| (p.entry_price, p.mark_price, p.leverage, p.liquidation_price))
                            .unwrap_or_default();
                        // Without a REST snapshot we have no basis for any of
                        // mark/leverage/liq — emit zeros for all three
                        // consistently instead of mixing fields with a zero
                        // mark. WS-authoritative fields (size, entry from
                        // cache when available) remain meaningful.
                        let known_entry = cache
                            .get(&book_key)
                            .filter(|p| p.size == fill.start_position)
                            .map(|_| cached_entry)
                            .unwrap_or_default();
                        let entry =
                            entry_after_fill(fill.start_position, value, known_entry, fill.px);
                        let have_rest_snapshot = !cached_mark.is_zero();
                        let merged = PerpPosition {
                            size: value,
                            entry_price: entry,
                            mark_price: cached_mark,
                            leverage: if have_rest_snapshot {
                                cached_leverage
                            } else {
                                Decimal::ZERO
                            },
                            liquidation_price: if have_rest_snapshot {
                                cached_liq
                            } else {
                                Decimal::ZERO
                            },
                            unrealized_pnl: if have_rest_snapshot && !entry.is_zero() {
                                value * (cached_mark - entry)
                            } else {
                                Decimal::ZERO
                            },
                        };
                        if merged.size.is_zero() {
                            cache.remove(&book_key);
                        } else {
                            // One clone unavoidable: the action payload
                            // takes ownership and the cache needs its own
                            // copy for the next merge.
                            cache.insert(book_key.clone(), merged.clone());
                        }
                        position_actions.push(Action::SetPerpPosition(book_key, merged));
                    }
                }

                let mut actions = vec![Action::RecordTrades(trades)];
                actions.extend(position_actions);

                send_changes(&self.changes_tx, actions);
            }
            UserData::Funding(funding) => {
                info!(?funding, "received funding");
            }
        }
        Ok(())
    }

    pub(crate) async fn handle_connection(
        self,
        mut receiver: broadcast::Receiver<Arc<Message>>,
    ) -> Result<()> {
        loop {
            match receiver.recv().await {
                Ok(msg) => match &*msg {
                    Message::OrderUpdates(updates) => {
                        if let Err(err) = self.handle_order_updates(updates.clone()) {
                            warn!(?err);
                        }
                    }
                    Message::User(user) => {
                        if let Err(err) = self.handle_user(user.clone()) {
                            warn!(?err);
                        }
                    }
                    Message::Unknown
                    | Message::Pong
                    | Message::SubscriptionResponse
                    | Message::Error { .. }
                    | Message::Post(_) => {}
                    _ => {
                        error!(?msg, "couldn't handle message");
                    }
                },
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    warn!(n, "[hyperliquid] private streamer lagged; requesting REST resync");
                    let _ = self.reconnect_tx.send(());
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        private::ws::order_update_to_action,
        types::{BasicOrder, HyperLiquidSide, OrderStatus, OrderUpdate},
    };
    use rengine_types::{Account, Action, BookKey, MarketType};
    use rust_decimal_macros::dec;
    use tokio::sync::mpsc::unbounded_channel;

    #[test]
    fn fill_cost_basis_covers_open_add_reduce_close_and_flip() {
        use super::entry_after_fill as entry;
        assert_eq!(entry(dec!(0), dec!(2), dec!(0), dec!(100)), dec!(100));
        assert_eq!(entry(dec!(2), dec!(3), dec!(100), dec!(130)), dec!(110));
        assert_eq!(entry(dec!(3), dec!(1), dec!(110), dec!(140)), dec!(110));
        assert_eq!(entry(dec!(1), dec!(0), dec!(110), dec!(140)), dec!(0));
        assert_eq!(entry(dec!(1), dec!(-2), dec!(110), dec!(140)), dec!(140));
        assert_eq!(entry(dec!(-2), dec!(-3), dec!(100), dec!(130)), dec!(110));
        assert_eq!(entry(dec!(-3), dec!(-1), dec!(110), dec!(80)), dec!(110));
        assert_eq!(entry(dec!(-1), dec!(2), dec!(110), dec!(80)), dec!(80));
        assert_eq!(entry(dec!(1), dec!(2), dec!(0), dec!(100)), dec!(0));
    }

    #[test]
    fn multi_market_fills_emit_every_position_and_duplicates_do_not_change_entry() {
        use super::*;
        let account: Account = "hyperliquid|perp|test".parse().unwrap();
        let mapping = rengine_types::MappingInner::from_venue_parts(
            "hyperliquid".into(),
            ["BTC", "ETH"]
                .into_iter()
                .map(|coin| {
                    (
                        coin.into(),
                        rengine_types::InstrumentDetails {
                            base: coin.to_lowercase().into(),
                            quote: "usd".into(),
                            market_type: MarketType::Perp,
                        },
                    )
                })
                .collect(),
            Default::default(),
        );
        let (tx, mut rx) = unbounded_channel();
        let (reconnect_tx, _) = tokio::sync::broadcast::channel(4);
        let streamer = HyperLiquidPrivateStreamer::new(
            account,
            rengine_types::Mapping::new(mapping),
            tx,
            Default::default(),
            Default::default(),
            reconnect_tx,
        );
        let fills: Vec<Trade> = ["BTC", "ETH"].into_iter().enumerate().map(|(id, coin)| serde_json::from_value(serde_json::json!({
            "coin":coin,"side":"B","px":"100","sz":"2","time":1000,"hash":"offline",
            "startPosition":"0","dir":"Open Long","closedPnl":"0","oid":id,"crossed":false,"fee":"0","tid":id
        })).unwrap()).collect();
        let user = User {
            data: UserData::Fills(fills),
        };
        streamer.handle_user(user.clone()).unwrap();
        let actions = rx.try_recv().unwrap();
        let positions: Vec<_> = actions
            .iter()
            .filter_map(|a| {
                if let Action::SetPerpPosition(k, p) = a {
                    Some((k, p))
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(positions.len(), 2);
        assert_ne!(positions[0].0.instrument, positions[1].0.instrument);
        assert!(positions
            .iter()
            .all(|(_, p)| p.size == dec!(2) && p.entry_price == dec!(100)));
        streamer.handle_user(user).unwrap();
        assert!(!rx
            .try_recv()
            .unwrap()
            .iter()
            .any(|a| matches!(a, Action::SetPerpPosition(..))));
    }

    #[test]
    fn filled_event_removes_order_even_with_nonzero_reported_size() {
        let order = OrderUpdate {
            order: BasicOrder {
                coin: "ETH".into(),
                side: HyperLiquidSide::Bid,
                sz: dec!(0.5),
                oid: 0,
                // cloid: None,
                orig_sz: dec!(1),
                limit_px: dec!(4000),
                cloid: None,
                // timestamp: 0,
            },
            status: OrderStatus::Filled,
            // status_timestamp: 0,
        };

        let account = Account {
            venue: "test".into(),
            account_id: "test".into(),
            market_type: MarketType::Spot,
        };

        let Action::RemoveOpenOrder(book_key, id) =
            order_update_to_action(account.clone(), order).unwrap()
        else {
            panic!("not a filled order");
        };

        assert_eq!(
            book_key,
            BookKey {
                account,
                instrument: "ETH".into(),
            }
        );
        assert_eq!(id, 0.to_string());
    }
}
