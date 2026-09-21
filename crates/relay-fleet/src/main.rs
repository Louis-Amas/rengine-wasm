//! `relay-fleet`: boot one anvil per real chain of the production capture,
//! PostgreSQL and optional Kafka, and the real engine with `[relay]`; serve the
//! production HTTP API plus `/fleet/*` control routes; perform the captured
//! trades one at a time on request (see `service.rs`).
//!
//! ```bash
//! RELAY_FLEET_CHAINS=4663,5042 cargo run -p relay-fleet   # two chains, ~140 trades
//! cargo run -p relay-fleet                                 # every chain of the capture
//! curl -X POST 'http://127.0.0.1:5184/fleet/step?count=1'
//! curl -X POST http://127.0.0.1:5184/fleet/reset      # tear down and boot again
//! curl http://127.0.0.1:5184/fleet/exposure
//! curl http://127.0.0.1:5184/relay/summary
//! ```
//!
//! Environment: `RELAY_FLEET_SOURCE=postgres|kafka` (default kafka), `RELAY_FLEET_CHAINS`, `RELAY_FLEET_TRADE_LIMIT` (as in the
//! e2e test), `RELAY_FLEET_PORT` (default 5184), `RELAY_FLEET_CLICKHOUSE=0`
//! to skip the `ClickHouse` container, `RUST_LOG`.

use anyhow::{Context, Result};
use relay_fleet::{service, trades};
use std::{env, process, sync::Arc, time::Duration};
use tokio::{signal, sync::oneshot, time::sleep};
use tracing::{info, warn};

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,relay=info")),
        )
        .init();
    let port: u16 = env::var("RELAY_FLEET_PORT")
        .ok()
        .map(|p| p.parse().context("RELAY_FLEET_PORT"))
        .transpose()?
        .unwrap_or(5184);

    loop {
        let fixture = trades::load()?;
        let (reset_tx, reset_rx) = oneshot::channel();
        let fleet = Arc::new(service::Fleet::boot(fixture, reset_tx).await?);
        fleet.wait_ready().await?;
        let status = fleet.status(0);
        info!(
            order_source = status.order_source,
            chains = status.chains.len(),
            trades = status.trades,
            solver = %status.solver,
            user = %status.user,
            clickhouse = status.clickhouse.as_ref().map_or("off", |c| c.url.as_str()),
            "fleet ready; POST /fleet/step to perform the next trade, POST /fleet/reset to start over"
        );

        // One shutdown future for the server: a reset request or a stop
        // signal. Graceful shutdown closes every connection, so the server
        // task releases its handle to the fleet when it returns.
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let shutdown = async move {
            tokio::select! {
                _ = reset_rx => {}
                _ = stop_rx => {}
            }
        };
        let mut server = tokio::spawn(service::serve(fleet.clone(), port, shutdown));
        let mut sigterm = signal::unix::signal(signal::unix::SignalKind::terminate())?;
        let restart = tokio::select! {
            result = &mut server => { result??; true }
            _ = signal::ctrl_c() => { info!("ctrl-c: shutting down"); false }
            _ = sigterm.recv() => { info!("SIGTERM: shutting down"); false }
        };
        if !restart {
            let _ = stop_tx.send(());
            let _ = server.await;
        }
        // Stop the engine cleanly (readers, persistence, DuckDB) and drop
        // everything: anvils and containers stop with their handles.
        let mut fleet = fleet;
        let mut stopped = false;
        for _ in 0..100 {
            match Arc::try_unwrap(fleet) {
                Ok(owned) => {
                    owned.engine.stop().await?;
                    stopped = true;
                    break;
                }
                Err(shared) => {
                    fleet = shared;
                    sleep(Duration::from_millis(100)).await;
                }
            }
        }
        if !stopped {
            warn!("fleet still shared after 10 s; exiting without a clean engine stop");
            process::exit(1);
        }
        if !restart {
            break;
        }
        info!("reset requested: everything is down, booting a fresh fleet");
    }
    Ok(())
}
