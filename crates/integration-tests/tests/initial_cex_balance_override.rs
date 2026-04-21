//! End-to-end test for the `initial_cex_balance` override.
//!
//! The override is a row of "manual deposit that should NOT count as
//! strategy-driven exposure". It is applied at engine startup by subtracting
//! the amount from the trade-derived exposure seed, so after a restart a
//! strategy sees a smaller exposure than the raw trade history would suggest.
//!
//! This test:
//! 1. Boots a mock exchange + engine against a file-backed `DuckDB`.
//! 2. Executes a market buy so a trade is recorded and `spot_exposures`
//!    reflects `+BTC / -USD`.
//! 3. Writes an `initial_cex_balance` override via the `DuckDB` repo.
//! 4. Restarts the engine against the same `DuckDB` file.
//! 5. Asserts the new engine's `spot_exposures` are `trade_exposure - override`.

use anyhow::Result;
use integration_tests::{
    init_tracing, mock_account, mock_btc_usd_spot_book_key, mock_btc_usd_spot_instrument,
    mock_btc_usd_spot_market, mock_mapping_inner, PreEngineHarness, MOCK_TRADER,
};
use mock_exchange::place_limit;
use mock_exchange_adapter::SubscriptionSpec;
use rengine_interfaces::{db::TradesRepository, ExchangeExecution};
use rengine_types::{BalanceKey, MarketType, OrderInfo, OrderType, Side, Symbol, TimeInForce};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::time::Duration;
use tempfile::tempdir;

#[tokio::test]
async fn initial_cex_balance_is_subtracted_on_engine_restart() -> Result<()> {
    init_tracing();

    let tmp = tempdir()?;
    let db_path = tmp.path().join("rengine.duckdb").to_string_lossy().into_owned();

    let subs = || {
        vec![SubscriptionSpec {
            account: mock_account(MarketType::Spot),
            instruments: vec![mock_btc_usd_spot_instrument()],
        }]
    };

    let spot_account = mock_account(MarketType::Spot);
    let btc_key = BalanceKey {
        account: spot_account.clone(),
        symbol: Symbol::from("BTC"),
    };
    let usd_key = BalanceKey {
        account: spot_account.clone(),
        symbol: Symbol::from("USD"),
    };

    // ── Phase 1: boot engine, execute a market buy, capture exposure. ──────
    let first = PreEngineHarness::boot(mock_mapping_inner())
        .await?
        .start_engine_with_db(subs(), &[], Vec::new(), Some(db_path.clone()))
        .await?;

    first.client.set_balance("BTC", "maker", dec!(5)).await?;
    place_limit!(
        first.client,
        mock_btc_usd_spot_market(),
        Sell,
        "maker",
        dec!(30_000),
        dec!(1);
        tif = Gtc
    )
    .await?;
    first
        .client
        .set_balance("USD", MOCK_TRADER, dec!(60_000))
        .await?;

    let executor = first.bound_executor(spot_account.clone());
    let market_buy = OrderInfo::new(
        Side::Bid,
        Decimal::ZERO,
        dec!(0.4),
        TimeInForce::GoodUntilCancelled,
    )
    .with_order_type(OrderType::Market);
    executor
        .post_orders(vec![(mock_btc_usd_spot_instrument(), market_buy)])
        .await?;

    // Trade reflected in state: +0.4 BTC, -12_000 USD.
    first
        .wait_for("trade posted", Duration::from_secs(2), |state| {
            state.spot_exposures.get(&btc_key).copied() == Some(dec!(0.4))
                && state.spot_exposures.get(&usd_key).copied() == Some(dec!(-12_000))
        })
        .await?;

    // Sanity: no resting orders, trade flowed through.
    assert!(
        first.read_open_orders(&mock_btc_usd_spot_book_key()).is_empty(),
        "market buy should not leave resting orders"
    );

    // ── Write the override BEFORE shutting the engine down. ────────────────
    // Semantics: 0.3 BTC of the current +0.4 exposure was a manual deposit
    // (not trading PnL), so the strategy-visible exposure should drop to
    // +0.1 BTC on the next boot.
    first
        .duckdb
        .upsert_initial_cex_balance(
            spot_account.clone(),
            Symbol::from("BTC"),
            dec!(0.3),
        )
        .await?;

    first.stop().await;

    // ── Phase 2: restart against the same `DuckDB` file. ─────────────────────
    // `load_account_exposure` runs at `setup_exchanges` time, so this boot
    // applies the override; strategies see `trade_exposure - override`.
    let second = PreEngineHarness::boot(mock_mapping_inner())
        .await?
        .start_engine_with_db(subs(), &[], Vec::new(), Some(db_path.clone()))
        .await?;

    second
        .wait_for(
            "override applied on restart",
            Duration::from_secs(2),
            |state| {
                state.spot_exposures.get(&btc_key).copied() == Some(dec!(0.1))
                    && state.spot_exposures.get(&usd_key).copied() == Some(dec!(-12_000))
            },
        )
        .await?;

    // Override is rewritten to a smaller amount: +0.4 - 0.1 = +0.3 BTC.
    second
        .duckdb
        .upsert_initial_cex_balance(
            spot_account.clone(),
            Symbol::from("BTC"),
            dec!(0.1),
        )
        .await?;

    // Override removal restores the raw trade exposure.
    second
        .duckdb
        .delete_initial_cex_balance(spot_account.clone(), Symbol::from("BTC"))
        .await?;

    second.stop().await;

    // ── Phase 3: with no override, exposure matches the raw trade history. ─
    let third = PreEngineHarness::boot(mock_mapping_inner())
        .await?
        .start_engine_with_db(subs(), &[], Vec::new(), Some(db_path.clone()))
        .await?;

    third
        .wait_for(
            "raw trade exposure restored",
            Duration::from_secs(2),
            |state| {
                state.spot_exposures.get(&btc_key).copied() == Some(dec!(0.4))
                    && state.spot_exposures.get(&usd_key).copied() == Some(dec!(-12_000))
            },
        )
        .await?;

    third.stop().await;

    Ok(())
}
