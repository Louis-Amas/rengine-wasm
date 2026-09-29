//! Expected inventory accounting, matching Solver's liquidity operation contract.
//! This book is independent of chain movements and the observed-exposure reset.
use crate::Timestamp;
use anyhow::{ensure, Context, Result};
use borsh::{BorshDeserialize, BorshSerialize};
use im::{OrdMap, OrdSet};
use num_bigint::BigInt;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    str::FromStr,
};

/// Signed integer strings at 18 decimals. No Decimal/f64 narrowing is allowed.
pub fn integer(value: &str) -> Result<BigInt> {
    let digits = value.strip_prefix('-').unwrap_or(value);
    ensure!(
        !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()),
        "expected integral amount"
    );
    ensure!(
        digits.trim_start_matches('0').len() <= 78,
        "amount exceeds NUMERIC(78)"
    );
    BigInt::from_str(value).context("invalid ledger amount")
}

pub fn scale_to_18(raw: &str, decimals: u8) -> Result<String> {
    let value = integer(raw)?;
    let power = BigInt::from(10).pow(u32::from(decimals.abs_diff(18)));
    let scaled = if decimals > 18 {
        value / power
    } else {
        value * power
    };
    let text = scaled.to_string();
    integer(&text)?;
    Ok(text)
}

pub fn operation_id(parts: &[&str]) -> String {
    let namespace = uuid::Uuid::from_u128(0x1b671a6440d5491e99b0da01ff1f3341);
    uuid::Uuid::new_v5(&namespace, parts.join(":").as_bytes()).to_string()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationKind {
    RequestHedge,
    RequestRollback,
    Settlement,
    Trade,
    Rebalance,
    Bridge,
    Gas,
    Fee,
    Funding,
    Manual,
    Correction,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryRole {
    Principal,
    Fee,
    Gas,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
#[serde(rename_all = "camelCase")]
pub struct Leg {
    pub role: EntryRole,
    pub asset: String,
    pub chain_id: u64,
    pub amount: String,
    #[serde(default)]
    pub correction_of: Option<u64>,
    #[serde(default)]
    pub asset_decimals: Option<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
#[serde(rename_all = "camelCase")]
pub struct Operation {
    pub operation_id: String,
    pub operation_kind: OperationKind,
    pub source_id: String,
    pub legs: Vec<Leg>,
}

impl Operation {
    fn canonicalize(&mut self) -> Result<()> {
        self.operation_id = uuid::Uuid::parse_str(&self.operation_id)?.to_string();
        ensure!(
            !self.source_id.is_empty() && !self.legs.is_empty(),
            "operation needs a source and legs"
        );
        for leg in &mut self.legs {
            ensure!(
                leg.chain_id > 0 && leg.chain_id <= i32::MAX as u64,
                "invalid ledger chain id"
            );
            ensure!(!leg.asset.trim().is_empty(), "empty currency id");
            leg.asset = leg.asset.to_lowercase();
            leg.amount = integer(&leg.amount)?.to_string();
        }
        Ok(())
    }

    /// Metadata/registration hints do not participate in Solver's payload hash.
    fn same_payload(&self, other: &Self) -> bool {
        self.operation_kind == other.operation_kind
            && self.source_id == other.source_id
            && self.legs.len() == other.legs.len()
            && self.legs.iter().zip(&other.legs).all(|(a, b)| {
                a.role == b.role
                    && a.asset == b.asset
                    && a.chain_id == b.chain_id
                    && a.amount == b.amount
                    && a.correction_of == b.correction_of
            })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
#[serde(tag = "action", rename_all = "kebab-case")]
pub enum Command {
    Record {
        params: Operation,
    },
    #[serde(rename_all = "camelCase")]
    RollbackRequest {
        request_id: String,
    },
    /// Actual settlement amounts in leg order. Drift is appended, never rewritten.
    #[serde(rename_all = "camelCase")]
    Settle {
        operation_id: String,
        amounts: Vec<String>,
    },
    #[serde(rename_all = "camelCase")]
    Release {
        operation_id: String,
    },
    /// Used when a cancelled trade's expected write has not arrived yet.
    #[serde(rename_all = "camelCase")]
    Void {
        operation_id: String,
    },
    #[serde(rename_all = "camelCase")]
    RequestStatus {
        request_id: String,
        status: String,
        updated_at: Timestamp,
    },
    ChainSettlement {
        command: super::settlement::Command,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedOperation {
    pub operation: Operation,
    pub entry_ids: Vec<u64>,
    pub voided: bool,
    pub settled_amounts: Option<Vec<String>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Book {
    #[serde(default)]
    pub settlement: super::settlement::Book,
    pub operations: OrdMap<String, RecordedOperation>,
    pub rolled_back_requests: OrdSet<String>,
    pub voided_ids: OrdSet<String>,
    pub request_statuses: OrdMap<String, (String, Timestamp)>,
    /// Persistent maps let validation branch without copying the full history.
    pub by_source: OrdMap<String, OrdSet<String>>,
    pub chain_balances: OrdMap<String, OrdMap<u64, String>>,
    pub global_balances: OrdMap<String, String>,
    /// Ordered, durable local journal sequence. Source offsets commit with it.
    pub sequence: u64,
    pub last_entry_id: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalRecord {
    pub sequence: u64,
    pub command: Command,
}

impl Book {
    /// Validate a complete command before publishing any state changes.
    pub fn apply(&mut self, command: Command) -> Result<Option<JournalRecord>> {
        let mut next = self.clone();
        next.apply_inner(command.clone())?;
        if next.operations.ptr_eq(&self.operations)
            && next.rolled_back_requests.ptr_eq(&self.rolled_back_requests)
            && next.voided_ids.ptr_eq(&self.voided_ids)
            && next.request_statuses.ptr_eq(&self.request_statuses)
            && next
                .settlement
                .operations
                .ptr_eq(&self.settlement.operations)
        {
            return Ok(None);
        }
        next.sequence = self
            .sequence
            .checked_add(1)
            .context("journal sequence overflow")?;
        let record = JournalRecord {
            sequence: next.sequence,
            command,
        };
        *self = next;
        Ok(Some(record))
    }

    pub fn restore(&mut self, record: JournalRecord) -> Result<()> {
        ensure!(
            Some(record.sequence) == self.sequence.checked_add(1),
            "liquidity journal sequence gap"
        );
        let applied = self
            .apply(record.command)?
            .context("duplicate journal command")?;
        ensure!(
            applied.sequence == record.sequence,
            "liquidity journal sequence mismatch"
        );
        Ok(())
    }

    fn record(&mut self, mut operation: Operation) -> Result<()> {
        operation.canonicalize()?;
        let id = operation.operation_id.clone();
        if self.voided_ids.contains(&id) {
            return Ok(());
        }
        if let Some(old) = self.operations.get(&id) {
            ensure!(
                old.voided || old.operation.same_payload(&operation),
                "conflicting operation payload: {id}"
            );
            return Ok(());
        }
        let voided = operation.operation_kind == OperationKind::RequestHedge
            && self.rolled_back_requests.contains(&operation.source_id);
        let settled_amounts = matches!(
            operation.operation_kind,
            OperationKind::Funding
                | OperationKind::Manual
                | OperationKind::Correction
                | OperationKind::RequestRollback
        )
        .then(|| operation.legs.iter().map(|l| l.amount.clone()).collect());
        let settled_amounts = if operation.operation_kind == OperationKind::RequestHedge
            && self
                .request_statuses
                .get(&operation.source_id)
                .is_some_and(|(s, _)| matches!(s.as_str(), "success" | "fallback"))
        {
            Some(operation.legs.iter().map(|l| l.amount.clone()).collect())
        } else {
            settled_amounts
        };
        let mut entry_ids = Vec::new();
        if !voided {
            for leg in &operation.legs {
                if let Some(entry) = leg.correction_of {
                    ensure!(
                        entry > 0 && entry <= self.last_entry_id,
                        "correction references an unknown journal entry"
                    );
                }
                self.last_entry_id = self
                    .last_entry_id
                    .checked_add(1)
                    .context("entry id overflow")?;
                entry_ids.push(self.last_entry_id);
            }
        }
        if !voided {
            let mut deltas = BTreeMap::<(String, u64), BigInt>::new();
            let mut global = BTreeMap::<String, BigInt>::new();
            for leg in &operation.legs {
                *deltas.entry((leg.asset.clone(), leg.chain_id)).or_default() +=
                    integer(&leg.amount)?;
                *global.entry(leg.asset.clone()).or_default() += integer(&leg.amount)?;
            }
            for ((asset, chain), delta) in deltas {
                let mut balances = self.chain_balances.get(&asset).cloned().unwrap_or_default();
                let previous = balances
                    .get(&chain)
                    .map(|v| integer(v))
                    .transpose()?
                    .unwrap_or_default();
                let next = (previous + delta).to_string();
                integer(&next)?;
                balances.insert(chain, next);
                self.chain_balances.insert(asset, balances);
            }
            for (asset, delta) in global {
                let previous = self
                    .global_balances
                    .get(&asset)
                    .map(|v| integer(v))
                    .transpose()?
                    .unwrap_or_default();
                let next = (previous + delta).to_string();
                integer(&next)?;
                self.global_balances.insert(asset, next);
            }
        }
        let mut ids = self
            .by_source
            .get(&operation.source_id)
            .cloned()
            .unwrap_or_default();
        ids.insert(id.clone());
        self.by_source.insert(operation.source_id.clone(), ids);
        self.operations.insert(
            id,
            RecordedOperation {
                operation,
                entry_ids,
                voided,
                settled_amounts,
            },
        );
        Ok(())
    }

    fn apply_inner(&mut self, command: Command) -> Result<()> {
        match command {
            Command::ChainSettlement { command } => self.settlement.apply(command),
            Command::RequestStatus {
                request_id,
                status,
                updated_at,
            } => {
                if self
                    .request_statuses
                    .get(&request_id)
                    .is_some_and(|(_, at)| *at >= updated_at)
                {
                    return Ok(());
                }
                self.request_statuses
                    .insert(request_id.clone(), (status.clone(), updated_at));
                self.reconcile_request(&request_id, &status)?;
                Ok(())
            }
            Command::Record { params } => self.record(params),
            Command::RollbackRequest { request_id } => {
                ensure!(!request_id.is_empty(), "empty request id");
                if self.rolled_back_requests.contains(&request_id) {
                    return Ok(());
                }
                self.rolled_back_requests.insert(request_id.clone());
                let originals: Vec<_> = self
                    .by_source
                    .get(&request_id)
                    .into_iter()
                    .flat_map(|ids| ids.iter())
                    .filter_map(|id| self.operations.get(id))
                    .filter(|r| {
                        !r.voided
                            && r.operation.operation_kind == OperationKind::RequestHedge
                            && r.operation.source_id == request_id
                    })
                    .map(|r| r.operation.clone())
                    .collect();
                for original in originals {
                    let id =
                        operation_id(&["request_rollback", &request_id, &original.operation_id]);
                    let legs = original
                        .legs
                        .iter()
                        .map(|l| {
                            Ok(Leg {
                                amount: (-integer(&l.amount)?).to_string(),
                                correction_of: None,
                                ..l.clone()
                            })
                        })
                        .collect::<Result<_>>()?;
                    self.record(Operation {
                        operation_id: id,
                        operation_kind: OperationKind::RequestRollback,
                        source_id: request_id.clone(),
                        legs,
                    })?;
                    self.operations
                        .get_mut(&original.operation_id)
                        .unwrap()
                        .settled_amounts =
                        Some(original.legs.iter().map(|l| l.amount.clone()).collect());
                }
                Ok(())
            }
            Command::Settle {
                operation_id: id,
                amounts,
            } => {
                let original = self
                    .operations
                    .get(&id)
                    .context("settlement for unknown operation")?
                    .clone();
                ensure!(!original.voided, "cannot settle a voided operation");
                ensure!(
                    amounts.len() == original.operation.legs.len(),
                    "settlement leg count mismatch"
                );
                let amounts = amounts
                    .iter()
                    .map(|a| Ok(integer(a)?.to_string()))
                    .collect::<Result<Vec<_>>>()?;
                if original.operation.operation_kind == OperationKind::RequestHedge {
                    ensure!(original.operation.legs.iter().zip(&amounts).all(|(l,a)| l.amount == *a),
                        "request reconciliation settles at expected; use an explicit correction operation for drift");
                }
                if let Some(old) = &original.settled_amounts {
                    ensure!(*old == amounts, "conflicting settlement");
                    return Ok(());
                }
                let mut corrections = Vec::new();
                for ((leg, entry_id), actual) in original
                    .operation
                    .legs
                    .iter()
                    .zip(&original.entry_ids)
                    .zip(&amounts)
                {
                    if matches!(
                        original.operation.operation_kind,
                        OperationKind::Settlement | OperationKind::Trade
                    ) && integer(&leg.amount)? < BigInt::from(0)
                    {
                        ensure!(
                            leg.amount == *actual,
                            "settlement spent leg remains at expected"
                        );
                    }
                    let drift = integer(actual)? - integer(&leg.amount)?;
                    if drift != BigInt::from(0) {
                        corrections.push(Leg {
                            amount: drift.to_string(),
                            correction_of: Some(*entry_id),
                            ..leg.clone()
                        });
                    }
                }
                if !corrections.is_empty() {
                    self.record(Operation {
                        operation_id: operation_id(&[
                            "trade-correction",
                            &original.operation.source_id,
                        ]),
                        operation_kind: OperationKind::Correction,
                        source_id: original.operation.source_id.clone(),
                        legs: corrections,
                    })?;
                }
                self.operations.get_mut(&id).unwrap().settled_amounts = Some(amounts);
                Ok(())
            }
            Command::Release { operation_id: id } => {
                let id = uuid::Uuid::parse_str(&id)?.to_string();
                if !self.operations.contains_key(&id) {
                    if !self.voided_ids.contains(&id) {
                        self.voided_ids.insert(id);
                    }
                    return Ok(());
                }
                let original = self.operations[&id].clone();
                ensure!(
                    matches!(
                        original.operation.operation_kind,
                        OperationKind::Settlement | OperationKind::Trade
                    ),
                    "release is only valid for an unexecuted settlement or trade"
                );
                if original.voided {
                    return Ok(());
                }
                let zeros = vec!["0".to_string(); original.operation.legs.len()];
                if let Some(settled) = &original.settled_amounts {
                    ensure!(*settled == zeros, "cannot release a settled trade");
                    return Ok(());
                }
                let legs = original
                    .operation
                    .legs
                    .iter()
                    .zip(&original.entry_ids)
                    .map(|(leg, entry)| {
                        Ok(Leg {
                            amount: (-integer(&leg.amount)?).to_string(),
                            correction_of: Some(*entry),
                            ..leg.clone()
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
                self.record(Operation {
                    operation_id: operation_id(&["trade-release", &original.operation.source_id]),
                    operation_kind: OperationKind::Correction,
                    source_id: original.operation.source_id,
                    legs,
                })?;
                self.operations.get_mut(&id).unwrap().settled_amounts = Some(zeros);
                Ok(())
            }
            Command::Void { operation_id: id } => {
                let id = uuid::Uuid::parse_str(&id)?.to_string();
                ensure!(
                    !self.operations.contains_key(&id),
                    "cannot void a recorded operation; release it"
                );
                if !self.voided_ids.contains(&id) {
                    self.voided_ids.insert(id);
                }
                Ok(())
            }
        }
    }

    /// Requests settle at expected amounts, exactly as the selected Solver branch.
    pub fn reconcile_request(
        &mut self,
        request_id: &str,
        status: &str,
    ) -> Result<Vec<JournalRecord>> {
        if status == "failure" {
            return Ok(self
                .apply(Command::RollbackRequest {
                    request_id: request_id.into(),
                })?
                .into_iter()
                .collect());
        }
        if !matches!(status, "success" | "fallback") {
            return Ok(Vec::new());
        }
        let commands: Vec<_> = self
            .by_source
            .get(request_id)
            .into_iter()
            .flat_map(|ids| ids.iter())
            .filter_map(|id| self.operations.get(id))
            .filter(|r| {
                !r.voided
                    && r.settled_amounts.is_none()
                    && r.operation.operation_kind == OperationKind::RequestHedge
                    && r.operation.source_id == request_id
            })
            .map(|r| Command::Settle {
                operation_id: r.operation.operation_id.clone(),
                amounts: r.operation.legs.iter().map(|l| l.amount.clone()).collect(),
            })
            .collect();
        let mut records = Vec::new();
        for command in commands {
            records.extend(self.apply(command)?);
        }
        Ok(records)
    }

    pub fn positions(&self) -> Result<BTreeMap<(String, u64), String>> {
        Ok(self
            .chain_balances
            .iter()
            .flat_map(|(asset, chains)| {
                chains
                    .iter()
                    .map(move |(chain, amount)| ((asset.clone(), *chain), amount.clone()))
            })
            .collect())
    }
}

/// Per-chain production inventory targets are intentionally distinct from global
/// ledger targets. A missing target is unknown, never an implicit zero.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
pub struct Target {
    pub asset: String,
    pub chain_id: Option<u64>,
    pub amount: String,
    pub source: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
pub struct TargetSnapshot {
    pub targets: Vec<Target>,
    pub observed_at: Timestamp,
    pub expires_at: Timestamp,
}

/// A configured target whose units cannot safely be resolved. Never treated as zero.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
pub struct UnresolvedTarget {
    pub asset: String,
    pub chain_id: Option<u64>,
    pub raw_amount: String,
    pub source: String,
    pub reason: String,
}

/// Runtime-only poll result; the persisted legacy TargetSnapshot format is unchanged.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
pub struct TargetPollSnapshot {
    pub snapshot: TargetSnapshot,
    pub unresolved: Vec<UnresolvedTarget>,
}

impl From<TargetSnapshot> for TargetPollSnapshot {
    fn from(snapshot: TargetSnapshot) -> Self {
        Self {
            snapshot,
            unresolved: Vec::new(),
        }
    }
}

impl TargetSnapshot {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.expires_at > self.observed_at, "invalid target expiry");
        let mut keys = BTreeSet::new();
        for t in &self.targets {
            ensure!(
                !t.asset.is_empty() && t.asset == t.asset.to_lowercase(),
                "invalid target currency id"
            );
            ensure!(keys.insert((&t.asset, t.chain_id)), "duplicate target");
            integer(&t.amount)?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, BorshSerialize, BorshDeserialize)]
pub struct Position {
    pub asset: String,
    pub chain_id: Option<u64>,
    pub amount: String,
    pub target_amount: Option<String>,
    pub deviation: Option<String>,
    pub target_source: Option<String>,
    pub risk_group: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, BorshSerialize, BorshDeserialize)]
pub struct RiskGroup {
    pub risk_group: String,
    pub deviation: Option<String>,
    pub missing_targets: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, BorshSerialize, BorshDeserialize)]
pub struct Exposure {
    pub scale_decimals: u8,
    pub operations: usize,
    pub unreconciled_operations: usize,
    pub positions: Vec<Position>,
    pub chain_positions: Vec<Position>,
    pub risk_groups: Vec<RiskGroup>,
    pub targets_fresh: bool,
    pub complete: bool,
    pub caveats: Vec<String>,
}

fn risk_group(asset: &str) -> &str {
    match asset {
        "weth" => "eth",
        "wsol" => "sol",
        _ => asset,
    }
}

impl Book {
    pub fn exposure(
        &self,
        snapshot: Option<&TargetSnapshot>,
        now: Timestamp,
        source_healthy: bool,
    ) -> Result<Exposure> {
        if let Some(snapshot) = snapshot {
            snapshot.validate()?;
        }
        let fresh = snapshot.is_some_and(|s| s.observed_at <= now && now < s.expires_at);
        let targets: BTreeMap<_, _> = snapshot
            .into_iter()
            .flat_map(|s| &s.targets)
            .map(|t| ((t.asset.clone(), t.chain_id), t))
            .collect();
        let chains = self.positions()?;
        let mut global = BTreeMap::<String, BigInt>::new();
        for ((asset, _), value) in &chains {
            *global.entry(asset.clone()).or_default() += integer(value)?;
        }
        // Include explicit target-only currencies and chains (zero book holding).
        let mut chain_keys: BTreeSet<_> = chains.keys().cloned().collect();
        for (asset, chain) in targets.keys() {
            if let Some(chain) = chain {
                chain_keys.insert((asset.clone(), *chain));
            } else {
                global.entry(asset.clone()).or_default();
            }
        }
        let make = |asset: String, chain_id: Option<u64>, amount: String| -> Result<Position> {
            let target = targets
                .get(&(asset.clone(), chain_id))
                .copied()
                .filter(|_| fresh);
            Ok(Position {
                risk_group: risk_group(&asset).into(),
                asset,
                chain_id,
                target_amount: target.map(|t| t.amount.clone()),
                deviation: target
                    .map(|t| -> Result<String> {
                        Ok((integer(&amount)? - integer(&t.amount)?).to_string())
                    })
                    .transpose()?,
                target_source: target.map(|t| t.source.clone()),
                amount,
            })
        };
        let positions = global
            .into_iter()
            .map(|(a, v)| make(a, None, v.to_string()))
            .collect::<Result<Vec<_>>>()?;
        let chain_positions = chain_keys
            .into_iter()
            .map(|(a, c)| {
                let value = chains
                    .get(&(a.clone(), c))
                    .cloned()
                    .unwrap_or_else(|| "0".into());
                make(a, Some(c), value)
            })
            .collect::<Result<Vec<_>>>()?;
        let mut groups = BTreeMap::<String, (BigInt, Vec<String>)>::new();
        for p in &positions {
            let (total, missing) = groups.entry(p.risk_group.clone()).or_default();
            if let Some(d) = &p.deviation {
                *total += integer(d)?;
            } else {
                missing.push(p.asset.clone());
            }
        }
        let risk_groups: Vec<_> = groups
            .into_iter()
            .map(|(g, (d, m))| RiskGroup {
                risk_group: g,
                deviation: m.is_empty().then(|| d.to_string()),
                missing_targets: m,
            })
            .collect();
        let mut caveats = Vec::new();
        if !source_healthy {
            caveats.push("Canonical operation feed is absent, stale or incomplete".into());
        }
        if !fresh {
            caveats.push("Targets are absent or expired".into());
        }
        if risk_groups.iter().any(|g| !g.missing_targets.is_empty()) {
            caveats.push("Global targets are missing; per-chain inventory targets are not global hedge targets".into());
        }
        Ok(Exposure {
            scale_decimals: 18,
            operations: self.operations.len(),
            unreconciled_operations: self
                .operations
                .values()
                .filter(|r| !r.voided && r.settled_amounts.is_none())
                .count(),
            positions,
            chain_positions,
            risk_groups,
            targets_fresh: fresh,
            complete: caveats.is_empty(),
            caveats,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn leg(asset: &str, chain_id: u64, amount: &str) -> Leg {
        Leg {
            role: EntryRole::Principal,
            asset: asset.into(),
            chain_id,
            amount: amount.into(),
            correction_of: None,
            asset_decimals: Some(18),
        }
    }
    fn conversion() -> Operation {
        Operation {
            operation_id: operation_id(&["request_hedge", "req-1", "solve"]),
            operation_kind: OperationKind::RequestHedge,
            source_id: "req-1".into(),
            legs: vec![
                leg("eth", 1, "1000000000000000000"),
                leg("usdc", 10, "-3000000000000000000000"),
            ],
        }
    }
    fn record(book: &mut Book, operation: Operation) -> Option<JournalRecord> {
        book.apply(Command::Record { params: operation }).unwrap()
    }
    fn position(book: &Book, asset: &str, chain: u64) -> String {
        book.positions()
            .unwrap()
            .get(&(asset.into(), chain))
            .cloned()
            .unwrap_or_else(|| "0".into())
    }
    #[test]
    fn solver_ids_scales_and_large_amounts_match_without_float_or_decimal_narrowing() {
        assert_eq!(
            conversion().operation_id,
            "6c0e56f6-1899-555c-970b-e6c55829fdae"
        );
        assert_eq!(scale_to_18("1234567", 6).unwrap(), "1234567000000000000");
        assert_eq!(
            scale_to_18("-123456789012345678901", 20).unwrap(),
            "-1234567890123456789"
        );
        assert!(integer(&"9".repeat(78)).is_ok());
        assert!(integer(&"9".repeat(79)).is_err());
        assert!(integer("1.0").is_err());
        assert!(integer("1e18").is_err());
    }
    #[test]
    fn expected_legs_are_atomic_replayed_once_and_conflicts_leave_book_unchanged() {
        let mut book = Book::default();
        let operation = conversion();
        record(&mut book, operation.clone());
        assert_eq!(position(&book, "eth", 1), "1000000000000000000");
        assert_eq!(position(&book, "usdc", 10), "-3000000000000000000000");
        assert!(record(&mut book, operation.clone()).is_none());
        let before = book.clone();
        let mut changed = operation;
        changed.legs[1].amount = "-1".into();
        assert!(book.apply(Command::Record { params: changed }).is_err());
        assert_eq!(book, before);
        let view = book.exposure(None, Timestamp::now(), false).unwrap();
        assert_eq!(view.unreconciled_operations, 1);
        assert!(!view.complete);
        assert_eq!(
            view.positions.len(),
            2,
            "stale input retains known positions"
        );
    }
    #[test]
    fn rollback_before_and_after_record_prevents_late_exposure_and_survives_journal_replay() {
        for before_record in [false, true] {
            let mut book = Book::default();
            let mut journal = Vec::new();
            let operation = Command::Record {
                params: conversion(),
            };
            let rollback = Command::RollbackRequest {
                request_id: "req-1".into(),
            };
            let commands = if before_record {
                vec![rollback.clone(), operation.clone()]
            } else {
                vec![operation.clone(), rollback.clone()]
            };
            for command in commands {
                journal.extend(book.apply(command).unwrap());
            }
            assert!(book.apply(operation).unwrap().is_none());
            assert!(book.apply(rollback).unwrap().is_none());
            assert_eq!(position(&book, "eth", 1), "0");
            assert_eq!(position(&book, "usdc", 10), "0");
            let mut restored = Book::default();
            for record in journal {
                restored.restore(record).unwrap();
            }
            assert_eq!(book, restored);
        }
    }
    #[test]
    fn successful_requests_settle_at_expected_even_when_status_arrives_first() {
        for status_first in [false, true] {
            let mut book = Book::default();
            let status = Command::RequestStatus {
                request_id: "req-1".into(),
                status: "success".into(),
                updated_at: Timestamp::now(),
            };
            let operation = Command::Record {
                params: conversion(),
            };
            let commands = if status_first {
                vec![status, operation]
            } else {
                vec![operation, status]
            };
            let journal: Vec<_> = commands
                .into_iter()
                .filter_map(|c| book.apply(c).unwrap())
                .collect();
            assert_eq!(
                book.operations[&conversion().operation_id].settled_amounts,
                Some(vec![
                    "1000000000000000000".into(),
                    "-3000000000000000000000".into()
                ])
            );
            let mut restored = Book::default();
            for r in journal {
                restored.restore(r).unwrap();
            }
            assert_eq!(restored, book);
        }
    }
    #[test]
    fn settlement_correction_and_release_do_not_rewrite_expected_legs() {
        let mut book = Book::default();
        let mut operation = conversion();
        operation.operation_kind = OperationKind::Settlement;
        let id = operation.operation_id.clone();
        record(&mut book, operation.clone());
        let settle = Command::Settle {
            operation_id: id.clone(),
            amounts: vec![
                "900000000000000000".into(),
                "-3000000000000000000000".into(),
            ],
        };
        book.apply(settle.clone()).unwrap();
        assert!(book.apply(settle).unwrap().is_none());
        assert_eq!(book.operations[&id].operation, operation);
        assert_eq!(book.operations.len(), 2);
        assert_eq!(position(&book, "eth", 1), "900000000000000000");
        assert!(
            book.apply(Command::Release {
                operation_id: id.clone()
            })
            .is_err(),
            "cannot release an already settled trade"
        );
        let mut pending = Book::default();
        record(&mut pending, operation);
        let release = Command::Release {
            operation_id: id.clone(),
        };
        pending.apply(release.clone()).unwrap();
        assert!(pending.apply(release.clone()).unwrap().is_none());
        assert_eq!(position(&pending, "eth", 1), "0");
        let mut delayed = Book::default();
        delayed.apply(release.clone()).unwrap();
        assert!(delayed.apply(release).unwrap().is_none());
        assert!(record(&mut delayed, book.operations[&id].operation.clone()).is_none());
        assert!(delayed.positions().unwrap().is_empty());
    }
    #[test]
    fn overflow_in_either_leg_rejects_whole_operation() {
        let mut book = Book::default();
        let mut first = conversion();
        first.legs[0].amount = "9".repeat(78);
        record(&mut book, first);
        let before = book.clone();
        let mut next = conversion();
        next.operation_id = operation_id(&["second"]);
        assert!(book.apply(Command::Record { params: next }).is_err());
        assert_eq!(book, before);
    }
    #[test]
    fn targets_and_wrapped_risk_groups_use_deviations_and_expire_without_erasing_positions() {
        let mut book = Book::default();
        let mut operation = conversion();
        operation.legs = vec![leg("eth", 1, "10"), leg("weth", 10, "-3")];
        record(&mut book, operation);
        let at = Timestamp::now();
        let later =
            (chrono::DateTime::<chrono::Utc>::from(at) + chrono::TimeDelta::seconds(10)).into();
        let snapshot = TargetSnapshot {
            observed_at: at,
            expires_at: later,
            targets: vec![
                Target {
                    asset: "eth".into(),
                    chain_id: None,
                    amount: "7".into(),
                    source: "ledger".into(),
                },
                Target {
                    asset: "weth".into(),
                    chain_id: None,
                    amount: "0".into(),
                    source: "ledger".into(),
                },
                Target {
                    asset: "usdc".into(),
                    chain_id: Some(1),
                    amount: "100".into(),
                    source: "inventory".into(),
                },
            ],
        };
        let view = book.exposure(Some(&snapshot), at, true).unwrap();
        assert!(view.complete);
        assert_eq!(view.risk_groups[0].deviation.as_deref(), Some("0"));
        assert_eq!(
            view.chain_positions
                .iter()
                .find(|p| p.asset == "usdc")
                .unwrap()
                .deviation
                .as_deref(),
            Some("-100")
        );
        let expired = book.exposure(Some(&snapshot), later, true).unwrap();
        assert!(!expired.complete);
        assert!(expired.positions.iter().all(|p| p.deviation.is_none()));
        assert_eq!(expired.positions[0].amount, "10");
        let only_chain = TargetSnapshot {
            targets: snapshot
                .targets
                .into_iter()
                .filter(|t| t.chain_id.is_some())
                .collect(),
            observed_at: at,
            expires_at: later,
        };
        assert!(book
            .exposure(Some(&only_chain), at, true)
            .unwrap()
            .risk_groups[0]
            .deviation
            .is_none());
    }
}
