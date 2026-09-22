# Rebalancing: current target rules and proposed fastest-route strategy

**Design explanation only — no strategy implementation or live changes.**
Based on the local `~/Clones/solver` checkout, HEAD `e2f5bdeebe`, inspected on
22 September 2026. “Current” below means that checkout, not a verified production
configuration. The proposed strategy would run in the crank-owned state model.

For the fuller accounting model adapted from the Notion design, see
[Trading-engine edge ledger](relay-edge-ledger-engine.md). It extends the simple
examples below with pre-debit demand coverage, on-time versus delayed commitments,
partial settlement, replacement groups and arrival cooldowns. Where those cases
apply, use that document's accounting rules rather than treating all expected
incoming funds as permanently covering a deficit.

## Copy into Miro — how we write this using the trading engine

These blocks describe the proposed engine integration. The engine already has
producers, MPSC updates, state, transformers, strategies and execution dispatch.
The rebalance graph, bridge-operation model and atomic reservation gate described
below still need to be added. Neither strategy is enabled by this document.

### Board overview

```text
REBALANCING IN THE TRADING ENGINE

Producers collect facts → MPSC → Crank updates its in-memory ledger
→ Transformers calculate available inventory and route costs
→ Strategy chooses a rebalance
→ Crank validates and reserves funds atomically
→ Background executor performs the bridge
→ Producers report progress through MPSC

The ledger stays inside crank throughout this loop.
The strategy reads state and proposes an operation; it does not call RPC,
read Redis, query a database or submit the bridge itself.
```

```mermaid
flowchart LR
    P["PRODUCERS<br/>Balances, targets, routes, bridge progress"]
    Q["MPSC"]
    subgraph C["TRADING ENGINE / CRANK"]
        U["Apply updates"]
        T["Transformers<br/>Inventory + route costs"]
        S["Strategy<br/>Choose rebalance"]
        R["Reconcile + reserve<br/>In-memory bridge lock"]
        L["In-memory ledger<br/>Balances + active operations"]
        U --> T --> S --> R
        U -.-> L
        L -.-> T
        L -.-> S
        R -.-> L
    end
    E["BACKGROUND EXECUTOR<br/>Submit and follow bridge"]
    P --> Q --> U
    R --> E
    E -->|"Progress facts via producers"| P
```

### Producers — collect facts, not decisions

```text
PRODUCERS

Balance producer → absolute balance, asset, wallet, chain and block evidence.
Target producer → target, refill threshold, source floor and risk limits.
Route producer → provider, origin, destination, asset, fees, capacity and health.
Bridge progress producer → operation/leg ID, transaction evidence, debit,
                          arrival, failure or uncertain status.
Timing producer → route, amount bucket and measured time until funds are usable.

All send prepared updates through MPSC.
RPC, provider API calls, decoding and retries happen outside crank.
Crank applies the facts to memory; producers do not mutate the ledger directly.
```

### Transformers — prepare the inputs shared by both strategies

```text
INVENTORY TRANSFORMER

Read observed balances, targets and active bridge operations from memory.
Calculate spendable source inventory after reservations and source floors.
Calculate destination deficits after expected incoming funds.
Do not count a debit or credit twice when it enters an observed balance.

ROUTE TRANSFORMER

Read route capabilities, fees, capacity, health and completion-time observations.
Maintain eligible directed routes and automatically learned time estimates.
Update only affected holdings and edges when new facts arrive.

Output: derived inventory values and a prepared route graph for strategies.
No network or database access in either transformer.
```

### Strategy A — express today's target rules in the engine

```text
TARGET / PRIORITY STRATEGY

Wake when relevant inventory, target, route or operation state changes.
If effective destination inventory is below its refill threshold:
  1. Calculate how much is needed to reach its target.
  2. Filter sources using the existing currency and routing rules.
  3. Rank sources by the existing priority tiers and free inventory.
  4. Choose the permitted bridge workflow; preserve its provider-selection rules.
  5. Propose a transfer limited by available funds, capacity and risk limits.

Preserve the separate surplus-withdrawal and currency-specific policies too.
Output: proposed operation containing source, destination, asset, amount and route.
Crank must accept and reserve it before the executor can submit anything.

This ports the decision policy, not the solver's Redis locks or job architecture.
```

### Strategy B — use Dijkstra instead of priority-based route ranking

```text
FASTEST-ROUTE STRATEGY

Use the same inventory, target thresholds and reservation mechanism as Strategy A.
For a destination deficit:
  1. Select a transfer chunk and eligible funded sources.
  2. Read the prepared graph from memory.
  3. Search with Dijkstra for the lowest total estimated completion time.
  4. Propose the chosen source, amount and sequence of bridge legs.

Node = chain/location + asset, expanded with amount/fee state when required.
Edge = executable rebalance route through a particular provider.
Cost = automatically estimated seconds until funds are usable at the next node.

Only eligible routes enter the search. Fees, capacity and risk remain constraints.
The executor follows the legs in order; intermediate funds stay reserved.
Run a bounded search; if it becomes heavy, compute a versioned proposal in a
background planner and have crank revalidate it against current state.

Choose A or B for an inventory domain; do not enable competing policies by default.
```

### The common execution boundary — reconcile when the lock is spawned

```text
CRANK ACCEPTS A PROPOSAL

Recheck current ledger + existing reservations + route validity.
If valid, reserve source funds and record expected incoming funds together.
Create the bridge-operation entry in the same synchronous state transition.
This entry IS the in-memory bridge lock. There is no Redis or DB lock lookup.
Validate and reserve each accepted proposal before accepting the next one.

Then hand the accepted operation to a background executor.
The executor handles submission, confirmations, claims and subsequent legs.
Progress returns through MPSC and crank reconciles reservations with evidence.
Completion or proven cancellation releases the appropriate commitments.
A timeout alone does not release funds.

Background persistence: Crank → DuckDB → ClickHouse.
Execution waits for required recovery-journal durability outside crank.
After a restart, reconstruct and reconcile pending operations before spending.
```

### What writing these components actually requires

The engine's current strategy runtime initializes subscriptions/configuration and
returns execution requests from its execution function. Transformers run before
strategies, with their resulting indicators applied first. We can use that
lifecycle for both policies, but a bridge proposal is a **new typed execution
contract**, not an existing fully supported bridge API.

| Engine component | Work needed for these rebalancing strategies |
|---|---|
| Producers / actions | Reuse balance and transaction evidence readers; add prepared route, timing and bridge-progress updates. |
| Crank-owned state | Extend the ledger with indexed rebalance operations, reservations and route state. |
| Transformers | Derive inventory/deficits and learned route weights. Existing `State.indicators` holds scalar values; a structured graph needs a suitable typed state/read interface. |
| Strategy bindings and subscriptions | Expose the necessary inventory, graph and operation views to the strategy runtime, and trigger on their changes. Do not assume the current WASM interface already exposes them. |
| Strategy policy | Implement either target/priority selection or Dijkstra selection over those prepared inputs. |
| Acceptance gate | Add atomic in-memory validation and reservation before dispatch; strategy reads alone cannot prevent two proposals spending the same funds. |
| Bridge executor | Add provider-specific leg execution and return progress through MPSC. Existing pending EVM transaction labels alone do not represent a whole multi-chain bridge operation. |
| Recovery writer | Journal accepted operations and attempts in the background; restore and reconcile them at startup. |

## Copy into Miro — pseudocode

Conceptual interfaces below are proposed, not existing engine APIs. Each block
can be pasted into its own Miro text/code card. `strategy` is either the target
policy or the Dijkstra policy for the inventory domain.

### 1. Producers: external reads → prepared MPSC updates

```text
async balance_producer():
    while running:
        balances = await read_chain_balances()
        inbox.send(BalancesObserved(balances, chain_evidence))

async route_producer():
    while running:
        routes = await read_provider_routes_fees_capacity_and_health()
        inbox.send(RoutesObserved(routes))

async bridge_progress_producer(operation):
    progress = await observe_bridge_transactions_and_arrivals(operation)
    inbox.send(BridgeProgressObserved(operation.id, progress))
    if progress.proves_funds_usable:
        inbox.send(RouteTimingObserved(route, amount_bucket, elapsed_seconds))
```

Producers also handle polling cadence, retries and decoding. A successful RPC
response is not evidence that a bridge completed; timings end at usable funds.

### 2. Crank: apply → transform → decide → reserve

```text
state = recovered_and_reconciled_state()

while update = await inbox.receive():
    changed = state.apply(update)
    reconcile_affected_operations(state, changed)  // memory only

    inventory = inventory_transformer.update(state, changed)
    graph = route_transformer.update(state, changed)

    if strategy.is_triggered_by(changed):
        proposals = strategy.decide(read_view(state, inventory, graph))

        for proposal in proposals:
            operation = reconcile_and_reserve(state, proposal)
            if operation was accepted:
                background_outbox.try_enqueue(operation)

    storage_outbox.try_enqueue(state.changes_to_persist())
```

Waiting for inbox input is normal. After receipt, the decision/reservation path
does no RPC, Redis access, DB read or awaited database write. Queue handoffs must
never silently drop accepted operations: if a bounded queue is full, retain the
pending handoff and stop accepting new work until delivery can resume. The
background task encodes and writes records. Transformers/searches also need
bounded CPU work; no I/O does not automatically mean fast.

### 3. Shared inventory transformer

```text
for holding affected by an update:
    available[holding] = observed_balance[holding]
                       - outgoing_commitments_not_yet_in_balance[holding]
                       - other_unreflected_spend_commitments[holding]
                       - required_source_floor[holding]

    projected[holding] = observed_balance[holding]
                       + incoming_credits_not_yet_in_balance[holding]
                       - outgoing_commitments_not_yet_in_balance[holding]
                       - other_unreflected_spend_commitments[holding]

    needs_refill[holding] = projected[holding] < refill_threshold[holding]
    deficit[holding] = max(0, target[holding] - projected[holding])
```

These are the common accounting concepts. Strategy A must retain the existing
currency-specific source-floor, reservation and threshold exceptions. Expected
incoming funds affect projected inventory but are not spendable yet.

### 4. Strategy A: current target / priority policy

```text
decide(view):
    destination = choose_destination_needing_refill(view)
    if destination is absent:
        return evaluate_existing_surplus_and_special_policies(view)

    sources = eligible_sources(destination, view)
    sources = rank_by_existing_currency_tiers_then_free_balance(sources)

    for source in sources:
        amount = min(view.deficit[destination],
                     view.available[source],
                     destination_risk_headroom(destination))

        route = choose_existing_bridge_workflow(source, destination, amount)
        // Dedicated rail or existing provider-selection policy, using prepared data.
        if route exists and amount_meets_all_limits(amount, route):
            return Proposal(source, destination, amount, route, view.version)

    return NoAction
```

This shows the main refill decision; the solver's additional swap/withdrawal
policies need their own rules and can produce additional proposals. It is not
an exhaustive port of those special cases.

### 5. Strategy B: fastest route using Dijkstra

```text
decide(view):
    destination = choose_most_urgent_deficit(view)
    if destination is absent:
        return NoAction

    chunk = choose_transfer_chunk(view.deficit[destination])
    graph = eligible_graph_for(destination, chunk, view)
    // Freeze costs for this search. Include amount / fee-budget state if needed.
    // Add a virtual source with zero-cost edges to eligible funded origins.

    path = dijkstra(graph, virtual_source, goal = deliver_at_least(chunk))
    if path is absent:
        return NoAction  // A bounded chunk policy may try a smaller amount.

    return Proposal(path.origin, destination, chunk, path.legs, view.version)

on_completed_route_timing(route, amount_bucket, seconds):
    estimate = timing_model[route, amount_bucket]
    estimate.mean = alpha * seconds + (1 - alpha) * estimate.mean
    estimate.sample_count += 1
    estimate.updated_at = now
```

The transformer maintains the timing model; the strategy reads it. Initialize
new edges with a credible conservative ETA, never an implicit zero. Stale,
failed and timed-out routes update eligibility/confidence as described below.
After a reservation, refresh affected availability before planning another
chunk. The goal tests net usable output, so fees cannot make the path appear to
deliver more than it actually does.

### 6. Spawn the bridge lock: one atomic in-memory transition

```text
reconcile_and_reserve(state, proposal):
    reconcile_affected_holdings_and_operations(state, proposal)

    if not still_feasible(proposal, state):
        return Rejected  // Replan with current inventory / route evidence.

    operation = new_operation_with_unique_id(proposal)

    // One state transition; no await, no Redis, no DB lookup:
    state.reserve_source_and_fees(operation)
    state.register_expected_destination_credit(operation)
    state.reserve_intermediate_route_commitments(operation)
    state.active_bridge_operations.insert(operation.id, operation)
    state.pending_execution_handoffs.insert(operation.id)

    return Accepted(operation)
```

The active operation and its reservations are the logical bridge lock. Crank
owns them. Even if several strategies made proposals from the same snapshot,
this gate checks each against reservations accepted before it.

### 7. Background execution and feedback

```text
async execute(operation):
    await journal.ensure_durable(operation.intent)

    for leg in operation.legs:
        await crank_authorizes_leg(operation.id, leg.id)
        // Includes usable intermediate funds and current execution constraints.
        attempt = prepare_identifiable_attempt(operation.id, leg.id)
        await journal.ensure_durable(attempt)
        result = await submit_and_follow_bridge(attempt)
        inbox.send(BridgeProgressObserved(operation.id, leg.id, result))

        if result is uncertain or failed:
            return  // Keep commitments until evidence permits release/recovery.

        // Next leg waits for evidence to be applied and authorized by crank.

on_bridge_progress_in_crank(update):
    apply_evidence_once(update.operation_id, update.leg_id, update.evidence)
    reconcile_affected_operations(state, update)
    if settlement_is_accounted_for or cancellation_proves_funds_available:
        release_completed_commitments()
```

Only the executor waits for durability and external execution. The crank keeps
processing MPSC updates. Retries reuse operation/leg identities and reconcile
uncertain attempts before another submission. Startup uses the journal plus
producer evidence to restore reservations before enabling strategy execution.

## 1. Current strategy — Miro flowchart

The main automatic rebalancer checks targets every 10 seconds when enabled.
It chooses sources using currency-specific priorities and free inventory, then
uses the corresponding bridge/provider workflow. It does not run Dijkstra over
a single graph of all available routes.

```mermaid
flowchart LR
    A["Check balances and targets"] --> B["Account for incoming funds<br/>and reserved inventory"]
    B --> C{"Below refill threshold?"}
    C -->|"Yes"| D["Choose eligible source<br/>using configured priorities"]
    D --> E["Size transfer toward target<br/>Check limits and bridge availability"]
    E --> F["Queue bridge job"]
    C -->|"No"| G["Check surplus withdrawal<br/>and currency-specific rules"]
    G -->|"Eligible"| F
    G -->|"No action needed"| H["Wait for next check"]
```

The diagram simplifies the decision branches. In code, currency-specific swap
checks can also run after a refill decision; these are not all mutually exclusive.

### How the current target decision works

| Decision | Current behavior |
|---|---|
| Trigger | A scheduled 10-second pass, coordinated with Redis/Redlock per currency. |
| Destination inventory | The main trigger uses `balance + incomingBalance - reservedAppBalance`, normalized to canonical currency units. |
| Refill threshold | A valid explicit `depositThreshold` below target takes precedence. Otherwise use `target × rebalancePercentage`, defaulting to 0.5 in the trigger. A priced currency's multiplier-derived threshold is clamped to be no more than $1M below target. |
| Refill amount | Aim for `target - effective destination inventory`, limited by source free balance, destination risk headroom and minimum bridge size. There are currency-specific in-flight adjustments. |
| Source inventory | Uses liquid main-EOA inventory after application reservations. It is not simply the total wallet balance across every address. Source floors and exceptions are currency-specific. |
| Source choice | Filter unsupported/disabled sources, apply routing priorities, then generally prefer more free balance within the selected tier. Skip unavailable or already-in-flight candidates where the path requires it. |
| Surplus withdrawal | ERC-20 paths use explicit withdrawal thresholds or buffered target thresholds, with a priced $1M clamp. Withdrawable amount is based on liquid inventory above target and is bounded by destination risk limits. ETH uses its canonical-bridge withdrawal workflow. |
| Provider choice | Some paths select a dedicated rail directly. The generic fast-bridge selector filters supported/capacity-eligible routes, sorts by fee basis points then absolute fee, and applies a fee cap. |
| Coordination | Existing code uses Redis route/job locks and Redis-backed in-flight balances. Bridge workers submit, follow completion, update in-flight accounting and release locks. |

Concrete source preferences in this checkout include:

- **USDC:** Gateway first, then a fast-finality tier, then other origins, unless
  a routing policy overrides the default. Within tiers, candidates are ordered
  by free balance. Gateway availability subtracts pending withdrawals and fees.
- **USDT0 destinations:** Polygon, then Ethereum, then other eligible mesh origins,
  subject to the policy and route restrictions.
- **ETH:** compatible base-chain routes, positive free balance and a preference
  for the base chain, with a restricted set of exits when funding Ethereum.
- **Special workflows:** USDM, USDG, swaps, hub sweeps and exchange paths have
  additional rules. This is the main chain-inventory strategy, not an exhaustive
  description of every EOA gas-funding or exchange-funding job.

Example: a target is 100, the refill threshold is 50, and effective inventory is
40. The strategy tries to bring in 60, if a permitted source and the relevant
limits allow it. It does not rebalance on every small deviation below 100.

## 2. Proposed strategy — Miro flowchart

**Keep target-based demand. Replace source/route ranking with the fastest eligible
path through a graph.** “Best” means the lowest estimated time until the needed
funds are usable, subject to inventory, fee and risk constraints.

```mermaid
flowchart LR
    A["Read in-memory balances<br/>targets and active bridge operations"]
    B["Find a destination deficit<br/>and available source inventory"]
    C["Build eligible route graph<br/>Edge weight = estimated seconds"]
    D["Dijkstra<br/>Choose fastest feasible path"]
    E["Reconcile and reserve in crank<br/>Create in-memory bridge lock"]
    F["Execute route in background"]
    G["Producers report progress<br/>Update ledger and learned timings"]
    A --> B --> C --> D --> E --> F --> G
    G --> A
```

All inputs to the decision come from memory. Producers maintain balances,
targets, route capabilities, fee/capacity estimates, provider health and measured
timings. Network requests and database reads are outside strategy evaluation.
Graph preparation can be maintained incrementally by a transformer. The strategy
runs a bounded search over a consistent graph/state version; a stale proposal is
rechecked by crank before any funds are reserved.

### The graph

- **Node:** a location holding a specific asset, such as `Base / USDC` or
  `Polygon / USDC`. A location can also be a Gateway or exchange account if
  execution and accounting for that location are supported.
- **Directed edge:** an executable rebalance route from one node to another.
  Different providers between the same nodes are separate edges. Reverse routes
  are separate and may have different timings, fees, capacity or availability.
- **Edge weight:** automatically estimated completion time in seconds for that
  route and transfer-size bucket. It is nonnegative and fixed during one search.
- **Eligibility:** supported assets, fresh observations/quotes, usable provider,
  sufficient capacity, permitted source/destination, acceptable fees, source
  reserve floor and destination headroom. A cheap time score cannot override
  these constraints.

For the first version, bridge the same canonical asset between chains. A USDC
node and a USDT node are not interchangeable: conversion requires an explicit
swap edge with its own output, fee, timing and capacity model.

### Example graph for Miro

These numbers are illustrative, not measurements of these chains or providers.
Assume each route has enough capacity and meets all constraints for the transfer.

```mermaid
flowchart LR
    A["Ethereum / USDC"] -->|"Direct bridge: 90 seconds"| D["Base / USDC"]
    A -->|"Bridge: 20 seconds"| B["Polygon / USDC"]
    B -->|"Bridge: 25 seconds"| D
```

Dijkstra chooses **Ethereum → Polygon → Base: 45 seconds**, rather than the
90-second direct route. The second leg executes only after the intermediate
funds are usable. The intermediate arrival belongs to this operation and is
reserved for its next leg; another strategy cannot spend it.

### How time costs are calculated automatically

For each directed provider route and amount bucket, producers track a leg from
**ready/accepted for execution** to **funds confirmed usable at the next node**.
This includes submission delay, required confirmation/attestation, claiming and
other required steps. It is not RPC response time, crank time or ClickHouse lag.

A proposed starting estimator is a recency-weighted mean:

```text
new_estimate = alpha × newly observed duration
             + (1 - alpha) × previous estimate
```

`alpha` is a configurable smoothing parameter. Each estimate also carries a
sample count, last-updated time and health/reliability state. Producers send
prepared timing updates through MPSC; a transformer updates the graph weights.

- New routes can start from a conservative provider ETA plus measured local
  execution overhead, explicitly marked low-confidence. No sample and no
  credible ETA means unavailable for automatic selection, not zero seconds.
- Stale estimates lose eligibility or receive an explicit conservative time
  allowance. Repeated failures can disable an edge until its health recovers.
- Timeouts and stuck operations must affect health/estimation; learning only
  from quick successful transfers would make unreliable routes look fast.
  Timeout duration is a lower bound on completion time, not a successful sample.
- Keep p50/p90/p99 for inspection. Use additive expected-time estimates as the
  initial routing cost. Summing per-edge p99 values does not produce a path p99.

### Amounts, fees and what Dijkstra can guarantee

For a chosen destination and transfer chunk, add a virtual source connected to
eligible funded sources with zero-cost edges. Dijkstra then finds the lowest
summed time in the eligible graph. Zero-cost source edges are valid; real route
edges never get a negative time weight.

**The graph must include the information that changes downstream feasibility.**
If fees, swaps or amount-dependent limits change the usable quantity along a
path, a plain `(chain, asset)` node is insufficient. Use expanded states such as
`(location, asset, amount bucket)` and, when enforcing a total fee budget,
remaining fee-budget buckets. Transitions carry conservative post-fee amounts.
A destination is reached only when its required usable amount is available.
This keeps Dijkstra valid on the frozen, nonnegative-weight graph. It is an
optimum for that discretized model, not a guarantee about future real-world time.

For multiple deficits, choose an urgency policy first, reserve one selected
transfer, and recompute remaining availability before planning the next. If no
source can fund the full deficit, plan eligible chunks. This sequential use of
Dijkstra is not a globally optimal multi-commodity flow or split-transfer
scheduler; such an optimizer would be a separate extension.

## 3. Reconciliation is required when a bridge lock is spawned

**Before creating a bridge lock, crank must reconcile the proposed transfer with
its current in-memory ledger and all existing reservations.** This is a small,
local accounting check for the affected holdings and route. It does not query
Redis, read a database, call RPC, or rescan the entire transaction history.

```mermaid
flowchart LR
    P["Strategy proposes a route and amount"]
    R["Crank reconciles current balances<br/>pending transfers and reservations"]
    V{"Still valid?"}
    L["Atomically reserve inventory<br/>and create in-memory bridge lock"]
    E["Hand off execution"]
    W["Defer or replan"]
    P --> R --> V
    V -->|"Yes"| L --> E
    V -->|"No or stale evidence"| W
```

Within the same crank turn, with no await between validation and reservation:

1. Check that the proposal's identities, route/quote validity and balance evidence
   are still usable. Recompute availability from current state, even if another
   operation was reserved after the route was selected.
2. Check the source floor, other spending commitments, destination projected
   inventory, bridge/provider capacity and any incompatible active operations.
3. Reserve the source amount and required fees. Register expected destination
   credit and the route's intermediate commitments. Create a unique operation ID
   and bridge-lock entry together.
4. Only then hand off the operation to its executor. Later strategies immediately
   see the reservation and cannot plan to spend the same inventory.

A “bridge lock” here is a **logical in-memory operation/reservation entry** owned
by crank. It is not a mutex or a Redis lock. Its proposed fields include operation
ID, route and leg IDs, holdings, reserved amounts/fees, expected credits, evidence
references, state and progress timestamps.

### Accounting at spawn and as balances update

Conceptually:

```text
available_to_send = latest observed source balance
                  - outgoing commitments not yet reflected in that observation
                  - other unreflected spend commitments
                  - required source floor

projected_destination = latest observed destination balance
                      + expected incoming credit not yet reflected
                      - outstanding outgoing/spend commitments not yet reflected
```

Each debit/credit must be counted once. The operation tracks whether its source
debit or destination credit is already included in the relevant pinned balance
checkpoint, using transaction identity and chain-point evidence. Timestamp order
or a coincidental balance change alone is not proof of settlement.

Example, ignoring fees and floors to isolate the accounting:

| Event | Source observed | Unreflected source reservation | Source available | Destination observed | Unreflected incoming | Destination projected |
|---|---:|---:|---:|---:|---:|---:|
| Before a 40-unit bridge | 100 | 0 | 100 | 10 | 0 | 10 |
| Lock spawned | 100 | 40 | 60 | 10 | 40 | 50 |
| Source checkpoint includes the debit | 60 | 0 | 60 | 10 | 40 | 50 |
| Destination checkpoint includes arrival | 60 | 0 | 60 | 50 | 0 | 50 |

Expected incoming funds reduce the amount still needing replenishment, but they
are not yet spendable. For a multi-hop route, arrival at the intermediate node
becomes a reservation for the next leg, rather than free inventory.

The lock is reconciled again as progress/balance evidence arrives. Release it
only when settlement is accounted for, or failure/cancellation proves the funds
are available again. A timeout means **unknown/stuck**, not “unlock and spend
again.” Retry messages use the same operation/leg identity so they cannot create
another reservation for the same attempt.

## 4. Where the proposed state lives

```text
Crank-owned in-memory State
  relay ledger         -> observed balances, orders, executions and movements
  rebalance operations -> bridge locks, reserved debits, expected credits, leg state
  route graph          -> supported routes, capacity, fee constraints and time costs
  targets              -> thresholds, source floors and destination limits
```

These rebalance-operation and graph structures are proposed additions, not a
claim that the current tracking-only observer already implements this strategy.
The current observer does not execute strategies or initiate bridges.

**No Redis or database bridge-lock lookup during planning, spawning, progressing
or releasing a lock.** Producers send evidence and configuration through MPSC;
crank is the sole mutator of the operational state. Independent processes must
not each maintain an authoritative lock map for the same spendable inventory.
Use one owner per inventory domain, or an explicitly fenced ownership transfer.

### Restart and execution handoff

Memory alone cannot survive a crash. Persist operation intents and transaction
attempt identities through the background journal. The executor waits for the
required intent/attempt durability acknowledgement before broadcast; crank
continues processing. This is asynchronous operation recovery, not a database
lock lookup in the strategy.

At startup, rebuild active operations/reservations from that journal and have
producers resolve uncertain transaction/settlement status. Enable new rebalances
only after affected inventory is reconciled. If persisted state is unavailable,
do not assume an empty lock map means no bridge is pending. Balance-only recovery
cannot identify funds that have left the source but have not arrived yet.

## 5. Current versus proposed

| | Current solver checkout | Proposed engine strategy |
|---|---|---|
| Demand | Targets, refill/withdrawal thresholds and specialized rules | Preserve target demand and explicit policy constraints |
| Source/route ranking | Priority tiers, free balance and specialized rails; generic fast routes ranked by fees | Dijkstra over eligible routes weighted by learned time |
| Lock checks | Redis-backed coordination in existing workflows | Crank-owned in-memory reservations only |
| In-flight accounting | Existing Redis-backed and tracked operation helpers | Indexed in-memory per-operation debit/credit accounting |
| Spawn boundary | Existing job-specific checks and locks | Atomic reconcile-and-reserve before executor handoff |
| Recovery | Existing job and transaction persistence | Background intent journal, startup reconstruction and evidence reconciliation |

## Source references

Read-only inspection of `~/Clones/solver`; no files there were changed.

- [Balance collection, effective inventory and 10-second scheduling](/Users/louis/Clones/solver/packages/cross-chain-solver/src/jobs/rebalance/balance-check/index.ts)
- [Target triggers, source tiers, sizing and withdrawal rules](/Users/louis/Clones/solver/packages/cross-chain-solver/src/jobs/rebalance/balance-check/rebalance-trigger.ts)
- [Explicit and multiplier-derived thresholds](/Users/louis/Clones/solver/packages/cross-chain-solver/src/jobs/rebalance/balance-check/thresholds.ts)
- [Fast-route filtering and fee sorting](/Users/louis/Clones/solver/packages/cross-chain-solver/src/jobs/rebalance/fast-bridge/index.ts)
- [Fast-route fee gate and job enqueueing](/Users/louis/Clones/solver/packages/cross-chain-solver/src/jobs/rebalance/fast-bridge/fetch-rebalance-routes.ts)
- [Redis job/route lock helpers](/Users/louis/Clones/solver/packages/cross-chain-solver/src/rebalance/rebalance-lock.ts)
- [In-flight accounting helpers](/Users/louis/Clones/solver/packages/cross-chain-solver/src/common/inflight-balance.ts)
- [Bridge execution and completion workflow](/Users/louis/Clones/solver/packages/cross-chain-solver/src/jobs/rebalance/rebalance.ts)
- [Crank, producers and offloading diagrams](relay-producers-and-state.md)
