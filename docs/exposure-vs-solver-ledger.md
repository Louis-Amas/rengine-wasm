# Exposure here vs. Solver’s liquidity ledger

Our implementation measures **observed Relay trade flows since a reset**. Solver’s liquidity-ledger branch maintains **expected inventory positions, including pending operations, and uses deviations from inventory targets to drive hedging**. They overlap in signed accounting and replay protection, but their totals answer different questions.

The useful relationship is complementary: Solver describes what the book expects; rengine independently observes what tracked wallets actually did. Replacing one with the other would lose either pending risk or independent chain evidence.

## Scope and confirmed branch

Reviewed on **2026-09-17**, using local source and Git objects:

| Side | Ref | Commit |
|---|---|---|
| This worktree | `relay-tracking` | `0417e057d25e57f645d17e1733631349463bc8a7` |
| Solver, in `~/Clones/solver` | `origin/feat/liquidity-ledger` (confirmed by the user) | `21e9e656fcb3a0a115e7adca301fea8ae2e6f850` |

The user confirmed `origin/feat/liquidity-ledger` as the intended comparison branch. The selected ref is also the commit referenced by `origin/archive/liquidity-ledger-full`. The findings apply to this branch: `origin/feat/liquidity-ledger-core` differs substantially and removes the settlement engine described below.

No branches were checked out or fetched. These are the locally available snapshots, not a claim about the latest remote state or deployed behavior. This is source analysis; builds, services and test suites were not run. My only change was this Markdown report.

**Concurrent-work note:** the worktree was clean when inspection began. During the review, other edits began replacing the Relay SQL reader with Kafka. This report describes the starting commit above, including its SQL ingestion architecture; those in-progress edits are outside scope. The source links below are pinned to avoid mixing the two versions.

“Exposure here” means the new Relay path in `crates/types/src/relay/exposure.rs`, its HTTP API, and the live fleet dashboard. The older CEX `TradesExposure` accumulator and the dashboard’s fixture-only browser fold are separate implementations.

## 1. Architecture and ownership

```mermaid
flowchart TB
    subgraph R["Here: rengine Relay tracking"]
        RPC["EVM / Solana RPC<br/>transactions, movements, balances"] --> STATE["RelayState<br/>executions + movements + checkpoints"]
        SQL["Read-only Solver SQL<br/>orders and transaction links"] --> STATE
        INTERNAL["balance_events / balances / claims"] --> INT["Separate internal-account view"]
        STATE --> EXP["Observed trade exposure<br/>filter and sum on read"]
        STATE --> REC["Wallet reconciliation<br/>opening + movements vs latest balance"]
        STATE --> STORE["DuckDB recovery<br/>ClickHouse event analytics"]
        EXP --> API["Relay API / live fleet UI"]
    end
    subgraph S["Solver: selected liquidity-ledger branch"]
        SOLVE["Solve / accumulation hooks"] --> QUEUE["Expected conversion event<br/>BullMQ ingress"]
        QUEUE --> OP["record_operation in PostgreSQL"]
        OP --> BOOK["Immutable amounts + materialized positions"]
        CDC["Kafka CDC<br/>request projection and dropped-event outbox"] --> RECON["Request reconciliation / repair"]
        RECON --> OP
        BOOK --> HEDGE["Target deviations / risk groups<br/>settlement engine"]
        HEDGE --> OP
        HEDGE --> EXEC["Execute hedge and correct output drift"]
        EXEC --> OP
    end
```

Our tracker reads Solver’s existing `balance_events`, `balances` and `app_fee_claims`; it does **not** consume the new `liquidity_ledger_entries` journal. The file named `tracker/ledger.rs` is therefore not an implementation of Solver’s new liquidity ledger. Its classifications of internal reservations, releases and fee events are explicitly inferred. Those internal events do not feed `trade_exposure()` directly. [R1][R2][S1][S2]

## 2. What each exposure number means

### Here: a filtered movement sum

For each `(wallet, chain, native-or-token-address)` holding:

```text
trade exposure = sum of eligible signed movement deltas
                 + embedded gas added back where applicable
```

Eligibility in `trade_exposure()` requires:

- The execution succeeded and is not marked `Reorged`.
- It has an order reference and at least one `Deposit`, `Fill`, `Refund` or `Execute` role.
- The movement is `Transfer`.
- Its chain passes the configured balance-freshness policy.
- Its execution block is strictly after that chain’s reset boundary, if one exists.

There is no opening-inventory term, expected future leg, or target inventory. Before a reset, retained qualifying history can count even if it predates the opening balance checkpoint: the exposure function deliberately does not filter `pre_baseline`. By contrast, wallet reconciliation excludes pre-opening movements when computing its expected balance. [R1][R3]

**Two qualifications matter:**

1. Exposure accepts successful provisional executions; it does not require `Finality::Final`.
2. `complete = true` means policies exist and every configured chain has fresh required balances. It does not assert that all trades have been discovered, all movements decoded, persistence is healthy, or balances reconcile.

The inclusion rule operates at execution level. It sums all `Transfer` movements on an eligible execution, rather than proving each movement is the request’s principal leg. Standalone claims and unlinked treasury transfers are excluded by these filters, but “trade-only” is not a full economic classification of every transfer inside a mixed-purpose transaction. [R1]

### Solver: positions from recorded operations

```text
position[asset]              = sum of every recorded leg for that asset
chain position[asset,chain]  = sum of every recorded leg for that asset and chain
deviation[asset]             = position[asset] - target_amount[asset]
risk-group deviation        = sum of member asset deviations
```

A request conversion records expected input as positive and expected output as negative. The solve hook uses `totalTransferAmount` and `destinationPrice`; a specialized accumulation hook records its supplied input/output amounts. Both legs enter atomically when the consumer commits the operation, without waiting for both chain transfers to be observed.

Settlement operations also update positions before their own trades complete. The book therefore includes expected effects of pending hedges. It is not a wallet-balance snapshot, and the schema’s `pending` column is not the active single-flight guard; trade records and their unique index provide that guard. [S1][S3][S4][S5]

## 3. Direct comparison

| Dimension | Here: Relay exposure | Solver: selected ledger branch |
|---|---|---|
| Primary question | What eligible trade flows have we observed since the boundary? | What inventory do recorded operations imply, and how far is it from target? |
| First recognition | Successful transaction evidence plus order linkage | Expected conversion event committed by the consumer |
| Partial execution | One chain leg can appear before the other | Expected conversion legs commit together |
| Identity | Wallet + chain + token address/native sentinel | Currency ID globally; currency ID + chain for chain balances |
| Aggregation | Core API preserves chain-specific assets | Core positions aggregate a currency ID across chains |
| Wrapped assets | No core ETH/WETH risk-group netting | WETH→ETH and WSOL→SOL risk groups used for hedging |
| Units | Exact token-unit decimal strings at asset scale | Signed integer strings normalized to 18 decimals; SQL `NUMERIC(78)` |
| Numeric limits | 96-bit decimal mantissa, up to 28 decimals; rejects unrepresentable values | Larger integer range; scaling tokens above 18 decimals uses integer division |
| Treasury/opening stock | Opening balance excluded; unlinked funding excluded | `funding` and `manual` operations supported; targets express intended inventory |
| Fees/gas | Gas excluded from exposure; retained in chain evidence/reconciliation | `fee`/`gas` kinds and roles exist; inspected automatic request hooks emit principal legs |
| Refund | Counts actual eligible refund transfers | Negates original expected request conversions; tombstone blocks late writes |
| Correction | Canonical evidence replacement and reorg invalidation | New compensating entries; original amounts preserved |
| Reset | Durable block boundary changes the reporting window | Targets and manual operations change book semantics; no equivalent reset found in inspected APIs |
| Staleness | Omits stale chains from public totals; returns an incomplete view | Retains positions; feed-health gate blocks new settlement scans |
| Durability | State first, ordinary events persisted asynchronously; reset persisted before acknowledgment | Legs and materialized positions commit atomically in PostgreSQL |
| Historical queries | Evidence and analytics retained; exposure endpoint is current view | Current and `asOf` position queries from stored post-operation balance stamps |
| Automated action | Relay exposure path observes and reports | Optional settlement engine trades toward target deviations |

Sources: [R1][R4][R5][R6][S1][S3][S4][S5][S6][S7]. Schema support for an operation kind does not establish that an automatic producer is wired for it.

The live fleet service adds a **presentation mapping** from chain/address assets to Relay currency IDs and fixed-18 amounts. That cross-chain display grouping is not a guarantee provided by the core `/relay/exposure` response. It also has no equivalent of Solver’s wrapped-asset risk groups. [R6]

## 4. Why the two totals diverge during a trade

Illustrative conversion: receive **1 ETH** on chain A and pay **3,000 USDC** on chain B. Assume these are the expected and actual principal amounts, zero starting positions, fresh tracking, and no hedge yet.

```mermaid
sequenceDiagram
    participant Sol as Solver
    participant Led as Liquidity ledger
    participant A as Origin chain
    participant B as Destination chain
    participant R as rengine
    Sol->>Led: Expected conversion event
    Led->>Led: Commit +1 ETH and -3000 USDC together
    Note over Led: Expected risk can exist before both transfers
    A-->>R: Discover successful linked deposit
    R->>R: Exposure now includes +1 ETH
    B-->>R: Discover successful linked fill
    R->>R: Exposure now also includes -3000 USDC
    Sol-->>Led: CDC projects request success
    Led->>Led: Mark request legs reconciled at expected amounts
    Note over Led,R: Totals align only after timing and scope are aligned
```

The diagram illustrates recognition rules, not a mandatory ordering between Solver’s solve hook and the origin deposit; an origin deposit can already exist when the event is produced.

| Scenario | Here | Solver ledger |
|---|---|---|
| Both transfers observed | `+1 ETH`, `-3000 USDC` | Same, under these assumptions |
| Actual request payout is 2,995 USDC | Observed movement is `-2995` | Ordinary success reconciliation still settles the recorded `-3000` at expected |
| Deposit returns in full, with no successful fill | `+1 ETH -1 ETH = 0`; failed gas excluded | Rollback negates both expected request legs |
| Hedge is locked but has not executed | No observed hedge movement yet | Expected settlement legs already change positions |
| Chain B becomes stale | Its USDC exposure disappears from the view; `complete=false` | Stored USDC position remains; risk gate concerns ingress/CDC health |

**“Reconciled” is not interchangeable.** Our balance reconciliation compares observed wallet balances with an opening plus covered movements, and qualifies the result with evidence gaps. Solver’s request reconciliation uses projected terminal status: `success`/`fallback` settle at expected amounts; failure triggers rollback. Its settlement-trade finalizer does extract actual output and append output-drift corrections, while keeping the spent leg at its recorded amount. This actual-output logic should not be attributed to every request. [R3][S5][S8]

## 5. Reset, expiry and recovery

### Our reset is a reporting boundary

Each chain gets its own boundary:

```text
boundary[chain] = max(latest required balance-checkpoint block,
                      latest known non-reorged execution block)
```

The reset requires tracking to be active and all configured chains to be fresh. The engine stores the reset cursor and an audit cursor in DuckDB before publishing it in memory or acknowledging success. It preserves movements, balances and reconciliation history. [R1][R5]

```mermaid
flowchart LR
    OLD["Block 99 trade<br/>arrives late"] --> TEST{"Execution block > 100?"}
    RESET["Persist reset boundary = 100"] -.-> TEST
    SAME["Block 100 trade"] --> TEST
    NEW["Block 101 trade"] --> TEST
    TEST -->|No| KEEP["Keep evidence<br/>exclude from exposure"]
    TEST -->|Yes| COUNT["Count if other filters pass"]
    RESTART["Restart and restore cursor"] -.-> TEST
```

This is a per-chain block cutoff, not one atomic cross-chain instant. It can split an in-flight request: a pre-reset deposit is excluded while a later fill counts. That is consistent with a movement-window view, but differs from resetting by complete request or assigning a new inventory target.

### Expiry hides a chain, not its history

TTL is **three configured block-time durations**, measured using checkpoint `observed_at`. Every required holding on the chain must have a pinned, non-future checkpoint younger than the TTL. One missing/stale holding excludes that whole chain. A newer valid checkpoint restores the retained trade totals. Reobserving the same checkpoint does not keep old evidence fresh indefinitely. [R1][R3][R5]

The live UI polls every 500 ms after each refresh completes, including while replay is paused, and clears cached exposure at `expires_at` or on fetch failure. This is display freshness, not deletion of exposure. [R7]

Solver keeps its position totals and assesses queue backlog, CDC watermark and open findings before opening new settlement trades. Existing trade recovery/finalization continues. These freshness policies protect different things: our available observation set versus Solver’s ability to act on an up-to-date expected book. [S6]

### Replay protection uses different identities

| Here | Solver |
|---|---|
| Execution identity is chain + transaction. Movement identity also includes source position and wallet. | Operation identity is a deterministic UUID for a logical business action. |
| Duplicate observations converge; immutable-payload conflicts become coverage gaps. | Same ID and payload returns existing entries; conflicting payload raises an error. |
| Reorgs invalidate affected checkpoints and replace canonical movement projections; invalidated evidence is archived. | Refund rollback writes compensating operations plus permanent request tombstones under a shared advisory lock. Voided operation IDs block late application. |
| FIFO persistence retries prevent later normal batches/cursors overtaking a failed batch. | Operation legs, balance stamps and position deltas commit together in `record_operation()`. |

Our API can expose in-memory evidence before ordinary persistence catches up. Solver’s consumer can lag the producer, but once an operation commits, its journal and position updates are one database transaction. Neither mechanism eliminates source lag. [R3][R4][R5][S3][S4][S9]

## 6. What we have, what we do not have

For **observing and explaining chain activity**, the current implementation provides capabilities the inspected Solver ledger paths do not: wallet-level provenance, independent chain checkpoints, movement-level reconciliation, explicit coverage gaps, and chain-reorg handling. It also provides the resettable exposure view and live replay dashboard.

For **hedging pending business risk**, the selected Solver branch provides capabilities absent from this Relay exposure path: expected operations, global currency positions, configurable targets, wrapped-asset risk groups, reservation through expected settlement entries, feed-health gating, and a settlement lifecycle with correction/release behavior. Other rengine strategies are outside this comparison.

The main limitations when interpreting our new exposure API are:

1. **Fresh does not mean fully verified.** `complete` ignores finality, movement coverage and reconciliation status. A consumer needs those other views to assess confidence.
2. **Observed flow misses pending obligations.** An unseen or not-yet-executed fill has no exposure leg here.
3. **No universal trade classification.** Order-linked execution roles select transfers; standalone hedge/rebalance transactions without eligible linkage do not automatically enter trade exposure.
4. **No common cross-chain economic identity in the core view.** Currency mapping and wrapped-asset grouping must be explicit before comparing global totals.
5. **Reset and stale-chain filtering can change apparent net exposure without an economic trade.** Consumers must preserve reset boundaries and stale-chain metadata alongside the numbers.

These are consequences of the implemented definition, not evidence that the arithmetic is wrong. Similarly, Solver’s accounting invariant proves that its positions equal its journal; it does not independently prove the journal matches all wallet movements.

## 7. How to compare them meaningfully

The following is a proposed comparison model, **not implemented wiring**:

```mermaid
flowchart TB
    E["Solver expected request operations"] --> ALIGN["Align wallet scope, currency identity,<br/>units, request legs and observation window"]
    O["rengine observed trade movements"] --> ALIGN
    ALIGN --> SPLIT["Explain expected minus observed"]
    SPLIT --> P["Pending or not yet observed legs"]
    SPLIT --> D["Actual amount differences"]
    SPLIT --> C["Coverage / linkage gaps"]
    SPLIT --> W["Reset / stale-chain / classification differences"]
    H["Funding, manual entries and hedge operations"] --> SEP["Compare separately unless both scopes include them"]
    ALIGN --> CONF["Attach freshness, finality and coverage"]
```

Start with **request principal legs only**, before reset, at a matched observation cutoff, with all relevant chains fresh. Map each tracked chain/address asset to the intended Solver currency ID and normalize units explicitly. Match both request identity and individual transaction/movement evidence; a request can contain multiple conversions or transactions.

For a larger comparison, separate expected requests, observed requests, expected hedges, observed hedges, treasury funding, fees and corrections. Avoid comparing Solver’s entire position to our reset-filtered trade subtotal as a single unexplained discrepancy. A future automated consumer would also need finality/coverage gating and explicit handling of pending hedges; the current `complete` flag alone is insufficient.

## 8. Existing verification evidence

Tests inspected in source, **not executed for this report**:

| Area | Existing coverage |
|---|---|
| Our exposure unit tests | Three-block TTL; repeated old checkpoint cannot refresh it; history reappears after fresh checkpoint; reset survives restore; late pre-reset history excluded; duplicate trade not counted twice; reorg exclusion; treasury/failed-trade exclusion; embedded gas removal; missing holding and corrupt reset. [R3] |
| Our fleet integration test | Durable reset, restart, preserved boundary and no regained pre-reset exposure. The fixture uses tracing disabled and distinguishes numeric balance agreement from complete evidence. [R8] |
| Solver SQL integration tests | Concurrent replay, conflicting payload, voided IDs, same-asset moves, position/journal invariant, registered kinds and roles, tombstone behavior. [S10] |
| Solver unit tests | Rollback ordering, projected-status reconciliation, missing-operation findings, risk-group netting, pre-broadcast recheck, release corrections and recovery. [S11] |

These are separate test suites. No cross-system equivalence test was found in the inspected paths. Existing tests support specific mechanisms; they do not establish that the two systems use the same exposure definition.

## Source map

Source links are pinned to the reviewed commits. Solver links do not point at the clone’s checked-out `main` branch. The source was inspected locally; linked remote pages were not fetched.

- **R1:** [Exposure filters, freshness and reset preparation](https://github.com/Louis-Amas/rengine-wasm/blob/0417e057d25e57f645d17e1733631349463bc8a7/crates/types/src/relay/exposure.rs), especially `trade_exposure`, `chain_is_fresh` and `prepare_exposure_reset`.
- **R2:** [Internal ledger observer](https://github.com/Louis-Amas/rengine-wasm/blob/0417e057d25e57f645d17e1733631349463bc8a7/crates/relay/src/tracker/ledger.rs) and [SQL projections](https://github.com/Louis-Amas/rengine-wasm/blob/0417e057d25e57f645d17e1733631349463bc8a7/crates/relay/src/sql/queries.rs).
- **R3:** [State, reconciliation, reorg handling and exposure unit tests](https://github.com/Louis-Amas/rengine-wasm/blob/0417e057d25e57f645d17e1733631349463bc8a7/crates/types/src/relay/state.rs), especially `caveats_for`, `reconcile`, `apply_execution` and the tests at the end of the file.
- **R4:** [Exact amount representation](https://github.com/Louis-Amas/rengine-wasm/blob/0417e057d25e57f645d17e1733631349463bc8a7/crates/types/src/relay/amount.rs), [FIFO persistence](https://github.com/Louis-Amas/rengine-wasm/blob/0417e057d25e57f645d17e1733631349463bc8a7/crates/relay/src/persistence.rs), [DuckDB projection](https://github.com/Louis-Amas/rengine-wasm/blob/0417e057d25e57f645d17e1733631349463bc8a7/crates/db/src/duckdb/relay.rs).
- **R5:** [Engine wiring and durable reset](https://github.com/Louis-Amas/rengine-wasm/blob/0417e057d25e57f645d17e1733631349463bc8a7/crates/core/src/engine.rs), especially `setup_relay`, `reset_relay_exposure` and `persist_relay_events`; [Relay HTTP routes](https://github.com/Louis-Amas/rengine-wasm/blob/0417e057d25e57f645d17e1733631349463bc8a7/crates/api/src/relay.rs).
- **R6:** [Fleet exposure mapping and expected fold](https://github.com/Louis-Amas/rengine-wasm/blob/0417e057d25e57f645d17e1733631349463bc8a7/crates/relay-fleet/src/service.rs), `Fleet::exposure`.
- **R7:** [UI refresh and expiry](https://github.com/Louis-Amas/rengine-wasm/blob/0417e057d25e57f645d17e1733631349463bc8a7/ui/relay-exposure/src/App.tsx); [fixture vs live modes](https://github.com/Louis-Amas/rengine-wasm/blob/0417e057d25e57f645d17e1733631349463bc8a7/ui/relay-exposure/README.md).
- **R8:** [Fleet integration test](https://github.com/Louis-Amas/rengine-wasm/blob/0417e057d25e57f645d17e1733631349463bc8a7/crates/integration-tests/tests/relay_fleet_e2e/main.rs), reset and restart assertions.
- **S1:** [Event contract and scaling](https://github.com/unevenlabs/solver/blob/21e9e656fcb3a0a115e7adca301fea8ae2e6f850/packages/cross-chain-solver/src/liquidity/contract.ts).
- **S2:** [Producer and dropped-event outbox](https://github.com/unevenlabs/solver/blob/21e9e656fcb3a0a115e7adca301fea8ae2e6f850/packages/cross-chain-solver/src/liquidity/producer.ts).
- **S3:** [Ledger schema](https://github.com/unevenlabs/solver/blob/21e9e656fcb3a0a115e7adca301fea8ae2e6f850/packages/cross-chain-solver/src/migrations-liquidity/1785500000000_liquidity-schema.sql).
- **S4:** [Atomic record_operation](https://github.com/unevenlabs/solver/blob/21e9e656fcb3a0a115e7adca301fea8ae2e6f850/packages/cross-chain-solver/src/migrations-liquidity/1785500000001_record-operation.sql), [ledger queries and risk-group reference data](https://github.com/unevenlabs/solver/blob/21e9e656fcb3a0a115e7adca301fea8ae2e6f850/packages/cross-chain-solver/src/liquidity/models/ledger.ts).
- **S5:** [Settlement engine](https://github.com/unevenlabs/solver/blob/21e9e656fcb3a0a115e7adca301fea8ae2e6f850/packages/cross-chain-solver/src/liquidity/settlement/engine.ts), especially `processPositionForSettlement`, `finalizeIncludedTrade`, and the scan cron; [solve hook](https://github.com/unevenlabs/solver/blob/21e9e656fcb3a0a115e7adca301fea8ae2e6f850/packages/cross-chain-solver/src/jobs/solve/solve.ts#L3101); [specialized accumulation hook](https://github.com/unevenlabs/solver/blob/21e9e656fcb3a0a115e7adca301fea8ae2e6f850/packages/cross-chain-solver/src/integrator-fixed-bps/accumulation.ts#L97).
- **S6:** [Feed-health risk gate](https://github.com/unevenlabs/solver/blob/21e9e656fcb3a0a115e7adca301fea8ae2e6f850/packages/cross-chain-solver/src/liquidity/health.ts).
- **S7:** [Position targets](https://github.com/unevenlabs/solver/blob/21e9e656fcb3a0a115e7adca301fea8ae2e6f850/packages/cross-chain-solver/src/liquidity/models/positions.ts), [positions API](https://github.com/unevenlabs/solver/blob/21e9e656fcb3a0a115e7adca301fea8ae2e6f850/packages/cross-chain-solver/src/api/admin/get-liquidity-positions/v1.ts).
- **S8:** [Request reconciliation and completeness sweep](https://github.com/unevenlabs/solver/blob/21e9e656fcb3a0a115e7adca301fea8ae2e6f850/packages/cross-chain-solver/src/liquidity/reconciliation.ts), especially `reconcileBatch`.
- **S9:** [Consumer and transactional refund rollback](https://github.com/unevenlabs/solver/blob/21e9e656fcb3a0a115e7adca301fea8ae2e6f850/packages/cross-chain-solver/src/liquidity/consumer.ts).
- **S10:** [SQL integration tests](https://github.com/unevenlabs/solver/blob/21e9e656fcb3a0a115e7adca301fea8ae2e6f850/tests-v2/integration/liquidity/recordOperation.test.ts).
- **S11:** [Ledger unit-test directory](https://github.com/unevenlabs/solver/tree/21e9e656fcb3a0a115e7adca301fea8ae2e6f850/tests-v2/unit/liquidity).
