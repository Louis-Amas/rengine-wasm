# Relay recovery compaction

Exporting analytics already deletes their DuckDB outbox payloads. This compactor
also removes eligible old **observed-ledger recovery rows**, so finalized orders,
executions, movements and historical balance checkpoints do not all remain local
forever. ClickHouse retains the exported history. PostgreSQL inventory targets
remain memory-only.

## Defaults and eligibility

```toml
[relay.compaction]
enabled = true
interval = "60s"
retain_for = "24h"
retain_blocks = 256
```

Configuration requires at least a one-second interval, one-hour retention and
256 blocks. Compaction runs in the engine's local maintenance branch; network
export remains exclusively in the separate Tokio ClickHouse worker.

An execution can be folded only when:

- Its finality is `final`, its status is known, and its timestamp is older than
  `retain_for`. Unknown timestamps, provisional/reorged executions and evidence
  gaps remain local.
- Its block is at or before an old **exported** checkpoint, and at least
  `retain_blocks` behind every current holding checkpoint on that chain. For
  tracked EVM wallets, it must also be behind each persisted activity cursor's
  restart overlap. Missing scan cursors prevent chain-history pruning.
- Its movements have retained opening/current balance evidence.
- The current versions of the execution, its movements and associated terminal
  orders have all been acknowledged by ClickHouse. A pending leg, active order,
  order-scoped gap, missing cross-chain leg or unexported version protects the
  connected order and executions. Exported old terminal orders with no legs can
  be removed too.

Parent and entry timestamps both contribute to an order's retention age.
Original opening and latest checkpoints are retained. Intermediate checkpoints
are deleted only when exported and older than the time/block boundaries; each
pass removes at most 10,000 candidates per chain and subsequent passes continue.

## What stays local and how restart works

A versioned singleton `relay_recovery_snapshot` stores exact `Amount` values per
holding: covered movement sum/count for reconciliation, and trade-only flow for
exposure, with the applicable exposure reset. It also stores per-chain compacted
boundaries and the count of archived requests lacking expected-inventory
operations. These are recovery carries, not new ClickHouse analytics tables.

The engine first waits for a FIFO persistence barrier. It then prepares the
snapshot while the crank is not applying new actions. A single DuckDB
transaction checks the previous snapshot generation, exact row contents,
retained checkpoints and export receipts, writes the next snapshot, and deletes
the corresponding recovery rows. Only after commit does memory install the same
snapshot and remove the same orders/executions/movements.

A crash before commit leaves the previous snapshot and rows. A crash after
commit recovers the new snapshot and remaining rows, even if memory was never
updated. Startup loads the snapshot before replaying the tail. It needs no
ClickHouse connection to recover balances, exposure, reconciliation or source
cursors. New exposure resets exclude older carried flow while preserving
reconciliation's original opening and covered amount.

Kafka's raw parent/entry cache rows for removed requests are deleted in the same
transaction. The live projection notices the new generation and drops those
cached rows; **partition offsets are retained**. PostgreSQL startup can skip old
terminal rows replayed by its historical observation window. A newer entry or
parent update is processed normally. This assumes source update timestamps are
monotonic: an inserted/changed historical row backdated to before the compacted
window cannot be distinguished from bootstrap replay without archive lookup.

`relay_export_receipt` links each current recovery row to its analytics enqueue
sequence. `analytics_export_progress` advances only after **all tables** in a
frozen delivery group are acknowledged. A single successful typed-table INSERT
is insufficient. An updated unexported row replaces its old receipt and cannot
be deleted using acknowledgement of the previous version.

## Corrections and limits

Recent reorgs use the existing replay path. A reported reorg, unknown execution,
late live order or checkpoint crossing a compacted boundary sets a persistent
`relay:compaction:error` and blocks usable trade exposure. Reconciliation gains
an accounting caveat. The engine does not silently add old evidence twice.
A correction beyond that boundary requires rebuilding from archived evidence;
automatic ClickHouse archive replay is **not** implemented in this PR. Do not
clear that error cursor to pretend recovery succeeded. Finalized-chain evidence
is assumed immutable unless a reorg/correction is reported.

Compaction is disabled for states with an active internal-credit or expected-
inventory journal, whose replay requirements differ. Those journals, claims,
coverage and invalidated-evidence archives are not compacted here. Legacy rows
without export receipts stay local; this change does not invent proof that
historical data was delivered. Outstanding/uncertain work can still grow, so
this is **not a hard cap on the whole database**. The existing 1 GiB default
pending-analytics limit only bounds serialized pending payloads. PostgreSQL's
fixed observation window and `max_orders` source limit are unchanged.

Order/execution list endpoints show the retained tail after compaction; use
ClickHouse for historical browsing. Aggregate exposure and reconciliation still
include compacted history. Retention does not delete ClickHouse rows.

After commit, the actor issues `CHECKPOINT` to reclaim reusable DuckDB space.
A maintenance failure is logged without undoing or hiding the committed
snapshot. File size need not shrink immediately: DuckDB only partially reclaims
deleted row groups during checkpoints. See [DuckDB's checkpoint documentation](https://duckdb.org/docs/stable/sql/statements/checkpoint).

## Validation

On macOS with the project's DuckDB library installed and Docker running:

```sh
export DUCKDB_LIB_DIR="$HOME/.local/duckdb/1.4.4"
export DUCKDB_INCLUDE_DIR="$DUCKDB_LIB_DIR"
export DYLD_LIBRARY_PATH="$DUCKDB_LIB_DIR"
export DYLD_FALLBACK_LIBRARY_PATH="$DUCKDB_LIB_DIR"
export DOCKER_HOST="unix://$HOME/.docker/run/docker.sock"
RELAY_CLICKHOUSE_TESTS=1 cargo test -p rengine-db --lib \
  --test relay_tables_clickhouse --test relay_event_clickhouse
cargo test -p relay --lib
cargo test -p rengine-types --lib
cargo test -p rengine-config --lib relay::tests
cargo check -p rengine-core -p relay-fleet --all-targets
```

Tests cover exact exposure/reconciliation across file reopen and abrupt process
exit, new trades and exposure resets, partial exports, stale plans and row
versions, pending/active/gapped/cross-chain/legacy retention, embedded fees,
activity-cursor overlap, raw CDC cleanup with offsets preserved, repeated prune
cycles, snapshot version rejection, recent/deep reorgs and late evidence. A real
ClickHouse 25.8 container verifies that local pruning preserves the archived
order and movement counts. Container tests require `RELAY_CLICKHOUSE_TESTS=1`;
without it they return early. All containers use disposable test data.
