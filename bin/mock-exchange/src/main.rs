//! Standalone launcher for the mock exchange.
//!
//! Reads `MOCK_HTTP_PORT` / `MOCK_WS_PORT` / `MOCK_PERSIST_PATH` from the
//! environment and boots a long-lived mock exchange that speaks the same HTTP
//! and WebSocket protocol the integration tests hit in-process.
//!
//! When `MOCK_SEED` is unset or `true`, the default account is pre-funded and
//! a handful of resting limit orders are planted on both sides of
//! `BTC/USDC-perp`, `ETH/USDC-perp`, and `BTC/USDC-spot` so the UI and any
//! connected rengine shows meaningful state without any manual bootstrap.
//!
//! Run with:
//!
//! ```sh
//! cargo run -p mock-exchange-bin
//! ```

use anyhow::Result;
use mock_exchange::{
    exchange::Exchange,
    types::{ExchangeConfig, Market, MarketType, OrderType, PlaceOrder, Side, TimeInForce},
    MockExchange, DEFAULT_ACCOUNT,
};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::env;
use tokio::{signal, sync::RwLock};
use tracing::{info, warn};

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,mock_exchange=debug".into()),
        )
        .init();

    let http_port: u16 = env::var("MOCK_HTTP_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(9000);
    let ws_port: u16 = env::var("MOCK_WS_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(9001);
    let seed = env::var("MOCK_SEED")
        .map(|v| !matches!(v.as_str(), "0" | "false" | "FALSE"))
        .unwrap_or(true);

    let config = env::var("MOCK_PERSIST_PATH").ok().map(|path| ExchangeConfig {
        persistence_path: Some(path),
        ..Default::default()
    });

    info!(http_port, ws_port, seed, "starting mock exchange");
    let mut mock = MockExchange::new(http_port, ws_port, config).await?;

    if seed {
        seed_default_state(&mock.exchange).await;
    }

    signal::ctrl_c().await?;
    info!("ctrl-c received, shutting down");
    mock.stop().await;
    Ok(())
}

async fn seed_default_state(exchange: &RwLock<Exchange>) {
    info!("seeding default account with balances and resting orders");
    let account = DEFAULT_ACCOUNT.to_string();

    let balances: &[(&str, Decimal)] = &[
        ("USDC", dec!(1_000_000)),
        ("USD", dec!(1_000_000)),
        ("BTC", dec!(50)),
        ("ETH", dec!(500)),
    ];

    let markets: &[(MarketType, &str, &str, Decimal, Decimal)] = &[
        (MarketType::Perp, "BTC", "USDC", dec!(65_000), dec!(0.01)),
        (MarketType::Perp, "ETH", "USDC", dec!(3_500), dec!(0.1)),
        (MarketType::Spot, "BTC", "USDC", dec!(65_000), dec!(0.01)),
    ];

    let mut ex = exchange.write().await;

    for (currency, amount) in balances {
        ex.set_balance(account.clone(), (*currency).to_string(), *amount);
    }

    for (market_type, base, quote, mid, size) in markets {
        let market = Market {
            base: (*base).to_string(),
            quote: (*quote).to_string(),
            market_type: *market_type,
        };
        // Plant two levels each side so the book has visible depth.
        let levels: &[(Side, Decimal, Decimal)] = &[
            (Side::Buy, mid - dec!(5), *size),
            (Side::Buy, mid - dec!(15), *size * dec!(2)),
            (Side::Sell, mid + dec!(5), *size),
            (Side::Sell, mid + dec!(15), *size * dec!(2)),
        ];
        for (side, price, qty) in levels {
            let order = PlaceOrder {
                account: account.clone(),
                side: *side,
                order_type: OrderType::Limit {
                    price: *price,
                    tif: TimeInForce::Gtc,
                },
                quantity: *qty,
                cloid: None,
            };
            if let Err(err) = ex.execute_order(&market, order) {
                warn!(?err, ?market, ?side, ?price, "seed order failed");
            }
        }
    }
}
