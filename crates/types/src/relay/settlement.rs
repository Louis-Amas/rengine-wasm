//! Chain-only transfer settlement. Adapters provide finalized, identity-matched
//! evidence; timeouts never release inventory. Amounts use each holding's token
//! decimals, independently on either side of a transfer.
use super::{Amount, BalanceCheckpoint, HoldingKey, RelayState, TxId};
use crate::Timestamp;
use anyhow::{ensure, Context, Result};
use borsh::{BorshDeserialize, BorshSerialize};
use im::OrdMap;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
pub struct Transfer {
    pub id: String,
    pub provider: String,
    pub source: HoldingKey,
    pub destination: HoldingKey,
    pub source_amount: Amount,
    pub expected_output: Amount,
}

/// One complete leg, not a partial payment. `Credit` asserts that the provider
/// has finished delivery; a short output is recorded as drift, never guessed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    Debit,
    Credit,
    Refund,
    Reverted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
pub struct Evidence {
    /// Stable movement identity (including log/trace index), unique per chain.
    pub id: String,
    pub kind: EvidenceKind,
    pub chain_id: u64,
    pub tx: TxId,
    pub block: u64,
    pub block_hash: String,
    pub amount: Amount,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, BorshSerialize, BorshDeserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Command {
    Register {
        transfer: Transfer,
    },
    /// Persist the signed transaction identity BEFORE broadcasting. An ambiguous
    /// response is resolved using this identity, not by creating another attempt.
    Submit {
        id: String,
        tx: TxId,
    },
    Observe {
        id: String,
        evidence: Evidence,
    },
    MarkUncertain {
        id: String,
    },
    /// Only possible before a submission identity or any evidence exists.
    Cancel {
        id: String,
    },
    Invalidate {
        chain_id: u64,
        from_block: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Reserved,
    Submitted,
    InFlight,
    AwaitingDebit,
    Settled,
    Refunded,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Operation {
    pub transfer: Transfer,
    pub submission: Option<TxId>,
    pub debit: Option<Evidence>,
    pub credit: Option<Evidence>,
    pub refund: Option<Evidence>,
    pub reverted: Option<Evidence>,
    pub cancelled: bool,
    pub uncertain: bool,
}

impl Operation {
    pub fn phase(&self) -> Phase {
        if self.cancelled || self.reverted.is_some() {
            Phase::Cancelled
        } else if self.debit.is_some() {
            if self.credit.is_some() {
                Phase::Settled
            } else if self.refund.is_some() {
                Phase::Refunded
            } else {
                Phase::InFlight
            }
        } else if self.credit.is_some() || self.refund.is_some() {
            Phase::AwaitingDebit
        } else if self.submission.is_some() {
            Phase::Submitted
        } else {
            Phase::Reserved
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Book {
    pub operations: OrdMap<String, Operation>,
    /// Retain invalidated identities too: evidence cannot be reassigned to a
    /// different operation following a reorg.
    pub evidence_owners: OrdMap<String, String>,
    pub submission_owners: OrdMap<String, String>,
}

impl Book {
    pub(crate) fn apply(&mut self, command: Command) -> Result<()> {
        // The enclosing liquidity Book clones before applying; errors publish nothing.
        match command {
            Command::Register { transfer } => {
                ensure!(
                    !transfer.id.trim().is_empty() && !transfer.provider.trim().is_empty(),
                    "transfer needs an id and provider"
                );
                ensure!(
                    transfer.source != transfer.destination,
                    "identical transfer endpoints"
                );
                ensure!(
                    transfer.source.chain_id() > 0 && transfer.destination.chain_id() > 0,
                    "invalid chain id"
                );
                ensure!(
                    transfer.source_amount.is_positive() && transfer.expected_output.is_positive(),
                    "transfer amounts must be positive"
                );
                if let Some(old) = self.operations.get(&transfer.id) {
                    ensure!(old.transfer == transfer, "conflicting transfer id");
                    return Ok(());
                }
                self.operations.insert(
                    transfer.id.clone(),
                    Operation {
                        transfer,
                        submission: None,
                        debit: None,
                        credit: None,
                        refund: None,
                        reverted: None,
                        cancelled: false,
                        uncertain: false,
                    },
                );
            }
            Command::Invalidate {
                chain_id,
                from_block,
            } => {
                let affected: Vec<_> = self
                    .operations
                    .iter()
                    .filter(|(_, op)| {
                        [&op.debit, &op.credit, &op.refund, &op.reverted]
                            .into_iter()
                            .flatten()
                            .any(|e| e.chain_id == chain_id && e.block >= from_block)
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in affected {
                    let op = self.operations.get_mut(&id).unwrap();
                    for slot in [
                        &mut op.debit,
                        &mut op.credit,
                        &mut op.refund,
                        &mut op.reverted,
                    ] {
                        if slot
                            .as_ref()
                            .is_some_and(|e| e.chain_id == chain_id && e.block >= from_block)
                        {
                            *slot = None;
                        }
                    }
                    op.uncertain = true;
                }
            }
            other => {
                let id = match &other {
                    Command::Submit { id, .. }
                    | Command::Observe { id, .. }
                    | Command::MarkUncertain { id }
                    | Command::Cancel { id } => id,
                    _ => unreachable!(),
                };
                let mut op = self.operations.get(id).context("unknown transfer")?.clone();
                match other {
                    Command::Submit { tx, .. } => {
                        if let Some(old) = &op.submission {
                            ensure!(*old == tx, "resolve existing submission before retrying");
                            return Ok(());
                        }
                        ensure!(
                            op.phase() == Phase::Reserved,
                            "transfer cannot be submitted in this phase"
                        );
                        let key = format!("{}|{tx}", op.transfer.source.chain_id());
                        ensure!(
                            self.submission_owners
                                .get(&key)
                                .is_none_or(|owner| owner == &op.transfer.id),
                            "transaction already belongs to another transfer"
                        );
                        self.submission_owners.insert(key, op.transfer.id.clone());
                        op.submission = Some(tx);
                    }
                    Command::MarkUncertain { .. } => {
                        if matches!(
                            op.phase(),
                            Phase::Reserved
                                | Phase::Submitted
                                | Phase::InFlight
                                | Phase::AwaitingDebit
                        ) {
                            op.uncertain = true;
                        }
                    }
                    Command::Cancel { .. } => {
                        ensure!(
                            !op.uncertain
                                && op.submission.is_none()
                                && op.debit.is_none()
                                && op.credit.is_none()
                                && op.refund.is_none()
                                && op.reverted.is_none(),
                            "cannot cancel a submitted or observed transfer"
                        );
                        op.cancelled = true;
                    }
                    Command::Observe { evidence, .. } => {
                        ensure!(!op.cancelled, "transfer was cancelled before submission");
                        ensure!(
                            op.submission.is_some(),
                            "record submission identity before observing settlement"
                        );
                        ensure!(
                            !evidence.id.trim().is_empty()
                                && !evidence.block_hash.trim().is_empty(),
                            "evidence needs movement identity and block hash"
                        );
                        let destination = evidence.kind == EvidenceKind::Credit;
                        let holding = if destination {
                            &op.transfer.destination
                        } else {
                            &op.transfer.source
                        };
                        let expected = if destination {
                            op.transfer.expected_output
                        } else {
                            op.transfer.source_amount
                        };
                        ensure!(
                            evidence.chain_id == holding.chain_id(),
                            "evidence on wrong chain"
                        );
                        expected.checked_sub(&evidence.amount)?; // enforce exact scale
                        ensure!(!evidence.amount.is_negative(), "negative evidence amount");
                        let slot = match evidence.kind {
                            EvidenceKind::Debit => {
                                ensure!(op.reverted.is_none(), "debit after reverted submission");
                                ensure!(
                                    evidence.amount == expected,
                                    "debit must cover the complete source leg"
                                );
                                ensure!(
                                    op.submission.as_ref() == Some(&evidence.tx),
                                    "debit must match submitted transaction"
                                );
                                &mut op.debit
                            }
                            EvidenceKind::Credit => {
                                ensure!(
                                    op.refund.is_none() && op.reverted.is_none(),
                                    "credit conflicts with refund or revert"
                                );
                                ensure!(evidence.amount.is_positive(), "credit must be positive");
                                &mut op.credit
                            }
                            EvidenceKind::Refund => {
                                ensure!(
                                    op.credit.is_none() && op.reverted.is_none(),
                                    "refund conflicts with credit or revert"
                                );
                                ensure!(
                                    evidence.amount.is_positive()
                                        && !expected.checked_sub(&evidence.amount)?.is_negative(),
                                    "invalid refund amount"
                                );
                                &mut op.refund
                            }
                            EvidenceKind::Reverted => {
                                ensure!(
                                    op.debit.is_none()
                                        && op.credit.is_none()
                                        && op.refund.is_none(),
                                    "revert conflicts with movement evidence"
                                );
                                ensure!(
                                    evidence.amount.is_zero(),
                                    "reverted principal must be zero"
                                );
                                ensure!(
                                    op.submission.as_ref() == Some(&evidence.tx),
                                    "revert must match submitted transaction"
                                );
                                &mut op.reverted
                            }
                        };
                        if let Some(old) = slot {
                            ensure!(
                                *old == evidence,
                                "conflicting evidence; invalidate orphaned inclusion first"
                            );
                            return Ok(());
                        }
                        let key = format!("{}|{}", evidence.chain_id, evidence.id);
                        ensure!(
                            self.evidence_owners
                                .get(&key)
                                .is_none_or(|owner| owner == &op.transfer.id),
                            "evidence already belongs to another transfer"
                        );
                        // One movement cannot be reused for two roles on the same operation.
                        ensure!(
                            ![&op.debit, &op.credit, &op.refund, &op.reverted]
                                .into_iter()
                                .flatten()
                                .any(|e| e.chain_id == evidence.chain_id && e.id == evidence.id),
                            "evidence reused for another role"
                        );
                        self.evidence_owners.insert(key, op.transfer.id.clone());
                        match evidence.kind {
                            EvidenceKind::Debit => op.debit = Some(evidence),
                            EvidenceKind::Credit => op.credit = Some(evidence),
                            EvidenceKind::Refund => op.refund = Some(evidence),
                            EvidenceKind::Reverted => op.reverted = Some(evidence),
                        }
                        if matches!(
                            op.phase(),
                            Phase::Settled | Phase::Refunded | Phase::Cancelled
                        ) {
                            op.uncertain = false;
                        }
                    }
                    _ => unreachable!(),
                }
                if self.operations.get(&op.transfer.id) != Some(&op) {
                    self.operations.insert(op.transfer.id.clone(), op);
                }
            }
        }
        Ok(())
    }
}

fn reflected(evidence: &Evidence, cp: Option<&BalanceCheckpoint>) -> bool {
    cp.is_some_and(|cp| {
        cp.at.pinned
            && cp.key.chain_id() == evidence.chain_id
            && (cp.at.number > evidence.block
                || (cp.at.number == evidence.block
                    && cp.at.hash.as_deref() == Some(evidence.block_hash.as_str())))
    })
}

#[derive(Clone, Debug, Serialize)]
pub struct TransferView {
    pub operation: Operation,
    pub phase: Phase,
    /// Outgoing principal still included in the source balance checkpoint.
    pub reserved: Amount,
    /// Source-denominated principal absent from source checkpoint and not yet
    /// reflected in the destination/refund checkpoint. Never sum across assets.
    pub in_flight: Amount,
    /// Planning only; never spendable or added to asset totals.
    pub expected_incoming: Amount,
    pub output_drift: Option<Amount>,
    pub refund_loss: Option<Amount>,
}

impl Operation {
    pub fn view(
        &self,
        source: Option<&BalanceCheckpoint>,
        destination: Option<&BalanceCheckpoint>,
    ) -> Result<TransferView> {
        let zero_source = Amount::zero(self.transfer.source_amount.decimals())?;
        let zero_output = Amount::zero(self.transfer.expected_output.decimals())?;
        let cancelled = self.cancelled || self.reverted.is_some();
        let debited = self.debit.as_ref().is_some_and(|e| reflected(e, source));
        let credited = self
            .credit
            .as_ref()
            .is_some_and(|e| reflected(e, destination));
        let refunded = self.refund.as_ref().is_some_and(|e| reflected(e, source));
        let reserved = if cancelled || debited {
            zero_source
        } else {
            self.transfer.source_amount
        };
        let expected_incoming = if cancelled || self.refund.is_some() {
            zero_output
        } else if let Some(credit) = &self.credit {
            if reflected(credit, destination) {
                zero_output
            } else {
                credit.amount
            }
        } else {
            self.transfer.expected_output
        };
        Ok(TransferView {
            operation: self.clone(),
            phase: self.phase(),
            reserved,
            in_flight: if debited && !credited && !refunded {
                self.transfer.source_amount
            } else {
                zero_source
            },
            expected_incoming,
            output_drift: self
                .credit
                .as_ref()
                .map(|e| e.amount.checked_sub(&self.transfer.expected_output))
                .transpose()?,
            refund_loss: self
                .refund
                .as_ref()
                .map(|e| self.transfer.source_amount.checked_sub(&e.amount))
                .transpose()?,
        })
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Inventory {
    pub key: HoldingKey,
    pub observed: Amount,
    pub reserved: Amount,
    /// None when the checkpoint is stale/unpinned or commitments exceed it.
    pub available: Option<Amount>,
}

#[derive(Clone, Debug, Serialize)]
pub struct View {
    pub transfers: Vec<TransferView>,
    pub inventory: Vec<Inventory>,
    /// This integration cannot know about operations its producers never register.
    pub scope: &'static str,
}

impl RelayState {
    pub fn settlement_view(&self, now: Timestamp) -> Result<View> {
        let transfers = self
            .liquidity
            .settlement
            .operations
            .values()
            .map(|op| {
                op.view(
                    self.latest.get(&op.transfer.source),
                    self.latest.get(&op.transfer.destination),
                )
            })
            .collect::<Result<Vec<_>>>()?;
        let mut reserved = std::collections::BTreeMap::<HoldingKey, Amount>::new();
        for transfer in &transfers {
            let key = &transfer.operation.transfer.source;
            let previous = reserved
                .get(key)
                .copied()
                .unwrap_or(Amount::zero(transfer.reserved.decimals())?);
            reserved.insert(key.clone(), previous.checked_add(&transfer.reserved)?);
        }
        let inventory = self
            .latest
            .iter()
            .map(|(key, cp)| {
                let reserved = reserved
                    .get(key)
                    .copied()
                    .unwrap_or(Amount::zero(cp.balance.decimals())?);
                let available = cp.balance.checked_sub(&reserved)?;
                Ok(Inventory {
                    key: key.clone(),
                    observed: cp.balance,
                    reserved,
                    available: (self.liquidity_error.is_none()
                        && cp.at.pinned
                        && self.chain_is_fresh(key.chain_id(), now)
                        && !available.is_negative())
                    .then_some(available),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(View {
            transfers,
            inventory,
            scope: "registered_transfers_only",
        })
    }

    pub(crate) fn invalidate_settlements(
        &mut self,
        chain_id: u64,
        from_block: u64,
    ) -> Vec<super::RelayEvent> {
        match self
            .liquidity
            .apply(super::liquidity::Command::ChainSettlement {
                command: Command::Invalidate {
                    chain_id,
                    from_block,
                },
            }) {
            Ok(record) => record
                .into_iter()
                .map(super::RelayEvent::Liquidity)
                .collect(),
            Err(error) => {
                self.liquidity_error = Some(error.to_string());
                Vec::new()
            }
        }
    }

    /// Common preparation for direct producers and the optional HTTP control path.
    /// Does not mutate state; the owner must enqueue the journal before publishing.
    pub fn prepare_settlement_command(
        &self,
        command: Command,
        now: Timestamp,
    ) -> Result<(
        super::liquidity::Book,
        Option<super::liquidity::JournalRecord>,
    )> {
        let mut next = self.liquidity.clone();
        let record = next.apply(super::liquidity::Command::ChainSettlement {
            command: command.clone(),
        })?;
        if record.is_some() {
            self.validate_settlement_command(&command, now)?;
        }
        Ok((next, record))
    }

    /// Acceptance gate runs on the single state owner, before durable registration.
    pub fn validate_settlement_command(&self, command: &Command, now: Timestamp) -> Result<()> {
        ensure!(
            self.liquidity_error.is_none(),
            "ledger recovery or accounting error"
        );
        if let Command::Observe { id, evidence } = command {
            let op = self
                .liquidity
                .settlement
                .operations
                .get(id)
                .context("unknown transfer")?;
            let execution_id = super::ExecutionId {
                chain_id: evidence.chain_id,
                tx: evidence.tx.clone(),
            };
            let execution = self
                .executions
                .get(&execution_id)
                .context("execution not observed; wait for chain reader")?;
            ensure!(
                execution.finality == super::Finality::Final,
                "execution is not finalized"
            );
            ensure!(
                execution.block == evidence.block
                    && execution.block_hash.as_deref() == Some(evidence.block_hash.as_str()),
                "evidence inclusion does not match observed chain"
            );
            if evidence.kind == EvidenceKind::Reverted {
                ensure!(
                    execution.status == super::ExecutionStatus::Failed,
                    "execution did not revert"
                );
                ensure!(
                    evidence.id == execution_id.to_string(),
                    "revert identity must be execution id"
                );
            } else {
                ensure!(
                    execution.status == super::ExecutionStatus::Success,
                    "execution did not succeed"
                );
                let movement_id: super::MovementId = evidence.id.parse()?;
                let movement = self
                    .movements
                    .get(&movement_id)
                    .context("movement not observed")?;
                let holding = if evidence.kind == EvidenceKind::Credit {
                    &op.transfer.destination
                } else {
                    &op.transfer.source
                };
                let delta = if evidence.kind == EvidenceKind::Debit {
                    evidence.amount.checked_neg()?
                } else {
                    evidence.amount
                };
                ensure!(
                    movement.id.execution == execution_id
                        && movement.block == evidence.block
                        && movement.holding() == *holding
                        && movement.delta == delta
                        && movement.kind == super::MovementKind::Transfer,
                    "evidence does not match transfer movement"
                );
            }
        }
        if let Command::Register { transfer } = command {
            if self
                .liquidity
                .settlement
                .operations
                .contains_key(&transfer.id)
            {
                return Ok(()); // payload comparison remains in Book::apply
            }
            let view = self.settlement_view(now)?;
            let source = view
                .inventory
                .iter()
                .find(|i| i.key == transfer.source)
                .context("source holding not observed")?;
            let available = source
                .available
                .context("source balance unavailable or stale")?;
            ensure!(
                !available
                    .checked_sub(&transfer.source_amount)?
                    .is_negative(),
                "insufficient unreserved source balance"
            );
            let dest = self
                .latest
                .get(&transfer.destination)
                .context("destination holding not observed")?;
            dest.balance.checked_sub(&transfer.expected_output)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::{
        liquidity, Address, AssetId, AssetRef, ChainPoint, ObservationSource, RelayAction,
        RelayEvent,
    };

    fn amount(text: &str) -> Amount {
        Amount::parse_exact(text, 6).unwrap()
    }
    fn tx(n: u8) -> TxId {
        TxId::evm(&format!("0x{n:064x}")).unwrap()
    }
    fn holding(chain_id: u64) -> HoldingKey {
        HoldingKey {
            wallet: Address::evm("0x1111111111111111111111111111111111111111").unwrap(),
            asset: AssetId {
                chain_id,
                asset: AssetRef::Native,
            },
        }
    }
    pub(super) fn transfer() -> Transfer {
        Transfer {
            id: "bridge-1".into(),
            provider: "test-bridge".into(),
            source: holding(1),
            destination: holding(10),
            source_amount: amount("40"),
            expected_output: amount("39"),
        }
    }
    fn evidence(kind: EvidenceKind) -> Evidence {
        let (chain_id, transaction, amount) = match kind {
            EvidenceKind::Debit => (1, tx(1), amount("40")),
            EvidenceKind::Credit => (10, tx(2), amount("38")),
            EvidenceKind::Refund => (1, tx(3), amount("39")),
            EvidenceKind::Reverted => (1, tx(1), amount("0")),
        };
        Evidence {
            id: format!("{kind:?}"),
            kind,
            chain_id,
            tx: transaction,
            block: 100,
            block_hash: "canonical".into(),
            amount,
        }
    }
    fn cp(chain_id: u64, block: u64, balance: &str) -> BalanceCheckpoint {
        BalanceCheckpoint {
            key: holding(chain_id),
            balance: amount(balance),
            at: ChainPoint {
                number: block,
                pinned: true,
                hash: Some("canonical".into()),
            },
            observed_at: Timestamp::now(),
            source: ObservationSource::EvmRpc,
        }
    }
    fn apply(book: &mut liquidity::Book, command: Command) -> Option<liquidity::JournalRecord> {
        book.apply(liquidity::Command::ChainSettlement { command })
            .unwrap()
    }
    fn observe(kind: EvidenceKind) -> Command {
        Command::Observe {
            id: "bridge-1".into(),
            evidence: evidence(kind),
        }
    }
    fn registered() -> liquidity::Book {
        let mut book = liquidity::Book::default();
        apply(
            &mut book,
            Command::Register {
                transfer: transfer(),
            },
        );
        book
    }
    fn submitted() -> liquidity::Book {
        let mut book = registered();
        apply(
            &mut book,
            Command::Submit {
                id: "bridge-1".into(),
                tx: tx(1),
            },
        );
        book
    }
    fn view(book: &liquidity::Book, source_block: u64, dest_block: u64) -> TransferView {
        book.settlement.operations["bridge-1"]
            .view(
                Some(&cp(1, source_block, "60")),
                Some(&cp(10, dest_block, "10")),
            )
            .unwrap()
    }
    fn rejected(book: &mut liquidity::Book, command: Command) {
        let before = book.clone();
        assert!(book
            .apply(liquidity::Command::ChainSettlement { command })
            .is_err());
        assert_eq!(*book, before, "rejected commands must be atomic");
    }

    #[test]
    fn reservations_follow_checkpoints_and_never_double_count() {
        let mut book = submitted();
        let v = view(&book, 99, 99);
        assert_eq!(v.reserved, amount("40"));
        assert_eq!(v.in_flight, amount("0"));
        assert_eq!(v.expected_incoming, amount("39"));
        apply(&mut book, observe(EvidenceKind::Debit));
        assert_eq!(
            view(&book, 99, 99).reserved,
            amount("40"),
            "receipt before balance must retain reservation"
        );
        assert_eq!(view(&book, 99, 99).in_flight, amount("0"));
        let v = view(&book, 100, 99);
        assert_eq!(v.reserved, amount("0"));
        assert_eq!(v.in_flight, amount("40"));
        apply(&mut book, observe(EvidenceKind::Credit));
        assert_eq!(
            view(&book, 100, 99).in_flight,
            amount("40"),
            "credit awaits destination checkpoint"
        );
        let v = view(&book, 100, 100);
        assert_eq!(v.phase, Phase::Settled);
        assert_eq!(v.in_flight, amount("0"));
        assert_eq!(v.expected_incoming, amount("0"));
        assert_eq!(v.output_drift, Some(amount("-1")));
        assert!(
            book.positions().unwrap().is_empty(),
            "physical transfers must not alter legacy expected positions"
        );
    }

    #[test]
    fn destination_first_is_retained_without_inventing_source_settlement() {
        let mut book = submitted();
        apply(&mut book, observe(EvidenceKind::Credit));
        let v = view(&book, 99, 100);
        assert_eq!(v.phase, Phase::AwaitingDebit);
        assert_eq!(v.reserved, amount("40"));
        assert_eq!(v.in_flight, amount("0"));
        assert_eq!(v.expected_incoming, amount("0"));
        apply(&mut book, observe(EvidenceKind::Debit));
        assert_eq!(view(&book, 99, 100).reserved, amount("40"));
        assert_eq!(view(&book, 100, 100).phase, Phase::Settled);
    }

    #[test]
    fn timeout_never_releases_and_uncertain_submission_cannot_be_retried_or_cancelled() {
        let mut book = submitted();
        apply(
            &mut book,
            Command::MarkUncertain {
                id: "bridge-1".into(),
            },
        );
        assert_eq!(view(&book, 99, 99).reserved, amount("40"));
        rejected(
            &mut book,
            Command::Cancel {
                id: "bridge-1".into(),
            },
        );
        rejected(
            &mut book,
            Command::Submit {
                id: "bridge-1".into(),
                tx: tx(4),
            },
        );
        apply(&mut book, observe(EvidenceKind::Debit));
        assert_eq!(view(&book, 100, 99).in_flight, amount("40"));
        assert!(book.settlement.operations["bridge-1"].uncertain);
        apply(&mut book, observe(EvidenceKind::Credit));
        assert!(!book.settlement.operations["bridge-1"].uncertain);
    }

    #[test]
    fn cancel_before_submit_and_proven_revert_release_but_refund_waits_for_balance() {
        let mut book = registered();
        apply(
            &mut book,
            Command::Cancel {
                id: "bridge-1".into(),
            },
        );
        assert_eq!(view(&book, 99, 99).reserved, amount("0"));
        rejected(
            &mut book,
            Command::Submit {
                id: "bridge-1".into(),
                tx: tx(1),
            },
        );
        let mut book = submitted();
        apply(&mut book, observe(EvidenceKind::Reverted));
        assert_eq!(view(&book, 99, 99).phase, Phase::Cancelled);
        assert_eq!(view(&book, 99, 99).reserved, amount("0"));
        rejected(&mut book, observe(EvidenceKind::Debit));
        let mut book = submitted();
        apply(&mut book, observe(EvidenceKind::Debit));
        let mut refund = evidence(EvidenceKind::Refund);
        refund.block = 101;
        apply(
            &mut book,
            Command::Observe {
                id: "bridge-1".into(),
                evidence: refund,
            },
        );
        assert_eq!(view(&book, 100, 100).in_flight, amount("40"));
        let v = view(&book, 101, 100);
        assert_eq!(v.phase, Phase::Refunded);
        assert_eq!(v.in_flight, amount("0"));
        assert_eq!(v.expected_incoming, amount("0"));
        assert_eq!(v.refund_loss, Some(amount("1")));
        rejected(&mut book, observe(EvidenceKind::Credit));
    }

    #[test]
    fn retries_conflicts_and_journal_replay_preserve_exact_state() {
        let mut book = liquidity::Book::default();
        let mut journal = Vec::new();
        for command in [
            Command::Register {
                transfer: transfer(),
            },
            Command::Submit {
                id: "bridge-1".into(),
                tx: tx(1),
            },
            observe(EvidenceKind::Debit),
            observe(EvidenceKind::Credit),
        ] {
            journal.extend(apply(&mut book, command.clone()));
            assert!(apply(&mut book, command).is_none());
        }
        let mut conflict = transfer();
        conflict.expected_output = amount("41");
        rejected(&mut book, Command::Register { transfer: conflict });
        let mut conflict = evidence(EvidenceKind::Credit);
        conflict.amount = amount("37");
        rejected(
            &mut book,
            Command::Observe {
                id: "bridge-1".into(),
                evidence: conflict,
            },
        );
        let mut restored = liquidity::Book::default();
        for record in journal {
            let json = serde_json::to_string(&record).unwrap();
            restored
                .restore(serde_json::from_str(&json).unwrap())
                .unwrap();
        }
        assert_eq!(book, restored);
    }

    #[test]
    fn reorg_reopens_commitments_and_accepts_reincluded_evidence() {
        let mut state = RelayState::default();
        state.enable_tracking();
        state.liquidity = submitted();
        apply(&mut state.liquidity, observe(EvidenceKind::Debit));
        apply(&mut state.liquidity, observe(EvidenceKind::Credit));
        let before = state.liquidity.clone();
        let events = state.apply(
            RelayAction::ReorgDetected {
                chain_id: 10,
                from_block: 100,
            },
            Timestamp::now(),
        );
        assert_eq!(view(&state.liquidity, 100, 99).phase, Phase::InFlight);
        assert!(state.liquidity.settlement.operations["bridge-1"].uncertain);
        let mut restored = before;
        for event in events {
            if let RelayEvent::Liquidity(record) = event {
                restored.restore(record).unwrap();
            }
        }
        assert_eq!(state.liquidity, restored);
        let mut included = evidence(EvidenceKind::Credit);
        included.block = 101;
        included.block_hash = "new-canonical".into();
        apply(
            &mut state.liquidity,
            Command::Observe {
                id: "bridge-1".into(),
                evidence: included,
            },
        );
        assert_eq!(
            state.liquidity.settlement.operations["bridge-1"].phase(),
            Phase::Settled
        );
        assert!(!state.liquidity.settlement.operations["bridge-1"].uncertain);
        apply(
            &mut state.liquidity,
            Command::Invalidate {
                chain_id: 1,
                from_block: 100,
            },
        );
        assert_eq!(view(&state.liquidity, 99, 101).reserved, amount("40"));
    }

    #[test]
    fn wrong_chain_partial_debit_and_reused_evidence_are_rejected() {
        let mut book = submitted();
        for (chain_id, amount) in [(10, amount("40")), (1, amount("20")), (1, amount("-40"))] {
            let mut bad = evidence(EvidenceKind::Debit);
            bad.chain_id = chain_id;
            bad.amount = amount;
            rejected(
                &mut book,
                Command::Observe {
                    id: "bridge-1".into(),
                    evidence: bad,
                },
            );
        }
        apply(&mut book, observe(EvidenceKind::Debit));
        let mut second = transfer();
        second.id = "bridge-2".into();
        apply(&mut book, Command::Register { transfer: second });
        rejected(
            &mut book,
            Command::Submit {
                id: "bridge-2".into(),
                tx: tx(1),
            },
        );
        apply(
            &mut book,
            Command::Submit {
                id: "bridge-2".into(),
                tx: tx(4),
            },
        );
        apply(&mut book, observe(EvidenceKind::Credit));
        rejected(
            &mut book,
            Command::Observe {
                id: "bridge-2".into(),
                evidence: evidence(EvidenceKind::Credit),
            },
        );
    }

    #[test]
    fn acceptance_gate_rechecks_reservations_and_rejects_stale_inventory() {
        let mut state = RelayState::default();
        state.enable_tracking();
        let source = cp(1, 99, "60");
        let now = source.observed_at;
        state.balance_policies.insert(
            1,
            super::super::ChainBalancePolicy {
                ttl_ms: 1000,
                holdings: [holding(1)].into_iter().collect(),
            },
        );
        state.latest.insert(holding(1), source);
        state.latest.insert(holding(10), cp(10, 99, "10"));
        let command = Command::Register {
            transfer: transfer(),
        };
        state.validate_settlement_command(&command, now).unwrap();
        apply(&mut state.liquidity, command.clone());
        assert_eq!(
            state.settlement_view(now).unwrap().inventory[0].available,
            Some(amount("20"))
        );
        let mut second = transfer();
        second.id = "bridge-2".into();
        assert!(state
            .validate_settlement_command(&Command::Register { transfer: second }, now)
            .is_err());
        let expired =
            (chrono::DateTime::<chrono::Utc>::from(now) + chrono::TimeDelta::seconds(2)).into();
        assert!(state.settlement_view(expired).unwrap().inventory[0]
            .available
            .is_none());
        let mut second = transfer();
        second.id = "bridge-3".into();
        second.source_amount = amount("10");
        assert!(state
            .validate_settlement_command(&Command::Register { transfer: second }, expired)
            .is_err());
        assert_eq!(state.liquidity.settlement.operations.len(), 1);
    }

    #[test]
    fn evidence_requires_observed_finalized_matching_movements() {
        use crate::relay::{
            Execution, ExecutionId, ExecutionStatus, Finality, Movement, MovementId, MovementKind,
            MovementSource,
        };
        let mut state = RelayState::default();
        state.liquidity = submitted();
        let execution_id = ExecutionId {
            chain_id: 1,
            tx: tx(1),
        };
        let movement_id = MovementId {
            execution: execution_id.clone(),
            source: MovementSource::EvmLog { log_index: 0 },
            wallet: holding(1).wallet,
        };
        let mut evidence = evidence(EvidenceKind::Debit);
        evidence.id = movement_id.to_string();
        let command = Command::Observe {
            id: "bridge-1".into(),
            evidence: evidence.clone(),
        };
        assert!(state
            .validate_settlement_command(&command, Timestamp::now())
            .is_err());
        let mut execution = Execution {
            id: execution_id.clone(),
            block: 100,
            block_hash: Some("canonical".into()),
            timestamp: None,
            status: ExecutionStatus::Success,
            fee: None,
            fee_included_in_movements: false,
            finality: Finality::Pending { confirmations: 1 },
            order_refs: Default::default(),
            roles: Default::default(),
            discovered_via: Default::default(),
            gaps: Default::default(),
        };
        state
            .executions
            .insert(execution_id.clone(), execution.clone());
        state.movements.insert(
            movement_id.clone(),
            Movement {
                id: movement_id,
                wallet: holding(1).wallet,
                asset: holding(1).asset,
                delta: amount("-40"),
                kind: MovementKind::Transfer,
                counterparty: None,
                block: 100,
                pre_baseline: false,
            },
        );
        assert!(state
            .validate_settlement_command(&command, Timestamp::now())
            .is_err());
        execution.finality = Finality::Final;
        state.executions.insert(execution_id.clone(), execution);
        state
            .validate_settlement_command(&command, Timestamp::now())
            .unwrap();
        evidence.amount = amount("39");
        assert!(state
            .validate_settlement_command(
                &Command::Observe {
                    id: "bridge-1".into(),
                    evidence
                },
                Timestamp::now()
            )
            .is_err());
    }
}
