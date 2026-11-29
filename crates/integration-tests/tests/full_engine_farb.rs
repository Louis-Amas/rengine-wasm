use anyhow::Result;
use integration_tests::{
    hl_eth_usdc_perp_market, hl_eth_usdc_spot_market, hl_perp_account, hl_perp_book_key,
    hl_perp_instrument, hl_perp_venue_book_key, hl_spot_account, hl_spot_book_key,
    hl_spot_instrument, hl_spot_venue_book_key, init_tracing, seed::seed_two_sided_book,
    EngineHarness, PreEngineHarness, StrategySpec, HL_ACCOUNT_ID,
};
use mock_exchange::{client::ExchangeClient, place_limit, types::Market};
use mock_exchange_adapter::SubscriptionSpec;
use rengine_types::{Action, Side, TopBookUpdate};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::{collections::HashSet, time::Duration};
use tokio::time::sleep;

const FUNDING_INDICATOR_KEY: &str = "hyperliquid-funding-eth";


const SPOT_BID: Decimal = dec!(3000);
const SPOT_ASK: Decimal = dec!(3002);
const PERP_BID: Decimal = dec!(2999);
const PERP_ASK: Decimal = dec!(3001);

struct SeedIds {
    spot_bid: u64,
    spot_ask: u64,


    #[allow(dead_code)]
    perp_bid: u64,
    #[allow(dead_code)]
    perp_ask: u64,
}

async fn start_with_farb(funding_rate: Decimal) -> Result<(EngineHarness, SeedIds)> {
    let pre = PreEngineHarness::boot(integration_tests::eth_usdc_mapping_inner()).await?;

    let (spot_bid_id, spot_ask_id) = seed_two_sided_book(
        &pre.client,
        hl_eth_usdc_spot_market(),
        "eth",
        "usdc",
        SPOT_BID,
        SPOT_ASK,
    )
    .await?;
    let (perp_bid_id, perp_ask_id) = seed_two_sided_book(
        &pre.client,
        hl_eth_usdc_perp_market(),
        "eth",
        "usdc",
        PERP_BID,
        PERP_ASK,
    )
    .await?;

    pre.client
        .set_balance("eth", HL_ACCOUNT_ID, dec!(10))
        .await?;
    pre.client
        .set_balance("usdc", HL_ACCOUNT_ID, dec!(100_000))
        .await?;

    let subscriptions = vec![
        SubscriptionSpec {
            account: hl_spot_account(),
            instruments: vec![hl_spot_instrument()],
        },
        SubscriptionSpec {
            account: hl_perp_account(),
            instruments: vec![hl_perp_instrument()],
        },
    ];
    let strategies = [StrategySpec::new("farb", "farb").with_config(concat!(
        "spot_account = \"hyperliquid|spot|hotwallet\"\n",
        "perp_account = \"hyperliquid|perp|hotwallet\"\n",
        "base = \"eth\"\n",
        "quote = \"usdc\"\n",
        "funding_indicator = \"hyperliquid-funding-eth\"\n",
    ))];
    let initial_actions = vec![Action::SetIndicator(
        FUNDING_INDICATOR_KEY.into(),
        funding_rate,
    )];
    let harness = pre
        .start_engine_with(subscriptions, &strategies, initial_actions)
        .await?;
    Ok((
        harness,
        SeedIds {
            spot_bid: spot_bid_id,
            spot_ask: spot_ask_id,
            perp_bid: perp_bid_id,
            perp_ask: perp_ask_id,
        },
    ))
}


async fn shift_book_on_mock(
    client: &ExchangeClient,
    market: Market,
    old_bid_id: u64,
    old_ask_id: u64,
    new_bid: Decimal,
    new_ask: Decimal,
) -> Result<()> {
    let settle = Duration::from_millis(300);
    place_limit!(client, market.clone(), Sell, "maker", new_ask, dec!(1)).await?;
    client.cancel_order("maker", old_ask_id).await?;
    sleep(settle).await;
    place_limit!(client, market.clone(), Buy, "maker", new_bid, dec!(1)).await?;
    client.cancel_order("maker", old_bid_id).await?;
    Ok(())
}

#[tokio::test]
async fn full_engine_farb_goes_long_spot_short_perp_on_positive_funding() -> Result<()> {
    init_tracing();


    let (harness, _) = start_with_farb(dec!(0.001)).await?;


    let spot_key = hl_spot_venue_book_key();
    let perp_key = hl_perp_venue_book_key();
    harness
        .wait_for("both books in state", Duration::from_secs(3), |state| {
            let has_spot = state
                .book
                .get(&spot_key)
                .map(|b| b.top_bid.price == dec!(3000) && b.top_ask.price == dec!(3002))
                .unwrap_or(false);
            let has_perp = state
                .book
                .get(&perp_key)
                .map(|b| b.top_bid.price == dec!(2999) && b.top_ask.price == dec!(3001))
                .unwrap_or(false);
            has_spot && has_perp
        })
        .await?;


    let spot_book_key = hl_spot_book_key();
    harness
        .wait_for("spot long bid posted", Duration::from_secs(5), |state| {
            state
                .open_orders
                .get(&spot_book_key)
                .map(|orders| {
                    orders.values().any(|o| {
                        o.side == Side::Bid && o.price == dec!(3000) && o.size == dec!(0.0044)
                    })
                })
                .unwrap_or(false)
        })
        .await?;

    let perp_book_key = hl_perp_book_key();
    harness
        .wait_for("perp short ask posted", Duration::from_secs(5), |state| {
            state
                .open_orders
                .get(&perp_book_key)
                .map(|orders| {
                    orders.values().any(|o| {
                        o.side == Side::Ask && o.price == dec!(3001) && o.size == dec!(0.0044)
                    })
                })
                .unwrap_or(false)
        })
        .await?;

    harness.stop().await;
    Ok(())
}

#[tokio::test]
async fn full_engine_farb_stays_flat_when_funding_below_threshold() -> Result<()> {
    init_tracing();


    let (harness, _) = start_with_farb(dec!(0.00001)).await?;

    let spot_key = hl_spot_venue_book_key();
    let perp_key = hl_perp_venue_book_key();
    harness
        .wait_for("both books in state", Duration::from_secs(3), |state| {
            state.book.contains_key(&spot_key) && state.book.contains_key(&perp_key)
        })
        .await?;


    sleep(Duration::from_millis(500)).await;

    let spot_orders = harness.read_open_orders(&hl_spot_book_key());
    let perp_orders = harness.read_open_orders(&hl_perp_book_key());
    assert!(
        spot_orders.is_empty(),
        "no spot orders when funding below threshold, got {spot_orders:?}"
    );
    assert!(
        perp_orders.is_empty(),
        "no perp orders when funding below threshold, got {perp_orders:?}"
    );

    harness.stop().await;
    Ok(())
}


#[tokio::test]
async fn full_engine_farb_does_not_duplicate_when_retriggered_with_same_book() -> Result<()> {
    init_tracing();
    let (harness, _) = start_with_farb(dec!(0.001)).await?;


    let spot_book_key = hl_spot_book_key();
    let perp_book_key = hl_perp_book_key();
    harness
        .wait_for("initial farb orders", Duration::from_secs(5), |state| {
            let spot = state
                .open_orders
                .get(&spot_book_key)
                .map(|m| m.len())
                .unwrap_or(0);
            let perp = state
                .open_orders
                .get(&perp_book_key)
                .map(|m| m.len())
                .unwrap_or(0);
            spot == 1 && perp == 1
        })
        .await?;


    let spot_ids_before: HashSet<String> = harness
        .read_open_orders(&spot_book_key)
        .keys()
        .cloned()
        .collect();
    let perp_ids_before: HashSet<String> = harness
        .read_open_orders(&perp_book_key)
        .keys()
        .cloned()
        .collect();


    let same_spot = TopBookUpdate {
        top_bid: rengine_types::Level {
            price: SPOT_BID,
            size: dec!(1),
        },
        top_ask: rengine_types::Level {
            price: SPOT_ASK,
            size: dec!(1),
        },
    };
    let same_perp = TopBookUpdate {
        top_bid: rengine_types::Level {
            price: PERP_BID,
            size: dec!(1),
        },
        top_ask: rengine_types::Level {
            price: PERP_ASK,
            size: dec!(1),
        },
    };
    harness
        .changes_tx
        .send(vec![
            Action::SetTopBook(hl_spot_venue_book_key(), same_spot),
            Action::SetTopBook(hl_perp_venue_book_key(), same_perp),
        ])
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;


    sleep(Duration::from_millis(600)).await;

    let spot_ids_after: HashSet<String> = harness
        .read_open_orders(&spot_book_key)
        .keys()
        .cloned()
        .collect();
    let perp_ids_after: HashSet<String> = harness
        .read_open_orders(&perp_book_key)
        .keys()
        .cloned()
        .collect();

    assert_eq!(
        spot_ids_before, spot_ids_after,
        "spot orders should be untouched after a same-price re-tick"
    );
    assert_eq!(
        perp_ids_before, perp_ids_after,
        "perp orders should be untouched after a same-price re-tick"
    );

    harness.stop().await;
    Ok(())
}


#[tokio::test]
async fn full_engine_farb_reprices_on_book_move() -> Result<()> {
    init_tracing();
    let (harness, seeds) = start_with_farb(dec!(0.001)).await?;

    let spot_book_key = hl_spot_book_key();
    let perp_book_key = hl_perp_book_key();
    harness
        .wait_for(
            "initial farb orders at seeded top",
            Duration::from_secs(5),
            |state| {
                let spot_ok = state
                    .open_orders
                    .get(&spot_book_key)
                    .map(|m| {
                        m.values().any(|o| {
                            o.side == Side::Bid && o.price == SPOT_BID && o.size == dec!(0.0044)
                        })
                    })
                    .unwrap_or(false);
                let perp_ok = state
                    .open_orders
                    .get(&perp_book_key)
                    .map(|m| {
                        m.values().any(|o| {
                            o.side == Side::Ask && o.price == PERP_ASK && o.size == dec!(0.0044)
                        })
                    })
                    .unwrap_or(false);
                spot_ok && perp_ok
            },
        )
        .await?;


    let perp_ids_before: HashSet<String> = harness
        .read_open_orders(&perp_book_key)
        .keys()
        .cloned()
        .collect();

    let new_spot_bid = dec!(3100);
    let new_spot_ask = dec!(3102);
    shift_book_on_mock(
        &harness.client,
        hl_eth_usdc_spot_market(),
        seeds.spot_bid,
        seeds.spot_ask,
        new_spot_bid,
        new_spot_ask,
    )
    .await?;

    harness
        .wait_for(
            "spot book shifted in state",
            Duration::from_secs(4),
            |state| {
                state
                    .book
                    .get(&hl_spot_venue_book_key())
                    .map(|b| b.top_bid.price == new_spot_bid && b.top_ask.price == new_spot_ask)
                    .unwrap_or(false)
            },
        )
        .await?;


    harness
        .wait_for(
            "farb repriced spot, still exactly one order",
            Duration::from_secs(8),
            |state| {
                let Some(orders) = state.open_orders.get(&spot_book_key) else {
                    return false;
                };
                if orders.len() != 1 {
                    return false;
                }
                orders
                    .values()
                    .next()
                    .map(|o| o.side == Side::Bid && o.price == new_spot_bid)
                    .unwrap_or(false)
            },
        )
        .await?;


    let perp_ids_after: HashSet<String> = harness
        .read_open_orders(&perp_book_key)
        .keys()
        .cloned()
        .collect();
    assert_eq!(
        perp_ids_before, perp_ids_after,
        "perp order must be untouched when only the spot book moves"
    );

    harness.stop().await;
    Ok(())
}
