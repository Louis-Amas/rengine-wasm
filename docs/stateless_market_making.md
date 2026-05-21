# Stateless Market Making — Design Notes

Two market-making strategies that lean on **the venue as the source of truth**
about what's resting, instead of polling open orders every tick. One for
perp, one for spot. They share an architecture, an inventory-skew model, and
the same parameter set.

The hot loop never calls `get_open_orders`. A separate reconciler runs every
60 seconds as a safety net.

## 1. What market making actually does

A market maker posts a resting bid and a resting ask, earning the difference
when both fill. The job has three opposing forces:

1. **Spread capture** — bid + ask round-trip profit. Linear in spread, linear
   in number of round-trips per unit time.
2. **Adverse selection** — when an informed trader picks off one side, the
   other side becomes the "bad" side: the maker is left with inventory that's
   about to move against them. Loss is proportional to the size of the
   subsequent price move, not the spread.
3. **Inventory risk** — accumulated one-sided fills become directional
   exposure. A maker who keeps catching falling bids ends up long in a
   declining market and bleeds.

A real MM policy needs:

- A **fair value** (reservation price) — better than top-of-book mid.
- A **half-spread** — wide enough to cover adverse selection and a target
  margin, narrow enough to actually trade.
- A **skew** — push quotes toward the side that *reduces* inventory or that
  *leans into* expected drift.

Everything below operationalises those three on top of the
`market_features` / `market_features_ema` transformer output.

## 2. The architecture: "venue-as-state-machine"

The strategy is a **pure function** of `(market_features, position, balance) →
desired ladder`. Three rules make that work:

1. **Slot identity lives in the cloid**, not in strategy state.
   `bid_build_2` always means "level-2 bid on the build ladder for market X" —
   same cloid forever. Cloid uniqueness on the venue *is* the dedup
   mechanism.
2. **Slot policy lives in the order itself** — TIF, `reduce_only`,
   `OrderType`, group ID (where supported). The order "knows what it does"
   because the venue enforces the rules: `ReduceOnly` only fills against
   inventory; `LimitMaker`/`PostOnly` only fills as maker; an OCO bracket
   cancels itself when one leg fires.
3. **Hot loop never reads order state.** The strategy emits the desired
   ladder every N seconds and lets the venue dedupe. A slow reconciler
   handles drift.

The "auto-discovery" is the consequence of rule #2: the venue's order
semantics make each slot self-cancelling or self-activating without the
strategy needing to know its current role.

What the strategy *does* still read:

- `get_book(...)` — top-of-book mid, needed every tick.
- `get_perp_position(...)` or `get_balance(...)` — these reflect
  fill-driven updates already, so fills *are* auto-discovered, just not via
  order queries.
- `Features::from_indicators_with_market(...)` — the EMA microstructure
  features published by `market_features_ema`.

## 3. Inventory skew, in depth

Inventory skew is the single biggest predictor of MM survival. Tune it before
anything else.

### The intuition

If the maker is **long**, every tick increases the marked PnL hit from a
downward move. The rational response is to:

- Tighten asks (be the first sell in the queue).
- Widen bids (be less eager to buy more).
- In the limit (at maximum inventory), the bid ladder vanishes entirely.

If short, mirror. If flat, post symmetrically. The skew is a *continuous*
function of inventory normalised against a cap, not a binary toggle.

### The math (perp)

Define a normalised inventory `inv_norm ∈ [-1, 1]`:

```
inv_norm = position / max_position
```

Then the **reservation price** — the midpoint of the quote ladder — shifts
proportionally:

```
reservation = mid * (1 - k_inv * inv_norm)
```

`k_inv` is the skew gain. Concrete behaviour:

| Position state              | `inv_norm` | Reservation shift              | Bid side          | Ask side          |
| --------------------------- | ---------- | ------------------------------ | ----------------- | ----------------- |
| Long at max (`+max_pos`)    | +1         | `mid * (1 - k_inv)` (lower)    | further from mid  | closer to mid     |
| Long half                   | +0.5       | `mid * (1 - 0.5·k_inv)`        | slightly further  | slightly closer   |
| Flat                        | 0          | `mid` (no shift)               | symmetric         | symmetric         |
| Short half                  | −0.5       | `mid * (1 + 0.5·k_inv)`        | slightly closer   | slightly further  |
| Short at max (`−max_pos`)   | −1         | `mid * (1 + k_inv)` (higher)   | closer to mid     | further from mid  |

In addition, size **tapers** with `|inv_norm|`:

```
bid_size_factor = max(0, 1 - inv_norm)     // shrinks to 0 when long-at-max
ask_size_factor = max(0, 1 + inv_norm)     // shrinks to 0 when short-at-max
```

Combined with the price shift, the maker mechanically liquidates as inventory
accumulates. On perp, `ReduceOnly` slots layered *inside* the build spread
make the unwind even faster — they fill before build slots when inventory is
on the right side.

### The math (spot)

Spot has no signed position — only balances. The trick is to map balances to
a synthetic `inv_norm`:

```
base_value  = free_base * mid
total_value = base_value + free_quote
target_base_value = total_value * target_base_fraction      // e.g. 0.5
inv_norm = (base_value - target_base_value) / total_value   // in [-1, 1]
reservation = mid * (1 - k_inv * inv_norm)
```

So:

- Too much base (e.g. holding 80% ETH when target is 50%) → `inv_norm > 0` →
  reservation drops → asks tighten, bids widen.
- Too much quote → mirror.
- At target ratio → symmetric ladder.

There is no separate sizing taper needed: the spot venue's **balance check
already enforces sizing**. An ask can't post for more than `free_base`. A bid
can't post for more quote than `free_quote`. So sizing is:

```
ask_size_i = min(weight_i * notional / ask_price_i, free_base)
bid_size_i = min(weight_i * notional, free_quote) / bid_price_i
```

Holding zero base → ask ladder auto-vanishes. This is the spot analogue of
`ReduceOnly`: the venue makes inventory constraints inviolable without the
strategy having to think about them.

### What goes wrong if `k_inv` is tuned badly

- **Too small** (e.g. 0.0001): the maker accumulates inventory in trending
  markets and bleeds on the marked-to-market hit. Spread capture can't
  outrun the directional loss.
- **Too large** (e.g. 0.01): the maker over-reacts to small fills and never
  builds inventory long enough to capture round-trips. Quotes flicker on
  every fill, queue priority is lost.
- **Right range**: ladder gently tilts at full inventory; under normal
  conditions you cycle inventory many times per day and the average
  `inv_norm` is near zero.

A reasonable starting point: `k_inv = 0.0005` for ETH-USDC-perp with
`max_position` ≈ 10× the per-level size. Tune via backtest, not intuition.

## 4. The perp strategy

`ReduceOnly` does the heavy lifting on perp. The slot layout:

```
Ladder         TIF           Cloid namespace            Activates when…
─────────────────────────────────────────────────────────────────────
build bid      PostOnly      bid_build_{0..N-1}          always
build ask      PostOnly      ask_build_{0..N-1}          always
reduce bid     ReduceOnly    bid_reduce_{0..N-1}         position < 0 (short)
reduce ask     ReduceOnly    ask_reduce_{0..N-1}         position > 0 (long)
```

`ReduceOnly` slots can sit there forever — the venue keeps them inert until
inventory matches their direction, then automatically makes them fillable.
The strategy never decides "should I be quoting on this side". The venue
decides.

### Hot loop (every 1s)

```text
1. read features, book, position
2. compute reservation = mid * (1 - k_inv * inv_norm)
3. compute half-spread = base + k_vol * sigma + k_adv * antiselek_ema
4. for each level i:
      offset_i  = half-spread + k_step * sigma * (i+1)^step_growth
      ask_price = reservation + offset_i
      bid_price = reservation - offset_i
      sizes per weight schedule, tapered by inv_norm
      emit 4 slots: build_bid, build_ask, reduce_bid, reduce_ask
5. apply kill switch: if q_pnl_ema < 0 or momentum_ema > momentum_cap,
   suppress build slots only; keep ReduceOnly resting.
6. one BulkPost with all slots, ExecutionType::Unmanaged.
```

What the strategy **never** does:

- Never calls `get_open_orders` in the hot loop.
- Never tracks "what cloids are live".
- Never computes inventory skew per-side manually beyond `inv_norm`.
- Never decides per-cycle "post or modify or cancel" — always the same shape.

### Caveat — modify-by-cloid

The clean re-emit-every-tick pattern requires `BulkModify` keyed by cloid.
Today `crates/hyperliquid/src/execution.rs:534` rejects that
(`bail!("modify requires ExternalOrderId, got ClientOrderId")`). The
workaround is one of:

- **Cancel-then-post by cloid every cycle.** Stateless, but doubles request
  volume.
- **Cache last-emitted `(cloid → price, size)` in `State`** and only emit
  modifies for changed slots. Small in-memory map; still no
  `get_open_orders`.
- **Fix the adapter.** Resolve cloid → oid via the in-memory open-orders
  mirror the adapter already maintains for the cancel-by-cloid path
  (`execution.rs:429`).

## 5. The spot strategy

No `ReduceOnly` — but **balance is the position**. Slot layout:

```
Side       TIF             Cloid namespace        Sizing
────────────────────────────────────────────────────────────────────
bid        LimitMaker      bid_{0..N-1}           min(w·notional, free_quote/px)
ask        LimitMaker      ask_{0..N-1}           min(w·notional, free_base·px)/px
```

No separate exit ladder. Inventory is auto-managed because:

- Bid sizing is capped by free quote → can't accumulate beyond what you can
  fund.
- Ask sizing is capped by free base → can't sell what you don't have.
- Zero balance on a side → that ladder vanishes entirely without any
  explicit logic.

### Ideal future version

Each entry would be an OTO whose child is an OCO bracket
(`TakeProfitLimit` at +k·σ, `StopLossLimit` at −m·σ). The strategy posts
entries every tick; once filled, the bracket exits without strategy
intervention. The strategy literally never thinks about exits.

OCO/OTO is **not wired in rengine yet** — see `docs/orders_type_research.md`
§2. Mark this as phase 2.

## 6. The 60-second reconciler

The only place `get_open_orders` is called. Triggered on a 60s timer (or
gated by `now − last_reconcile > 60s` in `State` until the framework
supports multiple timers cleanly).

```text
1. live  = cloids resting on venue   (one get_open_orders call)
2. want  = cloids the strategy claims (deterministic enumeration of slots)
3. orphans = live - want             (cloids we no longer claim)
4. emit BulkCancel(orphans).
5. missing slots (want - live) are created by the next hot-loop tick.
```

The reconciler does not try to *create* missing slots — the next hot-loop
tick does that. It only cleans up. This keeps it idempotent and cheap.

## 7. Parameter glossary

Every config knob, what it controls, how to tune, and what happens if you
get it wrong.

### Sizing

| Param                  | Meaning                                                    | Direction to tune                                       | Failure mode if wrong                                 |
| ---------------------- | ---------------------------------------------------------- | ------------------------------------------------------- | ----------------------------------------------------- |
| `base_notional`        | Total notional per side, before per-level weights.         | Larger = more capital deployed, more risk per round-trip. | Too large: hit rate-limits and exhaust balance.       |
| `levels`               | Number of rungs per side.                                  | More = smoother fills, more rate-limit pressure.        | Too few: large gaps between rungs miss fills.         |
| `size_shape`           | `Flat \| InvertedPyramid \| Pyramid`.                       | Inverted pyramid (more size outside) is the default.    | Pyramid concentrates exposure at the riskiest level. |
| `max_position_base`    | Inventory cap on perp (base units).                        | Set to the size you can actually unwind in <5 minutes.  | Too large: get caught with inventory in a trend.      |
| `target_base_fraction` | (Spot only) target base/total value ratio.                 | 0.5 = neutral, 0.0 = all-quote, 1.0 = all-base.         | Far from 0.5: implicit directional bet.               |

### Spread

| Param              | Meaning                                                                          | Direction to tune                                            | Failure mode if wrong                              |
| ------------------ | -------------------------------------------------------------------------------- | ------------------------------------------------------------ | -------------------------------------------------- |
| `min_half_spread`  | Floor for half-spread in quote units.                                            | Just above the venue tick.                                   | Too small: spreads collapse under low vol, lose to adverse selection. |
| `k_vol`            | Multiplier on `sqrt(variance_ema)` in half-spread.                               | Higher in choppy markets.                                    | Too low: spreads don't widen when vol spikes. |
| `k_adv`            | Multiplier on `antiselek_ema` in half-spread (adverse-selection premium).        | Higher when toxic flow has historically hurt.                | Too low: get picked off; too high: never trade. |
| `k_step`           | Multiplier on `sigma` for rung spacing.                                          | Larger = rungs further apart.                                | Too small: rungs cluster, all fill at once.    |
| `step_growth`      | Exponent on rung index for spacing (`step·(i+1)^growth`). 1.0 = linear.          | >1 stretches outer rungs further out.                        | Very large: outer rungs are out-of-band, never fill. |

### Skew

| Param         | Meaning                                                                       | Direction to tune                                     | Failure mode if wrong                              |
| ------------- | ----------------------------------------------------------------------------- | ----------------------------------------------------- | -------------------------------------------------- |
| `k_inv`       | Inventory skew gain (see §3).                                                 | 0.0005 starting point; tune by backtest.              | Too small: trend bleed. Too large: queue thrash. |
| `k_flow`      | Order-flow skew gain (multiplies `trade_flow_ema / volume_ema`).              | Higher when flow has been predictive.                 | Too high: chase noisy flow signal.                 |
| `k_book`      | Book-imbalance skew gain (multiplies `liquidity_imbalance_ema`).              | Higher when imbalance has been predictive.            | Same as flow.                                      |
| `k_rev`       | Mean-reversion skew gain (multiplies `mean_reversion_ema`).                   | Higher when realised reversion has been strong.       | Too high: fight trends.                           |

### Kill switch / regime gating

| Param            | Meaning                                                            | Direction to tune                                        | Failure mode if wrong                                  |
| ---------------- | ------------------------------------------------------------------ | -------------------------------------------------------- | ------------------------------------------------------ |
| `momentum_cap`   | Upper bound on `momentum_ema` (= `variance2_ema / variance_ema`).  | Lower = quicker to step aside in trends.                 | Too low: never quote. Too high: get run over.       |
| `q_pnl_gate`     | Whether to require `q_pnl_ema > 0` to quote build side.            | On by default; the transformer already models cost.     | Off: quote when expected PnL is negative.           |

### Cadence

| Param            | Meaning                                                          | Direction to tune                                              | Failure mode if wrong                                |
| ---------------- | ---------------------------------------------------------------- | -------------------------------------------------------------- | ---------------------------------------------------- |
| `interval_secs`  | Hot-loop tick period.                                            | 1s typical. Lower for fast venues, higher under rate-limits.  | Too fast: rate-limited. Too slow: stale quotes.     |
| `reconcile_secs` | Safety-net reconciler period.                                    | 60s.                                                           | Too fast: wasted RPC. Too slow: orphans linger.    |
| `requote_eps`    | Hysteresis: don't re-emit a slot if `|new_price − old_price| < ε`. | Set to ~0.5–1 venue ticks.                                     | Too small: cancel/replace storm. Too large: stale. |

## 8. Caveats

- **Cloid collision behaviour varies by venue.** On HL, posting with an
  already-resting cloid errors. The clean "re-post all every tick" pattern
  requires modify-by-cloid, which isn't wired today (see §4 caveat).
- **Fill discovery comes from engine state, not order queries.**
  `get_perp_position` and `get_balance` reflect fill-driven updates
  immediately. Fills are auto-discovered through balance/position deltas.
- **`Pegged` order type is only live on binance-perp.** On HL and binance-
  spot it silently falls back to `Limit`. See `orders_type_research.md` §7.
- **Spot adverse selection is harder to model.** `antiselek_ema` was
  developed on perp tape; spot taker flow is different in character. Tune
  `k_adv` separately for spot.
- **No native trigger orders yet** — there's no in-venue circuit breaker.
  The kill switch (`q_pnl_gate`, `momentum_cap`) runs in the strategy and
  takes one `interval_secs` tick to react. Fast crashes can fill multiple
  rungs in that window. Mitigation: cap `base_notional` at the
  worst-case-tolerable single-tick loss.
