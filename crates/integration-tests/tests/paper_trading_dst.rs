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
