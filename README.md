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

Strategies also read the Relay tracking ledger (balances pinned to a block,
executions, orders, reconciliations, exposure) through `strategy_api::relay`;
see "Strategy access" in `docs/relay-tracking.md`.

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
