# Smart-Order Support — Research & Gap Analysis

Survey of "smart" order types supported by the venues rengine has adapters for
(Hyperliquid, Binance Spot, Binance Perp), the corresponding wiring state in
the rengine adapters, and a recommended prioritisation for closing the gaps.

The bottleneck across the board is the `rengine_types::OrderInfo` domain
object: it can only express `(side, price, size, tif, order_type ∈ {Limit,
Market, Pegged}, cloid)`. Every "smart" order type below exists in the venue
APIs and (mostly) in the adapter request structs already — but is unreachable
from a strategy because there is no field on `OrderInfo` to carry the extra
parameters (trigger price, iceberg quantity, trailing delta, working type,
group ID, etc.).

## 1. Trigger orders — stop-loss / take-profit

A resting "if/then": when last-trade or mark price crosses `trigger_px`, the
venue posts a child order (market or limit at `limit_px`) on your behalf. Used
for protective stops, TP exits, and as the building block for brackets.

| Venue         | Native?                                                    | Adapter struct                                                              | Reachable from strategy?                            |
| ------------- | ---------------------------------------------------------- | --------------------------------------------------------------------------- | --------------------------------------------------- |
| Hyperliquid   | Yes — `Trigger { isMarket, triggerPx, tpsl: "tp"\|"sl" }`  | `Trigger` defined at `crates/hyperliquid/src/execution.rs:47`               | No — `from_order_info` only emits `Order::Limit`    |
| Binance Spot  | Yes — `STOP_LOSS`, `STOP_LOSS_LIMIT`, `TAKE_PROFIT`, `TAKE_PROFIT_LIMIT` | `BinanceOrderType` variants exist at `crates/binance-spot/src/execution/types.rs:112-115` | No — `from_tif` never returns them                  |
| Binance Perp  | Yes — `STOP`, `STOP_MARKET`, `TAKE_PROFIT`, `TAKE_PROFIT_MARKET`         | `BinancePerpOrderType::{Stop, StopMarket, TakeProfit, TakeProfitMarket}` at `binance-perp/src/execution/types.rs:19-22` | No — `from_order` only emits Limit/Market |

**Why it matters for MM**: not essential for quoting, but invaluable for
circuit breakers — "if the index moves > X%, fire a market stop on the
inventory side". Today the only option is to simulate that in-strategy by
polling and posting a market order, which is slower and racy.

**What rengine needs**: extend `OrderType` with something like
`StopLoss { trigger_px: Decimal, child: ChildKind }` (`ChildKind = Market |
Limit(price)`), plus a `Tpsl` discriminant for HL semantics. ~50 lines across
`rengine_types` and the three adapters.

## 2. Order grouping — OCO / OTO / OTOCO / brackets

A set of orders linked by a state machine on the venue:

- **OCO** (One-Cancels-Other): two orders; when one fires, the other cancels.
  Classic protective leg: TP + SL around an open position.
- **OTO** (One-Triggers-Other): one order; when it fills, it spawns another.
- **OTOCO**: OTO whose triggered child is an OCO pair — entry + bracket
  (TP + SL).

| Venue         | Native?                                                                  | Adapter                                                          |
| ------------- | ------------------------------------------------------------------------ | ---------------------------------------------------------------- |
| Hyperliquid   | Partial — `BulkOrder.grouping` accepts `"na" \| "normalTpsl" \| "positionTpsl"` | `grouping: "na"` hardcoded at `execution.rs:391, 667, 760`      |
| Binance Spot  | Full — `sor/order`, `orderList/oco`, `orderList/oto`, `orderList/otoco` endpoints | Not implemented                                                  |
| Binance Perp  | No native OCO — emulated via linked TP/SL `closePosition=true` orders    | Not implemented                                                  |

**Why it matters for MM**: useful for inventory unwind in non-perp markets
(where `ReduceOnly` doesn't exist — see §9). On spot, an OCO pair
`(TakeProfitLimit at +k·σ, StopLossLimit at -k·σ)` placed on top of each fill
*automates* the round-trip closure. Without OCO you have to keep listening for
fills and post the exit manually.

**What rengine needs**: a new shape at the `ExecutionRequest` level — e.g.
`ExecutionRequest::OrderbookGroup { ... }` — because `OrderActions::BulkPost`
is intrinsically a flat list. Larger refactor than the others.

## 3. Iceberg / hidden orders

Post a large order but only show a slice of the size on the public book; the
venue refills the visible slice as it fills. Reduces information leakage on
big resting size.

| Venue         | Native?                                                                  | Adapter                              |
| ------------- | ------------------------------------------------------------------------ | ------------------------------------ |
| Hyperliquid   | No native iceberg                                                        | n/a                                  |
| Binance Spot  | Yes — `icebergQty` parameter on any GTC `LIMIT` or `LIMIT_MAKER`         | Not in `BinanceCreateOrderReq`       |
| Binance Perp  | No                                                                       | n/a                                  |

**Why it matters for MM**: critical for the *outer rungs* of a ladder when
sizes get big. A 50-BTC bid sitting on the book invites adverse selection
("someone clearly needs liquidity, let me front-run"). A 5-BTC visible /
50-BTC iceberg hides the rest.

**What rengine needs**: `OrderInfo` gains an `iceberg_qty: Option<Decimal>`.
One field, one adapter passes it through.

## 4. Trailing stop

A stop whose trigger price *follows* the favourable direction by a
`trailingDelta` (basis points or absolute). Locks in profit as it goes.

| Venue         | Native?                                                                  | Adapter                                                                  |
| ------------- | ------------------------------------------------------------------------ | ------------------------------------------------------------------------ |
| Hyperliquid   | UI feature; API does it client-side (no `trailingPx` API field)          | n/a                                                                      |
| Binance Spot  | Yes — `trailingDelta` (in 0.01% units) on any stop/TP order type         | Not implemented                                                          |
| Binance Perp  | Yes — `TRAILING_STOP_MARKET` order type with `callbackRate`              | `BinancePerpOrderType::TrailingStopMarket` exists at line 23 but unreachable |

**Why it matters for MM**: mostly useful at the *position* level — "after this
position is +0.5%, trail by 0.2%". Not relevant inside a quoting loop. Nice
for the inventory exit policy.

## 5. Native TWAP

Tell the venue "fill 100 ETH over 30 minutes" and the venue slices the order
internally. Saves running a TWAP loop client-side.

| Venue         | Native?                                                                  | Adapter                                                          |
| ------------- | ------------------------------------------------------------------------ | ---------------------------------------------------------------- |
| Hyperliquid   | Yes — dedicated `twapOrder` action                                       | Not in `Actions` enum                                            |
| Binance Spot  | No native TWAP — assembled via `algo` endpoints (different API surface)  | n/a                                                              |
| Binance Perp  | Yes — `/sapi/v1/algo/futures/newOrderTwap` (Algo API, separate endpoint) | Not implemented                                                  |

**Why it matters for MM**: `strategies/twap` already does this client-side,
which is fine. Native versions are better (lower latency, fewer rate limits)
but it's a "nice to have".

## 6. Native Scale (ladder)

Send one request, venue places N sub-orders at evenly-spaced prices with a
chosen size distribution.

| Venue         | Native?                                                                  | Adapter |
| ------------- | ------------------------------------------------------------------------ | ------- |
| Hyperliquid   | UI feature only — no documented API endpoint (just emits N regular limits) | n/a   |
| Binance Spot  | No                                                                       | n/a     |
| Binance Perp  | No native scale                                                          | n/a     |

**Bottom line**: keep doing scale client-side. Even HL's "scale" is just
batched limits under the hood.

## 7. Pegged orders

Price tracks a reference: top-of-book, opposite-side TOB, mid, etc. Venue
moves the order for you; no requote loop needed.

| Venue         | Native?                                                                  | Adapter                                                                          |
| ------------- | ------------------------------------------------------------------------ | -------------------------------------------------------------------------------- |
| Hyperliquid   | No native peg                                                            | `OrderType::Pegged` silently falls back to plain limit                           |
| Binance Spot  | No native peg                                                            | `BinanceOrderType::Pegged` variant exists but `from_order_info:206` falls back to `Limit` — dead path |
| Binance Perp  | **Yes** — `priceMatch ∈ {QUEUE, OPPONENT, OPPONENT_5/10/20, QUEUE_5/10/20}` | **Wired** at `binance-perp/src/execution/types.rs:120` — sets `priceMatch="QUEUE"` when `OrderType::Pegged` |

**This is the only smart-order primitive that's actually live in rengine**,
and only on binance-perp. Setting `OrderType::Pegged` on a binance-perp order
gives free top-of-queue tracking with no requote loop. On Hyperliquid and
binance-spot it's a no-op: the strategy *thinks* it's pegged, but isn't.

**Footgun**. Either delete the variant from the latter two adapters or surface
it as a runtime error.

## 8. Smaller features worth knowing

| Feature                                                            | Hyperliquid                              | Binance Spot                                  | Binance Perp                                       | In rengine |
| ------------------------------------------------------------------ | ---------------------------------------- | --------------------------------------------- | -------------------------------------------------- | ---------- |
| **FOK (fill-or-kill)**                                             | No (only Gtc/Ioc/Alo)                    | Yes                                           | Yes (`Fok` variant in `BinancePerpTimeInForce`)    | No FOK in `TimeInForce` enum |
| **Self-trade prevention modes** (EXPIRE_TAKER/MAKER/BOTH)          | Account-level setting                    | Per-order `selfTradePreventionMode`           | Yes                                                | No         |
| **closePosition flag** (perp: TP/SL closes whole position)         | Implicit via `positionTpsl` grouping     | n/a                                           | Yes                                                | No         |
| **Working type** (mark vs last price for triggers)                 | TP/SL fires on mark by default           | n/a                                           | Yes — `workingType: MARK_PRICE \| CONTRACT_PRICE`  | No         |
| **Good-till-date (GTD)**                                           | No                                       | `GTD` TIF                                     | `GTD` TIF                                          | No         |

## 9. ReduceOnly is perp-only

`TimeInForce::ReduceOnly` is a *position*-reducing flag, and spot has no
position direction — you either hold the asset or you don't, so there's
nothing to "reduce". Hyperliquid spot rejects orders with `reduce_only=true`;
Binance spot has no such flag. The rengine type system doesn't prevent
setting `TimeInForce::ReduceOnly` on a spot order — it just bounces at the
venue.

For spot MM, the equivalent self-correcting trick is different: cap the
build-side ladder size by current balance.
`size_i = min(weight_i * base_notional, available_quote_balance / price_i)`.

## Prioritisation for MM

In order of PnL impact:

1. **Fix or remove the broken `Pegged` paths on Hyperliquid and binance-spot.**
   Currently a silent no-op — the strategy *thinks* it's pegged but isn't.
   Few lines.
2. **Iceberg on binance-spot.** Single field on `OrderInfo`. Day of work. Real
   impact at scale where outer-rung sizes attract adverse selection.
3. **Trigger / stop orders on all three.** The structs exist; just need
   `OrderType::Stop { trigger_px, child }` plumbing. Half-day per adapter.
   Important for circuit breakers and inventory protection — not for the
   quoting loop itself.
4. **`workingType` on binance-perp triggers** — comes for free once #3 lands.
5. **`closePosition` flag on binance-perp** — one bool, makes inventory
   unwinds cleaner on Binance.
6. **OCO / OTO / OTOCO** — only matters for spot MM with auto-bracketing.
   Significant work (`ExecutionRequest` layer needs a group variant).
7. **Native TWAP** — skip. Client-side TWAP (`strategies/twap`) is fine.
8. **Trailing stop** — skip for MM; revisit if/when there are
   position-management strategies.

## Sources

- [Hyperliquid order types](https://hyperliquid.gitbook.io/hyperliquid-docs/trading/order-types)
- [Hyperliquid exchange API endpoint](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/exchange-endpoint)
- [Binance spot trading endpoints (OCO/OTO/OTOCO, iceberg)](https://developers.binance.com/docs/binance-spot-api-docs/rest-api/trading-endpoints)
- [Binance trailing stop FAQ](https://developers.binance.com/docs/binance-spot-api-docs/faqs/trailing-stop-faq)
- [Binance derivatives change log (priceMatch, workingType)](https://developers.binance.com/docs/derivatives/change-log)
