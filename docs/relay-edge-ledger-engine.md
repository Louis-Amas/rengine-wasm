# Trading-engine adaptation of the Rebalance Edge-Ledger Design

Design proposal only; no strategy or bridge executor is implemented by this document.
Source: [Rebalance Edge-Ledger Design](https://app.notion.com/p/reservoir-labs/Rebalance-Edge-Ledger-Design-3ab7b678160e809bac70d962b57a202d), read 22 September 2026. The source is a design, not proof of deployed behavior.

## 1. What carries over, and what changes

Keep the edge ledger, per-leg amounts, serial path execution, delayed-transfer policy and evidence-based recovery. In the trading engine, crank owns the authoritative live ledger in memory. Producers send facts through MPSC. Strategies read derived inventory and propose routes. Crank reconciles and reserves before dispatch.

The source page describes Redis transactions, Redis locks and DB-first worker checks. Those describe its solver deployment model. This proposed engine version replaces live coordination with a single state owner: no Redis or DB lookup to check, acquire, update or release a bridge lock. Background persistence remains necessary for recovery.

```mermaid
flowchart LR
    P["Producers<br/>Balances, routes, targets, operation evidence"] --> Q["MPSC"]
    subgraph C["Crank — owns live state in memory"]
        A["Apply facts + reconcile affected operations"] --> T["Transformers<br/>Available inventory + route graph"]
        T --> S["Strategy<br/>Target policy or Dijkstra"]
        S --> R["Validate + reserve atomically<br/>Create bridge operation"]
    end
    Q --> A
    R --> E["Background executor"]
    E -->|"Progress through producers"| P
```

The ledger is persistent memory across crank turns, not a pipeline stage or a database query. Graph and rebalance-operation bindings are proposed additions to the engine; the tracking-only observer currently does not execute these strategies.

## 2. Separate the balances we mean

- **Observed/readable balance:** the balance at a particular chain checkpoint or venue account snapshot. Define whether each venue reports total, available, held, tradable and withdrawable funds; they are not interchangeable.
- **Reservation:** funds committed to an operation while still included in the readable source balance. A reservation restricts spending; it does not create additional assets.
- **In-flight value:** value proven to have left the source and not yet accounted for at the destination. It belongs to a particular path and leg.
- **Expected incoming credit:** a planning commitment. It exists from reservation time, even before debit, to stop another strategy filling the same deficit. It is not spendable and is not added to asset totals.
- **Delayed incoming:** a commitment that no longer covers normal refill demand under the delay policy. Its reservation or in-flight value remains tracked.
- **Expected excess / arrival cooldown:** policy allowances for deliberately replacing a delayed transfer. These prevent reverse-send oscillation; they are not assets or source-spending permissions.

Crucially, a delayed CEX withdrawal may still be a reservation, with zero actual in-flight value. Delay classification must apply to commitments before AND after debit. Otherwise a 48-hour security review never reaches the replacement policy.

## 3. Proposed in-memory state

```text
State
  holdings[(venue, account, asset)]
    observed amount, checkpoint/version, freshness
    venue-held amounts, tradable amount, withdrawable amount

  paths[path_id]
    demand_id, planned legs, current leg, final destination
    expected final output, replacement_group_id, lifecycle

  legs[(path_id, leg_index)]
    edge_id = provider + leg type + both endpoint holdings/assets
    source amount, expected destination amount, realized destination amount
    unreflected reservation, observed debit, accounted credit/refund
    attempt IDs, transaction/provider IDs, processed evidence IDs
    created_at, expected_at, delayed_at, deadline_at
    accounting phase + health/delay classification

  indexes
    reserved_by_holding
    active_legs_by_holding_and_edge
    final_demand_commitments_by_destination
    on_time / delayed commitment totals
    replacement groups, pending excess, arrival cooldown allowances
    route health, capacity reservations, debounce deadlines
    pending execution handoffs + journal sequence
```

Use integer base units or exact decimal arithmetic. An edge has two amounts: source units consumed and expected destination units produced. Never assume equal amounts, even for same-asset bridges with fees. Provider identity must distinguish parallel routes. Account identity matters when a venue has multiple independently spendable wallets/accounts.

Aggregates are indexes over per-operation records, not independently maintained counters without provenance. Rebuild and audit them from those records. Keep affected-holding/operation indexes so each update does bounded local work rather than scanning the whole ledger.

## 4. Accounting and the decision-to-submission gap

```text
source_available = readable_source
                 - reservations_still_reflected_in_readable_source
                 - other_unreflected_spending_commitments
                 - source_floor

net_local = readable
          - outgoing_commitments_still_reflected_in_readable
          - other_unreflected_spending_commitments

deficit_effective = net_local + on_time_expected_incoming
refill_needed = max(0, target - deficit_effective)

surplus_actionable = max(0, net_local - target
                           - pending_replacement_excess_allowance
                           - landed_excess_cooldown_allowance)
```

Do not subtract a venue hold twice: if an API's available balance already excludes a particular hold, only subtract commitments not already reflected in that value. Evidence matching identifies the overlap.

Expected incoming covers the destination from the SAME atomic transition that reserves the origin. Waiting until broadcast or observed debit leaves the decision-to-submission duplication gap open.

For a multi-leg path, final-destination demand coverage is a separate path-level projection. Actual value sits at the current node or current edge. A path through a CEX may cover its final chain's demand while the current edge ends at the CEX. Do not add every leg's expected output to final-demand coverage or to global asset totals. Arrival at an intermediate node becomes a reservation for the next leg atomically.

## 5. Bridge lock means an accepted operation, not a mutex

```text
accept_proposal(proposal):                  // crank only, no await
    reconcile_affected_holdings_and_operations(proposal)
    check_fresh_evidence_and_current_route_constraints(proposal)
    check_source_available_including_fees(proposal)
    check_destination_headroom_and_existing_demand_coverage(proposal)
    check_provider_capacity_and_replacement_limits(proposal)
    reject_if_any_check_fails()

    atomically:
        create_path_and_first_leg(proposal)
        reserve_source_inventory_and_fees()
        reserve_known_shared_provider_capacity()
        register_final_destination_demand_commitment()
        record_pending_execution_handoff()
        append_intent_to_in_memory_journal_outbox()

    return accepted_path_id
```

No other proposal is accepted between validation and these mutations. If proposals were computed from an older view, this gate rechecks them against current state. Forced routes still pass inventory and conservation checks.

The executor only receives accepted operations. Its attempt identity prevents duplicate external submission; accounting deduplication alone does not guarantee provider-side exactly-once execution. Use provider idempotency or lookup by stable request/transaction identity. Uncertain submission means resolve the existing attempt, not blindly send again.

One engine owner controls an inventory domain. If multiple processes can submit against it, ownership must be fenced at the execution boundary. Independent in-memory maps do not provide distributed exclusion.

## 6. Evidence-driven transitions

```mermaid
flowchart LR
    R["Reserved<br/>Still counted at source"] -->|"Debit matched to source checkpoint"| I["In flight<br/>Value between nodes"]
    I -->|"Credit matched to destination checkpoint"| C["Credited<br/>Counted at destination"]
    C --> N["Reserve next leg or finish"]
    R -->|"Proven cancellation before debit"| F["Release remaining commitment"]
    I -->|"Proven refund accounted at source"| F
```

Balance changes alone do not identify a bridge. Match transaction/provider identity, transfer amounts and checkpoint/snapshot evidence. A transaction receipt may arrive before the balance checkpoint includes its debit: keep the unreflected debit commitment until the checkpoint catches up. Destination evidence can arrive before source evidence; retain and reconcile it without inventing a second credit. Stale or duplicate evidence cannot rewind accounting.

```text
on_evidence(event):                         // crank only
    if event_identity_already_applied(event): return
    attach_evidence_to_leg(event)
    reconcile_leg_against_relevant_balance_checkpoints()
    recompute_affected_reservations_and_inflight_indexes()
    update_actual_output_and_final_demand_projection()

    if next_leg_can_start:
        atomically reserve_realized_usable_output_for_next_leg()
        enqueue_next_leg_handoff()
    if terminal_outcome_is_proven:
        release_only_commitments_resolved_by_that_evidence()
```

Track partial debits, partial fills/credits, fees and refunds as amounts, not just one terminal boolean. A partial arrival does not settle the undelivered remainder. Later legs use realized output and revalidate capacity, fee and risk constraints. A CEX credit may be tradable before it is withdrawable; the next leg waits for the permission it actually needs.

Example without fees: source 100, destination 10, bridge 40. At reservation: source available 60, actual in-flight 0, destination projected 50. After the source checkpoint includes debit: source readable 60, source reservation 0, actual in-flight 40, destination projected still 50. After destination checkpoint includes credit: destination readable 50, actual in-flight 0, expected incoming 0. The same 40 is never credited twice.

## 7. Delays, replacement routes and reverse-send damping

Timers send deadline facts through MPSC even when balances do not change. Delay is a classification alongside accounting phase, not a transition that deletes money.

```text
on_delay_threshold(path):
    classify_once_as_delayed(path)
    move_remaining_demand_coverage_from_on_time_to_delayed(path)
    keep_source_reservations_and_actual_inflight()
    mark_affected_rail_unhealthy_for_replacement_planning()

    alternative = plan_excluding_delayed_rail_and_known_shared_failure_domain()
    if no alternative:
        emit_no_alternative_alert()
        return

    if replacement_group_limit_or_risk_budget_would_be_exceeded:
        return

    replacement = accept_proposal(alternative)
    if replacement accepted:
        link_original_and_replacement_to_same_demand()
        register_bounded_expected_excess_allowance()
```

Use a replacement group keyed by the demand being covered, across alternative origins/providers. A corridor-only limit can be bypassed by choosing another source for the same destination. Retain corridor caps too; add minimum send size, debounce and explicit route health backoff. No alternative means alert, not repeated sends into the same stalled rail.

Expected-excess allowance must be linked to actual replacement commitments and remaining possible overdelivery, not blindly equal every delayed leg's full amount. Recompute it on partial delivery, changed output, cancellation and failure.

**Resolve the completion/cooldown gap explicitly:** when delayed funds land, drain that leg's pending expected-excess marker AND atomically transfer the still-needed protection into a bounded landed-excess cooldown allowance. Otherwise draining on completion immediately makes the arrival actionable for a reverse rebalance. Proven failure/refund removes the corresponding pending allowance; it creates no arrival cooldown. Cooldowns affect surplus routing only, never asset totals or spendable funds, and expire or are consumed under an explicit gradual-surplus policy.

Example: delayed original 40, accepted replacement 40, same demand. If replacement delivers first, original 40 remains potential excess. If original later delivers, the remaining excess allowance moves to arrival cooldown. If original is instead rejected and refunded, its pending allowance disappears with no cooldown. Partial arrivals transfer only the corresponding amount.

## 8. Correct conservation check

The source page's section 2.10 adds readable balances and reservations. Section 2.2 says reservations are still included in readable balances, so that formula double-counts reserved units. For this adaptation:

```text
same-asset accounted inventory = sum(readable balances)
                              + sum(value actually between nodes)

// Reservations are a subset of readable balances, not an extra term.
// Expected incoming and expected-excess allowances are projections, not assets.
```

Equivalently, split each readable balance into unreserved and reserved components and add each once. Fees, external deposits/withdrawals and realized conversions are explicit accounting events. A conversion has source and destination views, but the two edge amounts are not two assets to sum. Use explicit conversion postings and one consistent valuation basis for cross-asset monitoring; unrealized estimated output is not guaranteed inventory.

The global audit must align evidence/checkpoint coverage or account explicitly for observations at different times. Otherwise independent source/destination polling creates false drift. Run expensive global audits in the background over a consistent published view; crank does only local indexed reconciliation. Use the audit result as a prepared MPSC health update where needed.

## 9. Durability without database work inside crank

```text
Crank reserves in memory and records intent
  → background writer durably journals intent and attempt identity
  → executor receives durability acknowledgement
  → executor submits to provider
  → evidence returns through MPSC
  → crank updates memory; background writer persists transitions
```

The executor waits for required durability; crank does not. A full writer/executor queue is an explicit delivery failure: retain pending handoffs, stop accepting new rebalances when necessary and retry delivery. Never drop an accepted operation or release its reservation because a queue is full.

After a crash, rebuild open paths, reservations, attempt identities, demand coverage and replacement groups from the journal. Producers resolve uncertain submissions and refresh holdings. Enable new spending only after affected inventory is reconciled. DB reads are allowed during this recovery, not as bridge-lock lookups in normal strategy execution. ClickHouse is analytics, not the execution authority. Durable local storage needs a recovery/backup plan if host loss is in scope.

Track open operations until observed settlement or proven cancellation/refund. Timeout, overdue status, a missing worker and expired telemetry never release money. A background supervisor restarts missing work from accepted operation identities and reports progress/liveness to crank.

## 10. How this feeds the two strategies

Both policies consume the SAME reservation-aware inventory and acceptance gate. The target policy preserves existing source tiers and provider-selection rules. Dijkstra replaces route ranking using prepared eligible edges weighted by learned time until the next leg can actually use the funds.

For CEX paths, tradable and withdrawable milestones matter. A simple sum that counts overlapping unlock and trade time twice ranks paths incorrectly. Either use conservative serial costs, or expand graph states to encode timing/availability prerequisites. Freeze nonnegative weights for each search; include amount/fee state where it changes feasibility. Provider API work and historical estimation stay outside the search.

## 11. Acceptance examples before implementation goes live

- Two proposals spend the same source: the second sees the first reservation and cannot overdraw it.
- Two proposals fill the same deficit before broadcast: demand coverage suppresses the duplicate.
- CEX withdrawal remains visible for 48 hours: reservation persists, no fictitious in-flight asset; delay/replacement still works.
- Destination evidence arrives first, or balances lag receipts: no duplicate credit or premature source release.
- Partial fill, refund, fee change and duplicate event: only proven amounts transition once.
- Crash before/after durable intent and before/after broadcast: no blind resubmission or lost reservation.
- Multi-leg credit: realized intermediate inventory is reserved before any other strategy can spend it.
- Delayed original plus replacement: no same-rail ratchet and no immediate reverse bridge when both arrive.
- Rejected delayed transfer: no phantom expected-excess or cooldown remains.
- Writer queue full, worker lost or supervisor stalled: reservations survive and liveness alerts fire.

Monitor reservation age, actual in-flight age, demand coverage, delayed/overdue value, unmatched evidence, replacement-group exposure, pending/cooldown excess, journal lag, pending handoffs and per-stage/per-route latency. Keep the current request's exclusion of reorg monitoring.
