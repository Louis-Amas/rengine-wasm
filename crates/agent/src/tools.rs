use crate::{wake::WakePlan, Config};
use anyhow::{bail, ensure, Context, Result};
use parking_lot::Mutex;
use rengine_non_wasm_types::snapshots::{Snapshot, SnapshotClient};
use rengine_types::{
    BalanceKey, BookKey, Decimal, ExecutionRequest, ExecutionType, Instrument, OrderActions,
    OrderInfo, OrderReference, Side, TimeInForce, VenueBookKey,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::Read,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};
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

const OPENING_ACK_GRACE: Duration = Duration::from_secs(120);

#[derive(Default)]
struct Submitted {
    notional: Decimal,
    orders: HashMap<String, (PlaceOrder, String)>,
    opening: Option<OpeningReservation>,
}

struct OpeningReservation {
    instrument: Instrument,
    side: Side,
    client_order_id: String,
    submitted_at: Instant,
    observed_at: Option<Instant>,
}

fn portfolio_flat(state: &Snapshot) -> bool {
    state
        .positions
        .values()
        .all(|position| position.size == Decimal::ZERO)
        && state.open_orders.values().all(HashMap::is_empty)
}

impl Submitted {
    /// A read begun before submission/observation cannot reconcile a newer
    /// reservation. Queue acceptance is not an exchange acknowledgement or
    /// rejection, so an unacknowledged submission stays reserved until
    /// OPENING_ACK_GRACE has passed with a flat account.
    fn observe(&mut self, state: &Snapshot, read_started: Instant) {
        let Some(reservation) = &mut self.opening else {
            return;
        };
        if read_started <= reservation.submitted_at {
            return;
        }
        if let Some(observed_at) = reservation.observed_at {
            if read_started > observed_at && portfolio_flat(state) {
                self.opening = None;
            }
            return;
        }
        let exposure = state.positions.iter().any(|(key, position)| {
            key.instrument == reservation.instrument
                && match reservation.side {
                    Side::Bid => position.size > Decimal::ZERO,
                    Side::Ask => position.size < Decimal::ZERO,
                }
        });
        let open_order = state.open_orders.values().any(|orders| {
            orders.values().any(|order| {
                order
                    .client_order_id
                    .as_ref()
                    .is_some_and(|id| id.as_str() == reservation.client_order_id)
            })
        });
        if exposure || open_order {
            reservation.observed_at = Some(Instant::now());
        } else if read_started > reservation.submitted_at + OPENING_ACK_GRACE
            && portfolio_flat(state)
        {
            // Never seen as an order or position and the account is still
            // flat well after submission: the exchange rejected it (the
            // engine only logs rejections). Resting orders stay visible.
            tracing::warn!(client_order_id = %reservation.client_order_id,
                "opening reservation released: never acknowledged, account flat");
            self.opening = None;
        }
    }

    fn reservation_status(&self) -> Value {
        match &self.opening {
            None => json!({"status":"none"}),
            Some(reservation) => json!({
                "status": if reservation.observed_at.is_some() { "observed_waiting_for_flat" } else { "unresolved" },
                "instrument": reservation.instrument,
                "side": reservation.side,
                "client_order_id": reservation.client_order_id,
            }),
        }
    }
}

#[derive(Clone)]
pub(crate) struct TradingTools {
    pub config: Config,
    pub snapshots: SnapshotClient,
    pub requests: UnboundedSender<ExecutionRequest>,
    pub wake_plan: Arc<Mutex<Option<WakePlan>>>,
    pub wake_context: Arc<Mutex<Value>>,
    submitted: Arc<Mutex<Submitted>>,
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
        snapshots: SnapshotClient,
        requests: UnboundedSender<ExecutionRequest>,
    ) -> Self {
        Self {
            config,
            snapshots,
            requests,
            wake_plan: Arc::new(Mutex::new(None)),
            wake_context: Arc::new(Mutex::new(json!({"reason":"startup"}))),
            submitted: Arc::new(Mutex::new(Submitted::default())),
        }
    }

    /// A turn gets an immutable configuration snapshot; lifetime accounting and
    /// wake state remain shared even if an old tool future is still unwinding.
    pub(crate) fn reconfigure(&self, config: Config) -> Result<Self> {
        self.config.validate_reload(&config)?;
        Ok(Self {
            config,
            ..self.clone()
        })
    }

    pub(crate) fn schedule_next(&self, plan: WakePlan) -> Result<Value> {
        plan.validate(&self.config)?;
        let result = json!({"status":"scheduled", "plan":plan,
            "fallback_secs":self.config.interval_secs, "min_wake_secs":self.config.min_wake_secs});
        *self.wake_plan.lock() = Some(plan);
        Ok(result)
    }

    fn public_context(&self) -> Result<Value> {
        let path = self
            .config
            .public_context_file
            .as_ref()
            .context("not configured")?;
        let mut bytes = Vec::new();
        std::fs::File::open(path)?
            .take(65_537)
            .read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= 65_536, "public context exceeds 64KiB");
        let context: Value = serde_json::from_slice(&bytes)?;
        ensure!(
            context["schema_version"] == 1,
            "unsupported public context schema"
        );
        let fetched = context["fetched_at_ms"]
            .as_u64()
            .context("missing context timestamp")?;
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_millis();
        ensure!(
            now.checked_sub(u128::from(fetched))
                .is_some_and(|age| age <= 180_000),
            "public context is stale or from the future"
        );
        ensure!(context["markets"].is_object(), "missing context markets");
        Ok(context)
    }

    pub(crate) async fn snapshot(&self) -> Result<Value> {
        let read_started = Instant::now();
        let mut state = self
            .snapshots
            .read(&self.config.account, &self.config.instruments)
            .await
            .context("engine snapshot unavailable; retry snapshot")?;
        let (submitted_notional, reservation) = {
            let mut submitted = self.submitted.lock();
            submitted.observe(&state, read_started);
            (submitted.notional, submitted.reservation_status())
        };
        let account_positions = json!(state.positions);
        let account_open_orders = json!(state.open_orders);
        let snapshot_at_ms = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_millis();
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
                    state.book.remove(&public_key),
                    state
                        .orderbooks
                        .get(&public_key)
                        .map(|book| book.received_at_ms),
                    state.market_specs.remove(&public_key),
                    state.positions.remove(&private_key),
                    state.open_orders.remove(&private_key),
                )
            })
            .collect();
        // Move the already-scoped view into JSON; do not clone it a second time.
        let balances = state.balances;
        let mut indicators = state.indicators;
        if self.config.require_directional_readiness {
            let prefixes: Vec<_> = self
                .config
                .instruments
                .iter()
                .filter_map(|instrument| instrument.as_str().strip_suffix("/usdc-perp"))
                .map(|market| format!("dm_{market}_"))
                .collect();
            indicators.retain(|key, _| prefixes.iter().any(|prefix| key.starts_with(prefix)));
        }
        let service_health = state.service_health;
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
        let mut snapshot = json!({
            "snapshot_at_ms": snapshot_at_ms,
            "wake_context": self.wake_context.lock().clone(),
            "scheduling": {"fallback_secs":self.config.interval_secs,
                "min_wake_secs":self.config.min_wake_secs, "poll_ms":self.config.wake_poll_ms,
                "pending_plan": self.wake_plan.lock().clone()},
            "account": account,
            "markets": markets,
            "account_positions": account_positions,
            "account_open_orders": account_open_orders,
            "balances": balances,
            "indicators": indicators,
            "service_health": service_health,
            "public_context": self.config.public_context_file.as_ref().map(|_| {
                self.public_context().unwrap_or_else(|error| json!({"status":"unavailable", "error":error.to_string()}))
            }),
            "allow_trading": self.config.allow_trading,
            "entries_permitted": self.entries_permitted(),
            "submitted_notional": submitted_notional,
            "opening_reservation": reservation,
            "max_leverage": self.config.max_leverage,
            "max_position_risk_fraction": self.config.max_position_risk_fraction,
            "ai_led_entries": self.config.ai_led_entries,
            "max_order_notional": self.config.max_order_notional,
            "max_total_notional": self.config.max_total_notional,
        });
        // NanoCode caps tool output at ~48KB. Bound the pretty-printed form too,
        // retaining account/risk data and source provenance rather than letting
        // the backend silently cut the middle out of the portfolio.
        while serde_json::to_string_pretty(&snapshot)?.len() > 40_000 {
            let sources = snapshot["public_context"]["sources"]
                .as_object_mut()
                .context("snapshot exceeds output budget; no orders should be submitted")?;
            let largest = sources
                .iter()
                .flat_map(|(source, value)| {
                    ["items", "events_next_31_days"]
                        .into_iter()
                        .filter_map(move |field| {
                            value[field]
                                .as_array()
                                .filter(|items| !items.is_empty())
                                .map(|_| (source.clone(), field, value[field].to_string().len()))
                        })
                })
                .max_by_key(|(_, _, bytes)| *bytes)
                .context("snapshot core exceeds output budget; no orders should be submitted")?;
            let source = sources.get_mut(&largest.0).unwrap();
            source[largest.1].as_array_mut().unwrap().pop();
            let omitted = source["snapshot_items_omitted"].as_u64().unwrap_or(0);
            source["snapshot_items_omitted"] = json!(omitted + 1);
            snapshot["public_context"]["output_truncated"] = json!(true);
            snapshot["public_context"]["partial"] = json!(true);
        }
        Ok(snapshot)
    }

    pub(crate) async fn place(&self, order: PlaceOrder) -> Result<Value> {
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
        let equity_risk = self.config.max_leverage.is_some();
        let protected_exit = equity_risk && order.reduce_only;
        ensure!(
            protected_exit || notional <= self.config.max_order_notional,
            "per-order notional limit exceeded"
        );

        if !order.reduce_only && self.config.public_context_file.is_some() {
            let context = self.public_context()?;
            let market = &context["markets"][order.instrument.as_str()];
            ensure!(
                market["status"] == "ok" && market["eligible"] == true,
                "market is not eligible in public liquidity context"
            );
        }

        // Wait for an owned snapshot before taking any agent bookkeeping lock.
        // The crank never waits for this consumer or shares its mutexes.
        // Reservations include queued/in-flight orders, not just exchange snapshots.
        let indicators =
            if !order.reduce_only && (self.config.require_directional_readiness || equity_risk) {
                let market = order
                    .instrument
                    .as_str()
                    .strip_suffix("/usdc-perp")
                    .context("directional trial requires a USDC perpetual")?;
                [
                    "version",
                    "ready",
                    "asof_ms",
                    "horizon_ms",
                    "direction",
                    "stop_bps",
                ]
                .into_iter()
                .map(|field| format!("dm_{market}_{field}").into())
                .collect()
            } else {
                Vec::new()
            };
        let read_started = Instant::now();
        let state = self
            .snapshots
            .read_order(&self.config.account, &order.instrument, indicators)
            .await
            .context("engine snapshot unavailable; retry order")?;
        let mut submitted = self.submitted.lock();
        submitted.observe(&state, read_started);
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
            protected_exit || total <= self.config.max_total_notional,
            "process-lifetime submitted-notional budget exhausted"
        );
        if equity_risk {
            if order.reduce_only {
                let position = state
                    .positions
                    .get(&BookKey {
                        account: self.config.account.clone(),
                        instrument: order.instrument.clone(),
                    })
                    .context("reduce-only requires an existing opposing position")?;
                ensure!(
                    match order.side {
                        Side::Bid => position.size < Decimal::ZERO,
                        Side::Ask => position.size > Decimal::ZERO,
                    },
                    "reduce-only requires an existing opposing position"
                );
                ensure!(
                    order.size <= position.size.abs(),
                    "reduce-only size exceeds remaining position"
                );
            } else {
                ensure!(
                    submitted.opening.is_none(),
                    "opening reservation unresolved or awaiting flat portfolio"
                );
                ensure!(
                    portfolio_flat(&state),
                    "new entry requires a flat account with no open orders"
                );
            }
        }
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
        if !order.reduce_only && (self.config.require_directional_readiness || equity_risk) {
            let market = order
                .instrument
                .as_str()
                .strip_suffix("/usdc-perp")
                .context("directional trial requires a USDC perpetual")?;
            let indicator = |field: &str| {
                state
                    .indicators
                    .get(format!("dm_{market}_{field}").as_str())
                    .copied()
                    .context("market directional indicator is missing")
            };
            let age = Decimal::from(now as u64) - indicator("asof_ms")?;
            ensure!(
                indicator("version")? == Decimal::from(2)
                    && indicator("ready")? == Decimal::ONE
                    && (Decimal::ZERO..=Decimal::from(360_000)).contains(&age)
                    && (Decimal::from(14_340_000)..=Decimal::from(14_460_000))
                        .contains(&indicator("horizon_ms")?),
                "market directional indicators are cold, stale or incompatible"
            );
            if let (Some(leverage), Some(risk)) = (
                self.config.max_leverage,
                self.config.max_position_risk_fraction,
            ) {
                ensure!(
                    self.config.ai_led_entries
                        || indicator("direction")?
                            == match order.side {
                                Side::Bid => Decimal::ONE,
                                Side::Ask => -Decimal::ONE,
                            },
                    "directional indicator direction does not match order side"
                );
                let stop_bps = indicator("stop_bps")?;
                ensure!(
                    (Decimal::from(75)..=Decimal::from(250)).contains(&stop_bps),
                    "directional stop_bps must be in 75..=250"
                );
                let equity = *state
                    .balances
                    .get(&BalanceKey {
                        account: self.config.account.clone(),
                        symbol: "usdc".into(),
                    })
                    .context("positive USDC balance required for flat equity")?;
                ensure!(
                    equity > Decimal::ZERO,
                    "positive USDC balance required for flat equity"
                );
                let leverage_cap = equity
                    .checked_mul(leverage)
                    .context("equity leverage overflow")?;
                let risk_cap = equity
                    .checked_mul(risk)
                    .and_then(|risk| risk.checked_div(stop_bps / Decimal::from(10_000)))
                    .context("equity stop risk overflow")?;
                ensure!(
                    notional <= leverage_cap,
                    "flat-equity leverage cap exceeded"
                );
                ensure!(notional <= risk_cap, "flat-equity stop risk cap exceeded");
            }
        }
        let bid = book.bids.first().context("empty bid book")?.price;
        let ask = book.asks.first().context("empty ask book")?.price;
        ensure!(bid > Decimal::ZERO && ask >= bid, "invalid order book");
        if !order.reduce_only && self.config.public_context_file.is_some() {
            let mid = bid
                .checked_add((ask - bid) / Decimal::from(2))
                .context("mid price overflow")?;
            ensure!(
                (ask - bid) / mid <= Decimal::new(5, 4),
                "entry spread exceeds 5bps"
            );
            for (levels, side) in [(&book.bids, Side::Bid), (&book.asks, Side::Ask)] {
                let depth = levels
                    .iter()
                    .filter(|level| match side {
                        Side::Bid => level.price >= mid * Decimal::new(999, 3),
                        Side::Ask => level.price <= mid * Decimal::new(1001, 3),
                    })
                    .try_fold(Decimal::ZERO, |total, level| {
                        ensure!(
                            level.size >= Decimal::ZERO && level.price > Decimal::ZERO,
                            "invalid depth level"
                        );
                        total
                            .checked_add(
                                level
                                    .price
                                    .checked_mul(level.size)
                                    .context("depth overflow")?,
                            )
                            .context("depth overflow")
                    })?;
                ensure!(
                    depth >= Decimal::from(5000),
                    "entry depth below 5000 USDC within 10bps"
                );
            }
        }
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
        if equity_risk && !order.reduce_only {
            // Install before sending while holding the same mutex used by all
            // turns. Even a failed/ambiguous send fails closed until reconciled.
            submitted.opening = Some(OpeningReservation {
                instrument: order.instrument.clone(),
                side: order.side,
                client_order_id: client_order_id.clone(),
                submitted_at: Instant::now(),
                observed_at: None,
            });
        }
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
