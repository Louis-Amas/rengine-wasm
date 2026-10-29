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
`allow_trading = false` (read-only analysis, not simulated fills). This first
integration uses NanoCode's Claude backend with an Anthropic API key; it does not
discover or reuse local subscription logins. The configured prompt runs in a fresh
session, followed by `interval_secs` of sleep. Decisions never overlap. Responses
and action receipts are logged through tracing; model requests and decision time
are bounded. `max_model_requests` includes retries and compaction requests.

For trade.xyz/HIP-3, use rengine's existing Hyperliquid reader with
`hip3_dexes = ["xyz"]` and subscribe to the desired native symbols (for example
`xyz:XYZ100`, `market_type = "perp"`). The agent uses **canonical rengine instrument
keys** from `/state`, typically `xyz100/usdc-perp`, not native exchange symbols.
Its account must already exist in the engine's `exchanges` configuration. Exchange
signing stays in the existing executor; no signing key is exposed to the model.

Only three native tools are registered: `snapshot`, `place_limit_order`, and
`cancel_order`. No shell, filesystem, browser or default coding tools are installed.
The snapshot includes allowed markets, that account's balances/positions/orders,
and engine indicators. This sends that data to the configured LLM provider.
With trading explicitly enabled, the host enforces the account/instrument scope,
positive and precision-valid amounts, fresh L2 data, limit-price distance,
per-order notional and a gross submitted-notional budget. Exact retries with the
same `request_id` return the original receipt without sending again.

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
API key, network requests, or real exchange execution:

```bash
cargo +1.99.0 test --locked -p rengine-agent --features nanocode
```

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
