use crate::{wake::WakePlan, Config};
use anyhow::{bail, ensure, Context, Result};
use parking_lot::{Mutex, RwLock};
use rengine_types::{
    BookKey, Decimal, ExecutionRequest, ExecutionType, Instrument, OrderActions, OrderInfo,
    OrderReference, Side, State, TimeInForce, VenueBookKey,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Arc, time::SystemTime};
use tokio::sync::mpsc::UnboundedSender;

/// Only these arguments come from the model. The account and limits belong to the host.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct PlaceOrder {
    pub request_id: String,
    pub instrument: Instrument,
    pub side: Side,
    pub price: Decimal,
    pub size: Decimal,
    #[serde(default)]
    pub reduce_only: bool,
}

#[derive(Default)]
struct Submitted {
    notional: Decimal,
    orders: HashMap<String, (PlaceOrder, String)>,
}

pub(crate) struct TradingTools {
    pub config: Config,
    pub state: Arc<RwLock<State>>,
    pub requests: UnboundedSender<ExecutionRequest>,
    pub wake_plan: Mutex<Option<WakePlan>>,
    pub wake_context: Mutex<Value>,
    submitted: Mutex<Submitted>,
}

impl TradingTools {
    pub(crate) fn entries_permitted(&self) -> bool {
        let Some(path) = &self.config.trading_permit_file else {
            return true;
        };
        #[derive(Deserialize)]
        struct Permit {
            allow_entries: bool,
            valid_until_ms: u128,
        }
        let permit = std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Permit>(&bytes).ok());
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|time| time.as_millis())
            .unwrap_or(u128::MAX);
        permit.is_some_and(|permit| {
            permit.allow_entries
                && permit
                    .valid_until_ms
                    .checked_sub(now)
                    .is_some_and(|remaining| remaining > 0 && remaining <= 30_000)
        })
    }

    pub(crate) fn new(
        config: Config,
        state: Arc<RwLock<State>>,
        requests: UnboundedSender<ExecutionRequest>,
    ) -> Self {
        Self {
            config,
            state,
            requests,
            wake_plan: Mutex::new(None),
            wake_context: Mutex::new(json!({"reason":"startup"})),
            submitted: Mutex::new(Submitted::default()),
        }
    }

    pub(crate) fn schedule_next(&self, plan: WakePlan) -> Result<Value> {
        plan.validate(&self.config)?;
        let result = json!({"status":"scheduled", "plan":plan,
            "fallback_secs":self.config.interval_secs, "min_wake_secs":self.config.min_wake_secs});
        *self.wake_plan.lock() = Some(plan);
        Ok(result)
    }

    pub(crate) fn snapshot(&self) -> Result<Value> {
        let snapshot_at_ms = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_millis();
        let state = self
            .state
            .try_read()
            .context("engine state is busy; retry snapshot")?;
        let account = &self.config.account;
        let markets: Vec<_> = self
            .config
            .instruments
            .iter()
            .map(|instrument| {
                let public_key = VenueBookKey {
                    venue: account.venue.clone(),
                    instrument: instrument.clone(),
                };
                let private_key = BookKey {
                    account: account.clone(),
                    instrument: instrument.clone(),
                };
                (
                    instrument.clone(),
                    state.book.get(&public_key).cloned(),
                    state
                        .orderbooks
                        .get(&public_key)
                        .map(|book| book.received_at_ms),
                    state.market_specs.get(&public_key).cloned(),
                    state.positions.get(&private_key).cloned(),
                    state.open_orders.get(&private_key).cloned(),
                )
            })
            .collect();
        let balances: HashMap<_, _> = state
            .balances
            .iter()
            .filter(|(key, _)| &key.account == account)
            .map(|(key, value)| (key.clone(), *value))
            .collect();
        let indicators = state.indicators.clone();
        let service_health = state.service_health.clone();
        // Copy under a short read lock; JSON encoding must not hold up crank writes.
        drop(state);
        let markets: Vec<_> = markets
            .into_iter()
            .map(|(instrument, book, time, spec, position, orders)| {
                json!({
                    "instrument": instrument,
                    "top_book": book,
                    "book_received_at_ms": time,
                    "market_spec": spec,
                    "position": position,
                    "open_orders": orders,
                })
            })
            .collect();
        Ok(json!({
            "snapshot_at_ms": snapshot_at_ms,
            "wake_context": self.wake_context.lock().clone(),
            "scheduling": {"fallback_secs":self.config.interval_secs,
                "min_wake_secs":self.config.min_wake_secs, "poll_ms":self.config.wake_poll_ms,
                "pending_plan": self.wake_plan.lock().clone()},
            "account": account,
            "markets": markets,
            "balances": balances,
            "indicators": indicators,
            "service_health": service_health,
            "allow_trading": self.config.allow_trading,
            "entries_permitted": self.entries_permitted(),
            "submitted_notional": self.submitted.lock().notional,
            "max_order_notional": self.config.max_order_notional,
            "max_total_notional": self.config.max_total_notional,
        }))
    }

    pub(crate) fn place(&self, order: PlaceOrder) -> Result<Value> {
        ensure!(self.config.allow_trading, "trading is disabled by the host");
        ensure!(
            order.reduce_only || self.entries_permitted(),
            "new entries paused: supervisor permit is missing, expired or revoked"
        );
        ensure!(
            self.config.instruments.contains(&order.instrument),
            "instrument is not allowed"
        );
        ensure!(
            !order.request_id.is_empty() && order.request_id.len() <= 64,
            "request_id must contain 1–64 bytes"
        );
        ensure!(
            order.price > Decimal::ZERO && order.size > Decimal::ZERO,
            "price and size must be positive"
        );
        let notional = order
            .price
            .checked_mul(order.size)
            .context("order notional overflow")?;
        ensure!(
            notional <= self.config.max_order_notional,
            "per-order notional limit exceeded"
        );

        // Never wait for the crank's write lock on an async runtime worker.
        // Reservations include queued/in-flight orders, not just exchange snapshots.
        let state = self
            .state
            .try_read()
            .context("engine state is busy; retry order")?;
        let mut submitted = self.submitted.lock();
        if let Some((previous, client_order_id)) = submitted.orders.get(&order.request_id) {
            ensure!(
                previous == &order,
                "request_id was already used for a different order"
            );
            return Ok(
                json!({"status": "queued", "client_order_id": client_order_id, "duplicate": true}),
            );
        }
        let total = submitted
            .notional
            .checked_add(notional)
            .context("total notional overflow")?;
        ensure!(
            total <= self.config.max_total_notional,
            "process-lifetime submitted-notional budget exhausted"
        );
        ensure!(
            state
                .balances
                .keys()
                .any(|key| key.account == self.config.account),
            "account has no balance snapshot yet"
        );
        let key = VenueBookKey {
            venue: self.config.account.venue.clone(),
            instrument: order.instrument.clone(),
        };
        let spec = state
            .market_specs
            .get(&key)
            .context("market specification is not available")?;
        ensure!(
            spec.market_type == self.config.account.market_type
                && spec.contract_size == Decimal::ONE,
            "only matching unit-contract markets are supported"
        );
        ensure!(
            order.size >= spec.min_size && order.price >= spec.min_price,
            "order below market minimum"
        );
        ensure!(
            spec.size_increment > Decimal::ZERO && spec.price_increment > Decimal::ZERO,
            "invalid market increments"
        );
        ensure!(
            order.size.checked_rem(spec.size_increment) == Some(Decimal::ZERO),
            "size is not aligned to market increment"
        );
        ensure!(
            order.price.checked_rem(spec.price_increment) == Some(Decimal::ZERO),
            "price is not aligned to market increment"
        );
        ensure!(
            spec.min_notional.is_none_or(|min| notional >= min),
            "order below minimum notional"
        );
        let book = state
            .orderbooks
            .get(&key)
            .context("timestamped order book is not available")?;
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_millis();
        let age = now
            .checked_sub(u128::from(book.received_at_ms))
            .context("order book timestamp is in the future")?;
        ensure!(
            age <= u128::from(self.config.max_book_age_secs) * 1000,
            "order book is stale"
        );
        let bid = book.bids.first().context("empty bid book")?.price;
        let ask = book.asks.first().context("empty ask book")?.price;
        ensure!(bid > Decimal::ZERO && ask >= bid, "invalid order book");
        let reference = match order.side {
            Side::Bid => ask,
            Side::Ask => bid,
        };
        let deviation = order
            .price
            .checked_sub(reference)
            .and_then(|v| v.abs().checked_div(reference))
            .context("price deviation overflow")?;
        ensure!(
            deviation <= self.config.max_price_deviation_bps / Decimal::from(10_000),
            "limit price is too far from the current book"
        );

        let client_order_id = format!("0x{}", uuid::Uuid::new_v4().simple());
        let tif = if order.reduce_only {
            TimeInForce::ReduceOnly
        } else {
            TimeInForce::ImmediateOrCancel
        };
        let info = OrderInfo::new(order.side, order.price, order.size, tif)
            .with_client_order_id(client_order_id.as_str().into());
        self.requests
            .send(ExecutionRequest::Orderbook(OrderActions::BulkPost((
                self.config.account.clone(),
                vec![(order.instrument.clone(), info)],
                ExecutionType::Unmanaged,
            ))))
            .context("engine execution channel is closed")?;
        submitted.notional = total;
        submitted
            .orders
            .insert(order.request_id.clone(), (order, client_order_id.clone()));
        Ok(json!({"status": "queued", "client_order_id": client_order_id, "duplicate": false}))
    }

    pub(crate) fn cancel(&self, client_order_id: &str) -> Result<Value> {
        ensure!(self.config.allow_trading, "trading is disabled by the host");
        let submitted = self.submitted.lock();
        let Some((order, _)) = submitted
            .orders
            .values()
            .find(|(_, id)| id == client_order_id)
        else {
            bail!("only orders submitted by this agent process may be cancelled");
        };
        self.requests
            .send(ExecutionRequest::Orderbook(OrderActions::BulkCancel((
                self.config.account.clone(),
                vec![(
                    order.instrument.clone(),
                    OrderReference::ClientOrderId(client_order_id.into()),
                )],
                ExecutionType::Unmanaged,
            ))))
            .context("engine execution channel is closed")?;
        // Never refund the budget: queue acceptance is not cancellation confirmation.
        Ok(json!({"status": "queued", "client_order_id": client_order_id}))
    }
}
