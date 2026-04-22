# Backtesting in Rengine — Gap Analysis & Integration Plan

Scope: what rengine is missing to run a backtest, what we can cherry-pick from
[`freqtrade`](../../../freqtrade/) and [`hftbacktest`](../../../hftbacktest/),
and how to plug everything into an AI workflow built on
[`rust-agentic`](../../../rust-agentic/).

---

## 1. Current state of rengine

Rengine is a **live-only engine** today. The orchestration is in
`crates/core/src/engine.rs` (`Engine::crank`) and is fed exclusively from:

- `reader_exchanges::Exchanges` — WS/HTTP poll loops on Hyperliquid / Binance
  (`crates/core/src/reader_exchanges.rs`).
- `EvmReaderHandler` — RPC streams.
- `execution_exchanges::ExecutionExchanges` — live REST order routers.

Everything time-related is `chrono::Utc::now()` (see `handle_actions`,
`handle_set_top_book`, `handle_set_perp_positon`). WASM strategies/transformers
hit the runtime through `State` snapshots (`crates/types/src/state.rs`) and
return `ExecutionRequest`s that are dispatched to **real** venues.

### What is *actually* reusable as-is

| Component | Reusable for backtest? | Notes |
|---|---|---|
| `Plugin` / `UnsafePlugin` WASM ABI (`crates/strategy_api`) | Yes | Strategy bytecode doesn't care if data is live or replay. |
| `State`, `Action`, `StateUpdateKey` (`crates/types`) | Yes | The shared memory model is venue-agnostic. |
| `TransformersHandler`, `StrategiesHandler` | Yes | Pure functions over `State` + `StateUpdateKey`. |
| `Engine::handle_actions` / `handle_changes` | Mostly | Needs a virtual clock. |
| **`crates/mock-exchange`** | **Yes — big win** | Already provides deterministic spot+perp fills over HTTP+WS; can stand in for `execution_exchanges` in backtest mode. |
| `reader_exchanges` | No | Tied to live WS/REST. |
| `execution_exchanges` | Partially | Can point at `mock-exchange` instead of the real venue. |
| `db` (DuckDB/ClickHouse) | Yes | Reusable sink; tag rows with a `run_id`. |

### What is missing

1. **Historical data ingestion.** No reader produces `Action::SetTopBook` /
   `Action::SetTradeFlow` from a file.
2. **Simulated execution driver.** `mock-exchange` exists but nobody wires
   replay events into it. Need a driver that feeds the mock's matching
   engine from a historical trade/book stream so resting limit orders get
   filled.
3. **Deterministic clock.** `Utc::now()` is baked into every `handle_*`. A
   backtest needs a virtual `now()` seeded from each replayed event.
4. **Virtual channels.** `engine::crank` is a `tokio::select!` between
   channels that don't exist in replay mode (no WS, no timers).
5. **Data schema for ticks / L2 / L3.** DuckDB tables store *derived*
   records. No raw-tick storage format.
6. **Bootstrap balances / positions.** Live mode fetches them from the
   exchange; backtest must seed from config.
7. **Reporting.** No PnL curve, no drawdown, no per-strategy stats beyond
   raw DuckDB rows.
8. **Parameter search.** No hyperopt / sweep driver.
9. **Determinism audits.** Strategies that call `SystemTime` inside WASM or
   rely on `HashMap` iteration order will drift.

---

## 2. What `hftbacktest` gives us

Layout that matters (`hftbacktest/src/backtest/`):

```
assettype.rs       Linear / Inverse contracts
data/              Data, Reader, NPY/NPZ, DataPreprocess, S3
evs.rs             EventSet — central event scheduler
models/
  fee.rs           ConstantFee / custom
  latency.rs       ConstantLatency, IntpOrderLatency (from history)
  queue.rs         RiskAdverse, ProbQueue (Log / Power / LogProb)
proc/
  local.rs                          Local-side book, order state
  nopartialfillexchange.rs          Exchange sims
  partialfillexchange.rs
  l3_{local,nopartialfillexchange}.rs
order.rs           LocalToExch order bus with per-order latency
recorder.rs        Trading statistics recorder
state.rs           Position / PnL accounting
```

Concretely useful to **port or call**:

- **`LatencyModel` trait** — small, generic, trivial to wire behind order
  routing.
- **`QueueModel` trait** — maker fill realism.
- **`FeeModel` trait**.
- **`Data<D>` + `Reader` + NPY/NPZ** — the fastest path to loading tick data.
  Keep as a dep of a new `crates/backtest`.
- **`Bot` API contract** — reference for how a simulator drives a strategy.
- **`Recorder`** — ready-made trading stats.

What hftbacktest does **not** solve for us:

- Its `State<AT, FM>` is positions + depth only. Rengine's `State` carries
  indicators, EVM logs, multicalls, spot exposures. Don't blindly reuse.
- No WASM-sandboxed strategy — it calls native functions. We drive our own
  wasmtime runtime from the simulator.

---

## 3. What `freqtrade` gives us

Freqtrade is Python, candle-based, and CEX-only. Several subsystems port
cleanly:

```
data/history/                  Data loading, timerange slicing
data/history/datahandlers/     parquet / feather / json handlers
data/converter/                trades → OHLCV conversion, dedup
data/btanalysis/               bt_fileutils, trade-list → DataFrame
data/metrics.py                combined DataFrames, relative metrics
exchange/binance_public_data.py  data.binance.vision archive downloader
optimize/backtesting.py        Candle-by-candle loop (reference design)
optimize/hyperopt/             Optuna-backed param search
optimize/hyperopt_loss/*       Sharpe, Sortino, Calmar, Max-DD, Profit-DD,
                               Multi-metric, etc.
optimize/analysis/lookahead.py   Lookahead-bias detection
optimize/analysis/recursive.py   Recursive-signal bias detection
optimize/optimize_reports/     Stats/report generation + storage
```

Keep:

- **Hyperopt loss functions.** Port the math (~20 LoC each).
- **Lookahead / recursive-bias analysis approach.** Language-agnostic.
- **binance.vision downloader.** ~150 LoC Rust port with `reqwest`.
- **Report templates.** `optimize_reports/bt_output.py` is a solid default.
- **Timerange / timeframe conventions.**

Do **not** reuse: Python runtime, strategy interface, DataProvider, pairlist
plugins, exchange adapters, Wallets/Trade persistence, OHLCV-only philosophy.

---

## 4. What `rust-agentic` gives us

`rust-agentic/crates/`:

- `core/` — `agent_loop`, `tool::ToolRegistry`, `mcp`, `subagent`, `compact`,
  `store`, `cost` tracking.
- `llm/` — Claude + Copilot providers.
- `tools/` — generic `bash`, `read_file`, `write_file`, `edit_file`, `grep`,
  `glob`, `tool_search`, `web_fetch`, `web_search`, doc/PDF readers.
- `cli/` + `web/` — terminal and browser frontends.

Integration surface: the agent loop is generic over `ToolRegistry`. Tools are
the hook. Rengine already ships `crates/mcp` (see `docs/mcp.md`) and
`services/wasm-builder`. rust-agentic speaks MCP natively via `rmcp`, so MCP
is the cleanest bridge.

---

## 5. End-to-end plan

### Phase A — Make rengine backtestable

1. **New crate `crates/backtest`**:
   - `Clock` trait (`Live` / `Virtual(i64 ns)`), threaded through `Engine`.
   - `HistoricalSource` trait with two impls:
     - `ParquetSource` for OHLCV / trades / L1 (freqtrade-compatible).
     - `HftNpySource` wrapping `hftbacktest::backtest::data::Reader`.
   - `BacktestDriver` replacing `Engine::crank`'s `tokio::select!` — single
     event loop driven by event timestamps, no wall-clock sleeps.

2. **Simulated execution via `crates/mock-exchange`.** The mock already
   provides a price-time-priority matching engine, spot+perp bookkeeping,
   funding, and HTTP+WS surface. Two glue pieces to add:
   - **Replay feeder**: stream historical trades/book into the mock so
     resting limits get filled as the market moves.
   - **Model plug-ins**: apply `hftbacktest`'s `LatencyModel`, `QueueModel`,
     `FeeModel` on top of the mock, OR extend the mock's engine. Simpler to
     let the mock own matching and apply latency/fee as wrappers around
     client calls; queue-model realism bolts onto the mock's book state.

3. **Virtual-clock refactor of `Engine`.** Thread `Clock` through every
   `handle_*`. Single biggest prerequisite. Regression risk on the live
   path.

4. **WASM determinism.** Audit strategies for `SystemTime` / fs / RNG use.
   Deny WASI clocks + RNG in backtest runs. Provide a deterministic `now()`
   host import driven by the `Clock`.

5. **Config extension.** `rengine-config::Config` gains a `Backtest`
   variant: data sources, timerange, starting balances, model selection,
   fuel budget, output path.

### Phase B — Data & reporting

6. **Historical data pipeline.**
   - Port freqtrade's `binance_public_data.py` to
     `crates/backtest/src/datasources/binance_vision.rs`.
   - Converters: binance-vision CSV → parquet → (optional) NPY.
   - Accept raw parquet for candle-only strategies.

7. **Reporting.**
   - Start from hftbacktest's `Recorder`.
   - Port freqtrade's loss functions into `crates/backtest/src/metrics/`.
   - Emit JSON report + DuckDB rows tagged with `run_id`.

8. **Bias checks.**
   - `lookahead` port: rerun on random prefix, diff signals.
   - `recursive` port: shift signals by one bar, rerun.

### Phase C — Parameter search

9. **Hyperopt driver.** Native Rust (`argmin` / optuna-style). Input:
   strategy + parameter space + objective. Output: ranked parameter sets +
   full backtest report per trial.

### Phase D — AI loop via rust-agentic

10. **Expose rengine as MCP tools.** Extend `crates/mcp`:
    - `run_backtest(strategy_name, timerange, params)`
    - `list_strategies()` / `read_strategy_source(name)`
    - `build_strategy(name)` → `services/wasm-builder`
    - `get_backtest_report(run_id)` / `compare_runs(a, b)`
    - `run_hyperopt(strategy, space, loss, n_trials)`
    - `detect_lookahead(strategy, timerange)`

11. **Wire rust-agentic to the MCP.** `rust-agentic` already imports
    `rmcp`. Register our MCP server in its `ToolRegistry`. System prompt
    turns the agent into a strategy researcher: read examples → propose
    variant → build → backtest → read report → iterate. Use `subagent.rs`
    to parallelise sweeps.

12. **Strategy generation loop.**
    Tools: `read_file`, `edit_file`, `grep` (rust-agentic) +
    `build_strategy`, `run_backtest`, `get_backtest_report`,
    `detect_lookahead` (MCP). Loop is bounded by `max_turns` and
    `CostTracker`.

---

## 6. Dependencies to add

New `crates/backtest`:

- `hftbacktest = "0.9"` with `default-features = false, features = ["backtest"]`
  for `models::{latency, queue, fee}` and `data::{Data, Reader, NpyDTyped}`.
- `parquet` + `arrow` for freqtrade-compatible files.
- `reqwest` (workspace-pinned) for binance-vision.

No Python dep. Freqtrade is **reference-only** — port code, don't link.

---

## 7. Risks & open questions

- **Clock refactor blast radius.** Every `Utc::now()` goes through `Clock`.
  Big PR, careful live-path regression coverage.
- **WASM clock import.** WASI gives strategies wall-clock by default; turning
  it off may break strategies calling `SystemTime::now`. Audit first.
- **hftbacktest edition.** 2024 / MSRV 1.91.1. Rengine is 2021 / 1.88.
  Either bump MSRV or vendor just the trait defs (~50 LoC each).
- **EVM in backtest.** Rengine's DuckDB already stores historical multicall
  + logs. Reuse those as the EVM replay source.
- **Determinism of iteration order.** `State` uses `HashMap`. Strategies
  that depend on iteration order produce non-reproducible backtests. Either
  swap for `BTreeMap` in replay, or iterate via sorted keys.

---

## 8. Suggested milestone sequence

1. **M1 — Clock + backtest skeleton.** `Clock` trait, `Engine` refactor,
   wire `mock-exchange` as the execution sink, hand-written in-memory event
   vector. `simple_strategy` end-to-end in a unit test.
2. **M2 — Real data.** hftbacktest NPY reader + binance-vision downloader.
   OHLCV path. Reporting JSON + DuckDB sink.
3. **M3 — Bias + reports.** Lookahead and recursive detectors, ported loss
   functions, human-readable report.
4. **M4 — Hyperopt.** Rust hyperopt driver over ported loss functions.
5. **M5 — AI loop.** MCP tool surface + rust-agentic system prompt +
   subagent sweeps.

Each milestone is independently useful; M1 alone unlocks regression testing
without touching live.

---

## 9. Quick answers

**"What's missing to run a backtest?"** Deterministic clock, historical
reader, replay feeder for `mock-exchange`, starting-state bootstrap, and
reporting. WASM runtime, State, strategy ABI, DB, and the matching engine
are already there.

**"What can I pull from freqtrade?"** Loss functions, bias-analysis
approach, report layout, binance-vision downloader, timerange/timeframe
conventions. Port the math, don't link Python.

**"How to combine with rust-agentic?"** Expose rengine operations as MCP
tools (build/backtest/report/hyperopt), then point a rust-agentic agent at
them.
