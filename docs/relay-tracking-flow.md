# Relay tracking — how it works (flowcharts)

Companion to [`relay-tracking.md`](relay-tracking.md), which holds the exact
SQL, table layouts and operating commands. This page explains the moving
parts visually. All diagrams are Mermaid.

## 1. Big picture

Relay tracking is a set of *readers* that feed the engine's existing
pipeline. Nothing bypasses `State.relay`: every fact enters as an
`Action::Relay`, is applied by `RelayState::apply`, and leaves as
`RelayEvent`s that are persisted.

```mermaid
flowchart LR
    subgraph Sources
        PG[(Relay PostgreSQL<br/>read-only)]
        EVM[(EVM RPC<br/>per venue)]
        SOL[(Solana RPC)]
    end

    subgraph Readers["crates/relay + crates/solana"]
        SQL[PostgresRelaySource<br/>exact projections]
        REG[AssetRegistry<br/>loaded once at boot]
        EVMR[EvmRelayReader<br/>+ RelayBalanceMulticall]
        SOLR[SolanaRelayReader]
        TRK[RelayTracker<br/>orders · ledger · balances<br/>activity · finality]
    end

    subgraph Engine["crates/core"]
        CTX[ChangesTx<br/>Vec&lt;Action&gt;]
        HA[Engine::handle_actions]
        ST[State.relay : RelayState<br/>apply = dedup + reconcile]
    end

    subgraph Persistence
        DUCK[(DuckDB<br/>12 relay_* tables<br/>recovery)]
        CH[(ClickHouse<br/>relay_event<br/>analytics)]
    end

    subgraph ReadOnly["Read-only surfaces"]
        API[GET /relay/*]
        MCP[MCP relay_summary]
    end

    PG --> SQL --> REG
    SQL --> TRK
    EVM --> EVMR --> TRK
    SOL --> SOLR --> TRK
    REG --> EVMR & SOLR & TRK
    TRK -- Action::Relay --> CTX
    EVMR -- BalanceObserved via multicall --> CTX
    CTX --> HA --> ST
    ST -- RelayEvent --> DUCK
    ST -- Record::RelayEvent --> CH
    ST --> API & MCP
```

## 2. Startup and recovery

Recovery runs before any reader starts, so restored cursors and executions
are visible to the pollers. Persisted cursors are hints, never proof of
completeness: every poller rewinds by an overlap and relies on dedup.

```mermaid
flowchart TD
    A[Engine::new] --> B{config.relay set?}
    B -- no --> Z[engine runs without Relay tracking]
    B -- yes --> C[ResolvedRelayConfig::resolve<br/>validate wallets/tokens per VM]
    C --> D[duckdb.load_relay_events<br/>RelayState::restore_event for each row]
    D --> E[spawn FIFO persist task<br/>upsert_relay_events]
    E --> F[PostgresRelaySource::connect]
    F --> G[load_registry<br/>currencies + swap_currencies + config native rows]
    G --> H{per configured chain}
    H -- evm --> I[reuse evm_readers venue provider<br/>register relay_balance multicall<br/>gap if multicall is unpinned]
    H -- svm --> J[SolanaRelayReader::new rpc_url]
    I & J --> K[RelayTracker::start]
    K --> L[seed fetch queues from restored state:<br/>order legs without final evidence,<br/>claims without payout]
    L --> M[pollers start at persisted cursor − overlap<br/>or first-boot lookback]
```

## 3. Money: from raw integers to exact amounts

Decimals live in exactly one place. Nothing on the Relay path uses floats,
`uiAmount`, default decimals or the truncating `u256_to_decimal_with_scale`.

```mermaid
flowchart LR
    RPC[RPC / SQL boundary<br/>uint256 · lamports · NUMERIC::text] --> RAW[RawUnits / RawDelta<br/>digit strings, any size]
    RAW --> CONV{AssetRegistry::convert<br/>asset id → decimals}
    CONV -- supported --> AMT[Amount<br/>Decimal at exactly the asset's scale]
    CONV -- unknown / conflicting decimals / &gt; 28 --> GAP[CoverageGap UnsupportedAsset<br/>amount skipped, never zero]
    AMT --> ARITH[checked_add / checked_sub / sum<br/>same scale only, mantissa checked]
    ARITH -- overflow or scale mismatch --> AGAP[AccountingError gap<br/>reconciliation Unverifiable]
    AMT --> OUT[serialized as fixed-scale string<br/>"1.500000"]
```

## 4. Orders: Relay request → chain evidence

```mermaid
flowchart TD
    A[orders tick] --> B[orders_updated_since cursor, tracked chains, page]
    B --> C[order_entries for the page]
    C --> D[map_order → OrderLink + legs<br/>inTxs → Deposit/Execute<br/>outTxs → Fill / Refund<br/>status failure, failedTxHash → FailedAttempt<br/>solverRefundTxHash → Refund]
    D --> D2[undecodable tx ref → CoverageGap Order]
    D --> E[emit OrderUpserted]
    E --> F{leg execution known and Final?}
    F -- yes --> G[skip]
    F -- no --> H[FetchQueue.push RelayOrder]
    H --> I[chain reader fetch_execution]
    I -- Some --> J[emit ExecutionObserved<br/>movements for tracked wallets]
    I -- None --> K[LateCommit gap, retry next tick<br/>give up after 120 attempts]
    J --> L[RelayState links execution ↔ orders ↔ claims]
    E --> M[SetCursor relay:orders after the page]
```

## 5. Balances, movements and reconciliation

The core invariant: `observed = opening + Σ covered movements`. Differences
are preserved, never written away.

```mermaid
flowchart TD
    CP[BalanceObserved checkpoint] --> P{pinned to a block/slot?}
    P -- no --> U[Unpinned gap<br/>updates latest only]
    P -- yes --> O{lower block than current opening,<br/>or no opening yet?}
    O -- yes --> RA[becomes opening<br/>recompute pre_baseline of movements]
    O -- no --> LT[update latest if newer]
    RA & LT & U --> R[reconcile holding]

    EX[ExecutionObserved] --> DD{execution already known?}
    DD -- yes --> MG[merge roles / order refs / gaps<br/>block or finality change → move movements, recompute]
    DD -- no --> NEW[insert execution]
    MG & NEW --> MV[insert movements by position + wallet<br/>fee movement rejected if fee already in net movement]
    MV --> R

    R --> S{opening pinned and latest pinned?}
    S -- no --> UV[Unverifiable]
    S -- yes --> CALC[expected = opening + Σ movements in opening..observed<br/>excluding pre_baseline and reorged]
    CALC --> DIFF{observed − expected == 0?}
    DIFF -- yes --> OK[Reconciled]
    DIFF -- no --> DISC[Discrepancy<br/>difference preserved + caveats from gaps]
```

## 6. Reorgs and finality

```mermaid
flowchart LR
    FT[finality tick<br/>rotates over non-final executions] --> RF[re-fetch execution]
    RF -- same block --> FIN[Final once head − block ≥ finality_confirmations]
    RF -- different block or vanished --> RD[emit ReorgDetected from_block]
    RD --> X[executions at/above block → Reorged<br/>movements excluded from sums]
    RD --> Y[balance observations at/above block dropped<br/>reconciliation Unverifiable until a fresh pinned checkpoint]
    RD --> W[re-observed on canonical chain → Final again,<br/>reconciliation recomputed]
```

## 7. Internal ledger (Relay obligations, kept apart from holdings)

```mermaid
flowchart TD
    L[ledger tick, internal_accounts] --> BE[balance_events after cursor id<br/>wallet = ANY bytea]
    BE --> MAP[InternalEvent<br/>request id from column or context_data.requestId<br/>semantics from context, Certainty::Inferred]
    MAP --> RES[Reservation view<br/>set-pending → debits, unset-pending → releases<br/>lifecycle OpenOrRedisOnly / Partially / Released]
    L --> BAL[balances → InternalBaselines]
    L --> CL[app_fee_claims → ClaimsUpserted]
    CL --> PAY{tx_hash set?}
    PAY -- yes --> FQ[fetch payout execution<br/>role ClaimPayout, linked from either side]
    PAY -- no --> PEND[pending claim]
    MAP -. amounts via AssetRegistry .-> GAPS[unsupported asset or oversize value → gap, never zero]
```

## 8. Activity discovery (order-independent)

Incoming transfers, manual moves and unlinked refunds are found by scanning
the chain itself. The cursor of a page is persisted only once every
transaction of that page has been fetched, so a restart during a backlog
re-discovers instead of losing evidence.

```mermaid
flowchart TD
    T[activity tick per chain] --> H[head]
    H --> W{per tracked wallet}
    W --> DA[discover_activity cursor, window]
    DA -- EVM --> LOGS[eth_getLogs Transfer topics<br/>+ trace_filter when available<br/>upper bound head − finality]
    DA -- Solana --> SIGS[getSignaturesForAddress owner<br/>+ every known token account]
    LOGS & SIGS --> PAGE[ActivityPage txs, next_cursor, complete, gaps]
    PAGE --> Q[FetchQueue → fetch_execution → ExecutionObserved]
    Q --> DR{all txs of the page fetched?}
    DR -- yes --> SC[SetCursor relay:activity:chain:wallet]
    DR -- no --> HOLD[keep cursor in memory only,<br/>stop paging this tick]
    PAGE --> G[gaps forwarded:<br/>MissingHistory, TraceUnavailable,<br/>ClosedAccountUnrecoverable, ...]
```

## 9. Persistence path

```mermaid
sequenceDiagram
    participant R as Reader task
    participant C as ChangesTx
    participant E as Engine crank
    participant S as RelayState
    participant P as Persist task
    participant D as DuckDB
    participant CH as ClickHouse offload

    R->>C: Vec<Action::Relay(..)>
    C->>E: recv_many
    E->>S: apply(action, now)
    S-->>E: Vec<RelayEvent> (only what changed)
    E->>P: send(events) FIFO channel
    E->>CH: Record::RelayEvent rows (batched)
    P->>D: upsert_relay_events (one transaction per batch)
    Note over D: replaying a batch is a no-op<br/>keys: chain+tx, chain+tx+position+wallet, holding+block, ...
```
