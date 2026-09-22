# Local analytics and ClickHouse export

All enabled engine analytics are committed to DuckDB before export. The crank
has no ClickHouse connection or availability checks. It awaits local analytics
writes; a separate Tokio task owns the ClickHouse client and reads committed
batches through the existing DuckDB actor.

```text
engine / metrics / execution records
                 |
                 v
       DuckDB analytics_outbox
                 |
     background Tokio exporter
                 |
       DuckDB analytics_delivery
                 |
                 v
       ClickHouse typed tables
```

This covers every `Record` variant: books, balances, trades, orders, positions,
exposure, indicators, strategy/transformer logs, latency/counter metrics,
storage, public trades, EVM transactions, Relay event history and calculated
Relay exposure snapshots. Source capture settings still control whether public
trades and L2 books are produced. Inventory target polling remains memory-only.

## Local commit and recovery

`Db::record_analytics` / `Db::analytics` always use the local durable writer,
even without `[db.clickhouse]`. Success means the DuckDB transaction committed;
it does not mean ClickHouse has received the records.

Relay recovery projections and the generic/typed analytic records commit in
one transaction. History is captured before mutable recovery rows are
collapsed, so intermediate versions survive. Coalescing preserves the original
batch timestamps. Source receipts remain gated on that transaction. Raw
`relay:kafka:row:*` CDC cache rows stay recovery-only.

Relay persistence uses a bounded 64-batch handoff. The crank waits for room
when local persistence falls behind. Other analytic writes await their local
commit instead of spawning detached in-memory buffers. Metrics use the same
writer and retain their sampled batch while local persistence is retrying.

Use a file-backed `duckDbPath` for restart durability. `:memory:` still works
for tests, but its pending analytics disappear with the process. Existing
recovery files acquire the outbox tables automatically. Historical recovery
projections from before this change are not a complete event journal and are
not automatically backfilled into ClickHouse.

## Export and retries

The exporter runs inside the same process and accesses DuckDB through its
single database actor. Do not run another writer process against the active
file.

On each `offload_interval`, the worker:

1. Initializes ClickHouse/migrations if needed. Failure leaves ingestion local
   and retries on a later tick; startup does not require ClickHouse.
2. Combines bounded pending chunks into immutable, single-table deliveries in
   a DuckDB transaction. Each delivery has a UUID, exact rows, order and timestamps.
3. Sends the oldest delivery with its UUID as `insert_deduplication_token`.
4. Deletes that delivery only after a successful server response. Each table
   is acknowledged separately. Failures and unknown outcomes retain the same
   delivery for retry, including across local restart.

The worker limits normal batches to approximately 5,000 rows / 4 MiB and handles
at most 64 deliveries per tick. A single larger record/chunk can exceed those
batch targets. Network/schema operations have a 30-second timeout. No
ClickHouse request runs on the crank.

Non-replicated MergeTree-family tables are initialized with
`non_replicated_deduplication_window = 100000`. This prevents duplicate blocks
on retries while the token remains in ClickHouse's deduplication history.
**Delivery is at-least-once, not an unlimited exactly-once guarantee.** If other
writers evict a token, or the destination loses its deduplication state, a retry
can duplicate rows. Replicated destinations have their own deduplication
settings; the tested destination is ClickHouse 25.8 with non-replicated tables.
Acknowledged deliveries are removed locally, so changing the destination does
not replay previously delivered history. Back up the local file if its pending
records must survive loss of the machine/disk.

Stopping the exporter is safe for already committed records: pending/claimed
batches remain on disk. Local transactions already submitted to the DuckDB
actor finish before it closes. Shutdown releases blocked producers; records
that never reached a local commit are not covered by this guarantee.

## Configuration and backlog

Existing `[db.clickhouse]` connection, `offload_interval` and `metrics_interval`
settings remain supported. Without a ClickHouse configuration, records stay
local and metrics are sampled every 10 seconds.

The local DB section uses camelCase field names:

```toml
[db]
duckDbPath = "/path/to/engine.duckdb"
analyticsMaxPendingBytes = 1073741824 # default: 1 GiB of pending serialized rows
savePublicTrade = true
saveL2Book = true
```

The new capture flags work without ClickHouse. If omitted, the old
`[db.clickhouse].save_public_trade` / `save_l2_book` values are used for backward
compatibility; otherwise the local flags take precedence.

When pending serialized payloads reach the limit, writers retain their current
batch and retry, applying backpressure rather than dropping it. An individual
batch larger than the entire limit is rejected explicitly: configure the limit
large enough for an ingestion batch. The limit measures pending payload bytes,
not total DuckDB file size, indexes, recovery tables, or WAL space. Exported
payload deletion does not necessarily shrink the database file immediately.
Without an exporter, reaching this limit intentionally stalls further analytics.

`DuckDb::analytics_status()` reports pending rows, serialized bytes, and the
oldest pending timestamp across both queue tables. The exporter logs a backlog
when work remains after a tick. For offline inspection after stopping the owner:

```sql
SELECT table_name, sum(row_count) AS pending_rows,
       sum(payload_bytes) AS pending_bytes, min(created_at) AS oldest_pending_at
FROM (
    SELECT table_name, row_count, payload_bytes, created_at FROM analytics_outbox
    UNION ALL
    SELECT table_name, row_count, payload_bytes, created_at FROM analytics_delivery
)
GROUP BY table_name;
```

Do not manually delete recovery state when clearing or exporting analytic queue entries.
Relay now has a separate [recovery compactor](relay-recovery-compaction.md) that
folds eligible exported history into an exact restart snapshot before pruning it.
Do not clear `analytics_delivery` after a failed request: its stable ID is needed
for safe retries.

## Validation

With Docker and the configured DuckDB 1.4.4 library environment:

```sh
RELAY_CLICKHOUSE_TESTS=1 cargo test -p rengine-db --lib \
  --test relay_tables_clickhouse --test relay_event_clickhouse
cargo test -p relay --lib persistence::tests
cargo check -p rengine-core -p relay-fleet
```

The tests cover file restart, immutable delivery IDs, exact i128 money and
nanosecond timestamps, full-queue backpressure, shutdown of blocked writers,
atomic Relay rollback, preserved historical timestamps, raw CDC filtering,
all non-Relay record categories, all typed Relay tables, a real failed HTTP
insert, lost acknowledgements on MergeTree and ReplacingMergeTree, and the
background worker catching up after restarting with a working destination.
Migration `0052_open_order.sql` fills a pre-existing missing table for the
`OpenOrder` record variant.
