# EVM Bridging Port Plan: engine → rengine

Port of the inventory-bridging subsystem (cross-chain fund movement) and the
durable pending-operations state model from the legacy `engine` repo into
rengine. Written to be implementable step-by-step without access to the legacy
repo; every design decision and its rationale are recorded here.

## 1. What the legacy engine has (source of truth)

Two distinct "bridge" concepts exist in `engine`; only the second is ported:

1. **Solver-fill execution** (`ExecutionType`/`DepositType`/`FillType`,
   `cross_strategy*`): filling user cross-chain swap intents. Out of scope —
   rengine has no intent-solver product.
2. **Inventory rebalancing bridges** (`rebalancer_v2/`): the engine moving its
   own funds between chains. Protocols actually executed there: **CCTP v2**
   (Circle burn/mint, USDC), **Stargate v2** (LayerZero), **OFT** (LayerZero
   omnichain tokens), plus M0-specific M-Portal/MXON. The
   `crates/protocols/{across,mayan,bungee,relay,aori_v4}` crates are
   *quote-comparison clients only* (competitor pricing intelligence) — they
   never execute bridges.

Ported here: **CCTP, Stargate, OFT** + the whole pending-operations model.
Excluded: M-Portal/MXON (M0-token-specific, no M0 inventory in rengine),
competitor quote pollers (analytics, not bridging; can be a follow-up).

### The legacy pending-operations model (the part rengine fully lacks)

- `State.pending_operations: HashMap<ExecutionLabel, PendingOperation>` — one
  in-flight operation per label; strategies skip any source whose label is
  present (busy-lock).
- `State.pending_transactions: HashMap<ExecutionLabel, HashSet<TxRequest>>` —
  orthogonal tx-level tracking.
- **Destination-side reservation indicator**: on bridge start, the
  *destination* `pending_bridge-{chain}-{account}-{token}` indicator is
  incremented by the expected amount out; decremented on completion. Strategies
  compute `B_eff = balance + pending_in − pending_out` so an in-flight top-up
  suppresses duplicate bridges.
- **Durability**: bridges are persisted as *event rows* (deposit/burn,
  receive/redeem) in Postgres; "pending" is *derived* (deposit without a
  matching receive within 24–48 h). On boot, `load_pending_bridges` re-inserts
  `PendingOperation`s + indicators, and per-protocol restore tasks finish the
  destination leg (poll Circle Iris / LayerZero scan) and emit the clearing
  action.
- Completion is signalled by `EndExecution` with a *destination-chain gate*: an
  `EndExecution(label, chain_id, …)` for a chain ≠ the bridge's destination
  only clears tx-level state, not the operation.

### Legacy protocol mechanics to reproduce

**CCTP v2** (USDC only):
- Fee: `GET https://iris-api.circle.com/v2/burn/USDC/fees/{srcDomain}/{dstDomain}`,
  pick the fast tier (`finalityThreshold <= 1000`), `maxFee = amount * bps / 10_000`.
- Source: `approve(usdc → tokenMessengerV2)`, then
  `TokenMessengerV2.depositForBurn(amount, dstDomain, mintRecipient(bytes32),
  burnToken, destinationCaller=0x0, maxFee, minFinalityThresholdFast)`.
- Attestation: poll `GET /v2/messages/{srcDomain}?transactionHash={burnTx}`
  every 3 s (timeout 300 s) until `status == "complete"` with `message` +
  `attestation` hex blobs; the response's `decodedMessage.nonce` is the
  durable transfer id.
- Destination: `MessageTransmitterV2.receiveMessage(message, attestation)` on
  the destination chain.
- Crash recovery: burns without a nonce → re-poll attestation, backfill nonce,
  redeem; burns with nonce but no redeem → redeem. Keep the pending op alive on
  attestation/redeem failure (a restore task retries later).

**Stargate v2**:
- Quote: `POST https://transfer.layerzero-api.com/v1/quotes` with
  `{srcToken, dstToken, srcChainKey, dstChainKey, srcAddress, dstAddress,
  srcAmount, dstAmountMin, mode: EXACT_SRC_AMOUNT}`; prefer route
  `stargate/v2/taxi` over `…/bus`; each route step carries ready-to-send
  `transaction: {to, data, value}` items (approval + bridge).
- Track: `GET https://scan.layerzero-api.com/v1/messages/tx/{srcTxHash}` until
  `data[0].status.name == "DELIVERED"`, exponential backoff, ~75 min budget;
  `dstTxHash` gives the destination receipt (decode the ERC20 `Transfer` to
  the recipient for the received amount).

**OFT**:
- On-chain quote: `IOFT.quoteSend(SendParam, false)` → `MessagingFee{nativeFee}`.
  `SendParam { dstEid, to: bytes32(recipient), amountLD, minAmountLD
  (slippage-buffered), extraOptions: lzReceiveOption(dst_lzreceive_gas),
  composeMsg: 0x, oftCmd: 0x }`.
- Source: `approve(token → oft_contract)` (skip when the OFT *is* the token),
  then `IOFT.send{value: nativeFee}(sendParam, fee, refundAddress)`.
- Track: same LayerZero scan polling as Stargate.

## 2. rengine architecture constraints (what the port must respect)

- Single-writer **crank**: all `State` mutation happens in
  `Engine::handle_actions` on the crank task; everything feeds it
  `Vec<Action>` batches through `ChangesTx` (unbounded). Long-running work is
  spawned; results come back as actions.
- **No global/static state**; values are constructed and threaded through.
- Strategies are **WASM components**; they only see state through WIT host
  imports and act by returning borsh-encoded `ExecutionRequest`s. This port
  makes **no WIT change** (that would force rebuilding every deployed
  component): strategies gate on the existing `pending-transactions(label)`
  import (see §3.4) and read `evm-pending-bridge-*` indicators.
- EVM execution is in-process (`AnyEvmExecutor` = EOA or Safe), keyed by
  `EvmAccount { venue, account_id }`, one executor per chain; receipt polling
  runs in the per-chain `EvmReader` and reports via
  `Action::EndExecution(label, chain_id, block)`.
- Durable operational state lives in **DuckDB** behind repository traits
  (`crates/interfaces/src/db.rs`) implemented by the thread-actor `DuckDb`.
- Lowercase symbols everywhere (`usdc`, venue names like `arbitrum`, `base`).
- Workspace lints are strict (`unreachable-pub`, rust-2018-idioms, clippy
  nursery); no `unwrap()` in non-test code.

## 3. Design mapping

### 3.1 Domain types — `crates/types/src/bridge.rs` (new)

All types derive `Clone, Debug, PartialEq, Serialize, Deserialize,
BorshSerialize, BorshDeserialize` (they cross the WASM boundary). Addresses
are lowercase `0x…` hex `String`s — `rengine-types` must not grow an alloy
dependency; the bridge crate parses them.

```rust
pub enum BridgeProtocol { Cctp, Stargate, Oft }

/// What a strategy (or the manual API) asks for. Contract addresses and
/// protocol parameters are resolved engine-side from [bridge] config —
/// strategies never carry addresses.
pub struct BridgeRequest {
    pub protocol: BridgeProtocol,
    pub src: EvmAccount,          // resolves the source-chain executor
    pub dst: EvmAccount,          // resolves the destination-chain executor
    pub symbol: Symbol,           // lowercase token key, e.g. "usdc"
    pub amount: Decimal,          // human units (token decimals from config)
    pub max_slippage_bps: u32,
}

pub enum BridgeStatus {
    /// Source txs handed to the executor, not yet mined.
    Submitted,
    /// Source tx mined; waiting on the cross-chain leg.
    SourceConfirmed,
    /// CCTP only: attestation fetched, redeem in flight.
    Attested,
}

pub struct PendingBridge {
    pub request: BridgeRequest,
    pub expected_amount_out: Decimal,
    pub status: BridgeStatus,
    pub src_tx_hash: Option<String>,
    /// Durable cross-chain correlation id: CCTP nonce / LayerZero guid.
    pub transfer_id: Option<String>,
    pub started_at: Timestamp,
}

pub enum PendingOperation { Bridge(PendingBridge) }
```

Indicator key helper (mirrors `evm-balance-{chain_id}-{account}-{token}` from
the generic balance multicall):

```rust
pub fn pending_bridge_indicator_key(chain_id: u64, account: &str, token: &str) -> IndicatorKey
// => "evm-pending-bridge-{chain_id}-{account}-{token}"
```

### 3.2 State + actions — `crates/types/src/state.rs`

- `State` gains `pub pending_operations: HashMap<ExecutionLabel, PendingOperation>`.
- `Action` gains two variants **appended at the end** (borsh enum tags are
  positional; appending keeps every already-compiled WASM component's encoding
  valid):
  - `SetPendingOperation(ExecutionLabel, PendingOperation)` — insert or
    status-update.
  - `EndOperation(ExecutionLabel)` — operation finished (funds arrived or
    terminally failed).
- `StateUpdateKey` gains `SetPendingOperation(ExecutionLabel)` /
  `EndOperation(ExecutionLabel)` so strategies subscribed by key re-run.

Semantics centralised in `Engine::handle_actions` (single writer):

- `SetPendingOperation` (label **not** yet present): insert op; **increment**
  the destination `evm-pending-bridge-*` indicator by `expected_amount_out`;
  **increment `pending_transactions[label]` by 1** (the *operation hold*, see
  §3.4).
- `SetPendingOperation` (label present): replace (status transition); no
  indicator/hold change.
- `EndOperation`: remove op; decrement the destination indicator by the op's
  `expected_amount_out` (remove entry at ≤ 0); release the operation hold
  (decrement `pending_transactions[label]`).
- `EndExecution` (the receipt poller's per-tx settlement) must NOT decrement
  `pending_transactions[label]` while `label` has a pending operation: a
  bridge submits several source txs (approve, deposit) under the operation's
  label and each settles through the poller — without this guard the
  operation hold would be consumed long before funds arrive. Corollary:
  never reuse a live operation's label for plain `EvmTx` dispatches.

This replaces the legacy destination-chain-gated `EndExecution` with an
explicit, un-overloaded action. `Action::EndExecution` keeps its current
tx-level meaning untouched.

### 3.3 Execution request — `crates/types/src/execution.rs`

`ExecutionRequest` gains an **appended** variant:

```rust
Bridge((ExecutionLabel, BridgeRequest)),
```

Mirrors `EvmTx`: the label is the operation key. The engine rejects a request
whose label already has a pending operation (busy-lock, replaces the legacy
"skip if pending" strategy-side check with an engine-side guarantee — the
strategy-side gate still works via §3.4).

### 3.4 Strategy visibility without WIT changes

The WIT `pending-transactions(key) -> u32` import already exists. Because the
operation start bumps `pending_transactions[label]` and only `EndOperation`
releases it, `pending-transactions(label) > 0` now covers the **entire
operation lifetime** (submission → cross-chain wait → arrival), not just the
mined-tx window. Strategies:

- gate re-fires on `pending-transactions(label)`,
- compute effective destination balance as
  `indicator("evm-balance-…") + indicator("evm-pending-bridge-…")`.

A richer `pending-operations` WIT import (full struct list) is a follow-up
that requires a component-rebuild cycle.

### 3.5 Confirmed execution — `crates/evm`

Bridging needs the source tx hash (Iris / LZ-scan lookups key on it) and the
settled block. Today `EvmExecutor::execute_evm_tx` fires-and-forgets and the
receipt poller's oneshot carries only `Result<()>`.

Changes:

- `PendingTx.result_sender` payload becomes `Result<TxSettlement>` with
  `pub struct TxSettlement { pub tx_hash: B256, pub block_number: u64 }`
  (poller fills it from the receipt; timeout/revert stay `Err`).
- `EvmExecutor::execute_evm_tx` gains an internal
  `execute_evm_tx_watched(label, tx, watcher: Option<oneshot::Sender<Result<TxSettlement>>>)`;
  the existing nonce-reset task remains the single consumer of the poller
  oneshot and *forwards* the settlement to the watcher.
- New `EvmExecutor::execute_evm_tx_confirmed(label, tx) -> Result<TxSettlement>`
  (submission error record ⇒ `Err`), same on `SafeExecutor`, surfaced as
  `AnyEvmExecutor::execute_confirmed`.

Every bridge source tx goes through `execute_confirmed` sequentially
(approve → wait mined → bridge call), so gas estimation never races an
unmined approve.

### 3.6 Bridge crate — `crates/bridge` (new)

No actor, no globals: free async functions + small clients, spawned by the
engine per request. Modules:

- `config.rs` — `BridgeConfig` (see §3.7) + per-chain resolution helpers.
- `cctp.rs` — `handle_cctp(ctx, label, req)`: fee → approve+burn (confirmed)
  → deposit row → attestation poll → nonce backfill → redeem on dst executor
  (confirmed) → receive row → `EndOperation`. Plus
  `restore_cctp(ctx, pending_row)` for the two recovery shapes (no-nonce /
  no-redeem).
- `stargate.rs` — quote (LZ transfer API, taxi preferred) → txs (confirmed)
  → deposit row → LZ-scan wait → receive row → `EndOperation`. Plus restore.
- `oft.rs` — on-chain `quoteSend` → approve+send (confirmed) → deposit row →
  LZ-scan wait → receive row → `EndOperation`. Plus restore.
- `lzscan.rs` — shared LayerZero scan poller (exponential backoff, 75 min cap).
- `iris.rs` — Circle Iris client (fees + attestation polling).

Shared context passed in by the engine:

```rust
pub struct BridgeCtx {
    pub config: Arc<BridgeConfig>,
    pub src_executor: Arc<AnyEvmExecutor>,
    pub dst_executor: Arc<AnyEvmExecutor>,   // needed by CCTP redeem
    pub dst_provider: RootProvider,          // destination receipt lookups
    pub changes_tx: ChangesTx,
    pub repo: Arc<dyn BridgeRepository>,
    pub http: reqwest::Client,
}
```

Failure policy (mirrors legacy):
- failure **before** the source tx lands → emit `EndOperation` (nothing
  in-flight; op cleared, indicator released);
- failure **after** the source tx landed (attestation/scan/redeem) → keep the
  pending op; the periodic restore task retries until it completes.

### 3.7 Config — `crates/config`

```toml
[bridge]                       # whole section optional
restore_interval = "60s"       # periodic restore-task cadence

[bridge.cctp.arbitrum]         # key = EVM venue name
domain_id = 3
token_messenger_v2 = "0x…"
message_transmitter_v2 = "0x…"
usdc_address = "0x…"
usdc_decimals = 6
min_finality_threshold_fast = 1000

[bridge.stargate.arbitrum]
chain_key = "arbitrum"                  # LayerZero chainKey
[bridge.stargate.arbitrum.tokens.usdc]
address = "0x…"
decimals = 6

[bridge.oft.arbitrum.tokens.usdt0]
address = "0x…"                          # underlying token
oft_contract = "0x…"
dst_lzreceive_gas = 200000
decimals = 6
[bridge.oft.arbitrum]
eid = 30110                              # LayerZero endpoint id
```

`Config` gains `pub bridge: Option<BridgeConfig>`. Addresses parse to
`alloy::Address` at config load (the config crate already depends on alloy).
A curated `default_cctp.toml` (Circle's published per-chain contracts) ships
in the bridge crate and is merged at load like `default_tokens.toml`, keyed by
the venue's `chain_id`.

### 3.8 Persistence — `crates/interfaces` + `crates/db`

Single event table (legacy used one per protocol; one keyed by protocol is
equivalent and smaller):

```sql
CREATE TABLE IF NOT EXISTS bridge_event (
    label            TEXT NOT NULL,
    protocol         TEXT NOT NULL,           -- 'cctp' | 'stargate' | 'oft'
    event_type       TEXT NOT NULL,           -- 'deposit' | 'receive' | 'failed'
    src_venue        TEXT NOT NULL,
    dst_venue        TEXT NOT NULL,
    src_chain_id     BIGINT NOT NULL,
    dst_chain_id     BIGINT NOT NULL,
    symbol           TEXT NOT NULL,
    amount           DECIMAL(28,18) NOT NULL, -- deposit: in; receive: out
    expected_out     DECIMAL(28,18),
    tx_hash          TEXT NOT NULL,           -- the event's own tx
    deposit_tx_hash  TEXT,                    -- receive/failed → their deposit
    transfer_id      TEXT,                    -- CCTP nonce / LZ guid
    request_json     TEXT,                    -- BridgeRequest, for recovery
    created_at       TIMESTAMP NOT NULL,
    PRIMARY KEY (protocol, tx_hash, event_type)
);
```

`BridgeRepository` (in `crates/interfaces/src/db.rs`, `#[mockall::automock]`):

```rust
async fn insert_bridge_event(&self, event: BridgeEventDb) -> Result<()>;
async fn set_transfer_id(&self, protocol: BridgeProtocol, tx_hash: String, transfer_id: String) -> Result<()>;
/// Deposits from the last 48h with no matching receive/failed row.
async fn pending_bridge_deposits(&self) -> Result<Vec<BridgeEventDb>>;
```

`BridgeEventDb` lives in `crates/types/src/db.rs` next to the other row types.

### 3.9 Engine wiring — `crates/core`

- `Engine` gains `bridge: Option<BridgeSubsystem>` holding `Arc<BridgeConfig>`
  + `Arc<dyn BridgeRepository>` + restore-task handle.
- `handle_requests` gains a `Bridge((label, req))` arm modeled on the `EvmTx`
  arm: busy-lock check (state + a same-batch local set) → resolve src/dst
  executors + both reader providers + the destination indicator key → emit
  `SetPendingOperation` through `changes_tx` (FIFO with the task's own later
  updates) → spawn `run_bridge` wrapped in an RAII `EndOperationGuard`
  (mirrors `PendingTxGuard`) that emits `EndOperation` only if the task
  panics; a post-deposit panic is healed by the next restore pass.
- `handle_actions` gains the `SetPendingOperation` / `EndOperation` arms with
  the indicator + operation-hold bookkeeping of §3.2.
- **Restore** is crank-timer driven (no extra channel or task): the crank's
  10 ms tick calls `maybe_restore_bridges`, which runs at most every
  `restore_interval`. The first pass right after boot doubles as crash
  recovery: read `pending_bridge_deposits()`, rebuild each `PendingBridge`
  from `request_json`, re-insert via `SetPendingOperation` (only when the
  label isn't already live), and spawn `restore_bridge`; the `ActiveBridges`
  registry makes later passes idempotent against monitors that are still
  running.

### 3.10 API — `crates/api`

- `GET /state/pending_operations` — JSON dump of `State.pending_operations`.
- `POST /bridge` — body = `{ label, request: BridgeRequest }`; validates the
  config knows the (protocol, src, dst, symbol) tuple, then forwards
  `ExecutionRequest::Bridge` through the existing `external_requests_tx`
  (same path the legacy `TriggerRebalanceRequest` manual operation used).

## 4. Step-by-step implementation order

1. `crates/types`: `bridge.rs`, `State.pending_operations`, `Action` +
   `StateUpdateKey` variants (appended), `ExecutionRequest::Bridge`
   (appended), `db.rs` `BridgeEventDb`. Unit-test borsh round-trips.
2. `crates/evm`: `TxSettlement`, watcher plumbing, `execute_evm_tx_confirmed`
   on both executors + `AnyEvmExecutor::execute_confirmed`. Update the reader
   poller + safe executor call sites. Anvil test: confirmed call returns the
   mined block + hash.
3. `crates/interfaces` + `crates/db`: `BridgeRepository`, `bridge_event`
   table + DuckDB impl. Unit tests against `:memory:`.
4. `crates/config`: `BridgeConfig` section + `default_cctp.toml` merge +
   parse tests.
5. `crates/bridge`: `iris.rs`, `lzscan.rs`, `cctp.rs`, `stargate.rs`,
   `oft.rs`, `config.rs` resolution helpers. Calldata built with `sol!`
   bindings; every source tx via `execute_confirmed`. Unit-test calldata
   encoding and quote/scan response parsing against captured fixtures.
6. `crates/core`: action arms, request arm + guard, boot restore, restore
   loop, config plumb-through.
7. `crates/api`: the two endpoints.
8. Integration test (Anvil, mock Iris/LZ HTTP servers): dispatch a CCTP
   bridge, kill before redeem, restart engine, assert the pending op is
   restored and completed; assert indicator/hold bookkeeping at each step.

## 5. Explicitly out of scope (follow-ups)

- M-Portal / MXON (M0-specific).
- Competitor quote pollers (Across/Mayan/Bungee/Relay/Aori) — analytics only.
- A `pending-operations` WIT import (needs a component-rebuild cycle).
- A native `BridgingStrategy` decision loop — in rengine, deciding *when* to
  bridge belongs in a WASM strategy; this port provides the primitives
  (`ExecutionRequest::Bridge`, indicators, pending gate).
- CEX legs (Hyperliquid withdraw/deposit orchestration) — the legacy
  `UsdmMint/Redeem`-style operations; `PendingOperation` is an enum precisely
  so these can be added.
