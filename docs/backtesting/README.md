# Backtesting

Design notes, gap analysis, and data-acquisition plan for turning rengine
into a backtestable engine on top of the existing live plumbing.

## Contents

- [`plan.md`](plan.md) — Gap analysis vs. current engine, what to port from
  `hftbacktest` and `freqtrade`, milestone sequence (M1–M5), and how the
  rust-agentic AI loop plugs in.
- [`data-sources.md`](data-sources.md) — Where to actually get market data:
  free archives (`data.binance.vision`, Bybit public, Hyperliquid S3),
  self-collection via `hftbacktest/collector`, paid vendors, EVM data
  strategy.
- [`freqtrade-data-model.md`](freqtrade-data-model.md) — The exact schemas
  freqtrade consumes (OHLCV, trades, orderflow, candle types). Reference for
  interop.
- [`format-choice.md`](format-choice.md) — Parquet vs. hftbacktest NPY:
  default parquet for candle/trade workloads, NPY only for tick-level replay.
- [`data-fidelity.md`](data-fidelity.md) — Do you really need tick data? A
  decision tree keyed to rengine's actual strategies, plus three-tier
  pragmatic rollout.
- [`format-conversion.md`](format-conversion.md) — Parquet → NPY later:
  easy cases, impossible cases, and the "store at max granularity" rule.
- [`orderbook-persistence.md`](orderbook-persistence.md) — Design for
  persisting live L2 snapshots to DuckDB for replay: schema shape
  (arrays per snapshot), cadence + dedup knobs, and the write hook in
  `Engine::handle_set_orderbook`. Implementation deferred.

## TL;DR

1. **Backtest core**: add `crates/backtest` with a `Clock` trait, a
   `HistoricalSource` trait (Parquet + NPY impls), and a simulated execution
   path. The existing `crates/mock-exchange` already gives us deterministic
   spot/perp fills over HTTP+WS — reuse it rather than writing a new sim
   layer.
2. **Data**: start on `data.binance.vision` (port freqtrade's downloader).
   Run `hftbacktest/collector` for anything tick-sensitive. Pay Tardis when
   history needs to go further back than your collector.
3. **Format**: parquet by default (DuckDB-native, freqtrade-compatible,
   compressed). NPY only for full-depth L2 replay.
4. **Fidelity**: match data to strategy. OHLCV for candle strategies, trades
   + L1 for intra-minute takers, full-depth L2 only for makers.
5. **AI loop**: expose backtest + hyperopt operations as MCP tools and point
   a rust-agentic agent at them.
