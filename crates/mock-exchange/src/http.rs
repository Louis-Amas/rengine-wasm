use crate::{
    exchange::Exchange,
    types::{Balance, BookData, EngineOrder, LatencyConfig, Market, OrderAction},
};
use anyhow::Result;
use axum::{
    debug_handler,
    extract::{Extension, Json, Path, Query},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post, put},
    serve, Router,
};
use chrono::Utc;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::{net::SocketAddr, sync::Arc};
use tokio::{
    net::TcpListener,
    sync::{mpsc::UnboundedSender, RwLock},
};
use tracing::{error, info, warn};

#[derive(Deserialize, Serialize)]
pub struct BalanceInput {
    pub amount: Decimal,
    pub account: String,
}

#[derive(Deserialize)]
struct GetBookParams {
    depth: Option<usize>,
}

#[derive(Deserialize, Serialize)]
pub struct FundingInput {
    pub rate: Decimal,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct OrderResponse {
    pub id: u64,
    #[serde(default)]
    pub filled_size: Decimal,
    #[serde(default)]
    pub average_price: Decimal,
    #[serde(default)]
    pub resting: bool,
}

#[derive(Serialize)]
struct AccountSummary {
    account_id: String,
    balances: Vec<Balance>,
}

/// Every account with at least one non-zero total balance. Zero-total accounts
/// are suppressed so clients (e.g. the mock UI dropdown) don't surface stale
/// funding shells.
async fn list_accounts(
    Extension(exchange): Extension<Arc<RwLock<Exchange>>>,
) -> Json<Vec<AccountSummary>> {
    let exchange = exchange.read().await;
    let mut out: Vec<AccountSummary> = exchange
        .state
        .accounts
        .iter()
        .filter_map(|(account_id, account)| {
            let balances: Vec<Balance> = account
                .get_balances()
                .into_iter()
                .filter(|b| !b.total.is_zero())
                .collect();
            if balances.is_empty() {
                None
            } else {
                Some(AccountSummary {
                    account_id: account_id.clone(),
                    balances,
                })
            }
        })
        .collect();
    out.sort_by(|a, b| a.account_id.cmp(&b.account_id));
    Json(out)
}

async fn list_markets(Extension(exchange): Extension<Arc<RwLock<Exchange>>>) -> Json<Vec<Market>> {
    let exchange = exchange.read().await;
    let markets: Vec<Market> = exchange.state.engine.markets.keys().cloned().collect();
    Json(markets)
}

async fn get_orderbook(
    Path((market_type, base, quote)): Path<(String, String, String)>,
    Query(params): Query<GetBookParams>,
    Extension(exchange): Extension<Arc<RwLock<Exchange>>>,
    Extension(latency_config): Extension<Arc<RwLock<LatencyConfig>>>,
) -> Result<Json<BookData>, (StatusCode, &'static str)> {
    let depth = params.depth.unwrap_or(10);
    let time = Utc::now();

    let market: Market = format!("{base}/{quote}-{market_type}")
        .parse()
        .map_err(|_| (StatusCode::BAD_REQUEST, ""))?;
    let book = {
        let exchange = exchange.read().await;
        exchange
            .state
            .engine
            .get_book_data(&market, time, depth)
            .unwrap_or_else(|| BookData::new(market.to_string()))
    };
    latency_config.read().await.wait_http_latency().await;
    Ok(Json(book))
}

async fn get_open_orders(
    Path((market_type, base, quote, account)): Path<(String, String, String, String)>,
    Extension(exchange): Extension<Arc<RwLock<Exchange>>>,
    Extension(latency_config): Extension<Arc<RwLock<LatencyConfig>>>,
) -> Result<Json<Vec<EngineOrder>>, (StatusCode, &'static str)> {
    let market: Market = format!("{base}/{quote}-{market_type}")
        .parse()
        .map_err(|_| (StatusCode::BAD_REQUEST, ""))?;
    let orders = {
        let exchange = exchange.read().await;
        exchange.get_open_orders_in_market(&account, &market)
    };
    latency_config.read().await.wait_http_latency().await;
    Ok(Json(orders))
}

async fn put_balance(
    Path(currency): Path<String>,
    Extension(exchange): Extension<Arc<RwLock<Exchange>>>,
    Json(input): Json<BalanceInput>,
) -> StatusCode {
    let mut exchange = exchange.write().await;
    exchange.set_balance(input.account, currency, input.amount);
    StatusCode::NO_CONTENT
}

async fn put_funding(
    Path((market_type, base, quote)): Path<(String, String, String)>,
    Extension(exchange): Extension<Arc<RwLock<Exchange>>>,
    Json(input): Json<FundingInput>,
) -> StatusCode {
    let mut exchange = exchange.write().await;
    let Ok(market) = format!("{base}/{quote}-{market_type}").parse() else {
        return StatusCode::BAD_REQUEST;
    };
    if exchange.set_funding(market, input.rate).is_err() {
        return StatusCode::BAD_REQUEST;
    }
    StatusCode::NO_CONTENT
}

#[debug_handler]
async fn post_order(
    Extension(exchange): Extension<Arc<RwLock<Exchange>>>,
    Extension(latency_config): Extension<Arc<RwLock<LatencyConfig>>>,
    Json(action): Json<OrderAction>,
) -> impl IntoResponse {
    let mut exchange = exchange.write().await;
    info!("received action {action:?}");
    let result = match action {
        OrderAction::Place(place) => match exchange.execute_order_detailed(&place.market, place.order) {
            Ok(summary) => (
                StatusCode::CREATED,
                Json(OrderResponse {
                    id: summary.id,
                    filled_size: summary.filled_size,
                    average_price: summary.average_price,
                    resting: summary.resting,
                }),
            )
                .into_response(),
            Err(e) => {
                error!("error when placing order {e:?}");
                (StatusCode::BAD_REQUEST, e.to_string()).into_response()
            }
        },
        OrderAction::Modify(modify) => match exchange.modify_order(modify) {
            Ok(()) => StatusCode::CREATED.into_response(),
            Err(e) => {
                error!("error when modifying order {e:?}");
                (StatusCode::BAD_REQUEST, e.to_string()).into_response()
            }
        },
        OrderAction::Cancel(cancel) => {
            if exchange.cancel_order(&cancel.account, cancel.order_id) {
                StatusCode::CREATED.into_response()
            } else {
                StatusCode::NOT_FOUND.into_response()
            }
        }
        OrderAction::CancelAll(cancel) => {
            if exchange.cancel_all_orders(&cancel.account, cancel.market) {
                StatusCode::CREATED.into_response()
            } else {
                StatusCode::NOT_FOUND.into_response()
            }
        }
    };

    // Response latency must not hold the matching lock: another request can
    // legitimately fill/cancel an order while this response is in flight.
    drop(exchange);
    latency_config.read().await.wait_http_latency().await;

    result
}

async fn post_reconnection(
    Extension(reconnection_tx): Extension<UnboundedSender<()>>,
) -> StatusCode {
    if let Err(err) = reconnection_tx.send(()) {
        warn!("couldn't send reconnection {err:?}");
    }

    StatusCode::NO_CONTENT
}

async fn post_latency(
    Extension(latency_config): Extension<Arc<RwLock<LatencyConfig>>>,
    Json(config): Json<LatencyConfig>,
) -> StatusCode {
    *latency_config.write().await = config;
    StatusCode::NO_CONTENT
}

pub struct HttpServer;

impl HttpServer {
    pub async fn run(
        exchange: Arc<RwLock<Exchange>>,
        port: u16,
        reconnection_tx: UnboundedSender<()>,
        latency_config: Arc<RwLock<LatencyConfig>>,
    ) -> Result<()> {
        let addr: SocketAddr = format!("0.0.0.0:{port}").parse()?;
        let listener = TcpListener::bind(addr).await?;
        Self::run_with_listener(exchange, listener, reconnection_tx, latency_config).await
    }

    pub async fn run_with_listener(
        exchange: Arc<RwLock<Exchange>>,
        listener: TcpListener,
        reconnection_tx: UnboundedSender<()>,
        latency_config: Arc<RwLock<LatencyConfig>>,
    ) -> Result<()> {
        let app = Router::new()
            .route("/markets", get(list_markets))
            .route("/accounts", get(list_accounts))
            .route(
                "/{market_type}/{base}/{quote}/orderbook",
                get(get_orderbook),
            )
            .route(
                "/{market_type}/{base}/{quote}/openOrders/{account}",
                get(get_open_orders),
            )
            .route("/balance/{currency}", put(put_balance))
            .route("/funding/{market_type}/{base}/{quote}", put(put_funding))
            .route("/", post(post_order))
            .route("/reconnection", post(post_reconnection))
            .route("/latency", post(post_latency))
            .layer(Extension(exchange))
            .layer(Extension(reconnection_tx))
            .layer(Extension(latency_config));

        serve(listener, app).await?;
        Ok(())
    }
}
