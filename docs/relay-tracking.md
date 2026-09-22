
### Strategy access

WASM strategies read the same views through `strategy_api::relay` (host
imports `relay-*` in `crates/strategy_api/strategy.wit`, served by
`crates/wasm-runtime/src/relay_imports.rs`). The query logic is shared with
the HTTP routes (`rengine_types::relay::views`), so a strategy and the API
never disagree on freshness, filters or ordering.

| function | returns | HTTP equivalent |
|---|---|---|
| `relay::summary()` | `RelaySummary` | `GET /relay/summary` |
| `relay::holdings(chain_id, wallet)` | `Vec<HoldingSummary>` (fresh chains only) | `GET /relay/holdings` |
| `relay::holding(key)` | `Option<HoldingSummary>` (`None` if untracked or stale) | — |
| `relay::balance(key)` / `relay::opening_balance(key)` | `Option<BalanceCheckpoint>` (latest / opening, any age) | — |
| `relay::reconciliation(key)` | `Option<Reconciliation>` | — |
| `relay::reconciliations(status)` | `Vec<Reconciliation>` (fresh chains only) | `GET /relay/reconciliation` |
| `relay::executions(chain_id, wallet, limit)` | `Vec<ExecutionWithMovements>` newest block first | `GET /relay/executions` |
| `relay::execution(id)` | `Option<ExecutionWithMovements>` | — |
| `relay::order(request_id)` | `Option<OrderWithExecutions>` | `GET /relay/orders/{id}` |
| `relay::coverage()` | `Vec<CoverageGap>` | `GET /relay/coverage` |
| `relay::exposure()` | `ExposureView` (trade-only, stale chains excluded) | `GET /relay/exposure` |
| `relay::liquidity()` | `liquidity::Exposure` | — |
| `relay::internal_balance(key)` / `relay::internal_events(key, limit)` | internal-ledger baseline / events (newest first) | — |
| `relay::claims()` / `relay::reservations()` | `Vec<Claim>` / `Vec<Reservation>` | — |
| `relay::wallets()` / `relay::assets()` | tracked wallets / assets with metadata | — |
| `relay::cursor(name)` | `Option<Cursor>` | — |

Key formats: holding `<chain_id>:<native|token>|<wallet>`, execution
`<chain_id>|<tx>`, order = Relay request id. Conventions: a malformed key is
`Err` (misconfigured strategy); an unknown key is `Ok(None)` — never a zero
balance. Amounts are exact `Amount`s; every checkpoint carries `at.number` and
`at.pinned`, so a strategy can apply its own staleness rule from
`balance(key)` even when `holding(key)` reports `None` for a stale chain.
Values cross the WASM boundary borsh-encoded; the encode happens under the
engine's state read lock, so prefer the keyed lookups over `summary()` /
`executions()` on hot paths. `strategies/test_strategy_relay` exercises every
function and `wasm-runtime`'s `wasm_strategy_relay_views` test pins the
values it must see.
# Relay tracking

> Local read-only production trial: [observer setup and coverage](relay-observer.md).

> Current source contract: [startup metadata and selectable Kafka/PostgreSQL orders](relay-kafka.md).

rengine can track a Relay solver deployment across EVM chains and Solana:
what the tracked wallets hold on chain, which transactions moved those
holdings, which Relay orders those transactions belong to, and whether the
independent chain observations agree. Everything reuses the existing engine
pipeline — readers emit `Action::Relay(RelayAction)` through `ChangesTx`,
`Engine::handle_actions` applies them to `State.relay` (`RelayState`), and
the resulting `RelayEvent`s are persisted to DuckDB (recovery) and
ClickHouse (analytics). There is no second engine, event framework or state
system.

A visual walkthrough with flowcharts is in [`relay-tracking-flow.md`](relay-tracking-flow.md).

### Recovery and coverage guarantees

* Replaying a movement or internal-event ID compares the accounting payload.
  A changed amount, asset, or other immutable field records `PayloadConflict`
  and keeps the original entry. An observation with conflicting movement
  payloads is rejected before any of its legs are applied.
* A changed EVM block hash, changed block number, or re-observation after a
  reorg replaces the entire old movement set. Absent principal legs stay
  absent on a failed canonical execution; its newly observed gas is retained.
* `CheckpointsInvalidated` and `MovementsInvalidated` are transactional
  recovery operations. DuckDB removes orphaned rows from the current
  projection and retains invalidated evidence in `relay_invalidated_evidence`.
  Replaying a replacement batch after an ambiguous commit is safe.
* The persistence worker retains failed batches and retries them in FIFO
  order with bounded exponential backoff. Later cursors cannot overtake a
  failed batch. `relay:persistence` reports `failed` until writes resume.
* A zero balance difference is `Reconciled` only when no *blocking* caveat
  remains. Blocking caveats are the ones that can change the movement sum:
  `MissingHistory` overlapping the window, `TraceUnavailable`,
  `UnsupportedAsset`, `MetadataConflict`, `AccountingError`,
  `PayloadConflict` (`gap_blocks_reconciliation`), a not-yet-final execution
  that contributes a movement to the holding, and undecoded evidence on an
  execution in the window when it concerns the holding's asset. Transient
  source failures (`RpcError`, `LateCommit`, `Other`), ledger-only gaps and
  recovery-store health are still listed in `caveats` but do not block:
  they are retried, and a single hiccup must not pin every holding to
  `Unverifiable` for the rest of its life. `LateCommit`/`RpcError`/`Other`
  gaps scoped to an execution are removed (`CoverageResolved`) once the chain
  evidence arrives. Missing-history intervals entirely at/before the opening
  do not block the later interval. Nonzero differences remain `Discrepancy`
  with their caveats. Pinning still identifies an observation's block; it
  is not a claim that the chain has finalized that checkpoint.
* A reconciliation is re-emitted (and persisted) only when its outcome
  changed; repeats of a known gap and unrelated executions cost no row. A
  *new* gap key recomputes holdings within its scope.
* Orders come from either the two existing Kafka topics or read-only PostgreSQL
  polling. Metadata loads from PostgreSQL once at startup. Both transports share
  order mapping, chain evidence and DuckDB recovery. See [source configuration
  and recovery](relay-kafka.md) for exact coverage limits and local test commands.

The fleet test deliberately disables tracing. It verifies exact numeric
balance agreement while asserting incomplete coverage, rather than using a
green reconciliation status as a substitute for complete evidence.

Source of truth for the code paths named below:

| concern | crate / module |
|---|---|
| identity, amounts, registry, state | `crates/types/src/relay/{asset,amount,registry,state}.rs` |
| `[relay]` config | `crates/config/src/relay.rs`, validated by `crates/relay/src/config.rs` |
| Relay Kafka | `crates/relay/src/kafka/{mod,decode,tx_refs}.rs`, `crates/relay/src/metadata.rs` |
| EVM evidence + pinned balance multicall | `crates/relay/src/chain/evm.rs` |
| Solana evidence + balances | `crates/solana/`, `crates/relay/src/chain/solana.rs` |
| orchestration, recovery | `crates/relay/src/tracker.rs`, `crates/relay/src/tracker/{orders,ledger}.rs`, `crates/relay/src/recovery.rs` |
| engine wiring | `crates/core/src/engine.rs` (`Engine::setup_relay`, `Action::Relay` arm, persist task) |
| persistence | `crates/db/src/duckdb/relay.rs`, `crates/types/src/db/relay.rs`, `crates/db/clickhouse_migrations/0033_relay_event.sql` … `0050_relay_invalidation.sql` |
| HTTP / MCP | `crates/api/src/relay.rs`, `relay_summary` in `crates/mcp/src/tools.rs` |

## 1. Identity and money rules

* An asset is **chain id + native/token address**, never a symbol
  (`AssetId`, text form `<chain_id>:native` / `<chain_id>:<address>`). EVM
  addresses are lowercase `0x` hex, Solana keys are base58 with case
  preserved (`Address::evm` / `Address::svm`). The Relay chain id for
  Solana is `792703809`.
* A transaction is located by its chain-native id (`TxId`: 32-byte hash on
  EVM, 64-byte signature on Solana). A Relay `request_id` is **never** a
  transaction locator.
* Raw integers stay raw at the RPC/CDC boundary (`RawUnits` / `RawDelta`:
  digit strings, `uint256`, lamports, `NUMERIC(78,0)::text`). They become
  token units only through `AssetRegistry::convert` / `convert_delta`,
  which produce an `Amount`: a `rust_decimal::Decimal` whose scale is
  exactly the asset's decimals (≤ 28). No floats, no default decimals, no
  `uiAmount`, no truncating or saturating helpers. Arithmetic is checked
  and refuses to mix scales; anything not exactly representable is an
  error that becomes a coverage gap, never a rounded number.
* Every public monetary value serializes as a fixed-scale decimal string
  (`"1.500000"` for 1.5 USDC). ClickHouse and DuckDB store the same text.

## 2. Data sources

### 2.1 Relay orders and token metadata

`KafkaSource` consumes only `processed_requests` and
`processed_request_entries`. `tracker/cdc.rs` maps these into order links and
queues chain evidence reads. Token metadata comes from one read-only PostgreSQL
snapshot of `currencies` and optional `swap_currencies` per startup.
Alternatively, `PostgresSource` polls the two order tables through the same
read-only database connection settings, without Kafka access. See
[relay-kafka.md](relay-kafka.md) for configuration, the fixed observation window,
restart behavior and coverage limits.

### 2.2 EVM chains

`EvmRelayReader` (`crates/relay/src/chain/evm.rs`) reuses the venue's
existing RPC provider (`[evm_readers.<venue>]`, the `[relay.chains.<venue>]`
key **must** equal the venue name):

* `fetch_execution`: `eth_getTransactionByHash` + `eth_getTransactionReceipt`
  → `Execution` (status from the receipt, fee = `gas_used × effective_gas_price`
  plus the OP-stack `l1Fee` when the raw receipt carries one, payer = sender,
  `fee_included_in_movements = false`, finality from head − block vs
  `finality_confirmations`). Movements for tracked wallets: ERC-20
  `Transfer` logs (`EvmLog{log_index}`, one per tracked side), top-level
  value (`EvmCallValue`, successful txs only), gas fee for a tracked sender
  (`EvmGasFee`, failed txs too — a failed tx has no value/log movements),
  internal native transfers from `debug_traceTransaction` callTracer
  (`EvmInternalCall{trace_path}`, e.g. `"0.2.1"`, reverted frames and zero
  values skipped).
* `discover_activity`: `eth_getLogs` on the `Transfer` topic with the
  wallet as `topics[1]` or `topics[2]` over block chunks; plus
  `trace_filter` for native transfers when the trace mode allows and the
  RPC supports it. Pages stop at `head − finality_confirmations`, so
  discovery deliberately lags by the finality distance (a reorg can no
  longer insert a tracked transaction into an already-scanned block). The
  cursor is the last scanned block and is persisted only once every
  transaction of the page has been fetched.
* Balance checkpoints ride the venue's per-block `aggregate3` batch:
  `RelayBalanceMulticall` (registered by the engine as native multicall
  reader `relay_balance`) asks `getEthBalance(wallet)` + `balanceOf(wallet)`
  for every tracked asset and turns each result into
  `BalanceObserved(BalanceCheckpoint{ at: ChainPoint{ number: trigger_block,
  pinned } })`. `pinned` is true only when `[evm_readers.<venue>]
  .pin_multicall_to_trigger_block = true` (the call is then executed against
  the trigger block). A failed sub-call or an unsupported asset is a gap,
  never a zero balance.

### 2.3 Solana

`SolanaRelayReader` (`crates/relay/src/chain/solana.rs`) on the
`crates/solana` JSON-RPC client:

* `observe_balances`: one `getMultipleAccounts` (`jsonParsed`) per batch of
  wallet system accounts + all discovered token accounts of tracked
  (owner, mint); the **returned** `context.slot` is the `ChainPoint`
  (`pinned = true`). Native SOL = system-account lamports only; a token
  holding = sum over all token accounts of (owner, mint)
  (`ObservationSource::SolanaTokenAccounts{accounts}`); wrapped SOL counts
  as the WSOL token only (its backing lamports are never added to SOL).
* `fetch_execution`: `getTransaction` → fee `meta.fee` (payer =
  `accountKeys[0]`, `fee_included_in_movements = true`), status from
  `meta.err`, block = slot; `SvmLamports{i}` / `SvmToken{i}` movements from
  pre/post diffs, with `RentReserve` / `RentRefund` / `Wrap` / `Unwrap`
  kinds where the counterpart is a created/closed token account or a WSOL
  sync/close. Token-2022 extensions are classified as supported or
  unsupported explicitly (unsupported ⇒ coverage caveat).
* `discover_activity`: paginated `getSignaturesForAddress` on the owner
  and, with `scan_token_accounts = true`, on each known token account
  (owner history alone misses token-account movements).

## 3. Conversion: the asset registry

`metadata::load_registry` builds `AssetRow`s from `currencies` (+
`swap_currencies` when `load_swap_currencies = true`), skipping chains that
are not configured, decoding `address` with the chain's VM
(`AssetRef::from_relay_bytes`, all-zero = native), and adds a
`MetadataSource::Config` row for a configured `native_decimals` /
`native_symbol`. `AssetRegistry::build` then:

* merges rows that agree on `decimals` (display fields from the highest
  priority source: config, `currencies`, `swap_currencies`);
* marks an asset **unsupported** when sources disagree on `decimals`
  (`UnsupportedReason::ConflictingMetadata`) or `decimals > 28`
  (`DecimalsOutOfRange`) — no fallback is picked;
* knows nothing about assets without a row (`UnknownAsset`).

The registry is immutable for the process lifetime (new metadata takes
effect on restart). Every unsupported asset the tracker meets is reported:
at boot for tracked checkpoint assets and metadata conflicts
(`CoverageGap(Asset(id), MetadataConflict | UnsupportedAsset)`), and per
row/movement when data arrives (`EvidenceGap::UnsupportedAsset` on the
execution, `CoverageGap(Asset(id), UnsupportedAsset)`, the amount is
skipped — never recorded as zero). A raw value that does not fit
`Decimal`'s 96-bit mantissa (a 78-digit `NUMERIC`) is reported as
`GapKind::AccountingError` with the row id and raw text.

## 4. State, dedup and reconciliation

`RelayState` (`crates/types/src/relay/state.rs`) owns:

* executions keyed by `chain_id|tx` — one transaction seen through several
  orders, wallets or scans is one execution; later evidence merges into it
  (roles, order refs, discovery sources, gaps; fresh chain data wins for
  block/status/finality);
* movements keyed by `chain_id|tx|source|wallet` — re-observing an execution
  never duplicates a movement, and a transfer between two tracked wallets is
  two movements (debit and credit) at the same position; a fee movement is rejected when the execution's
  net movement already contains the fee (`fee_included_in_movements`,
  Solana);
* the **opening** balance of a holding: the *pinned* checkpoint with the
  lowest block/slot (unpinned observations never anchor; a later-arriving
  lower-block pinned checkpoint re-anchors the holding). Movements at or
  before the opening are kept as evidence but flagged `pre_baseline` and
  never replayed; the flag is a pure function of the movement block and the
  opening, recomputed on re-anchoring, on restore and when an execution is
  re-observed in another block;
* orders (`OrderLink`, upserted — Relay rows are mutable), the internal
  ledger (events by `balance_events.id`, baselines, claims, reservations
  derived with `Certainty::Inferred`), coverage gaps keyed by scope + kind
  (occurrences counted), reconciliations, cursors.

Reconciliation per holding: `expected = opening + Σ covered movements`
(movements in `(opening_block, observed_block]`, not pre-baseline, not on a
reorged execution) and `difference = observed − expected`, preserved as-is.
Status is `Reconciled`, `Discrepancy`, or `Unverifiable(reason)` when the
latest observation is unpinned, when no pinned opening exists yet, when the
observation sits in a reorged range, or when the arithmetic failed (scale
mismatch, overflow ⇒ also an `AccountingError` gap). A zero difference also
remains `Unverifiable` while a *blocking* caveat exists (see "Recovery and
coverage guarantees"); transient ones are listed but do not block. Coverage
gaps on the holding, wallet, asset, execution, order or source are attached
as `caveats`. A finality change on an
execution (to or from `Reorged`) or a re-observation in another block
recomputes the reconciliations of the holdings it touches. `ReorgDetected`
also drops balance observations taken at or above the reorged block (they
were read on an orphaned block); the next pinned checkpoint re-anchors the
holding. Claim ingestion is disabled; payouts found through chain discovery
are ordinary movements without a claim association.

## 5. Persistence

Each `RelayEvent` returned by `RelayState::apply` is handed to a bounded
64-batch local persistence queue. One DuckDB transaction updates recovery
projections and appends the corresponding generic `relay_event` and typed rows
to the durable analytics outbox. History is recorded before recovery upserts
collapse versions, and source acknowledgements wait for the commit.

A separate Tokio task reads that outbox and exports immutable, retryable batches
to ClickHouse. The crank performs no ClickHouse calls. All other enabled engine
analytics, including metrics and calculated exposure snapshots, use the same
local-first path. See [analytics persistence](analytics-persistence.md) for
backpressure, restart and deduplication details.

ClickHouse typed tables (`crates/types/src/db/relay.rs`). Every table is
history: one row per emission stamped `recorded_at`, so mutable rows
(orders, claims, executions, coverage counters, reconciliations, cursors)
appear once per change and `argMax(col, recorded_at)` gives the live state.
Nothing is deleted; invalidations are rows of `relay_invalidation`.

| table | struct | one row per | key columns |
|---|---|---|---|
| `relay_liquidity` | `JournalRecord` | journal command | `sequence`, `action`, `operation_id`, `request_id`, `source_id`, `operation_kind` |
| `relay_liquidity_leg` | `liquidity::Leg` | leg of a recorded operation | `sequence`, `operation_id`, `leg_index`, `role`, `asset`, `chain_id`, raw `amount` |
| `relay_liquidity_target` | `liquidity::Target` | target in a snapshot | `asset`, `chain_id` (NULL = global), raw `amount`, `source`, `observed_at`, `expires_at` |
| `relay_asset` | `AssetMetaAction` | asset | `asset`, `chain_id`, `decimals`, `symbol`, `name` |
| `relay_wallet` | `TrackedWallet` | wallet | `chain_id`, `wallet`, `label` |
| `relay_checkpoint` | `BalanceCheckpoint` | balance observation | `chain_id`, `wallet`, `asset`, `block`, `balance`, `pinned`, `block_hash`, `observed_at`, `source` |
| `relay_execution` | `Execution` | execution emission | `chain_id`, `tx_id`, `block`, `status`, `finality`, `confirmations`, `fee_*`, `order_refs[]`, `roles[]`, `discovered_via[]`, `gaps[]` |
| `relay_movement` | `Movement` | movement | `chain_id`, `tx_id`, `position`, `wallet`, `asset`, `delta`, `kind`, `counterparty`, `block`, `pre_baseline` |
| `relay_order` | `OrderLink` | order emission | `request_id`, `status`, `origin/destination_chain_id`, `user`, `recipient`, `sponsor`, `legs`, `fail_reason`, `source_updated_at` |
| `relay_order_leg` | `OrderLeg` | leg of an emitted order | `request_id`, `leg_index`, `role`, `chain_id`, `tx_id`, `block`, `status`, `order_status` |
| `relay_internal_event` | `InternalEvent` | `balance_events` row | `event_id`, `chain_id`, `wallet`, `asset`, `delta`, `balance_after`, `context`, `request_id`, `semantics`, `certainty`, `created_at` |
| `relay_internal_baseline` | `InternalBalance` | `balances` snapshot | `chain_id`, `wallet`, `asset`, `amount`, `read_at` |
| `relay_claim` | `Claim` | claim emission | `claim_id`, `chain_id`, `wallet`, `recipient`, `asset`, `amount`, `tx_id`, `status`, `payout_execution` |
| `relay_coverage` | `CoverageGap` | gap emission | `gap_key`, `scope_kind`, `scope`, `kind`, `detail`, `first_seen`, `last_seen`, `occurrences` |
| `relay_reconciliation` | `Reconciliation` | reconciliation | `chain_id`, `wallet`, `asset`, `status`, `status_reason`, `opening_*`, `observed_*`, `covered_movements`, `expected`, `difference`, `caveats[]` |
| `relay_cursor` | `Cursor` | cursor emission | `name`, `value`, `updated_at` |
| `relay_invalidation` | `MovementsInvalidated` / `CheckpointsInvalidated` / `CoverageResolved` | invalidation | `kind`, `chain_id`, `tx_id`, `from_block`, `gap_key` |

Raw CDC cursors (`relay:kafka:row:*`) are recovery material only and reach
neither `relay_event` nor `relay_cursor`.
`RELAY_CLICKHOUSE_TESTS=1 cargo test -p rengine-db --test relay_tables_clickhouse`
round-trips one of every struct through a ClickHouse container.

DuckDB recovery tables (`crates/db/src/duckdb/relay.rs`; typed key columns
+ `payload_json` with the exact `serde_json` encoding of the event; amounts
as `VARCHAR`, never `DECIMAL(28,18)`):

| table | primary key | mutable |
|---|---|---|
| `relay_asset` | `asset` | yes |
| `relay_wallet` | `chain_id, wallet` | yes |
| `relay_checkpoint` | `chain_id, wallet, asset, block` | no |
| `relay_execution` | `chain_id, tx_id` | yes (roles, finality, gaps) |
| `relay_movement` | `chain_id, tx_id, position, wallet` | `pre_baseline` only |
| `relay_order` | `request_id` | yes |
| `relay_internal_event` | `event_id` (`balance_events.id`) | no |
| `relay_internal_baseline` | `chain_id, wallet, asset` | yes |
| `relay_claim` | `claim_id` | yes |
| `relay_coverage` | `gap_key` (scope + kind) | yes (occurrences) |
| `relay_reconciliation` | `chain_id, wallet, asset` | yes |
| `relay_cursor` | `name` | yes |

Upserts are `INSERT … ON CONFLICT DO UPDATE` in one transaction per batch;
replaying a batch is a no-op. `load_relay_events` returns rows in the order
`RelayState::restore_event` needs (assets, wallets, checkpoints by block,
executions, movements, orders, internal events by id, baselines, claims,
coverage, reconciliations, cursors).

## 6. Recovery

DuckDB restores the ledger, cached CDC rows and exact next Kafka offset per
partition. Bootstrap consumes the backlog before building metadata. Runtime
consumption waits for the local transaction receipt before advancing. Restored
order legs without final evidence are requeued for chain verification.
PostgreSQL mode restores its fixed observation window and rereads current rows;
use a separate DuckDB file for each mode. See [relay-kafka.md](relay-kafka.md).

Chain activity cursors retain their existing overlap: EVM discovery rewinds 256
blocks; Solana signatures pass through unchanged. Activity pages only advance
their cursor after their queued transactions are fetched or explicitly reported
as exhausted. The exposure-reset boundary is recovered separately and remains
unchanged by source replay.

## 7. Tracker tasks

`RelayTracker::start` spawns one tokio task per concern
(`crates/relay/src/tracker.rs`). Kafka rows are event-driven; chain RPC failures
become coverage gaps and are retried on their next interval. Kafka failure
handling is described in [relay-kafka.md](relay-kafka.md). The state is only read (short `state.read()`, never across an
`await`); all mutations go through `changes_tx`:

* **Orders (Kafka or PostgreSQL)**: consume `processed_requests` and independently arriving
  `processed_request_entries`, emit `OrderUpserted` with legs on
  tracked chains — `inTxs` ⇒ `Deposit` (or `Execute` when the entry says
  so), `outTxs` ⇒ `Fill` / `Refund` (refund leg metadata, or last out tx of
  a `failure|fallback` row), `status: "failure"` and `failedTxHash` ⇒
  `FailedAttempt`, `solverRefundTxHash` ⇒ `Refund` on `refundChainId`;
  hashes parsed per VM (`TxId::parse`), unparseable ⇒ leg skipped +
  `CoverageGap(Order(request_id), Other)`. Then every leg whose execution
  is not `Final` in state is fetched through the chain reader and emitted
  as `ExecutionObserved` (`DiscoverySource::RelayOrder`, roles + order refs
  merged). A leg the chain does not know yet stays in a retry set with a
  `CoverageGap(Execution(id), LateCommit)`; after 120 attempts it is
  dropped with a final `Other` gap.
* **Solana balances** (`balance_poll_interval`, per SVM chain):
  `observe_balances` ⇒ `BalanceObserved`.
* **activity** (`activity_poll_interval`, per chain): `discover_activity`
  per tracked wallet, each new tx fetched (`LogScan` on EVM,
  `WalletHistory` on Solana); the reader's `gaps` / `complete = false` are
  forwarded.
* **finality** (`activity_poll_interval`): executions that are not `Final`
  are re-fetched; a different block ⇒ `ReorgDetected{from_block}` then the
  fresh evidence; a vanished receipt ⇒ `ReorgDetected` +
  `CoverageGap(Execution(id), ReorgDetected)`.

At boot the tracker emits `RegisterAssets` (registry contents),
`RegisterWallets` (configured wallets, label = venue) and the gaps already
known from configuration/metadata (conflicting or out-of-range metadata,
tracked assets without metadata, chains without a reader).

## 8. What is and is not covered

Reported explicitly as `CoverageGap` / `EvidenceGap`, never guessed:

| limit | signal |
|---|---|
| Internal native transfers on EVM need `debug_traceTransaction` / `trace_transaction` (`trace_internal_transfers = auto|debug_trace|trace_filter`); with `off`, or an endpoint that does not offer the method (JSON-RPC `-32601` / "method … not found", remembered for the process), they are invisible | `EvidenceGap::TraceUnavailable` on the execution, `CoverageGap(Wallet, TraceUnavailable)` once per chain |
| A trace call that fails for one transaction only (node without historical state, rate limit, …) | `EvidenceGap::TraceUnavailable` + `CoverageGap(Execution(id), TraceUnavailable)`; the next execution tries again |
| `inTxs` / `outTxs` elements Relay wrote without a decodable `chainId` / hash | `CoverageGap(Order(request_id), Other)` per element; the leg is skipped |
| Native inflows/outflows discovery on EVM needs `trace_filter`; without it only ERC-20 `Transfer` logs are scanned | `GapKind::MissingHistory` ("native transfers without traces") |
| Non-standard tokens (balance changes without a `Transfer` log, rebasing tokens) cannot be seen as movements — they surface as reconciliation discrepancies | `ReconciliationStatus::Discrepancy` |
| RPC log limits (`"limit"` / `"too many"` errors) truncate a scan | `ActivityPage.complete = false` + `MissingHistory` |
| Unpinned balance reads (`pin_multicall_to_trigger_block = false`, unpinned `eth_call` fallback, Solana context slot mismatch) never anchor a reconciliation | `GapKind::Unpinned`, `ReconciliationStatus::Unverifiable` |
| Closed Solana token accounts whose history cannot be listed | `GapKind::ClosedAccountUnrecoverable` |
| Solana owner history alone misses token-account movements (`scan_token_accounts = false`) | `CoverageGap(Wallet, Other)` on every page, `complete = false` |
| A Solana token account created between the token-account listing and the `getMultipleAccounts` snapshot | the affected token checkpoint is `pinned = false` + `Unpinned` gap (the listing is repeated after the snapshot and compared) |
| Token-2022 `transferHook`, `confidentialTransferAccount`, `permanentDelegate` accounts; `transferFeeAmount` withheld ≠ spendable | reader caveats / `EvidenceGap::UnsupportedProtocol` |
| Assets without metadata, with conflicting decimals or `decimals > 28` | `UnsupportedAsset` / `MetadataConflict`; amounts skipped, never zero |
| Reservation releases that exist only in Redis | `ReservationLifecycle::OpenOrRedisOnly` (lifecycle always `Certainty::Inferred`) |
| `app_fee_claims` rows are best effort and EVM-only | claims may be missing; SVM rows reported as `Other` |
| A transaction referenced by an order/claim the chain does not know (yet) | `LateCommit`, retried, dropped after 120 attempts with an `Other` gap |
| `balance_events` / order late commits behind the normal cursor | recovered by the bounded history sweep (last 100 000 ids / last 24 h), one page per tick; older late commits are not |
| Activity discovery starts at the wallet's opening checkpoint block (or the head) on first boot; earlier history is not scanned | `MissingHistory{from: 0, to: start}` on the wallet |
| Failure metadata deleted by Relay after success | failed attempts are only known when they are still in `outTxs[]` with `status: "failure"` or were seen before the deletion |
| A reorg marks every execution at or above the block as `Reorged`; they are re-verified by the finality task and by order legs | `GapKind::ReorgDetected` |

## 9. Operating

### Configuration

Copy the `[relay]` section of `config/relay_example.toml`; the loader
resolves `$VAR` values from the environment. Key points:

* `[relay.kafka]`: broker addresses, topic prefix, group ID and optional
  SASL/TLS properties. Only the two existing request topics are subscribed.
* `[relay.postgres]`: alternative to Kafka, polls existing order tables. Configure
  exactly one source; defaults to 5-second polls and a 10-minute initial window.
* `[relay.metadata]`: PostgreSQL connection for startup metadata and, when
  selected, order polling.
* `[relay.chains.<venue>]` for EVM must match an `[evm_readers.<venue>]`
  entry; set `pin_multicall_to_trigger_block = true` on that reader or
  every checkpoint is `Unpinned`. `every_x_block` sets the checkpoint
  cadence; `trace_internal_transfers` (`auto|off|debug_trace|trace_filter`)
  the tracing mode; `finality_confirmations` the block distance after which
  an execution is `Final`.
* Solana chains need `rpc_url` (with `getSignaturesForAddress` history),
  `commitment`, and `native_decimals = 9` unless Relay `currencies` carries
  the native sentinel row (when both exist they must agree).
* `activity_page_size` and the RPC poll intervals tune chain load.
  PostgreSQL `poll_interval`, `page_size` and `max_orders` bound database work.

Relay tracking is optional: without `[relay]` nothing is spawned. When it is
configured, setup is mandatory. Invalid configuration, a failed recovery load
(including a corrupt exposure-reset cursor), an unreachable order source or missing metadata, or
missing/mismatched required readers fail engine startup and stop started tasks.
Recovery errors never silently establish a new opening balance.

### Trade exposure, manual zero and TTL

`GET /relay/exposure` sums successful, non-orphaned Relay trade movements:
deposits minus fills/refunds, per holding and per chain/address asset. It counts
an execution once even when several orders link to it. Opening balances,
unlinked treasury transfers, claim payouts, gas, rent and wrapping movements
are excluded. Embedded Solana gas is added back once. This is trade exposure,
not wallet inventory or mark-to-market risk. It includes observed provisional
trades; existing execution/reconciliation finality semantics are unchanged.

`POST /relay/exposure/reset` zeroes that ledger by persisting an inclusive
block boundary for every configured chain. It returns `at` and
`through_blocks` only after the reset is durable. Subsequent exposure counts
executions strictly after those boundaries; delayed older trades stay excluded.
The boundary is the greatest observed checkpoint/execution block per chain,
not a claim to have fetched a new head at the instant the request arrived.
A reset requires fresh balances on every chain. Existing trades, balances,
reconciliation openings and recovery evidence are retained. The latest reset
and an audit cursor for each reset are persisted in DuckDB.

Each chain now requires `block_time = "..."` (duration; milliseconds supported).
Set this to the chain's expected block/slot interval: there is no guessed
chain-ID default. TTL is exactly three times that interval; at the boundary,
the data is expired. EVM checkpoints default to every block; only cadences of
one or two blocks are accepted. Solana's balance poll cadence defaults to one
second and must be shorter than its TTL (the poller has a one-second minimum).

A missing, unpinned or expired configured holding excludes its entire chain
from public holdings, reconciliation views and exposure totals. Summary and
exposure responses include `stale_chains` and `complete`; partial sums must not
be interpreted as complete totals. Exposure also provides `expires_at` for
client caches. Re-reading the same block does not renew the TTL. A new block
with fresh observations restores the chain automatically. Raw state retains
current evidence for recovery; TTL itself never deletes evidence. The separate
[recovery compactor](relay-recovery-compaction.md) archives old finalized history
in ClickHouse and retains exact aggregate carries in DuckDB.

The live fleet uses the same trade ledger, maps assets to fixture currency IDs,
and applies the same reset boundaries to its expected comparison. The UI has
a **Zero exposure ledger** button independent of the full fleet reset. Live
anvils produce one-second blocks even while replay is paused. Cached exposure
is removed at its expiry and never replaced by fixture-mode totals.

### End-to-end fleet test

`crates/integration-tests/tests/relay_fleet_e2e` is rengine's own Relay
fleet: two fresh anvil chains (31337 / 31338) with our own token pair (RLA 18
decimals, RLB 6 decimals) at deterministic addresses, one Kafka CDC fixture stream (the Solver
schema subset plus the `currencies` rows), a solver simulator that performs
real transactions and writes the rows the Relay solver writes
(`processed_requests`, `processed_request_entries`, `balance_events`,
`balances`, `app_fee_claims`), and the real engine with `[relay]` enabled.
It asserts, exactly: openings equal chain balances; every scripted transaction
is one execution with the right roles (a fill shared by two orders counts
once); movements are exact including both sides of a transfer between two
tracked wallets and the gas of a failed transaction; `opening + Σ movements ==
observed` for all 12 holdings (coverage remains incomplete with tracing disabled); an unobservable balance change becomes a
`Discrepancy` of exactly that amount; the reservation is released, the fee
credit present, the claim linked to its real payout; a restart changes
nothing that is counted; a reverted fill is excluded after a reorg.

A second test in the same binary, `relay_fleet_replay_real_trades`, replays
ten minutes of real Relay trades on a fleet of the **real chains**: one anvil
per chain id in the capture (37), the solver-side tokens installed at their
real addresses, the real `currencies` rows
(`crates/integration-tests/fixtures/relay_trades_last_10m.jsonl`, captured
read-only from the Solver's production `processed_requests` and
`accumulation_buckets_events` by `scripts/relay_capture_trades.sh`). Each leg
is performed at the amount accumulation booked for it (else the realized
on-chain amount, else the quote): deposits, fills, refunds of
`failure|fallback` rows, reverting attempts. Every replayed transaction must
become one execution with the role its trade implies, linked to its request
id, with the exact solver deltas; per holding the net movement must equal the
plan's totals; the balance sheet must close for every holding; and every
accumulation hedge leg must equal the performed amount, so the solver's
exposure per currency id computed from the fleet equals accumulation's. The
test prints the exposure per currency, the pairs, the fee report (relayer
fee identity, `feesV2` components, app fees vs `internal_hedge`, fleet vs real
gas) and the per-holding totals. `RELAY_FLEET_CHAINS=<ids>` and
`RELAY_FLEET_TRADE_LIMIT=<n>` restrict a run.

```bash
# needs anvil (~/.foundry/bin or FOUNDRY_BIN), docker (docker.redpanda.com/redpandadata/redpanda:v26.2.2 or
# RELAY_TEST_KAFKA_IMAGE=<repo>:<tag>) and, on this machine, libduckdb:
export DUCKDB_LIB_DIR=~/.local/duckdb/1.4.4 DUCKDB_INCLUDE_DIR=$DUCKDB_LIB_DIR \
       DYLD_LIBRARY_PATH=$DUCKDB_LIB_DIR DYLD_FALLBACK_LIBRARY_PATH=$DUCKDB_LIB_DIR
cargo test -p integration-tests --test relay_fleet_e2e -- --ignored --nocapture
```

Runtime is about 30 s for the scripted test and about 95 s for the replay on
all 37 chains (about 10 s with `RELAY_FLEET_CHAINS=4663,5042`); run them one
at a time with `--test-threads=1`, each boots its own anvils and Kafka. No Solana leg yet (no local validator in the fleet).
Diagrams of exactly what the test covers: [`relay-fleet-e2e.md`](relay-fleet-e2e.md).

### Live fleet service and UI

Use `RELAY_FLEET_SOURCE=postgres` to run without a Kafka broker; the default is
`kafka`. Full commands for both modes and the dashboard are in
[the source guide](relay-kafka.md#local-validation).

`cargo run -p relay-fleet` (`crates/relay-fleet`, the same harness and replay
the e2e tests use, as a library) boots one anvil per chain of the capture,
PostgreSQL with captured currencies and simulated orders, optional Kafka CDC, and the real engine with
`[relay]`, then serves on `127.0.0.1:5184` (`RELAY_FLEET_PORT`):

* the production HTTP API, built with `rengine_api::build_router` from the
  same `AppState` `bin/trader` constructs: `/relay/summary`,
  `/relay/holdings`, `/relay/executions`, `/relay/orders/{id}`,
  `/relay/reconciliation`, ...;
* `/fleet/*` control routes: `GET /fleet/status`, `GET /fleet/trades`,
  `POST /fleet/step?count=1` (perform the next trades on the anvils, which
  mine one-second blocks, write the Relay rows, mine the
  confirmation blocks, wait until the engine holds their executions as final,
  return the executions and movements the engine derived),
  `POST /fleet/step_to?index=n`, `POST /fleet/reset` (tear everything down,
  engine, anvils and containers, and boot again from scratch; the port is
  unavailable for a few seconds), `GET /fleet/exposure` (trade movements since the manual reset
  per solver holding from the engine state, grouped by Relay currency id and
  per chain, next to what the performed trades imply and the gas they burnt).

The service also starts a `ClickHouse` container (`clickhouse/clickhouse-server:25.8-alpine`,
`RELAY_FLEET_CLICKHOUSE=0` to skip) and configures the engine's analytic
offload to it. Relay events commit locally first, then the background exporter
attempts delivery to `relay_event` every 2 s, as in production. `GET /fleet/clickhouse` returns the connection info, rows
per event kind and the solver's movement sums per asset recomputed exactly
from the text amounts; `GET /fleet/clickhouse/query?sql=SELECT ...` is a
read-only passthrough (`FORMAT PrettyCompact` / `JSONEachRow`). Executions
appear once per emission (provisional, then final), so count distinct
`tx_id` for "how many transactions".

Stop the service with Ctrl-C or SIGTERM so it drops its anvils and containers;
a SIGKILL leaves the `docker.redpanda.com/redpandadata/redpanda:v26.2.2` / `clickhouse-server` containers
running (`docker ps --filter label=org.testcontainers=true` finds them).
`RELAY_FLEET_CHAINS` / `RELAY_FLEET_TRADE_LIMIT` restrict the fleet as in the
test. The viewer in `ui/relay-exposure` (Bun + React, `bun run dev`) detects
the service and switches to live mode: Next performs a trade through
`/fleet/step` and the exposure shown is the engine's, with the fixture's
expectation beside it; without the service it folds the fixture client-side.

### HTTP API (read-only, exact decimal strings)

| route | content |
|---|---|
| `GET /relay/summary` | `RelayState::summary()`: counts, per-holding opening/latest/reconciliation, cursors |
| `GET /relay/holdings?chain_id=&wallet=` | holdings filtered by chain / wallet |
| `GET /relay/executions?chain_id=&wallet=&limit=` | executions (newest block first, default 100, max 1000) with their movements; `wallet` matches movements or the fee payer |
| `GET /relay/orders/{request_id}` | the order link, the executions its legs point at, and legs without chain evidence (404 for an unknown id) |
| `GET /relay/coverage` | every coverage gap (scope, kind, detail, first/last seen, occurrences) |
| `GET /relay/reconciliation?status=` | reconciliations, optionally `reconciled|discrepancy|unverifiable` |

### MCP

`relay_summary` (read-only) returns the same JSON as `GET /relay/summary`.

### Inspecting a discrepancy

1. `GET /relay/reconciliation?status=discrepancy` — note `key`,
   `opening.at.number`, `observed.at.number`, `difference`, `caveats`.
2. `GET /relay/coverage` — gaps on that holding / wallet / asset explain
   what could not be seen (traces, history, unsupported assets, unpinned
   reads).
3. `GET /relay/executions?chain_id=&wallet=` — movements in
   `(opening_block, observed_block]`; compare with the wallet's history on
   an explorer for that range; a missing movement is a coverage limit
   (non-standard token, untraced internal transfer, closed account), a
   present-but-wrong one is a reader bug.
4. `GET /relay/orders/{request_id}` — for order-linked executions, which
   legs have chain evidence and which are still `LateCommit`.
5. DuckDB: `SELECT * FROM relay_movement WHERE wallet = ? AND asset = ? AND
   block > ? AND block <= ? ORDER BY block` (exact `delta` text), and
   `relay_coverage` / `relay_cursor` for the persisted view. ClickHouse:
   `SELECT recorded_at, block, delta, kind, tx_id FROM relay_movement WHERE
   wallet = ? AND asset = ? AND block > ? AND block <= ? ORDER BY block`
   (same typed columns as DuckDB, as history), `relay_checkpoint` and
   `relay_reconciliation` likewise, or `relay_event` for everything about a
   holding in one stream.

Discrepancies are never written away: the opening balance is not moved and
`difference` stays as observed until new evidence for the range arrives.
