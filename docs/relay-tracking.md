# Relay tracking

rengine can track a Relay solver deployment across EVM chains and Solana:
what the tracked wallets hold on chain, which transactions moved those
holdings, which Relay orders those transactions belong to, what the
Relay-internal ledger (fees, reservations, claims) says, and whether the
independent observations agree. Everything reuses the existing engine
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
  *new* gap key recomputes every holding once.
* Normal order/event polling is supplemented by a bounded history sweep:
  one page per poll tick over the last 24 h of `processed_requests`
  (`ORDER_SWEEP_LOOKBACK`) and the last 100 000 `balance_events` ids
  (`BALANCE_EVENT_SWEEP_LOOKBACK`) behind the normal cursor, restarting when
  it reaches the cursor. Late commits inside that window are found without
  regressing the cursor; older ones are not (raise the constants if Relay
  ever commits later than that). Sweep rows never re-fetch chain evidence
  the state already holds. Sweeps restart after a process restart. Claims
  are reread in full each tick (`relay:claims` is informational). This gives
  eventual catch-up, not a transactionally consistent SQL snapshot; older
  timestamps cannot overwrite newer order/claim projections.

The fleet test deliberately disables tracing. It verifies exact numeric
balance agreement while asserting incomplete coverage, rather than using a
green reconciliation status as a substitute for complete evidence.

Source of truth for the code paths named below:

| concern | crate / module |
|---|---|
| identity, amounts, registry, state | `crates/types/src/relay/{asset,amount,registry,state}.rs` |
| `[relay]` config | `crates/config/src/relay.rs`, validated by `crates/relay/src/config.rs` |
| Relay SQL | `crates/relay/src/sql/{mod,queries,decode}.rs`, `crates/relay/src/metadata.rs` |
| EVM evidence + pinned balance multicall | `crates/relay/src/chain/evm.rs` |
| Solana evidence + balances | `crates/solana/`, `crates/relay/src/chain/solana.rs` |
| orchestration, recovery | `crates/relay/src/tracker.rs`, `crates/relay/src/tracker/{orders,ledger}.rs`, `crates/relay/src/recovery.rs` |
| engine wiring | `crates/core/src/engine.rs` (`Engine::setup_relay`, `Action::Relay` arm, persist task) |
| persistence | `crates/db/src/duckdb/relay.rs`, `crates/db/clickhouse_migrations/0033_relay_event.sql` |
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
* Raw integers stay raw at the RPC/SQL boundary (`RawUnits` / `RawDelta`:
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

### 2.1 Relay PostgreSQL (read-only)

`PostgresRelaySource` (`crates/relay/src/sql/mod.rs`) opens one
`tokio-postgres` connection (libpq-style URLs are normalised first:
`sslmode=verify-ca|verify-full` → `require` with hostname verification,
`sslrootcert=<pem>` added to the trust store, libpq-only keys dropped with a
warning; a 10 s default `connect_timeout`; TLS per `sslmode`, `SET
default_transaction_read_only = on`, one reconnect + retry on a broken
connection). Every statement is a fixed, parameterized projection in
`crates/relay/src/sql/queries.rs`; `NUMERIC` is always read as `::text`.
The statements, verbatim:

Metadata (`currencies`; `swap_currencies` has the same projection and the
same `_FOR_CHAINS` variant with `WHERE chain_id = ANY($1::bigint[])`):

```sql
SELECT chain_id, address, symbol, name, decimals
FROM currencies
ORDER BY chain_id, address
```

Orders — keyset page over `(updated_at, request_id)` for the tracked
chains (`$1` cursor `updated_at`, `$2` cursor `request_id`, `$3` chain ids,
`$4` page size). `inTxs` / `outTxs` are projected in Rust to
`{chainId, hash, status, fee, metadata.refundLeg}`; whole blobs are never
fetched:

```sql
SELECT request_id,
       status::text,
       origin_chain_id,
       destination_chain_id,
       request_data->'data'->>'user',
       request_data->'data'->>'recipient',
       request_data->>'sponsor',
       fill_data->>'failReason',
       COALESCE(fill_data->'inTxs', '[]'::jsonb),
       COALESCE(fill_data->'outTxs', '[]'::jsonb),
       fill_data->>'failedTxHash',
       CASE WHEN fill_data->>'failedTxBlockNumber' ~ '^[0-9]{1,18}$'
            THEN (fill_data->>'failedTxBlockNumber')::bigint END,
       CASE WHEN fill_data->>'refundChainId' ~ '^[0-9]{1,18}$'
            THEN (fill_data->>'refundChainId')::bigint END,
       fill_data->'manualRefundReview'->>'solverRefundTxHash',
       created_at,
       updated_at
FROM processed_requests
WHERE (updated_at, request_id) > ($1::timestamptz, $2::text)
  AND (origin_chain_id = ANY($3::bigint[]) OR destination_chain_id = ANY($3::bigint[]))
ORDER BY updated_at, request_id
LIMIT $4::bigint
```

Relay indexes `processed_requests` on `created_at` and
`(origin|destination_chain_id, created_at)` but **not** on `updated_at`,
so this scan is a filtered sort server-side; keep `sql_page_size` and the
poll interval reasonable.

Indexed legs (`kind` is `deposit|fill|execute`; there is no `refund` kind):

```sql
SELECT request_id, kind::text, chain_id, transaction_id, block, wallet, updated_at
FROM processed_request_entries
WHERE request_id = ANY($1::text[])
ORDER BY request_id, updated_at, transaction_id
```

Internal ledger of the configured `internal_accounts` (`$2` is the wallets
as raw `bytea[]`):

```sql
SELECT id, chain_id, wallet, currency, delta::text, balance_after::text, context,
       request_id, context_data->>'requestId', context_data, created_at
FROM balance_events
WHERE id > $1::bigint AND wallet = ANY($2::bytea[])
ORDER BY id
LIMIT $3::bigint
```

```sql
SELECT chain_id, wallet, currency, amount::text, updated_at
FROM balances
WHERE wallet = ANY($1::bytea[])
ORDER BY chain_id, wallet, currency
```

```sql
SELECT claim_id, wallet, recipient, chain_id, currency, amount::text, tx_hash, status,
       created_at, updated_at
FROM app_fee_claims
WHERE wallet = ANY($1::text[])
  AND ($2::timestamptz IS NULL OR updated_at > $2::timestamptz)
ORDER BY updated_at, claim_id
```

Facts about the Relay schema the tracker relies on (verified against the
Solver migrations/models):

* Addresses are raw bytes (`BYTEA`, 20 bytes EVM / 32 bytes SVM, all-zero =
  native sentinel) in `currencies`, `swap_currencies`, `balances`,
  `balance_events`; **lowercased text** in `app_fee_claims` (an EVM-only
  assumption at the source); mixed raw text in `processed_request_entries`
  and in `fill_data` hashes (`0x…` EVM, base58 SVM, bare hex on bvm) —
  always disambiguated by the sibling `chainId`.
* Refunds are the `outTxs` of rows in status `failure` / `fallback`
  (canonical rule: the last out tx) or carry
  `metadata.refundLeg = "solver-to-depositor"`. There is no refund table.
* `failedTxHash` and friends are **deleted** once a request reaches
  `success`; failed attempts then survive only as `outTxs[]` entries with
  `status: "failure"`.
* `balance_events.context` labels (`set-pending-amount`,
  `unset-pending-amount`, `pay-fees`, `claim`,
  `execute-transaction-request`, `fast-fill-*`, `balance-topup`, …) do not
  prove semantics; `set/unset-pending-amount` rows keep the request id only
  in `context_data->>'requestId'` (the column is `NULL`); one reservation
  spans N rows across chain/currency; some reservation lifecycle evidence
  exists only in Redis, which is not read.
* `app_fee_claims` rows are best effort (`pending → confirmed`, `tx_hash`
  set on payout) and may be missing.
* `solver_transactions*` are Solver caches, not independent evidence; they
  are not read.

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
holding. Claims are linked to their payout execution from either side: when
the claim row arrives first, the later `ExecutionObserved` for its `tx`
sets `payout_execution` and the `ClaimPayout` role.

## 5. Persistence

Each `RelayEvent` returned by `RelayState::apply` becomes:

* a ClickHouse `relay_event` row (`Record::RelayEvent(RelayEventDb)`,
  append-only analytics; `amount` is exact decimal text, the full event is
  in `payload_json`; migration `0033_relay_event.sql`);
* a DuckDB upsert through **one** dedicated persist task fed by an
  unbounded channel from the crank (`Engine::persist_relay_events`), so
  writes keep action order and never block the crank.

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

## 6. Recovery: cursors, overlap, dedup

At boot (`Engine::setup_relay`) every persisted event is replayed into
`state.relay` before the source and readers are built. Cursors are hints,
never proof of completeness: each poller rewinds by an explicit overlap and
relies on dedup (`crates/relay/src/recovery.rs`, unit-tested pure functions):

| cursor | value | first boot | restart |
|---|---|---|---|
| `relay:orders` | `<rfc3339 ns updated_at>\|<request_id>` | `now − order_lookback`, empty request id | `updated_at − recovery_overlap`, empty request id (re-reads every row at that instant) |
| `relay:balance_events` | last `balance_events.id` | `0` (whole ledger of the internal accounts) | `id − 1000` rows (`BALANCE_EVENT_ID_OVERLAP`; ids do not map to time) |
| `relay:claims` | rfc3339 of the newest `updated_at` read | all claims | `updated_at − recovery_overlap` |
| `relay:activity:<chain_id>:<wallet>` | reader cursor, persisted only once every transaction of the discovered page has been fetched (a restart during a backlog re-discovers from the persisted cursor) | opening checkpoint block (else head) + a `MissingHistory{0..from}` gap | EVM: block − 256 (`ACTIVITY_OVERLAP_BLOCKS`); Solana: signature passed through (cannot be rewound) |

An unparseable persisted cursor is treated as a first boot **and** reported
as `CoverageGap(Source("relay_sql"), Other)`. Order and ledger cursors are
set after each processed page; the legs and claim payouts of a page are
fetched afterwards, so at boot the pollers re-queue every restored order
leg without final chain evidence and every claim whose payout is not linked
yet. A crash between a cursor write and those fetches is therefore covered
by the re-queue plus the overlap on the next start (a gap longer than
`recovery_overlap` is not — raise the overlap if the process can be down
that long).

## 7. Tracker tasks

`RelayTracker::start` spawns one tokio task per concern
(`crates/relay/src/tracker.rs`); errors become
`CoverageGap(Source(..), RpcError)` and the tick is retried on the next
interval; state is only read (short `state.read()`, never across an
`await`); all mutations go through `changes_tx`:

* **orders** (`order_poll_interval`): page `processed_requests`, fetch the
  page's `processed_request_entries`, emit `OrderUpserted` with legs on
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
* **ledger** (`fee_poll_interval`, only with `internal_accounts`):
  `balance_events` → `InternalEvents` (request id from the column else
  `context_data`, `RequestIdSource`; semantics from `context` with
  `Certainty::Inferred`: `set-pending-amount` ⇒ Reservation,
  `unset/reset-pending-amount` ⇒ Release, `pay-fees` ⇒ FeeCredit, `claim`
  ⇒ Claim, `execute-transaction-request` ⇒ SponsorDebit, the accounting
  contexts ⇒ Adjustment, anything else ⇒ Unknown); `balances` →
  `InternalBaselines`; `app_fee_claims` → `ClaimsUpserted` (lowercased EVM
  text decoded with `Address::evm`; a claim on an SVM chain cannot be
  decoded and is reported) and the payout tx is fetched
  (`DiscoverySource::RelayClaim`, role `ClaimPayout`).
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

* `database_url`: a **read-only** Relay Postgres role is sufficient (the
  session is forced read-only anyway).
* `[relay.chains.<venue>]` for EVM must match an `[evm_readers.<venue>]`
  entry; set `pin_multicall_to_trigger_block = true` on that reader or
  every checkpoint is `Unpinned`. `every_x_block` sets the checkpoint
  cadence; `trace_internal_transfers` (`auto|off|debug_trace|trace_filter`)
  the tracing mode; `finality_confirmations` the block distance after which
  an execution is `Final`.
* Solana chains need `rpc_url` (with `getSignaturesForAddress` history),
  `commitment`, and `native_decimals = 9` unless Relay `currencies` carries
  the native sentinel row (when both exist they must agree).
* `internal_accounts` enables the internal ledger poller (fees,
  reservations, claims) for those wallets.
* `order_lookback` (first boot), `recovery_overlap` (restart),
  `sql_page_size` and the four poll intervals tune load.

Relay tracking is optional: without `[relay]` nothing is spawned. When it is
configured, setup is mandatory. Invalid configuration, a failed recovery load
(including a corrupt exposure-reset cursor), unreachable database/metadata, or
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
all observations and trades for audit/recovery; TTL never deletes the ledger.

The live fleet uses the same trade ledger, maps assets to fixture currency IDs,
and applies the same reset boundaries to its expected comparison. The UI has
a **Zero exposure ledger** button independent of the full fleet reset. Live
anvils produce one-second blocks even while replay is paused. Cached exposure
is removed at its expiry and never replaced by fixture-mode totals.

### End-to-end fleet test

`crates/integration-tests/tests/relay_fleet_e2e` is rengine's own Relay
fleet: two fresh anvil chains (31337 / 31338) with our own token pair (RLA 18
decimals, RLB 6 decimals) at deterministic addresses, one Postgres snapshot
(`crates/integration-tests/fixtures/relay_fleet_snapshot.sql`: the Solver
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
# needs anvil (~/.foundry/bin or FOUNDRY_BIN), docker (postgres:16-alpine or
# RELAY_TEST_PG_IMAGE=<repo>:<tag>) and, on this machine, libduckdb:
export DUCKDB_LIB_DIR=~/.local/duckdb/1.4.4 DUCKDB_INCLUDE_DIR=$DUCKDB_LIB_DIR \
       DYLD_LIBRARY_PATH=$DUCKDB_LIB_DIR DYLD_FALLBACK_LIBRARY_PATH=$DUCKDB_LIB_DIR
cargo test -p integration-tests --test relay_fleet_e2e -- --ignored --nocapture
```

Runtime is about 30 s for the scripted test and about 95 s for the replay on
all 37 chains (about 10 s with `RELAY_FLEET_CHAINS=4663,5042`); run them one
at a time with `--test-threads=1`, each boots its own anvils and Postgres. No Solana leg yet (no local validator in the fleet).
Diagrams of exactly what the test covers: [`relay-fleet-e2e.md`](relay-fleet-e2e.md).

### Live fleet service and UI

`cargo run -p relay-fleet` (`crates/relay-fleet`, the same harness and replay
the e2e tests use, as a library) boots one anvil per chain of the capture,
the Relay Postgres with the real `currencies` rows and the real engine with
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
offload to it, so every Relay event lands in `relay_event` every 2 s exactly
as in production. `GET /fleet/clickhouse` returns the connection info, rows
per event kind and the solver's movement sums per asset recomputed exactly
from the text amounts; `GET /fleet/clickhouse/query?sql=SELECT ...` is a
read-only passthrough (`FORMAT PrettyCompact` / `JSONEachRow`). Executions
appear once per emission (provisional, then final), so count distinct
`tx_id` for "how many transactions".

Stop the service with Ctrl-C or SIGTERM so it drops its anvils and containers;
a SIGKILL leaves the `postgres:16-alpine` / `clickhouse-server` containers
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
| `GET /relay/internal?wallet=` | internal ledger: events, baselines, claims, reservations |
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
   `SELECT recorded_at, kind, block, amount, payload_json FROM relay_event
   WHERE wallet = ? AND asset = ? ORDER BY recorded_at` for the history of
   checkpoints, movements and reconciliations.

Discrepancies are never written away: the opening balance is not moved and
`difference` stays as observed until new evidence for the range arrives.
