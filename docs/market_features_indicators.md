# Market Features — Indicator Glossary

A plain-English walk-through of every indicator published by
`transformers/market_features` and `transformers/market_features_ema`. The
focus is what each field *means* and *when it's useful*, not the math.

## Two concepts to anchor on

### "Micro-cluster"

A cluster is a **batch of public trades that share the same timestamp** —
typically the matched legs of a single aggressive order eating through
several resting levels. The transformer treats one cluster as one logical
event rather than several small trades. So "the buyer who took out $50k of
liquidity in one swing" is one cluster, even if the venue reports it as four
trades.

Why this matters: a cluster's *spread across price levels* is what tells you
about adverse selection. A 4-level cluster that walked from $2,140 to $2,142
says someone informed punched through; four random retail buys at $2,140
over a minute say nothing.

### Raw `mf_*` vs `mf_*_ema`

The fields in `market_features` are **cumulative since process start** — they
only grow. They are not directly useful for trading; they're state used by
the EMA transformer.

`market_features_ema` runs on a timer (default 60s), computes the *delta* of
each cumulative field since the last tick, and exponentially smooths it.
**The `*_ema` fields are what your strategy reads.** They behave like rates
("volume per tick", "variance per tick"), not totals.

## Group 1 — Plumbing

| Field                  | What it does                                                                                            |
| ---------------------- | ------------------------------------------------------------------------------------------------------- |
| `volume`               | Running sum of `size × price` over every trade. The "dollars traded" odometer.                          |
| `log_return`           | Sum of `log(price_now / price_before)` over every trade. Total log price drift since startup.          |
| `last_price`           | Last trade's price.                                                                                    |
| `last_event_time`      | Last trade's timestamp. Used to detect when a new cluster starts.                                       |
| `micro_cluster_count`  | How many clusters have been observed total.                                                            |

The EMA versions tell you "volume per timer tick recently", "drift per tick
recently", "cluster arrivals per tick recently".

## Group 2 — Current-cluster accumulators (mostly internal)

These reset each time a new cluster starts.

| Field                      | What it does                                                                                         |
| -------------------------- | ---------------------------------------------------------------------------------------------------- |
| `micro_cluster_log`        | Sum of trade-by-trade log returns within the current cluster. How far price moved during the sweep. |
| `micro_cluster_size`       | Sum of trade sizes in the current cluster.                                                          |
| `micro_cluster_volume`     | Dollar size of the current cluster.                                                                  |
| `micro_cluster_geom`       | Size-weighted log return within the cluster. The *typical* trade impact.                            |
| `micro_cluster_geom_sq`    | Same but squared — used for the variance-of-impact term.                                            |

Strategies rarely read these directly. They are scratchpad for the
downstream computations.

## Group 3 — Adverse selection ("how much did filling hurt")

This is where toxicity lives.

| Field                  | What it does                                                                                                                                                                                                                            |
| ---------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `slippage`             | Sum of *average within-cluster impact* per cluster. High = trades are walking the book hard.                                                                                                                                            |
| `slippage_sq`          | Same but squared — captures rare extreme impacts.                                                                                                                                                                                       |
| `antiselek`            | The big one. Adds up `cluster_volume × (|total_cluster_drift| − |average_within-cluster_drift|)` per cluster. In plain English: how much did price move *more than* what the average trade in that cluster predicts? When this is high the cluster is informed — small trades caused outsized moves. This is the literal cost of adverse selection. |
| `micro_liquidity`      | `cluster_volume ÷ cluster_log²` for the most recent cluster. Big = lots of volume traded for little price movement (good). Small = small volume moved price a lot (thin / toxic).                                                       |
| `power_ema` (EMA-only) | Roughly `slippage_ema ÷ variation_ema`. The "share" of total price wiggle that comes from cluster slippage. High = most movement is driven by aggressive takers, not random noise. A textbook VPIN-like toxicity proxy.                  |
| `power2_ema`           | Same idea but using `slippage_sq` and `variance` — sensitive to rare big toxic events.                                                                                                                                                  |

**Strategy use**: `antiselek_ema` and `power_ema` are the two you want for
"is it dangerous to quote right now".

## Group 4 — Micro-price estimators (fair value)

Three "where is fair value really" estimators at different reaction speeds.
Think of them like three EMAs on the underlying price, but driven by
*clusters* (so they only update on real events).

| Field                            | What it does                                                                                                                                  |
| -------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------- |
| `micro_price_hot`                | Fastest reacting. Picks up new information almost immediately. Closest to "what the very latest cluster says price should be".               |
| `micro_price_warm`               | Medium speed. The Goldilocks one — most useful as a reservation-price anchor.                                                                |
| `micro_price_cold`               | Slowest. Has an **asymmetric** update rule: climbs slowly but drops fast, so it acts like a "support level" estimator.                      |
| `micro_price_{hot,warm,cold}_variance` | How much each estimator has been jumping around. High variance on `hot` → tape is noisy → don't trust short-term signals.            |

**Strategy use**: anchor your reservation price to `warm`, and use the gap
between `hot` and `cold` as a trend indicator (`hot > cold` = uptrend in
progress).

## Group 5 — Mean reversion

| Field                                    | What it does                                                                                                                                                                                       |
| ---------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `mean_reversion_{hot,warm,cold}`         | "How often does price come back to where the {hot,warm,cold} estimator says it should be." Computed by summing `estimator × cluster_log_return` — when these have opposite signs (estimator says "should go up" while cluster pushed price down), the term contributes positively. |
| `mean_reversion`                         | Composite: blends a smoothed variance term with the raw cluster movement. Best interpreted as "the realised pull-back force per cluster".                                                          |

**Strategy use**: `mean_reversion_ema > 0` → expect prices to mean-revert →
safer to quote both sides. Negative → trends are winning → wider spreads or
pull a side.

## Group 6 — Higher moments (shape of returns)

| Field                  | What it does                                                                                                                                                                                                                                                                                                       |
| ---------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `variation`            | Sum of `|cluster_log_return|` per cluster. Total absolute price movement, regardless of direction.                                                                                                                                                                                                                |
| `variance`             | Sum of `cluster_log_return²`. Same idea but penalises big moves more. The classical "volatility" measure.                                                                                                                                                                                                          |
| `skew`                 | Sum of `|cluster_log_return³|`. Hyper-sensitive to extreme moves. Tells you about fat-tail behaviour.                                                                                                                                                                                                              |
| `variance2_ema`        | EMA of `log_return_delta²` — the variance of the *interval-level* return, not cluster-level.                                                                                                                                                                                                                       |
| `momentum_ema`         | `variance2_ema ÷ variance_ema`. If returns are autocorrelated (trending), interval variance is bigger than cluster variance → ratio > 1. If returns are mean-reverting, ratio < 1. **This is your trend detector.**                                                                                                |

**Strategy use**: `variance_ema` sets your half-spread (`half_spread ∝
sqrt(variance_ema)`). `momentum_ema` is your trend kill switch (above ~3
means strong trend — step aside).

## Group 7 — Directional flow (which side is being aggressive)

Side convention: `Side::Ask` in the codebase means *the trade hit the ask* =
buyer-taker. So "up" = buyer-taker / aggressive buys, "dw" = seller-taker /
aggressive sells.

| Field                            | What it does                                                                                                                                                       |
| -------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `size_up` / `size_dw`            | Total size of buyer-taker / seller-taker clusters.                                                                                                                |
| `flow_up` / `flow_dw`            | Total dollar volume of each.                                                                                                                                       |
| `var_up` / `var_dw`              | Squared-return contribution from each side.                                                                                                                       |
| `trade_flow`                     | Signed flow: `+= cluster_vol` on buyer-taker, `-= cluster_vol` on seller-taker. Positive = persistent buying pressure.                                            |
| `smile`                          | `var_up − var_dw`. Positive = upside has more wiggle than downside (often a sign of buyer aggression / breakouts up). Negative = downside vol dominates.          |
| `volume_retail`                  | Volume from clusters with **zero log return** — i.e. trades that didn't move price. Treated as "uninformed/retail" flow.                                          |
| `trade_flow_retail`              | Same as `trade_flow` but only counting retail clusters.                                                                                                            |
| `volume_retail_up/down`          | Directional retail volume.                                                                                                                                         |

**Strategy use**: `trade_flow_ema / volume_ema` is your flow-skew signal
(push reservation in the direction of net flow). `smile_ema` tells you which
side of the ladder to widen — when smile > 0, widen the ask more.
`trade_flow_retail_ema` is *uncorrelated with toxicity* — retail flow is
good flow to fill.

## Group 8 — Book / top-of-book features

These come from the `process_top_of_book` path, not from trades.

| Field                      | What it does                                                                                                                              |
| -------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------- |
| `spread`                   | `log(top_ask / top_bid)`. Tighter (lower) when the book is liquid.                                                                       |
| `liquidity_imp`            | "Implied" liquidity: `(bid_notional + ask_notional) / (2 × spread²)`. Goes up when there's lots of resting size near the touch.          |
| `liquidity_imbalance`      | `bid_notional − ask_notional`. Positive = book is leaning bid-heavy → expect upward pressure.                                            |
| `liquidity_real`           | `volume ÷ variance`. Dollar volume per unit of price wiggle — the *realised* liquidity that actually absorbed flow. Higher = healthier.  |
| `liq_up`                   | `flow_up ÷ var_up`. Same idea but only on the buyer-taker side.                                                                          |
| `liq_dw`                   | Same on the seller-taker side.                                                                                                            |
| `liq_spread_ema`           | `liq_up_ema − liq_dw_ema`. Asymmetry of liquidity health. Positive = upside is being absorbed cheaply, downside isn't.                   |
| `liq_ratio_ema`            | `liq_up_ema ÷ liq_dw_ema`. Same idea as a ratio (capped to 100).                                                                          |
| `liq_total_ema`            | `liq_up_ema + liq_dw_ema`. Overall liquidity health summary — scale your sizes by this.                                                   |

**Strategy use**: `liquidity_imbalance_ema` is a fast skew signal.
`liq_total_ema` scales your `base_notional`. `liq_spread_ema` is another
piece of the directional-toxicity puzzle.

## Group 9 — The composite "should I quote" verdicts

EMA-side composites that bundle multiple signals into one number.

| Field                          | What it does                                                                                                                                                                                                                                                                                          |
| ------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `q_pnl_ema`                    | The transformer's own integrated MM PnL estimator: roughly `(small_spread × volume) − (liquidity × skew / (power + 1))`. The first term is "spread you'd earn from this volume"; the second is "adverse-selection cost". Positive = quoting should be profitable. Negative = stop quoting.            |
| `q_pnl2_ema`                   | Variant using `variation` instead of `skew`. Less sensitive to fat-tail events.                                                                                                                                                                                                                       |
| `q_perf_ema`                   | `q_pnl_ema ÷ volume_ema`. Per-dollar performance, comparable across markets of different sizes.                                                                                                                                                                                                       |
| `volume_variance_ratio_ema`    | `volume_ema² ÷ variance_ema`. Big number = lots of volume per unit of price movement = great MM environment. Small = dangerous. Related to Amihud illiquidity (inverse of).                                                                                                                            |
| `liquidity_real_sq_ema`        | EMA of `liquidity_real²`. Penalises *variability* in liquidity — when liquidity is unstable, this jumps.                                                                                                                                                                                              |

**Strategy use**: `q_pnl_ema > 0` is the simplest and best go/no-go gate.
Use it as a kill switch before any other logic. `q_perf_ema` lets you rank
multiple markets by attractiveness if you're running multi-market MM.

## The `*_delta` and `*_last` fields in `market_features_ema`

Every cumulative field has a paired `*_last` (snapshot at previous tick) and
`*_delta` (the change between ticks). These are intermediate plumbing — the
EMA is computed on the delta. You won't read these directly from a strategy.
The exception is when you want to know **how much volume just happened in
the last interval** (without smoothing) — `volume_delta` is the raw answer.

## The shortlist for single-market MM

If you only had ten fields to look at, these would be it:

1. **`q_pnl_ema`** — the go/no-go gate. Above zero, quote. Below, don't.
2. **`variance_ema`** — sets spread width via `sqrt(variance_ema)`.
3. **`momentum_ema`** — trend kill switch. Above ~3, step aside.
4. **`micro_price_warm`** (use top-of-book mid as proxy if no `_ema` is
   exposed) — reservation-price anchor.
5. **`mean_reversion_ema`** — reservation-price tilt.
6. **`trade_flow_ema / volume_ema`** — flow-skew direction.
7. **`liquidity_imbalance_ema`** — book-skew direction.
8. **`antiselek_ema`** — adverse-selection premium added to spread.
9. **`liq_total_ema`** — size scaler (quote more when book is deep).
10. **`smile_ema`** — directional asymmetry; widen the dangerous side.

Everything else is either a building block of these or a diagnostic you'd
look at on a Grafana dashboard but not feed into the strategy.
