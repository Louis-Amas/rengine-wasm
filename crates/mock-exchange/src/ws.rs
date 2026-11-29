use crate::{
    exchange::{Exchange, DEFAULT_PERP_COLLATERAL},
    types::{
        Balance, BookData, EngineOrder, EventReceiver, ExchangeEvent, FundingData, Market, Order,
        PositionMetrics, Trade,
    },
};
use anyhow::{anyhow, Result};
use chrono::Utc;
use futures_util::{stream::SplitSink, SinkExt, StreamExt};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpStream},
    select,
    sync::{
        mpsc::{self, UnboundedReceiver},
        RwLock,
    },
    time::{interval, Instant},
};
use tokio_tungstenite::{
    accept_async,
    tungstenite::{Error as WsError, Message},
    WebSocketStream,
};
use tracing::{debug, error, info, warn};

const DEFAULT_PING_DURATION: Duration = Duration::from_secs(5);
const DEFAULT_TIMEOUT_DURATION: Duration = Duration::from_secs(30);
const CLIENT_OUTBOUND_CAPACITY: usize = 2048;

enum ClientOutbound {
    Message(Message),
    Flush,
    Close,
}

type ClientTx = mpsc::Sender<ClientOutbound>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderBookSnapshot {
    pub coin: String,
    pub bids: Vec<EngineOrder>,
    pub asks: Vec<EngineOrder>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum Method {
    Subscribe,
    Ping,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", tag = "type")]
pub enum SubscriptionType {
    L2Book {
        coin: String,
    },
    #[serde(rename_all = "camelCase")]
    OpenOrders {
        account_id: String,
    },
    #[serde(rename_all = "camelCase")]
    Trades {
        account_id: String,
        /// Opt-in replay for reconnecting consumers. Ordinary subscriptions
        /// stay live-only so existing UI consumers do not receive duplicates.
        #[serde(default)]
        replay_since_ms: Option<i64>,
    },
    #[serde(rename_all = "camelCase")]
    Balances {
        account_id: String,
    },
    #[serde(rename_all = "camelCase")]
    Positions {
        account_id: String,
    },
    #[serde(rename_all = "camelCase")]
    FundingRate {
        market: Market,
    },
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
pub struct Subscription {
    method: Method,
    subscription: Option<SubscriptionType>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct AccountMessage<T> {
    pub account: String,
    pub message: T,
}

type WsWriter = SplitSink<WebSocketStream<TcpStream>, Message>;

pub struct WsServerState {
    current_id: usize,
    exchange: Arc<RwLock<Exchange>>,
    writers: HashMap<usize, ClientTx>,
    last_seen: HashMap<usize, Instant>,
    book_subscriptions: HashMap<String, HashSet<usize>>,
    open_orders_subscriptions: HashMap<String, HashSet<usize>>,
    trades_subscriptions: HashMap<String, HashSet<usize>>,
    balances_subscriptions: HashMap<String, HashSet<usize>>,
    positions_subscriptions: HashMap<String, HashSet<usize>>,
    funding_subscriptions: HashMap<Market, HashSet<usize>>,
}

impl WsServerState {
    fn new(exchange: Arc<RwLock<Exchange>>) -> Self {
        Self {
            current_id: Default::default(),
            exchange,
            writers: Default::default(),
            last_seen: Default::default(),
            book_subscriptions: Default::default(),
            open_orders_subscriptions: Default::default(),
            trades_subscriptions: Default::default(),
            balances_subscriptions: Default::default(),
            positions_subscriptions: Default::default(),
            funding_subscriptions: Default::default(),
        }
    }
}

type SharedState = Arc<RwLock<WsServerState>>;

pub struct WsServer;

impl WsServer {
    pub async fn run(
        exchange: Arc<RwLock<Exchange>>,
        receiver: EventReceiver,
        port: u16,
        reconnection_rx: UnboundedReceiver<()>,
    ) -> Result<()> {
        let state = Arc::new(RwLock::new(WsServerState::new(exchange)));
        Self::run_with_state(state, receiver, port, reconnection_rx).await
    }

    pub async fn run_with_state(
        state: SharedState,
        mut receiver: EventReceiver,
        port: u16,
        mut reconnection_rx: UnboundedReceiver<()>,
    ) -> Result<()> {
        let server = TcpListener::bind(format!("0.0.0.0:{port}")).await?;

        loop {
            select! {
                _ = reconnection_rx.recv() => {
                    info!("trigger reconnection");
                    Self::handle_reconnection_request(&state).await;
                }
                Ok((stream, _)) = server.accept() => {
                    tokio::spawn(Self::handle_connection(state.clone(), stream));
                }

                Some(event) = receiver.recv() => {
                    // Skip the per-event debug dump for the synthetic default
                    // account — the live-replay driver posts every book diff
                    // as that account, which floods the log at debug level.
                    // Book events carry no account id but are overwhelmingly
                    // produced by that same replay, so drop them here too.
                    let from_default_account = match &event {
                        ExchangeEvent::OpenOrders(account_id, _)
                        | ExchangeEvent::Trades(account_id, _)
                        | ExchangeEvent::Balances(account_id, _)
                        | ExchangeEvent::Positions(account_id, _) => {
                            account_id == crate::DEFAULT_ACCOUNT
                        }
                        ExchangeEvent::Book(_) => true,
                        ExchangeEvent::FundingRate(..) | ExchangeEvent::Liquidation { .. } => false,
                    };
                    if !from_default_account {
                        debug!("forward event {event:?}");
                    }
                    match event {
                        ExchangeEvent::OpenOrders(account_id, order) => {
                            Self::handle_open_orders_event(&state, account_id, order).await?;
                        }
                        ExchangeEvent::Trades(account_id, trade) => {
                            Self::handle_trade_event(&state, account_id, trade).await?;
                        }
                        ExchangeEvent::Book(book) => {
                            Self::handle_book_event(&state, book).await?;
                        }
                        ExchangeEvent::Balances(account_id, balances) => {
                            Self::handle_balance_event(&state, account_id, balances).await?;
                        }
                        ExchangeEvent::Positions(account_id, position) => {
                            Self::handle_position_event(&state, account_id, position).await?;
                        }
                        ExchangeEvent::FundingRate(market, funding) => {
                            Self::handle_funding_event(&state, market, funding).await?;
                        }
                        // No WS-visible channel for liquidations today — the
                        // matching `Trades` / `Positions` events from the
                        // synthetic close already reach subscribers, so we
                        // log + drop the standalone event. Strategies that
                        // need to react read the size-0 position update.
                        ExchangeEvent::Liquidation { account, market, size, mark_price } => {
                            tracing::info!(
                                %account, %market, %size, %mark_price,
                                "liquidation forced close",
                            );
                        }
                    }
                }

                else => {
                    info!("All sources closed, exiting WsServer");
                    return Ok(());
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_client_message(
        id: usize,
        msg: Message,
        state: &SharedState,
        tx: &ClientTx,
        book_subscriptions: &mut HashSet<String>,
        open_orders_subscriptions: &mut HashSet<String>,
        trades_subscriptions: &mut HashSet<String>,
        balances_subscriptions: &mut HashSet<String>,
        positions_subscriptions: &mut HashSet<String>,
        funding_subscriptions: &mut HashSet<Market>,
    ) -> Result<()> {
        state.write().await.last_seen.insert(id, Instant::now());

        match msg {
            Message::Text(text) => {
                debug!("received a message from client (id: {id}) msg {text}");

                let subscription = match serde_json::from_str::<Subscription>(&text) {
                    Ok(sub) => sub,
                    Err(err) => {
                        error!("decoding subscription message {text} {err}");
                        return Ok(());
                    }
                };

                match subscription.method {
                    Method::Ping => {}
                    Method::Subscribe => {
                        let Some(subscription) = subscription.subscription else {
                            return Ok(());
                        };

                        info!("received a new subscription (id: {id}) {subscription:?}");

                        match subscription {
                            SubscriptionType::L2Book { coin } => {
                                let exchange = {
                                    let mut guard = state.write().await;
                                    guard
                                        .book_subscriptions
                                        .entry(coin.clone())
                                        .or_default()
                                        .insert(id);
                                    guard.exchange.clone()
                                };

                                let market: Market = coin.parse()?;
                                let book = exchange
                                    .read()
                                    .await
                                    .state
                                    .engine
                                    .get_book_data(&market, Utc::now(), 10)
                                    .unwrap_or_else(|| BookData::new(coin.clone()));

                                let json = serde_json::to_string(&book)?;
                                debug!("send book to subscriber {book:?}");

                                tx.send(ClientOutbound::Message(Message::Text(json)))
                                    .await
                                    .map_err(|_| anyhow!("client writer closed"))?;
                                book_subscriptions.insert(coin);
                            }
                            SubscriptionType::OpenOrders { account_id } => {
                                let exchange = {
                                    let mut guard = state.write().await;
                                    guard
                                        .open_orders_subscriptions
                                        .entry(account_id.clone())
                                        .or_default()
                                        .insert(id);
                                    guard.exchange.clone()
                                };

                                let orders = {
                                    let ex = exchange.read().await;
                                    let ids = ex
                                        .state
                                        .accounts
                                        .get(&account_id)
                                        .map(|account| account.open_orders.clone())
                                        .unwrap_or_default();
                                    ex.state.engine.collect_open_orders_clone(&ids)
                                };

                                for order in orders {
                                    let message = AccountMessage {
                                        account: account_id.clone(),
                                        message: order,
                                    };
                                    let json = serde_json::to_string(&message)?;
                                    tx.send(ClientOutbound::Message(Message::Text(json)))
                                        .await
                                        .map_err(|_| anyhow!("client writer closed"))?;
                                }

                                open_orders_subscriptions.insert(account_id);
                            }
                            SubscriptionType::Trades {
                                account_id,
                                replay_since_ms,
                            } => {
                                let exchange = {
                                    let mut guard = state.write().await;
                                    guard
                                        .trades_subscriptions
                                        .entry(account_id.clone())
                                        .or_default()
                                        .insert(id);
                                    guard.exchange.clone()
                                };
                                let fills: Vec<_> = exchange
                                    .read()
                                    .await
                                    .state
                                    .accounts
                                    .get(&account_id)
                                    .map(|a| {
                                        a.fills
                                            .iter()
                                            .filter(|fill| {
                                                replay_since_ms.is_some_and(|since| {
                                                    fill.time.timestamp_millis() >= since
                                                })
                                            })
                                            .cloned()
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                for fill in fills {
                                    let json = serde_json::to_string(&AccountMessage {
                                        account: account_id.clone(),
                                        message: fill,
                                    })?;
                                    tx.send(ClientOutbound::Message(Message::Text(json)))
                                        .await
                                        .map_err(|_| anyhow!("client writer closed"))?;
                                }
                                trades_subscriptions.insert(account_id);
                            }
                            SubscriptionType::Balances { account_id } => {
                                let exchange = {
                                    let mut guard = state.write().await;
                                    guard
                                        .balances_subscriptions
                                        .entry(account_id.clone())
                                        .or_default()
                                        .insert(id);
                                    guard.exchange.clone()
                                };

                                let balances = exchange
                                    .read()
                                    .await
                                    .state
                                    .accounts
                                    .get(&account_id)
                                    .map(|account| account.get_balances())
                                    .unwrap_or_default();

                                let message = AccountMessage {
                                    account: account_id.clone(),
                                    message: balances,
                                };

                                let json = serde_json::to_string(&message)?;
                                tx.send(ClientOutbound::Message(Message::Text(json)))
                                    .await
                                    .map_err(|_| anyhow!("client writer closed"))?;
                                balances_subscriptions.insert(account_id);
                            }
                            SubscriptionType::Positions { account_id } => {
                                let exchange = {
                                    let mut guard = state.write().await;
                                    guard
                                        .positions_subscriptions
                                        .entry(account_id.clone())
                                        .or_default()
                                        .insert(id);
                                    guard.exchange.clone()
                                };

                                let snapshot: Vec<PositionMetrics> = {
                                    let exchange = exchange.read().await;
                                    exchange
                                        .state
                                        .accounts
                                        .get(&account_id)
                                        .map(|account| {
                                            account
                                                .positions
                                                .iter()
                                                .map(|(market, position)| {
                                                    let mark = exchange
                                                        .state
                                                        .engine
                                                        .get_mid_price(market)
                                                        .unwrap_or_default();
                                                    let wallet = account
                                                        .balances
                                                        .get(&market.quote)
                                                        .copied()
                                                        .or_else(|| {
                                                            account
                                                                .balances
                                                                .get(DEFAULT_PERP_COLLATERAL)
                                                                .copied()
                                                        })
                                                        .unwrap_or_default();
                                                    position.metrics(mark, wallet)
                                                })
                                                .collect()
                                        })
                                        .unwrap_or_default()
                                };

                                for metrics in snapshot {
                                    let message = AccountMessage {
                                        account: account_id.clone(),
                                        message: metrics,
                                    };
                                    let json = serde_json::to_string(&message)?;
                                    tx.send(ClientOutbound::Message(Message::Text(json)))
                                        .await
                                        .map_err(|_| anyhow!("client writer closed"))?;
                                }

                                positions_subscriptions.insert(account_id);
                            }
                            SubscriptionType::FundingRate { market } => {
                                let exchange = {
                                    let mut guard = state.write().await;
                                    guard
                                        .funding_subscriptions
                                        .entry(market.clone())
                                        .or_default()
                                        .insert(id);
                                    guard.exchange.clone()
                                };
                                if let Some(funding) =
                                    exchange.read().await.state.engine.funding_rate(&market)
                                {
                                    let json = serde_json::to_string(&FundingData {
                                        market: market.clone(),
                                        funding,
                                    })?;
                                    tx.send(ClientOutbound::Message(Message::Text(json)))
                                        .await
                                        .map_err(|_| anyhow!("client writer closed"))?;
                                }
                                funding_subscriptions.insert(market);
                            }
                        }
                    }
                }
            }
            Message::Ping(_) => {
                let _ = tx.try_send(ClientOutbound::Flush);
            }
            _ => {}
        }

        Ok(())
    }

    async fn run_client_writer(
        id: usize,
        mut writer: WsWriter,
        mut rx: mpsc::Receiver<ClientOutbound>,
    ) {
        while let Some(cmd) = rx.recv().await {
            match cmd {
                ClientOutbound::Message(msg) => {
                    if let Err(err) = writer.send(msg).await {
                        if !matches!(err, WsError::ConnectionClosed | WsError::AlreadyClosed) {
                            debug!("client {id} writer send failed: {err:?}");
                        }
                        break;
                    }
                }
                ClientOutbound::Flush => {
                    if let Err(err) = writer.flush().await {
                        if !matches!(err, WsError::ConnectionClosed | WsError::AlreadyClosed) {
                            warn!("couldn't flush reply for {id}: {err:?}");
                        }
                        break;
                    }
                }
                ClientOutbound::Close => {
                    if let Err(err) = writer.close().await {
                        if !matches!(err, WsError::ConnectionClosed | WsError::AlreadyClosed) {
                            warn!("cannot close writer {id}: {err:?}");
                        }
                    }
                    break;
                }
            }
        }
    }

    async fn handle_connection(state: SharedState, stream: TcpStream) -> Result<()> {
        let ws = accept_async(stream).await?;
        let (writer, mut reader) = ws.split();
        let (tx, rx) = mpsc::channel(CLIENT_OUTBOUND_CAPACITY);

        let id = {
            let mut state = state.write().await;

            if state.current_id == 0 {
                state.exchange.write().await.is_initialized = true;
            }

            state.current_id += 1;
            let id = state.current_id;
            state.writers.insert(id, tx.clone());
            state.last_seen.insert(id, Instant::now());
            id
        };
        let writer_task = tokio::spawn(Self::run_client_writer(id, writer, rx));
        info!("received a new websocket client (id: {id})");

        let mut book_subscriptions = HashSet::new();
        let mut open_orders_subscriptions = HashSet::new();
        let mut trades_subscriptions = HashSet::new();
        let mut balances_subscriptions = HashSet::new();
        let mut positions_subscriptions = HashSet::new();
        let mut funding_subscriptions = HashSet::new();

        let mut interval = interval(DEFAULT_PING_DURATION);
        interval.tick().await;

        loop {
            tokio::select! {
                msg = reader.next() => {
                    match msg {
                        Some(Ok(Message::Close(frame))) => {
                            info!("WebSocket client {id} closed: {frame:?}");
                            let _ = tx.send(ClientOutbound::Flush).await;
                            break;
                        }
                        Some(Ok(msg)) => {
                            if let Err(e) = Self::handle_client_message(
                                id,
                                msg,
                                &state,
                                &tx,
                                &mut book_subscriptions,
                                &mut open_orders_subscriptions,
                                &mut trades_subscriptions,
                                &mut balances_subscriptions,
                                &mut positions_subscriptions,
                                &mut funding_subscriptions
                            ).await {
                                error!("Error handling client message: {e:?}");
                                break;
                            }
                        }
                        Some(Err(e)) => {
                            error!("WebSocket error: {e:?}");
                            break;
                        }
                        None => {
                            debug!("WebSocket client {id} stream ended");
                            break;
                        }
                    }
                }

                _ = interval.tick() => {
                    let last_seen = state.read().await.last_seen.get(&id).copied();

                    if tx.try_send(ClientOutbound::Message(Message::Ping(Default::default()))).is_err() {
                        warn!("couldn't enqueue ping for client {id}");
                        break;
                    }

                    match last_seen {
                        Some(seen_at) if seen_at.elapsed() > DEFAULT_TIMEOUT_DURATION => {
                            info!("Client {id} timed out due to inactivity");
                            break;
                        }
                        None => {
                            warn!("No last_seen entry for client {id}");
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }

        {
            let mut state = state.write().await;
            state.writers.remove(&id);
            state.last_seen.remove(&id);

            for coin in book_subscriptions {
                if let Some(set) = state.book_subscriptions.get_mut(&coin) {
                    set.remove(&id);
                }
            }

            for account_id in open_orders_subscriptions {
                if let Some(set) = state.open_orders_subscriptions.get_mut(&account_id) {
                    set.remove(&id);
                }
            }

            for account_id in trades_subscriptions {
                if let Some(set) = state.trades_subscriptions.get_mut(&account_id) {
                    set.remove(&id);
                }
            }

            for account_id in balances_subscriptions {
                if let Some(set) = state.balances_subscriptions.get_mut(&account_id) {
                    set.remove(&id);
                }
            }

            for account_id in positions_subscriptions {
                if let Some(set) = state.positions_subscriptions.get_mut(&account_id) {
                    set.remove(&id);
                }
            }
            for market in funding_subscriptions {
                if let Some(set) = state.funding_subscriptions.get_mut(&market) {
                    set.remove(&id);
                }
            }
        }
        drop(tx);
        let _ = writer_task.await;

        Ok(())
    }

    fn fanout_to_subscribers(
        writers: &HashMap<usize, ClientTx>,
        subscribers: &HashSet<usize>,
        json: &str,
    ) {
        for id in subscribers {
            if let Some(tx) = writers.get(id) {
                let _ = tx.try_send(ClientOutbound::Message(Message::Text(json.to_owned())));
            }
        }
    }

    async fn handle_book_event(state: &SharedState, book: BookData) -> Result<()> {
        let state_guard = state.read().await;

        if let Some(subscribers) = state_guard.book_subscriptions.get(&book.coin) {
            if !subscribers.is_empty() {
                let json = serde_json::to_string(&book)?;
                Self::fanout_to_subscribers(&state_guard.writers, subscribers, &json);
            }
        }

        Ok(())
    }

    async fn handle_balance_event(
        state: &SharedState,
        account_id: String,
        balances: Vec<Balance>,
    ) -> Result<()> {
        let state_guard = state.read().await;

        if let Some(subscribers) = state_guard.balances_subscriptions.get(&account_id) {
            if !subscribers.is_empty() {
                let message = AccountMessage {
                    account: account_id.clone(),
                    message: balances,
                };
                let json = serde_json::to_string(&message)?;
                Self::fanout_to_subscribers(&state_guard.writers, subscribers, &json);
            }
        }

        Ok(())
    }

    async fn handle_open_orders_event(
        state: &SharedState,
        account_id: String,
        order: Order,
    ) -> Result<()> {
        let state_guard = state.read().await;

        if let Some(subscribers) = state_guard.open_orders_subscriptions.get(&account_id) {
            if !subscribers.is_empty() {
                let message = AccountMessage {
                    account: account_id.clone(),
                    message: order,
                };
                let json = serde_json::to_string(&message)?;
                Self::fanout_to_subscribers(&state_guard.writers, subscribers, &json);
            }
        }

        Ok(())
    }

    async fn handle_trade_event(
        state: &SharedState,
        account_id: String,
        trade: Trade,
    ) -> Result<()> {
        let state_guard = state.read().await;

        if let Some(subscribers) = state_guard.trades_subscriptions.get(&account_id) {
            if !subscribers.is_empty() {
                let message = AccountMessage {
                    account: account_id.clone(),
                    message: trade,
                };
                let json = serde_json::to_string(&message)?;
                Self::fanout_to_subscribers(&state_guard.writers, subscribers, &json);
            }
        }

        Ok(())
    }

    async fn handle_position_event(
        state: &SharedState,
        account_id: String,
        position: PositionMetrics,
    ) -> Result<()> {
        let state_guard = state.read().await;

        if let Some(subscribers) = state_guard.positions_subscriptions.get(&account_id) {
            if !subscribers.is_empty() {
                let message = AccountMessage {
                    account: account_id.clone(),
                    message: position,
                };
                let json = serde_json::to_string(&message)?;
                Self::fanout_to_subscribers(&state_guard.writers, subscribers, &json);
            }
        }

        Ok(())
    }

    async fn handle_funding_event(
        state: &SharedState,
        market: Market,
        funding: Decimal,
    ) -> Result<()> {
        let state_guard = state.read().await;

        if let Some(subscribers) = state_guard.funding_subscriptions.get(&market) {
            if !subscribers.is_empty() {
                let funding_data = FundingData { market, funding };
                let json = serde_json::to_string(&funding_data)?;
                Self::fanout_to_subscribers(&state_guard.writers, subscribers, &json);
            }
        }

        Ok(())
    }

    async fn handle_reconnection_request(state: &SharedState) {
        let senders: Vec<ClientTx> = state.read().await.writers.values().cloned().collect();
        for tx in senders {
            let _ = tx.try_send(ClientOutbound::Close);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    enum Disconnect {
        ClientClose,
        ServerClose,
        TransportLoss,
    }

    async fn assert_disconnect_cleanup(disconnect: Disconnect) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::{task::yield_now, time::timeout};
        use tokio_tungstenite::connect_async;
        use tracing::instrument::WithSubscriber;
        use tracing_subscriber::{
            layer::{Context, SubscriberExt},
            Layer,
        };

        struct ErrorCount(Arc<AtomicUsize>);
        impl<S: tracing::Subscriber> Layer<S> for ErrorCount {
            fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
                if *event.metadata().level() == tracing::Level::ERROR {
                    self.0.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        let errors = Arc::new(AtomicUsize::new(0));
        let subscriber = tracing_subscriber::registry().with(ErrorCount(errors.clone()));
        let (exchange, _events) = Exchange::new(Arc::new(RwLock::new(Default::default())));
        let state = Arc::new(RwLock::new(WsServerState::new(Arc::new(RwLock::new(
            exchange,
        )))));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let server_state = state.clone();
        let task = tokio::spawn(
            async move {
                let (stream, _) = listener.accept().await.unwrap();
                WsServer::handle_connection(server_state, stream).await
            }
            .with_subscriber(subscriber),
        );

        let result = timeout(Duration::from_secs(2), async {
            let (mut client, _) = connect_async(url).await.unwrap();
            client.send(Message::Text(
                r#"{"method":"subscribe","subscription":{"type":"l2Book","coin":"BTC/USD-spot"}}"#.into(),
            )).await.unwrap();
            assert!(matches!(client.next().await, Some(Ok(Message::Text(_)))));
            assert_eq!(state.read().await.book_subscriptions["BTC/USD-spot"].len(), 1);
            client.send(Message::Ping(vec![1, 2])).await.unwrap();
            assert_eq!(client.next().await.unwrap().unwrap(), Message::Pong(vec![1, 2]));

            match disconnect {
                Disconnect::ClientClose => {
                    client.close(None).await.unwrap();
                    assert!(matches!(client.next().await, Some(Ok(Message::Close(_)))));
                }
                Disconnect::ServerClose => {
                    WsServer::handle_reconnection_request(&state).await;
                    assert!(matches!(client.next().await, Some(Ok(Message::Close(_)))));
                    client.flush().await.unwrap();
                }
                Disconnect::TransportLoss => {}
            }
            drop(client);
            // Must clean up before the next five-second heartbeat, including EOF.
            while !state.read().await.writers.is_empty() {
                yield_now().await;
            }
        }).await;
        if result.is_err() {
            task.abort();
        }
        let joined = task.await;
        result.expect("disconnect must finish without waiting for the next heartbeat");
        joined.unwrap().unwrap();
        let state = state.read().await;
        assert!(state.writers.is_empty());
        assert!(state.last_seen.is_empty());
        assert!(state.book_subscriptions["BTC/USD-spot"].is_empty());
        assert_eq!(
            errors.load(Ordering::Relaxed),
            usize::from(matches!(disconnect, Disconnect::TransportLoss))
        );
    }

    #[tokio::test]
    async fn client_close_completes_handshake_and_cleans_up_without_errors() {
        assert_disconnect_cleanup(Disconnect::ClientClose).await;
    }

    #[tokio::test]
    async fn server_close_cleans_up_promptly_without_errors() {
        assert_disconnect_cleanup(Disconnect::ServerClose).await;
    }

    #[tokio::test]
    async fn transport_loss_cleans_up_and_logs_error() {
        assert_disconnect_cleanup(Disconnect::TransportLoss).await;
    }

    #[test]
    fn test_serialize_deserialize_l2book_subscription() {
        let json = r#"{
            "method": "subscribe",
            "subscription": {
                "type": "l2Book",
                "coin": "BTC/USD-spot"
            }
        }"#;

        let parsed: Subscription = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.method, Method::Subscribe);
        assert_eq!(
            parsed.subscription,
            Some(SubscriptionType::L2Book {
                coin: "BTC/USD-spot".to_string()
            })
        );
    }

    #[test]
    fn test_serialize_deserialize_open_order_subscription() {
        let json = r#"{
            "method": "subscribe",
            "subscription": {
                "type": "openOrders",
                "accountId": "user123"
            }
        }"#;

        let parsed: Subscription = serde_json::from_str(json).unwrap();
        assert_eq!(
            parsed.subscription,
            Some(SubscriptionType::OpenOrders {
                account_id: "user123".to_string()
            })
        );
    }
}
