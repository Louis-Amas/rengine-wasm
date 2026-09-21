# relay-exposure

A small React + Bun + Vite app that replays the captured Relay production trades one
at a time and shows how the solver's per-token exposure, fees and gas build up.

It has two modes, picked automatically on startup:

- **FIXTURE · client-side fold** — replays the captured JSONL and folds the trades in the
  browser. No service needed. This is the original behaviour, unchanged.
- **LIVE FLEET · n chains · engine** — drives the `relay-fleet` service, which boots one
  anvil per real chain and runs the real rengine engine on top of them. "Next" *performs*
  the next trade on chain, and the exposure panel shows what the **engine** observed, not
  what the browser computed.

## Run — fixture mode

```sh
bun install
bun run sync     # copies the fixture to public/trades.jsonl (needed once, and after a re-capture)
bun run dev      # http://localhost:5183
bun run build    # type-check + production bundle into dist/
```

Data source: `crates/integration-tests/fixtures/relay_trades_last_10m.jsonl` — 1158 trades
from a 10 minute window of production (`header`, `chain`, `currency`, `trade` JSON Lines),
captured read-only by `scripts/relay_capture_trades.sh`.

`public/trades.jsonl` is generated and git-ignored; `bun run sync` is the only thing that
writes it, and it never touches the fixture itself.

## Run — live fleet mode

In one terminal, from the repo root, boot the fleet (needs `anvil` in `~/.foundry/bin` and a
running Docker daemon). `RELAY_FLEET_CHAINS` restricts it to a subset of the captured chains —
two is plenty and boots in well under a minute:

```sh
RELAY_FLEET_SOURCE=postgres RELAY_FLEET_CHAINS=4663,5042 RELAY_FLEET_CLICKHOUSE=0 cargo run -p relay-fleet
```

This runs PostgreSQL order polling and startup metadata locally, with no Kafka,
cluster or production connection. Set `RELAY_FLEET_SOURCE=kafka` to test the same
trades through the two existing order topics. Both modes use Anvil RPCs and the
same engine. `/fleet/status` reports `order_source`; the engine panel includes
the source health cursor. Omit `RELAY_FLEET_CLICKHOUSE=0` to test analytics too.

On this machine `relay-fleet` links DuckDB out of tree, so prefix that with:

```sh
export DUCKDB_LIB_DIR=~/.local/duckdb/1.4.4
export DUCKDB_INCLUDE_DIR=$DUCKDB_LIB_DIR
export DYLD_LIBRARY_PATH=$DUCKDB_LIB_DIR
export DYLD_FALLBACK_LIBRARY_PATH=$DUCKDB_LIB_DIR
```

Then, in another terminal:

```sh
bun run dev      # http://localhost:5183
```

The app probes `GET /fleet/status` (2.5s timeout) on load. If it answers, it enters live mode,
loads the replay list from `/fleet/trades` and sets the cursor to `performed`. If it does not,
it falls back to the fixture and shows a banner with a **retry live fleet** button; live mode
has a **use fixture** button for the other direction.

The service URL defaults to `http://127.0.0.1:5184`. Point it elsewhere with an env var:

```sh
VITE_FLEET_URL=http://127.0.0.1:5184 bun run dev
```

### What live mode changes

- **Player** — `Next` posts `/fleet/step?count=1` and waits for the engine to finalise the
  executions (a couple of seconds: each anvil mines once a second), then refreshes
  `/fleet/exposure`. `Play` repeats that one request at a time, never concurrently, pacing
  with the speed selector. The scrubber becomes "play to": releasing it posts
  `/fleet/step_to?index=N`. `Prev` and `Reset` are disabled — the chain cannot un-perform a
  trade; restart the service to start over. Buttons grey out while a request is in flight and
  a spinner shows the elapsed seconds; `{error}` responses surface in a red banner.
- **Exposure panel** — the primary number per currency id is the engine's sum of
  trade movements since the last manual reset. The service's `+received −paid` fold
  uses the same boundaries and is shown as `expected`. Gas is reported separately.
  "per chain" shows balances alongside trade deltas and reconciliation status.
  **Zero exposure ledger** resets only the ledger boundary, preserving history.
  Expired chains are excluded and listed; partial totals are explicitly labelled.
- **Engine view of this trade** — above the trade card: every execution the fleet planned,
  with its engine counterpart. Planned role vs the engine's roles, engine status, finality,
  whether `order_refs` contains the request id, the fee the engine recorded, coverage gaps,
  and each movement's wallet / asset / delta. Anything that does not line up is red.
- **Engine panel** (collapsible) — `/relay/summary` after every step: executions, movements,
  orders, discrepancies, unverifiable, coverage gaps, holdings and the ingest cursors. The
  other production routes (`/relay/holdings`, `/relay/executions`, `/relay/orders/{id}`,
  `/relay/reconciliation`) are on the same port.
- **Running totals / Pairs** stay the client-side fold, labelled as such — the live feed
  carries no `amount_usd`, so the USD columns read `—`.
- **ClickHouse link** — the fleet also boots a ClickHouse container and the engine offloads
  every Relay event to the `relay_event` table there (every 2s). When `/fleet/status` reports
  a `clickhouse` block, the header carries a link to its own `/play` UI with the user,
  password and database beside it and a button that copies all of it; browsing the events is
  ClickHouse's job, so the app does no querying of its own. Start the service with
  `RELAY_FLEET_CLICKHOUSE=0` to disable the offload — the link then simply does not appear.

## What it shows

- **Left** — exposure per chain-agnostic currency id (`eth`, `usdc`, `usdc-arc`, `usdg`, …),
  the same buckets Relay accumulates into, normalized to 18 decimals. "per chain" expands
  each token into its per-(chain, token) breakdown.
- **Player** — Prev / Play / Next / Reset, a speed selector, a scrubber, and `←` `→` `space`
  keyboard shortcuts. Progress reads "trade i of N".
- **Trade card** — request id, origin → destination chain, status and leg types,
  `user_in → user_out`, `solver_recv` / `solver_pay`, the resulting exposure delta,
  the relayer fee, the quoted fee breakdown in its fee currency, the gas actually paid on
  the fill, and the hedge rows checked against the quote and against what the legs realized.
- **Bottom** — running relayer fees per currency, gas paid per chain native, USD flow,
  and the `solver_recv → solver_pay` pairs table (played vs. total in the fixture).

In live mode the exposure panel and the trade card are replaced/augmented by the engine's own
view; see "What live mode changes" above.

## Accounting rules

- On the origin chain the solver **receives** `solver_recv`; on the destination chain it
  **pays** `solver_pay`. Exposure delta = `+solver_recv − solver_pay`, keyed by currency id.
- A `fallback` trade refunds the user on the origin chain: `+recv` then `−recv`, so it moves
  no exposure and no USD — only gas. The card labels it as such.
- Every amount is a `BigInt` of base units, scaled to 18 decimals with `10^(18−decimals)`
  and rendered as an exact decimal string (truncated for display, marked with `…`).
  Floats are used only for the `amount_usd` values the capture already contains, and only
  for display and bar scaling.
- Hedge rows are already 18-decimal fixed point. The card marks a trade as matching when the
  hedge net equals the quote, the realized legs, or the quote once the `internal_hedge`
  (app-fee / sponsor-fee) rows are excluded.

## Data caveats worth knowing

- `relayer_fee` is a bare integer with no currency attached. It is exactly
  `user_in − user_out` for 399 trades; for the rest (mostly swap destinations, where the
  `user_out` token is one the solver never holds and whose decimals differ) the app resolves
  the denomination by trying `user_out`, then `solver_pay`, then the quote's fee currency,
  and keeping the first whose implied USD is a plausible fee. The card shows which basis was
  used (`exact` / `inferred` / `unknown`); 33 trades stay `unknown` and are listed separately
  instead of being folded into the fee total.
- `fees.total` is populated on all 1150 trades that carry a fee row (8 have none); an earlier
  capture read the wrong JSON path and reported it as null throughout. Per Relay's fees-v2,
  `total = gas + fixed + price + app_fee + gateway_fee + platform_integrator_fee`, where
  `gateway_fee` **is** the platform fee's Relay share (it equals `platform_relay_fee` on every
  trade that has one) and `platform_fee` is that share plus the integrator's — so adding
  `platform_fee` to the sum would double-count. The card shows those six components, their
  `Σ components` and the reported `total`, and checks them: they agree on **all 1150** trades.
  The check is kept so a regression would show. None of it is the settlement — the quoted fee
  rarely matches `relayer_fee`.
- The platform-fee sub-block shows the bucket (`stable` 72 · `major` 287 · `minor` 347 ·
  `bridge` 322 · none 122), the relay/integrator bps split and the rule id. `bridge` is Relay's
  free bucket and renders as "not applied: bridge"; the 122 trades with no platform block at
  all render as "not applied: exempt".
- `user_out.id` is null for 123 trades and `user_in.id` for 76 (tokens outside Relay's
  `currencies` table); `solver_recv` / `solver_pay` always have an id.
- 145 trades realized something other than what the quote said, and 17 legs have
  `realized: null`; the card shows quote and realized side by side.
- Three chains have a non-gas-token native (Arc: USDC, Tempo: USD, Stable: gUSDT), so the
  gas table is denominated per native symbol rather than assuming ETH.

## Live-feed caveats

- `/fleet/trades` returns the fixture's `trade` shape minus the fields the service does not
  replay: no `origin_type` / `destination_type`, no `created_at` / `updated_at`, no
  `amount_usd` anywhere, and `fees.currency` carries only an `id`. The app fills the fee
  currency's decimals from whichever leg of the same trade holds that currency id, and the
  chips and USD columns that have no data are simply not rendered. With no prices, the
  relayer-fee denomination heuristic can only report `exact` or `unknown`.
- `exposure.engine[*].received_fixed18` / `paid_fixed18` are always `"0"`; only `net_fixed18`
  is populated on the engine side. The panel therefore compares nets.
- `by_chain[*].status` currently reads `Unverifiable("incomplete or provisional evidence")`
  for every row on anvil, because the engine cannot see native transfers without traces
  (`trace mode Off`). The panel colours `Reconciled` green, `Discrepancy` red and anything
  else amber, so this shows up as amber rather than as a failure.
- `/relay/summary` returns the holdings *rows*, not a count; the panel counts them.

## Trade ledger and expiry

Live exposure now sums the engine's trade movements, excluding gas and treasury
transfers. **Zero exposure ledger** persists a new block boundary on each chain;
subsequent totals count only later trades, including after an engine restart.
This does not tear down the fleet or erase trade history. The expected fold uses
the same boundaries.

Balances and exposure from a chain expire after three configured block times.
Expired/missing chains are excluded and listed as stale; the ledger is retained.
The dashboard refreshes while paused and removes cached totals at their expiry.
Live anvils now mine one-second blocks while idle. The engine API exposes the
same behavior at `GET /relay/exposure` and `POST /relay/exposure/reset`.
