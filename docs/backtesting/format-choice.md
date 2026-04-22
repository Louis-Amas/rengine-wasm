# Storage Format: Parquet vs. hftbacktest NPY

**Parquet as default, NPY only for L2 tick replay.** Not a hedge — a tiered
choice that maps to actual use cases.

## Why parquet is the right default

1. **DuckDB is already in rengine** (`crates/db/src/duckdb/*`). Parquet is
   its native format: `SELECT * FROM 'trades.parquet'` works with zero
   glue. Free SQL/EDA.
2. **Freqtrade compatibility.** Same column layout → users drop in their
   existing `user_data/data/` directory.
3. **Compression.** ZSTD parquet is ~3–5× smaller than raw NPY for OHLCV /
   aggTrades. Months of collected data adds up fast.
4. **Ecosystem.** Pandas, Polars, Arrow, DataFusion, ClickHouse all read
   it. The rust-agentic AI agent can inspect results with a shell
   `duckdb -c "..."` out of the box.
5. **Speed is good enough.** ~5–20M rows/sec for candle/trade workloads. A
   year of 1m candles is 525k rows — parquet finishes in milliseconds.

## Where NPY (hftbacktest) wins

- **Full-depth L2/L3 tick replay.** `Data<D>` is mmap + `#[repr(C)]` POD →
  50–100M events/sec, zero-copy. Parquet's row-group decompression chokes
  here.
- **Latency/queue model integration.** hftbacktest's `Reader` already does
  latency adjustment and sorting across feeds. Reimplementing that for
  parquet is pointless work.

## Recommendation for `crates/backtest`

One trait, two impls:

```rust
trait HistoricalSource { fn next_event(&mut self) -> Option<Action>; }

struct ParquetSource { … }  // default: OHLCV, trades, funding, EVM logs
struct HftNpySource  { … }  // opt-in: full-depth tick streams
```

Strategies don't see the difference. Default path stays small and
SQL-friendly; microstructure path gets hftbacktest's performance without
reinventing it.

**So: parquet.** NPY stays in the toolbox for the one job it's uniquely
good at.
