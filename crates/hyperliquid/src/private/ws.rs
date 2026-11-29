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
        instrument: rengine_types::Instrument::new(order.coin.as_str()),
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


                match self.instrument_mapping.map_instrument(
                    &self.account.venue,
                    &rengine_types::Instrument::new(order.order.coin.as_str()),
                ) {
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


                let mut cache = self.position_cache.lock().unwrap();

                for fill in &fills {
                    let coin_instrument = rengine_types::Instrument::new(fill.coin.as_str());
                    let Ok(instrument) = self
                        .instrument_mapping
                        .map_instrument(&self.account.venue, &coin_instrument)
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
                        instrument: coin_instrument,
                    };

                    let trade = fill.to_engine_trade(&instrument, self.account.clone(), time);
                    trades.push((book_key.clone(), trade));

                    if fill.dir.is_perp() {
                        let value = Self::position_value(fill)?;


                        let (cached_entry, cached_mark, cached_leverage, cached_liq) = cache
                            .get(&book_key)
                            .map(|p| (p.entry_price, p.mark_price, p.leverage, p.liquidation_price))
                            .unwrap_or_default();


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
