# Parquet → NPY Conversion

**Yes — trivially, but only if the parquet contains the granularity NPY
needs.** Format conversion is easy. *Downgrading* is impossible.

## The easy cases (50–100 LoC)

- **OHLCV parquet → OHLCV NPY**: iterate rows, pack into a `#[repr(C)]`
  struct, `hftbacktest::backtest::data::write_npy`. Trivial.
- **Trades parquet → hftbacktest `Event` NPY**: one row = one
  `Event { ev: LOCAL_TRADE_EVENT | BUY_EVENT, exch_ts, local_ts, px, qty }`.
  This is the exact shape hftbacktest's collector emits — just re-encoding.
- **L1 top-book parquet → depth Events**: emit `LOCAL_BID_DEPTH_EVENT` /
  `LOCAL_ASK_DEPTH_EVENT` in the same pattern.

Read with DuckDB
(`SELECT ... FROM 'trades.parquet' ORDER BY ts`), stream rows, write NPY
in one pass. Sort is the only non-trivial bit.

## The impossible cases

- **OHLCV → trades**: can't invent trades you didn't record.
- **Trades → L2**: can't reconstruct depth.
- **L2 snapshots (every 1s) → L2 diff stream**: can't fill the gaps
  between snapshots.

## Practical rule

**Store at the highest granularity you'll ever want, in parquet.** Convert
*down* to NPY when you need replay speed. Specifically:

- Store **individual trades**, not aggregated candles.
- Store **every L1 tick** you receive, not downsampled.
- Build candles on-the-fly from trades when needed (DuckDB window
  functions, freqtrade's `convert_trades_to_ohlcv`).

Parquet is the source of truth, NPY is a derived cache you can regenerate,
and you never paint yourself into a corner.

## Gotcha

hftbacktest expects `i64` nanosecond timestamps. Parquet often stores
`timestamp[ms]`. Multiply by 1_000_000 during conversion — one line, easy
to forget.
