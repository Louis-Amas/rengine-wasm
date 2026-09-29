# Relay observer data flow

```mermaid
flowchart LR
    PG[Solver PostgreSQL: currencies and optional swap_currencies] -->|one read-only snapshot at startup| REG[Immutable asset registry]
    K[Existing Kafka: processed_requests and processed_request_entries] --> ORD[Order links and transaction references]
    SQL[Alternative: poll the same two PostgreSQL order tables] --> ORD
    REG --> CH[Chain readers]
    ORD --> CH
    RPC[EVM and Solana RPC] --> CH
    CH --> ST[Holdings, movements and reconciliation]
    ST --> DB[Local DuckDB recovery]
    ST --> API[Observed exposure API and dashboard]
```

Select exactly one order source: Kafka or PostgreSQL polling. The metadata
connection closes after startup. Restart to pick up changed token
metadata. Kafka does not carry currency, internal balance, balance-event or
fee-claim data in this observer.

PostgreSQL order mode opens read-only connections on its polling cadence and
reuses a persisted observation window. See [configuration and local tests](relay-kafka.md).

```mermaid
flowchart TD
    START[Start] --> RESTORE[Restore local DuckDB state]
    RESTORE --> INPUT[Bootstrap existing order CDC and read token metadata]
    INPUT --> READ[Start pinned balance reads and activity discovery]
    READ --> APPLY[Apply order links and chain evidence]
    APPLY --> SAVE[Persist rows, state changes and next Kafka offsets atomically]
    SAVE --> ACK[Persistence receipt allows next CDC input]
    ACK --> APPLY
```

For each holding, reconciliation compares the latest chain checkpoint with
`opening balance + covered movements`. Request links distinguish deposits,
fills, refunds and failed attempts. Independent activity discovery can find
transfers absent from order CDC. An observed fee payout has no claim label,
because claim ingestion is outside the current scope.

Observed trade exposure includes request-linked movements after the reset
boundary. It is not an expected-inventory ledger or a hedge executor. Source
freshness, chain freshness, missing evidence and reorgs remain explicit coverage
conditions. Kafka retention and `no_data` snapshot limitations are described in
[the source contract](relay-kafka.md). Chain-reader details are in
[Relay tracking](relay-tracking.md).
