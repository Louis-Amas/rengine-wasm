# Where Do I Get The Data?

Short answer: **you have four options and you'll end up using at least two.**
Free public archives cover the bulk path; your own WS collector covers
"today" and anything niche; paid vendors fill the gaps.

---

## 1. Free public archives (start here)

### Binance — `data.binance.vision`

The single biggest free source for CEX data. Daily ZIPs, millisecond
timestamps, back to 2019.

What's available per symbol:

| Product | Granularity | URL pattern |
|---|---|---|
| Spot / USDT-M futures / COIN-M futures | klines (OHLCV) 1s–1mo | `data/spot/daily/klines/BTCUSDT/1m/BTCUSDT-1m-YYYY-MM-DD.zip` |
| Same | aggTrades (merged trades) | `data/spot/daily/aggTrades/BTCUSDT/BTCUSDT-aggTrades-YYYY-MM-DD.zip` |
| Same | trades (raw) | `data/spot/daily/trades/BTCUSDT/…` |
| Futures only | bookTicker (top-of-book L1) | `data/futures/um/daily/bookTicker/BTCUSDT/…` |
| Futures only | metrics (OI, funding, long/short) | `data/futures/um/daily/metrics/BTCUSDT/…` |
| Spot + futures | bookDepth (L2 snapshots, every 1s) | `data/spot/daily/bookDepth/BTCUSDT/…` |
| Same | 1s-resolution kline variants | |

**What this gives you:** candles, trades, and L2 snapshots — enough for
candle strategies, market-making, and simple latency-insensitive alpha.

**What it does not give you:** true tick-by-tick full L2/L3 diffs
(`depth@0ms`). For that, collect yourself.

Ready-made downloader: **freqtrade's `binance_public_data.py`**. URL scheme,
chunking, 404 fallback already solved — port to Rust with `reqwest`
(~150 LoC).

Monthly ZIPs exist at the same URL scheme (`monthly` instead of `daily`) —
far fewer requests if bulk-loading history.

### Bybit — `public.bybit.com`

Free archive of trades and kline data. Same shape as Binance archives.

- Trades: `https://public.bybit.com/trading/BTCUSDT/BTCUSDT{YYYY-MM-DD}.csv.gz`
- Kline: `https://public.bybit.com/kline_for_metatrader4/…`

### Hyperliquid — S3 bucket

- Trades and L2 book snapshots:
  `s3://hyperliquid-archive/market_data/YYYYMMDD/HOUR/{trades,l2Book}/…`
- Requester-pays bucket, free data. hftbacktest ships an `s3` feature
  (`hftbacktest/Cargo.toml` → `features = ["s3"]`) that wires AWS SDK
  credentials.

### OKX, Deribit, Coinbase

- OKX: `https://www.okx.com/cdn/okex/traderecords/trades/daily/…` (trades only).
- Deribit: `https://www.deribit.com/exports/…` (aggregated; limited).
- Coinbase / Kraken: no official archive. Use Kaiko / Tardis / Crypto Lake
  or collect yourself.

---

## 2. Collect it yourself (the authoritative source)

**hftbacktest ships a collector binary** at
[`hftbacktest/collector`](../../../hftbacktest/collector/src/main.rs). One
process, one WS per symbol per stream, writes raw events to disk.

Supported exchanges:

```
binance / binancespot       trade, bookTicker, depth@100ms
binancefuturesum / -cm      trade, bookTicker, depth@0ms
bybit                       publicTrade, orderbook.1/50/500
hyperliquid                 trades, l2Book, bbo
```

Usage:

```bash
cd hftbacktest/collector
cargo run --release -- ./data binancefuturesum btcusdt ethusdt solusdt
```

Output files are the native hftbacktest format, consumable directly by
`hftbacktest::backtest::data::Reader`. **Fastest path to a research-grade
dataset** — run it on a cheap VPS for a few weeks before you backtest.

### Or: record via rengine itself

Rengine's `reader_exchanges` already streams top-book and trades into
`ChangesTx`. Add a `DataRecorder` tap that writes parquet files in parallel
with the engine. Benefits:

- Matches exactly what rengine sees at runtime — no format drift between
  backtest and live.
- Already authenticated and rate-limited for the exchanges you care about.
- Records EVM logs and multicall results too — the only practical way to
  get EVM historical state, since public archives don't help there.

Cost: must run 24/7, storage adds up (parquet ~1–5 GB per symbol per month
for full L2 depth; much less for bookTicker only).

---

## 3. Paid vendors (the complete solution)

When you need full L2/L3, long history, or cross-venue normalisation:

| Vendor | Coverage | Format | Notes |
|---|---|---|---|
| **Tardis.dev** | 40+ exchanges, tick-level, full L2 incremental | CSV / JSON / native binary | Most popular for crypto microstructure. Has a Rust client. Free tier for samples. |
| **Crypto Lake** | Binance/Bybit/OKX, tick + aggregated | Parquet on S3 | Simpler pricing, parquet-native. |
| **Kaiko** | Institutional-grade, all venues incl. spot OTC | REST + flat files | Enterprise pricing. |
| **Amberdata** | CEX + DeFi, includes order-flow analytics | REST | Good if you want EVM state too. |
| **Coinalyze / CoinGlass** | Funding, OI, liquidations | REST | Secondary metrics, not raw book. |

Rule of thumb: Tardis or Crypto Lake cover 95% of crypto HFT research needs
for <$500/mo.

---

## 4. EVM / on-chain data

Different problem, different tooling:

- **Archive node.** Erigon or Reth in archive mode, or a rented one from
  QuickNode / Alchemy. Required for `eth_call` at historical blocks.
- **Rengine already stores** multicall results and EVM logs in DuckDB
  (see `crates/db/src/duckdb/{multicalls,evm_logs}.rs`). Keep writing to
  that sink in live mode → your "historical EVM feed" builds itself.
- **The Graph / Goldsky / Envio** if you want event-level data without
  running a node.
- **Dune / Flipside** for ad-hoc SQL over normalised on-chain data, but
  not realistic as a streaming backtest source.

For backtesting, the cleanest path: **live rengine writes → DuckDB →
backtest reads the same DuckDB rows as an `Action` stream**. No extra data
pipeline.

---

## 5. What to pick, concretely

Match the dataset to the strategy:

| Strategy style | Minimum data | Recommended source |
|---|---|---|
| Candle / momentum / trend-following | 1m–1h OHLCV | data.binance.vision |
| Mean reversion on perps | 1m OHLCV + funding | data.binance.vision (klines + metrics) |
| Cross-exchange arb | Trades + top-book across venues | hftbacktest collector (multi-venue) |
| Market making / queue sensitive | Full L2 incremental + trades + latency | Tardis or self-collect w/ depth@0ms |
| On-chain / DeFi arb | Block-level multicall + logs | rengine's own DuckDB |
| Liquidation / funding rate | 1s OHLCV + liquidations + funding | data.binance.vision + CoinGlass |

---

## 6. Storage & format

Normalise to one of:

- **Parquet** — default. DuckDB-native, columnar, compressed, great for
  SQL/EDA. Friendliest with freqtrade-style tooling. See
  [`format-choice.md`](format-choice.md).
- **hftbacktest NPY** — zero-copy mmap tick replay for microstructure
  strategies.
- **DuckDB** — for EVM data and ad-hoc queries. Rengine already uses it.

A pragmatic layout:

```
data/
  binance-um/
    btcusdt/
      ohlcv-1m.parquet           # freqtrade-compatible
      aggtrades/YYYY-MM.parquet  # monthly shards
      l2-ticks.npy               # hftbacktest-compatible
  hyperliquid/
    eth-perp/
      l2book.npy
      trades.npy
  evm/
    ethereum.duckdb              # logs + multicall, rengine's own
```

---

## 7. Tooling to build inside rengine

Minimum set for `crates/backtest/src/datasources/`:

- `binance_vision.rs` — port of freqtrade's downloader.
- `bybit_archive.rs` — same idea for public.bybit.com.
- `hyperliquid_s3.rs` — `aws-sdk-s3` with requester-pays.
- `hftbacktest_reader.rs` — thin wrapper around hftbacktest's Reader.
- `parquet_ohlcv.rs` — generic reader for any OHLCV parquet.
- `rengine_live_tap.rs` — recorder that sits on `ChangesTx` in live mode
  and writes parquet / DuckDB, so every minute you run live you're
  building your own dataset.

---

## 8. TL;DR

1. **Start with `data.binance.vision`** — free, months of data in minutes.
   Port freqtrade's downloader.
2. **Run hftbacktest's collector** (or a rengine tap) for anything that
   needs true tick-by-tick. Let it run 24/7 on a cheap VPS.
3. **Pay Tardis** if you need pre-collected full L2 history further back
   than your collector has been running.
4. **For EVM, keep writing rengine's own DuckDB** — that's your historical
   on-chain feed, and it's already built.
