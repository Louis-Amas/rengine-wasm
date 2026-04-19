//! Adapter-level end-to-end: boots the real rengine `Engine` with no
//! strategies loaded, drives orders/cancels/fills on a `MockExchange` through
//! the adapter's `ExchangeExecution` impl, and asserts the *engine's own*
//! `State` reflects balances, resting orders, fills, exposure, and perp
//! positions. No hand-rolled replayer — the real engine owns state mutation.

use anyhow::Result;
use integration_tests::{
    init_tracing, mock_account, mock_btc_usd_spot_book_key, mock_btc_usd_spot_instrument,
    mock_btc_usd_spot_market, mock_eth_usdc_perp_book_key, mock_eth_usdc_perp_instrument,
    mock_eth_usdc_perp_market, mock_mapping_inner, EngineHarness, PreEngineHarness, MOCK_TRADER,
};
use mock_exchange::place_limit;
use mock_exchange_adapter::SubscriptionSpec;
use rengine_interfaces::{db::TradesRepository, ExchangeExecution};
use rengine_types::{BalanceKey, MarketType, OrderInfo, OrderReference, Side, Symbol, TimeInForce};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::time::{Duration, Instant};

async fn start_harness() -> Result<EngineHarness> {
    let pre = PreEngineHarness::boot(mock_mapping_inner()).await?;
    let subscriptions = vec![
        SubscriptionSpec {
            account: mock_account(MarketType::Spot),
            instruments: vec![mock_btc_usd_spot_instrument()],
        },
        SubscriptionSpec {
            account: mock_account(MarketType::Perp),
            instruments: vec![mock_eth_usdc_perp_instrument()],
        },
    ];
    pre.start_engine(subscriptions, &[]).await
}

#[tokio::test]
async fn engine_state_reflects_spot_fill_from_adapter() -> Result<()> {
    init_tracing();
    let harness = start_harness().await?;

    harness.client.set_balance("BTC", "maker", dec!(5)).await?;
    place_limit!(
        harness.client,
        mock_btc_usd_spot_market(),
        Sell,
        "maker",
        dec!(30_000),
        dec!(1);
        tif = Gtc
    )
    .await?;
    harness
        .client
        .set_balance("USD", MOCK_TRADER, dec!(60_000))
        .await?;

    let executor = harness.bound_executor(mock_account(MarketType::Spot));
    let market_buy = OrderInfo::new(
        Side::Bid,
        Decimal::ZERO,
        dec!(0.4),
        TimeInForce::GoodUntilCancelled,
    )
    .with_order_type(rengine_types::OrderType::Market);
    executor
        .post_orders(vec![(mock_btc_usd_spot_instrument(), market_buy)])
        .await?;

    let spot_account = mock_account(MarketType::Spot);
    let btc_key = BalanceKey {
        account: spot_account.clone(),
        symbol: Symbol::from("BTC"),
    };
    let usd_key = BalanceKey {
        account: spot_account,
        symbol: Symbol::from("USD"),
    };
    harness
        .wait_for("fill reflected in state", Duration::from_secs(2), |state| {
            state.balances.get(&btc_key).copied() == Some(dec!(0.4))
                && state.balances.get(&usd_key).copied() == Some(dec!(48_000))
        })
        .await?;

    let open = harness.read_open_orders(&mock_btc_usd_spot_book_key());
    assert!(
        open.is_empty(),
        "no resting order after market fill: {open:?}"
    );

    // Trades drive `Action::RecordTrades`, which feeds `TradesExposure` and
    // publishes deltas into `spot_exposures`.
    harness
        .wait_for(
            "spot_exposures reflect the fill",
            Duration::from_secs(2),
            |state| {
                state.spot_exposures.get(&btc_key).copied() == Some(dec!(0.4))
                    && state.spot_exposures.get(&usd_key).copied() == Some(dec!(-12_000))
            },
        )
        .await?;

    harness.stop().await;
    Ok(())
}

#[tokio::test]
async fn engine_state_reflects_spot_exposure_across_buy_then_sell() -> Result<()> {
    init_tracing();
    let harness = start_harness().await?;

    harness.client.set_balance("BTC", "maker", dec!(10)).await?;
    harness
        .client
        .set_balance("USD", "maker", dec!(1_000_000))
        .await?;
    place_limit!(
        harness.client,
        mock_btc_usd_spot_market(),
        Sell,
        "maker",
        dec!(30_000),
        dec!(1);
        tif = Gtc
    )
    .await?;
    place_limit!(
        harness.client,
        mock_btc_usd_spot_market(),
        Buy,
        "maker",
        dec!(28_000),
        dec!(1);
        tif = Gtc
    )
    .await?;

    harness
        .client
        .set_balance("USD", MOCK_TRADER, dec!(100_000))
        .await?;
    harness
        .client
        .set_balance("BTC", MOCK_TRADER, dec!(1))
        .await?;

    let executor = harness.bound_executor(mock_account(MarketType::Spot));
    let buy = OrderInfo::new(
        Side::Bid,
        Decimal::ZERO,
        dec!(0.5),
        TimeInForce::GoodUntilCancelled,
    )
    .with_order_type(rengine_types::OrderType::Market);
    executor
        .post_orders(vec![(mock_btc_usd_spot_instrument(), buy)])
        .await?;

    let btc_key = BalanceKey {
        account: mock_account(MarketType::Spot),
        symbol: Symbol::from("BTC"),
    };
    let usd_key = BalanceKey {
        account: mock_account(MarketType::Spot),
        symbol: Symbol::from("USD"),
    };
    harness
        .wait_for("buy exposures booked", Duration::from_secs(2), |state| {
            state.spot_exposures.get(&btc_key).copied() == Some(dec!(0.5))
                && state.spot_exposures.get(&usd_key).copied() == Some(dec!(-15_000))
        })
        .await?;

    let sell = OrderInfo::new(
        Side::Ask,
        Decimal::ZERO,
        dec!(0.3),
        TimeInForce::GoodUntilCancelled,
    )
    .with_order_type(rengine_types::OrderType::Market);
    executor
        .post_orders(vec![(mock_btc_usd_spot_instrument(), sell)])
        .await?;

    // Net exposure: +0.2 BTC, -15_000 + 8_400 = -6_600 USD
    harness
        .wait_for(
            "sell exposures accumulated",
            Duration::from_secs(2),
            |state| {
                state.spot_exposures.get(&btc_key).copied() == Some(dec!(0.2))
                    && state.spot_exposures.get(&usd_key).copied() == Some(dec!(-6_600))
            },
        )
        .await?;

    harness.stop().await;
    Ok(())
}

#[tokio::test]
async fn engine_state_reflects_spot_resting_order_then_cancel() -> Result<()> {
    init_tracing();
    let harness = start_harness().await?;

    harness
        .client
        .set_balance("BTC", MOCK_TRADER, dec!(2))
        .await?;

    let executor = harness.bound_executor(mock_account(MarketType::Spot));
    let order = OrderInfo::new(
        Side::Ask,
        dec!(30_000),
        dec!(1),
        TimeInForce::GoodUntilCancelled,
    );
    executor
        .post_orders(vec![(mock_btc_usd_spot_instrument(), order)])
        .await?;

    let book_key = mock_btc_usd_spot_book_key();
    harness
        .wait_for("resting order in state", Duration::from_secs(2), |state| {
            state
                .open_orders
                .get(&book_key)
                .map(|m| m.len() == 1)
                .unwrap_or(false)
        })
        .await?;

    let orders = harness.read_open_orders(&book_key);
    let (order_id, info) = orders.iter().next().unwrap();
    assert_eq!(info.side, Side::Ask);
    assert_eq!(info.price, dec!(30_000));
    assert_eq!(info.size, dec!(1));

    let btc_key = BalanceKey {
        account: mock_account(MarketType::Spot),
        symbol: Symbol::from("BTC"),
    };
    harness
        .wait_for("balance locked", Duration::from_secs(2), |state| {
            state.balances.get(&btc_key).copied() == Some(dec!(1))
        })
        .await?;

    let order_id = order_id.clone();
    executor
        .cancel_orders(vec![(
            mock_btc_usd_spot_instrument(),
            OrderReference::ExternalOrderId(order_id.into()),
        )])
        .await?;

    harness
        .wait_for(
            "order removed from state",
            Duration::from_secs(2),
            |state| {
                state
                    .open_orders
                    .get(&book_key)
                    .map(|m| m.is_empty())
                    .unwrap_or(true)
            },
        )
        .await?;

    harness
        .wait_for("balance unlocked", Duration::from_secs(2), |state| {
            state.balances.get(&btc_key).copied() == Some(dec!(2))
        })
        .await?;

    harness.stop().await;
    Ok(())
}

#[tokio::test]
async fn engine_state_reflects_perp_position_from_adapter() -> Result<()> {
    init_tracing();
    let harness = start_harness().await?;

    harness
        .client
        .set_balance("USDC", "mm", dec!(1_000_000_000))
        .await?;
    place_limit!(
        harness.client,
        mock_eth_usdc_perp_market(),
        Sell,
        "mm",
        dec!(3_001),
        dec!(100)
    )
    .await?;
    place_limit!(
        harness.client,
        mock_eth_usdc_perp_market(),
        Buy,
        "mm",
        dec!(2_999),
        dec!(100)
    )
    .await?;

    harness
        .client
        .set_balance("USDC", MOCK_TRADER, dec!(30_000))
        .await?;

    let executor = harness.bound_executor(mock_account(MarketType::Perp));
    let order = OrderInfo::new(
        Side::Bid,
        Decimal::ZERO,
        dec!(5),
        TimeInForce::GoodUntilCancelled,
    )
    .with_order_type(rengine_types::OrderType::Market);
    executor
        .post_orders(vec![(mock_eth_usdc_perp_instrument(), order)])
        .await?;

    let book_key = mock_eth_usdc_perp_book_key();
    harness
        .wait_for("perp position tracked", Duration::from_secs(2), |state| {
            state.positions.get(&book_key).copied() == Some(dec!(5))
        })
        .await?;

    harness.stop().await;
    Ok(())
}

/// Poll a `TradesRepository` until `predicate` is true or we time out. DuckDB
/// writes are spawned off the engine's crank loop, so asserts need to wait for
/// the write to commit instead of reading synchronously.
async fn wait_for_db<F, Fut>(label: &str, timeout: Duration, mut predicate: F) -> Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<bool>>,
{
    let deadline = Instant::now() + timeout;
    loop {
        if predicate().await? {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(anyhow::anyhow!(
                "timed out after {timeout:?} waiting for: {label}"
            ));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// After a spot fill, the new `DuckDb`-backed path in the refactor must persist:
///   - the raw trade row via `TradesRepository::list_trades`,
///   - the derived per-(base, quote) exposure via
///     `TradesRepository::load_exposures`.
/// Both are populated off the engine's crank loop by
/// `TradesExposure::apply_trades`, so the test waits for commit visibility.
#[tokio::test]
async fn duckdb_persists_spot_trade_and_exposure_after_fill() -> Result<()> {
    init_tracing();
    let harness = start_harness().await?;

    // Seed maker and trigger a 0.4 BTC buy at 30_000 USD/BTC on the mock.
    harness.client.set_balance("BTC", "maker", dec!(5)).await?;
    place_limit!(
        harness.client,
        mock_btc_usd_spot_market(),
        Sell,
        "maker",
        dec!(30_000),
        dec!(1);
        tif = Gtc
    )
    .await?;
    harness
        .client
        .set_balance("USD", MOCK_TRADER, dec!(60_000))
        .await?;

    let executor = harness.bound_executor(mock_account(MarketType::Spot));
    let market_buy = OrderInfo::new(
        Side::Bid,
        Decimal::ZERO,
        dec!(0.4),
        TimeInForce::GoodUntilCancelled,
    )
    .with_order_type(rengine_types::OrderType::Market);
    executor
        .post_orders(vec![(mock_btc_usd_spot_instrument(), market_buy)])
        .await?;

    let spot_account = mock_account(MarketType::Spot);

    // --- 1. `list_trades` returns the raw fill row. ---
    let duckdb = harness.duckdb.clone();
    wait_for_db(
        "trade row persisted in duckdb",
        Duration::from_secs(3),
        || {
            let duckdb = duckdb.clone();
            let account = spot_account.clone();
            async move {
                let trades = duckdb.list_trades(account).await?;
                Ok(trades.len() == 1)
            }
        },
    )
    .await?;

    let trades = harness.duckdb.list_trades(spot_account.clone()).await?;
    assert_eq!(trades.len(), 1, "exactly one trade row");
    let trade = &trades[0];
    assert_eq!(trade.base.as_str(), "BTC");
    assert_eq!(trade.quote.as_str(), "USD");
    assert_eq!(trade.side, "bid", "buy side = bid");
    assert_eq!(trade.price, dec!(30_000));
    assert_eq!(trade.size, dec!(0.4));

    // --- 2. `load_exposures` returns the same numbers the engine State has. ---
    wait_for_db(
        "exposure row persisted in duckdb",
        Duration::from_secs(3),
        || {
            let duckdb = harness.duckdb.clone();
            let account = spot_account.clone();
            async move {
                let exposures = duckdb.load_exposures(account).await?;
                Ok(!exposures.is_empty())
            }
        },
    )
    .await?;

    let exposures = harness.duckdb.load_exposures(spot_account.clone()).await?;
    let eth_usdc = exposures
        .iter()
        .find(|e| e.base == Symbol::from("BTC") && e.quote == Symbol::from("USD"))
        .expect("BTC/USD exposure recorded");
    assert_eq!(eth_usdc.base_exposure, dec!(0.4), "+0.4 BTC");
    assert_eq!(
        eth_usdc.quote_exposure,
        dec!(-12_000),
        "-0.4 * 30_000 USD paid"
    );

    // Sanity check: the persisted exposure matches the in-memory state.
    let btc_key = BalanceKey {
        account: spot_account.clone(),
        symbol: Symbol::from("BTC"),
    };
    let usd_key = BalanceKey {
        account: spot_account,
        symbol: Symbol::from("USD"),
    };
    {
        let st = harness.state.read();
        assert_eq!(
            st.spot_exposures.get(&btc_key).copied(),
            Some(eth_usdc.base_exposure)
        );
        assert_eq!(
            st.spot_exposures.get(&usd_key).copied(),
            Some(eth_usdc.quote_exposure)
        );
    }

    harness.stop().await;
    Ok(())
}

/// Exposures load cumulatively over several fills. Two sequential buys should
/// combine into a single row with summed base/quote exposure.
#[tokio::test]
async fn duckdb_exposure_accumulates_across_multiple_fills() -> Result<()> {
    init_tracing();
    let harness = start_harness().await?;

    harness
        .client
        .set_balance("BTC", "maker", dec!(10))
        .await?;
    place_limit!(
        harness.client,
        mock_btc_usd_spot_market(),
        Sell,
        "maker",
        dec!(30_000),
        dec!(1);
        tif = Gtc
    )
    .await?;
    place_limit!(
        harness.client,
        mock_btc_usd_spot_market(),
        Sell,
        "maker",
        dec!(30_100),
        dec!(1);
        tif = Gtc
    )
    .await?;
    harness
        .client
        .set_balance("USD", MOCK_TRADER, dec!(100_000))
        .await?;

    let executor = harness.bound_executor(mock_account(MarketType::Spot));
    let mk_buy = |size: Decimal| {
        OrderInfo::new(Side::Bid, Decimal::ZERO, size, TimeInForce::GoodUntilCancelled)
            .with_order_type(rengine_types::OrderType::Market)
    };

    // First fill: 0.2 BTC @ 30_000 → +0.2 BTC, -6_000 USD.
    executor
        .post_orders(vec![(mock_btc_usd_spot_instrument(), mk_buy(dec!(0.2)))])
        .await?;
    // Second fill: 0.3 BTC @ 30_000 → +0.3 BTC, -9_000 USD (still hitting the
    // 30_000 resting ask — its 1 BTC size accommodates both fills).
    executor
        .post_orders(vec![(mock_btc_usd_spot_instrument(), mk_buy(dec!(0.3)))])
        .await?;

    let spot_account = mock_account(MarketType::Spot);
    wait_for_db(
        "two trades persisted",
        Duration::from_secs(3),
        || {
            let duckdb = harness.duckdb.clone();
            let account = spot_account.clone();
            async move {
                let trades = duckdb.list_trades(account).await?;
                Ok(trades.len() == 2)
            }
        },
    )
    .await?;

    let exposures = harness.duckdb.load_exposures(spot_account).await?;
    let combined = exposures
        .iter()
        .find(|e| e.base == Symbol::from("BTC") && e.quote == Symbol::from("USD"))
        .expect("BTC/USD exposure recorded");
    assert_eq!(combined.base_exposure, dec!(0.5), "0.2 + 0.3");
    assert_eq!(
        combined.quote_exposure,
        dec!(-15_000),
        "-6_000 + -9_000"
    );

    harness.stop().await;
    Ok(())
}

/// Stress test: drive 100 market buys through the adapter, verify every
/// trade row lands in DuckDB and the final exposure is the exact sum.
///
/// Serialized on purpose (one fill at a time, each awaited), because farming
/// out post_orders in parallel creates duplicate trade ids at the mock when
/// many identical orders race through, and that's not what we're testing here.
#[tokio::test]
async fn duckdb_persists_100_fills_with_correct_cumulative_exposure() -> Result<()> {
    init_tracing();
    let harness = start_harness().await?;

    const N: usize = 100;
    let fill_size = dec!(0.01); // 0.01 BTC each
    let price = dec!(30_000);
    let expected_base: Decimal = fill_size * Decimal::from(N as i64); // 1.0 BTC
    let expected_quote: Decimal = -price * expected_base; // -30_000 USD

    // Maker's ask sized to cover the whole run (N * fill_size = 1 BTC).
    harness.client.set_balance("BTC", "maker", dec!(2)).await?;
    place_limit!(
        harness.client,
        mock_btc_usd_spot_market(),
        Sell,
        "maker",
        price,
        expected_base;
        tif = Gtc
    )
    .await?;
    // Trader gets enough USD to cover the whole run at `price`.
    harness
        .client
        .set_balance("USD", MOCK_TRADER, price * expected_base * dec!(2))
        .await?;

    let executor = harness.bound_executor(mock_account(MarketType::Spot));
    for _ in 0..N {
        let order = OrderInfo::new(
            Side::Bid,
            Decimal::ZERO,
            fill_size,
            TimeInForce::GoodUntilCancelled,
        )
        .with_order_type(rengine_types::OrderType::Market);
        executor
            .post_orders(vec![(mock_btc_usd_spot_instrument(), order)])
            .await?;
    }

    let spot_account = mock_account(MarketType::Spot);
    // Persistence is async off the crank loop, so poll until all rows are in.
    wait_for_db(
        "100 trade rows persisted",
        Duration::from_secs(10),
        || {
            let duckdb = harness.duckdb.clone();
            let account = spot_account.clone();
            async move {
                let trades = duckdb.list_trades(account).await?;
                Ok(trades.len() == N)
            }
        },
    )
    .await?;

    // Every row is the same fill shape; verify in aggregate rather than
    // per-row to keep the assertion compact.
    let trades = harness.duckdb.list_trades(spot_account.clone()).await?;
    assert_eq!(trades.len(), N);
    let total_base: Decimal = trades.iter().map(|t| t.size).sum();
    assert_eq!(total_base, expected_base, "sum of trade sizes");
    assert!(
        trades.iter().all(|t| t.price == price
            && t.size == fill_size
            && t.side == "bid"
            && t.base.as_str() == "BTC"
            && t.quote.as_str() == "USD"),
        "all trades share the same shape"
    );
    // Trade IDs must be unique — duplicates would mean the exposure dedup
    // filter (`seen_trade`) silently dropped fills.
    let unique_ids: std::collections::HashSet<_> = trades.iter().map(|t| t.trade_id).collect();
    assert_eq!(unique_ids.len(), N, "every fill has a distinct trade id");

    // Exposure sum must match the in-memory and persisted views.
    let exposures = harness.duckdb.load_exposures(spot_account.clone()).await?;
    let btc_usd = exposures
        .iter()
        .find(|e| e.base == Symbol::from("BTC") && e.quote == Symbol::from("USD"))
        .expect("BTC/USD exposure recorded");
    assert_eq!(btc_usd.base_exposure, expected_base);
    assert_eq!(btc_usd.quote_exposure, expected_quote);

    let btc_key = BalanceKey {
        account: spot_account.clone(),
        symbol: Symbol::from("BTC"),
    };
    let usd_key = BalanceKey {
        account: spot_account,
        symbol: Symbol::from("USD"),
    };
    {
        let st = harness.state.read();
        assert_eq!(st.spot_exposures.get(&btc_key).copied(), Some(expected_base));
        assert_eq!(st.spot_exposures.get(&usd_key).copied(), Some(expected_quote));
    }

    harness.stop().await;
    Ok(())
}
