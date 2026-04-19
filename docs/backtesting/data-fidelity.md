# Do I Really Need Tick Data?

**No — unless your strategy's edge lives inside the bar.** Data fidelity
must match two things: *how often your strategy decides* and *how you
cross the spread*. Everything else is waste.

---

## What "full-depth tick stream" means

- **Tick** — one atomic market event. Not a time bar. A tick fires
  whenever anything happens: new limit, cancel, partial fill, trade.
- **Full-depth** — every price level on both sides, not just L1. Binance
  futures `depth@0ms` can have 1000+ levels per side. `bookTicker`
  (L1) is the opposite — just the best bid/ask.
- **Stream** — sequential, timestamped, lossless. Events arrive in the
  order the matching engine produced them.

A Binance futures `depth@0ms` event:

```json
{
  "e": "depthUpdate",
  "E": 1714500000123,
  "T": 1714500000122,
  "s": "BTCUSDT",
  "U": 48721934,
  "u": 48721938,
  "b": [["63251.10","0.004"], ["63250.80","0"]],
  "a": [["63251.40","1.250"]]
}
```

Replay: start from a snapshot, apply each diff in order, reconstruct the
book at any nanosecond.

---

## The hierarchy of market data

| Level | Data | 1 day, 1 symbol | What you can backtest |
|---|---|---|---|
| **OHLCV candles** | 6 floats per bar | ~100 KB (1m) | Trend, momentum, swing |
| **Trades / aggTrades** | every fill | ~50–200 MB | Mean reversion, flow, simple MM |
| **Top-of-book (L1)** | best bid/ask only | ~100–500 MB | Spread capture, basis |
| **L2 full-depth** | every level, every diff | **2–20 GB** | Queue-aware MM, passive execution, microstructure alpha |
| **L3 market-by-order** | every individual order with ID | 20–200 GB | Queue position to the specific order, HFT |

---

## The decision tree

```
Do you cross the spread with market / IOC orders?
├── Yes → Do you decide at intervals ≥ 1m?
│          ├── Yes → OHLCV is enough.
│          └── No  → You need trades (or L1).
└── No (you're a maker, posting limit orders)
    → You need L2 full-depth. Non-negotiable.
```

Why it works:

- **Taker at low frequency.** Fill price ≈ next-bar price. OHLCV captures
  that with ~1 bar of slippage error. Ticks add nothing.
- **Taker at high frequency.** Need side + timing of trades, not depth.
- **Maker anywhere.** PnL depends on whether you got filled → depends on
  queue position → requires L2. Without it, the backtest assumes "posted
  at mid → filled whenever price touched." That's fantasy and always
  overstates returns.

---

## Calibrated against rengine's actual strategies

Looking at `strategies/`:

| Strategy | Taker/Maker | Real need |
|---|---|---|
| `simple_strategy` | likely taker | Trades + L1 top-book |
| `farb` (arb) | taker on both legs | Trades across both venues, time-aligned |
| `one_ask_one_bid_with_spread` | **maker** | **L2 full-depth** |
| `client_order_id_strategy` | depends | Probably trades + L1 |
| `test_strategy_state`, `evm_*` | test harnesses | Whatever's cheapest |

**One** of 7 genuinely needs tick L2. The rest are fine on trades + L1
parquet.

---

## The cost of being wrong

**Over-fidelity (ticks when you don't need them).**
- 100–1000× storage.
- Slower backtest iteration → fewer experiments → slower research.
- Complex toolchain (NPY, hftbacktest Reader, queue/latency/fee models to
  tune).
- No better answer.

**Under-fidelity (OHLCV for a maker).**
- Silently optimistic PnL. Ships, loses money, hard to debug.
- Can't detect queue sensitivity, adverse selection, toxic flow.
- The gap between backtest and live is unquantifiable.

The second failure is worse and harder to diagnose. Honest rule: **match
fidelity to the strategy, don't use one default for everything.**

---

## Three-tier rollout

1. **OHLCV parquet** — default for candle / swing / trend. Cheap to
   collect, fast to iterate. 90% of ideas die here anyway.
2. **Trades parquet + L1 top-book parquet** — all taker strategies that
   decide intra-minute. Binance aggTrades + bookTicker, free.
3. **L2 full-depth NPY** — only the maker strategies. Collect yourself
   with `hftbacktest/collector` or pay Tardis.

Graduate a strategy through tiers as it proves itself. Don't start at tier
3. Most ideas won't survive tier 1.

**Concrete first step:** port the binance.vision downloader + parquet
reader. Unlocks tiers 1 and 2 for the whole repo and handles everything
except `one_ask_one_bid_with_spread`. Build the tick pipeline later,
specifically when that strategy needs it.
