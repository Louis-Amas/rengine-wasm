use crate::{private::http::PerpPositionCache, types::*, ws::Message};
use anyhow::{bail, Result};
use chrono::Utc;
use rengine_non_wasm_types::{send_changes, ChangesTx};
use rengine_types::{
    Account, Action, BookKey, Mapping, OpenOrder, OrderInfo, PerpPosition, TimeInForce,
};
use rust_decimal::Decimal;
use std::sync::Arc;
use tokio::sync::broadcast;
use tracing::{error, info, warn};

pub(crate) struct HyperLiquidPrivateStreamer {
    account: Account,
    instrument_mapping: Mapping,
    changes_tx: ChangesTx,
    /// Shared cache populated by the REST sync; user-fill deltas are merged
    /// onto these entries before being emitted so strategies never see a
    /// partial `PerpPosition`.
    position_cache: PerpPositionCache,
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
                is_snapshot: true,
            },
        )),
        OrderStatus::Filled => Some(Action::UpdateOpenOrder(key, order.oid.to_string(), size)),
        OrderStatus::Canceled => Some(Action::RemoveOpenOrder(key, order.oid.to_string())),
        _ => None,
    }
}

impl HyperLiquidPrivateStreamer {
    pub(crate) const fn new(
        account: Account,
        instrument_mapping: Mapping,
        changes_tx: ChangesTx,
        position_cache: PerpPositionCache,
    ) -> Self {
        Self {
            account,
            instrument_mapping,
            changes_tx,
            position_cache,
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

        send_changes(&self.changes_tx, results);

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
                let mut last_set: Option<Action> = None;

                for fill in &fills {
                    let instrument = self
                        .instrument_mapping
                        .map_instrument(&self.account.venue, &fill.coin)?;

                    if self.account.market_type != instrument.market_type {
                        continue;
                    }

                    let book_key = BookKey {
                        account: self.account.clone(),
                        instrument: fill.coin.clone(),
                    };

                    let trade = fill.to_engine_trade(&instrument, self.account.clone(), time);
                    trades.push((book_key.clone(), trade));

                    if fill.dir.is_perp() {
                        let value = Self::position_value(fill)?;
                        // Merge against cached REST snapshot. Only `size` is
                        // fresh; mark/leverage/liq_price/upnl carry over from
                        // the last poll. Cache is dropped when size hits 0.
                        let mut cache = self.position_cache.lock().unwrap();
                        let cached = cache.get(&book_key).cloned().unwrap_or_default();
                        let merged = PerpPosition {
                            size: value,
                            entry_price: cached.entry_price,
                            mark_price: cached.mark_price,
                            leverage: cached.leverage,
                            liquidation_price: cached.liquidation_price,
                            unrealized_pnl: if cached.mark_price.is_zero() {
                                Decimal::ZERO
                            } else {
                                value * (cached.mark_price - cached.entry_price)
                            },
                        };
                        if merged.size.is_zero() {
                            cache.remove(&book_key);
                        } else {
                            cache.insert(book_key.clone(), merged.clone());
                        }
                        drop(cache);
                        last_set = Some(Action::SetPerpPosition(book_key, merged));
                    }
                }

                let mut actions = vec![Action::RecordTrades(trades)];
                if let Some(set_position) = last_set {
                    actions.push(set_position);
                }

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
                    warn!(n, "[hyperliquid] private streamer lagged");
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

    #[test]
    fn test_order_updates_action_update_order() {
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

        let Action::UpdateOpenOrder(book_key, id, size) =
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
        assert_eq!(size, dec!(0.5));
    }
}
