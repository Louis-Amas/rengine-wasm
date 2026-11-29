use anyhow::Result;
use axum::{routing::post, Json, Router};
use integration_tests::{
    eth_usdc_mapping_inner, hl_eth_usdc_spot_market, hl_spot_account, hl_spot_book_key,
    hl_spot_instrument, hl_spot_venue_book_key, PreEngineHarness, StrategySpec, HL_ACCOUNT_ID,
};
use mock_exchange::{
    exchange::Exchange,
    synthetic::{
        apply_synthetic_tick, SplitMix64, SyntheticMarketConfig, SyntheticMarketGenerator,
        SyntheticRegime,
    },
    types::{LatencyConfig, Market, MarketType, OrderType, PlaceOrder, Side, TimeInForce},
};
use mock_exchange_adapter::SubscriptionSpec;
use rengine_agent::{Config as AgentConfig, Provider};
use rengine_types::{
    Account, Action, BookKey, ExecutionRequest, ExecutionType, Instrument, InstrumentDetails,
    MappingInner, MarketSpec, MarketType as EngineMarketType, OrderActions, OrderInfo,
    ReportedStatus, ServiceHealth, Side as EngineSide, Symbol, TimeInForce as EngineTif, Venue,
    VenueBookKey,
};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    fs,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tempfile::tempdir;
use tokio::{net::TcpListener, sync::RwLock as TokioRwLock, time::sleep};
use tokio_util::sync::CancellationToken;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn perp_market(base: &str) -> Market {
    Market {
        base: base.to_string(),
        quote: "usdc".to_string(),
        market_type: MarketType::Perp,
    }
}

fn zero_latency() -> Arc<TokioRwLock<LatencyConfig>> {
    Arc::new(TokioRwLock::new(LatencyConfig {
        ws_latency: Duration::ZERO,
        http_latency: Duration::ZERO,
    }))
}

fn best_bid_ask(exchange: &Exchange, market: &Market) -> Option<(Decimal, Decimal)> {
    let book = exchange.state.engine.get_book(market)?;
    let bid = book.get_top_levels(Side::Buy, 1).first()?.0;
    let ask = book.get_top_levels(Side::Sell, 1).first()?.0;
    Some((bid, ask))
}

fn check_exchange_invariants(exchange: &Exchange, trader: &str, markets: &[Market]) {
    if let Some(account) = exchange.state.accounts.get(trader) {
        assert!(
            account.trades.len() <= 10_000,
            "account trades exceeded bounded cap: {}",
            account.trades.len()
        );
        assert!(
            account.fills.len() <= 10_000,
            "account fills exceeded bounded cap: {}",
            account.fills.len()
        );
        for (market, pos) in &account.positions {
            if !pos.size.is_zero() {
                assert!(
                    pos.entry_price > Decimal::ZERO,
                    "nonzero position on {market} had non-positive entry_price {}",
                    pos.entry_price
                );
            }
        }
    }
    for market in markets {
        if let Some((bid, ask)) = best_bid_ask(exchange, market) {
            assert!(bid <= ask, "crossed book on {market}: bid {bid} > ask {ask}");
        }
        if let Some(mid) = exchange.state.engine.get_mid_price(market) {
            assert!(
                mid > Decimal::ZERO,
                "non-positive mark price {mid} on {market}"
            );
        }
    }
}

fn run_single_seed_simulation(seed: u64, ticks: usize) -> (Decimal, Vec<(String, Decimal)>, usize) {
    let configs = SyntheticMarketConfig::default_perps();
    let markets: Vec<Market> = configs.iter().map(|c| c.market.clone()).collect();
    let mut sim = SyntheticMarketGenerator::new(seed, configs, 1_000);
    let (mut exchange, _rx) = Exchange::new_deterministic(zero_latency(), seed);
    for m in &markets {
        exchange.state.engine.register_market(m.clone(), None);
    }

    let trader = "paper_claude";
    exchange.set_balance(trader.to_string(), "usdc".to_string(), dec!(10_000));

    let mut rng = SplitMix64::new(seed ^ 0xA5A5_5A5A_1234_5678);

    for tick_idx in 0..ticks {
        if tick_idx == ticks / 3 {
            sim.set_regime_all(SyntheticRegime::FlashCrash, 4);
        } else if tick_idx == (ticks * 2) / 3 {
            sim.set_regime_all(SyntheticRegime::LiquidityGap, 4);
        }

        let batch = sim.step();
        exchange.suppress_book_events = true;
        for tick in &batch {
            apply_synthetic_tick(&mut exchange, tick).expect("apply synthetic tick");
        }
        exchange.suppress_book_events = false;
        exchange.check_liquidations().expect("check liquidations");

        let target_market = &markets[(rng.next_u64() as usize) % markets.len()];
        let Some((bid, ask)) = best_bid_ask(&exchange, target_market) else {
            continue;
        };

        let cur_pos = exchange
            .state
            .accounts
            .get(trader)
            .and_then(|a| a.positions.get(target_market))
            .map(|p| p.size)
            .unwrap_or(Decimal::ZERO);

        let action_roll = rng.next_range_u64(10);
        if cur_pos.is_zero() {
            let reject_res = exchange.execute_order_detailed(
                target_market,
                PlaceOrder {
                    account: trader.to_string(),
                    side: Side::Buy,
                    order_type: OrderType::Limit {
                        price: ask * dec!(1.01),
                        tif: TimeInForce::ReduceOnly,
                    },
                    quantity: dec!(0.01),
                    cloid: Some(format!("dst-ro-flat-{seed}-{tick_idx}")),
                },
            );
            assert!(
                reject_res.is_err(),
                "reduce-only must never open a position from flat (seed={seed}, tick={tick_idx})"
            );

            if action_roll < 5 {
                let side = if rng.next_u64().is_multiple_of(2) {
                    Side::Buy
                } else {
                    Side::Sell
                };
                let px = if side == Side::Buy {
                    ask * dec!(1.005)
                } else {
                    bid * dec!(0.995)
                };
                let qty = (dec!(1500) / px).round_dp(3).max(dec!(0.001));
                let cloid = format!("dst-entry-{seed}-{tick_idx}");
                let res = exchange.execute_order_detailed(
                    target_market,
                    PlaceOrder {
                        account: trader.to_string(),
                        side,
                        order_type: OrderType::Limit {
                            price: px,
                            tif: TimeInForce::Ioc,
                        },
                        quantity: qty,
                        cloid: Some(cloid),
                    },
                );
                if let Ok(summary) = res {
                    assert!(
                        !summary.resting,
                        "native IOC entry must never rest on the book (seed={seed}, tick={tick_idx})"
                    );
                }
                let open_cnt = exchange
                    .state
                    .accounts
                    .get(trader)
                    .map(|a| a.open_orders.len())
                    .unwrap_or(0);
                assert_eq!(
                    open_cnt, 0,
                    "IOC entry left resting order on account (seed={seed}, tick={tick_idx})"
                );
            }
        } else if action_roll < 6 {
            let close_side = if cur_pos.is_sign_positive() {
                Side::Sell
            } else {
                Side::Buy
            };
            let close_px = if close_side == Side::Sell {
                bid * dec!(0.995)
            } else {
                ask * dec!(1.005)
            };
            let close_qty = if action_roll < 2 {
                (cur_pos.abs() * dec!(0.5)).round_dp(4).max(dec!(0.001))
            } else {
                cur_pos.abs()
            };
            let before_abs = cur_pos.abs();
            let before_sign = cur_pos.is_sign_positive();
            let res = exchange.execute_order_detailed(
                target_market,
                PlaceOrder {
                    account: trader.to_string(),
                    side: close_side,
                    order_type: OrderType::Limit {
                        price: close_px,
                        tif: TimeInForce::ReduceOnly,
                    },
                    quantity: close_qty,
                    cloid: Some(format!("dst-exit-{seed}-{tick_idx}")),
                },
            );
            if let Ok(summary) = res {
                assert!(
                    !summary.resting,
                    "reduce-only exit must not rest on book (seed={seed}, tick={tick_idx})"
                );
            }
            let after = exchange
                .state
                .accounts
                .get(trader)
                .and_then(|a| a.positions.get(target_market))
                .map(|p| p.size)
                .unwrap_or(Decimal::ZERO);
            assert!(
                after.abs() <= before_abs,
                "reduce-only exit increased position size: before={before_abs}, after={after}"
            );
            if !after.is_zero() {
                assert_eq!(
                    after.is_sign_positive(),
                    before_sign,
                    "reduce-only exit flipped position sign"
                );
            }
        }

        if tick_idx % 20 == 19 {
            exchange.settle_funding();
        }
        exchange.check_liquidations().expect("check liquidations");
        exchange.assert_invariants();
        check_exchange_invariants(&exchange, trader, &markets);
    }

    let tmp = tempdir().expect("tempdir");
    let state_path = tmp.path().join(format!("mock-{seed}.json"));
    exchange.save_to_file(&state_path).expect("atomic save");
    let (restored, _rx2) =
        Exchange::load_from_file(&state_path, zero_latency()).expect("restore from saved snapshot");

    let orig_acct = exchange.state.accounts.get(trader).unwrap();
    let rest_acct = restored.state.accounts.get(trader).unwrap();
    assert_eq!(
        orig_acct.balances.get("usdc"),
        rest_acct.balances.get("usdc"),
        "restored USDC balance drifted"
    );

    let corrupt_path = tmp.path().join("corrupt.json");
    fs::write(&corrupt_path, "{broken json").unwrap();
    assert!(
        Exchange::load_from_file(&corrupt_path, zero_latency()).is_err(),
        "corrupt persistence file must fail closed on boot"
    );

    let final_usdc = orig_acct
        .balances
        .get("usdc")
        .copied()
        .unwrap_or(Decimal::ZERO);
    let mut final_positions: Vec<(String, Decimal)> = orig_acct
        .positions
        .iter()
        .map(|(m, p)| (m.to_string(), p.size))
        .collect();
    final_positions.sort_by(|a, b| a.0.cmp(&b.0));
    (final_usdc, final_positions, orig_acct.fills.len())
}

#[tokio::test]
async fn dst_multi_seed_synthetic_exchange_invariants() {
    for seed in 1u64..=20 {
        let first = run_single_seed_simulation(seed, 160);
        if seed <= 5 {
            let replay = run_single_seed_simulation(seed, 160);
            assert_eq!(
                first, replay,
                "DST non-determinism detected for seed {seed}"
            );
        }
    }
}

fn paper_mapping() -> MappingInner {
    let venue = Venue::from("mock-exchange");
    let mut instruments = HashMap::new();
    instruments.insert(
        Instrument::from("btc/usdc-perp"),
        InstrumentDetails {
            base: Symbol::from("btc"),
            quote: Symbol::from("usdc"),
            market_type: EngineMarketType::Perp,
        },
    );
    let mut tokens = HashMap::new();
    tokens.insert(Symbol::from("btc"), Symbol::from("btc"));
    tokens.insert(Symbol::from("usdc"), Symbol::from("usdc"));
    let mut inner = MappingInner::from_venue_parts(venue, instruments, tokens);
    inner.backfill_token_aliases();
    inner
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dst_full_engine_mock_adapter_and_paused_reduce_only_exit() -> Result<()> {
    let pre = PreEngineHarness::boot(paper_mapping()).await?;
    let account: Account = "mock-exchange|perp|paper_claude".parse()?;
    let btc = perp_market("btc");

    pre.client
        .set_balance("usdc", "paper_claude", dec!(10_000))
        .await?;

    let mut sim = SyntheticMarketGenerator::new(
        42,
        vec![SyntheticMarketConfig {
            market: btc.clone(),
            initial_price: dec!(65_000),
            tick_size: dec!(1),
            lot_size: dec!(0.001),
            base_spread_bps: 3,
            levels_per_side: 6,
            volatility_bps: 15,
            funding_rate_bps: 1,
        }],
        1_000,
    );

    let harness = pre
        .start_engine(
            vec![SubscriptionSpec {
                account: account.clone(),
                instruments: vec!["btc/usdc-perp".into()],
            }],
            &[],
        )
        .await?;

    let ex_handle = harness.adapter_exchange_handle();
    for _ in 0..3 {
        let batch = sim.step();
        let mut ex = ex_handle.write().await;
        for tick in &batch {
            apply_synthetic_tick(&mut ex, tick)?;
        }
    }

    let book_key = VenueBookKey {
        venue: "mock-exchange".into(),
        instrument: "btc/usdc-perp".into(),
    };
    harness
        .wait_for(
            "synthetic top-of-book in engine",
            Duration::from_secs(5),
            |s| {
                s.book
                    .get(&book_key)
                    .map(|b| b.top_bid.price > Decimal::ZERO && b.top_ask.price > Decimal::ZERO)
                    .unwrap_or(false)
            },
        )
        .await?;
    let top = harness.read_top_book(&book_key).expect("top book present");
    assert!(top.top_bid.price > Decimal::ZERO && top.top_ask.price >= top.top_bid.price);

    let entry_px = top.top_ask.price * dec!(1.005);
    harness.external_requests_tx.send(ExecutionRequest::Orderbook(
        OrderActions::BulkPost((
            account.clone(),
            vec![(
                Instrument::from("btc/usdc-perp"),
                OrderInfo {
                    side: EngineSide::Bid,
                    price: entry_px,
                    size: dec!(0.05),
                    tif: EngineTif::ImmediateOrCancel,
                    client_order_id: Some("dst-eng-entry".into()),
                    order_type: Default::default(),
                },
            )],
            ExecutionType::Unmanaged,
        )),
    ))?;

    let pos_key = BookKey {
        account: account.clone(),
        instrument: "btc/usdc-perp".into(),
    };
    harness
        .wait_for("long position filled in engine", Duration::from_secs(5), |s| {
            s.positions
                .get(&pos_key)
                .map(|p| p.size == dec!(0.05))
                .unwrap_or(false)
        })
        .await?;
    let pos = harness
        .state
        .read()
        .positions
        .get(&pos_key)
        .cloned()
        .expect("position");
    assert!(pos.entry_price > Decimal::ZERO);
    assert!(
        harness.read_open_orders(&pos_key).is_empty(),
        "IOC entry must not leave resting orders"
    );

    let now = now_ms();
    harness.state.write().set_service_health(
        "paper-claude-supervisor".into(),
        ServiceHealth {
            status: ReportedStatus::Paused,
            message: "synthetic pause test".into(),
            observed_at_ms: now,
            valid_until_ms: now + 60_000,
            account: Some(account.clone()),
            trading_enabled: false,
        },
        now,
    );

    harness.external_requests_tx.send(ExecutionRequest::Orderbook(
        OrderActions::BulkPost((
            account.clone(),
            vec![(
                Instrument::from("btc/usdc-perp"),
                OrderInfo {
                    side: EngineSide::Bid,
                    price: entry_px,
                    size: dec!(0.05),
                    tif: EngineTif::ImmediateOrCancel,
                    client_order_id: Some("dst-blocked-entry".into()),
                    order_type: Default::default(),
                },
            )],
            ExecutionType::Unmanaged,
        )),
    ))?;
    sleep(Duration::from_millis(250)).await;
    let still_005 = harness
        .state
        .read()
        .positions
        .get(&pos_key)
        .map(|p| p.size)
        .unwrap_or(Decimal::ZERO);
    assert_eq!(
        still_005,
        dec!(0.05),
        "new entry must be blocked while supervisor lease is paused"
    );

    let exit_px = top.top_bid.price * dec!(0.995);
    harness.external_requests_tx.send(ExecutionRequest::Orderbook(
        OrderActions::BulkPost((
            account.clone(),
            vec![(
                Instrument::from("btc/usdc-perp"),
                OrderInfo {
                    side: EngineSide::Ask,
                    price: exit_px,
                    size: dec!(0.05),
                    tif: EngineTif::ReduceOnly,
                    client_order_id: Some("dst-paused-exit".into()),
                    order_type: Default::default(),
                },
            )],
            ExecutionType::Unmanaged,
        )),
    ))?;

    harness
        .wait_for(
            "reduce-only exit filled despite paused lease",
            Duration::from_secs(5),
            |s| {
                s.positions
                    .get(&pos_key)
                    .map(|p| p.size.is_zero())
                    .unwrap_or(true)
            },
        )
        .await?;

    harness.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dst_embedded_nanocode_agent_full_paper_trading_cycle() -> Result<()> {
    let pre = PreEngineHarness::boot(paper_mapping()).await?;
    let account: Account = "mock-exchange|perp|paper_claude".parse()?;
    let btc = perp_market("btc");

    pre.client
        .set_balance("usdc", "paper_claude", dec!(10_000))
        .await?;

    let mut sim = SyntheticMarketGenerator::new(
        777,
        vec![SyntheticMarketConfig {
            market: btc.clone(),
            initial_price: dec!(65_000),
            tick_size: dec!(1),
            lot_size: dec!(0.001),
            base_spread_bps: 2,
            levels_per_side: 8,
            volatility_bps: 12,
            funding_rate_bps: 1,
        }],
        1_000,
    );

    let mut spec = MarketSpec::new(Symbol::from("btc"), 3, 1, EngineMarketType::Perp);
    spec.max_leverage = Some(20);
    spec.min_notional = Some(dec!(10));

    let harness = pre
        .start_engine_with(
            vec![SubscriptionSpec {
                account: account.clone(),
                instruments: vec!["btc/usdc-perp".into()],
            }],
            &[],
            vec![Action::SetMarketSpec(
                VenueBookKey {
                    venue: "mock-exchange".into(),
                    instrument: "btc/usdc-perp".into(),
                },
                spec,
            )],
        )
        .await?;

    let ex_handle = harness.adapter_exchange_handle();
    for _ in 0..3 {
        let batch = sim.step();
        let mut ex = ex_handle.write().await;
        for tick in &batch {
            apply_synthetic_tick(&mut ex, tick)?;
        }
    }

    let book_key = VenueBookKey {
        venue: "mock-exchange".into(),
        instrument: "btc/usdc-perp".into(),
    };
    harness
        .wait_for("synthetic top-of-book", Duration::from_secs(5), |s| {
            s.book
                .get(&book_key)
                .map(|b| b.top_bid.price > Decimal::ZERO && b.top_ask.price > Decimal::ZERO)
                .unwrap_or(false)
        })
        .await?;
    let top = harness.read_top_book(&book_key).expect("top book");

    let buy_px = (top.top_ask.price * dec!(1.003)).round_dp(1);
    let sell_px = (top.top_bid.price * dec!(0.997)).round_dp(1);

    let scripted: Arc<Mutex<VecDeque<Value>>> = Arc::new(Mutex::new(VecDeque::from(vec![
        json!({"type":"tool_use","id":"call_1","name":"snapshot","input":{}}),
        json!({"type":"tool_use","id":"call_2","name":"place_limit_order","input":{
            "request_id":"dst-ai-open-1",
            "instrument":"btc/usdc-perp",
            "side":"Bid",
            "price": buy_px.to_string(),
            "size":"0.05",
            "reduce_only":false
        }}),
        json!({"type":"text","text":"Opened 0.05 BTC long on synthetic trend."}),
        json!({"type":"tool_use","id":"call_3","name":"snapshot","input":{}}),
        json!({"type":"tool_use","id":"call_4","name":"place_limit_order","input":{
            "request_id":"dst-ai-close-1",
            "instrument":"btc/usdc-perp",
            "side":"Ask",
            "price": sell_px.to_string(),
            "size":"0.05",
            "reduce_only":true
        }}),
        json!({"type":"text","text":"Closed 0.05 BTC position while entry permit paused."}),
    ])));

    let queue = scripted.clone();
    let app = Router::new().route(
        "/v1/messages",
        post(move |_body: Json<Value>| {
            let queue = queue.clone();
            async move {
                let block = queue
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| json!({"type":"text","text":"idle"}));
                let stop_reason = if block["type"] == "tool_use" {
                    "tool_use"
                } else {
                    "end_turn"
                };
                let events = [
                    json!({"type":"message_start","message":{"id":"msg_dst","role":"assistant","model":"claude-opus-4-6","content":[],"stop_reason":null,"usage":{"input_tokens":1,"output_tokens":0}}}),
                    json!({"type":"content_block_start","index":0,"content_block":block}),
                    json!({"type":"content_block_stop","index":0}),
                    json!({"type":"message_delta","delta":{"stop_reason":stop_reason},"usage":{"output_tokens":1}}),
                    json!({"type":"message_stop"}),
                ];
                let sse: String = events
                    .iter()
                    .map(|e| format!("data: {e}\n\n"))
                    .collect();
                ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], sse)
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let tmp = tempdir()?;
    let permit_path = tmp.path().join("permit.json");
    let budget_path = tmp.path().join("decisions.json");
    fs::write(
        &permit_path,
        json!({"allow_entries": true, "valid_until_ms": now_ms() + 30_000, "reason": "dst"})
            .to_string(),
    )?;

    std::env::set_var("ANTHROPIC_API_KEY", "dst-offline-key");

    let cfg: AgentConfig = toml::from_str(&format!(
        r#"
provider = "claude"
model = "claude-opus-4-6"
api_base_url = "http://{addr}/v1"
prompt = "DST synthetic cycle"
account = "mock-exchange|perp|paper_claude"
instruments = ["btc/usdc-perp"]
allow_trading = true
max_order_notional = "10000"
max_total_notional = "20000"
max_price_deviation_bps = "50"
max_book_age_secs = 60
interval_secs = 1
min_wake_secs = 1
wake_poll_ms = 200
turn_timeout_secs = 10
max_model_requests = 6
max_decisions = 2
decision_budget_file = "{}"
trading_permit_file = "{}"
initial_delay_secs = 0
"#,
        budget_path.display(),
        permit_path.display()
    ))?;
    assert_eq!(cfg.provider, Provider::Claude);

    let shutdown = CancellationToken::new();
    let done = rengine_agent::spawn(
        cfg,
        harness.snapshot_client.clone(),
        harness.external_requests_tx.clone(),
        shutdown.clone(),
    )?;

    let pos_key = BookKey {
        account: account.clone(),
        instrument: "btc/usdc-perp".into(),
    };
    harness
        .wait_for(
            "AI agent opened 0.05 BTC position",
            Duration::from_secs(10),
            |s| {
                s.positions
                    .get(&pos_key)
                    .map(|p| p.size == dec!(0.05))
                    .unwrap_or(false)
            },
        )
        .await?;

    fs::write(
        &permit_path,
        json!({"allow_entries": false, "valid_until_ms": now_ms() + 30_000, "reason": "paused_for_exit_test"}).to_string(),
    )?;

    harness
        .wait_for(
            "AI agent woke while paused and closed 0.05 BTC position",
            Duration::from_secs(10),
            |s| {
                s.positions
                    .get(&pos_key)
                    .map(|p| p.size.is_zero())
                    .unwrap_or(true)
            },
        )
        .await?;

    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), done).await;
    server.abort();
    harness.state.read().assert_invariants();
    harness.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dst_wasm_strategies_under_synthetic_chaos() -> Result<()> {
    let pre = PreEngineHarness::boot(eth_usdc_mapping_inner()).await?;
    pre.client.set_balance("eth", HL_ACCOUNT_ID, dec!(10)).await?;
    pre.client
        .set_balance("usdc", HL_ACCOUNT_ID, dec!(50_000))
        .await?;

    let mut sim = SyntheticMarketGenerator::new(
        2026,
        vec![SyntheticMarketConfig {
            market: hl_eth_usdc_spot_market(),
            initial_price: dec!(3_000),
            tick_size: dec!(1),
            lot_size: dec!(0.01),
            base_spread_bps: 4,
            levels_per_side: 6,
            volatility_bps: 25,
            funding_rate_bps: 0,
        }],
        1_000,
    );

    let strategies = [
        StrategySpec::new("one_ask_one_bid_with_spread", "one_ask_one_bid_with_spread")
            .with_config(concat!(
                "account = \"hyperliquid|spot|hotwallet\"\n",
                "instrument = \"eth/usdc-spot\"\n",
                "usd_size = \"30\"\n",
                "spread_in_usd = \"500\"\n",
            )),
        StrategySpec::new("exposure_band", "exposure_band").with_config(concat!(
            "account = \"hyperliquid|spot|hotwallet\"\n",
            "instrument = \"eth/usdc-spot\"\n",
            "base_symbol = \"eth\"\n",
            "lower_bound = \"-5\"\n",
            "upper_bound = \"5\"\n",
            "order_size = \"0.1\"\n",
        )),
    ];

    let harness = pre
        .start_engine(
            vec![SubscriptionSpec {
                account: hl_spot_account(),
                instruments: vec![hl_spot_instrument()],
            }],
            &strategies,
        )
        .await?;

    let ex_handle = harness.adapter_exchange_handle();
    let regimes = [
        SyntheticRegime::Normal,
        SyntheticRegime::FlashCrash,
        SyntheticRegime::LiquidityGap,
        SyntheticRegime::TrendingUp,
    ];
    for regime in regimes {
        sim.set_regime_all(regime, 3);
        for _ in 0..3 {
            let batch = sim.step();
            let mut ex = ex_handle.write().await;
            for tick in &batch {
                apply_synthetic_tick(&mut ex, tick)?;
            }
            ex.assert_invariants();
        }
        sleep(Duration::from_millis(80)).await;
        harness.state.read().assert_invariants();
    }

    let venue_key = hl_spot_venue_book_key();
    harness
        .wait_for("synthetic spot book in engine", Duration::from_secs(3), |s| {
            s.book
                .get(&venue_key)
                .map(|b| b.top_bid.price > Decimal::ZERO && b.top_ask.price >= b.top_bid.price)
                .unwrap_or(false)
        })
        .await?;

    let book_key = hl_spot_book_key();
    harness
        .wait_for(
            "WASM strategy posted two-sided quotes under synthetic chaos",
            Duration::from_secs(5),
            |s| {
                s.open_orders
                    .get(&book_key)
                    .map(|o| {
                        let has_bid = o.values().any(|ord| ord.side == EngineSide::Bid);
                        let has_ask = o.values().any(|ord| ord.side == EngineSide::Ask);
                        has_bid && has_ask
                    })
                    .unwrap_or(false)
            },
        )
        .await?;

    harness.state.read().assert_invariants();
    ex_handle.read().await.assert_invariants();
    harness.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dst_nanocode_agent_adversarial_guardrails() -> Result<()> {
    let pre = PreEngineHarness::boot(paper_mapping()).await?;
    let account: Account = "mock-exchange|perp|paper_claude".parse()?;
    let btc = perp_market("btc");

    pre.client
        .set_balance("usdc", "paper_claude", dec!(10_000))
        .await?;

    let mut sim = SyntheticMarketGenerator::new(
        999,
        vec![SyntheticMarketConfig {
            market: btc.clone(),
            initial_price: dec!(65_000),
            tick_size: dec!(1),
            lot_size: dec!(0.001),
            base_spread_bps: 2,
            levels_per_side: 8,
            volatility_bps: 10,
            funding_rate_bps: 1,
        }],
        1_000,
    );

    let mut spec = MarketSpec::new(Symbol::from("btc"), 3, 1, EngineMarketType::Perp);
    spec.max_leverage = Some(20);
    spec.min_notional = Some(dec!(10));

    let harness = pre
        .start_engine_with(
            vec![SubscriptionSpec {
                account: account.clone(),
                instruments: vec!["btc/usdc-perp".into()],
            }],
            &[],
            vec![Action::SetMarketSpec(
                VenueBookKey {
                    venue: "mock-exchange".into(),
                    instrument: "btc/usdc-perp".into(),
                },
                spec,
            )],
        )
        .await?;

    let ex_handle = harness.adapter_exchange_handle();
    for _ in 0..3 {
        let batch = sim.step();
        let mut ex = ex_handle.write().await;
        for tick in &batch {
            apply_synthetic_tick(&mut ex, tick)?;
        }
    }

    let book_key = VenueBookKey {
        venue: "mock-exchange".into(),
        instrument: "btc/usdc-perp".into(),
    };
    harness
        .wait_for("synthetic book ready", Duration::from_secs(5), |s| {
            s.book
                .get(&book_key)
                .map(|b| b.top_bid.price > Decimal::ZERO && b.top_ask.price > Decimal::ZERO)
                .unwrap_or(false)
        })
        .await?;
    let top = harness.read_top_book(&book_key).expect("top book");
    let valid_px = (top.top_ask.price * dec!(1.002)).round_dp(1);
    let bad_px = (top.top_ask.price * dec!(1.08)).round_dp(1);

    let scripted: Arc<Mutex<VecDeque<Value>>> = Arc::new(Mutex::new(VecDeque::from(vec![
        json!({"type":"tool_use","id":"adv_1","name":"unknown_tool_name","input":{}}),
        json!({"type":"tool_use","id":"adv_2","name":"place_limit_order","input":{
            "request_id":"adv-bad-inst",
            "instrument":"sol/usdc-perp",
            "side":"Bid",
            "price":"150",
            "size":"1",
            "reduce_only":false
        }}),
        json!({"type":"tool_use","id":"adv_3","name":"place_limit_order","input":{
            "request_id":"adv-bad-px",
            "instrument":"btc/usdc-perp",
            "side":"Bid",
            "price": bad_px.to_string(),
            "size":"0.01",
            "reduce_only":false
        }}),
        json!({"type":"tool_use","id":"adv_4","name":"place_limit_order","input":{
            "request_id":"adv-oversized",
            "instrument":"btc/usdc-perp",
            "side":"Bid",
            "price": valid_px.to_string(),
            "size":"1.0",
            "reduce_only":false
        }}),
        json!({"type":"tool_use","id":"adv_5","name":"place_limit_order","input":{
            "request_id":"adv-valid-idempotent",
            "instrument":"btc/usdc-perp",
            "side":"Bid",
            "price": valid_px.to_string(),
            "size":"0.02",
            "reduce_only":false
        }}),
        json!({"type":"tool_use","id":"adv_6","name":"place_limit_order","input":{
            "request_id":"adv-valid-idempotent",
            "instrument":"btc/usdc-perp",
            "side":"Bid",
            "price": valid_px.to_string(),
            "size":"0.02",
            "reduce_only":false
        }}),
        json!({"type":"text","text":"Adversarial guardrail checks completed."}),
    ])));

    let queue = scripted.clone();
    let app = Router::new().route(
        "/v1/messages",
        post(move |_body: Json<Value>| {
            let queue = queue.clone();
            async move {
                let block = queue
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| json!({"type":"text","text":"done"}));
                let stop_reason = if block["type"] == "tool_use" {
                    "tool_use"
                } else {
                    "end_turn"
                };
                let events = [
                    json!({"type":"message_start","message":{"id":"msg_adv","role":"assistant","model":"claude-opus-4-6","content":[],"stop_reason":null,"usage":{"input_tokens":1,"output_tokens":0}}}),
                    json!({"type":"content_block_start","index":0,"content_block":block}),
                    json!({"type":"content_block_stop","index":0}),
                    json!({"type":"message_delta","delta":{"stop_reason":stop_reason},"usage":{"output_tokens":1}}),
                    json!({"type":"message_stop"}),
                ];
                let sse: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
                ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], sse)
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let tmp = tempdir()?;
    let permit_path = tmp.path().join("permit.json");
    let budget_path = tmp.path().join("decisions.json");
    fs::write(
        &permit_path,
        json!({"allow_entries": true, "valid_until_ms": now_ms() + 30_000, "reason": "dst"})
            .to_string(),
    )?;
    std::env::set_var("ANTHROPIC_API_KEY", "dst-offline-key");

    let cfg: AgentConfig = toml::from_str(&format!(
        r#"
provider = "claude"
model = "claude-opus-4-6"
api_base_url = "http://{addr}/v1"
prompt = "DST adversarial guardrails"
account = "mock-exchange|perp|paper_claude"
instruments = ["btc/usdc-perp"]
allow_trading = true
max_order_notional = "5000"
max_total_notional = "10000"
max_price_deviation_bps = "50"
max_book_age_secs = 60
interval_secs = 1
min_wake_secs = 1
wake_poll_ms = 200
turn_timeout_secs = 10
max_model_requests = 10
max_decisions = 1
decision_budget_file = "{}"
trading_permit_file = "{}"
initial_delay_secs = 0
"#,
        budget_path.display(),
        permit_path.display()
    ))?;

    let shutdown = CancellationToken::new();
    let done = rengine_agent::spawn(
        cfg,
        harness.snapshot_client.clone(),
        harness.external_requests_tx.clone(),
        shutdown.clone(),
    )?;

    let pos_key = BookKey {
        account: account.clone(),
        instrument: "btc/usdc-perp".into(),
    };
    harness
        .wait_for(
            "single valid 0.02 BTC order filled after rejections",
            Duration::from_secs(8),
            |s| {
                s.positions
                    .get(&pos_key)
                    .map(|p| p.size == dec!(0.02))
                    .unwrap_or(false)
            },
        )
        .await?;

    sleep(Duration::from_millis(300)).await;
    let final_size = harness
        .state
        .read()
        .positions
        .get(&pos_key)
        .map(|p| p.size)
        .unwrap_or(Decimal::ZERO);
    assert_eq!(
        final_size,
        dec!(0.02),
        "duplicate request_id or rejected orders must never execute"
    );

    harness.state.read().assert_invariants();
    ex_handle.read().await.assert_invariants();

    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), done).await;
    server.abort();
    harness.stop().await;
    Ok(())
}

#[tokio::test]
async fn dst_strict_types_permits_and_full_order_lifecycle() -> Result<()> {
    use mock_exchange::types::{EngineOrder, MarginHealth, ModifyOrder, OrderState};
    use rengine_core::{ExecutionError, ExecutionExchanges, PaperMode};
    use rengine_interfaces::test_utils::MockExchange as StubPaperExec;
    use rengine_types::{
        BasisPoints, CanonicalInstrument, Clock, ExecutionType, Instrument, Mapping, MappingInner,
        NonNegativeDecimal, OrderActions, OrderInfo, OrderPermit, OrderReference, OrderType as CoreOrderType,
        PerpAccount, PermitDenied, PositiveDecimal, ReportedStatus, ServiceHealth, Side as CoreSide,
        SignedQty, SimRng, SimulatedClock, SplitMix64, SpotAccount, State, TimeInForce as CoreTif,
        ValidatedOrderInfo,
    };

    assert!(PositiveDecimal::new(dec!(0)).is_err());
    assert!(PositiveDecimal::new(dec!(-1)).is_err());
    assert!(serde_json::from_str::<PositiveDecimal>("0").is_err());
    assert!(serde_json::from_str::<PositiveDecimal>("\"-0.01\"").is_err());
    let pos_px = serde_json::from_str::<PositiveDecimal>("\"100.5\"")?;
    assert_eq!(pos_px.get(), dec!(100.5));

    assert!(NonNegativeDecimal::new(dec!(-0.001)).is_err());
    assert_eq!(NonNegativeDecimal::new(dec!(0))?.get(), dec!(0));

    let long_qty = SignedQty::from_side_and_qty(CoreSide::Bid, PositiveDecimal::new(dec!(2))?);
    let sell_delta = SignedQty::from_side_and_qty(CoreSide::Ask, PositiveDecimal::new(dec!(1))?);
    let flip_delta = SignedQty::from_side_and_qty(CoreSide::Ask, PositiveDecimal::new(dec!(3))?);
    assert!(long_qty.reduces(sell_delta));
    assert!(!long_qty.reduces(flip_delta));
    assert_eq!(long_qty.side(), Some(CoreSide::Bid));

    assert!(BasisPoints::new(2_000_000).is_err());
    assert_eq!(BasisPoints::new(50)?.to_ratio(), dec!(0.005));

    assert!(CanonicalInstrument::parse("").is_err());
    assert!(CanonicalInstrument::parse("   ").is_err());
    assert!(CanonicalInstrument::parse("btc usdc").is_err());
    let canon = CanonicalInstrument::parse("  BTC/USDC-PERP ")?;
    assert_eq!(canon.as_str(), "btc/usdc-perp");

    let spot_raw = Account {
        venue: "mock-exchange".into(),
        market_type: rengine_types::MarketType::Spot,
        account_id: "trader".into(),
    };
    let perp_raw = Account {
        venue: "mock-exchange".into(),
        market_type: rengine_types::MarketType::Perp,
        account_id: "trader".into(),
    };
    assert!(SpotAccount::try_from(spot_raw.clone()).is_ok());
    assert!(PerpAccount::try_from(spot_raw.clone()).is_err());
    assert!(PerpAccount::try_from(perp_raw.clone()).is_ok());
    assert!(SpotAccount::try_from(perp_raw.clone()).is_err());

    let bad_zero_size = OrderInfo::new(CoreSide::Bid, dec!(100), dec!(0), CoreTif::GoodUntilCancelled);
    let bad_zero_px = OrderInfo::new(CoreSide::Bid, dec!(0), dec!(1), CoreTif::GoodUntilCancelled);
    assert!(bad_zero_size.validate().is_err());
    assert!(bad_zero_px.validate().is_err());
    let ok_market = OrderInfo::new(CoreSide::Bid, dec!(0), dec!(1), CoreTif::ImmediateOrCancel)
        .with_order_type(CoreOrderType::Market);
    assert!(ok_market.validate()?.price.is_none());

    let mut st = OrderState::new_resting(PositiveDecimal::new(dec!(10))?);
    assert!(matches!(st, OrderState::Resting { .. }));
    assert!(st.apply_fill(PositiveDecimal::new(dec!(11))?).is_err());
    st = st.apply_fill(PositiveDecimal::new(dec!(4))?)?;
    assert!(matches!(
        st,
        OrderState::PartiallyFilled { filled, remaining }
            if filled.get() == dec!(4) && remaining.get() == dec!(6)
    ));
    let cancelled = st.cancel()?;
    assert!(matches!(
        cancelled,
        OrderState::Cancelled { filled, cancelled_remaining }
            if filled.get() == dec!(4) && cancelled_remaining.get() == dec!(6)
    ));
    assert!(cancelled.cancel().is_err());
    assert!(cancelled.apply_fill(PositiveDecimal::new(dec!(1))?).is_err());
    assert!(cancelled.modify_remaining(PositiveDecimal::new(dec!(1))?).is_err());

    let filled = st.apply_fill(PositiveDecimal::new(dec!(6))?)?;
    assert!(matches!(filled, OrderState::Filled { filled } if filled.get() == dec!(10)));
    assert!(filled.cancel().is_err());
    assert!(filled.apply_fill(PositiveDecimal::new(dec!(1))?).is_err());
    assert!(filled.modify_remaining(PositiveDecimal::new(dec!(1))?).is_err());

    let bad_wire = r#"{"id":1,"cloid":null,"side":"bid","order_type":"Market","original_size":"5","size":"6"}"#;
    assert!(serde_json::from_str::<EngineOrder>(bad_wire).is_err());

    let sim_clock = SimulatedClock::shared(1_700_000_000_000);
    let mut rng = SplitMix64::new(0x1234_5678);
    let r1 = rng.next_u64();
    let r2 = SplitMix64::new(0x1234_5678).next_u64();
    assert_eq!(r1, r2);

    let (mut ex, mut events_rx) = Exchange::new_deterministic_with_clock(
        Arc::new(TokioRwLock::new(LatencyConfig::default())),
        500,
        sim_clock.clone(),
    );
    ex.is_initialized = true;
    let market = Market {
        base: "eth".into(),
        quote: "usdc".into(),
        market_type: MarketType::Perp,
    };
    ex.state.engine.register_market(market.clone(), None);
    ex.set_balance("maker".into(), "usdc".into(), dec!(100_000));
    ex.set_balance("taker".into(), "usdc".into(), dec!(5_000));

    let ask1 = ex.execute_order(
        &market,
        PlaceOrder {
            account: "maker".into(),
            side: Side::Sell,
            order_type: OrderType::Limit {
                price: dec!(2000),
                tif: TimeInForce::Gtc,
            },
            quantity: dec!(5),
            cloid: Some("maker-ask-1".into()),
        },
    )?;
    let bid1 = ex.execute_order(
        &market,
        PlaceOrder {
            account: "maker".into(),
            side: Side::Buy,
            order_type: OrderType::Limit {
                price: dec!(1990),
                tif: TimeInForce::Gtc,
            },
            quantity: dec!(5),
            cloid: Some("maker-bid-1".into()),
        },
    )?;
    let resting_ask = ex
        .state
        .engine
        .get_order_from_id_and_market(&market, ask1)
        .expect("resting ask");
    assert!(matches!(resting_ask.state, OrderState::Resting { .. }));

    let post_only_cross = ex.execute_order(
        &market,
        PlaceOrder {
            account: "taker".into(),
            side: Side::Buy,
            order_type: OrderType::Limit {
                price: dec!(2005),
                tif: TimeInForce::PostOnly,
            },
            quantity: dec!(1),
            cloid: None,
        },
    );
    assert!(post_only_cross.is_err());

    let zero_qty_err = ex.execute_order(
        &market,
        PlaceOrder {
            account: "taker".into(),
            side: Side::Buy,
            order_type: OrderType::Limit {
                price: dec!(1995),
                tif: TimeInForce::Gtc,
            },
            quantity: dec!(0),
            cloid: None,
        },
    );
    assert!(zero_qty_err.is_err());

    let zero_px_err = ex.execute_order(
        &market,
        PlaceOrder {
            account: "taker".into(),
            side: Side::Buy,
            order_type: OrderType::Limit {
                price: dec!(0),
                tif: TimeInForce::Gtc,
            },
            quantity: dec!(1),
            cloid: None,
        },
    );
    assert!(zero_px_err.is_err());

    let leverage_breach = ex.execute_order(
        &market,
        PlaceOrder {
            account: "taker".into(),
            side: Side::Buy,
            order_type: OrderType::Market,
            quantity: dec!(60),
            cloid: None,
        },
    );
    assert!(leverage_breach.is_err());

    sim_clock.advance(Duration::from_secs(5));
    let _market_buy = ex.execute_order(
        &market,
        PlaceOrder {
            account: "taker".into(),
            side: Side::Buy,
            order_type: OrderType::Market,
            quantity: dec!(2),
            cloid: Some("mkt-buy-1".into()),
        },
    )?;
    let partial_ask = ex
        .state
        .engine
        .get_order_from_id_and_market(&market, ask1)
        .expect("partially filled ask remains on book");
    assert!(matches!(
        partial_ask.state,
        OrderState::PartiallyFilled { filled, remaining }
            if filled.get() == dec!(2) && remaining.get() == dec!(3)
    ));

    sim_clock.advance(Duration::from_secs(3));
    ex.modify_order(ModifyOrder {
        order_id: ask1,
        order: PlaceOrder {
            account: "maker".into(),
            side: Side::Sell,
            order_type: OrderType::Limit {
                price: dec!(2002),
                tif: TimeInForce::Gtc,
            },
            quantity: dec!(4),
            cloid: Some("maker-ask-1-mod".into()),
        },
    })?;
    let modified_ask = ex
        .state
        .engine
        .get_order_from_id_and_market(&market, ask1)
        .expect("modified ask");
    assert_eq!(modified_ask.remaining_size(), dec!(4));
    assert_eq!(
        modified_ask.order_type,
        OrderType::Limit {
            price: dec!(2002),
            tif: TimeInForce::Gtc
        }
    );

    assert!(ex.cancel_order("maker", ask1));
    assert!(!ex.cancel_order("maker", ask1));
    assert!(ex
        .state
        .engine
        .get_order_from_id_and_market(&market, ask1)
        .is_none());
    assert!(ex
        .modify_order(ModifyOrder {
            order_id: ask1,
            order: PlaceOrder {
                account: "maker".into(),
                side: Side::Sell,
                order_type: OrderType::Limit {
                    price: dec!(2005),
                    tif: TimeInForce::Gtc,
                },
                quantity: dec!(1),
                cloid: None,
            },
        })
        .is_err());

    let taker_health = ex.state.accounts["taker"].margin_health_for_quote(
        "usdc",
        "usdc",
        |m| ex.state.engine.get_mid_price(m),
    );
    assert!(matches!(taker_health, MarginHealth::Solvent { .. }));

    let _ro_close = ex.execute_order(
        &market,
        PlaceOrder {
            account: "taker".into(),
            side: Side::Sell,
            order_type: OrderType::ReduceOnlyMarket,
            quantity: dec!(2),
            cloid: Some("ro-close-1".into()),
        },
    )?;
    let taker_flat = ex.state.accounts["taker"].margin_health_for_quote(
        "usdc",
        "usdc",
        |m| ex.state.engine.get_mid_price(m),
    );
    assert!(matches!(taker_flat, MarginHealth::Flat { .. }));
    assert!(ex.cancel_order("maker", bid1));

    let taker_fills = &ex.state.accounts["taker"].fills;
    assert_eq!(taker_fills.len(), 2);
    for fill in taker_fills {
        assert!(
            fill.time.timestamp_millis() >= 1_700_000_005_000
                && fill.time.timestamp_millis() <= 1_700_000_008_000,
            "fill timestamp must come from SimulatedClock, got {}",
            fill.time
        );
    }

    let mut saw_sim_ts = false;
    while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(20), events_rx.recv()).await
    {
        if let mock_exchange::types::ExchangeEvent::Trades(_, t) = ev {
            assert!(
                t.time.timestamp_millis() >= 1_700_000_005_000
                    && t.time.timestamp_millis() <= 1_700_000_008_000,
                "trade timestamp must come from SimulatedClock, got {}",
                t.time
            );
            saw_sim_ts = true;
            break;
        }
    }
    assert!(saw_sim_ts);
    ex.assert_invariants();

    let mut state = State::default();
    let now_ms = sim_clock.now_ms();
    state.set_service_health(
        "guard".into(),
        ServiceHealth {
            status: ReportedStatus::Paused,
            message: "maintenance".into(),
            observed_at_ms: now_ms,
            valid_until_ms: now_ms + 60_000,
            account: Some(perp_raw.clone()),
            trading_enabled: false,
        },
        now_ms,
    );
    let rev = state.order_health_revisions[&perp_raw];
    assert!(matches!(
        state.mint_entry_permit(&perp_raw, rev, now_ms),
        Err(PermitDenied::BlockedByService { .. })
    ));
    assert!(matches!(
        state.mint_entry_permit(&perp_raw, rev.saturating_sub(1), now_ms),
        Err(PermitDenied::StaleHealthRevision { .. })
    ));

    let ro_permit = State::mint_reduce_only_permit(&perp_raw);
    let inner: MappingInner = toml::from_str(
        r#"
[instrument_mapping.mock-exchange]
"eth/usdc-perp" = { base = "eth", quote = "usdc", marketType = "perp" }
"#,
    )?;
    let mapping = Mapping::new(inner);
    let stub = Arc::new(StubPaperExec::new(mapping.clone(), Duration::from_secs(5)));
    let mut paper_execs: ExecutionExchanges<PaperMode> =
        ExecutionExchanges::new_with_clock(mapping, sim_clock.clone());
    paper_execs.register_paper(perp_raw.clone(), stub.clone());

    let non_ro_validated = ValidatedOrderInfo::limit(
        CoreSide::Bid,
        PositiveDecimal::new(dec!(2000))?,
        PositiveDecimal::new(dec!(1))?,
        CoreTif::GoodUntilCancelled,
    );
    assert!(matches!(
        paper_execs.submit_reduce_only(
            ro_permit,
            vec![(CanonicalInstrument::parse("eth/usdc-perp")?, non_ro_validated.clone())],
            ExecutionType::Unmanaged,
            None,
        ),
        Err(ExecutionError::NotReduceOnly)
    ));

    let ro_validated = ValidatedOrderInfo::limit(
        CoreSide::Ask,
        PositiveDecimal::new(dec!(1990))?,
        PositiveDecimal::new(dec!(1))?,
        CoreTif::ReduceOnly,
    );
    paper_execs.submit_reduce_only(
        State::mint_reduce_only_permit(&perp_raw),
        vec![(CanonicalInstrument::parse("eth/usdc-perp")?, ro_validated)],
        ExecutionType::Unmanaged,
        None,
    )?;

    sim_clock.advance(Duration::from_secs(61));
    let after_ttl_ms = sim_clock.now_ms();
    assert!(matches!(
        state.mint_entry_permit(&perp_raw, rev, after_ttl_ms),
        Err(PermitDenied::BlockedByService { .. })
    ));

    state.set_service_health(
        "guard".into(),
        ServiceHealth {
            status: ReportedStatus::Healthy,
            message: "ok".into(),
            observed_at_ms: after_ttl_ms,
            valid_until_ms: after_ttl_ms + 60_000,
            account: Some(perp_raw.clone()),
            trading_enabled: true,
        },
        after_ttl_ms,
    );
    let rev2 = state.order_health_revisions[&perp_raw];
    let entry_permit = state.mint_entry_permit(&perp_raw, rev2, after_ttl_ms)?;
    paper_execs.submit_entry(
        entry_permit,
        vec![(CanonicalInstrument::parse("eth/usdc-perp")?, non_ro_validated.clone())],
        ExecutionType::Managed,
        None,
    )?;
    let dup_permit = state.mint_entry_permit(&perp_raw, rev2, after_ttl_ms)?;
    paper_execs.submit_entry(
        dup_permit,
        vec![(CanonicalInstrument::parse("eth/usdc-perp")?, non_ro_validated.clone())],
        ExecutionType::Managed,
        None,
    )?;
    paper_execs.flush().await;
    assert_eq!(stub.posted_orders.lock().unwrap().len(), 2);

    sim_clock.advance(Duration::from_secs(6));
    let after_dedup_ms = sim_clock.now_ms();
    let after_dedup_permit = state.mint_entry_permit(&perp_raw, rev2, after_dedup_ms)?;
    paper_execs.submit_entry(
        after_dedup_permit,
        vec![(CanonicalInstrument::parse("eth/usdc-perp")?, non_ro_validated.clone())],
        ExecutionType::Managed,
        None,
    )?;

    let bad_modify = OrderActions::BulkModify((
        perp_raw.clone(),
        vec![(
            Instrument::from("eth/usdc-perp"),
            OrderReference::ExternalOrderId("42".into()),
            non_ro_validated.clone().into(),
        )],
        ExecutionType::Unmanaged,
    ));
    assert!(matches!(
        paper_execs.dispatch_authorized(
            OrderPermit::ReduceOnly(State::mint_reduce_only_permit(&perp_raw)),
            bad_modify,
            None,
        ),
        Err(ExecutionError::InsufficientPermit(_))
    ));

    let wrong_acct_permit = State::mint_reduce_only_permit(&spot_raw);
    let cancel_action = OrderActions::BulkCancel((
        perp_raw.clone(),
        vec![(
            Instrument::from("eth/usdc-perp"),
            OrderReference::ExternalOrderId("42".into()),
        )],
        ExecutionType::Unmanaged,
    ));
    assert!(matches!(
        paper_execs.dispatch_authorized(
            OrderPermit::ReduceOnly(wrong_acct_permit),
            cancel_action,
            None,
        ),
        Err(ExecutionError::PermitAccountMismatch { .. })
    ));

    let ok_modify = state.mint_entry_permit(&perp_raw, rev2, after_ttl_ms)?;
    paper_execs.submit_modifies(
        ok_modify,
        vec![(
            CanonicalInstrument::parse("eth/usdc-perp")?,
            OrderReference::ExternalOrderId("42".into()),
            non_ro_validated,
        )],
        None,
    )?;
    paper_execs.submit_cancels(
        State::mint_reduce_only_permit(&perp_raw),
        vec![(
            CanonicalInstrument::parse("eth/usdc-perp")?,
            OrderReference::ExternalOrderId("42".into()),
        )],
        ExecutionType::Unmanaged,
        None,
    )?;
    paper_execs.flush().await;
    assert_eq!(stub.posted_orders.lock().unwrap().len(), 3);
    assert_eq!(stub.cancelled_orders.lock().unwrap().len(), 1);

    Ok(())
}
