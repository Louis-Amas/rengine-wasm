# Orderbook Persistence for Backtesting

**Status:** design locked, implementation deferred. The live L2 pipeline
(`L2DepthRegistry` → `Action::SetOrderbook` → `state.orderbooks`) is in
place. Persisting those snapshots to DuckDB for replay is the next step.

This doc captures *what to persist*, *how often*, and *in what shape* —
so whoever picks this up doesn't have to re-derive the tradeoffs.

---

## What backtesting needs from the book

Four workloads, in order of priority:

1. **Point-in-time reconstruction.** "What was the book for
   `binance-perp | eth/usdt-perp` at `T = 2025-04-22T14:03:12.500Z`?"
   One row per snapshot keyed by `(venue, instrument, received_at_ms)`
   covers this for any schema.
2. **Slippage / fill simulation.** Walk the top N levels to compute the
   induced price of a hypothetical order — same math as
   `OrderBook::induced_price` at `crates/types/src/book.rs`. Needs *all*
   N levels, not just top-of-book.
3. **Sequence fidelity.** Replay must preserve the exact order the live
   strategy would have seen. Wall-clock time isn't enough — WS messages
   can arrive out of order. Persist the publisher-side `sequence` that
   the live pipeline already mints
   (`crates/non_wasm_types/src/lib.rs:L2DepthRegistry`).
4. **Cross-market joins.** Basis / triangular strategies need books from
   multiple venues at the same instant. DuckDB's `ASOF JOIN` handles this
   cleanly if `received_at_ms` is indexed and monotonic.

---

## The schema decision: arrays per snapshot

Three shapes considered:

| Shape | Write cost | SQL-native | Storage | Verdict |
|---|---|---|---|---|
| **Blob per snapshot** (borsh `Vec<Level>`) | fastest | no — opaque to SQL | medium | Only if every backtest runs in Rust |
| **Level-per-row** (40 rows per snapshot) | slowest | yes — everything is a column | compresses well but row count explodes | Rejected: ~2.6 M rows/day/market at 100 ms cadence |
| **Arrays per snapshot** (`bid_prices DECIMAL[]`, …) | fast | yes via `UNNEST` / `LIST_EXTRACT` | best | **Picked** |

DuckDB supports array types natively; they're queryable, compact, and
keep the row count tied to the snapshot count rather than the level
count.

### Target schema

```sql
CREATE TABLE orderbook_snapshots (
    received_at_ms BIGINT NOT NULL,
    venue          TEXT   NOT NULL,
    instrument     TEXT   NOT NULL,
    sequence       BIGINT NOT NULL,
    bid_prices     DECIMAL(38, 18)[],
    bid_sizes      DECIMAL(38, 18)[],
    ask_prices     DECIMAL(38, 18)[],
    ask_sizes      DECIMAL(38, 18)[],
    PRIMARY KEY (venue, instrument, sequence)
);

CREATE INDEX idx_orderbook_lookup
    ON orderbook_snapshots (venue, instrument, received_at_ms);
```

Arrays are aligned: `bid_prices[i]` pairs with `bid_sizes[i]`; index 0
is the top level (best bid / best ask). Length matches the configured
max depth.

---

## The cadence knob matters more than the schema

Raw 100 ms diffs at 20-level depth work out to roughly:

- ~864 K snapshots/day/market
- ~2 KB/snapshot once the array compresses → **~1.5 GB/day/market**
- Three markets (Hyperliquid ETH spot + perp, Binance ETH spot + perp)
  → **~5 GB/day** of orderbook data alone

That's affordable but wasteful for most strategy backtests. Two
throttles are proposed:

1. **`orderbook_sample_ms`** — minimum interval between writes per
   `(venue, instrument)`. Default `100` (every update). Set to `500` or
   `1000` for most strategy work; drop to `0` only when measuring
   microstructure.
2. **`orderbook_dedup_on_sequence`** — skip writes where the top N
   levels didn't actually change between snapshots. The sequence still
   advances (so we know we didn't lose frames), we just don't waste a
   row.

Throttling in the engine, not post-hoc in SQL: the write never happens
if the sample-interval check fails, which keeps DuckDB out of the
critical path.

---

## Config surface

A single gate on the DB config plus two tuning knobs:

```toml
[db]
save_orderbook          = false     # default off — opt-in
orderbook_sample_ms     = 100       # 0 = every update
orderbook_dedup_on_seq  = true
```

The max depth doesn't need a separate flag — it follows
`L2DepthRegistry::max_depth` (default 20). If a caller wants deeper
history they bump the registry; the writer just serialises whatever the
registry emits.

---

## Where the write hook lives

One place: `Engine::handle_set_orderbook` in `crates/core/src/engine.rs`.
The `Action::SetOrderbook(venue_key, book)` match arm already runs
once per registry update — that's the natural hook.

```rust
// Pseudocode — actual impl pending.
if self.save_orderbook {
    let key = (&venue_key.venue, &venue_key.instrument);
    let now_ms = book.received_at_ms;

    let throttle_ok = self
        .last_orderbook_write_ms
        .get(key)
        .map_or(true, |prev| now_ms - prev >= self.orderbook_sample_ms);

    let dedup_ok = !self.orderbook_dedup_on_seq
        || self.last_orderbook_seq.get(key) != Some(&book.sequence);

    if throttle_ok && dedup_ok {
        records.push(Record::Orderbook(OrderbookDb::from(&venue_key, &book)));
        self.last_orderbook_write_ms.insert(key, now_ms);
        self.last_orderbook_seq.insert(key, book.sequence);
    }
}
```

`Record::Orderbook` is a new variant alongside `Record::TopBook`. The
DuckDB batch path in `crates/db/src/duckdb/` already knows how to fan
records out to per-table inserters — add one more alongside `trades`,
`market_selection`, etc.

---

## Replay path (for reference)

Nothing to build yet, but the reader side is a one-liner:

```sql
-- Latest book for a market at time T:
SELECT *
FROM orderbook_snapshots
WHERE venue = ?
  AND instrument = ?
  AND received_at_ms <= ?
ORDER BY received_at_ms DESC
LIMIT 1;
```

Reconstructing an `OrderBook` from a row is a direct field-by-field
build: `bids = zip(bid_prices, bid_sizes).map(Level::from)`. The
`induced_price` helper (shipped with the live pipeline) works the same
on replayed books as on live ones — no separate backtesting math.

For cross-market joins:

```sql
SELECT
    spot.received_at_ms,
    spot.bid_prices[1]  AS spot_bid,
    perp.ask_prices[1]  AS perp_ask
FROM orderbook_snapshots spot
ASOF JOIN orderbook_snapshots perp
  ON perp.received_at_ms <= spot.received_at_ms
WHERE spot.venue = 'binance-spot' AND spot.instrument = 'eth/usdt-spot'
  AND perp.venue = 'binance-perp' AND perp.instrument = 'eth/usdt-perp';
```

---

## What's intentionally *not* here

- **Diff storage.** We persist snapshots, not raw WS diffs. The live
  pipeline already merges diffs into snapshots; storing both doubles
  the work for no replay benefit.
- **L3 market-by-order.** Out of scope — none of the venues we connect
  to publish order-level data on their public feeds.
- **Parquet export.** DuckDB can `COPY TO 'orderbook.parquet' (FORMAT
  PARQUET)` at any time; no need to persist Parquet alongside DuckDB.
- **Compaction / retention.** Deferred. DuckDB handles multi-GB tables
  fine; once this is in active use we'll add a nightly compaction step
  or tier old data to Parquet on disk.

---

## Implementation checklist

When we pick this up:

- [ ] Add `save_orderbook` / `orderbook_sample_ms` / `orderbook_dedup_on_seq`
      to `DbConfig` in `crates/config/src/`.
- [ ] Add `OrderbookDb` struct + `Record::Orderbook` variant in
      `crates/types/src/db.rs`.
- [ ] Create `crates/db/src/duckdb/orderbook.rs` with the schema above
      and an `init_sql()` like the other duckdb submodules.
- [ ] Wire the inserter into the DuckDB batch path
      (`crates/db/src/duckdb/mod.rs`).
- [ ] Add the throttle + dedup write at
      `Engine::handle_set_orderbook` (`crates/core/src/engine.rs`).
- [ ] Add one integration test that boots the engine with
      `save_orderbook = true`, feeds a handful of L2 updates, and
      asserts rows land in the table with the expected array contents.
