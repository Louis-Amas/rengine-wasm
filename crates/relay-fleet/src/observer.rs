//! Local production observer. No fixture writes, signers, built-in strategies,
//! MCP control plane, or mutating HTTP routes. Use a dedicated DuckDB file.
use anyhow::{ensure, Context, Result};
use axum::{
    extract::Request,
    http::{Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
    Json,
};
use rengine_api::{events, AppState};
use rengine_config::Config;
use rengine_core::Engine;
use rengine_types::relay::ChainBalancePolicy;
use std::env;
use tokio::sync::oneshot;

fn validate_observer(config: &Config) -> Result<()> {
    ensure!(config.relay.is_some(), "observer requires [relay]");
    ensure!(
        config.exchanges.is_empty()
            && config.evm_executors.is_empty()
            && config.evm_executor.is_none()
            && config.readers.is_empty(),
        "observer cannot configure exchanges, execution credentials or market readers"
    );
    if let Some(clickhouse) = &config.db.clickhouse {
        let url =
            reqwest::Url::parse(&clickhouse.url).context("invalid observer ClickHouse URL")?;
        let host = url.host_str().unwrap_or_default();
        let loopback = host == "localhost"
            || host
                .trim_start_matches('[')
                .trim_end_matches(']')
                .parse::<std::net::IpAddr>()
                .is_ok_and(|address| address.is_loopback());
        ensure!(
            matches!(url.scheme(), "http" | "https") && loopback,
            "observer ClickHouse sink must use a loopback HTTP(S) address"
        );
    }
    ensure!(
        config.db.duck_db_path != ":memory:",
        "observer requires a dedicated recovery file"
    );
    Ok(())
}

async fn read_only(request: Request, next: Next) -> Response {
    if request.method() != Method::GET
        || !(request.uri().path().starts_with("/relay/")
            || matches!(
                request.uri().path(),
                "/observer/coverage"
                    | "/observer/checkpoints"
                    | "/observer/metrics"
                    | "/observer/health"
            ))
    {
        return (
            StatusCode::FORBIDDEN,
            "read-only observer: only GET /relay/* is available",
        )
            .into_response();
    }
    next.run(request).await
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "warn,relay=info".into()),
        )
        .init();
    let path =
        env::var("RENGINE_CONFIG").context("set RENGINE_CONFIG to a private observer config")?;
    let mut config = Config::load(&path).await?;
    if let Some(relay) = &mut config.relay {
        relay.tracking_only = true;
        relay.compaction.enabled = false;
        for chain in relay.chains.values_mut() {
            chain.trace_internal_transfers = rengine_config::TraceMode::Off;
        }
    }
    validate_observer(&config)?;
    if env::args().any(|arg| arg == "--check-targets") {
        let resolved =
            relay::ResolvedRelayConfig::resolve(config.relay.as_ref().expect("validated"))?;
        let targets = resolved
            .targets
            .as_ref()
            .context("configure [relay.targets] first")?;
        let snapshot =
            relay::targets::read_inventory_snapshot(targets, &resolved.chain_ids()).await?;
        println!("{}", serde_json::to_string(&snapshot)?);
        return Ok(());
    }
    if env::args().any(|arg| arg == "--check-db") {
        let resolved =
            relay::ResolvedRelayConfig::resolve(config.relay.as_ref().expect("validated"))?;
        let source = relay::OrderSource::connect(&resolved, &Default::default()).await?;
        let metadata = relay::metadata_db::read_metadata(
            &resolved.metadata,
            &resolved.chain_ids(),
            resolved.load_swap_currencies,
        )
        .await?;
        let orders = match source {
            relay::OrderSource::Postgres(pg) => Some(pg.initial.len()),
            _ => None,
        };
        println!(
            "Read-only database check passed: {} metadata rows, {:?} orders",
            metadata.len(),
            orders
        );
        return Ok(());
    }
    let coverage: serde_json::Value = match env::var("RELAY_COVERAGE_FILE") {
        Ok(path) => serde_json::from_slice(&tokio::fs::read(path).await?)?,
        Err(_) => serde_json::json!({"scope":"configured chains only"}),
    };
    let address = format!("127.0.0.1:{}", config.http_api_port);
    // Bind before starting readers so a port conflict creates no orphan tasks.
    let listener = tokio::net::TcpListener::bind(&address).await?;
    let events = events::channel();
    let (mut engine, external) = Engine::new(config, events.clone()).await?;
    engine.set_observer_only();
    // Requested but unsupported chains must keep global totals incomplete.
    // No holdings are fabricated; empty policies remain visibly stale.
    if let Some(chains) = coverage["chains"].as_array() {
        let shared = engine.state();
        let mut guard = shared.edit();
        for chain in chains {
            if let Some(id) = chain["id"].as_u64() {
                guard
                    .relay
                    .balance_policies
                    .entry(id)
                    .or_insert_with(|| ChainBalancePolicy {
                        ttl_ms: 1,
                        holdings: Default::default(),
                    });
            }
        }
    }
    let state = AppState::new(
        engine.strategies_handler.clone(),
        engine.transformers_handler.clone(),
        engine.evm_readers.clone(),
        engine.state(),
        external,
        engine.venue_configurator(),
        engine.trades_repo(),
        None,
        events,
    );
    let validation_state = engine.state();
    let health_state = engine.state();
    let app = rengine_api::build_router(state)
        .route(
            "/observer/coverage",
            get(move || async move { Json(coverage) }),
        )
        .route("/observer/checkpoints", get(move || async move {
            let guard = validation_state.read();
            Json(serde_json::json!({
                "scope": "raw checkpoints for validation; includes stale observations, not usable exposure",
                "checkpoints": guard.relay.latest.values().collect::<Vec<_>>(),
            }))
        }))
        .route("/observer/health", get(move || async move {
            let guard = health_state.read();
            let relay = &guard.relay;
            let now = rengine_types::Timestamp::now();
            let chains = relay.balance_policies.iter().map(|(id, policy)| {
                let observed = policy.holdings.iter().filter(|key| relay.latest.contains_key(*key)).count();
                serde_json::json!({"chain_id": id, "fresh": relay.chain_is_fresh(*id, now),
                    "expected_holdings": policy.holdings.len(), "observed_holdings": observed,
                    "ttl_ms": policy.ttl_ms})
            }).collect::<Vec<_>>();
            Json(serde_json::json!({"sampled_at": chrono::Utc::now(), "chains": chains,
                "tracking_only": relay.tracking_only,
                "order_source_healthy": relay.cursors.contains_key(relay::order_source::HEALTH) && relay.source_is_fresh(now),
                "orders": relay.orders.len(), "executions": relay.executions.len(),
                "movements": relay.movements.len(), "checkpoints": relay.latest.len(),
                "coverage_gaps": relay.coverage.len()}))
        }))
        .route("/observer/metrics", get(|| async {
            rengine_metrics::queue::sample();
            Json(serde_json::json!({
                "sampled_at": chrono::Utc::now(),
                "histogram_generation": rengine_metrics::latencies::histogram_generation(),
                "latency_histograms": rengine_metrics::latencies::cumulative_histograms(),
                "counters": rengine_metrics::counters::get_all_counters().into_iter()
                    .map(|c| (c.name.to_string(), c.count)).collect::<std::collections::BTreeMap<_, _>>(),
            }))
        }))
        .layer(middleware::from_fn(read_only));
    let scheduler_probe = tokio::spawn(async {
        let task = rengine_metrics::operational::Task::new("runtime_probe");
        loop {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(100);
            tokio::time::sleep_until(deadline).await;
            rengine_metrics::latencies::record_latency_nanos(
                "runtime|scheduler_delay",
                deadline.elapsed().as_nanos().min(u64::MAX as u128) as u64,
            );
            task.progress();
        }
    });
    let _scheduler_probe = scheduler_probe.abort_handle();
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let (stop_tx, stop_rx) = oneshot::channel();
    tokio::spawn(async move {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("SIGTERM handler");
        tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = term.recv() => {} }
        let _ = stop_tx.send(());
    });
    tracing::info!(%address, "production observer ready: read-only HTTP API");
    let result = engine.crank(stop_rx).await;
    server.abort();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn refuses_execution_or_remote_sink_configuration() {
        let mut config = Config::default();
        assert!(validate_observer(&config).is_err());
        config.relay = Some(
            serde_json::from_value(serde_json::json!({
                "metadata":{"database_url":"postgresql://localhost/solver"},"postgres":{}
            }))
            .unwrap(),
        );
        config.db.duck_db_path = "/tmp/observer-test.duckdb".into();
        assert!(validate_observer(&config).is_ok());
        config.evm_executor = Some(rengine_config::EvmExecutorConfig {
            private_key: "not-a-real-key".into(),
        });
        assert!(validate_observer(&config).is_err());
        config.evm_executor = None;
        config.db.duck_db_path = ":memory:".into();
        assert!(validate_observer(&config).is_err());
        config.db.duck_db_path = "/tmp/observer-test.duckdb".into();
        for url in [
            "http://localhost:8123",
            "http://127.0.0.1:55059",
            "http://[::1]:8123",
        ] {
            config.db.clickhouse = Some(serde_json::from_value(serde_json::json!({
                "url":url,"db_name":"test","user":"test","password":"test","metrics_interval":"1s"
            })).unwrap());
            assert!(validate_observer(&config).is_ok(), "{url}");
        }
        for url in [
            "http://clickhouse.production:8123",
            "http://10.0.0.1:8123",
            "http://localhost.example.com:8123",
            "http://localhost@remote.example:8123",
            "ftp://127.0.0.1:8123",
            "not a URL",
        ] {
            config.db.clickhouse.as_mut().unwrap().url = url.into();
            assert!(validate_observer(&config).is_err(), "{url}");
        }
    }
}
