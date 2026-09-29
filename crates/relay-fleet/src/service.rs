//! Long-running fleet: the real chains, the real engine, the production HTTP
//! API, and `/fleet/*` routes to perform the captured trades one at a time.
//!
//! Everything the UI shows about the engine comes from the engine: the
//! `/relay/*` routes are `rengine_api`'s own, and `/fleet/exposure` is
//! computed from `State.relay` (trade movements since the ledger reset) the same way a
//! production consumer would. The fixture only tells the fleet what to
//! perform and what to expect.
//!
//! Routes:
//! * `GET /fleet/status`: chains, counts, cursor, capture window.
//! * `GET /fleet/trades`: the trades, in replay order.
//! * `POST /fleet/step?count=1`: perform the next `count` trades, wait until
//!   the engine has them final, return the executions and movements it derived.
//! * `POST /fleet/step_to?index=n`: perform trades until `n` are done.
//! * `GET /fleet/exposure`: engine-derived exposure per currency id and per
//!   chain, next to what the performed trades imply.
//! * `POST /fleet/reset`: tear everything down (engine, anvils, Kafka and
//!   `ClickHouse` containers) and boot the fleet again from scratch; the API is
//!   unavailable while it reboots, then answers with `performed = 0`.
//! * `GET /fleet/clickhouse`: connection info of the fleet's `ClickHouse`, rows
//!   per event kind in `relay_event`, and the solver's movement sums per asset
//!   recomputed exactly from the rows (`RELAY_FLEET_CLICKHOUSE=0` disables it).
//! * `GET /fleet/clickhouse/query?sql=SELECT ...`: read-only passthrough
//!   (`FORMAT` of your choice; default `PrettyCompact`-style text).
//! * everything of `rengine_api::build_router` (`/relay/summary`,
//!   `/relay/holdings`, `/relay/executions`, `/relay/orders/{id}`, ...).

use crate::{
    harness::{
        receipt_fee, Chain, FleetClickHouse, FleetEngine, FleetSource, Role, FINALITY_CONFIRMATIONS,
    },
    trades::{self, Fixture, PlannedTx, RealTrade},
};
use alloy::rpc::types::TransactionReceipt;
use anyhow::{anyhow, Context, Result};
use axum::{
    extract::{Query, State as AxumState},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use rengine_config::TraceMode;
use rengine_types::relay::{AssetId, Execution, ExecutionId, Finality, HoldingKey, Movement, TxId};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    future::Future,
    sync::Arc,
    time::{Duration, Instant},
};
use tempfile::TempDir;
use tokio::{
    net::TcpListener,
    sync::{oneshot, Mutex},
    time::sleep,
};
use tower_http::cors::CorsLayer;
use tracing::info;

/// How long one step waits for the engine to finalise its executions.
const STEP_WAIT: Duration = Duration::from_secs(60);

pub struct Fleet {
    pub chains: Vec<Chain>,
    pub source: FleetSource,
    pub clickhouse: Option<FleetClickHouse>,
    pub engine: FleetEngine,
    pub fixture: Fixture,
    pub plan: Vec<PlannedTx>,
    /// `(chain id, address text)` → Relay currency id, decimals, symbol.
    currencies: BTreeMap<(u64, String), (String, u8, String)>,
    progress: Mutex<Progress>,
    /// Fired by `POST /fleet/reset`; the binary tears this fleet down and
    /// boots a new one.
    reset: Mutex<Option<oneshot::Sender<()>>>,
    _duckdb: TempDir,
}

#[derive(Default)]
struct Progress {
    /// Trades performed so far (a prefix of `fixture.trades`).
    next: usize,
    /// Receipts of performed planned transactions, parallel to `plan`.
    receipts: Vec<Option<TransactionReceipt>>,
}

impl Fleet {
    /// Boot everything: one anvil per chain of the (selected) capture, the
    /// database fixture and optional Kafka, the engine with `[relay]`.
    pub async fn boot(mut fixture: Fixture, reset: oneshot::Sender<()>) -> Result<Self> {
        trades::select(&mut fixture)?;
        let mut specs = fixture.chain_specs()?;
        // Live monitoring needs a progressing head even while replay is paused.
        for spec in &mut specs {
            spec.block_time = Some(1);
        }
        info!(
            chains = specs.len(),
            currencies = fixture.currencies.len(),
            trades = fixture.trades.len(),
            "booting the fleet"
        );
        let mut chains = Vec::with_capacity(specs.len());
        for spec in &specs {
            chains.push(Chain::start_real(spec).await?);
            info!(venue = %spec.venue, chain_id = spec.chain_id, "anvil up");
        }
        let source = FleetSource::start().await?;
        source.insert_currencies(&fixture.currency_rows()?).await?;
        let clickhouse = if env::var("RELAY_FLEET_CLICKHOUSE").is_ok_and(|v| v == "0") {
            None
        } else {
            let ch = FleetClickHouse::start(Duration::from_secs(2)).await?;
            info!(url = %ch.url, "clickhouse up; relay_event offload every 2 s");
            Some(ch)
        };
        let duckdb = TempDir::new()?;
        let refs: Vec<&Chain> = chains.iter().collect();
        let engine = FleetEngine::boot(
            &refs,
            &source,
            &duckdb.path().join("fleet.duckdb"),
            TraceMode::Off,
            clickhouse.as_ref().map(FleetClickHouse::config),
        )
        .await?;
        // Automine chains have no head movement until a transaction: mine one
        // block per chain so the readers and the opening checkpoints start.
        for chain in &chains {
            chain.mine(1).await?;
        }
        let plan = trades::plan(&fixture.trades)?;
        let currencies = fixture
            .currencies
            .iter()
            .map(|c| {
                (
                    (c.chain_id, c.address.clone()),
                    (
                        c.id.clone().unwrap_or_else(|| c.symbol.to_lowercase()),
                        c.decimals,
                        c.symbol.clone(),
                    ),
                )
            })
            .collect();
        let receipts = vec![None; plan.len()];
        Ok(Self {
            chains,
            source,
            clickhouse,
            engine,
            fixture,
            plan,
            currencies,
            progress: Mutex::new(Progress { next: 0, receipts }),
            reset: Mutex::new(Some(reset)),
            _duckdb: duckdb,
        })
    }

    fn chain_refs(&self) -> Vec<&Chain> {
        self.chains.iter().collect()
    }

    /// Wait until every tracked holding has a pinned opening.
    pub async fn wait_ready(&self) -> Result<()> {
        let holdings: Vec<_> = self
            .chains
            .iter()
            .flat_map(|chain| {
                let mut keys = vec![chain.holding(Role::Solver, chain.native())];
                keys.extend(
                    chain
                        .tokens
                        .iter()
                        .map(|t| chain.holding(Role::Solver, chain.asset(t.address))),
                );
                keys
            })
            .collect();
        self.engine
            .wait_for(
                "pinned openings for every solver holding",
                STEP_WAIT,
                |state| {
                    holdings
                        .iter()
                        .all(|key| state.relay.openings.get(key).is_some_and(|c| c.at.pinned))
                        .then_some(())
                },
            )
            .await
    }

    /// Perform the next trade: its planned transactions, its Relay rows, then
    /// wait for the engine to hold every execution as final.
    pub async fn step(&self) -> Result<Option<StepResult>> {
        let mut progress = self.progress.lock().await;
        let index = progress.next;
        if index >= self.fixture.trades.len() {
            return Ok(None);
        }
        let chains = self.chain_refs();
        let positions: Vec<usize> = self
            .plan
            .iter()
            .enumerate()
            .filter(|(_, tx)| tx.trade == index)
            .map(|(i, _)| i)
            .collect();
        let subset: Vec<PlannedTx> = positions.iter().map(|i| self.plan[*i].clone()).collect();
        // Automine includes each transaction in its own block at once; then
        // mine the confirmation blocks the tracker needs for finality.
        let receipts = trades::perform(&chains, &self.fixture.trades, &subset).await?;
        trades::write_order(
            &self.source,
            &self.fixture.trades,
            &subset,
            &receipts,
            index,
        )
        .await?;
        let touched: BTreeSet<u64> = subset.iter().map(|tx| tx.chain_id).collect();
        for chain_id in touched {
            chain_of(&chains, chain_id)?
                .mine(FINALITY_CONFIRMATIONS)
                .await?;
        }
        for (position, receipt) in positions.iter().zip(&receipts) {
            progress.receipts[*position] = Some(receipt.clone());
        }
        progress.next = index + 1;
        drop(progress);

        let ids: Vec<ExecutionId> = subset
            .iter()
            .zip(&receipts)
            .map(|(tx, receipt)| {
                Ok(ExecutionId {
                    chain_id: tx.chain_id,
                    tx: TxId::evm(&format!("{:#x}", receipt.transaction_hash))?,
                })
            })
            .collect::<Result<_>>()?;
        let deadline = Instant::now() + STEP_WAIT;
        loop {
            let done = {
                let state = self.engine.state.read();
                ids.iter().all(|id| {
                    state
                        .relay
                        .executions
                        .get(id)
                        .is_some_and(|e| e.finality == Finality::Final)
                })
            };
            if done {
                break;
            }
            if Instant::now() > deadline {
                return Err(anyhow!(
                    "engine did not finalise the executions of {} within {STEP_WAIT:?}",
                    self.fixture.trades[index].request_id
                ));
            }
            sleep(Duration::from_millis(200)).await;
        }
        let state = self.engine.state.read();
        let executions = subset
            .iter()
            .zip(&ids)
            .map(|(tx, id)| {
                let execution = state.relay.executions[id].clone();
                let movements = state
                    .relay
                    .movements
                    .values()
                    .filter(|m| &m.id.execution == id)
                    .cloned()
                    .collect();
                let chain = chain_of(&chains, tx.chain_id).expect("chain of a planned tx");
                let asset = match tx.token {
                    None => chain.native(),
                    Some(token) => chain.asset(token),
                };
                let (_, _, symbol) = self.currency_of(&asset, Some(tx.decimals));
                StepExecution {
                    id: id.to_string(),
                    chain_id: tx.chain_id,
                    planned_role: format!("{:?}", tx.role),
                    amount: tx.amount.to_string(),
                    amount_decimal: trades::human(
                        i128::try_from(tx.amount).unwrap_or(i128::MAX),
                        u32::from(tx.decimals),
                    ),
                    decimals: tx.decimals,
                    symbol,
                    currency_id: tx.currency_id.clone(),
                    asset: asset.to_string(),
                    amount_source: format!("{:?}", tx.source),
                    execution,
                    movements,
                }
            })
            .collect();
        Ok(Some(StepResult {
            index,
            request_id: self.fixture.trades[index].request_id.clone(),
            executions,
        }))
    }

    /// Trade exposure since the durable manual reset, mapped
    /// to Relay currency ids, next to what the performed trades imply.
    pub async fn exposure(&self) -> Result<ExposureReport> {
        // What the performed trades imply: +received −paid per currency id,
        // and the gas the solver's transactions burnt per chain.
        let progress = self.progress.lock().await;
        let performed = progress.next;
        let state = self.engine.state.read();
        let relay = &state.relay;
        let now = rengine_types::Timestamp::now();
        let view = relay.trade_exposure(now)?;
        let holding_totals: BTreeMap<_, _> = view
            .holdings
            .iter()
            .map(|row| (&row.key, row.net))
            .collect();
        let mut expected: BTreeMap<String, CurrencyExposure> = BTreeMap::new();
        let mut gas: BTreeMap<u64, i128> = BTreeMap::new();
        for (tx, receipt) in self.plan.iter().zip(&progress.receipts) {
            let Some(receipt) = receipt else { continue };
            if view.stale_chains.contains(&tx.chain_id) {
                continue;
            }
            if view
                .reset
                .as_ref()
                .and_then(|reset| reset.through_blocks.get(&tx.chain_id))
                .is_some_and(|block| receipt.block_number.is_none_or(|n| n <= *block))
            {
                continue;
            }
            if tx.from == Role::Solver {
                *gas.entry(tx.chain_id).or_default() +=
                    i128::try_from(receipt_fee(receipt).digits().parse::<u128>()?)?;
            }
            if tx.reverts {
                continue;
            }
            let Some(id) = &tx.currency_id else { continue };
            let amount = to_fixed18(i128::try_from(tx.amount)?, tx.decimals)?;
            let e = expected.entry(id.clone()).or_default();
            match tx.from {
                Role::User => {
                    e.received_fixed18 += amount;
                    e.net_fixed18 += amount;
                }
                _ => {
                    e.paid_fixed18 += amount;
                    e.net_fixed18 -= amount;
                }
            }
            e.holdings += 1;
        }
        drop(progress);
        // No await below this line: the state guard is not Send.
        let mut by_chain = Vec::new();
        let mut engine_by_currency: BTreeMap<String, CurrencyExposure> = BTreeMap::new();
        for chain in &self.chains {
            if view.stale_chains.contains(&chain.chain_id) {
                continue;
            }
            for role in [Role::Solver, Role::Solver2] {
                let wallet = chain.relay_address(role);
                let mut assets = vec![(chain.native(), None)];
                assets.extend(
                    chain
                        .tokens
                        .iter()
                        .map(|t| (chain.asset(t.address), Some(t))),
                );
                for (asset, token) in assets {
                    let key = HoldingKey {
                        wallet: wallet.clone(),
                        asset: asset.clone(),
                    };
                    let (Some(opening), Some(latest)) =
                        (relay.openings.get(&key), relay.latest.get(&key))
                    else {
                        continue;
                    };
                    let delta_raw = holding_totals.get(&key).map_or(0, |net| net.mantissa());
                    let (id, decimals, symbol) =
                        self.currency_of(&asset, token.map(|t| t.decimals));
                    let delta_fixed18 = to_fixed18(delta_raw, decimals)?;
                    let reconciliation = relay.reconciliations.get(&key);
                    by_chain.push(ChainExposure {
                        chain_id: chain.chain_id,
                        chain: chain.venue.clone(),
                        wallet: wallet.to_string(),
                        asset: asset.to_string(),
                        currency_id: id.clone(),
                        symbol,
                        decimals,
                        opening: opening.balance.to_string(),
                        latest: latest.balance.to_string(),
                        delta: trades::human(delta_raw, u32::from(decimals)),
                        delta_fixed18: delta_fixed18.to_string(),
                        status: reconciliation.map(|r| format!("{:?}", r.status)),
                        difference: reconciliation.map(|r| r.difference.to_string()),
                    });
                    let e = engine_by_currency.entry(id).or_default();
                    e.net_fixed18 += delta_fixed18;
                    e.holdings += 1;
                }
            }
        }
        let summary = relay.summary_at(now);
        Ok(ExposureReport {
            reset: view.reset,
            complete: view.complete,
            stale_chains: view.stale_chains,
            expires_at: view.expires_at,
            performed,
            total: self.fixture.trades.len(),
            engine: engine_by_currency
                .into_iter()
                .map(|(id, e)| (id, e.finish()))
                .collect(),
            expected: expected
                .into_iter()
                .map(|(id, e)| (id, e.finish()))
                .collect(),
            by_chain,
            solver_gas_wei: gas
                .into_iter()
                .map(|(c, g)| (c.to_string(), g.to_string()))
                .collect(),
            engine_summary: EngineSummary {
                executions: summary.executions,
                movements: summary.movements,
                orders: summary.orders,
                discrepancies: summary.discrepancies,
                unverifiable: summary.unverifiable,
                coverage_gaps: summary.coverage_gaps,
                holdings: summary.holdings.len(),
            },
        })
    }

    /// Relay's display name (`Robinhood Chain`), else its name, else the venue.
    fn chain_display_name(&self, chain: &Chain) -> String {
        self.fixture.chains.get(&chain.chain_id).map_or_else(
            || chain.venue.clone(),
            |l| l.display_name.clone().unwrap_or_else(|| l.name.clone()),
        )
    }

    fn asset_directory(&self) -> BTreeMap<String, AssetInfo> {
        let mut out = BTreeMap::new();
        for chain in &self.chains {
            let chain_name = self.chain_display_name(chain);
            let mut assets = vec![(chain.native(), None)];
            assets.extend(
                chain
                    .tokens
                    .iter()
                    .map(|t| (chain.asset(t.address), Some(t))),
            );
            for (asset, token) in assets {
                let address = asset
                    .asset
                    .token()
                    .map_or_else(|| trades::NATIVE.to_string(), |a| a.as_str().to_string());
                let known = self.currencies.contains_key(&(asset.chain_id, address));
                let (currency_id, decimals, symbol) =
                    self.currency_of(&asset, token.map(|t| t.decimals));
                out.insert(
                    asset.to_string(),
                    AssetInfo {
                        chain_id: chain.chain_id,
                        chain: chain_name.clone(),
                        symbol,
                        decimals,
                        currency_id: known.then_some(currency_id),
                        native: token.is_none(),
                    },
                );
            }
        }
        out
    }

    fn currency_of(&self, asset: &AssetId, token_decimals: Option<u8>) -> (String, u8, String) {
        let address = asset
            .asset
            .token()
            .map_or_else(|| trades::NATIVE.to_string(), |a| a.as_str().to_string());
        self.currencies
            .get(&(asset.chain_id, address))
            .cloned()
            .unwrap_or_else(|| {
                (
                    asset.to_string(),
                    token_decimals.unwrap_or(18),
                    asset.to_string(),
                )
            })
    }

    pub fn status(&self, performed: usize) -> Status {
        Status {
            order_source: self.source.mode(),
            chains: self
                .chains
                .iter()
                .map(|c| ChainInfo {
                    id: c.chain_id,
                    venue: c.venue.clone(),
                    display_name: self.chain_display_name(c),
                    native_symbol: c.native_symbol.clone(),
                    rpc: c.http.clone(),
                    tokens: c
                        .tokens
                        .iter()
                        .map(|t| format!("{} {:#x} ({} dec)", t.symbol, t.address, t.decimals))
                        .collect(),
                })
                .collect(),
            trades: self.fixture.trades.len(),
            performed,
            window_start: self.fixture.header.window_start.clone(),
            window_end: self.fixture.header.window_end.clone(),
            solver: format!("{:#x}", self.chains[0].address(Role::Solver)),
            user: format!("{:#x}", self.chains[0].address(Role::User)),
            clickhouse: self.clickhouse.as_ref().map(clickhouse_info),
            assets: self.asset_directory(),
            amount_sources: self.plan.iter().fold(BTreeMap::new(), |mut m, tx| {
                if !tx.reverts {
                    *m.entry(format!("{:?}", tx.source)).or_insert(0usize) += 1;
                }
                m
            }),
        }
    }
}

impl Fleet {
    /// What `ClickHouse` holds: counts per kind and the solver's movement sums
    /// per asset, summed exactly from the fixed-scale text amounts.
    pub async fn clickhouse_report(&self) -> Result<ClickHouseReport> {
        let ch = self.clickhouse.as_ref().ok_or_else(|| {
            anyhow!("the fleet runs without ClickHouse (RELAY_FLEET_CLICKHOUSE=0)")
        })?;
        let kinds = ch
            .query("SELECT kind, count() AS n FROM relay_event GROUP BY kind ORDER BY kind FORMAT JSONEachRow")
            .await?;
        let mut rows_by_kind = BTreeMap::new();
        for line in kinds.lines().filter(|l| !l.trim().is_empty()) {
            let row: serde_json::Value = serde_json::from_str(line)?;
            let kind = row["kind"].as_str().unwrap_or_default().to_string();
            let n = match &row["n"] {
                serde_json::Value::Number(n) => n.as_u64().unwrap_or(0),
                serde_json::Value::String(s) => s.parse().unwrap_or(0),
                _ => 0,
            };
            rows_by_kind.insert(kind, n);
        }
        let solver = format!("{:#x}", self.chains[0].address(Role::Solver));
        let movements = ch
            .query(&format!(
                "SELECT asset, amount FROM relay_event WHERE kind = 'movement' AND wallet = '{solver}' FORMAT JSONEachRow"
            ))
            .await?;
        // Exact sum: every `amount` of one asset has the same scale.
        let mut sums: BTreeMap<String, (i128, usize)> = BTreeMap::new();
        let mut movement_rows = 0;
        for line in movements.lines().filter(|l| !l.trim().is_empty()) {
            let row: serde_json::Value = serde_json::from_str(line)?;
            let asset = row["asset"].as_str().unwrap_or_default().to_string();
            let amount = row["amount"].as_str().unwrap_or_default();
            let (int, frac) = amount.split_once('.').unwrap_or((amount, ""));
            let negative = int.starts_with('-');
            let digits: String = format!("{}{}", int.trim_start_matches('-'), frac);
            let mut value: i128 = digits
                .parse()
                .with_context(|| format!("amount {amount:?}"))?;
            if negative {
                value = -value;
            }
            let entry = sums.entry(asset).or_insert((0, frac.len()));
            entry.0 += value;
            movement_rows += 1;
        }
        Ok(ClickHouseReport {
            info: clickhouse_info(ch),
            rows_by_kind,
            solver_movement_sum_by_asset: sums
                .into_iter()
                .map(|(asset, (value, scale))| (asset, trades::human(value, scale as u32)))
                .collect(),
            movement_rows,
            example_queries: vec![
                "SELECT kind, count() FROM relay_event GROUP BY kind ORDER BY kind".into(),
                format!("SELECT asset, count(), sum(toFloat64(amount)) AS approx FROM relay_event WHERE kind = 'movement' AND wallet = '{solver}' GROUP BY asset ORDER BY asset"),
                "SELECT request_id, count() AS legs FROM relay_event WHERE kind = 'execution' AND request_id != '' GROUP BY request_id ORDER BY legs DESC LIMIT 20".into(),
                "SELECT chain_id, asset, argMax(amount, recorded_at) AS latest FROM relay_event WHERE kind = 'checkpoint' GROUP BY chain_id, asset ORDER BY chain_id, asset".into(),
                "SELECT recorded_at, kind, chain_id, tx_id, request_id, amount FROM relay_event ORDER BY recorded_at DESC LIMIT 50".into(),
            ],
        })
    }
}

fn chain_of<'a>(chains: &[&'a Chain], chain_id: u64) -> Result<&'a Chain> {
    chains
        .iter()
        .find(|c| c.chain_id == chain_id)
        .copied()
        .ok_or_else(|| anyhow!("no fleet chain with id {chain_id}"))
}

fn clickhouse_info(ch: &FleetClickHouse) -> ClickHouseInfo {
    ClickHouseInfo {
        url: ch.url.clone(),
        user: ch.user().to_string(),
        password: ch.password().to_string(),
        database: ch.database().to_string(),
        curl_example: format!(
            "curl -s '{}/?user={}&password={}&database={}' --data-binary \"SELECT kind, count() FROM relay_event GROUP BY kind FORMAT PrettyCompact\"",
            ch.url,
            ch.user(),
            ch.password(),
            ch.database()
        ),
    }
}

fn to_fixed18(raw: i128, decimals: u8) -> Result<i128> {
    let scale = 18u8
        .checked_sub(decimals)
        .context("cannot represent more than 18 decimals in fleet fixed18")?;
    raw.checked_mul(10i128.pow(u32::from(scale)))
        .ok_or_else(|| anyhow!("{raw} overflows the 18-decimal fixed point"))
}

// ---------------------------------------------------------------------------
// JSON shapes
// ---------------------------------------------------------------------------

#[derive(Serialize)]
pub struct Status {
    pub order_source: &'static str,
    pub chains: Vec<ChainInfo>,
    pub trades: usize,
    pub performed: usize,
    pub window_start: String,
    pub window_end: String,
    pub solver: String,
    pub user: String,
    pub amount_sources: BTreeMap<String, usize>,
    pub clickhouse: Option<ClickHouseInfo>,
    /// Every tracked asset id (`<chain>:native` / `<chain>:0x…`) with what to
    /// call it.
    pub assets: BTreeMap<String, AssetInfo>,
}

#[derive(Serialize, Clone)]
pub struct AssetInfo {
    pub chain_id: u64,
    pub chain: String,
    pub symbol: String,
    pub decimals: u8,
    pub currency_id: Option<String>,
    pub native: bool,
}

#[derive(Serialize, Clone)]
pub struct ClickHouseInfo {
    pub url: String,
    pub user: String,
    pub password: String,
    pub database: String,
    pub curl_example: String,
}

#[derive(Serialize)]
pub struct ClickHouseReport {
    pub info: ClickHouseInfo,
    /// `SELECT kind, count() FROM relay_event GROUP BY kind`.
    pub rows_by_kind: BTreeMap<String, u64>,
    /// Movement rows of the solver wallet summed exactly per asset, from the
    /// `amount` text column (fixed-scale decimal), as decimal text.
    pub solver_movement_sum_by_asset: BTreeMap<String, String>,
    pub movement_rows: usize,
    pub example_queries: Vec<String>,
}

#[derive(Serialize)]
pub struct ChainInfo {
    pub id: u64,
    pub venue: String,
    pub display_name: String,
    pub native_symbol: String,
    pub rpc: String,
    pub tokens: Vec<String>,
}

#[derive(Serialize)]
pub struct StepResult {
    pub index: usize,
    pub request_id: String,
    pub executions: Vec<StepExecution>,
}

#[derive(Serialize)]
pub struct StepExecution {
    pub id: String,
    pub chain_id: u64,
    pub planned_role: String,
    /// Base units the fleet performed for this leg.
    pub amount: String,
    /// `amount` as a fixed-scale decimal at the asset's decimals.
    pub amount_decimal: String,
    pub decimals: u8,
    pub symbol: String,
    pub currency_id: Option<String>,
    pub asset: String,
    pub amount_source: String,
    /// The execution exactly as the engine holds it.
    pub execution: Execution,
    pub movements: Vec<Movement>,
}

#[derive(Serialize, Default, Clone)]
pub struct CurrencyExposure {
    pub net_fixed18: i128,
    pub received_fixed18: i128,
    pub paid_fixed18: i128,
    pub holdings: usize,
}

#[derive(Serialize)]
pub struct CurrencyExposureOut {
    pub net_fixed18: String,
    pub net: String,
    pub received_fixed18: String,
    pub paid_fixed18: String,
    pub holdings: usize,
}

impl CurrencyExposure {
    fn finish(self) -> CurrencyExposureOut {
        CurrencyExposureOut {
            net_fixed18: self.net_fixed18.to_string(),
            net: trades::human(self.net_fixed18, 18),
            received_fixed18: self.received_fixed18.to_string(),
            paid_fixed18: self.paid_fixed18.to_string(),
            holdings: self.holdings,
        }
    }
}

#[derive(Serialize)]
pub struct ChainExposure {
    pub chain_id: u64,
    pub chain: String,
    pub wallet: String,
    pub asset: String,
    pub currency_id: String,
    pub symbol: String,
    pub decimals: u8,
    pub opening: String,
    pub latest: String,
    pub delta: String,
    pub delta_fixed18: String,
    pub status: Option<String>,
    pub difference: Option<String>,
}

#[derive(Serialize)]
pub struct EngineSummary {
    pub executions: usize,
    pub movements: usize,
    pub orders: usize,
    pub discrepancies: usize,
    pub unverifiable: usize,
    pub coverage_gaps: usize,
    pub holdings: usize,
}

#[derive(Serialize)]
pub struct ExposureReport {
    pub reset: Option<rengine_types::relay::ExposureReset>,
    pub complete: bool,
    pub stale_chains: Vec<u64>,
    pub expires_at: Option<rengine_types::Timestamp>,
    pub performed: usize,
    pub total: usize,
    /// From the engine: trade movement sums since the reset, per currency ID.
    pub engine: BTreeMap<String, CurrencyExposureOut>,
    /// From the performed trades: +received −paid per currency id.
    pub expected: BTreeMap<String, CurrencyExposureOut>,
    pub by_chain: Vec<ChainExposure>,
    /// Gas the solver's fleet transactions burnt, per chain id, wei.
    pub solver_gas_wei: BTreeMap<String, String>,
    pub engine_summary: EngineSummary,
}

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

type Shared = Arc<Fleet>;

fn error(err: anyhow::Error) -> (StatusCode, Json<serde_json::Value>) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(serde_json::json!({ "error": format!("{err:#}") })),
    )
}

async fn status(AxumState(fleet): AxumState<Shared>) -> impl IntoResponse {
    let performed = fleet.progress.lock().await.next;
    Json(fleet.status(performed))
}

async fn list_trades(AxumState(fleet): AxumState<Shared>) -> Json<Vec<RealTrade>> {
    Json(fleet.fixture.trades.clone())
}

#[derive(Deserialize)]
pub struct StepQuery {
    pub count: Option<usize>,
}

#[derive(Serialize)]
pub struct StepsResult {
    pub performed: usize,
    pub total: usize,
    pub steps: Vec<StepResult>,
}

async fn step(
    AxumState(fleet): AxumState<Shared>,
    Query(query): Query<StepQuery>,
) -> Result<Json<StepsResult>, (StatusCode, Json<serde_json::Value>)> {
    let mut steps = Vec::new();
    for _ in 0..query.count.unwrap_or(1).max(1) {
        match fleet.step().await.map_err(error)? {
            Some(result) => steps.push(result),
            None => break,
        }
    }
    let performed = fleet.progress.lock().await.next;
    Ok(Json(StepsResult {
        performed,
        total: fleet.fixture.trades.len(),
        steps,
    }))
}

#[derive(Deserialize)]
pub struct StepToQuery {
    pub index: usize,
}

async fn step_to(
    AxumState(fleet): AxumState<Shared>,
    Query(query): Query<StepToQuery>,
) -> Result<Json<StepsResult>, (StatusCode, Json<serde_json::Value>)> {
    let mut steps = Vec::new();
    loop {
        if fleet.progress.lock().await.next >= query.index {
            break;
        }
        match fleet.step().await.map_err(error)? {
            Some(result) => steps.push(result),
            None => break,
        }
    }
    let performed = fleet.progress.lock().await.next;
    Ok(Json(StepsResult {
        performed,
        total: fleet.fixture.trades.len(),
        steps,
    }))
}

async fn exposure(
    AxumState(fleet): AxumState<Shared>,
) -> Result<Json<ExposureReport>, (StatusCode, Json<serde_json::Value>)> {
    fleet.exposure().await.map(Json).map_err(error)
}

async fn clickhouse(
    AxumState(fleet): AxumState<Shared>,
) -> Result<Json<ClickHouseReport>, (StatusCode, Json<serde_json::Value>)> {
    fleet.clickhouse_report().await.map(Json).map_err(error)
}

#[derive(Deserialize)]
pub struct SqlQuery {
    pub sql: String,
}

/// Read-only passthrough; the body is `ClickHouse`'s own text output.
async fn clickhouse_query(
    AxumState(fleet): AxumState<Shared>,
    Query(query): Query<SqlQuery>,
) -> Result<String, (StatusCode, Json<serde_json::Value>)> {
    let ch = fleet
        .clickhouse
        .as_ref()
        .ok_or_else(|| error(anyhow!("the fleet runs without ClickHouse")))?;
    ch.query(&query.sql).await.map_err(error)
}

/// Ask the binary to rebuild the whole fleet. Returns at once; the server
/// then shuts down, everything is dropped (anvils and containers stop), and
/// a fresh fleet boots on the same port.
async fn reset(AxumState(fleet): AxumState<Shared>) -> impl IntoResponse {
    let mut slot = fleet.reset.lock().await;
    match slot.take() {
        Some(tx) => {
            let _ = tx.send(());
            Json(serde_json::json!({ "resetting": true }))
        }
        None => Json(serde_json::json!({ "resetting": true, "note": "already resetting" })),
    }
}

/// The production router plus the fleet routes.
pub fn router(fleet: Shared) -> Router {
    let control = Router::new()
        .route("/fleet/status", get(status))
        .route("/fleet/trades", get(list_trades))
        .route("/fleet/step", post(step))
        .route("/fleet/step_to", post(step_to))
        .route("/fleet/exposure", get(exposure))
        .route("/fleet/reset", post(reset))
        .route("/fleet/clickhouse", get(clickhouse))
        .route("/fleet/clickhouse/query", get(clickhouse_query))
        // The production router carries its own permissive CORS layer; the
        // control routes need one too, or a browser UI on another port
        // cannot read them.
        .layer(CorsLayer::permissive())
        .with_state(fleet.clone());
    Router::new()
        .merge(rengine_api::build_router(fleet.engine.api.clone()))
        .merge(control)
}

/// Serve on `port` until `shutdown` resolves (a reset request or a stop
/// signal) or the listener fails. Graceful: idle keep-alive connections are
/// closed and in-flight requests finish, so no connection task keeps a handle
/// to the fleet once this returns.
pub async fn serve(
    fleet: Shared,
    port: u16,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    info!(%port, "fleet API listening");
    axum::serve(listener, router(fleet))
        .with_graceful_shutdown(shutdown)
        .await
        .map_err(|e| anyhow!("fleet server: {e}"))
}
