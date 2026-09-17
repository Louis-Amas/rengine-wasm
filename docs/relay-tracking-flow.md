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


### Details

| Step | Code | Notes |
|---|---|---|
| Readers | `crates/relay/src/sql/mod.rs::PostgresRelaySource`, `crates/relay/src/chain/evm.rs::EvmRelayReader`, `crates/relay/src/chain/solana.rs::SolanaRelayReader`, `crates/relay/src/chain/evm/multicall.rs::RelayBalanceMulticall` | every reader implements `RelayChainReader` (`crates/relay/src/chain.rs`) or `RelaySource` (`crates/relay/src/source.rs`) |
| Orchestration | `crates/relay/src/tracker.rs::RelayTracker::start` spawns one tokio task per concern | `OrderPoller`, `LedgerPoller`, `solana_balance_tick`, `ActivityPoller`, `FinalityPoller` |
| Engine hand-off | `Engine::handle_actions` arm `Action::Relay` in `crates/core/src/engine.rs` | `state.relay.apply(action, now)` returns only the events that changed something |
| Persistence | `Engine::persist_relay_events` → FIFO channel → `RelayRepository::upsert_relay_events` (`crates/db/src/duckdb/relay.rs`); `Record::RelayEvent(RelayEventDb)` → ClickHouse `relay_event` | DuckDB is the recovery store, ClickHouse the append-only history |
| Read surfaces | `crates/api/src/relay.rs` (`/relay/summary`, `/relay/holdings`, `/relay/executions`, `/relay/orders/{id}`, `/relay/internal`, `/relay/coverage`, `/relay/reconciliation`), `relay_summary` in `crates/mcp/src/tools.rs` | read-only, amounts as fixed-scale strings |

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


### Details

* `Engine::setup_relay` (`crates/core/src/engine.rs`) runs after the EVM readers and executors exist and is guarded by `config.relay`; every failure logs, records a `CoverageGap(Source(..))` where possible, and leaves the engine running without Relay tracking.
* Restore: `restore_from_repository` (`crates/relay/src/recovery.rs`) loads all `relay_*` rows in the order `RelayState::restore_event` needs (assets, wallets, checkpoints by block, executions, movements, orders, internal events by id, baselines, claims, coverage, reconciliations, cursors). `pre_baseline` is re-derived on restore, and the opening is the lowest-block pinned checkpoint, so restored state equals the live state regardless of arrival order.
* Cursor rewind (`recovery.rs`): `order_start` (`relay:orders` = `<rfc3339 ns>|<request_id>`, first boot `now − order_lookback`, restart `updated_at − recovery_overlap`), `balance_event_start` (`relay:balance_events`, restart `id − 1000`), `claim_start` (`relay:claims`, `updated_at − recovery_overlap`), `activity_start` (`relay:activity:<chain>:<wallet>`, EVM `block − 256`, Solana signature passed through). An unparseable cursor is a first boot plus a gap.
* Queue seeding: `FetchQueue::seed_from_orders` re-queues every restored order leg without a `Final` execution, `FetchQueue::seed_from_claims` every claim with a `tx` but no `payout_execution`.
* Shutdown: `Engine::stop` aborts the tracker, drops the persist sender, waits up to 10 s for the persist task to drain, then stops DuckDB.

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


### Details

* Types: `RawUnits`, `RawDelta`, `Amount`, `AmountError` in `crates/types/src/relay/amount.rs`; `AssetRegistry`, `AssetStatus`, `UnsupportedReason`, `ConversionError` in `registry.rs`.
* `Amount::from_raw` parses the digits into an `i128` mantissa and calls `Decimal::try_from_i128_with_scale`; anything above the 96-bit mantissa or `decimals > 28` is `Unrepresentable` / `DecimalsOutOfRange`. There is no rounding path.
* `Amount::checked_add/sub` operate on mantissas with the same scale only; `ScaleMismatch` and `Overflow` are errors the caller turns into `GapKind::AccountingError`.
* Registry rows come from `currencies` (+ `swap_currencies`) via `load_registry` (`crates/relay/src/metadata.rs`); a configured `native_decimals` becomes a `MetadataSource::Config` row so a disagreement with the DB is a conflict, not a silent choice. The registry is immutable for the process; new metadata takes effect on restart.
* Boundary decoders: EVM `u256_to_raw` (`derive.rs`), Solana token `amount` strings (never `uiAmount`), SQL `NUMERIC::text` (`queries.rs`).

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


### Details

* SQL: `ORDERS_UPDATED_SINCE` (keyset over `(updated_at, request_id)`, tracked chains only, `LIMIT` = `sql_page_size`) and `ORDER_ENTRIES` in `crates/relay/src/sql/queries.rs`; `inTxs`/`outTxs` are projected in Rust (`sql/decode.rs::tx_refs`) to `{chainId, hash, status, fee, refundLeg}`; undecodable elements land in `OrderRow.malformed_tx_refs`.
* Mapping: `map_order` (`crates/relay/src/tracker/orders.rs`) builds `OrderLink` legs with `LegRole` (`Deposit`, `Fill`, `Refund`, `FailedAttempt`, `Execute`); hashes are parsed per VM with `TxId::parse`, so a Relay `request_id` can never be mistaken for a transaction.
* Fetching: `FetchQueue` (`tracker.rs`) holds at most one entry per `ExecutionId`, merges roles and order refs, rotates so stuck entries cannot starve others, and spends at most `MAX_FETCHES_PER_TICK = 200` real fetches per tick; unknown transactions get a `LateCommit` gap and are dropped after `MAX_FETCH_ATTEMPTS = 120` with a final gap.
* Paging: `MAX_PAGES_PER_TICK = 20` SQL pages per tick; the order cursor is emitted after each page, and restart safety comes from queue seeding plus the overlap.
* Linking in state: `RelayState::apply_execution` back-links orders (legs referencing the execution) and claims (`tx` match); `apply_order` links executions that already exist.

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
    DIFF -- yes --> COV{Blocking caveat?<br/>missing history · no traces · unsupported asset ·<br/>pending execution touching this holding}
    COV -- no --> OK[Reconciled<br/>transient RpcError/LateCommit stay listed as caveats]
    COV -- yes --> INC[Unverifiable: incomplete evidence]
    DIFF -- no --> DISC[Discrepancy<br/>difference preserved + caveats from gaps]
```


### Details

* Checkpoints: EVM via `RelayBalanceMulticall::handle_at_block` (one `getEthBalance` + one `balanceOf` per tracked asset per wallet, `ChainPoint{number: trigger_block, pinned}`), Solana via `SolanaRelayReader::observe_balances` (`getMultipleAccounts`, returned `context.slot`, sum over all token accounts of an (owner, mint), WSOL counted as the token only, token-account listing repeated after the snapshot to detect drift).
* `RelayState::apply_checkpoint`: unpinned → `Unpinned` gap and `latest` only; pinned and lower than the current opening (or no opening) → becomes the opening and `refresh_pre_baseline` re-flags movements; newer → `latest`; then `reconcile`.
* Movements: `MovementId = chain|tx|source|wallet`; sources are `EvmLog{log_index}`, `EvmCallValue`, `EvmInternalCall{trace_path}`, `EvmGasFee`, `SvmLamports{i}`, `SvmToken{i}`, `SvmFee`. A fee movement is rejected (`EvidenceGap::FeeDoubleCountPrevented`) when `fee_included_in_movements` is set (Solana: the payer's lamport diff already includes the fee).
* EVM derivation (`derive.rs::derive_execution`): fee = `gas_used × effective_gas_price` (+ blob fee, + `l1Fee` from the raw receipt), failed transactions keep only the fee movement, transfer logs produce one movement per tracked side, traces skip reverted frames and zero values.
* Solana derivation (`chain/solana/evidence.rs::derive_execution`): pre/post lamport and token balance diffs per account index, `RentReserve`/`RentRefund`/`Wrap`/`Unwrap` kinds, versioned account-key ordering (static, loaded writable, loaded readonly).
* `reconcile`: needs a pinned opening and a pinned latest; covered movements are those in `(opening_block, observed_block]`, not `pre_baseline`, not on a `Reorged` execution; `Reconciliation.caveats` lists coverage gaps on the holding, wallet or asset.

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


### Details

* `FinalityPoller` (`tracker.rs`) continues after the last processed `ExecutionId` and wraps, so a large backlog cannot starve later executions; a `Reorged` execution the chain no longer knows is refreshed at most `MAX_REORG_REFRESH_ATTEMPTS = 60` times, then reported once more and left alone.
* `RelayState::apply_reorg`: marks executions at or above `from_block` on that chain `Reorged`, drops `openings`/`latest` observations at or above the block, marks their reconciliations `Unverifiable("balance observation in reorged range")`, records `GapKind::ReorgDetected{from_block}`, and recomputes touched holdings.
* Re-observation: `apply_execution` detects a block or finality change on a known execution, moves its movements to the new block, recomputes `pre_baseline`, and recomputes the reconciliations of every holding the execution touches.
* Discovery lag: EVM activity pages stop at `head − finality_confirmations` (`discovery.rs::page_bounds`) so a reorg cannot insert a transaction into an already-scanned block.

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


### Details

* SQL: `BALANCE_EVENTS_AFTER` (`id > $1`, `wallet = ANY($2::bytea[])`, ascending by id), `BALANCES_FOR`, `APP_FEE_CLAIMS_FOR` (`wallet = ANY($1::text[])`, lowercased EVM text at the source).
* Mapping (`crates/relay/src/tracker/ledger.rs`): `map_balance_event` takes the request id from the column, else from `context_data->>'requestId'` (`RequestIdSource`), and classifies `context` into `LedgerSemantics` with `Certainty::Inferred` (`set-pending-amount` → Reservation, `unset/reset-pending-amount` → Release, `pay-fees` → FeeCredit, `claim` → Claim, `execute-transaction-request` → SponsorDebit, accounting contexts → Adjustment, else Unknown).
* `RelayState::derive_reservation` folds debits and releases per `(request_id, holding)`; a lifecycle is `Released` only when every debited holding has a release of at least the same size; arithmetic failures become `GapKind::AccountingError` on the order scope.
* Claims: `Claim.payout_execution` is set from either direction (claim first or execution first); the payout is fetched with `DiscoverySource::RelayClaim`.
* Everything here is Relay's *internal* view and never enters physical-holding reconciliation.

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


### Details

* `ActivityPoller::tick` (`tracker.rs`) keeps a `WalletCursor { committed, pending }` per wallet: a discovered page becomes `pending`, its txs enter the `FetchQueue`, and `SetCursor` is emitted only when none of the page's txs is still queued; at most `MAX_ACTIVITY_PAGES_PER_TICK = 50` pages per wallet per tick.
* EVM (`chain/evm.rs::discover_activity`, `discovery.rs`): two `eth_getLogs` queries per chunk (wallet as `topics[1]` and `topics[2]`), adaptive range halving on result-cap errors, `trace_filter` for native activity when the mode allows and the endpoint offers it; `next_cursor` = last scanned block.
* Solana (`chain/solana/activity.rs`): backward `getSignaturesForAddress` walks over the owner and every known token account, an opaque JSON cursor with per-account `until`/`before` bounds and a slot floor, truncation detected with a one-signature probe.
* Gap kinds emitted here: `MissingHistory{from,to}`, `TraceUnavailable`, `ClosedAccountUnrecoverable`, `RpcError`, and `Other` for `scan_token_accounts = false`.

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

### Details

* Batching: the crank calls `handle_actions` per batch of actions; `RelayState::apply` runs under the state write lock and does no I/O.
* DuckDB (`crates/db/src/duckdb/relay.rs`): one table per `RelayEvent` variant, typed key columns plus `payload_json` (the exact serde form of the event), amounts as `VARCHAR`, `INSERT … ON CONFLICT DO UPDATE` per row inside one transaction per batch; duplicate keys within a batch keep the last occurrence.
* ClickHouse (`crates/db/clickhouse_migrations/0033_relay_event.sql`, inserter in `crates/db/src/clickhouse.rs`): append-only, `amount String`, `payload_json String`; goes through the existing offload sink so no part is created per crank.
* Ordering: a single persist task drains the channel FIFO and retries a failed batch before any later batch, so cursors cannot overtake missing evidence. Invalidation events remove orphaned checkpoints/movements from the recovery projection in the same transaction as their replacements; old evidence remains archived.
