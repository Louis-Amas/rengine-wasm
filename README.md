# Rengine

A high-performance algorithmic trading engine written in Rust, built around a WebAssembly plugin architecture for safe, sandboxed strategy execution.

## What It Does

Rengine runs trading strategies as isolated WASM components. You write your strategy in Rust, compile it to WASM, and the engine handles everything else: market data ingestion, state management, order execution, and blockchain interactions.

The engine connects to centralized exchanges (Hyperliquid, Binance Spot & Perps) and EVM-compatible blockchains, streaming real-time data into a shared state that your strategies react to. When a strategy decides to trade, the engine routes execution requests to the appropriate venue.

## Architecture

```
Market Data (CEX / EVM)
        |
        v
   +---------+
   |  State   |  <-- balances, orderbooks, positions, indicators
   +---------+
        |
        v
+-------------------+
| WASM Components   |  <-- sandboxed, fuel-metered
| - Strategies      |  trading logic & decisions
| - Transformers    |  data enrichment & feature computation
| - Multicalls      |  batch EVM reads (Multicall3)
| - EVM Logs        |  on-chain event processing
+-------------------+
        |
        v
  Execution Layer
  (orders, EVM txs, indicator updates)
```

### WASM Plugin System

Four component types, each with its own WIT interface:

- **Strategies** - Core trading logic. Subscribe to state changes, timers, or UTC intervals. Emit execution requests (orders, EVM transactions, indicator updates).
- **Transformers** - Data processors that enrich the shared state with computed features (e.g., EMAs, market microstructure signals).
- **Multicalls** - Batch EVM contract reads via Multicall3. Efficiently query on-chain state (balances, pool reserves, prices).
- **EVM Logs** - Process blockchain event logs in real-time.

Components are compiled with `cargo component build` and ahead-of-time compiled with `wasmtime compile` for instant startup with no JIT overhead.

### Writing a Strategy

Implement the `Plugin` or `UnsafePlugin` trait:

```rust
use strategy_api::*;

struct MyStrategy;

impl Plugin for MyStrategy {
    type State = MyState;

    fn init() -> StrategyConfiguration {
        // Define triggers: state changes, timers, cooldowns
    }

    fn execute(state: Self::State) -> Result<(Self::State, Vec<ExecutionRequest>), String> {
        // Read market data, compute signals, emit orders
    }
}

impl_guest_from_plugin!(MyStrategy);
```

The `UnsafePlugin` variant uses zero-copy `Pod` types for latency-sensitive strategies.

### Execution Flow

1. Exchange readers and EVM readers stream market data
2. State updates trigger subscribed strategies/transformers
3. WASM components execute in sandboxed runtimes with fuel metering
4. Execution requests route to exchange executors or EVM executors
5. Results feed back into state, triggering the next cycle

## Supported Venues

| Venue | Type | Read | Execute |
|-------|------|------|---------|
| Hyperliquid | CEX (Spot & Perp) | Yes | Yes |
| Binance Spot | CEX | Yes | Yes |
| Binance Perpetuals | CEX | Yes | Yes |
| EVM Chains | Blockchain | Yes (Multicall3 + Logs) | Yes (Tx submission) |

## Project Structure

```
crates/
  core/           Engine orchestration & state management
  wasm-runtime/   Wasmtime sandbox with fuel metering
  strategy_api/   Plugin API for strategy authors
  evm_multicall_api/  Plugin API for multicall authors
  evm_logs_api/   Plugin API for log processor authors
  evm/            EVM reader/executor integration
  api/            HTTP API for runtime management
  db/             Persistence (DuckDB / ClickHouse)
  hyperliquid/    Hyperliquid exchange connector
  binance-*/      Binance exchange connectors
  types/          Core data types (Decimal, Account, Venue, etc.)
  config/         Configuration parsing
strategies/       Example strategy components
transformers/     Example transformer components
evm_multicalls/   Example multicall components
evm_logs/         Example log processor components
bin/trader/       Main binary
services/
  wasm-builder/   HTTP service for compiling strategies to WASM
```

## Building

```bash
# Build the engine
cargo build

# Build a WASM strategy component
cd strategies/my_strategy
cargo component build

# AOT compile for your platform
wasmtime compile target/wasm32-wasip1/debug/my_strategy.wasm
```

## Running locally

### Simulated order lifecycle tests

```bash
cargo test -p integration-tests --test order_lifecycle_e2e
```

Runs the same scenario for spot and perpetuals through the real engine and
mock exchange HTTP/WebSocket APIs. It places bids and asks far from mid,
modifies price and quantity, cancels, then partially and fully fills post-only
maker buys and sells. Checks cover spot totals/locked/available balances,
perp positions returning to flat, client order IDs, and removal of terminal
orders from HTTP, WebSocket, engine state, and fresh WebSocket snapshots.

Additional scenarios cover partial-fill cancellation, rejected placements and
modifications (the original order survives), market orders across multiple
price levels, long/short reduce-only closes, both cancel/fill race outcomes,
and maker/taker fees with realized perp profit and loss. A TCP gate interrupts
only WS while HTTP continues trading; reconnect checks recover missed fills
and cancellations and verify that persisted trades are not duplicated.
Failure-injection tests verify cancellation and exposure cleanup for the
dedicated test accounts.

The mock supports configurable non-negative maker/taker fees in quote currency
through `ExchangeConfig.fees` (both default to zero). Reduce-only market orders
reject requests that would increase or reverse exposure. Reduce-only limits
must be immediately fully executable; resting reduce-only limits are explicitly
rejected. These are simulator conventions, not claims about every real venue.

The tests start their own local exchange and fund isolated accounts; no
credentials, external exchange, or prebuilt WASM strategies are needed.
The integration crate requires the native DuckDB library matching `Cargo.lock`;
set `DUCKDB_LIB_DIR` and the platform's runtime library path if it is installed
outside standard search paths.

Submissions use the shared `ExchangeExecution` interface. Running the contract
against a real venue later requires a venue-specific HTTP/WS observer, fill
driver, configured instrument/size, and an explicitly enabled live test. The
mock's funding and counterparty orders are local simulation fixtures.

The Binance and Hyperliquid adapter regressions run offline too:

```bash
cargo test -p binance-perp -p binance-spot -p hyperliquid -p rengine-non-wasm-types --lib
```

These cover request serialization/signing, modification responses, partial
fills, HTTP reconciliation using loopback fixtures, concurrent WS updates,
and Hyperliquid position accounting. Credential-dependent live tests remain
ignored. Binance private readers now poll orders and positions every 30 seconds
by default; `private_exchange_polling_config` can override those intervals.
Successful snapshots clear missing entries only within the fetched account/dex;
failed requests preserve state, and concurrent WS changes take precedence.

Binance Spot modification uses
[`order.cancelReplace`](https://developers.binance.com/en/docs/catalog/core-trading-spot-trading/api/ws-api/trade)
with `STOP_ON_FAILURE`. Cancellation can still succeed while replacement fails;
the execution result reports that partial failure. Futures modification uses
[`order.modify`](https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/ws-api/trade):
it changes limit price and total quantity, preserving the existing time-in-force
and client ID. The venue can cancel a GTX amendment that crosses the book, or
an amendment whose new total quantity does not exceed the amount already filled.
These venue behaviors still need live E2E verification before relying on them.

### Dashboards

Two React/Next.js dashboards live in the repo. Both use Bun.

- [`ui/`](ui/) — **rengine trader control plane.** Live state, top-of-book,
  positions, balances, open orders, and an order-placement form. Talks to the
  trader's HTTP API on `:8080`.
- [`crates/mock-exchange/ui/`](crates/mock-exchange/ui/) — **mock-exchange
  dashboard.** Subscribes to the mock's WebSocket (`:9001`) for live L2, open
  orders, balances, positions, and trades. Includes admin controls
  (seed balance, funding rate, simulated latency, forced WS reconnect).

### With cargo

```bash
# start the mock exchange on 9000 (HTTP) + 9001 (WS)
cargo run -p mock-exchange-bin

# or start the trader on 8080
cargo run -p trader

# in another shell — rengine UI on :3101
cd ui && bun install && bun run dev

# in another shell — mock-exchange UI on :3100
cd crates/mock-exchange/ui && bun install && bun run dev
```

### With docker compose

**Just the mock + its dashboard (no config needed, pre-seeded):**

```bash
docker compose -f docker-compose.mock.yml up --build
# → mock HTTP  :9000
# → mock WS    :9001
# → UI         http://localhost:3100
```

The mock exchange boots with `MOCK_SEED=true`, so the default account is
pre-funded with USDC/USD/BTC/ETH and there's a two-sided book on
`BTC/USDC-perp`, `ETH/USDC-perp`, and `BTC/USDC-spot`.

**Full stack (trader + mock + both UIs + ClickHouse):**

```bash
docker compose up --build
```

Brings up `trader` (`:8080`), `mock-exchange` (`:9000` / `:9001`),
`ui` (`:3101`), `mock-exchange-ui` (`:3100`). ClickHouse's native TCP port
moves to `:9002` inside this compose to free `:9000` for the mock.

### Embedded NanoCode agent (optional)

The `nanocode` trader feature embeds the Rust SDK from
[gakonst/nanocode](https://github.com/gakonst/nanocode). It reads the same shared
`State` as strategies and sends `ExecutionRequest`s to the existing engine queue.
There is no MCP client/server in this path and no second Hyperliquid connector.
The existing MCP service remains available independently.

The pinned SDK requires **Rust 1.97+**. The default trader still uses the repository's
1.95 toolchain without compiling NanoCode. For example, with Rust 1.99.0 installed:

```bash
cargo +1.99.0 build --locked -p trader --features nanocode
# Configure ANTHROPIC_API_KEY securely in the process environment first.
RENGINE_CONFIG=config/config.toml \
RENGINE_AGENT_CONFIG=config/agent.example.toml \
  cargo +1.99.0 run --locked -p trader --features nanocode
```

No agent starts unless `RENGINE_AGENT_CONFIG` is set. Start from
[`config/agent.example.toml`](config/agent.example.toml), which has
`allow_trading = false` (read-only analysis, not simulated fills). The default
`provider = "claude"` uses an Anthropic API key. `provider = "codex"` uses a
dedicated ChatGPT device-login file specified by `codex_auth_file`; it never
discovers credentials from another session. The configured prompt runs in a fresh
session immediately at startup. After each decision, `interval_secs` is the fallback
deadline (default 600 seconds); model-set price/indicator conditions or an earlier
timer can wake the next decision sooner. It is **not invoked on every market tick**.
Decisions never overlap. The agent has its own OS thread and Tokio runtime, not
just another task on the crank's executor. It receives no live state handle:
a bounded request/reply channel asks the crank for an owned, account/market-scoped
snapshot. The crank copies and replies synchronously without waiting on the agent;
busy state, a full queue or a 250ms reply timeout returns a retryable tool error.
This is not a whole-State clone: wake polls copy only watched top quotes and exact
indicator values; order checks copy one market's depth/spec, scoped balances and
required indicators. Decision snapshots include scoped positions/orders, top quotes
and the indicator catalogue, but never strategy storage, EVM state or history.
Views move through the channel and into serialization without another deep copy;
sharing `Arc<RwLock<State>>` would reintroduce the live-lock dependency.
Serialization, model/file I/O and agent bookkeeping locks stay on the agent side.
Orders still return through the execution queue and existing admission gates.
Mock market reload discovery, persistence and connection preparation also run off
the crank; only the prepared reader installation returns to it. This is not a
globally lock-free or hard-real-time engine: snapshot copying costs crank time,
HTTP/MCP still access shared state, WASM execution remains inline, and legacy
execution/configuration paths can still await I/O. Responses
and action receipts are logged through tracing; model requests and decision time
are bounded. `max_model_requests` includes retries and compaction requests.

Snapshot copy cost uses the existing latency registry and ClickHouse `latency`
table: `agent_snapshot_copy_portfolio`, `agent_snapshot_copy_order`, and
`agent_snapshot_copy_wake`. Each records only view construction on the crank,
excluding queue wait, AI work, JSON serialization and reply delivery. Requests
skipped because state is busy or the caller has already cancelled do not count.
The normal background metrics drainer exports count/min/max/total in microseconds;
no per-copy logging or database I/O is added. Mean copy time is `sum(total_us) /
sum(count)`; `sum(total_us)` shows accumulated crank time spent copying over the
selected reporting period. Sub-microsecond samples round down to zero, and no
percentiles are available from these aggregates. Metrics appear only after this
binary is deployed and snapshots are requested, with ClickHouse metrics enabled.

For trade.xyz/HIP-3, use rengine's existing Hyperliquid reader with
`hip3_dexes = ["xyz"]` and subscribe to the desired native symbols (for example
`xyz:XYZ100`, `market_type = "perp"`). The agent uses **canonical rengine instrument
keys** from `/state`, typically `xyz100/usdc-perp`, not native exchange symbols.
Its account must already exist in the engine's `exchanges` configuration. Exchange
signing stays in the existing executor; no signing key is exposed to the model.

Four application tools are registered: `snapshot`, `place_limit_order`,
`cancel_order`, and `schedule_next`. No general shell, filesystem or browser tools are installed.
The Codex SDK additionally retains sandboxed JavaScript `exec`/`wait`, with no
filesystem or network access. Application tools are direct-only, not nested JS tools.
The snapshot includes allowed markets, that account's balances/positions/orders,
engine indicators, `snapshot_at_ms`, scheduling bounds, and the last wake reason/note.
This sends that data to the configured LLM provider.
With trading explicitly enabled, the host enforces the account/instrument scope,
positive and precision-valid amounts, fresh L2 data, limit-price distance,
per-order notional and a gross submitted-notional budget. Exact retries with the
same `request_id` return the original receipt without sending again.

Optionally configure `[component_builder]` with `url` and an operator-owned
`artifact_dir` to add `component_templates` and `build_component`. The agent can
author one Rust source file for a transformer (indicator producer) or strategy.
Compilation runs in the separate builder service, without a crank/manager lock.
Only `src/lib.rs` and fixed dependencies are submitted; model-supplied manifests,
paths and build scripts are not accepted. Source and compiled artifacts are saved
under unique directories for review. **Building does not execute, register or
activate code.** Activating arbitrary generated code is deliberately not exposed:
existing WASM execution is inline, and strategy/transformer outputs do not pass
through the agent's trading limits. A timed-out build may finish in the remote
builder, but cannot activate anything.

`api_base_url` can select an operator-trusted Anthropic Messages-compatible
endpoint for a local scripted-provider test. It receives the configured API key
and snapshot data; never take this URL from model output or untrusted input.

**Execution semantics and limits:** `queued` is not exchange acceptance or a fill.
Normal orders are limit IOC; reduce-only orders use the existing connector's
reduce-only behavior (GTC on Hyperliquid), so they may rest. Cancellation is limited
to this process's submitted client IDs. Timeouts/shutdown do not cancel already
queued orders, close positions, or remove resting orders. The gross budget counts
even rejected/cancelled orders and resets on process restart, as does deduplication;
it is not a persistent daily-loss, portfolio-exposure or leverage limit. Once it is
exhausted even exit submissions are blocked; manage outstanding risk through the
existing trader controls. There are no automatic stop-losses or profit guarantees.
Use a dedicated account, validate on a mock venue first, and keep real trading
disabled until the strategy and operational controls have been reviewed.

Offline tests run the real NanoCode loop against a scripted provider, without an
API key, external network requests, or real exchange execution (the builder test
uses a loopback HTTP fixture):

```bash
cargo +1.99.0 test --locked -p rengine-agent --features nanocode
```

### Isolated NanoCode mock stack

`deploy/compose.nanocode.yml` runs a separate trader, mock exchange, ClickHouse
and WASM builder. Its mock replicates the public `xyz:NVDA` and `xyz:TSLA` books;
the trader has **only a mock executor** and uses fake `demo_perp` funds. It shares
no production volumes or networks. Configure `ANTHROPIC_API_KEY` securely in the
host environment before starting it:

```bash
docker compose --env-file /dev/null -f deploy/compose.nanocode.yml up -d --build
```

Ports default to loopback: mock HTTP/WS `9110/9111`, trader `9113`, builder `9116`,
ClickHouse `9117`. `NANOCODE_BIND_ADDRESS` may select a trusted private interface;
these APIs have no application authentication and must not be exposed publicly.
The example agent has a 600-second fallback and a 30-second minimum idle cooldown,
with model-selected conditional wakes, a 10 USDC order
cap and 50 USDC process-lifetime submitted budget. Its build artifacts live in
the project-scoped `agent_artifacts` volume. The mock does not model IOC remainder
cancellation (it maps IOC to GTC), so this is not full Hyperliquid execution parity.

For Codex subscription authentication, run device login on the deployment host
from the repository root (requires the Codex CLI). Approve the displayed code in
your own browser; never paste tokens or `auth.json` into a chat:

```bash
umask 077
mkdir -p codex-auth
chmod 700 codex-auth
CODEX_HOME="$PWD/codex-auth" codex login --device-auth -c 'cli_auth_credentials_store="file"'
docker compose --env-file /dev/null -f deploy/compose.nanocode.yml \
  -f deploy/compose.nanocode-codex.yml up -d --build
```

The Codex overlay uses `config/agent.codex-mock.toml`, not the scripted provider.
Its prompt leaves direction and code generation to the model; holding is valid.
The private `codex-auth/` directory is excluded from Git and Docker build contexts,
mounted only into trader, and must be writable for automatic credential refresh.
Do not run another Codex process against the same file while trader uses it.
Stop trader before redoing login. No Anthropic key or exchange credentials are needed.

### Conditional self-scheduling

The system prompt teaches the agent to call `schedule_next` before finishing. One
call installs **up to 16 wake points**, evaluated as OR, plus an optional earlier
timer. For example (illustrative thresholds, not a trading recommendation):

```json
{
  "conditions": [
    {"kind":"price","instrument":"nvda/usdc-perp","side":"ask","op":"lte","value":"210"},
    {"kind":"price","instrument":"nvda/usdc-perp","side":"bid","op":"gte","value":"220"},
    {"kind":"indicator","name":"nvda_momentum","op":"gt","value":"2"}
  ],
  "after_secs": 120,
  "note": "Recheck entry, invalidation and current fills; a wake is not an instruction to trade."
}
```

- `gt`, `gte`, `lt`, `lte` compare decimal values. Price side means the observed
  best bid/ask on the configured venue, not the side of an order. Price instruments
  must belong to the host allowlist. Indicator names refer to current state keys.
- Each call **replaces the whole pending plan**. Any one condition or timer consumes
  the entire plan; re-arm in the next decision. Empty conditions and `after_secs:
  null` clear the conditional plan and retain the fallback. A note of up to 2048
  bytes carries the thesis into the next fresh session alongside the wake reason,
  matched condition and observed value. Plans/notes are in-memory, not restart-durable.
- All delays start **after decision completion**, including on errors. Host config
  `min_wake_secs` (default 30) prevents rapid repeated calls; `after_secs` must lie
  between this and `interval_secs` (default 600, maximum 86400). The model cannot
  disable/extend the fallback or change host risk limits. `initial_delay_secs`
  (default zero) can warm up indicators without AI calls after each startup.
- The agent's idle loop samples at `wake_poll_ms` (default 250, allowed 50–60000),
  requesting only watched quotes/indicator values, not an account or full-state
  snapshot. No provider call is made while waiting. Unavailable replies skip a sample; the timer and
  cancellation still work even without a reply from the crank. Missing keys,
  invalid books and stale/future-dated price books do not satisfy conditions.
  Indicators have **no native age metadata**: the agent must check producer freshness.
- These are sampled **level conditions**, not exact crossing/touch notifications.
  Already-true conditions fire after cooldown; a brief touch during inference,
  cooldown or between samples can be missed. For a conjunction, produce a combined
  signal in a reviewed WASM indicator. Wakes are not exchange stop-loss orders.

Example: a decision finishes at 12:00:20 and arms the above plan. Checks become
eligible at 12:00:50; an observed matching condition then wakes immediately, otherwise
the requested timer wakes at 12:02:20. With `after_secs: null`, the fallback is
12:10:20. Logs record the armed plan and actual wake reason. Stopping the agent does
not flatten exposure or cancel orders.

### Bounded one-day intraday paper trial

`config/runtime/agent.directional-sim.toml` and `deploy/compose.nanocode-directional.yml`
select the version-2 public-data paper portfolio. Its reviewed indicator source is
`config/strategies/directional_momentum.rs`: 49 five-minute observations, 30-minute
momentum, 1h/4h trend means, efficiency and volatility. Missing buckets/restarts
require a fresh four-hour warmup. Both long and short are allowed; neutral momentum
is not an exit. Intended holds are several hours, with fixed risk/target and a
12-hour age limit. These thresholds are a hypothesis, not an established edge.

The trial starts with exactly 1,000 fake USDC and targets about 50 USDC notional
per position. The host caps each submission at 60 USDC and gross submissions at
1,000 USDC; these are not a portfolio-risk or loss limit. Its AI budget is at most
48 decisions, eight provider requests each (384 maximum including retries), an
hourly fallback, and a 15-minute minimum cooldown. `max_decisions` must be paired
with `decision_budget_file` in writable persistent storage. Reservations happen
before provider calls, including failed decisions, and survive process restart.
Corrupt/unavailable storage stops AI; exhausting the budget does not stop the
market engine or close positions. Do not remove the budget file during a trial.

The separate mock-only `scripts/paper_trial.py` guard makes no model calls. It
persists the 24-hour deadline and position risk, uses executable bid/ask rather
than the mock's unreliable position mark, and **never stops the engine**.
Stale books, reconnects and indicator warmup pause entries and AI spending until
fresh data returns. A normal stop/target, opposite trend or age exit closes the
position and resumes the remaining trial. Unknown exposure/unsafe state ends
trading early; the 24-hour deadline also disables trading and flattens, but market
ingestion and the API remain available. Outages/ambiguous execution can delay cleanup;
this is not a guaranteed fill or host-failure kill switch. Run its offline tests
and verify the mock supports its snapshot/reduce-only contracts before deploying.
Its `--verify` mode reads private mock positions/orders and stored trial state.
The guard does not start trader or fund the account; deployment is operator-owned.

#### Reload without discarding warm indicators

The agent rereads its operator TOML **before the next decision**, never during a
turn. It also checks every two seconds while paused or in startup warmup. Only
prompt edits and instrument additions (up to 16 distinct instruments) are accepted;
credentials, model, account, limits, timers, permits and budget paths stay fixed.
Invalid edits retain the last good configuration and log a rejection. Reload does
not wake the agent, restart its initial delay, refund submitted notional, forget
request IDs, or reset the persistent decision budget. Existing wake plans and
position handoff notes are retained. Use atomic replacement inside `config/runtime/`;
Compose mounts the directory, not individual files.

Each `directional_SYMBOL` WASM instance owns one market's 49-sample window, configured
with `market = "symbol"`. **Do not redeploy or update the config of an existing
instance to add a market**: those operations reset its guest state. The sandbox
sync command refuses to replace an existing instance, including one with different
source/config. Changing indicator mathematics still requires a separately reviewed
migration and fresh warmup; ClickHouse's last output is not a rolling-state checkpoint.

Market additions are operator-controlled, not model-controlled:

1. Create `/var/lib/rengine-paper-trial/maintenance` on the sandbox. Verify the
   supervisor revoked its permit/health, requests drained, and private positions/orders.
2. Atomically append canonical instruments to `config/runtime/markets.json`, keeping
   existing entries. Mock replication polls `MOCK_REPLICATE_MARKETS_FILE`; collector
   and supervisor poll `RENGINE_MARKETS_FILE`. They preserve established feeds,
   caches, deadline and risk journals. Invalid edits pause entries, not the engine.
3. Once mock discovery exposes the additions, run `python3 -B scripts/sync_directional_markets.py`
   on xp15 to inspect the plan; add `--apply` to update the trader's public subscriptions
   and create **only missing** per-market instances. A short public-reader reconnect
   is possible, but the engine and existing WASM instances stay alive. Repeat runs
   are no-ops. This script is restricted to the existing fake-money sandbox endpoint.
4. Add the same instruments to the agent TOML, then verify advancing books, context,
   private barriers, per-market indicators, unchanged budgets/deadline and reload logs.
   Remove the maintenance marker only after those checks.

New markets warm independently. At least one eligible, ready market is required
for the portfolio permit; all subscribed books must still be fresh. The trial's
`require_directional_readiness` tool gate prevents entries into cold/stale/version-
incompatible markets independently of the prompt. Reduce-only exits do not require
indicator readiness. Removals are deliberately rejected, preserving observation
and exit coverage. The one-time migration from the bundled indicator needs a
controlled bootstrap; ordinary later additions do not restart the trader or mock.

The trial requires `trading_permit_file` in the shared artifacts volume: an
expiring 30-second permit blocks AI decisions and new agent entries if the guard
dies or pauses. Global `State.service_health` and `GET /state/health` expose health,
expiry and in-flight order requests. `PUT /state/health/{service}` accepts
`status` (healthy/degraded/paused), `message`, optional `account`,
`trading_enabled`, and `ttl_secs` (1..30); timestamps are server-generated.
An account-scoped unhealthy/expired lease blocks post/modify dispatch; cancellation
remains available. Cleanup blocks dispatch and waits for in-flight mock HTTP
executions to finish before direct cancellation/reduce-only closes. This is a
mock-specific barrier, not a settlement guarantee for asynchronous WS venues.
Keep this control API private, as with the existing trading/configuration API.

No web/news tools or model-generated component activation are enabled in this
trial. `scripts/directional_replay.py --self-test` and its candle replay provide
an independent fixed-policy approximation, not an AI backtest or profitability
claim. Replay costs are explicit assumptions and funding is not included.

## Multi-Tenant Platform

Rengine includes components for running as a multi-user platform:

- **WASM Build Service** - HTTP service that compiles user-submitted Rust code to WASM with a dependency whitelist

## Why It's Good

- **Sandboxed execution** - Strategies run in isolated WASM runtimes. A buggy strategy can't crash the engine or access other strategies' state.
- **Fuel metering** - Resource limits prevent runaway computations from blocking the system.
- **Zero-copy fast path** - The `UnsafePlugin` trait with `Pod` types eliminates serialization overhead for latency-sensitive strategies.
- **AOT compilation** - Pre-compiled `.cwasm` files load instantly with no JIT warmup.
- **Hot reloading** - Load, enable, or disable strategies at runtime via the HTTP API.
- **Multi-venue** - Unified interface across CEX and DeFi venues with a single shared state model.
- **Production-grade persistence** - DuckDB for local analytics, optional ClickHouse for distributed time-series storage.
- **Strict code quality** - Workspace-wide clippy nursery lints and Rust 2018 idioms enforced.

## License

MIT
