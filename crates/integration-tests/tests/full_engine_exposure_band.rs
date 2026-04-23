//! Full end-to-end test for the `exposure_band` strategy. The real `Engine`
//! loads `exposure_band.cwasm` and drives it against a live `MockExchange`.
//!
//! The strategy reads `spot_exposures[account|base]`; to seed a non-zero
//! starting exposure we go through the `initial_cex_balance` override, which
//! is applied by `load_account_exposure` at engine startup and survives an
//! otherwise-empty trade history.

use anyhow::Result;
use integration_tests::{
    hl_eth_usdc_spot_market, hl_spot_account, hl_spot_book_key, hl_spot_instrument,
    hl_spot_venue_book_key, init_tracing, seed::seed_two_sided_book, PreEngineHarness,
    StrategySpec, HL_ACCOUNT_ID,
};
use mock_exchange_adapter::SubscriptionSpec;
use rengine_types::{BalanceKey, Symbol};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::time::Duration;
use tempfile::tempdir;

const TARGET: Decimal = dec!(1.0);

fn eth_balance_key() -> BalanceKey {
    BalanceKey {
        account: hl_spot_account(),
        symbol: Symbol::from("eth"),
    }
}

fn strategy_config() -> String {
    concat!(
        "account = \"hyperliquid|spot|hotwallet\"\n",
        "instrument = \"eth/usdc-spot\"\n",
        "base = \"eth\"\n",
        "lower_bound = \"0.5\"\n",
        "upper_bound = \"1.5\"\n",
        "target = \"1.0\"\n",
    )
    .to_string()
}

/// Seed a starting exposure by flipping the sign on `initial_cex_balance`: the
/// loader does `trades - initial`, so a negative override with zero trade
/// history becomes a positive seeded exposure.
async fn seed_eth_exposure(db_path: &str, amount: Decimal) -> Result<()> {
    use rengine_db::DuckDb;
    use rengine_interfaces::db::TradesRepository;
    let db = DuckDb::new(db_path).await?;
    db.upsert_initial_cex_balance(hl_spot_account(), Symbol::from("eth"), -amount)
        .await?;
    Ok(())
}

#[tokio::test]
async fn exposure_band_buys_when_below_lower() -> Result<()> {
    init_tracing();

    let tmp = tempdir()?;
    let db_path = tmp
        .path()
        .join("rengine.duckdb")
        .to_string_lossy()
        .into_owned();

    // Start below the band: 0.2 ETH — strategy should pull exposure up to
    // `target` (1.0) by buying 0.8 ETH against the maker's ask.
    seed_eth_exposure(&db_path, dec!(0.2)).await?;

    let pre = PreEngineHarness::boot(integration_tests::eth_usdc_mapping_inner()).await?;

    // Maker posts a deep ask so the rebalance fills in one shot.
    let (_bid, ask_id) = seed_two_sided_book(
        &pre.client,
        hl_eth_usdc_spot_market(),
        "eth",
        "usdc",
        dec!(2999),
        dec!(3001),
    )
    .await?;
    pre.client.cancel_order("maker", ask_id).await?;
    mock_exchange::place_limit!(
        pre.client,
        hl_eth_usdc_spot_market(),
        Sell,
        "maker",
        dec!(3001),
        dec!(5)
    )
    .await?;

    pre.client
        .set_balance("usdc", HL_ACCOUNT_ID, dec!(1_000_000))
        .await?;

    let subscriptions = vec![SubscriptionSpec {
        account: hl_spot_account(),
        instruments: vec![hl_spot_instrument()],
    }];
    let strategies =
        [StrategySpec::new("exposure_band", "exposure_band").with_config(strategy_config())];

    let harness = pre
        .start_engine_with_db(subscriptions, &strategies, Vec::new(), Some(db_path))
        .await?;

    harness
        .wait_for("top book seeded", Duration::from_secs(3), |state| {
            state.book.contains_key(&hl_spot_venue_book_key())
        })
        .await?;

    let eth_key = eth_balance_key();

    // Rebalance pulls exposure up to the target (1.0 = 0.2 seed + 0.8 bought).
    harness
        .wait_for(
            "exposure rebalanced to target",
            Duration::from_secs(6),
            |state| state.spot_exposures.get(&eth_key).copied() == Some(TARGET),
        )
        .await?;

    // Stable inside the band: nothing else posts.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        harness.read_open_orders(&hl_spot_book_key()).is_empty(),
        "no resting orders expected once exposure is inside the band"
    );
    {
        let state = harness.state.read();
        assert_eq!(
            state.spot_exposures.get(&eth_key).copied(),
            Some(TARGET),
            "exposure must stay pinned to target"
        );
    }

    harness.stop().await;
    Ok(())
}

#[tokio::test]
async fn exposure_band_sells_when_above_upper() -> Result<()> {
    init_tracing();

    let tmp = tempdir()?;
    let db_path = tmp
        .path()
        .join("rengine.duckdb")
        .to_string_lossy()
        .into_owned();

    // Start above the band: 2.0 ETH — strategy should sell 1.0 ETH to pull
    // exposure back to `target` (1.0).
    seed_eth_exposure(&db_path, dec!(2.0)).await?;

    let pre = PreEngineHarness::boot(integration_tests::eth_usdc_mapping_inner()).await?;

    // Maker posts a deep bid so the rebalance fills in one shot.
    let (bid_id, _ask) = seed_two_sided_book(
        &pre.client,
        hl_eth_usdc_spot_market(),
        "eth",
        "usdc",
        dec!(2999),
        dec!(3001),
    )
    .await?;
    pre.client.cancel_order("maker", bid_id).await?;
    mock_exchange::place_limit!(
        pre.client,
        hl_eth_usdc_spot_market(),
        Buy,
        "maker",
        dec!(2999),
        dec!(5)
    )
    .await?;

    pre.client
        .set_balance("eth", HL_ACCOUNT_ID, dec!(5))
        .await?;

    let subscriptions = vec![SubscriptionSpec {
        account: hl_spot_account(),
        instruments: vec![hl_spot_instrument()],
    }];
    let strategies =
        [StrategySpec::new("exposure_band", "exposure_band").with_config(strategy_config())];

    let harness = pre
        .start_engine_with_db(subscriptions, &strategies, Vec::new(), Some(db_path))
        .await?;

    harness
        .wait_for("top book seeded", Duration::from_secs(3), |state| {
            state.book.contains_key(&hl_spot_venue_book_key())
        })
        .await?;

    let eth_key = eth_balance_key();

    harness
        .wait_for(
            "exposure rebalanced down to target",
            Duration::from_secs(6),
            |state| state.spot_exposures.get(&eth_key).copied() == Some(TARGET),
        )
        .await?;

    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        harness.read_open_orders(&hl_spot_book_key()).is_empty(),
        "no resting orders expected once exposure is inside the band"
    );

    harness.stop().await;
    Ok(())
}

#[tokio::test]
async fn exposure_band_stays_quiet_inside_band() -> Result<()> {
    init_tracing();

    let tmp = tempdir()?;
    let db_path = tmp
        .path()
        .join("rengine.duckdb")
        .to_string_lossy()
        .into_owned();

    // Exposure already at target — strategy should emit nothing.
    seed_eth_exposure(&db_path, TARGET).await?;

    let pre = PreEngineHarness::boot(integration_tests::eth_usdc_mapping_inner()).await?;

    seed_two_sided_book(
        &pre.client,
        hl_eth_usdc_spot_market(),
        "eth",
        "usdc",
        dec!(2999),
        dec!(3001),
    )
    .await?;
    pre.client
        .set_balance("usdc", HL_ACCOUNT_ID, dec!(100_000))
        .await?;

    let subscriptions = vec![SubscriptionSpec {
        account: hl_spot_account(),
        instruments: vec![hl_spot_instrument()],
    }];
    let strategies =
        [StrategySpec::new("exposure_band", "exposure_band").with_config(strategy_config())];

    let harness = pre
        .start_engine_with_db(subscriptions, &strategies, Vec::new(), Some(db_path))
        .await?;

    harness
        .wait_for("top book seeded", Duration::from_secs(3), |state| {
            state.book.contains_key(&hl_spot_venue_book_key())
        })
        .await?;

    // Give the strategy a generous window to (not) trade.
    tokio::time::sleep(Duration::from_secs(1)).await;

    let eth_key = eth_balance_key();
    {
        let state = harness.state.read();
        assert_eq!(
            state.spot_exposures.get(&eth_key).copied(),
            Some(TARGET),
            "exposure inside band must not change"
        );
    }
    assert!(
        harness.read_open_orders(&hl_spot_book_key()).is_empty(),
        "no orders expected when exposure is inside the band"
    );

    harness.stop().await;
    Ok(())
}
