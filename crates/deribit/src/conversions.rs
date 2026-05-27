//! Shared converters from Deribit account objects to engine `Action`s /
//! `Trade`s. Used by both the REST readers and the WS streamers so the two
//! paths produce identical engine state.

use crate::{
    instrument,
    types::{DeribitOpenOrder, DeribitPosition, DeribitUserTrade},
};
use chrono::{TimeZone, Utc};
use rengine_types::{
    Account, Action, BookKey, Decimal, Instrument, Mapping, OpenOrder, OrderInfo, PerpPosition,
    Side, Symbol, TimeInForce, Timestamp, Trade,
};

/// `"buy"` -> bid, anything else -> ask.
pub(crate) fn side_of(direction: &str) -> Side {
    if direction.eq_ignore_ascii_case("buy") {
        Side::Bid
    } else {
        Side::Ask
    }
}

/// Map Deribit's `time_in_force` (+ `post_only`) onto the engine enum.
pub(crate) fn tif_of(raw: Option<&str>, post_only: bool) -> TimeInForce {
    if post_only {
        return TimeInForce::PostOnly;
    }
    match raw {
        Some("immediate_or_cancel" | "fill_or_kill") => TimeInForce::ImmediateOrCancel,
        Some("good_til_cancelled" | "good_til_day") => TimeInForce::GoodUntilCancelled,
        _ => TimeInForce::Unknown,
    }
}

/// `true` when an order should be treated as live (kept in the book).
fn is_live(order_state: Option<&str>) -> bool {
    // REST `get_open_orders` omits the field — those are live by definition.
    order_state.is_none_or(|s| matches!(s, "open" | "untriggered"))
}

/// Engine action for an order update: keep it in the book, or drop it when the
/// venue reports it filled / cancelled / rejected.
pub(crate) fn open_order_action(account: &Account, order: DeribitOpenOrder) -> Action {
    let key = BookKey {
        account: account.clone(),
        instrument: order.instrument_name.as_str().into(),
    };
    if !is_live(order.order_state.as_deref()) {
        return Action::RemoveOpenOrder(key, order.order_id);
    }
    let mut info = OrderInfo::new(
        side_of(&order.direction),
        order.price.unwrap_or(Decimal::ZERO),
        order.amount,
        tif_of(order.time_in_force.as_deref(), order.post_only),
    );
    if let Some(label) = order.label.filter(|l| !l.is_empty()) {
        info = info.with_client_order_id(label.as_str().into());
    }
    Action::SetOpenOrder(
        key,
        order.order_id,
        OpenOrder {
            info,
            original_size: order.amount,
            is_snapshot: false,
        },
    )
}

/// Engine action for a position snapshot.
pub(crate) fn position_action(account: &Account, pos: &DeribitPosition) -> Action {
    let key = BookKey {
        account: account.clone(),
        instrument: pos.instrument_name.as_str().into(),
    };
    Action::SetPerpPosition(
        key,
        PerpPosition {
            size: pos.size,
            entry_price: pos.average_price.unwrap_or(Decimal::ZERO),
            mark_price: pos.mark_price.unwrap_or(Decimal::ZERO),
            leverage: pos.leverage.unwrap_or(Decimal::ZERO),
            liquidation_price: pos.estimated_liquidation_price.unwrap_or(Decimal::ZERO),
            unrealized_pnl: pos.floating_profit_loss.unwrap_or(Decimal::ZERO),
        },
    )
}

/// Build a keyed engine [`Trade`] from a Deribit user trade. `base`/`quote`
/// come from the mapping when known, else fall back to the settlement
/// currency vs `usd`.
pub(crate) fn trade_tuple(
    account: &Account,
    mapping: &Mapping,
    trade: &DeribitUserTrade,
    received_at: Timestamp,
) -> (BookKey, Trade) {
    let native: Instrument = trade.instrument_name.as_str().into();
    let (base, quote) = match mapping.map_instrument(&account.venue, &native) {
        Ok(details) => (details.base, details.quote),
        Err(_) => (
            instrument::currency_of(&trade.instrument_name)
                .as_str()
                .into(),
            Symbol::from("usd"),
        ),
    };
    let emitted_at = Utc
        .timestamp_millis_opt(trade.timestamp)
        .single()
        .map(Timestamp::from)
        .unwrap_or_else(Timestamp::now);
    let fee_symbol: Symbol = trade
        .fee_currency
        .clone()
        .unwrap_or_else(|| instrument::currency_of(&trade.instrument_name))
        .to_lowercase()
        .as_str()
        .into();
    let engine_trade = Trade {
        emitted_at,
        received_at,
        order_id: instrument::stable_i64(&trade.order_id),
        trade_id: trade
            .trade_seq
            .unwrap_or_else(|| instrument::stable_i64(&trade.trade_id)),
        account: account.clone(),
        base,
        quote,
        side: side_of(&trade.direction),
        market_type: account.market_type,
        price: trade.price,
        size: trade.amount,
        fee: trade.fee.unwrap_or(Decimal::ZERO),
        fee_symbol,
    };
    (
        BookKey {
            account: account.clone(),
            instrument: native,
        },
        engine_trade,
    )
}
