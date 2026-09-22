# Local Relay observer monitoring

The production-data observer remains a Rust process with read-only PostgreSQL
and chain access. Monitoring writes only to its dedicated local ClickHouse.
The observer and monitor were restarted on September 22 at 17:34 Paris time
with the latest metrics build. They run continuously with no stop timer.
The existing recovery and ClickHouse data were preserved during this restart.
See [producers and full state](relay-producers-and-state.md).

## Dashboards

The September 22 local installation serves Grafana at `http://127.0.0.1:5191`:

- `/d/relay-ledger`: order status/routes, clickable request investigation, transaction
  legs and evidence, exact wallet movements, per-asset inflow/outflow/net, and
  unresolved evidence gaps.
- `/d/relay-balances`: one repeated chart per Relay currency ID with nonzero
  observed holdings; one line per chain, summed across configured solver wallets.
- `/d/relay-performance`: process/API availability, API latency, pipeline timing,
  per-chain RPC timing/errors, pending export rows/bytes/age, CPU, memory, disk,
  coverage and freshness.

Grafana is bound to loopback, with anonymous Viewer access and a SELECT-only
ClickHouse user. Admin credentials and provisioning are private under
`~/.local/state/rengine-prod-observer/grafana/`. Docker containers are
`rengine-prod-observer-grafana` and `rengine-prod-observer-clickhouse`.
The installed Grafana image is 13.2.2, pinned to digest
`sha256:ac461fb352abc50da10a51c7d02462e9c05488f11f53f14b3ad79a8145f638a0`.
Dashboard sources are in `deploy/grafana/dashboards/relay-observer/`.

### Balance semantics

The monitor samples `/observer/checkpoints` every 10 seconds. It uses the
private `/api/relay/chains` inventory's currency IDs and contract/mint addresses
to group tokens, not symbol matching. Wrapped and native currencies remain
separate when Relay assigns distinct IDs. The stored amount is the exact sum
of each configured wallet's most recent checkpoint; it is not a synchronized
cross-wallet block snapshot, trade exposure, or a USD valuation.

`observer_balance_snapshot.balance` is an exact decimal string. A missing
wallet makes the whole chain/token total NULL rather than a partial sum or zero.
Zero balances are retained. Charts convert to floating point only for display.
Stored snapshots include expected/observed wallet counts, completeness, pinning,
oldest observation time and freshness at three configured block times.

The default view shows **last observed** balances, including stale values.
Use **Fresh only = Yes** to show gaps for stale observations. The coverage table
shows data age explicitly. Reload the dashboard to discover newly observed tokens.
Balance freshness alone does not establish order-source health or complete
transaction history; consult the performance dashboard for those signals.

## Metrics and collection

Rust timings use the existing durable `latency` table, in microseconds:

- `relay|<chain_id>|head_poll`, `head`, `multicall`, `balances`, `activity`,
  `execution` measure complete reader operations, which may contain multiple RPCs.
- `relay|postgres|snapshot`, `targets`, `durable_receipt` distinguish database
  reading from the wait for local durability.
- `relay|persistence|commit`, `analytics|local_commit`, `claim`, `acknowledge`,
  `analytics|clickhouse|<table>` identify storage/export costs.
- `crank_loop` and `handle_changes` measure engine work; `state_publish` isolates
  immutable snapshot publication. `analytics|writer|commit` measures the background writer.
- `gauge|crank|incoming_batches`, `gauge|crank|pending_actions` and
  `gauge|analytics|writer|queued_batches` expose the new queue stages.
- Observer health separates `tracking_only` and `order_source_healthy`; balance
  freshness no longer implies that the order producer is healthy.

`counter_metric` contains cumulative `|ok`, `|error`, `|cancelled` and
`|not_found` counts. A timeout cancelling an instrumented future is counted.
Counts reset when the Rust process restarts; do not sum cumulative samples.
`gauge|` names are last-value samples: use `argMax(count, recorded_at)`, including
zero values. The exporter records pending rows/bytes, oldest pending age and
last export/status-sample timestamps. A stale status sample is unknown, not an
empty queue. The original durable latency rows provide interval count/mean/min/max.
The independent histogram collector additionally provides p50/p90/p95/p99.

Read-only `/observer/health` exposes chain freshness/coverage counts and
`/observer/metrics` exposes current counters/gauges independently of export.
`scripts/relay_monitor.py` samples those routes plus inventory targets, local
process resources, and ClickHouse health into `observer_monitor`. This separate
path makes export failure visible even when Rust metric deliveries are delayed.
It does not query production PostgreSQL or send chain RPCs.

```sh
uv run --no-project scripts/relay_monitor.py \
  --config "$HOME/.local/state/rengine-prod-observer/prod-observer.toml" \
  --pid-file "$HOME/.local/state/rengine-prod-observer/observer.pid" \
  --chains "$HOME/.local/state/rengine-prod-observer/chains-current.json"
```

Run only one monitor instance. PID files are `observer.pid` and `monitor.pid`;
logs are `observer.log` and `monitor.log`. `monitor-status.json` contains the
latest result. Failed monitor inserts spool locally for retry; these monitoring
tables use ReplacingMergeTree (read `FINAL` when exact duplicate elimination is
needed). Monitoring is observational and is not an accounting recovery source.

Install the views in `scripts/relay_monitor.sql` against the local database, then:

```sql
SELECT * FROM observer_latency_5m ORDER BY worst_ms DESC;
SELECT * FROM observer_current WHERE metric = 'engine_metric' AND startsWith(label, 'gauge|');
SELECT * FROM observer_export_freshness;
SELECT * FROM observer_checkpoint_freshness ORDER BY worst_age_ms DESC;
```

Healthy API response times do not prove that persistence is current. Compare
checkpoint age, durable source receipts, last exported timestamps, and backlog
sample age. Inventory/trace gaps and throttled providers remain visible even
when balances match. PostgreSQL polls now read bounded change pages from both
orders and their entries, with persisted timestamp/request-ID positions and a
10-second overlap. A bounded rotating historical sweep recovers late commits
outside that overlap. Ordinary change observation no longer waits for the
entire observation window to be scanned. A complete historical sweep still
takes longer as retained history grows; this is eventual replay, not CDC.

Delta discovery freezes its upper timestamp until a page range is exhausted
and advances in at most 60-second windows after downtime. The recovery cursor
is emitted after its corresponding order actions and becomes durable before
the next poll. Failed reads do not advance it. Observer ingestion waits for
writer queue capacity before applying another action frame, while shutdown
and commands remain responsive. A closed writer remains a fatal error.

## Validation

```sh
uv run --no-project scripts/test_relay_monitor.py
cargo test -p rengine-metrics --lib
cargo test -p rengine-types -p relay --lib
RELAY_CLICKHOUSE_TESTS=1 cargo test -p rengine-db --lib \
  --test relay_tables_clickhouse --test relay_event_clickhouse
```

Use the machine's DuckDB library environment described in `relay-observer.md`.
The local run additionally uses development-profile optimization level 2 for
`rengine-types`, `rengine-db` and `relay`; its timings are measurements of this
local build, not production-host benchmarks.

## Percentiles and 10-second exports

`/observer/metrics` exposes non-destructive cumulative operation histograms and
an identity that changes on process restart. Each operation records one sample,
including failed/cancelled timed operations. Disjoint histogram buckets round
upward by at most 3.125%, with exact integer microseconds through 64us; memory
per metric is bounded by the fixed bucket space. Running operations enter the
histogram when they finish or are cancelled.

The monitor differences buckets every 10 seconds into
`observer_latency_histogram`, independently of the engine outbox. First polls
and process restarts establish a baseline. Missed polls are included in the next
successful interval, whose `window_start` records the longer period. A crash
before collection can lose the uncollected interval. Repeated insert attempts
are deduplicated by reading `FINAL`.

Grafana merges bucket counts using ClickHouse `quantileExactWeighted`; it never
averages interval percentiles. The displayed percentile is an approximate upper
bound because durations are bucketed. The summary table includes sample counts,
maximum bucket bound, and sample age. p99 with very few samples is noisy. Old
mean-only history cannot be backfilled into valid percentiles.

The local configuration uses 10-second metric snapshots, a 10-second export
scheduler, a 10-second independent monitor interval, and 10-second dashboard
refresh. Under load, a delivery pass can exceed 10 seconds; this is scheduling
cadence, not a delivery-latency guarantee. PostgreSQL and chain polling cadences
are separate.

## Restarting a saved PostgreSQL observation window

`relay.postgres.snapshot_timeout` bounds the whole paginated read (default 25s;
allowed 1s–300s). Individual PostgreSQL statements remain limited to 10s.
The September 22 restart uses 250-row pages and a 180s snapshot deadline because
the saved window has grown during the pause. This preserves the recovery window;
it does not make the order source fresh when its observations exceed the health
TTL. Source freshness and balance freshness remain separate metrics.

## Expanded performance and health instrumentation (22 September)

The expanded dashboard and instrumentation are implemented in this working tree.
They are deployed to the private observer installation. The September 22 17:34
Paris restart loaded the full metadata registry: 149,879 currencies rows in
6.294s and 2,690 swap-currency rows in 0.301s. The original 10-second PostgreSQL
statement timeout and 25-second metadata deadline remain unchanged. The
experimental token filter and cursor paging were removed, preserving metadata
for decoding unconfigured tokens. Earlier full `psql` transfers stalled in
`ClientWrite`; a later full transfer succeeded. The underlying connection
problem was not conclusively identified.

Live verification confirmed advancing orders/checkpoints, durable commits,
queue/task/query metrics, fresh ClickHouse samples, and successful Grafana
queries for all 81 performance panels. 80 returned data; the export-failures
panel had no samples. Verification used Grafana’s data-source query API because
desktop/browser screenshot access was unavailable.

Reorg-specific monitoring is excluded, as requested. Existing reorg handling is
unchanged. The dashboard is generated by
`uv run --no-project scripts/build_relay_performance_dashboard.py`.

| Area | Added visibility |
|---|---|
| Balance RPCs | Per-chain multicall and direct-read p50/p90/p95/p99, with chain names. Separate pinned/unpinned attempts, fallback/retry counters and multicall subcall errors. |
| RPC health | Completion/error/cancellation rates, explicit execution timeouts, rate-limit indications, operation counts and per-chain sample counts. |
| Blocks | Header timestamp to local receipt, receipt to reader processing, processed height and gaps between processed heights. Gaps may be coalescing or missed notifications; they do not prove missing balance records. |
| Holdings | Every configured wallet/token, including missing holdings; current age, configured TTL, pinning and per-chain completeness. |
| PostgreSQL | Separate parent-query, entry-query, decoding and mapping timings; returned row counts, changed order counts, accepted snapshot age, last successful query and changed-record source timestamp age. |
| Transactions | Fetch queue count/oldest age, per-chain pending counts, retries and terminal failures. Separate fetching/response handling and evidence derivation timings. |
| Crank | Actual enqueue-to-processing duration, per-action-type application time, batch size, throughput and snapshot publication. |
| Queues | Crank and writer pending batches, oldest age and allocation-size estimates. Queue scans run in the monitoring API, not in crank. |
| Persistence | Queue wait, record encoding, DuckDB transaction duration, events/rows committed and encoded bytes. |
| ClickHouse | Per-table delivery percentiles, delivery errors, row/byte throughput, durable backlog count/bytes/age and last export timestamp. |
| End-to-end | Each persisted checkpoint's original observation timestamp is used at publication, successful durable commit and successful ClickHouse delivery. These are independently measured durations, never sums of percentiles. |
| Runtime | Task lifecycle/progress, Tokio timer scheduling delay, CPU/RSS, free disk, database/WAL size and signed growth rate. |
| Evidence quality | Repeated/no-change actions, rejected older checkpoints, conflicting execution evidence, coverage-gap updates and execution evidence gaps. No new reorg counters or panels. |

### Reading the new measurements correctly

- `ChangeBatch` is a **runtime-only** action envelope. Its monotonic timestamp and
  queue ticket never enter the persisted ledger or the WASM action protocol.
  Crank still processes at most 128 actions per frame. It does not encode records
  or await a database commit for monitoring.
- Queue byte gauges are **allocation estimates** for queued action/event/record
  vectors. They exclude nested heap allocations. Exact serialized outbox bytes
  remain available separately; calculating those bytes inside crank would add
  the heavy work this design avoids.
- PostgreSQL row counts mean rows **returned by the queries**, not physical rows
  scanned by the server. No extra EXPLAIN queries are sent to production.
- Source timestamp age excludes startup replay and uses the latest parent/entry
  update timestamp for each changed order. It is not a PostgreSQL commit/CDC
  watermark. Quiet periods have no new latency samples.
- End-to-end checkpoint timings start at the checkpoint's `observed_at`, not at
  the original on-chain state change. Direct readers stamp their read round;
  the multicall adapter stamps response decoding. Reobserving the same block
  retains the original freshness timestamp. Those values measure observation
  age at each stage; head detection and RPC timings explain the earlier stages.
- ClickHouse delivery throughput counts successful delivery attempts; replay
  after an acknowledgement failure can count a delivery again. It is not a
  distinct-business-event counter.
- Error classification recognizes timeout/rate-limit indications in error text.
  The original operation error/cancelled counts remain authoritative; absence
  of a recognized rate-limit indication is not proof there was no throttling.
- A running task can still be stuck. Compare lifecycle, progress age, current
  queue age and last operation-start/success timestamps. Normal cancellation or
  shutdown is recorded as stopped, not automatically labelled a crash.
- Percentiles use cumulative histogram deltas and sample weights. Counter rates
  use actual elapsed collection time. A process restart establishes a new
  baseline. Missing data stays missing. p99 with few samples is weak evidence;
  the all-stage table and per-chain RPC table include sample counts.
- The old export-freshness panel is now **Newest stored records — not export
  delay**. Exposure displays `disabled in tracking-only mode` with no age alarm
  when a recent mode sample confirms that mode. Missing/stale mode telemetry is
  explicitly `unknown`.

### Validation of the expanded monitoring

Workspace/all-target compilation and offline ClickHouse query validation were
run. Collector tests cover restart baselines, elapsed-time rates, stale wallets
and missing holdings. Rust tests cover queue-ticket lifetime, persistence
ordering/backpressure and checkpoint timestamp extraction.

The large-history offline crank benchmark, with this instrumentation, measured
1,000 batches of 128 actions against 50,000 initial transactions:
**p50 1.654 ms, p90 1.988 ms, p99 2.438 ms**, maximum 4.573 ms. This is a local
measurement with selected crates optimized, not a live-production SLA.

Five existing Solana tests need a localhost RPC server and cannot bind a socket
inside this session's sandbox. They were reported separately and excluded from
the subsequent offline test run; they were not counted as passing.

## Ledger and orders dashboard

`/d/relay-ledger` is generated by
`uv run --no-project scripts/build_relay_ledger_dashboard.py`. Click a request ID
to follow its exported status history, current legs, transaction receipts and
wallet movements. Chain filters apply to orders by either endpoint and to
transactions/movements by their own chain. Wallet and Asset affect movement
panels only. Freshness, source-health and unresolved-gap panels remain global.

Queries take the latest exported row per identity at the selected range end.
Order legs must belong to that exact order emission, so removed legs do not
survive as stale entries. Order/transaction overviews select identities updated
within the time range. Movement totals select identities first observed within
the range and exclude evidence invalidated at or after their latest emission.
Selecting a request includes its available history up to the range end.

Amounts use Decimal256 arithmetic and are displayed as exact decimal strings,
grouped separately by chain and asset. Tracked-wallet transfers may contribute
both inflow and outflow; fees/wraps are included in observed flow. This is not
P&L or balance reconciliation. The observer remains tracking-only.

The 22 data queries were verified through Grafana's ClickHouse datasource,
including overview and a real request drill-down. Dashboard provisioning
refreshes every 10 seconds; no observer or collector restart is required.

## Incremental polling deployment — 2026-09-22

The final observer restarted at 16:22:45 UTC and became ready at 16:23:21.
One observer and one existing collector were retained, with no stop timer and
no data reset. The full currencies transfer also passed a separate read-only
repeatable-read `psql` test under the unchanged 10-second statement timeout
(149,885 rows, 3.98 seconds for the SELECT).

After restart catch-up, a one-minute ClickHouse histogram window measured
changed-order source age at p50 7.47s, p90 12.06s, p99 15.47s (1,571 samples).
Snapshot duration was p50 5.64s, p90/p99 9.96s (nine samples). Individual fresh
Grafana points reached p50 4.59–5.24s; network/query variation remains visible.
These are short-run observations, not latency guarantees. Normal polls read
500 orders, with bounded historical replay sharing the projection page.

Twenty core tests and the Docker PostgreSQL regression passed, including
writer backpressure, independent entry changes, late commits, query failure,
paging and restart recovery. Post-deployment checks confirmed advancing
orders, movements, checkpoints and durable commits, fresh ClickHouse exports,
and all 81 performance / 22 ledger datasource queries without errors. The
export-failures panel was empty, and order history requires a selected request.
Some chain RPC/coverage gaps remain; PostgreSQL health does not imply every
chain or holding is fresh. Grafana checks used its datasource API.
