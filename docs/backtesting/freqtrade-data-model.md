# Freqtrade Data Model (reference)

What freqtrade actually consumes, sourced directly from
`freqtrade/constants.py`, `freqtrade/enums/candletype.py`, and
`freqtrade/data/history/datahandlers/parquetdatahandler.py`.

Freqtrade is an **OHLCV-first system** — it operates on candles, not ticks.
Trade data exists but is either an input to build candles or an input to a
separate "orderflow" feature layer. There is **no L2 book, no queue
position, no latency model**.

---

## Core schemas

### 1. OHLCV candles — `DEFAULT_DATAFRAME_COLUMNS`

```python
["date", "open", "high", "low", "close", "volume"]
```

- `date` — pandas `datetime64[ms]` UTC.
- `open/high/low/close/volume` — floats.
- One file per `(pair, timeframe, candle_type)`.
- Supported formats: **parquet** (preferred), **feather**, **json** —
  `data/history/datahandlers/{parquet,feather,json}datahandler.py`.
- Filename: `BTC_USDT-5m.parquet`, futures under a `futures/` subdir.

### 2. Public trades — `DEFAULT_TRADES_COLUMNS`

```python
["timestamp", "id", "type", "side", "price", "amount", "cost"]
```

- `timestamp` — ms epoch (int).
- `side` — `"buy"` or `"sell"`.
- `type` — usually null (ccxt fills it inconsistently).
- Uses:
  1. Build OHLCV via `convert_trades_to_ohlcv` when candles aren't
     available.
  2. Feed the optional "orderflow" analysis layer.

---

## Candle types (`CandleType` enum)

```
SPOT           spot klines
FUTURES        futures klines
MARK           mark-price candles
INDEX          index-price candles
PREMIUMINDEX   premium-index candles
FUNDING_RATE   funding-rate series as candles
```

Lets futures-specific series (mark, funding) coexist with price klines in
one storage model.

---

## Timeframes

Any ccxt-supported string: `"1s"`, `"1m"`, `"5m"`, `"15m"`, `"1h"`, `"4h"`,
`"1d"`, `"1w"`, `"1M"`. Download defaults: `DL_DATA_TIMEFRAMES = ["1m", "5m"]`.

---

## Orderflow (optional, derived)

```python
DEFAULT_ORDERFLOW_COLUMNS = ["level", "bid", "ask", "delta"]
ORDERFLOW_ADDED_COLUMNS   = ["trades", "orderflow", "imbalances",
                             "stacked_imbalances_bid",
                             "stacked_imbalances_ask"]
```

Computed from the trades table — not a feed freqtrade ingests. Trades get
binned into price levels inside each candle to fake a footprint chart. Not
a real L2 book.

---

## Data origins

- **ccxt REST** per exchange — generic slow path.
- **`data.binance.vision` archive** via
  `exchange/binance_public_data.py` — fast path for Binance spot + futures
  klines.
- Live WS feeds are used for **running bots**, not for populating the
  historical store.

---

## Implications for rengine

- Freqtrade's data model is a strict **subset** of what rengine needs.
  Adopting its parquet layout + column names gives a free
  research-friendly format many users already know, and freqtrade's
  downloader slots in unchanged.
- For anything tick-sensitive (market making, queue-aware strategies) the
  schema is **not enough** — use hftbacktest NPY L2 shape or your own
  full-depth collector.
- Carry into `crates/backtest`:
  - **OHLCV parquet** with `[date, open, high, low, close, volume]` —
    freqtrade-compatible.
  - **Trades parquet** with
    `[timestamp, id, type, side, price, amount, cost]` —
    freqtrade-compatible.
  - **L2 NPY** via hftbacktest — microstructure.
