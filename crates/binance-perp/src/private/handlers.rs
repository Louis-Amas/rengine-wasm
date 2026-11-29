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


        let (cached_mark, cached_leverage, cached_liq) = cache
            .get(&key)
            .map(|p| (p.mark_price, p.leverage, p.liquidation_price))
            .unwrap_or_default();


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


            cache.insert(key.clone(), merged.clone());
        }
        actions.push(Action::SetPerpPosition(key, merged));
    }

    actions
}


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
