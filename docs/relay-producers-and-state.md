# Relay: producers, crank, and the complete state

This describes the implementation in this working tree on 22 September 2026.
The earlier production-read run was scheduled to stop at **15:38:52 Paris time
on September 22**. Monitoring is configured to export every 10 seconds. Its
previous session database was preserved. The additional monitoring changes in
this working tree still require deployment; this document is not a live status
check.

The crank owns the mutable ledger. Producers do the reads and decoding, then
send prepared actions through MPSC. The crank applies those actions in order,
publishes a read-only snapshot, and hands events to a background writer.

For the current target-based rebalancer and proposed Dijkstra strategy, see
[Rebalancing strategies and in-memory bridge locks](relay-rebalancing-strategies.md).

## What crank does — high-level diagram for Miro

The general engine's crank follows this loop:
**Read MPSC → Apply updates → Execute data transformers → Execute strategies.**
Producers have already read and decoded the external data before sending it.

Copy the code inside this block into a Mermaid-capable Miro diagram tool.
Solid arrows show execution order; dotted arrows show state access.

```mermaid
flowchart LR
    subgraph C["CRANK"]
        A["Read MPSC"]
        B["Apply updates"]
        T["Execute data transformers"]
        S["Execute strategies"]
        L["In-memory State<br/>Ledger + derived data<br/>Owned by crank"]
        A --> B --> T --> S
        S -->|"Next updates"| A
        B -.->|"Update ledger"| L
        L -.->|"Read current state"| T
        T -.->|"Crank applies derived indicators"| L
        L -.->|"Read updated state and indicators"| S
    end
```

### Where the ledger sits

**The ledger lives in memory, inside the engine state owned by crank. It is
state that remains available across loop iterations, not another pipeline step.**
The Relay ledger is `State.relay`; derived indicators live alongside it in
`State.indicators`.

1. **Read MPSC:** receive prepared actions from producers.
2. **Apply updates:** update the ledger's balances, orders, transactions,
   movements and their links. Other actions update the rest of engine state.
3. **Execute data transformers:** run transformers triggered by the changed
   state. Crank applies their derived indicators before strategies execute.
4. **Execute strategies:** run strategies triggered by the original changes
   and the new indicators. They evaluate current state and produce execution
   requests. Executors handle those requests; subsequent results return as
   actions through MPSC.

DuckDB stores recovery data in the background. It is not the live ledger that
crank reads for each update. Storage and publication details are deliberately
omitted from this high-level diagram.

### Plain-text version for Miro shapes

```text
CRANK LOOP
Read MPSC -> Apply updates -> Execute data transformers -> Execute strategies
    ^                                                            |
    +------------------------ Next updates ----------------------+

STATE OWNED BY CRANK — remains in memory between iterations
  Ledger: balances, orders, transactions, movements and links
  Derived data: indicators produced by transformers

Apply updates       -> updates the ledger
Data transformers   -> read state and produce derived indicators
Crank               -> applies those indicators before strategies run
Strategies          -> evaluate updated state and produce execution requests
```

**General engine versus observer:** this diagram includes the general engine's
transformer and strategy stages. The current **tracking-only observer** skips
both stages and does not submit trades. This documentation change does not
turn those stages on in the observer.

## What producers do — high-level diagram for Miro

**Each producer reads external data, decodes it, and sends prepared state updates
through MPSC.** Producers own the network/database work and retries. Crank
receives facts it can apply to its in-memory state.

This diagram describes the configured Relay observer producers. All solid arrows
into the shared inbox carry actions for crank. The dotted arrow is a **separate
producer-to-producer queue** for transaction fetch requests.

```mermaid
flowchart LR
    M["Metadata producer - startup<br/>Read configured assets and wallets"]
    O["Order producer<br/>Read orders and transaction references from PostgreSQL"]
    T["Transaction producer<br/>Fetch referenced transactions and receipts<br/>Decode movements and fees"]
    B["Balance producers<br/>Read native and token balances from chain RPCs"]
    F["Finality producer<br/>Refresh known transaction evidence"]
    I["Inventory target producer<br/>Read desired inventory from PostgreSQL"]
    H["Persistence health feedback<br/>Observe background commit success or failure"]
    Q["MPSC TO CRANK<br/>Prepared actions"]
    M -->|"RegisterAssets / RegisterWallets"| Q
    O -->|"OrderUpserted / SetCursor"| Q
    O -.->|"Transaction references - separate queue"| T
    T -->|"ExecutionObserved + decoded movements"| Q
    B -->|"BalanceObserved"| Q
    F -->|"Updated transaction evidence / invalidation actions"| Q
    I -->|"RefreshTargets"| Q
    H -->|"SetCursor - persistence health"| Q
```

### Exactly what they write to MPSC

The normal message is a list of **`Action::Relay(...)` actions**. In the updated
working tree, `ChangeBatch` wraps that list with runtime-only queue timing
metadata. The payload is decoded data, not SQL, a raw RPC response, or a command
asking crank to fetch a transaction.

| Producer | Action sent to crank | What the payload means |
|---|---|---|
| Metadata | `RegisterAssets`, `RegisterWallets` | Asset identity, decimals and names; tracked chain/wallet identity and labels. |
| Orders | `OrderUpserted` | Request ID, status, source timestamp and legs referencing chain/transaction IDs. A referenced transaction may still be awaiting its separate fetch. |
| Transactions | `ExecutionObserved { execution, movements }` | Transaction identity, block, success/finality, fees, order references, and decoded signed movements for tracked holdings. EVM traces are disabled in this observer. |
| Balances | `BalanceObserved(checkpoint)` | Chain + wallet + asset, **absolute observed balance**, block/slot, pinning, observation time and source. This is not a balance delta inferred from a transaction. |
| Finality | `ExecutionObserved`, and `ReorgDetected` when applicable | Refreshed evidence for a known transaction, or a chain/block boundary whose old evidence must be invalidated. Reorg monitoring was excluded; existing correctness handling still runs. |
| Inventory targets | `RefreshTargets(Some(snapshot))`, or `RefreshTargets(None)` on failure | Desired inventory, unresolved target units and poll health. These are targets, not actual wallet balances. |
| Source progress / persistence feedback | `SetCursor` | Source position/window, source health, acknowledgement ticket or persistence health. The durable acknowledgement itself returns to the producer on a separate watch channel. |
| Producers reporting evidence problems | `CoverageGap` | Scope, kind, timestamps and explanation of missing/unsupported/failed evidence. An RPC failure does not fabricate a zero balance. |

The EVM block reader also sends the generic action
`Action::SetIndicator("evm:<venue>:block_number", height)` when it observes a new
head. That updates the engine's block indicator independently of balance actions.

### The three balance producer paths

- **Block-triggered EVM multicall:** reads many native/token balances together
  when a new block triggers the reader. Configured for 51 EVM chains.
- **Timer-triggered direct EVM reads:** concurrently calls `eth_getBalance` and
  ERC-20 `balanceOf`. Configured for Somnia (5031).
- **Solana/Eclipse account reads:** discovers token accounts and reads their
  balances with slot context.

All three send the same `BalanceObserved` action. Each EVM chain selects one
balance path; the direct reader does not duplicate that chain's multicall reads.

### Concrete example: what crank receives

Illustrative payloads, not literal Rust or JSON:

```text
BalanceObserved
  chain: Base
  wallet: solver-A
  asset: USDC
  balance: 125.00
  block: 12345
  pinned: true
  observed_at: time of observation

OrderUpserted
  request_id: order-42
  status: success
  legs: deposit transaction on Ethereum, fill transaction on Base

ExecutionObserved
  transaction: the fill transaction on Base
  block: 12345
  status: success
  fee: decoded transaction fee
  movements: solver-A sent 25.00 USDC
  order_refs: order-42
```

The checkpoint says **what the wallet balance was**. The execution says **what
that transaction did**. The order links transactions to the request. These can
arrive in either order; crank keeps and links the records in memory.

### Plain-text version for Miro shapes

```text
Metadata producer ------ RegisterAssets / RegisterWallets --------+
Order producer --------- OrderUpserted / SetCursor ---------------+
Transaction producer --- ExecutionObserved + movements ----------+
Balance producers ------ BalanceObserved ------------------------+--> MPSC
Finality producer ------ Refreshed evidence / invalidations ------+    to crank
Target producer -------- RefreshTargets -------------------------+
Persistence feedback --- SetCursor for persistence health --------+
Evidence problems ------ CoverageGap ----------------------------+

Order producer -- separate transaction-fetch queue --> Transaction producer
```

Startup recovery is separate: it loads durable state from DuckDB before the
crank starts. It is not a live producer repeatedly sending the whole ledger
through MPSC. Producers send updates; the ledger remains owned by crank.

## After crank — database offloading diagram for Miro

At a high level, it is simply **Crank → DuckDB → ClickHouse**.

```mermaid
flowchart LR
    C["Crank"] -->|"Background write"| D["DuckDB"]
    D -->|"Background export"| H["ClickHouse"]
```

- **Crank:** updates the live ledger in memory and hands off changes without
  waiting for the database write.
- **DuckDB:** saves recovery state and holds records waiting for export.
- **ClickHouse:** stores exported analytics for Grafana.

Writes and export run in background tasks. If ClickHouse is unavailable,
DuckDB keeps pending records for retry. The handoff queues have limits: if a
writer queue fills, ingestion stops explicitly rather than silently losing data.

Plain text for Miro:

```text
Crank -- background write --> DuckDB -- background export --> ClickHouse
```

## 1. The complete data flow

```mermaid
flowchart TB
    subgraph External[External data]
        PG[Production PostgreSQL]
        EVM[EVM RPC endpoints]
        SVM[Solana / Eclipse RPC endpoints]
    end
    subgraph Producers[Producer tasks: reads and decoding]
        ORD[Order poller: map order rows and transaction references]
        FETCH[Transaction worker: fetch and decode referenced transactions]
        BAL[Balance readers: native balances and configured tokens]
        FIN[Finality reader: refresh non-final transactions and detect reorgs]
        TARGET[Inventory target poller]
    end
    PG --> ORD
    PG --> TARGET
    ORD -->|Transaction requests via MPSC| FETCH
    EVM --> FETCH
    SVM --> FETCH
    EVM --> BAL
    SVM --> BAL
    EVM --> FIN
    SVM --> FIN
    ORD --> Q
    FETCH --> Q
    BAL --> Q
    FIN --> Q
    TARGET --> Q
    Q[MPSC: prepared Action::Relay messages] --> CRANK
    CRANK[Crank: sole mutable State owner] -->|Publish| SNAP[Immutable state snapshot]
    SNAP --> API[Read-only API]
    SNAP -.->|Read existing identities and finality| Producers
    CRANK -->|try_send: no database wait| W[Ordered Tokio persistence worker]
    W --> DB[DuckDB actor: encode records, commit recovery and outbox]
    DB --> EXPORT[Background ClickHouse exporter]
    EXPORT --> CH[Local ClickHouse]
    W -.->|Durable receipt after commit| ORD
    API --> MON[Monitor: sample every 10 seconds]
    MON --> CH
    CH --> G[Grafana: balances and latency percentiles]
```

An arrow into the crank carries **data already read and decoded**. The crank
does not fetch a transaction, query PostgreSQL, or read DuckDB for each action.
A published snapshot can be retained by a reader while the crank updates its
own state. Relay's large maps share unchanged tree nodes between snapshots.

## 2. Every producer and what it reads

The prepared observer has 54 supported chains: 52 EVM chains plus Solana and
Eclipse. These are configuration counts, not a claim that all RPCs are healthy.
Six unsupported requested chains remain explicit coverage exclusions.

| Producer / task | Reads | Produces | Frequency / scope in the prepared observer |
|---|---|---|---|
| Recovery loader | Dedicated local DuckDB recovery snapshot and events | Initial `State.relay`; rebuilds runtime indexes | Once before the crank starts. This is a startup read, not a per-action read. |
| Asset metadata loader | PostgreSQL `currencies`, optionally `swap_currencies`; configured chain/wallet/token definitions | Producer-side asset registry; `RegisterAssets`, `RegisterWallets`, coverage gaps | Startup. Tracking mode publishes metadata for configured checkpoint assets rather than the entire currency registry. |
| PostgreSQL order poller | `public.processed_requests` and `public.processed_request_entries` | `OrderUpserted`, coverage gaps, source cursors; transaction fetch requests | Configured every 5 seconds, after the previous work completes. Initial and subsequent reads use the session's persisted creation-time window. |
| Referenced-transaction worker | EVM transaction, receipt and block information; SVM transaction metadata and slot information | `ExecutionObserved { execution, movements }`, coverage gaps | Own queue, checked every second; up to 200 attempts per tick, at most 16 concurrent fetches, 10-second timeout per attempt. Retries stay outside the crank. |
| EVM block / balance readers | New block notifications or head polling; pinned multicall for native balances and ERC-20 `balanceOf` | `BalanceObserved`, errors as coverage gaps | 51 configured EVM chains use the Relay multicall path, according to `every_x_block`. The reader owns response decoding. |
| Direct EVM balance reader | Head/block, then concurrent `eth_getBalance` and ERC-20 `balanceOf` calls | `BalanceObserved` | Somnia (5031) uses `rpc_balance_poll`; interval follows its configured block time, minimum 50 ms. |
| SVM balance reader | Token-account discovery (`getTokenAccountsByOwner`, cached), account snapshots (`getMultipleAccounts`) and returned slot context | Native and token `BalanceObserved` checkpoints | Solana and Eclipse; configured 250 ms between scheduled rounds, with actual cadence limited by RPC duration. |
| Finality / reorg reader | Immutable snapshot of known non-final executions; refetched transaction evidence from RPC | Updated `ExecutionObserved`, `ReorgDetected`, coverage gaps | Configured every 60 seconds through `activity_poll_interval`; rotates through a bounded candidate batch. Does not discover unrelated wallet activity. |
| Inventory target poller | PostgreSQL `chains` target configuration plus currency precision metadata | `RefreshTargets`, including poll health and unresolved units | Every 30 seconds. Targets describe desired inventory; they are not observed balances. |
| Persistence health feedback | Success/failure of the local recovery commit | `SetCursor` for persistence health; durable source receipt on a separate watch channel | After writes / health transitions. No chain or production database reads. |

The order source is **PostgreSQL in this observer**. Kafka CDC is an alternative
source implemented in the repository; the two are mutually exclusive. CDC maps
source changes into prepared order actions and uses the same durability receipt
rule before acknowledging its source position.

There is no active producer here that reads every wallet's unrelated transfer
history. The legacy activity poller exists in the repository, but tracking mode
does not start it. EVM traces are forced off: no `debug_traceTransaction`,
`trace_transaction`, or `trace_filter` calls from the observer's tracking path.
Intentionally disabled traces do not create missing-trace errors.

### What “decoding a transaction” means

For an EVM order transaction, the producer obtains its transaction and receipt,
then extracts the transaction identity, inclusion block, success/failure, ERC-20
transfer logs, top-level native value, and fees where available. For Solana it
uses the transaction response and pre/post balance metadata.

The crank receives that structured result. It does not decode raw RPC JSON.
Without EVM traces, decoded movements do not claim to include every internal
native transfer. Directly observed native balances still come from balance RPCs.

### Other engine inputs, inactive in this observer

The general engine also accepts exchange balances, positions, open orders,
order books, trades, EVM execution completion, strategy/transformer actions,
and control commands. This observer has no trading strategies, signers or
exchange readers, and its HTTP middleware rejects mutating requests. Those
features explain the non-Relay fields in `State` below.

## 3. What the full state looks like

There is one root `State`. `Engine.owned_state` is the mutable instance used by
the crank; `SharedState` publishes an immutable `Arc<State>` for readers.

```mermaid
flowchart LR
    ROOT[State] --> RELAY[relay: RelayState]
    ROOT --> MARKET[Market data: book, orderbooks, market_specs]
    ROOT --> ACCOUNT[Account data: balances, open_orders, positions, spot_exposures]
    ROOT --> STRAT[Strategy data: indicators, storage]
    ROOT --> PENDING[pending_transactions]
    RELAY --> OBS[Observed chain state: latest, executions, movements, orders]
    RELAY --> META[Reference data: assets, wallets, balance_policies]
    RELAY --> HEALTH[Health: coverage, cursors]
    RELAY --> IDX[Runtime indexes: execution blocks, checkpoint blocks, movements, order links]
    RELAY --> INTERNAL[Internal ledger: events, baselines, claims, reservations]
    RELAY --> LIQ[Liquidity journal and inventory targets]
    RELAY --> AUDIT[Legacy audit: openings, reconciliations]
    RELAY --> REC[Recovery boundaries and tracking_only flag]
```

### Root `State`: every field

| Field | Key → value | Meaning |
|---|---|---|
| `indicators` | Indicator ID → decimal | Computed strategy indicators. |
| `balances` | Venue/account/symbol → decimal | General exchange balance state; Relay chain balances live in `relay.latest`. |
| `book` | Venue/instrument → top-of-book update | Best bid and ask. |
| `orderbooks` | Venue/instrument → depth book | Configured L2 depth. |
| `open_orders` | Account/instrument → order ID → order details | Exchange open orders. |
| `positions` | Account/instrument → perpetual position | Size, prices, PnL, leverage. |
| `spot_exposures` | Venue/account/symbol → decimal | General engine spot exposure. |
| `market_specs` | Venue/instrument → market specification | Precision and trading constraints. |
| `storage` | Storage key → bytes | Strategy-owned opaque values. |
| `pending_transactions` | Execution label → count | In-flight submitted EVM transactions. |
| `relay` | One `RelayState` | The observer ledger, described below. |

### `RelayState`: every field

| Field | Contents / identity | Used by this observer |
|---|---|---|
| `tracking_only` | Runtime mode flag | `true`; selects the fast observation path. |
| `assets` | Asset ID → symbol, name, decimals | Yes; asset ID contains chain and native/token identity. |
| `wallets` | Chain + wallet → tracked wallet / label | Yes. |
| `balance_policies` | Chain → required holding keys and freshness TTL | Yes; configured TTL is three block times. |
| `latest` | Holding key → latest balance checkpoint | Yes; authoritative last observed amount. |
| `executions` | Chain + transaction hash/signature → execution | Yes; one entry per transaction, even if multiple orders reference it. |
| `movements` | Execution + transfer position + wallet → decoded movement | Yes; decoded evidence, deduplicated by identity. |
| `orders` | Request ID → order and chain transaction legs | Yes; maps Relay orders to executions. |
| `coverage` | Stable gap key → kind, scope, detail, occurrence information | Yes; missing evidence/errors remain explicit. Historical gaps can survive recovery. |
| `cursors` | Cursor name → value and update timestamp | Yes; source position, source mode/health, persistence health and other recovery markers. |
| `tracking_executions` | Chain → block → execution IDs | Runtime index for reorg handling. Rebuilt after recovery. |
| `tracking_checkpoints` | Chain → block → holding keys | Runtime index for checkpoint invalidation. |
| `tracking_movements` | Execution ID → movement IDs | Runtime index for replacing one transaction's movements. |
| `tracking_order_links` | Execution ID → request ID → leg role | Links orders and transactions arriving in either order without scanning all orders. |
| `openings` | Holding → opening checkpoint | Cleared in tracking mode; legacy audit only. |
| `reconciliations` | Holding → expected/observed comparison and caveats | Cleared in tracking mode; not regenerated by this observer. |
| `internal` | Internal balance events, baselines, claims, reservations | Available state model; this PostgreSQL order poller does not populate these tables. Existing recovered data can remain. |
| `liquidity` | Explicit operation journal and accumulated chain/global amounts | Available state model; distinct from RPC balances. Current order-only producer does not synthesize an opening liquidity inventory. |
| `liquidity_targets` | Optional target list + observed/expiry timestamps | Populated by the target poller. |
| `unresolved_targets` | Targets whose asset/units cannot be resolved | Populated by the target poller. |
| `liquidity_error` | Optional journal/validation error | Retained explicitly; never turned into zero. |
| `recovery` | Recovery version, generation and compaction boundaries | Loaded at startup. Periodic compaction is disabled for this observer. |

The four `tracking_*` indexes are runtime-only (`serde(skip)`): recovery rebuilds
them from stored orders, executions, movements and checkpoints. They are not
four extra copies of the transaction payloads.

### Nested state retained by the general model

`internal` contains exactly:

```text
internal
├── events: event ID → internal balance event
├── baselines: holding → reported internal balance
├── claims: claim ID → claim
└── reservations: request ID → debits, releases, lifecycle, certainty
```

`liquidity` contains exactly:

```text
liquidity
├── operations: operation ID → operation, entry IDs, voided flag, settled amounts
├── rolled_back_requests: request IDs
├── voided_ids: operation IDs
├── request_statuses: request ID → status and timestamp
├── by_source: source ID → operation IDs
├── chain_balances: asset → chain → exact integer amount
├── global_balances: asset → exact integer amount
├── sequence: local journal sequence
└── last_entry_id: most recently assigned entry ID
```

`recovery` contains `version`, `generation`, `through_blocks`, `holdings` (carry
values), `exposure_reset`, `closed_orders_before`, and `missing_liquidity_orders`.
These are recovery/accounting boundaries, not a substitute for live RPC balances.

## 4. A concrete ledger entry

Illustrative values only; these are not a dump of production data:

```text
relay.latest[(chain=8453, wallet=solver-A, asset=USDC-contract)]
    balance: exact amount, with decimals
    at: { number: 123456, hash: block-hash, pinned: true }
    observed_at: time this block observation was first obtained
    source: EVM multicall

relay.orders[request-123]
    status: success
    origin_chain_id: 1
    destination_chain_id: 8453
    user / recipient / sponsor: optional addresses
    legs:
        { role: deposit, chain_id: 1, tx: 0xaaa..., block: ..., status: success }
        { role: fill, chain_id: 8453, tx: 0xbbb..., block: ..., status: success }
    fail_reason: optional
    source_updated_at: source row update time

relay.executions[(8453, 0xbbb...)]
    block / block_hash / timestamp
    status: success
    finality: pending, final, or reorged
    order_refs: [request-123]
    roles: [fill]
    fee / fee_included_in_movements
    discovered_via / evidence gaps

relay.movements[(execution=0xbbb..., source=log-index-7, wallet=solver-A)]
    wallet / asset / signed delta / movement kind
    counterparty / block / pre_baseline
```

A movement is evidence from a transaction. A checkpoint is a direct observation
of a balance. Updating a checkpoint does not require replaying transaction history.
A repeated observation of the same block does not advance its freshness timestamp.

## 5. Exactly what happens for one update

```mermaid
sequenceDiagram
    participant RPC as Chain RPC
    participant P as Balance producer
    participant C as Crank / owned State
    participant R as API reader
    participant W as Tokio writer
    participant D as DuckDB actor
    P->>RPC: Read balances at a chain point
    RPC-->>P: Raw response
    P->>P: Decode and validate amounts / block context
    P->>C: MPSC BalanceObserved(checkpoint)
    C->>C: Compare existing checkpoint and update latest and block index
    C->>R: Publish immutable snapshot
    C->>W: try_send Checkpoint event
    Note over C: Continue to the next action without waiting for commit
    W->>D: Build / encode rows and commit ordered events
    D-->>W: Durable commit completed
```

Plain-text version (for viewers without Mermaid support):

```text
Chain RPC <-- balance producer reads balances
                  |
                  | decode response, prepare BalanceObserved
                  v
              MPSC inbox
                  |
                  v
                CRANK (owns the mutable ledger)
                  | update latest balance and block index in memory
                  | publish immutable snapshot --> API readers
                  | try_send persistence event
                  v
            Background Tokio writer
                  | encode records and commit via DuckDB actor
                  v
                DuckDB --> background export --> ClickHouse --> Grafana

Crank continues after enqueueing, without waiting for the database commit.
If the writer queue is full, ingestion stops rather than dropping the event.
```

For orders and executions the same pattern applies: keyed upsert, merge links,
deduplicate movements, publish, enqueue. On a reorg, indexes locate the affected
chain/block range. Reorg work scales with the affected records, so it is not
promised to be constant time.

The observer also bypasses strategy/transformer execution, so its crank does not
acquire their runtime locks.

The crank processes up to **128 individual actions per incoming frame**. Bulk
registration/internal-event producer payloads are also split. One transaction
can still contain multiple decoded movements; 128 actions is not a fixed byte
or CPU-time bound.

## 6. Cheap arithmetic versus expensive reconstruction

You are right that `expected += delta` and `difference = observed - expected`
are cheap when they operate on already-maintained totals. Neither operation
needs I/O. The old path repeatedly scanned all movements, executions and gaps
and rebuilt large caveat lists. That is expensive CPU work even with zero I/O.

This observer tracks fresh balances and decoded orders, so that full audit path
is disabled. The general engine's legacy reconciliation remains available when
`tracking_only = false`. This refactor does **not** claim to implement a new
incremental expected-balance audit.

## 7. Queues, durability, and remaining waits

- Producer → crank uses the existing unbounded MPSC channel. Sending does not
  await the crank, but a slow consumer can still accumulate memory. Incoming
  batch and pending action gauges make that backlog visible.
- Crank → Relay writer is a bounded FIFO of 512 batches; generic analytics uses
  a separate FIFO of 512 batches. Writers coalesce up to 64 queued batches per commit. The crank uses `try_send`.
- A full or closed writer queue is a fatal ingestion error. The crank stops
  ingestion instead of waiting or claiming dropped events were persisted.
- Large PostgreSQL snapshots are paced in 2,048-action chunks by the producer;
  each chunk waits for its durable receipt before sending the next. A large
  bootstrap therefore cannot fill the writer queue with the whole snapshot.
- PostgreSQL/Kafka source acknowledgement still waits for a durable receipt in
  the **producer**, after all preceding events have committed. This wait is
  necessary for recovery correctness; it is not a crank wait.
- Published state can be ahead of disk. A restart recovers the durable prefix
  and the source replays unacknowledged work. Shutdown attempts to drain accepted
  batches with a 10-second deadline per writer.
- RPC reads, PostgreSQL queries, startup recovery, background commits and export
  still take time. The PostgreSQL creation-window rescan is a separate remaining
  producer cost. Making the crank fast does not make those reads instantaneous.
- General-engine maintenance/control operations can still do I/O. The read-only
  observer rejects those controls and disables periodic recovery compaction.

## Source map

- [Root State and immutable publication](../crates/types/src/state.rs)
- [Relay fields, actions, indexes and application](../crates/types/src/relay/state.rs)
- [Crank, startup wiring and writer handoff](../crates/core/src/engine.rs)
- [Producer spawning, balance/finality tasks and fetch budgets](../crates/relay/src/tracker.rs)
- [PostgreSQL producer and transaction worker](../crates/relay/src/tracker/postgres.rs)
- [Actual PostgreSQL queries](../crates/relay/src/postgres.rs)
- [EVM reads and decoding](../crates/relay/src/chain/evm.rs)
- [Solana reads and decoding](../crates/relay/src/chain/solana.rs)
- [Ordered recovery writer](../crates/relay/src/persistence.rs)
- [Monitoring and Grafana](relay-monitoring.md)

## Validation of this refactor

Offline measurements on this machine, using the development build with
`rengine-types`, `rengine-db`, and `relay` optimized at level 2:

| Measured operation | Fixture | p50 | p90 | p99 | Maximum |
|---|---|---:|---:|---:|---:|
| Apply one balance checkpoint and publish a snapshot | 50,000 executions + 50,000 movements; 2,000 updates; reader retains old snapshot | 1 µs | 1 µs | 1 µs | 19 µs |
| Full observer `handle_changes`, including nonblocking writer handoff | 1,000 frames of 128 actions: 64 new executions + 64 balances per frame; 50,000 initial executions, 52 chain policies; retained reader snapshot | 1.170 ms | 1.412 ms | 1.578 ms | 1.708 ms |

The second test grows to 114,000 executions. It measures prepared-action
processing; producer construction, RPC latency, database commit and export are
outside the timed operation. These are synthetic local measurements, not a
production SLA or a like-for-like comparison with the previous live run.

Tests also check that a deliberately unconsumed writer does not make the crank
wait, queue saturation returns an error, a retained snapshot stays immutable,
duplicate blocks do not renew freshness, conflicting transaction evidence is
rejected, reorg/reinclusion survives replay, tracing Off performs no trace RPC,
and PostgreSQL emits the next large-snapshot chunk only after a durable receipt.

The offline measurements above preceded the live restart. Live startup exposed
additional writer bottlenecks: incoming one-action messages and analytics commits
now coalesce, export receipts use bulk upserts in the recovery transaction, and
the exporter drains within an interval budget instead of stopping at 64 deliveries.
The separate 10-second monitoring collector remains enabled.
