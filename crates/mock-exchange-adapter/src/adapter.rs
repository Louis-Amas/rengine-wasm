//! Rengine-side adapter over a running `mock-exchange`.
//!
//! The adapter takes rengine's `Account` + `Mapping` + `ChangesTx`, converts
//! rengine domain calls into mock-exchange HTTP requests, and streams mock-exchange
//! WebSocket events back out as rengine `Action`s on the shared changes channel.

use crate::conversions::{
    market_type_from_mock, mock_market_from_details, order_type_to_mock, resolve_mock_market,
    side_from_mock, side_to_mock, tif_from_mock,
};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use mock_exchange::{
    client::{CancelOutcome, ExchangeClient},
    types::{
        Balance as MockBalance, BookData as MockBookData, BookLevel as MockBookLevel,
        FundingData as MockFundingData, MarketType as MockMarketType, ModifyOrder,
        Order as MockWireOrder, OrderStatus as MockOrderStatus, OrderType as MockOrderType,
        PlaceOrder, PositionMetrics as MockPositionMetrics, Trade as MockTrade,
    },
    ws::AccountMessage,
    PUBLIC_TRADE_ACCOUNT,
};
use rengine_interfaces::{ExchangeExecution, ExchangePrivateReader, PublicExchangeReader};
use rengine_non_wasm_types::{send_changes, ChangesTx, DEFAULT_L2_MAX_DEPTH};
use rengine_types::{
    Account, Action, BalanceKey, BookKey, BulkCancelResult, BulkCancelStatus, BulkModifyResult,
    BulkModifyStatus, BulkPostResult, BulkPostStatus, Decimal, ExecutionResult, Instrument,
    InstrumentDetails, Level, Mapping, MarketSpec, OpenOrder, OrderBook, OrderInfo, OrderReference,
    OrderbookResults, PerpPosition, Symbol, Timestamp, TimestampedData, TopBookUpdate, Trade,
    Venue, VenueBookKey,
};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::TcpStream, sync::watch, task::JoinHandle, time::sleep};
use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};
use tracing::{debug, error, info, warn};

const HANDSHAKE_SETTLE: Duration = Duration::from_millis(50);

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedState {
    Connecting,
    Connected,
    Reconnecting,
}

#[derive(Default)]
struct OrderRegistryInner {
    cloid_to_oid: HashMap<String, u64>,
    oid_to_cloid: HashMap<u64, String>,
    known_orders: HashMap<BookKey, HashSet<String>>,
    seen_trades: HashSet<(String, u64)>,
}

#[derive(Default)]
struct OrderRegistry {
    inner: Mutex<OrderRegistryInner>,
}

impl OrderRegistry {
    fn insert(&self, oid: u64, cloid: Option<String>) {
        if let Some(cloid) = cloid {
            let mut inner = self.inner.lock().unwrap();
            inner.cloid_to_oid.insert(cloid.clone(), oid);
            inner.oid_to_cloid.insert(oid, cloid);
        }
    }

    fn insert_open_order(&self, book_key: BookKey, oid: u64, cloid: Option<String>) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(cloid) = cloid {
            inner.cloid_to_oid.insert(cloid.clone(), oid);
            inner.oid_to_cloid.insert(oid, cloid);
        }
        inner
            .known_orders
            .entry(book_key)
            .or_default()
            .insert(oid.to_string());
    }

    fn remove_open_order(&self, book_key: &BookKey, oid: u64, cloid: &Option<String>) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(ids) = inner.known_orders.get_mut(book_key) {
            ids.remove(&oid.to_string());
        }
        inner.oid_to_cloid.remove(&oid);
        if let Some(cloid) = cloid {
            inner.cloid_to_oid.remove(cloid);
        }
    }

    fn clear_orders_for_reconnect(&self) -> Vec<Action> {
        let mut inner = self.inner.lock().unwrap();
        let mut removals = Vec::new();
        for (key, ids) in inner.known_orders.drain() {
            removals.extend(
                ids.into_iter()
                    .map(|id| Action::RemoveOpenOrder(key.clone(), id)),
            );
        }
        inner.cloid_to_oid.clear();
        inner.oid_to_cloid.clear();
        removals
    }

    fn record_trade_if_new(&self, account: String, tid: u64) -> bool {
        self.inner.lock().unwrap().seen_trades.insert((account, tid))
    }

    fn oid_for_cloid(&self, cloid: &str) -> Option<u64> {
        self.inner.lock().unwrap().cloid_to_oid.get(cloid).copied()
    }
}

#[derive(Debug, Clone)]
pub struct SubscriptionSpec {
    pub account: Account,
    pub instruments: Vec<Instrument>,
}

pub struct MockExchangeAdapter {
    pub executor: Arc<MockExchangeExecutor>,
    pub private_reader: Arc<MockExchangePrivateReader>,
    pub public_reader: Arc<MockExchangePublicReader>,
    pub feed_state: watch::Receiver<FeedState>,
    pub ws_handle: JoinHandle<()>,
}

impl MockExchangeAdapter {
    pub async fn new(
        http_base_url: String,
        ws_url: String,
        mapping: Mapping,
        changes_tx: ChangesTx,
        subscriptions: Vec<SubscriptionSpec>,
    ) -> Result<Self> {
        let client = ExchangeClient::new(http_base_url.clone());
        let registry = Arc::new(OrderRegistry::default());

        let executor = Arc::new(MockExchangeExecutor {
            client: ExchangeClient::new(http_base_url.clone()),
            mapping: mapping.clone(),
            registry: registry.clone(),
            changes_tx: changes_tx.clone(),
        });

        let private_reader = Arc::new(MockExchangePrivateReader {
            client: ExchangeClient::new(http_base_url),
            mapping: mapping.clone(),
            subscriptions: subscriptions.clone(),
            changes_tx: changes_tx.clone(),
        });

        let public_reader = Arc::new(MockExchangePublicReader {
            client,
            mapping: mapping.clone(),
            subscriptions: subscriptions.clone(),
            changes_tx: changes_tx.clone(),
        });

        let (feed_tx, feed_state) = watch::channel(FeedState::Connecting);
        let ws_handle = tokio::spawn(run_ws_pump(
            ws_url,
            mapping,
            subscriptions,
            registry,
            changes_tx,
            feed_tx,
        ));

        Ok(Self {
            executor,
            private_reader,
            public_reader,
            feed_state,
            ws_handle,
        })
    }

    pub fn shutdown(self) {
        self.ws_handle.abort();
    }
}

//
// ---------- Public reader ----------
//

pub struct MockExchangePublicReader {
    client: ExchangeClient,
    mapping: Mapping,
    subscriptions: Vec<SubscriptionSpec>,
    changes_tx: ChangesTx,
}

impl MockExchangePublicReader {
    fn venues(&self) -> Vec<Venue> {
        self.subscriptions
            .iter()
            .map(|s| s.account.venue.clone())
            .collect()
    }
}

#[async_trait]
impl PublicExchangeReader for MockExchangePublicReader {
    async fn fetch_book(&self) -> Result<()> {
        let mut actions = Vec::new();
        let venues = self.venues();
        for (venue, spec) in venues.iter().zip(self.subscriptions.iter()) {
            for instrument in &spec.instruments {
                let Ok((details, market)) = resolve_mock_market(&self.mapping, venue, instrument)
                else {
                    continue;
                };
                let Ok(book) = self.client.get_orderbook(&market).await else {
                    continue;
                };
                let top = top_book_from_mock(&book);
                let key = VenueBookKey {
                    venue: venue.clone(),
                    instrument: details.key(),
                };
                actions.push(Action::SetTopBook(key, top));
            }
        }
        if !actions.is_empty() {
            send_changes(&self.changes_tx, actions);
        }
        Ok(())
    }

    async fn fetch_funding(&self) -> Result<()> {
        // Mock exchange has no funding endpoint to read — pushed funding rates
        // come via the WS stream, not HTTP pull.
        Ok(())
    }

    async fn fetch_market_specs(&self) -> Result<()> {
        // Mock doesn't publish tick sizes over the wire. Emit a sensible
        // default spec per subscribed instrument so `State::market_specs`
        // isn't empty — strategies rounding through `MarketSpec` would
        // otherwise silently skip mock markets.
        let mut actions = Vec::new();
        let venues = self.venues();
        for (venue, sub) in venues.iter().zip(self.subscriptions.iter()) {
            for instrument in &sub.instruments {
                let Ok(details) = self.mapping.map_instrument(venue, instrument) else {
                    continue;
                };
                let key = details.key();
                let mut spec = MarketSpec::new(key.clone(), 6, 2, details.market_type);
                spec.min_size = Decimal::new(1, 6);
                spec.min_price = Decimal::new(1, 2);
                actions.push(Action::SetMarketSpec(
                    VenueBookKey {
                        venue: venue.clone(),
                        instrument: key,
                    },
                    spec,
                ));
            }
        }
        if !actions.is_empty() {
            send_changes(&self.changes_tx, actions);
        }
        Ok(())
    }
}

fn top_book_from_mock(book: &MockBookData) -> TopBookUpdate {
    let top_bid = book.levels[0].first().cloned().map_or(
        Level {
            price: Decimal::ZERO,
            size: Decimal::ZERO,
        },
        |l| Level {
            price: l.price,
            size: l.size,
        },
    );
    let top_ask = book.levels[1].first().cloned().map_or(
        Level {
            price: Decimal::ZERO,
            size: Decimal::ZERO,
        },
        |l| Level {
            price: l.price,
            size: l.size,
        },
    );
    TopBookUpdate { top_bid, top_ask }
}

//
// ---------- Private reader ----------
//

pub struct MockExchangePrivateReader {
    client: ExchangeClient,
    mapping: Mapping,
    subscriptions: Vec<SubscriptionSpec>,
    changes_tx: ChangesTx,
}

#[async_trait]
impl ExchangePrivateReader for MockExchangePrivateReader {
    async fn fetch_open_orders(&self) -> Result<()> {
        let mut actions = Vec::new();
        for spec in &self.subscriptions {
            for instrument in &spec.instruments {
                let Ok((details, market)) =
                    resolve_mock_market(&self.mapping, &spec.account.venue, instrument)
                else {
                    continue;
                };
                let account_id = spec.account.account_id.as_str();
                let orders = match self.client.get_open_orders(&market, account_id).await {
                    Ok(orders) => orders,
                    Err(err) => {
                        warn!(?err, "fetch_open_orders failed");
                        continue;
                    }
                };

                let book_key = BookKey {
                    account: spec.account.clone(),
                    instrument: details.key(),
                };

                for order in orders {
                    let MockOrderType::Limit { price, tif } = order.order_type else {
                        continue;
                    };
                    let mut info = OrderInfo::new(
                        side_from_mock(order.side),
                        price,
                        order.size,
                        tif_from_mock(tif),
                    );
                    info.client_order_id = order.cloid.map(Into::into);
                    let open = OpenOrder {
                        info,
                        original_size: order.original_size,
                        is_snapshot: true,
                    };
                    actions.push(Action::SetOpenOrder(
                        book_key.clone(),
                        order.id.to_string(),
                        open,
                    ));
                }
            }
        }
        if !actions.is_empty() {
            send_changes(&self.changes_tx, actions);
        }
        Ok(())
    }

    async fn fetch_balances(&self) -> Result<Vec<(BalanceKey, Decimal)>> {
        // The mock HTTP surface doesn't expose a "get all balances for account"
        // endpoint — balances are pushed on the WS stream. Return empty so the
        // standard `sync_state` flow is a no-op for balances.
        Ok(Vec::new())
    }

    async fn fetch_trades(&self) -> Result<Vec<(BookKey, Trade)>> {
        // Same rationale — trades are delivered on the WS stream in real time.
        Ok(Vec::new())
    }

    async fn fetch_positions(&self) -> Result<()> {
        // Perp positions are only reported on the WS stream; no HTTP endpoint.
        Ok(())
    }
}

//
// ---------- Executor ----------
//

pub struct MockExchangeExecutor {
    client: ExchangeClient,
    mapping: Mapping,
    registry: Arc<OrderRegistry>,
    changes_tx: ChangesTx,
}

pub struct MockExchangeBoundExecutor {
    inner: Arc<MockExchangeExecutor>,
    account: Account,
}

impl MockExchangeBoundExecutor {
    pub const fn new(inner: Arc<MockExchangeExecutor>, account: Account) -> Self {
        Self { inner, account }
    }
}

#[async_trait]
impl ExchangeExecution for MockExchangeBoundExecutor {
    async fn post_orders(&self, orders: Vec<(Instrument, OrderInfo)>) -> Result<()> {
        let mut results = Vec::with_capacity(orders.len());
        for (instrument, info) in orders {
            let (_details, market) =
                match resolve_mock_market(&self.inner.mapping, &self.account.venue, &instrument) {
                    Ok(x) => x,
                    Err(err) => {
                        results.push(BulkPostResult {
                            instrument,
                            order: info,
                            status: BulkPostStatus::Error(err.to_string()),
                        });
                        continue;
                    }
                };

            let place = PlaceOrder {
                account: self.account.account_id.to_string(),
                side: side_to_mock(info.side),
                order_type: order_type_to_mock(&info),
                quantity: info.size,
                cloid: info.client_order_id.as_ref().map(|s| s.to_string()),
            };

            match self.inner.client.place_order_detailed(market, place).await {
                Ok(resp) => {
                    let status = if resp.resting {
                        self.inner.registry.insert(
                            resp.id,
                            info.client_order_id.as_ref().map(|s| s.to_string()),
                        );
                        BulkPostStatus::Resting {
                            order_id: resp.id.to_string(),
                        }
                    } else {
                        BulkPostStatus::Filled {
                            order_id: resp.id.to_string(),
                            size: resp.filled_size,
                            average_price: resp.average_price,
                        }
                    };
                    results.push(BulkPostResult {
                        instrument,
                        order: info,
                        status,
                    });
                }
                Err(err) => {
                    results.push(BulkPostResult {
                        instrument,
                        order: info,
                        status: BulkPostStatus::Error(err.to_string()),
                    });
                }
            }
        }
        send_execution_result(&self.inner.changes_tx, OrderbookResults::BulkPost(results));
        Ok(())
    }

    async fn cancel_orders(&self, cancels: Vec<(Instrument, OrderReference)>) -> Result<()> {
        let mut results = Vec::with_capacity(cancels.len());
        for (instrument, reference) in cancels {
            let oid = match resolve_oid(&self.inner.registry, &reference) {
                Some(o) => o,
                None => {
                    results.push(BulkCancelResult {
                        instrument,
                        order_id: reference,
                        status: BulkCancelStatus::Gone,
                    });
                    continue;
                }
            };

            match self
                .inner
                .client
                .cancel_order_status(self.account.account_id.as_str(), oid)
                .await
            {
                Ok(CancelOutcome::Cancelled) => {
                    results.push(BulkCancelResult {
                        instrument,
                        order_id: reference,
                        status: BulkCancelStatus::Success,
                    });
                }
                Ok(CancelOutcome::NotFound) => {
                    results.push(BulkCancelResult {
                        instrument,
                        order_id: reference,
                        status: BulkCancelStatus::Gone,
                    });
                }
                Err(err) => {
                    results.push(BulkCancelResult {
                        instrument,
                        order_id: reference,
                        status: BulkCancelStatus::Error(err.to_string()),
                    });
                }
            }
        }
        send_execution_result(
            &self.inner.changes_tx,
            OrderbookResults::BulkCancel(results),
        );
        Ok(())
    }

    async fn modify_orders(
        &self,
        modifies: Vec<(Instrument, OrderReference, OrderInfo)>,
    ) -> Result<()> {
        let mut results = Vec::with_capacity(modifies.len());
        for (instrument, reference, info) in modifies {
            let oid = match resolve_oid(&self.inner.registry, &reference) {
                Some(o) => o,
                None => {
                    results.push(BulkModifyResult {
                        instrument,
                        order_id: reference,
                        order: info,
                        status: BulkModifyStatus::Error("unknown order ref".to_string()),
                    });
                    continue;
                }
            };

            let place = PlaceOrder {
                account: self.account.account_id.to_string(),
                side: side_to_mock(info.side),
                order_type: order_type_to_mock(&info),
                quantity: info.size,
                cloid: info.client_order_id.as_ref().map(|s| s.to_string()),
            };

            match self
                .inner
                .client
                .modify_order(ModifyOrder {
                    order_id: oid,
                    order: place,
                })
                .await
            {
                Ok(()) => {
                    results.push(BulkModifyResult {
                        instrument,
                        order_id: reference,
                        order: info,
                        status: BulkModifyStatus::Resting {
                            order_id: oid.to_string(),
                        },
                    });
                }
                Err(err) => {
                    results.push(BulkModifyResult {
                        instrument,
                        order_id: reference,
                        order: info,
                        status: BulkModifyStatus::Error(err.to_string()),
                    });
                }
            }
        }
        send_execution_result(
            &self.inner.changes_tx,
            OrderbookResults::BulkModify(results),
        );
        Ok(())
    }

    fn max_response_duration(&self) -> Duration {
        Duration::from_millis(200)
    }
}

fn resolve_oid(registry: &OrderRegistry, reference: &OrderReference) -> Option<u64> {
    match reference {
        OrderReference::ExternalOrderId(s) => s.as_str().parse::<u64>().ok(),
        OrderReference::ClientOrderId(cloid) => registry.oid_for_cloid(cloid.as_str()),
    }
}

fn send_execution_result(changes_tx: &ChangesTx, result: OrderbookResults) {
    let now = Timestamp::now();
    let action = Action::HandleExecutionResult(ExecutionResult::Orderbook(TimestampedData {
        data: result,
        emited_at: now,
        received_at: now,
    }));
    send_changes(changes_tx, vec![action]);
}

async fn connect_forever(ws_url: &str) -> Ws {
    let mut delay_ms = 200u64;
    let mut attempt = 0u64;
    loop {
        attempt += 1;
        match connect_async(ws_url).await {
            Ok((ws, _)) => {
                if attempt > 1 {
                    info!(attempt, "mock-exchange WS connected");
                }
                return ws;
            }
            Err(err) => {
                warn!(
                    attempt,
                    delay_ms,
                    url = %ws_url,
                    ?err,
                    "mock-exchange WS connect failed; retrying"
                );
                sleep(Duration::from_millis(delay_ms)).await;
                delay_ms = (delay_ms * 2).min(15_000);
            }
        }
    }
}

async fn run_ws_pump(
    ws_url: String,
    mapping: Mapping,
    subscriptions: Vec<SubscriptionSpec>,
    registry: Arc<OrderRegistry>,
    changes_tx: ChangesTx,
    feed_tx: watch::Sender<FeedState>,
) {
    let replay_since_ms = Utc::now().timestamp_millis();
    let mut ever_connected = false;
    loop {
        let _ = feed_tx.send(if ever_connected {
            FeedState::Reconnecting
        } else {
            FeedState::Connecting
        });
        let mut ws = connect_forever(&ws_url).await;

        sleep(HANDSHAKE_SETTLE).await;

        let removals = registry.clear_orders_for_reconnect();
        if !removals.is_empty() {
            send_changes(&changes_tx, removals);
        }

        if let Err(err) = subscribe_all(&mut ws, &mapping, &subscriptions, replay_since_ms).await {
            error!(?err, "mock-exchange WS subscribe failed; reconnecting");
            sleep(Duration::from_millis(500)).await;
            continue;
        }
        ever_connected = true;
        let _ = feed_tx.send(FeedState::Connected);

        while let Some(msg) = ws.next().await {
            let text = match msg {
                Ok(Message::Text(t)) => t,
                Ok(Message::Close(_)) => break,
                Err(err) => {
                    error!(?err, "mock-exchange WS error; reconnecting");
                    break;
                }
                _ => continue,
            };
            if let Err(err) =
                dispatch_frame(&mapping, &subscriptions, &registry, &changes_tx, &text)
            {
                debug!(?err, "dispatch failed (likely an unknown frame): {text}");
            }
        }

        let _ = feed_tx.send(FeedState::Reconnecting);
        warn!("mock-exchange WS stream closed; reconnecting");
        sleep(Duration::from_millis(250)).await;
    }
}

async fn subscribe_all(
    ws: &mut Ws,
    mapping: &Mapping,
    subscriptions: &[SubscriptionSpec],
    replay_since_ms: i64,
) -> Result<()> {
    for spec in subscriptions {
        let account_id = spec.account.account_id.as_str();
        send_sub(ws, "openOrders", "accountId", account_id).await?;
        ws.send(Message::Text(
            serde_json::json!({"method": "subscribe", "subscription": {
                "type": "trades", "accountId": account_id, "replaySinceMs": replay_since_ms
            }})
            .to_string(),
        ))
        .await?;
        send_sub(ws, "balances", "accountId", account_id).await?;
        send_sub(ws, "positions", "accountId", account_id).await?;

        for instrument in &spec.instruments {
            let details = mapping.map_instrument(&spec.account.venue, instrument)?;
            let market = mock_market_from_details(&details);
            send_sub(ws, "l2Book", "coin", &market.to_string()).await?;
            if details.market_type == rengine_types::MarketType::Perp {
                send_sub(ws, "fundingRate", "market", &market.to_string()).await?;
            }
        }
    }
    // Always subscribe to the public-tape sentinel so we receive
    // mock-exchange's mirrored trade flow regardless of account scope.
    // The frame dispatcher routes these into `Action::SetTradeFlow` rather
    // than `Action::RecordTrades` so they don't get attributed to any
    // real account.
    send_sub(ws, "trades", "accountId", PUBLIC_TRADE_ACCOUNT).await?;
    Ok(())
}

async fn send_sub(ws: &mut Ws, sub_type: &str, key: &str, value: &str) -> Result<()> {
    let msg = serde_json::json!({
        "method": "subscribe",
        "subscription": { "type": sub_type, key: value }
    })
    .to_string();
    ws.send(Message::Text(msg)).await?;
    Ok(())
}

fn dispatch_frame(
    mapping: &Mapping,
    subscriptions: &[SubscriptionSpec],
    registry: &OrderRegistry,
    changes_tx: &ChangesTx,
    text: &str,
) -> Result<()> {
    // Try parsing as each known shape, from most specific to least.
    if let Ok(msg) = serde_json::from_str::<AccountMessage<MockWireOrder>>(text) {
        handle_order_frame(mapping, subscriptions, registry, changes_tx, msg)?;
        return Ok(());
    }
    if let Ok(msg) = serde_json::from_str::<AccountMessage<MockTrade>>(text) {
        if msg.account == PUBLIC_TRADE_ACCOUNT {
            handle_public_trade_frame(mapping, subscriptions, changes_tx, msg)?;
        } else {
            handle_trade_frame(mapping, subscriptions, registry, changes_tx, msg)?;
        }
        return Ok(());
    }
    if let Ok(msg) = serde_json::from_str::<AccountMessage<Vec<MockBalance>>>(text) {
        handle_balance_frame(subscriptions, changes_tx, msg)?;
        return Ok(());
    }
    if let Ok(msg) = serde_json::from_str::<AccountMessage<MockPositionMetrics>>(text) {
        handle_position_frame(mapping, subscriptions, changes_tx, msg)?;
        return Ok(());
    }
    if let Ok(book) = serde_json::from_str::<MockBookData>(text) {
        handle_book_frame(mapping, subscriptions, changes_tx, book)?;
        return Ok(());
    }
    if let Ok(funding) = serde_json::from_str::<MockFundingData>(text) {
        handle_funding_frame(subscriptions, changes_tx, funding)?;
        return Ok(());
    }
    Err(anyhow!("unknown frame shape"))
}

fn handle_funding_frame(
    subscriptions: &[SubscriptionSpec],
    changes_tx: &ChangesTx,
    funding: MockFundingData,
) -> Result<()> {
    let mut emitted_venues = HashSet::new();
    let mut actions = Vec::new();
    for spec in subscriptions {
        if emitted_venues.insert(spec.account.venue.clone()) {
            let key = format!("{}-funding-{}", spec.account.venue, funding.market.base)
                .as_str()
                .into();
            actions.push(Action::SetIndicator(key, funding.funding));
        }
    }
    if !actions.is_empty() {
        send_changes(changes_tx, actions);
    }
    Ok(())
}

/// Find the rengine `Account` that best matches an incoming WS frame.
/// `market_type` disambiguates between Spot/Perp accounts that share an
/// `account_id` string on the mock side.
fn lookup_account<'a>(
    subscriptions: &'a [SubscriptionSpec],
    account_id: &str,
    market_type: Option<rengine_types::MarketType>,
) -> Option<&'a Account> {
    if let Some(mt) = market_type {
        if let Some(exact) = subscriptions.iter().find_map(|s| {
            (s.account.account_id.as_str() == account_id && s.account.market_type == mt)
                .then_some(&s.account)
        }) {
            return Some(exact);
        }
    }
    subscriptions
        .iter()
        .find_map(|s| (s.account.account_id.as_str() == account_id).then_some(&s.account))
}

/// Every subscription whose `account_id` matches, regardless of `market_type`.
/// Used for events (like balances) that the mock delivers per `account_id` only.
fn lookup_accounts_for_id<'a>(
    subscriptions: &'a [SubscriptionSpec],
    account_id: &str,
) -> Vec<&'a Account> {
    subscriptions
        .iter()
        .filter_map(|s| (s.account.account_id.as_str() == account_id).then_some(&s.account))
        .collect()
}

fn instrument_from_coin(
    mapping: &Mapping,
    venue: &Venue,
    coin: &str,
) -> Option<(InstrumentDetails, Instrument)> {
    // The mock's `coin` string is exactly the shape produced by
    // `InstrumentDetails::key()` — "base/quote-market_type" — so we reverse-map
    // back to the venue's native instrument key.
    let key: Instrument = coin.into();
    let instrument = mapping.reverse_map_instrument(venue, &key).ok()?;
    let details = mapping.map_instrument(venue, &instrument).ok()?;
    Some((details, instrument))
}

fn handle_order_frame(
    mapping: &Mapping,
    subscriptions: &[SubscriptionSpec],
    registry: &OrderRegistry,
    changes_tx: &ChangesTx,
    msg: AccountMessage<MockWireOrder>,
) -> Result<()> {
    let order = msg.message;
    // Parse the coin string to recover the market_type so we route to the right account.
    let market_type = order
        .coin
        .rsplit_once('-')
        .and_then(|(_, suffix)| suffix.parse::<MockMarketType>().ok())
        .map(market_type_from_mock);
    let account = lookup_account(subscriptions, &msg.account, market_type)
        .ok_or_else(|| anyhow!("unknown account in order frame: {}", msg.account))?;
    let (details, _instrument) = instrument_from_coin(mapping, &account.venue, &order.coin)
        .ok_or_else(|| anyhow!("couldn't map coin {}", order.coin))?;

    let book_key = BookKey {
        account: account.clone(),
        instrument: details.key(),
    };
    let oid = order.oid.to_string();
    let cloid = order.cloid.clone();

    let action = match order.status {
        MockOrderStatus::New | MockOrderStatus::Updated => {
            registry.insert_open_order(book_key.clone(), order.oid, cloid.clone());
            let mut info = OrderInfo::new(
                side_from_mock(order.side),
                order.price,
                order.size,
                tif_from_mock(order.tif),
            );
            info.client_order_id = cloid.clone().map(Into::into);
            let open = OpenOrder {
                info,
                original_size: order.original_size,
                is_snapshot: false,
            };
            Action::SetOpenOrder(book_key, oid, open)
        }
        MockOrderStatus::Filled | MockOrderStatus::Cancelled => {
            registry.remove_open_order(&book_key, order.oid, &cloid);
            Action::RemoveOpenOrder(book_key, oid)
        }
    };

    send_changes(changes_tx, vec![action]);
    Ok(())
}

fn handle_trade_frame(
    mapping: &Mapping,
    subscriptions: &[SubscriptionSpec],
    registry: &OrderRegistry,
    changes_tx: &ChangesTx,
    msg: AccountMessage<MockTrade>,
) -> Result<()> {
    let trade = msg.message;
    let market_type = trade
        .coin
        .rsplit_once('-')
        .and_then(|(_, suffix)| suffix.parse::<MockMarketType>().ok())
        .map(market_type_from_mock);
    let account = lookup_account(subscriptions, &msg.account, market_type)
        .ok_or_else(|| anyhow!("unknown account in trade frame: {}", msg.account))?;
    let (details, _) = instrument_from_coin(mapping, &account.venue, &trade.coin)
        .ok_or_else(|| anyhow!("couldn't map coin {}", trade.coin))?;
    // Preserve exchange identity across adapter recreation and replay ordering.
    // A session-local counter collides with fills already persisted by the trader.
    let trade_id = i64::try_from(trade.tid)
        .map_err(|_| anyhow!("mock trade id exceeds signed storage range: {}", trade.tid))?;

    if !registry.record_trade_if_new(msg.account.clone(), trade.tid) {
        return Ok(());
    }

    let book_key = BookKey {
        account: account.clone(),
        instrument: details.key(),
    };

    let t = Trade {
        emitted_at: Timestamp::from(trade.time),
        received_at: Timestamp::from(Utc::now()),
        order_id: trade.oid as i64,
        trade_id,
        account: account.clone(),
        base: details.base.clone(),
        quote: details.quote.clone(),
        side: side_from_mock(trade.side),
        market_type: details.market_type,
        price: trade.price,
        size: trade.size,
        fee: trade.fee,
        fee_symbol: Symbol::from(trade.fee_token.as_str()),
    };

    send_changes(changes_tx, vec![Action::RecordTrades(vec![(book_key, t)])]);
    Ok(())
}

/// Handle a public-tape trade frame — the mock broadcasts these via the
/// `PUBLIC_TRADE_ACCOUNT` sentinel with no real account attribution. We
/// turn each one into a single-element `Action::SetTradeFlow` per
/// matching subscription so transformers' `get_trade_flow()` host import
/// sees real flow on the mock the same way it does on prod.
fn handle_public_trade_frame(
    mapping: &Mapping,
    subscriptions: &[SubscriptionSpec],
    changes_tx: &ChangesTx,
    msg: AccountMessage<MockTrade>,
) -> Result<()> {
    let trade = msg.message;
    // Map the mock-side coin (`base/quote-market_type`) back to a venue
    // instrument. We forward the tape on every venue that has the same
    // instrument subscribed — typically a single one in the brent case.
    let mut emitted = false;
    for spec in subscriptions {
        let venue = spec.account.venue.clone();
        let Some((details, instrument)) = instrument_from_coin(mapping, &venue, &trade.coin) else {
            continue;
        };
        // Skip if this venue/account didn't list this instrument.
        if !spec
            .instruments
            .iter()
            .any(|i| i.as_str() == instrument.as_str())
        {
            continue;
        }
        let key = VenueBookKey {
            venue: venue.clone(),
            instrument: details.key(),
        };
        let public_trade = rengine_types::PublicTrade {
            price: trade.price,
            size: trade.size,
            side: side_from_mock(trade.side),
            time: trade.time.timestamp_millis() as u64,
            trade_id: trade.tid.to_string(),
            book_key: key.clone(),
        };
        let trades = rengine_types::PublicTrades {
            data: vec![public_trade],
        };
        send_changes(changes_tx, vec![Action::SetTradeFlow(key, trades)]);
        emitted = true;
    }
    if !emitted {
        // Silent: a public-tape frame for an instrument we don't subscribe
        // to is fine.
    }
    Ok(())
}

fn handle_balance_frame(
    subscriptions: &[SubscriptionSpec],
    changes_tx: &ChangesTx,
    msg: AccountMessage<Vec<MockBalance>>,
) -> Result<()> {
    // Balances in the mock are keyed only by account_id, not market type —
    // fan out to every rengine account registered under that account_id.
    let accounts = lookup_accounts_for_id(subscriptions, &msg.account);
    if accounts.is_empty() {
        return Err(anyhow!("unknown account in balance frame: {}", msg.account));
    }

    let mut actions = Vec::with_capacity(msg.message.len() * accounts.len());
    for b in &msg.message {
        let available = b.total - b.locked;
        for account in &accounts {
            actions.push(Action::SetBalance(
                BalanceKey {
                    account: (*account).clone(),
                    symbol: Symbol::from(b.currency.as_str()),
                },
                available,
            ));
        }
    }

    if !actions.is_empty() {
        send_changes(changes_tx, actions);
    }
    Ok(())
}

fn handle_position_frame(
    mapping: &Mapping,
    subscriptions: &[SubscriptionSpec],
    changes_tx: &ChangesTx,
    msg: AccountMessage<MockPositionMetrics>,
) -> Result<()> {
    let position = msg.message;
    let market_type = market_type_from_mock(position.market.market_type);
    let account = lookup_account(subscriptions, &msg.account, Some(market_type))
        .ok_or_else(|| anyhow!("unknown account in position frame: {}", msg.account))?;

    let base = position.market.base.clone();
    let quote = position.market.quote.clone();
    let details = InstrumentDetails {
        base: Symbol::from(base.as_str()),
        quote: Symbol::from(quote.as_str()),
        market_type,
    };

    // Reverse-map must succeed for the book_key to line up with the rest of
    // rengine state — skip if the strategy hasn't mapped this instrument.
    if mapping
        .reverse_map_instrument(&account.venue, &details.key())
        .is_err()
    {
        return Ok(());
    }

    let book_key = BookKey {
        account: account.clone(),
        instrument: details.key(),
    };

    // `MockPositionMetrics` already carries every field the strategy-visible
    // `PerpPosition` needs — direct copy. `mark_price` is the mid the mock
    // computed the metrics against; `upnl` is signed.
    let perp_position = PerpPosition {
        size: position.size,
        entry_price: position.entry_price,
        mark_price: position.mark_price,
        leverage: position.leverage,
        liquidation_price: position.liquidation_price,
        unrealized_pnl: position.upnl,
    };
    send_changes(
        changes_tx,
        vec![Action::SetPerpPosition(book_key, perp_position)],
    );
    Ok(())
}

fn handle_book_frame(
    mapping: &Mapping,
    subscriptions: &[SubscriptionSpec],
    changes_tx: &ChangesTx,
    book: MockBookData,
) -> Result<()> {
    // Book frames don't carry an account — fan out against every subscription
    // whose venue has this coin mapped.
    let top = top_book_from_mock(&book);
    let depth = orderbook_from_mock(&book);
    let mut actions = Vec::new();
    let mut seen: HashSet<VenueBookKey> = HashSet::new();
    for spec in subscriptions {
        if let Some((details, _instrument)) =
            instrument_from_coin(mapping, &spec.account.venue, &book.coin)
        {
            let key = VenueBookKey {
                venue: spec.account.venue.clone(),
                instrument: details.key(),
            };
            if !seen.insert(key.clone()) {
                continue;
            }
            actions.push(Action::SetTopBook(key.clone(), top.clone()));
            actions.push(Action::SetOrderbook(key, depth.clone()));
        }
    }
    if !actions.is_empty() {
        send_changes(changes_tx, actions);
    }
    Ok(())
}

fn orderbook_from_mock(book: &MockBookData) -> OrderBook {
    let to_levels = |side: &[MockBookLevel]| -> Vec<Level> {
        side.iter()
            .take(DEFAULT_L2_MAX_DEPTH)
            .map(|l| Level {
                price: l.price,
                size: l.size,
            })
            .collect()
    };
    OrderBook {
        bids: to_levels(&book.levels[0]),
        asks: to_levels(&book.levels[1]),
        sequence: book.sequence_number,
        received_at_ms: book.time.timestamp_millis().max(0) as u64,
    }
}
