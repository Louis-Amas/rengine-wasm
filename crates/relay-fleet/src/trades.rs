//! Real Relay trades replayed on a fleet of real chains.
//!
//! `fixtures/relay_trades_last_10m.jsonl` (captured read-only by
//! `scripts/relay_capture_trades.sh`) is ten minutes of production
//! `processed_requests` whose two chains are EVM, plus the `chains` and
//! `currencies` rows they need and each request's `accumulation_buckets_events`.
//! Per trade it carries the four legs of the quote — `user_in` (what the user
//! sends), `solver_recv` (what the solver receives on the origin, after any
//! origin swap), `solver_pay` (what the solver pays on the destination, before
//! any destination swap), `user_out` (what the user gets) — the realized
//! solver-side balance change of every tx (from `fill_data.*Txs[].stateChanges`),
//! the gas each tx actually burnt, `relayerFee`, `feesV2.actual`, and the
//! accumulation hedges. No hashes, calldata or user addresses.
//!
//! The fleet boots **one anvil per chain with the real chain id**, installs
//! every solver-side token at its **real address**, inserts the **real
//! `currencies` rows**, and performs, per tx ref:
//! * `inTxs` success → user → solver transfer of `solver_recv`, at the amount
//!   accumulation booked for it when a hedge exists, else the realized
//!   `stateChanges` amount, else the quote ([`AmountSource`]);
//!   failure → a reverting user transaction;
//! * `outTxs` success → solver → user transfer of `solver_pay` (same
//!   precedence), or a refund of `solver_recv` when the ref carries
//!   `metadata.refundLeg` or the row is `failure|fallback` and this is its
//!   last out tx; failure → a reverting solver transaction (gas only);
//!
//! and writes the Relay rows exactly as the solver does.
//!
//! What the replay returns, all exact integers in base units:
//! * per transaction: the execution id, the role the tracker must derive, the
//!   request id it must link, the solver's net delta per (wallet, asset);
//! * per currency id (Relay's chain-agnostic id, the key accumulation buckets
//!   use): the solver's **exposure** = Σ received − Σ paid, in 18-decimal fixed
//!   point like the buckets, with the accumulation hedge total next to it;
//! * per trade: the fee identities that hold in the data (`relayerFee ==
//!   user_in − user_out` for same-currency bridges, hedge == realized
//!   solver-side amounts), so the test can assert them and report the rest.

use crate::harness::{
    receipt_fee, Chain, ChainSpec, CurrencyRow, FleetSource, OrderSpec, Role, TokenSpec, TxRef,
    FINALITY_CONFIRMATIONS,
};
use alloy::{
    primitives::{Address as EvmAddress, TxHash, U256},
    rpc::types::TransactionReceipt,
};
use anyhow::{anyhow, bail, ensure, Context, Result};
use rengine_types::relay::{Address, AssetId, ExecutionId, ExecutionStatus, LegRole, TxId};
use serde::{Deserialize, Serialize};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    env,
};

const FIXTURE: &str = include_str!("../../integration-tests/fixtures/relay_trades_last_10m.jsonl");
pub const NATIVE: &str = "0x0000000000000000000000000000000000000000";
/// The only `metadata.refundLeg` value the tracker treats as a refund leg.
const REFUND_LEG: &str = "solver-to-depositor";
/// `RELAY_FLEET_TRADE_LIMIT=<n>`: replay only the first n trades (capture order).
const LIMIT_ENV: &str = "RELAY_FLEET_TRADE_LIMIT";
/// `RELAY_FLEET_CHAINS=1,8453,...`: boot only these chains and replay only
/// the trades whose two chains are in the set. Unset = every chain.
const CHAINS_ENV: &str = "RELAY_FLEET_CHAINS";

// ---------------------------------------------------------------------------
// Fixture
// ---------------------------------------------------------------------------

#[derive(Deserialize, Debug)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
enum Line {
    Header(Header),
    Chain(ChainLine),
    Currency(CurrencyLine),
    Trade(RealTrade),
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Header {
    pub window: String,
    pub window_start: String,
    pub window_end: String,
    pub trades: usize,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ChainLine {
    pub id: u64,
    pub name: String,
    #[serde(default)]
    pub display_name: Option<String>,
    pub native_symbol: String,
    pub native_decimals: u8,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct CurrencyLine {
    pub chain_id: u64,
    pub address: String,
    pub symbol: String,
    pub name: String,
    pub decimals: u8,
    pub id: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct RealTrade {
    pub request_id: String,
    pub status: String,
    pub fail_reason: Option<String>,
    pub origin_chain_id: u64,
    pub destination_chain_id: u64,
    #[serde(default)]
    pub origin_type: Option<String>,
    #[serde(default)]
    pub destination_type: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
    pub user_in: Leg,
    pub solver_recv: Leg,
    pub solver_pay: Leg,
    pub user_out: Leg,
    pub relayer_fee: Option<String>,
    pub fees: Option<Fees>,
    pub in_txs: Vec<TxShape>,
    pub out_txs: Vec<TxShape>,
    pub hedges: Vec<Hedge>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Leg {
    /// Relay's chain-agnostic currency id (`eth`, `usdc`, `usdc-arc`, ...).
    pub id: Option<String>,
    pub symbol: String,
    pub address: String,
    pub decimals: u8,
    /// Exact base units, decimal digits (the quote).
    pub amount: String,
    /// Relay's USD estimate at quote time, display only.
    #[serde(default)]
    pub amount_usd: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Fees {
    pub currency: FeeCurrency,
    pub gas: Option<String>,
    pub fixed: Option<String>,
    pub price: Option<String>,
    pub app_fee: Option<String>,
    pub gateway_fee: Option<String>,
    /// `platformFee.totalPlatformFee`: relay share + integrator share.
    pub platform_fee: Option<String>,
    /// Relay's share of the platform fee; this is what `gateway_fee` carries.
    #[serde(default)]
    pub platform_relay_fee: Option<String>,
    /// Integrator's share; added to `total` on top of the six components.
    #[serde(default)]
    pub platform_integrator_fee: Option<String>,
    #[serde(default)]
    pub platform_bucket: Option<String>,
    #[serde(default)]
    pub platform_rule_id: Option<String>,
    #[serde(default)]
    pub platform_relay_bps: Option<serde_json::Value>,
    #[serde(default)]
    pub platform_integrator_bps: Option<serde_json::Value>,
    #[serde(default)]
    pub total: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct FeeCurrency {
    pub id: Option<String>,
    #[serde(default)]
    pub symbol: Option<String>,
    #[serde(default)]
    pub address: Option<String>,
    #[serde(default)]
    pub chain_id: Option<String>,
    #[serde(default)]
    pub decimals: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct TxShape {
    pub chain_id: u64,
    pub status: Option<String>,
    pub refund_leg: Option<String>,
    /// Gas actually paid on chain, native units of `chain_id`.
    pub gas_fee: Option<String>,
    /// Solver-side realized balance change (positive for in, negative for out).
    pub realized: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Hedge {
    pub action: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub priced_by: Option<String>,
    pub token0: String,
    pub token1: String,
    /// 18-decimal fixed point regardless of the token's decimals.
    pub token0_amount: String,
    pub token1_amount: String,
}

pub struct Fixture {
    pub header: Header,
    pub chains: BTreeMap<u64, ChainLine>,
    pub currencies: Vec<CurrencyLine>,
    pub trades: Vec<RealTrade>,
}

fn parse_units(text: &str) -> Result<U256> {
    U256::from_str_radix(text, 10).with_context(|| format!("amount {text:?}"))
}

fn parse_i128(text: &str) -> Result<i128> {
    text.parse::<i128>()
        .with_context(|| format!("integer {text:?}"))
}

/// `raw × 10^(18 − decimals)`: the accumulation buckets' fixed point.
fn to_fixed18(raw: i128, decimals: u8) -> Result<i128> {
    ensure!(
        decimals <= 18,
        "{decimals} decimals exceed the 18-decimal fixed point"
    );
    raw.checked_mul(10i128.pow(u32::from(18 - decimals)))
        .ok_or_else(|| anyhow!("{raw} at {decimals} decimals overflows i128 in fixed18"))
}

pub fn load() -> Result<Fixture> {
    let mut header = None;
    let mut chains = BTreeMap::new();
    let mut currencies = Vec::new();
    let mut trades = Vec::new();
    for (number, line) in FIXTURE.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Line>(line)
            .with_context(|| format!("fixture line {}", number + 1))?
        {
            Line::Header(h) => header = Some(h),
            Line::Chain(c) => {
                chains.insert(c.id, c);
            }
            Line::Currency(c) => currencies.push(c),
            Line::Trade(t) => trades.push(t),
        }
    }
    let header = header.ok_or_else(|| anyhow!("fixture has no header line"))?;
    ensure!(
        header.trades == trades.len(),
        "fixture header announces {} trades, file has {}",
        header.trades,
        trades.len()
    );
    Ok(Fixture {
        header,
        chains,
        currencies,
        trades,
    })
}

/// Apply `RELAY_FLEET_CHAINS` / `RELAY_FLEET_TRADE_LIMIT`, then drop the
/// chains and currencies no remaining trade uses.
pub fn select(fixture: &mut Fixture) -> Result<()> {
    if let Ok(text) = env::var(CHAINS_ENV) {
        let keep: BTreeSet<u64> = text
            .split(',')
            .map(|s| {
                s.trim()
                    .parse::<u64>()
                    .with_context(|| format!("{CHAINS_ENV}: {s:?}"))
            })
            .collect::<Result<_>>()?;
        fixture.trades.retain(|t| {
            keep.contains(&t.origin_chain_id) && keep.contains(&t.destination_chain_id)
        });
    }
    if let Ok(text) = env::var(LIMIT_ENV) {
        let limit: usize = text
            .trim()
            .parse()
            .with_context(|| format!("{LIMIT_ENV}={text:?} is not a count"))?;
        fixture.trades.truncate(limit);
    }
    let used: BTreeSet<u64> = fixture
        .trades
        .iter()
        .flat_map(|t| [t.origin_chain_id, t.destination_chain_id])
        .collect();
    fixture.chains.retain(|id, _| used.contains(id));
    fixture.currencies.retain(|c| used.contains(&c.chain_id));
    Ok(())
}

impl Fixture {
    /// One anvil per chain; tracked tokens = every non-native currency the
    /// capture needs on that chain.
    pub fn chain_specs(&self) -> Result<Vec<ChainSpec>> {
        let mut specs = Vec::new();
        for (id, chain) in &self.chains {
            ensure!(
                chain.native_decimals == 18,
                "chain {id} native has {} decimals; anvil natives have 18",
                chain.native_decimals
            );
            let mut tokens = Vec::new();
            for c in self.currencies.iter().filter(|c| c.chain_id == *id) {
                if c.address == NATIVE {
                    continue;
                }
                tokens.push(TokenSpec {
                    address: c
                        .address
                        .parse()
                        .with_context(|| format!("token {}", c.address))?,
                    symbol: c.symbol.clone(),
                    decimals: c.decimals,
                });
            }
            specs.push(ChainSpec {
                venue: format!("{}-{id}", chain.name),
                chain_id: *id,
                native_symbol: chain.native_symbol.clone(),
                tokens,
                block_time: None,
            });
        }
        Ok(specs)
    }

    pub fn currency_rows(&self) -> Result<Vec<CurrencyRow>> {
        self.currencies
            .iter()
            .map(|c| {
                Ok(CurrencyRow {
                    chain_id: c.chain_id,
                    address: c
                        .address
                        .parse()
                        .with_context(|| format!("currency {}", c.address))?,
                    symbol: c.symbol.clone(),
                    name: c.name.clone(),
                    decimals: c.decimals,
                    id: c.id.clone(),
                })
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Plan
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LegRef {
    In(usize),
    Out(usize),
}

/// One transaction the solver simulator performs for one tx ref.
#[derive(Clone, Debug)]
pub struct PlannedTx {
    /// Index into the trade list.
    pub trade: usize,
    pub leg: LegRef,
    pub chain_id: u64,
    pub from: Role,
    pub to: Role,
    /// `None` = the chain's native coin.
    pub token: Option<EvmAddress>,
    pub decimals: u8,
    /// Relay currency id, for exposure by currency.
    pub currency_id: Option<String>,
    /// Zero for a reverting transaction.
    pub amount: U256,
    /// Where `amount` comes from.
    pub source: AmountSource,
    pub reverts: bool,
    pub role: LegRole,
    pub refund_leg: bool,
}

/// Which number the fleet performs for a leg, most trustworthy first: the
/// amount accumulation booked for that currency (what the solver actually
/// received or paid, per its own accounting), the realized balance change read
/// from `stateChanges`, or the quote.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AmountSource {
    Hedge,
    Realized,
    Quote,
}

/// The first `hedge` row's deltas by currency id, 18-decimal fixed point.
fn hedge_legs(trade: &RealTrade) -> Result<BTreeMap<&str, i128>> {
    let mut legs = BTreeMap::new();
    if let Some(hedge) = trade.hedges.iter().find(|h| h.action == "hedge") {
        legs.insert(hedge.token0.as_str(), parse_i128(&hedge.token0_amount)?);
        legs.insert(hedge.token1.as_str(), parse_i128(&hedge.token1_amount)?);
    }
    Ok(legs)
}

/// 18-decimal fixed point → base units of a `decimals` currency, exact or `None`.
fn from_fixed18(fixed: i128, decimals: u8) -> Option<u128> {
    let scale = 10i128.checked_pow(u32::from(18u8.checked_sub(decimals)?))?;
    (fixed % scale == 0).then(|| fixed.unsigned_abs() / scale.unsigned_abs())
}

fn token_of(leg: &Leg) -> Result<Option<EvmAddress>> {
    if leg.address == NATIVE {
        Ok(None)
    } else {
        Ok(Some(leg.address.parse().with_context(|| {
            format!("token address {}", leg.address)
        })?))
    }
}

/// Amount the fleet performs for a leg (see [`AmountSource`]).
fn leg_amount(
    quote: &Leg,
    hedged: Option<i128>,
    realized: Option<&str>,
    outgoing: bool,
) -> Result<(U256, AmountSource)> {
    if let Some(fixed) = hedged {
        let sign_ok = if outgoing { fixed <= 0 } else { fixed >= 0 };
        if let Some(units) = from_fixed18(fixed, quote.decimals).filter(|_| sign_ok) {
            return Ok((U256::from(units), AmountSource::Hedge));
        }
    }
    if let Some(text) = realized {
        let value = parse_i128(text)?;
        let sign_ok = if outgoing { value <= 0 } else { value >= 0 };
        if sign_ok {
            return Ok((U256::from(value.unsigned_abs()), AmountSource::Realized));
        }
    }
    Ok((parse_units(&quote.amount)?, AmountSource::Quote))
}

pub fn plan(trades: &[RealTrade]) -> Result<Vec<PlannedTx>> {
    let mut out = Vec::new();
    for (index, trade) in trades.iter().enumerate() {
        let row_failed = matches!(trade.status.as_str(), "failure" | "fallback");
        let recv_token = token_of(&trade.solver_recv)?;
        let pay_token = token_of(&trade.solver_pay)?;
        let hedged = hedge_legs(trade)?;
        let hedged_recv = trade
            .solver_recv
            .id
            .as_deref()
            .and_then(|id| hedged.get(id).copied());
        let hedged_pay = trade
            .solver_pay
            .id
            .as_deref()
            .and_then(|id| hedged.get(id).copied());
        // A reverting transaction needs a token contract to call.
        let filler_token = |chain: u64| -> Option<EvmAddress> {
            if chain == trade.origin_chain_id {
                recv_token.or(pay_token)
            } else {
                pay_token.or(recv_token)
            }
        };

        let mut deposits = 0;
        for (i, tx) in trade.in_txs.iter().enumerate() {
            ensure!(
                tx.chain_id == trade.origin_chain_id,
                "{}: inTx on chain {} but origin is {}",
                trade.request_id,
                tx.chain_id,
                trade.origin_chain_id
            );
            if tx.status.as_deref() == Some("failure") {
                out.push(PlannedTx {
                    trade: index,
                    leg: LegRef::In(i),
                    chain_id: tx.chain_id,
                    from: Role::User,
                    to: Role::Solver,
                    token: filler_token(tx.chain_id),
                    decimals: 18,
                    currency_id: None,
                    amount: U256::ZERO,
                    source: AmountSource::Quote,
                    reverts: true,
                    role: LegRole::FailedAttempt,
                    refund_leg: false,
                });
                continue;
            }
            deposits += 1;
            ensure!(
                deposits == 1,
                "{}: more than one successful inTx; the amount can only be deposited once",
                trade.request_id
            );
            let (amount, source) = leg_amount(
                &trade.solver_recv,
                hedged_recv,
                tx.realized.as_deref(),
                false,
            )?;
            out.push(PlannedTx {
                trade: index,
                leg: LegRef::In(i),
                chain_id: tx.chain_id,
                from: Role::User,
                to: Role::Solver,
                token: recv_token,
                decimals: trade.solver_recv.decimals,
                currency_id: trade.solver_recv.id.clone(),
                amount,
                source,
                reverts: false,
                role: LegRole::Deposit,
                refund_leg: false,
            });
        }

        let last_out = trade.out_txs.len().checked_sub(1);
        let mut fills = 0;
        for (j, tx) in trade.out_txs.iter().enumerate() {
            let refund_leg = tx.refund_leg.as_deref() == Some(REFUND_LEG);
            if tx.status.as_deref() == Some("failure") {
                out.push(PlannedTx {
                    trade: index,
                    leg: LegRef::Out(j),
                    chain_id: tx.chain_id,
                    from: Role::Solver,
                    to: Role::User,
                    token: filler_token(tx.chain_id),
                    decimals: 18,
                    currency_id: None,
                    amount: U256::ZERO,
                    source: AmountSource::Quote,
                    reverts: true,
                    role: LegRole::FailedAttempt,
                    refund_leg,
                });
            } else if refund_leg || (row_failed && Some(j) == last_out) {
                ensure!(
                    tx.chain_id == trade.origin_chain_id,
                    "{}: refund on chain {} but origin is {}",
                    trade.request_id,
                    tx.chain_id,
                    trade.origin_chain_id
                );
                let (amount, source) =
                    leg_amount(&trade.solver_recv, None, tx.realized.as_deref(), true)?;
                out.push(PlannedTx {
                    trade: index,
                    leg: LegRef::Out(j),
                    chain_id: tx.chain_id,
                    from: Role::Solver,
                    to: Role::User,
                    token: recv_token,
                    decimals: trade.solver_recv.decimals,
                    currency_id: trade.solver_recv.id.clone(),
                    amount,
                    source,
                    reverts: false,
                    role: LegRole::Refund,
                    refund_leg,
                });
            } else {
                ensure!(
                    tx.chain_id == trade.destination_chain_id,
                    "{}: fill on chain {} but destination is {}",
                    trade.request_id,
                    tx.chain_id,
                    trade.destination_chain_id
                );
                fills += 1;
                ensure!(
                    fills == 1,
                    "{}: more than one successful fill; the amount can only be paid once",
                    trade.request_id
                );
                let (amount, source) =
                    leg_amount(&trade.solver_pay, hedged_pay, tx.realized.as_deref(), true)?;
                out.push(PlannedTx {
                    trade: index,
                    leg: LegRef::Out(j),
                    chain_id: tx.chain_id,
                    from: Role::Solver,
                    to: Role::User,
                    token: pay_token,
                    decimals: trade.solver_pay.decimals,
                    currency_id: trade.solver_pay.id.clone(),
                    amount,
                    source,
                    reverts: false,
                    role: LegRole::Fill,
                    refund_leg: false,
                });
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Replay
// ---------------------------------------------------------------------------

pub struct Replay {
    pub fixture: Fixture,
    pub plan: Vec<PlannedTx>,
    /// Parallel to `plan`.
    pub receipts: Vec<TransactionReceipt>,
}

/// What the tracker must show for one replayed transaction.
#[derive(Clone, Debug)]
pub struct Expected {
    pub id: ExecutionId,
    pub role: LegRole,
    pub status: ExecutionStatus,
    /// Order the execution must reference.
    pub request_id: Option<String>,
    /// Exact net delta per (solver wallet, asset), summed over the
    /// execution's movements.
    pub solver_deltas: BTreeMap<(Address, AssetId), i128>,
}

fn u256_to_i128(value: U256) -> Result<i128> {
    i128::try_from(value).map_err(|_| anyhow!("{value} does not fit i128"))
}

fn fee_i128(receipt: &TransactionReceipt) -> Result<i128> {
    Ok(i128::try_from(
        receipt_fee(receipt).digits().parse::<u128>()?,
    )?)
}

fn chain_of<'a>(chains: &[&'a Chain], chain_id: u64) -> Result<&'a Chain> {
    chains
        .iter()
        .find(|c| c.chain_id == chain_id)
        .copied()
        .ok_or_else(|| anyhow!("no fleet chain with id {chain_id}"))
}

fn asset_of(chain: &Chain, token: Option<EvmAddress>) -> AssetId {
    match token {
        None => chain.native(),
        Some(token) => chain.asset(token),
    }
}

/// Perform every trade of `fixture` on the fleet and write its Relay rows.
pub async fn replay(chains: &[&Chain], db: &FleetSource, fixture: Fixture) -> Result<Replay> {
    let plan = plan(&fixture.trades)?;
    let first = chains.first().ok_or_else(|| anyhow!("no chains"))?;
    let user = first.address(Role::User);
    let solver = first.address(Role::Solver);

    // Totals per (chain, token): what the user pays in, what the solver pays out.
    let mut user_out: BTreeMap<(u64, Option<EvmAddress>), U256> = BTreeMap::new();
    let mut solver_out: BTreeMap<(u64, Option<EvmAddress>), U256> = BTreeMap::new();
    for tx in plan.iter().filter(|tx| !tx.reverts) {
        let bucket = match tx.from {
            Role::User => &mut user_out,
            Role::Solver => &mut solver_out,
            other => bail!("unexpected sender {other:?}"),
        };
        let entry = bucket.entry((tx.chain_id, tx.token)).or_default();
        *entry = entry
            .checked_add(tx.amount)
            .ok_or_else(|| anyhow!("total overflows"))?;
    }

    // Everything was minted before the engine booted; just check it fits.
    let gas_margin = U256::from(10u128).pow(U256::from(18)); // one native unit for gas
    for (who, name, totals) in [(user, "user", &user_out), (solver, "solver", &solver_out)] {
        for ((chain_id, token), total) in totals {
            let chain = chain_of(chains, *chain_id)?;
            let have = match token {
                None => chain.native_balance(who).await?,
                Some(token) => chain.token_balance(*token, who).await?,
            };
            ensure!(
                have >= *total + gas_margin,
                "{name} needs {total} of {token:?} on chain {chain_id}, has {have}"
            );
        }
    }

    let receipts = perform(chains, &fixture.trades, &plan).await?;
    for index in 0..fixture.trades.len() {
        write_order(db, &fixture.trades, &plan, &receipts, index).await?;
    }
    // Automine chains only advance on transactions: give the tracker the
    // confirmation blocks it needs to call everything final.
    for chain in chains {
        chain.mine(FINALITY_CONFIRMATIONS).await?;
    }

    Ok(Replay {
        fixture,
        plan,
        receipts,
    })
}

/// Queue every transaction of `plan` (all chains), collect the receipts and
/// check each one reverted exactly when planned. Receipts are parallel to
/// `plan`.
pub async fn perform(
    chains: &[&Chain],
    trades: &[RealTrade],
    plan: &[PlannedTx],
) -> Result<Vec<TransactionReceipt>> {
    let mut hashes: Vec<TxHash> = Vec::with_capacity(plan.len());
    for tx in plan {
        let chain = chain_of(chains, tx.chain_id)?;
        let hash = if tx.reverts {
            match tx.token {
                Some(token) => {
                    chain
                        .send_failing_token_pending(token, tx.from, tx.to)
                        .await?
                }
                None => bail!(
                    "{}: reverting leg on chain {} without any token contract to call",
                    trades[tx.trade].request_id,
                    tx.chain_id
                ),
            }
        } else {
            match tx.token {
                None => chain.send_native_pending(tx.from, tx.to, tx.amount).await?,
                Some(token) => {
                    chain
                        .send_token_pending(token, tx.from, tx.to, tx.amount)
                        .await?
                }
            }
        };
        hashes.push(hash);
    }
    let mut receipts: Vec<Option<TransactionReceipt>> = vec![None; plan.len()];
    for chain in chains {
        let indices: Vec<usize> = plan
            .iter()
            .enumerate()
            .filter(|(_, tx)| tx.chain_id == chain.chain_id)
            .map(|(i, _)| i)
            .collect();
        if indices.is_empty() {
            continue;
        }
        let wanted: Vec<TxHash> = indices.iter().map(|i| hashes[*i]).collect();
        let got = chain.receipts(&wanted).await?;
        for (index, receipt) in indices.into_iter().zip(got) {
            receipts[index] = Some(receipt);
        }
    }
    let receipts: Vec<TransactionReceipt> = receipts
        .into_iter()
        .map(|r| r.ok_or_else(|| anyhow!("missing receipt")))
        .collect::<Result<_>>()?;
    for (tx, receipt) in plan.iter().zip(&receipts) {
        ensure!(
            receipt.status() != tx.reverts,
            "{} {:?}: expected reverts={}, receipt status {}",
            trades[tx.trade].request_id,
            tx.leg,
            tx.reverts,
            receipt.status()
        );
    }
    Ok(receipts)
}

/// Write the Relay rows of trade `index` exactly as the solver does, from
/// the receipts of its planned transactions (`receipts` parallel to `plan`).
pub async fn write_order(
    db: &FleetSource,
    trades: &[RealTrade],
    plan: &[PlannedTx],
    receipts: &[TransactionReceipt],
    index: usize,
) -> Result<()> {
    let trade = &trades[index];
    let user = plan
        .iter()
        .zip(receipts)
        .find(|(tx, _)| tx.trade == index && tx.from == Role::User)
        .map(|(_, r)| r.from)
        .or_else(|| {
            plan.iter()
                .zip(receipts)
                .find(|(tx, _)| tx.trade == index)
                .and_then(|(_, r)| r.to)
        })
        .ok_or_else(|| anyhow!("{}: no transaction performed", trade.request_id))?;
    let refs = |want_in: bool| -> Vec<TxRef> {
        plan.iter()
            .zip(receipts)
            .filter(|(tx, _)| tx.trade == index && matches!(tx.leg, LegRef::In(_)) == want_in)
            .map(|(tx, receipt)| {
                let tx_ref = TxRef::from_receipt(tx.chain_id, receipt);
                if tx.refund_leg {
                    tx_ref.refund()
                } else {
                    tx_ref
                }
            })
            .collect()
    };
    db.write_order(&OrderSpec {
        request_id: trade.request_id.clone(),
        status: trade.status.clone(),
        user,
        origin_chain_id: trade.origin_chain_id,
        destination_chain_id: trade.destination_chain_id,
        in_txs: refs(true),
        out_txs: refs(false),
        fail_reason: trade.fail_reason.clone(),
    })
    .await
    .with_context(|| format!("write order {}", trade.request_id))
}

fn execution_id(chain: &Chain, receipt: &TransactionReceipt) -> Result<ExecutionId> {
    Ok(ExecutionId {
        chain_id: chain.chain_id,
        tx: TxId::evm(&format!("{:#x}", receipt.transaction_hash))?,
    })
}

impl Replay {
    /// One expectation per transaction the replay performed.
    pub fn expectations(&self, chains: &[&Chain]) -> Result<Vec<Expected>> {
        let mut out = Vec::new();
        for (tx, receipt) in self.plan.iter().zip(&self.receipts) {
            let chain = chain_of(chains, tx.chain_id)?;
            let solver = chain.relay_address(Role::Solver);
            let mut deltas: BTreeMap<(Address, AssetId), i128> = BTreeMap::new();
            if tx.from == Role::Solver {
                *deltas.entry((solver.clone(), chain.native())).or_default() -= fee_i128(receipt)?;
            }
            if !tx.reverts {
                let amount = u256_to_i128(tx.amount)?;
                let signed = match tx.from {
                    Role::User => amount,
                    _ => -amount,
                };
                *deltas
                    .entry((solver, asset_of(chain, tx.token)))
                    .or_default() += signed;
            }
            out.push(Expected {
                id: execution_id(chain, receipt)?,
                role: tx.role,
                status: if tx.reverts {
                    ExecutionStatus::Failed
                } else {
                    ExecutionStatus::Success
                },
                request_id: Some(self.fixture.trades[tx.trade].request_id.clone()),
                solver_deltas: deltas,
            });
        }
        Ok(out)
    }

    /// Net solver delta per (wallet, asset) over every replayed transaction:
    /// deposits in, fills and refunds out, receipts' fees.
    pub fn holding_totals(&self, chains: &[&Chain]) -> Result<BTreeMap<(Address, AssetId), i128>> {
        let mut totals: BTreeMap<(Address, AssetId), i128> = BTreeMap::new();
        for expected in self.expectations(chains)? {
            for (key, delta) in expected.solver_deltas {
                *totals.entry(key).or_default() += delta;
            }
        }
        Ok(totals)
    }

    pub fn describe(&self) -> String {
        let mut by_status: BTreeMap<&str, usize> = BTreeMap::new();
        for trade in &self.fixture.trades {
            *by_status.entry(trade.status.as_str()).or_default() += 1;
        }
        let mut by_role: BTreeMap<String, usize> = BTreeMap::new();
        let mut by_source: BTreeMap<String, usize> = BTreeMap::new();
        for tx in &self.plan {
            *by_role.entry(format!("{:?}", tx.role)).or_default() += 1;
            if !tx.reverts {
                *by_source.entry(format!("{:?}", tx.source)).or_default() += 1;
            }
        }
        format!(
            "{} real trades on {} chains ({} {} → {}), by status {:?}; {} transactions by role {:?}, amounts by source {:?}",
            self.fixture.trades.len(),
            self.fixture.chains.len(),
            self.fixture.header.window,
            self.fixture.header.window_start,
            self.fixture.header.window_end,
            by_status,
            self.plan.len(),
            by_role,
            by_source
        )
    }
}

// ---------------------------------------------------------------------------
// Exposure, fees and the identities the data supports
// ---------------------------------------------------------------------------

/// The solver's exposure in one currency id, 18-decimal fixed point.
#[derive(Clone, Debug, Default)]
pub struct Exposure {
    pub received: i128,
    pub paid: i128,
    /// Σ of the request hedges' deltas in this currency (`hedge` rows only).
    pub hedged: i128,
    pub hedged_legs: usize,
    pub trades: usize,
}

impl Exposure {
    pub const fn net(&self) -> i128 {
        self.received - self.paid
    }
}

/// Fee facts per trade the test asserts or reports.
#[derive(Clone, Debug, Default)]
pub struct FeeReport {
    pub trades: usize,
    /// Same currency id in and out.
    pub same_currency: usize,
    /// … and `relayerFee == user_in − user_out` exactly.
    pub relayer_fee_identity: usize,
    pub hedged: usize,
    /// Hedge legs found for both solver-side currency ids.
    pub hedge_ids_matched: usize,
    /// Hedge leg == the amount the fleet performed (realized or quote), 18 dec.
    pub hedge_recv_exact: usize,
    pub hedge_pay_exact: usize,
    pub hedge_recv_off: Vec<(String, i128)>,
    pub hedge_pay_off: Vec<(String, i128)>,
    pub with_app_fee: usize,
    pub app_fee_with_internal_hedge: usize,
    /// Relayer fee collected on successful trades, per `user_out` currency id,
    /// base units of that currency.
    pub relayer_fees: BTreeMap<String, i128>,
    /// `feesV2.actual` components summed per fee currency id, base units.
    pub fee_components: BTreeMap<String, BTreeMap<&'static str, i128>>,
    /// Gas the solver paid on chain in the fleet, per chain id, native wei.
    pub fleet_gas: BTreeMap<u64, i128>,
    /// Gas the real fills burnt (`fill_data.outTxs[].fee`), per chain id.
    pub real_gas: BTreeMap<u64, i128>,
}

impl Replay {
    /// Exposure per currency id from the performed legs, hedges beside.
    pub fn exposure(&self) -> Result<BTreeMap<String, Exposure>> {
        let mut out: BTreeMap<String, Exposure> = BTreeMap::new();
        for tx in self.plan.iter().filter(|tx| !tx.reverts) {
            let Some(id) = &tx.currency_id else { continue };
            let fixed = to_fixed18(u256_to_i128(tx.amount)?, tx.decimals)?;
            let e = out.entry(id.clone()).or_default();
            match tx.from {
                Role::User => e.received += fixed,
                _ => e.paid += fixed,
            }
        }
        for trade in &self.fixture.trades {
            let mut seen = BTreeSet::new();
            for id in [&trade.solver_recv.id, &trade.solver_pay.id]
                .into_iter()
                .flatten()
            {
                if seen.insert(id.clone()) {
                    out.entry(id.clone()).or_default().trades += 1;
                }
            }
            for hedge in trade.hedges.iter().filter(|h| h.action == "hedge") {
                for (token, amount) in [
                    (&hedge.token0, &hedge.token0_amount),
                    (&hedge.token1, &hedge.token1_amount),
                ] {
                    let e = out.entry(token.clone()).or_default();
                    e.hedged += parse_i128(amount)?;
                    e.hedged_legs += 1;
                }
            }
        }
        Ok(out)
    }

    pub fn fee_report(&self) -> Result<FeeReport> {
        let mut r = FeeReport {
            trades: self.fixture.trades.len(),
            ..FeeReport::default()
        };
        // Performed amounts per trade leg, 18 dec.
        let mut performed: BTreeMap<(usize, LegRole), i128> = BTreeMap::new();
        for (tx, receipt) in self.plan.iter().zip(&self.receipts) {
            if !tx.reverts && matches!(tx.role, LegRole::Deposit | LegRole::Fill) {
                performed.insert(
                    (tx.trade, tx.role),
                    to_fixed18(u256_to_i128(tx.amount)?, tx.decimals)?,
                );
            }
            if tx.from == Role::Solver {
                *r.fleet_gas.entry(tx.chain_id).or_default() += fee_i128(receipt)?;
            }
        }
        for (index, trade) in self.fixture.trades.iter().enumerate() {
            if trade.user_in.id.is_some() && trade.user_in.id == trade.user_out.id {
                r.same_currency += 1;
                if let Some(fee) = &trade.relayer_fee {
                    let diff =
                        parse_i128(&trade.user_in.amount)? - parse_i128(&trade.user_out.amount)?;
                    if parse_i128(fee)? == diff {
                        r.relayer_fee_identity += 1;
                    }
                }
            }
            if let (Some(fee), Some(id)) = (&trade.relayer_fee, &trade.user_out.id) {
                if trade.status == "success" {
                    *r.relayer_fees.entry(id.clone()).or_default() += parse_i128(fee)?;
                }
            }
            if let Some(fees) = &trade.fees {
                if let Some(id) = &fees.currency.id {
                    let bucket = r.fee_components.entry(id.clone()).or_default();
                    for (name, value) in [
                        ("gas", &fees.gas),
                        ("fixed", &fees.fixed),
                        ("price", &fees.price),
                        ("app_fee", &fees.app_fee),
                        ("gateway_fee", &fees.gateway_fee),
                        ("platform_fee", &fees.platform_fee),
                    ] {
                        if let Some(value) = value {
                            *bucket.entry(name).or_default() += parse_i128(value)?;
                        }
                    }
                }
                let app_fee = fees
                    .app_fee
                    .as_deref()
                    .map(parse_i128)
                    .transpose()?
                    .unwrap_or(0);
                if app_fee > 0 {
                    r.with_app_fee += 1;
                    if trade.hedges.iter().any(|h| h.action == "internal_hedge") {
                        r.app_fee_with_internal_hedge += 1;
                    }
                }
            }
            for tx in trade
                .out_txs
                .iter()
                .filter(|t| t.status.as_deref() != Some("failure"))
            {
                if let Some(gas) = &tx.gas_fee {
                    *r.real_gas.entry(tx.chain_id).or_default() += parse_i128(gas)?;
                }
            }
            if let Some(hedge) = trade.hedges.iter().find(|h| h.action == "hedge") {
                r.hedged += 1;
                let legs: BTreeMap<&str, i128> = BTreeMap::from([
                    (hedge.token0.as_str(), parse_i128(&hedge.token0_amount)?),
                    (hedge.token1.as_str(), parse_i128(&hedge.token1_amount)?),
                ]);
                let recv = trade
                    .solver_recv
                    .id
                    .as_deref()
                    .and_then(|id| legs.get(id).copied());
                let pay = trade
                    .solver_pay
                    .id
                    .as_deref()
                    .and_then(|id| legs.get(id).copied());
                if recv.is_some() && pay.is_some() {
                    r.hedge_ids_matched += 1;
                }
                if let (Some(hedged), Some(done)) =
                    (recv, performed.get(&(index, LegRole::Deposit)))
                {
                    if hedged == *done {
                        r.hedge_recv_exact += 1;
                    } else {
                        r.hedge_recv_off
                            .push((trade.request_id.clone(), hedged - done));
                    }
                }
                if let (Some(hedged), Some(done)) = (pay, performed.get(&(index, LegRole::Fill))) {
                    if hedged == -*done {
                        r.hedge_pay_exact += 1;
                    } else {
                        r.hedge_pay_off
                            .push((trade.request_id.clone(), hedged + done));
                    }
                }
            }
        }
        Ok(r)
    }

    pub fn exposure_table(exposure: &BTreeMap<String, Exposure>) -> String {
        let mut rows: Vec<(&String, &Exposure)> = exposure.iter().collect();
        rows.sort_by_key(|(_, e)| Reverse(e.net().unsigned_abs()));
        let mut out = String::from(
            "solver exposure per currency id (18-decimal fixed point, like accumulation buckets):\n",
        );
        out.push_str(&format!(
            "  {:<12} {:>6} {:>32} {:>32} {:>32} {:>32} {:>6}\n",
            "currency", "trades", "received", "paid", "net exposure", "Σ hedges", "legs"
        ));
        for (id, e) in rows {
            out.push_str(&format!(
                "  {:<12} {:>6} {:>32} {:>32} {:>32} {:>32} {:>6}\n",
                id,
                e.trades,
                human(e.received, 18),
                human(e.paid, 18),
                human(e.net(), 18),
                human(e.hedged, 18),
                e.hedged_legs
            ));
        }
        out
    }

    pub fn pair_table(&self) -> Result<String> {
        let mut pairs: BTreeMap<(String, String), (usize, i128, i128)> = BTreeMap::new();
        for (index, trade) in self.fixture.trades.iter().enumerate() {
            let key = (
                trade
                    .solver_recv
                    .id
                    .clone()
                    .unwrap_or_else(|| trade.solver_recv.symbol.clone()),
                trade
                    .solver_pay
                    .id
                    .clone()
                    .unwrap_or_else(|| trade.solver_pay.symbol.clone()),
            );
            let entry = pairs.entry(key).or_default();
            entry.0 += 1;
            for tx in self
                .plan
                .iter()
                .filter(|tx| tx.trade == index && !tx.reverts)
            {
                let fixed = to_fixed18(u256_to_i128(tx.amount)?, tx.decimals)?;
                match tx.role {
                    LegRole::Deposit => entry.1 += fixed,
                    LegRole::Fill => entry.2 += fixed,
                    _ => {}
                }
            }
        }
        let mut rows: Vec<_> = pairs.into_iter().collect();
        rows.sort_by_key(|(_, (n, _, _))| Reverse(*n));
        let mut out =
            String::from("pairs replayed (solver receives → solver pays, 18-dec totals):\n");
        for ((recv, pay), (n, r, p)) in rows {
            out.push_str(&format!(
                "  {:<10} → {:<10} {:>5}  recv {:>30}  pay {:>30}\n",
                recv,
                pay,
                n,
                human(r, 18),
                human(p, 18)
            ));
        }
        Ok(out)
    }
}

impl FeeReport {
    pub fn table(&self, chains: &[&Chain]) -> String {
        let mut out = format!(
            "fees: {} trades; {} same-currency bridges, {} of them with relayerFee == user_in − user_out; \
             {} hedged, {} with both hedge legs on the solver-side currency ids; \
             hedge == performed amount on {} receive legs and {} pay legs ({} / {} off); \
             {} trades with an app fee, {} of them with an internal_hedge\n",
            self.trades,
            self.same_currency,
            self.relayer_fee_identity,
            self.hedged,
            self.hedge_ids_matched,
            self.hedge_recv_exact,
            self.hedge_pay_exact,
            self.hedge_recv_off.len(),
            self.hedge_pay_off.len(),
            self.with_app_fee,
            self.app_fee_with_internal_hedge
        );
        out.push_str("  relayer fees collected per currency id (base units of that currency):\n");
        for (id, fee) in &self.relayer_fees {
            out.push_str(&format!("    {id:<12} {fee}\n"));
        }
        out.push_str("  feesV2.actual components per fee currency id (base units):\n");
        for (id, comps) in &self.fee_components {
            out.push_str(&format!("    {id:<12} {comps:?}\n"));
        }
        out.push_str(
            "  gas paid by the solver: fleet (our receipts) vs real fills, per chain, native wei:\n",
        );
        let chain_ids: BTreeSet<u64> = self
            .fleet_gas
            .keys()
            .chain(self.real_gas.keys())
            .copied()
            .collect();
        for id in chain_ids {
            let name = chains
                .iter()
                .find(|c| c.chain_id == id)
                .map_or("?", |c| c.venue.as_str());
            out.push_str(&format!(
                "    {:<22} fleet {:>28} real {:>28}\n",
                name,
                self.fleet_gas.get(&id).copied().unwrap_or(0),
                self.real_gas.get(&id).copied().unwrap_or(0)
            ));
        }
        out
    }
}

pub fn holding_table(chains: &[&Chain], totals: &BTreeMap<(Address, AssetId), i128>) -> String {
    let mut out = String::from("net solver movement per holding from the replay:\n");
    for ((wallet, asset), delta) in totals {
        let chain = chains.iter().find(|c| c.chain_id == asset.chain_id);
        let (label, decimals) = match chain {
            None => ("?".to_string(), 18),
            Some(c) => {
                if asset == &c.native() {
                    (format!("{}:{} (native)", c.venue, c.native_symbol), 18)
                } else {
                    c.tokens
                        .iter()
                        .find(|t| asset == &c.asset(t.address))
                        .map_or_else(
                            || (format!("{}:?", c.venue), 18),
                            |t| (format!("{}:{}", c.venue, t.symbol), u32::from(t.decimals)),
                        )
                }
            }
        };
        out.push_str(&format!(
            "  {label:<28} {wallet} {:>34}\n",
            human(*delta, decimals)
        ));
    }
    out
}

/// Raw units → fixed-scale decimal text (`1500000` at 6 → `1.500000`).
pub fn human(raw: i128, decimals: u32) -> String {
    let sign = if raw < 0 { "-" } else { "" };
    let digits = raw.unsigned_abs().to_string();
    let scale = decimals as usize;
    if scale == 0 {
        return format!("{sign}{digits}");
    }
    let padded = if digits.len() <= scale {
        format!("{}{digits}", "0".repeat(scale + 1 - digits.len()))
    } else {
        digits
    };
    let (int, frac) = padded.split_at(padded.len() - scale);
    format!("{sign}{int}.{frac}")
}
