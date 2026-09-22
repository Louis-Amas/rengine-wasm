# Local production observer

`relay-observer` runs the real Relay readers and recovery store with a loopback,
GET-only API. It rejects exchange configuration, execution credentials, market
readers, remote ClickHouse sinks, and an in-memory recovery database. It does not start
the fleet simulator, seed trading strategies, or expose MCP. Production
PostgreSQL sessions and transactions are read-only; local DuckDB is writable.
An optional `[db.clickhouse]` sink may write to a loopback HTTP(S) address
(`localhost`, `127.0.0.1`, or `::1`) for local inspection of production observations.
A background Tokio task applies migrations and exports committed DuckDB analytics
into the `relay_*` history tables there. The crank only writes locally, and an
unavailable ClickHouse does not prevent startup. Use a dedicated local ClickHouse
database. Remote sink addresses are rejected. See [analytics persistence](analytics-persistence.md)
for retry guarantees, pending-data limits and offline operation.

Use a private configuration outside the checkout, with a dedicated DuckDB file,
the existing solver wallet addresses, chain RPCs, and exactly one order source.
See [source settings and polling limits](relay-kafka.md) and
[`config/relay_example.toml`](../config/relay_example.toml) for the full schema.
PostgreSQL mode needs a network path to the database but no Kafka access.
Metadata (`currencies`, optionally `swap_currencies`) loads once at startup.

```sh
export RENGINE_CONFIG="$HOME/.local/state/rengine-prod-observer/prod-observer.toml"
cargo run --locked -p relay-fleet --bin relay-observer -- --check-db
cargo run --locked -p relay-fleet --bin relay-observer
```

`--check-db` validates configuration and reads metadata/order snapshots without
starting chain readers. RDS IAM uses the configured AWS profile. A PEM CA bundle
is supported, with certificate chain and hostname verification. Credentials
and RPC URLs belong in the private configuration, never a committed example.

For an HTTP-only EVM provider, omit `ws_url` or set it to an empty string in
`[evm_readers.<venue>]`. `block_poll_interval = "1s"` controls latest-head polling;
failed reads do not refresh the head. Normal EVM checkpoints still use pinned
Multicall3 calls. On a chain without Multicall3, set `rpc_balance_poll = true` in
`[relay.chains.<venue>]` to use direct pinned balance reads at the configured
block cadence. This costs more RPC calls. Solana/Eclipse use their existing SVM
reader; `balance_poll_interval` accepts subsecond intervals with a 50ms floor.
Configure the actual chain cadence: freshness expires after three block times,
so a slow or throttled provider must appear stale rather than widening the
chain's block time to conceal it.

The PostgreSQL evidence fetch worker is independent of database polling, with
at most 16 transaction reads in flight and a 10-second timeout per read. Normal
DuckDB projections use bulk staging inside a transaction; queued crank batches
are combined (up to 64 batches, stopping after 20,000 events) to amortize commit
cost without waiting for new events; reorg invalidations
flush earlier staged rows before archiving/deleting evidence. Source receipts
are still delivered only after the complete transaction commits.

With `http_api_port = 5190`, inspect:

```sh
curl -s http://127.0.0.1:5190/relay/summary
curl -s 'http://127.0.0.1:5190/relay/holdings?chain_id=8453'
curl -s 'http://127.0.0.1:5190/relay/executions?chain_id=8453'
curl -s http://127.0.0.1:5190/relay/coverage
curl -s http://127.0.0.1:5190/relay/exposure
curl -s http://127.0.0.1:5190/relay/targets
```

Quote URLs containing `?` in shells with glob expansion. Only GET requests
under `/relay/`, `/observer/coverage`, and `/observer/checkpoints` are allowed; even the exposure-reset
endpoint returns 403. Stop with Ctrl-C or SIGTERM to drain local persistence.
The fleet UI is a separate simulator; do not confuse its balances with this
production process.

Enable `[relay.targets]` with `poll_interval = "30s"` and `ttl = "90s"` to keep
Solver inventory targets in memory and follow PostgreSQL changes. It reuses the
metadata connection, runs bounded read-only queries, and never writes target
snapshots or their health markers to DuckDB or ClickHouse. The targets API includes
`fresh`, `last_poll_succeeded`, `last_poll_at`, and the last `snapshot` (including
`observed_at`/`expires_at`). Amounts are integer strings at `scale_decimals = 18`.
`--check-targets` performs one read and prints the snapshot without starting readers.
See [target semantics](relay-liquidity.md); `/relay/exposure` remains observed trade
flow rather than inventory-minus-target or expected pending ledger positions.

The same calculated observed trade-exposure view is committed to the DuckDB
outbox every five seconds. With ClickHouse configured, the background worker
exports it to `relay_exposure` after the configured offload delay. The
Rust rows use named `AssetExposureRow` / `HoldingExposureRow` structs with typed
asset IDs, wallets and exact amounts. ClickHouse stores their monetary values as
decimal strings. Each row is a complete snapshot: empty or partial snapshots
replace the preceding view rather than leaving old holdings looking current.
It contains no target amounts and is not an expected-inventory ledger.

```sql
SELECT recorded_at, complete, expires_at, stale_chains, error, assets
FROM relay_exposure
ORDER BY recorded_at DESC
LIMIT 1;
```

Expand the latest snapshot to one row per chain-specific asset:

```sql
SELECT recorded_at, complete, expires_at,
       tupleElement(asset, 1) AS chain_id,
       tupleElement(asset, 2) AS asset_id, tupleElement(asset, 3) AS net
FROM (
    SELECT * FROM relay_exposure ORDER BY recorded_at DESC LIMIT 1
)
ARRAY JOIN assets AS asset;
```

An empty result from the expanded query is not proof of zero exposure: inspect
the parent row's `error`, `complete`, `stale_chains`, `expires_at` and `recorded_at`.
The snapshot uses the exact same success/order-link/role/reset/freshness filters
and gas treatment as `/relay/exposure`. Summing raw historical movement rows is
not equivalent. Snapshot timing follows the engine loop; a busy or stopped
observer can produce delayed/stale rows, which must not be treated as current.

## Requested chains versus supported chains

The September 21, 2026 inventory contains 60 chains. The current adapters can
read 52 EVM chains and two SVM chains (Solana and Eclipse). Hyperliquid L1, XRP,
Lighter, Bitcoin, TON, and Tron require additional VM adapters. HyperEVM is a
separate supported EVM chain; it does not cover Hyperliquid L1.

An optional private JSON manifest passed through `RELAY_COVERAGE_FILE` is served
at `/observer/coverage`. Its `chains` array must include every requested chain
with a numeric `id`. Requested IDs without a configured balance policy are
added as empty, stale policies: global `complete` stays false, and no balances
are fabricated for unsupported chains. The manifest should contain only
sanitized names, IDs and coverage information, never RPC URLs or credentials.

The local trial config uses all solver addresses and the solver/token currency
lists provided by that inventory. Loading the wider metadata registry does
not mean every token in that registry has a balance checkpoint. RPC reachability
also does not establish trace/history support: inspect coverage gaps and stale
chains. `holdings` excludes stale chains, including when database source health
expires; an empty view is not proof of zero inventory.

This is a bounded observation trial. The PostgreSQL creation-time window is
persisted and rescanned, so query cost grows over time; restart preserves that
boundary. Timeouts and the order cap fail closed. For a new trial use a new
dedicated DuckDB file, retaining the old file for review. This process cannot
place hedges, and incomplete observations must not be treated as a complete
portfolio or a live hedge signal.

## Independent live validation

While the observer runs, verify a bounded sample of its EVM checkpoints with
an independent Python implementation:

```sh
uv run --no-project scripts/relay_validate_live.py \
  --config "$RENGINE_CONFIG" --samples 24
```

The checker takes one raw `/observer/checkpoints` snapshot, reads the recorded block from RPC, calls
`eth_getBalance` or ERC-20 `balanceOf` at that block, and compares exact raw
integers. ERC-20 decimals are read from the contract; native decimals come from
configuration. It verifies the configured chain ID and checks the block hash
before and after the read (and against the checkpoint hash, when recorded).
Reorgs/unavailable RPC history are inconclusive rather than passing. No
samples, any inconclusive result, or a mismatch produces a nonzero exit code.
The diagnostic endpoint includes stale checkpoints so their numeric correctness
can be checked independently of source freshness. A matching old checkpoint
does not establish a current balance; normal holdings/exposure views still
exclude stale chains.
The checker uses up to four workers and does not access PostgreSQL.

This checks sampled balances, not the whole Rust implementation. Also compare
sampled request IDs/status/leg hashes against the production order tables and
movement/gas amounts against receipts; test SVM snapshots with compatible slot
context. Restart on the same DuckDB file to verify recovery and deduplication.
The local fleet provides deterministic restart/reorg/failure checks without
production writes. A production trial additionally needs sustained freshness,
bounded local memory/persistence lag, and database/RPC load monitoring.

Database connections identify themselves as `rengine-relay-readonly` for
`pg_stat_activity` inspection. Read-only queries still consume production CPU,
I/O and network capacity. Metadata is a full startup read; order polls rescan
the growing session window, and only one poll is active at a time. Observe RDS
CPU, read latency/IOPS and connections rather than assuming SELECT is free.

Targets with missing or conflicting precision appear in `unresolved` with their
original `raw_amount`, source and reason. They do not acquire a guessed normalized
amount. The poll can be `fresh` while `complete` is false; valid targets remain
available. An unresolved target that is removed or repaired disappears on the next
successful poll. Neither resolved nor unresolved targets are persisted.

## Local recovery retention

[Relay recovery compaction](relay-recovery-compaction.md) runs every minute by
default, retaining at least 24 hours and a 256-block overlap. Only history with
a durable ClickHouse export receipt can be pruned. Open/unresolved work remains
local, and exact exposure/reconciliation carries support restart without
querying ClickHouse. No production observer is started by the compaction tests.
