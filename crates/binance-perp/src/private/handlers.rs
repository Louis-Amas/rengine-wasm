use crate::private::types::{
    AccountUpdateData, BinanceExecutionType, BinanceOrderStatus, OrderTradeUpdateData,
};
use chrono::{DateTime, TimeZone, Utc};
use rengine_non_wasm_types::reconciliation::SnapshotCache;
use rengine_types::{
    identifiers::{Account, BalanceKey, BookKey},
    order::{OpenOrder, OrderInfo},
    position::PerpPosition,
    primitive::{MarketType, Timestamp},
    state::Action,
    trade::Trade,
    Decimal, Instrument, Mapping, Symbol,
};

/// Handle account update events (balance and position updates).
///
/// `position_cache` is the per-reader merge buffer (see
/// [`crate::private::http::PerpPositionCache`]). The WS frame only carries
/// `size` / `entry_price` / `unrealized_pnl`, so we read the cached entry
/// (seeded by the last REST sync), overlay the fresh fields, and emit the
/// merged `PerpPosition`. Strategies never see partial fields.
pub fn handle_account_update(
    _event_time: DateTime<Utc>,
    update_data: AccountUpdateData,
    account: Account,
    cache: &mut SnapshotCache<BookKey, PerpPosition>,
) -> Vec<Action> {
    let mut actions = vec![];

    for bal in update_data.balances {
        let symbol: Symbol = bal.asset.to_string().into();

        let key = BalanceKey {
            account: account.clone(),
            symbol,
        };
        actions.push(Action::SetBalance(key, bal.wallet_balance));
    }

    for pos in update_data.positions {
        let exchange_symbol: Instrument = pos.symbol.clone().into();
        let key = BookKey {
            account: account.clone(),
            instrument: exchange_symbol,
        };

        // Merge the WS delta against the cached REST snapshot. The cache
        // entry carries the last `mark_price` / `liquidation_price` /
        // `leverage` we saw — between REST polls those stay frozen, which
        // is documented on `PerpPosition`. The lock is held only by tokio
        // tasks (WS handler + REST poller), never by the crank loop, so
        // it's off the strategy hot path. If size moves to zero, the
        // engine deletes the state entry.
        // Read the cached scalars by copy — Decimal is Copy — instead of
        // cloning the whole struct just to drop the borrow.
        let (cached_mark, cached_leverage, cached_liq) = cache
            .get(&key)
            .map(|p| (p.mark_price, p.leverage, p.liquidation_price))
            .unwrap_or_default();
        // When `cached_mark` is zero we haven't seen a REST snapshot yet
        // (or the venue just opened the position). Without a basis for the
        // slow-changing fields, emit zeros for all three consistently
        // instead of mixing a zero mark with a stale leverage / liq.
        // WS-authoritative fields (size, entry, uPnL) are still correct.
        let have_rest_snapshot = !cached_mark.is_zero();
        let merged = PerpPosition {
            size: pos.position_amount,
            entry_price: pos.entry_price,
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
            unrealized_pnl: pos.unrealized_pnl,
        };
        if merged.size.is_zero() {
            cache.remove(&key);
        } else {
            // One clone unavoidable: the action payload takes ownership and
            // the cache needs its own copy for the next merge.
            cache.insert(key.clone(), merged.clone());
        }
        actions.push(Action::SetPerpPosition(key, merged));
    }

    actions
}

/// Handle order and trade update events
pub fn handle_order_trade_update(
    _event_time: DateTime<Utc>,
    order: OrderTradeUpdateData,
    account: Account,
    mapping: &Mapping,
) -> Vec<Action> {
    let mut actions = vec![];

    let exchange_symbol: Instrument = order.symbol.clone().into();

    let book_key = BookKey {
        account: account.clone(),
        instrument: exchange_symbol.clone(),
    };

    // Handle Order Update
    let order_info = OrderInfo::new(
        order.side.clone().into(),
        order.original_price,
        (order.original_quantity - order.accumulated_filled_quantity).max(Decimal::ZERO),
        order.time_in_force.into(),
    )
    .with_client_order_id(order.client_order_id.clone().into());

    let open_order = OpenOrder {
        info: order_info,
        original_size: order.original_quantity,
        is_snapshot: false,
    };

    match order.order_status {
        BinanceOrderStatus::New | BinanceOrderStatus::PartiallyFilled => {
            actions.push(Action::SetOpenOrder(
                book_key.clone(),
                order.order_id.to_string(),
                open_order,
            ));
        }
        BinanceOrderStatus::Filled
        | BinanceOrderStatus::Canceled
        | BinanceOrderStatus::Expired
        | BinanceOrderStatus::ExpiredInMatch => {
            actions.push(Action::RemoveOpenOrder(
                book_key.clone(),
                order.order_id.to_string(),
            ));
        }
    }

    // Handle Trade
    if order.execution_type == BinanceExecutionType::Trade {
        if let Ok(details) = mapping.map_instrument(&account.venue, &exchange_symbol) {
            let emitted_at = chrono::Utc
                .timestamp_millis_opt(order.trade_time.timestamp_millis())
                .single()
                .map(rengine_types::Timestamp::from)
                .unwrap_or_else(rengine_types::Timestamp::now);

            let trade = Trade {
                emitted_at,
                received_at: Timestamp::now(),
                order_id: order.order_id as i64,
                trade_id: order.trade_id as i64,
                account,
                base: details.base.clone(),
                quote: details.quote,
                side: order.side.into(),
                market_type: MarketType::Perp,
                price: order.last_filled_price,
                size: order.last_filled_quantity,
                fee: order.commission.unwrap_or_default(),
                fee_symbol: order.commission_asset.unwrap_or_default().into(),
            };
            actions.push(Action::RecordTrades(vec![(book_key, trade)]));
        } else {
            tracing::error!("Failed to map instrument {}", exchange_symbol);
        }
    }

    actions
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::private::http::PerpPositionCache;
    use crate::private::types::{BinanceMarginType, BinancePosition, BinancePositionSide};
    use chrono::TimeZone;
    use rengine_types::{primitive::MarketType as RengineMarketType, AccountId, Venue};
    use rust_decimal_macros::dec;

    #[test]
    fn partial_fill_tracks_remaining_quantity_then_terminal_events_remove() {
        let payload = serde_json::json!({"s":"ETHUSDT","c":"client","S":"BUY","o":"LIMIT","f":"GTC",
            "q":"2","p":"100","sp":"0","x":"TRADE","X":"PARTIALLY_FILLED","i":42,
            "l":"0.5","z":"0.5","L":"100","N":"USDT","n":"0","T":1000,"t":1,"m":true});
        let order: OrderTradeUpdateData = serde_json::from_value(payload).unwrap();
        let actions =
            handle_order_trade_update(Utc::now(), order.clone(), account(), &Mapping::default());
        assert!(
            matches!(&actions[0], Action::SetOpenOrder(_, id, order) if id == "42" && order.info.size == dec!(1.5) && order.original_size == dec!(2))
        );
        for status in [
            BinanceOrderStatus::Filled,
            BinanceOrderStatus::Canceled,
            BinanceOrderStatus::Expired,
            BinanceOrderStatus::ExpiredInMatch,
        ] {
            let mut order = order.clone();
            order.order_status = status;
            let actions =
                handle_order_trade_update(Utc::now(), order, account(), &Mapping::default());
            assert!(matches!(&actions[0], Action::RemoveOpenOrder(_, id) if id == "42"));
        }
    }

    fn account() -> Account {
        Account {
            venue: Venue::from("binance"),
            market_type: RengineMarketType::Perp,
            account_id: AccountId::from("bot"),
        }
    }

    fn ws_position(
        symbol: &str,
        amount: Decimal,
        entry: Decimal,
        upnl: Decimal,
    ) -> BinancePosition {
        BinancePosition {
            symbol: symbol.into(),
            position_amount: amount,
            entry_price: entry,
            unrealized_pnl: upnl,
            margin_type: BinanceMarginType::Cross,
            isolated_wallet: Decimal::ZERO,
            position_side: BinancePositionSide::Both,
        }
    }

    /// `ACCOUNT_UPDATE` with a non-empty cache should emit a fully-populated
    /// `PerpPosition` action that takes the WS deltas for `size` /
    /// `entry_price` / `unrealized_pnl` and carries the rest from cache.
    /// Strategies see the merged struct, never partial fields.
    #[test]
    fn account_update_merges_against_cache() {
        let cache: PerpPositionCache = Default::default();
        // Seed the cache as if a prior REST sync populated mark/liq.
        let key = BookKey {
            account: account(),
            instrument: Instrument::from("ETHUSDT"),
        };
        cache.lock().unwrap().insert(
            key,
            PerpPosition {
                size: dec!(0.5),
                entry_price: dec!(2900),
                mark_price: dec!(3000),
                leverage: dec!(2),
                liquidation_price: dec!(2500),
                unrealized_pnl: dec!(50),
            },
        );

        let update = AccountUpdateData {
            balances: vec![],
            positions: vec![ws_position("ETHUSDT", dec!(1), dec!(3001), dec!(-1))],
        };
        let now = chrono::Utc.timestamp_millis_opt(0).single().unwrap();
        let actions = handle_account_update(now, update, account(), &mut cache.lock().unwrap());
        let position = match actions.into_iter().next().unwrap() {
            Action::SetPerpPosition(_, p) => p,
            other => panic!("expected SetPerpPosition, got {other:?}"),
        };
        // Fresh fields override:
        assert_eq!(position.size, dec!(1));
        assert_eq!(position.entry_price, dec!(3001));
        assert_eq!(position.unrealized_pnl, dec!(-1));
        // Cached fields preserved:
        assert_eq!(position.mark_price, dec!(3000));
        assert_eq!(position.liquidation_price, dec!(2500));
    }

    /// Going to size 0 should drop the cache entry so the next REST sync
    /// starts from a clean slate.
    #[test]
    fn account_update_clears_cache_on_flat() {
        let cache: PerpPositionCache = Default::default();
        let key = BookKey {
            account: account(),
            instrument: Instrument::from("ETHUSDT"),
        };
        cache.lock().unwrap().insert(
            key,
            PerpPosition {
                size: dec!(1),
                entry_price: dec!(3000),
                mark_price: dec!(3000),
                leverage: dec!(5),
                liquidation_price: dec!(2500),
                unrealized_pnl: dec!(0),
            },
        );

        let update = AccountUpdateData {
            balances: vec![],
            positions: vec![ws_position(
                "ETHUSDT",
                Decimal::ZERO,
                Decimal::ZERO,
                Decimal::ZERO,
            )],
        };
        let now = chrono::Utc.timestamp_millis_opt(0).single().unwrap();
        let _ = handle_account_update(now, update, account(), &mut cache.lock().unwrap());
        assert!(cache.lock().unwrap().is_empty());
    }
}
