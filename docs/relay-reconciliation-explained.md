# Relay reconciliation: what it does and why it is slowing the crank

Status: the earlier implementation is explained below for context. The local
refactor now uses crank-owned state and a tracking-only observer path.
The observer has since restarted for a timed production-read run. See the current
[producer and complete state walkthrough](relay-producers-and-state.md).

**Scope clarified by Louis:** fresh balances and decoded orders; no balance
reconciliation and no EVM traces. The explanation below describes the extra
accounting the current implementation performs, not a requirement to keep it.

## 1. Two different questions

**Balance tracking:** “How much USDC does this wallet have on Base right now?”

The answer comes from reading the chain. This is what your Grafana balance
graphs display, summed across the configured wallets on each chain.

**Reconciliation:** “Can the transactions we observed explain how that balance
changed?”

This is an additional accounting check. It is not needed to read a balance or
draw the Grafana balance graph. It helps detect missing transaction evidence,
decoding mistakes, or unexplained balance changes.

Neither operation sends funds or executes trades.

```mermaid
flowchart LR
    RPC["Chain RPC"] --> B["Read wallet balance at a block"]
    B --> G["Grafana: actual observed balance"]
    B --> R["Reconciliation: compare actual with expected"]
    T["Observed transactions and transfers"] --> E["Compute expected balance"]
    O["Opening balance"] --> E
    E --> R
    R --> A["Accounting result and explanation"]
```

## 2. A concrete example

Reconciliation runs separately for each **chain + wallet + asset**. USDC on
Base and USDC on Ethereum are different holdings.

Suppose one wallet had **100 USDC** on Base at block 100. We then observe:

| Evidence | USDC change |
|---|---:|
| Incoming transfer at block 103 | +25 |
| Outgoing transfer at block 108 | −10 |
| Net observed movement | +15 |

At block 110:

```text
expected balance = opening balance + observed movements
                 = 100 + 25 − 10
                 = 115 USDC

difference       = actual balance read from RPC − expected balance
```

If RPC reports **115**, the arithmetic matches. If it reports **113**, there
is an unexplained **−2 USDC** difference. That difference alone does not prove
funds were lost: we might have missed a transfer or decoded something incorrectly.

Only movements after the opening block and through the observed block count.
Older movements are excluded to avoid counting them twice. Native gas fees
affect the native asset, not the USDC balance. After history compaction, an
accumulated carry preserves previously accounted movements.

## 3. What the result means

| Result | Meaning |
|---|---|
| Reconciled | The amounts match, the opening/latest observations are pinned to blocks, and no relevant blocking evidence gaps remain. |
| Discrepancy | Actual and expected amounts differ. Investigate the evidence. |
| Unverifiable | We lack a reliable opening, block pinning, or enough trustworthy evidence to establish reconciliation. |

The implementation also attaches **caveats**: explanations such as missing
history, unavailable traces, unsupported assets, or provisional transactions.
Some gaps block a reconciled result; transient RPC errors can remain visible
without automatically blocking it. A nonzero difference is currently reported
as a discrepancy even when caveats exist.

This is a check against the evidence collected by this observer. It does not
prove that every possible source of balance movement has been discovered.

## 4. “Fresh balance” is a separate property

A fresh balance is a sufficiently recent RPC observation. For the current
dashboard, every configured wallet for that token/chain must be present, and
the oldest observation must be within **three configured block times**.

- Ethereum: approximately 36 seconds.
- Base: approximately 6 seconds.

A balance can be **fresh but unreconciled**: we know its current amount, but
cannot yet explain every movement. It can also be **stale but reconciled**:
the older observation matches our accounting, but we need a newer observation.

The balance graphs use actual observations, not the reconstructed expected
amount. Missing wallet observations produce a missing total rather than a
misleading partial sum. Dashboard refresh is every 10 seconds; this does not
guarantee that the underlying observations are fresh.

## 5. Where the heavy work happened before this refactor

```mermaid
flowchart TD
    P["Producers: RPC reads, transaction decoding, PostgreSQL polling"]
    Q["Incoming action queue"]
    C["CRANK: acquire shared state write lock"]
    U["Apply each Relay action"]
    R["Reconcile affected holdings: scan movements, executions and gaps"]
    E["Build Relay events, including full reconciliation results"]
    F["Release state lock; enqueue persistence batch"]
    W["Existing Tokio persistence task"]
    D["DuckDB actor: serialize records and commit recovery + outbox"]
    X["Background export to ClickHouse"]
    A["API readers wait while the state lock is held"]

    P --> Q --> C --> U --> R --> E --> F --> W --> D --> X
    C -.-> A

    classDef heavy fill:#8f2638,color:#fff,stroke:#be4459
    class C,U,R,E heavy
```

There is already an asynchronous persistence task. **The expensive derivation
of its input still happens inside the crank.** Additionally, the crank awaits
the generic local analytics write path, and its Relay handoff can wait when
the persistence queue is full.

The live five-second profile on September 22 found **1,328 of 1,330 main-thread
samples inside `handle_actions`**, largely reconciliation. This is a snapshot
of one stall, not a claim that every iteration has the same breakdown.

The repeated work is concrete:

1. For a holding, `covered_movements` scans the movement collection.
2. `caveats_for` scans coverage gaps, scans movements again, and scans executions.
3. Incoming actions can trigger this repeatedly for the same holding.
4. The work runs under the shared engine state lock, delaying API readers.
5. Large caveat lists are copied into repeated reconciliation records, increasing
   serialization, memory, DuckDB writes, and export traffic.

Recent exported reconciliation records reached roughly **124 KB per record**
with hundreds of caveats. This contributes to the backlog. PostgreSQL polling
is also slow, but its queries run in a separate producer; the sampled crank
stall was active in-memory computation.

The runtime is a development build with selected crates optimized. A release
build can improve constants, but does not remove repeated full-history scans.

## 6. Clarified target: fresh balances and decoded orders

The desired scope does not need an accounting reconciliation worker. It needs
two producer paths and asynchronous persistence:

```mermaid
flowchart TD
    B["Balance producer: read native and token balances at a block"]
    O["Order producer: read order rows and map chain / transaction references"]
    T["Order transaction producer: fetch receipts and decode relevant logs"]
    C["FAST CRANK: apply prepared balance and order updates"]
    W["Tokio writer: generate records and commit to DuckDB"]
    D["DuckDB recovery and export outbox"]
    H["ClickHouse"]
    G["Grafana balances and performance"]

    O --> T
    B --> C
    O --> C
    T --> C
    C -->|"Nonblocking handoff of prepared updates"| W
    W --> D -->|"Background export"| H --> G
```

Transaction decoding means turning the RPC response into useful structured
fields: success/failure, transaction/block identity, token transfer logs,
amounts, and fees where needed. Solana uses its transaction response and
metadata. This work belongs in a producer outside the crank.

There are two distinct decoding steps: mapping the database's order rows, and
reading/decoding the chain transactions referenced by those orders. Both already
run in producer tasks today. The unwanted extra step is reconstructing and
reconciling wallet accounting after those producer results enter the crank.

### Keep

- Native/token balance observations with timestamps, block identity and coverage.
- Order state, source/destination chain references, and transaction references.
- Decoded results of order-related transactions, plus retries and confirmation/
  reorg handling appropriate to those orders.
- Asynchronous DuckDB persistence, ClickHouse export, and queue/freshness metrics.

### Remove from this observer's required path

- Opening-balance-plus-movements reconstruction and reconciliation results.
- Reconciliation caveat generation on every balance update.
- Unrelated wallet activity discovery used to explain every balance movement.
- EVM `debug_traceTransaction`, `trace_transaction`, and `trace_filter` calls.
- Errors or retries caused only by traces being deliberately disabled.

Normal EVM receipts and logs do not require traces. Without traces, we will not
claim to enumerate every internal native-value movement through contracts.
That does not prevent directly reading the actual native balance from RPC.

**Implemented locally:** the observer forces `tracking_only = true`, tracing
`off`, and periodic compaction disabled, even if an older private configuration
still says `auto`. The current timed run uses this configuration.

### Implementation constraints

The crank now owns mutable state; readers consume immutable snapshots. Record encoding and
DuckDB retries belong to the writer task. Producer queues need bounded work and
visible lag; a fast crank with an ever-growing queue is not success. Source
cursors must only be acknowledged after preceding records are durable. Snapshot
ordering and reorg invalidations still matter even without reconciliation.

Simply setting the existing trace mode to `off` is not the whole fix: the current
accounting code can still emit missing-trace caveats, and would still perform
reconciliation. The unnecessary audit path must be removed or bypassed explicitly.

## 7. What Grafana should measure

The token/chain charts use actual balance observations, not expected accounting
balances. Balance freshness, order processing lag, crank latency, writer queue
size, and export delay should be measured separately. No chart should wait for
reconciliation, because reconciliation is outside the clarified scope.

## Code references

- [Relay state and reconciliation](../crates/types/src/relay/state.rs):
  `reconcile`, `covered_movements`, `caveats_for`, `apply_checkpoint`.
- [Engine crank](../crates/core/src/engine.rs):
  `handle_actions`, `handle_changes`, `persist_relay_events`, `crank`.
- [Ordered persistence task](../crates/relay/src/persistence.rs): `persist_batches`.
- [DuckDB transaction and record generation](../crates/db/src/duckdb/relay.rs): `commit_batches`.
- [Monitoring and Grafana semantics](relay-monitoring.md).
