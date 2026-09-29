//! Pure mapping from a decoded `getTransaction` payload to
//! [`ExecutionEvidence`] for the tracked wallets.
//!
//! Rules (see the brief): the fee is `meta.fee` in lamports paid by
//! `accountKeys[0]`; the payer's lamport diff already contains it, so
//! `fee_included_in_movements = true` and no separate fee movement is
//! emitted. One `SvmLamports { account_index }` movement per tracked wallet
//! that appears in the key list (net pre/post diff), one
//! `SvmToken { account_index }` movement per token account owned by a tracked
//! wallet whose balance changed. Amounts are converted only through the
//! registry; anything the registry does not know becomes a gap, never a
//! guess.

use crate::chain::{ExecutionEvidence, TrackedSet};
use chrono::DateTime;
use rengine_types::{
    relay::{
        Address, AssetId, AssetRegistry, ChainId, ConversionError, CoverageGap, CoverageScope,
        EvidenceGap, Execution, ExecutionFee, ExecutionId, ExecutionStatus, Finality, GapKind,
        Movement, MovementId, MovementKind, MovementSource, RawDelta, RawUnits, TxId,
        WalletAddress, WRAPPED_SOL_MINT,
    },
    Timestamp,
};
use smol_str::SmolStr;
use solana::{TokenBalance, TokenInstructionKind, TokenProgram, Transaction};
use std::collections::{BTreeMap, BTreeSet};

/// What the adapter remembers about a token account it has seen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenAccountRef {
    pub owner: Address,
    pub mint: Address,
    pub program: Option<TokenProgram>,
    /// Listed by `getTokenAccountsByOwner` at the last refresh. `false` =
    /// only seen in history (probably closed).
    pub live: bool,
    /// Token-2022 extension caveats to report when the account moves.
    pub extension_issues: Vec<String>,
}

pub(crate) struct EvidenceContext<'a> {
    pub chain_id: ChainId,
    pub tracked: &'a TrackedSet,
    pub registry: &'a AssetRegistry,
    pub known_token_accounts: &'a BTreeMap<String, TokenAccountRef>,
    pub head_slot: u64,
    pub finality_confirmations: u64,
    pub now: Timestamp,
}

pub(crate) struct DerivedExecution {
    pub evidence: ExecutionEvidence,
    /// Token accounts learned from the balance entries (pubkey → ref).
    pub learned: BTreeMap<String, TokenAccountRef>,
}

/// One token account's before/after inside a transaction.
#[derive(Clone, Debug)]
struct TokenChange {
    index: u32,
    pubkey: String,
    owner: String,
    mint: String,
    program: Option<TokenProgram>,
    rpc_decimals: u8,
    /// SPL token amounts are `u64` on chain; `None` = no account before /
    /// after the transaction.
    pre_amount: Option<u64>,
    post_amount: Option<u64>,
    lamports_pre: u64,
    lamports_post: u64,
}

impl TokenChange {
    const fn created(&self) -> bool {
        self.pre_amount.is_none() && self.post_amount.is_some()
    }

    const fn closed(&self) -> bool {
        self.pre_amount.is_some() && self.post_amount.is_none()
    }

    fn delta(&self) -> i128 {
        i128::from(self.post_amount.unwrap_or(0)) - i128::from(self.pre_amount.unwrap_or(0))
    }

    fn lamport_delta(&self) -> i128 {
        i128::from(self.lamports_post) - i128::from(self.lamports_pre)
    }

    fn is_wsol(&self) -> bool {
        self.mint == WRAPPED_SOL_MINT
    }
}

pub(crate) const fn finality_for(head_slot: u64, tx_slot: u64, required: u64) -> Finality {
    let confirmations = head_slot.saturating_sub(tx_slot);
    if confirmations >= required {
        Finality::Final
    } else {
        Finality::Pending { confirmations }
    }
}

/// SPL token amounts are `u64`; anything else is not a valid base-unit
/// amount for this chain.
fn parse_amount(text: &str) -> Option<u64> {
    u64::try_from(RawUnits::parse(text).ok()?.to_u128()?).ok()
}

fn other(detail: impl Into<SmolStr>) -> EvidenceGap {
    EvidenceGap::Other {
        detail: detail.into(),
    }
}

/// Builds the movements and gaps for one transaction.
struct Deriver<'a> {
    ctx: &'a EvidenceContext<'a>,
    tx: &'a Transaction,
    execution_id: ExecutionId,
    native: AssetId,
    gaps: BTreeSet<EvidenceGap>,
    coverage: Vec<CoverageGap>,
    reported_assets: BTreeSet<AssetId>,
    movements: Vec<Movement>,
    learned: BTreeMap<String, TokenAccountRef>,
}

impl<'a> Deriver<'a> {
    fn coverage_gap(&mut self, scope: CoverageScope, kind: GapKind, detail: String) {
        self.coverage
            .push(CoverageGap::new(scope, kind, detail, self.ctx.now));
    }

    /// Registry failure → evidence gap + coverage gap (once per asset).
    fn report_conversion(&mut self, asset: &AssetId, err: &ConversionError) {
        match err {
            ConversionError::Unsupported { reason, .. } => {
                self.gaps.insert(EvidenceGap::UnsupportedAsset {
                    asset: asset.clone(),
                });
                if self.reported_assets.insert(asset.clone()) {
                    self.coverage_gap(
                        CoverageScope::Asset(asset.clone()),
                        GapKind::UnsupportedAsset,
                        format!("{asset}: {reason}"),
                    );
                }
            }
            ConversionError::Amount { source, .. } => {
                self.gaps.insert(other(format!("{asset}: {source}")));
                self.coverage_gap(
                    CoverageScope::Execution(self.execution_id.clone()),
                    GapKind::AccountingError,
                    format!("{asset}: {source}"),
                );
            }
        }
    }

    fn fee(&mut self) -> Option<ExecutionFee> {
        let meta = self.tx.meta.as_ref()?;
        let payer_text = self.tx.fee_payer()?;
        let payer = match Address::svm(payer_text) {
            Ok(payer) => payer,
            Err(e) => {
                self.gaps
                    .insert(other(format!("fee payer `{payer_text}`: {e}")));
                return None;
            }
        };
        let native = self.native.clone();
        match self
            .ctx
            .registry
            .convert(&native, &RawUnits::from_u128(u128::from(meta.fee)))
        {
            Ok(amount) => Some(ExecutionFee {
                payer,
                asset: native,
                amount,
            }),
            Err(e) => {
                self.report_conversion(&native, &e);
                None
            }
        }
    }

    /// Collects every token account touched by the transaction.
    fn token_changes(&mut self) -> Vec<TokenChange> {
        let Some(meta) = self.tx.meta.as_ref() else {
            return Vec::new();
        };
        let pre: BTreeMap<u32, &TokenBalance> = meta
            .pre_token_balances()
            .iter()
            .map(|b| (b.account_index, b))
            .collect();
        let post: BTreeMap<u32, &TokenBalance> = meta
            .post_token_balances()
            .iter()
            .map(|b| (b.account_index, b))
            .collect();
        let indexes: BTreeSet<u32> = pre.keys().chain(post.keys()).copied().collect();

        let mut changes = Vec::new();
        for index in indexes {
            let sample = post.get(&index).or_else(|| pre.get(&index)).copied();
            let Some(sample) = sample else { continue };
            let Some(pubkey) = self.tx.account_key(index) else {
                self.gaps.insert(EvidenceGap::LoadedAddressesMissing);
                self.gaps.insert(other(format!(
                    "token balance at account index {index} has no resolvable key"
                )));
                continue;
            };
            let pubkey = pubkey.to_string();
            let owner = sample
                .owner
                .clone()
                .or_else(|| pre.get(&index).and_then(|b| b.owner.clone()))
                .or_else(|| {
                    self.ctx
                        .known_token_accounts
                        .get(&pubkey)
                        .map(|k| k.owner.to_string())
                });
            let Some(owner) = owner else {
                self.gaps.insert(other(format!(
                    "token balance for {pubkey} carries no owner and the account is unknown"
                )));
                continue;
            };
            let parse = |balance: Option<&&TokenBalance>| -> Result<Option<u64>, String> {
                match balance {
                    None => Ok(None),
                    Some(b) => parse_amount(&b.ui_token_amount.amount)
                        .map(Some)
                        .ok_or_else(|| b.ui_token_amount.amount.clone()),
                }
            };
            let (pre_amount, post_amount) = match (parse(pre.get(&index)), parse(post.get(&index)))
            {
                (Ok(pre), Ok(post)) => (pre, post),
                (Err(bad), _) | (_, Err(bad)) => {
                    self.gaps.insert(other(format!(
                        "token amount `{bad}` for {pubkey} is not a base-unit integer"
                    )));
                    continue;
                }
            };
            let lamports = |balances: &[u64]| {
                usize::try_from(index)
                    .ok()
                    .and_then(|i| balances.get(i))
                    .copied()
            };
            let (Some(lamports_pre), Some(lamports_post)) =
                (lamports(&meta.pre_balances), lamports(&meta.post_balances))
            else {
                self.gaps.insert(other(format!(
                    "no lamport balances for account index {index} ({pubkey})"
                )));
                continue;
            };
            let program = sample.program_id.as_deref().and_then(TokenProgram::from_id);
            changes.push(TokenChange {
                index,
                pubkey,
                owner,
                mint: sample.mint.clone(),
                program,
                rpc_decimals: sample.ui_token_amount.decimals,
                pre_amount,
                post_amount,
                lamports_pre,
                lamports_post,
            });
        }
        changes
    }

    fn learn(&mut self, changes: &[TokenChange]) {
        for change in changes {
            let (Ok(owner), Ok(mint)) = (Address::svm(&change.owner), Address::svm(&change.mint))
            else {
                self.gaps.insert(other(format!(
                    "token account {} has an undecodable owner or mint",
                    change.pubkey
                )));
                continue;
            };
            let issues = self
                .ctx
                .known_token_accounts
                .get(&change.pubkey)
                .map(|k| k.extension_issues.clone())
                .unwrap_or_default();
            self.learned.insert(
                change.pubkey.clone(),
                TokenAccountRef {
                    owner,
                    mint,
                    program: change.program,
                    live: !change.closed(),
                    extension_issues: issues,
                },
            );
        }
    }

    fn lamport_movement(
        &mut self,
        wallet: &WalletAddress,
        changes: &[TokenChange],
        synced: &BTreeSet<String>,
    ) {
        let Some(meta) = self.tx.meta.as_ref() else {
            return;
        };
        let Some(index) = self.tx.account_index(wallet.as_str()) else {
            return;
        };
        let position = usize::try_from(index).unwrap_or(usize::MAX);
        let (Some(pre), Some(post)) = (
            meta.pre_balances.get(position),
            meta.post_balances.get(position),
        ) else {
            self.gaps.insert(other(format!(
                "wallet {wallet} at account index {index} has no lamport balances"
            )));
            return;
        };
        let delta = i128::from(*post) - i128::from(*pre);
        if delta == 0 {
            return;
        }
        let fee_if_payer = if self.tx.fee_payer() == Some(wallet.as_str()) {
            i128::from(meta.fee)
        } else {
            0
        };
        let (kind, counterparty) = classify_lamports(
            self.tx,
            wallet.as_str(),
            delta,
            fee_if_payer,
            changes,
            synced,
        );
        let native = self.native.clone();
        let amount = match self
            .ctx
            .registry
            .convert_delta(&native, &RawDelta::from_i128(delta))
        {
            Ok(amount) => amount,
            Err(e) => {
                self.report_conversion(&native, &e);
                return;
            }
        };
        let counterparty = counterparty.and_then(|c| Address::svm(&c).ok());
        self.movements.push(Movement {
            id: MovementId {
                execution: self.execution_id.clone(),
                source: MovementSource::SvmLamports {
                    account_index: index,
                },
                wallet: wallet.clone(),
            },
            wallet: wallet.clone(),
            asset: native,
            delta: amount,
            kind,
            counterparty,
            block: self.tx.slot,
            pre_baseline: false,
        });
    }

    fn token_movements(
        &mut self,
        wallet: &WalletAddress,
        changes: &[TokenChange],
        synced: &BTreeSet<String>,
    ) {
        let owned: Vec<&TokenChange> = changes
            .iter()
            .filter(|c| c.owner == wallet.as_str())
            .collect();
        for change in owned {
            let delta = change.delta();
            if delta == 0 {
                continue;
            }
            let mint = match Address::svm(&change.mint) {
                Ok(mint) => mint,
                Err(e) => {
                    self.gaps
                        .insert(other(format!("mint `{}`: {e}", change.mint)));
                    continue;
                }
            };
            let asset = AssetId::token(self.ctx.chain_id, mint);
            let decimals = match self.ctx.registry.decimals(&asset) {
                Ok(decimals) => decimals,
                Err(e) => {
                    self.report_conversion(&asset, &e);
                    continue;
                }
            };
            if decimals != change.rpc_decimals {
                let detail = format!(
                    "{asset}: rpc reports {} decimals, registry has {decimals}",
                    change.rpc_decimals
                );
                self.gaps.insert(other(detail.clone()));
                if self.reported_assets.insert(asset.clone()) {
                    self.coverage_gap(
                        CoverageScope::Asset(asset.clone()),
                        GapKind::MetadataConflict,
                        detail,
                    );
                }
                continue;
            }
            let amount = match self
                .ctx
                .registry
                .convert_delta(&asset, &RawDelta::from_i128(delta))
            {
                Ok(amount) => amount,
                Err(e) => {
                    self.report_conversion(&asset, &e);
                    continue;
                }
            };
            let kind = if change.is_wsol() {
                if change.closed() {
                    MovementKind::Unwrap
                } else if delta > 0 && (change.created() || synced.contains(&change.pubkey)) {
                    MovementKind::Wrap
                } else {
                    MovementKind::Transfer
                }
            } else {
                MovementKind::Transfer
            };
            let counterparty = counterparty_for(change, changes);
            if let Some(known) = self.ctx.known_token_accounts.get(&change.pubkey) {
                if !known.extension_issues.is_empty() {
                    self.gaps.insert(EvidenceGap::UnsupportedProtocol {
                        detail: SmolStr::new(format!(
                            "token-2022 extensions on {}: {}",
                            change.pubkey,
                            known.extension_issues.join("; ")
                        )),
                    });
                }
            }
            self.movements.push(Movement {
                id: MovementId {
                    execution: self.execution_id.clone(),
                    source: MovementSource::SvmToken {
                        account_index: change.index,
                    },
                    wallet: wallet.clone(),
                },
                wallet: wallet.clone(),
                asset,
                delta: amount,
                kind,
                counterparty,
                block: self.tx.slot,
                pre_baseline: false,
            });
        }
    }
}

/// Owner of the single opposite-signed change of the same mint, if any.
fn counterparty_for(change: &TokenChange, all: &[TokenChange]) -> Option<Address> {
    let delta = change.delta();
    let mut candidates = all.iter().filter(|c| {
        c.index != change.index && c.mint == change.mint && c.delta().signum() == -delta.signum()
    });
    let first = candidates.next()?;
    if candidates.next().is_some() {
        return None;
    }
    Address::svm(&first.owner).ok()
}

/// Kind of the wallet's net lamport movement plus the account it is best
/// explained by. Exact-match rules only: a diff that mixes purposes stays a
/// plain `Transfer`.
fn classify_lamports(
    tx: &Transaction,
    wallet: &str,
    delta: i128,
    fee_if_payer: i128,
    changes: &[TokenChange],
    synced: &BTreeSet<String>,
) -> (MovementKind, Option<String>) {
    let net = delta + fee_if_payer;
    if net == 0 {
        return (MovementKind::Transfer, None);
    }
    let owned: Vec<&TokenChange> = changes.iter().filter(|c| c.owner == wallet).collect();
    let single = |matches: &[&TokenChange]| -> Option<String> {
        (matches.len() == 1).then(|| matches[0].pubkey.clone())
    };
    if net < 0 {
        let wrapped: Vec<&TokenChange> = owned
            .iter()
            .copied()
            .filter(|c| c.is_wsol() && (c.created() || synced.contains(&c.pubkey)))
            .collect();
        let wsol_gain: i128 = wrapped.iter().map(|c| c.lamport_delta()).sum();
        if wsol_gain > 0 && wsol_gain == -net {
            return (MovementKind::Wrap, single(&wrapped));
        }
        let created: Vec<&TokenChange> = owned
            .iter()
            .copied()
            .filter(|c| c.created() && !c.is_wsol())
            .collect();
        let rent: i128 = created.iter().map(|c| c.lamport_delta()).sum();
        if rent > 0 && rent == -net {
            return (MovementKind::RentReserve, single(&created));
        }
    } else {
        let unwrapped: Vec<&TokenChange> = owned
            .iter()
            .copied()
            .filter(|c| c.is_wsol() && c.closed())
            .collect();
        let wsol_out: i128 = unwrapped.iter().map(|c| -c.lamport_delta()).sum();
        if wsol_out > 0 && wsol_out == net {
            return (MovementKind::Unwrap, single(&unwrapped));
        }
        let closed: Vec<&TokenChange> = owned
            .iter()
            .copied()
            .filter(|c| c.closed() && !c.is_wsol())
            .collect();
        let refund: i128 = closed.iter().map(|c| -c.lamport_delta()).sum();
        if refund > 0 && refund == net {
            return (MovementKind::RentRefund, single(&closed));
        }
    }
    // Plain transfer: the counterparty is the single non-token account whose
    // lamports moved by exactly the opposite amount.
    let counterparty = tx.meta.as_ref().and_then(|meta| {
        let keys = tx.account_keys();
        let token_accounts: BTreeSet<&str> = changes.iter().map(|c| c.pubkey.as_str()).collect();
        let mut matches = keys.iter().enumerate().filter(|(i, key)| {
            **key != wallet
                && !token_accounts.contains(*key)
                && meta
                    .pre_balances
                    .get(*i)
                    .zip(meta.post_balances.get(*i))
                    .is_some_and(|(pre, post)| i128::from(*post) - i128::from(*pre) == -net)
        });
        let first = matches.next()?;
        matches.next().is_none().then(|| (*first.1).to_string())
    });
    (MovementKind::Transfer, counterparty)
}

pub(crate) fn derive_execution(
    tx_id: &TxId,
    tx: &Transaction,
    ctx: &EvidenceContext<'_>,
) -> DerivedExecution {
    let execution_id = ExecutionId {
        chain_id: ctx.chain_id,
        tx: tx_id.clone(),
    };
    let mut deriver = Deriver {
        ctx,
        tx,
        execution_id: execution_id.clone(),
        native: AssetId::native(ctx.chain_id),
        gaps: BTreeSet::new(),
        coverage: Vec::new(),
        reported_assets: BTreeSet::new(),
        movements: Vec::new(),
        learned: BTreeMap::new(),
    };

    if tx.signature() != Some(tx_id.as_str()) {
        deriver.gaps.insert(other(format!(
            "node returned signature {:?} for {tx_id}",
            tx.signature()
        )));
    }
    if tx.loaded_addresses_missing() {
        deriver.gaps.insert(EvidenceGap::LoadedAddressesMissing);
    }

    let timestamp = tx
        .block_time
        .and_then(|secs| DateTime::from_timestamp(secs, 0))
        .map(Timestamp::from);
    let finality = finality_for(ctx.head_slot, tx.slot, ctx.finality_confirmations);

    let status = match tx.succeeded() {
        Some(true) => ExecutionStatus::Success,
        Some(false) => ExecutionStatus::Failed,
        None => {
            deriver.gaps.insert(other(
                "transaction meta missing: status, fee and balances unknown",
            ));
            ExecutionStatus::Unknown
        }
    };

    let fee = deriver.fee();

    if tx.meta.is_some() {
        if tx
            .meta
            .as_ref()
            .is_some_and(|m| m.inner_instructions.is_none())
        {
            deriver.gaps.insert(EvidenceGap::InnerInstructionsMissing);
        }
        let changes = deriver.token_changes();
        deriver.learn(&changes);
        let synced: BTreeSet<String> = tx
            .token_instructions()
            .into_iter()
            .filter(|ix| ix.kind == TokenInstructionKind::SyncNative)
            .filter_map(|ix| ix.target().map(str::to_string))
            .collect();
        let wallets: Vec<WalletAddress> = ctx.tracked.wallets.iter().cloned().collect();
        for wallet in &wallets {
            deriver.lamport_movement(wallet, &changes, &synced);
        }
        for wallet in &wallets {
            deriver.token_movements(wallet, &changes, &synced);
        }
    }

    let execution = Execution {
        block_hash: None,
        id: execution_id,
        block: tx.slot,
        timestamp,
        status,
        fee,
        fee_included_in_movements: true,
        finality,
        order_refs: BTreeSet::new(),
        roles: BTreeSet::new(),
        discovered_via: BTreeSet::new(),
        gaps: deriver.gaps,
    };
    DerivedExecution {
        evidence: ExecutionEvidence {
            execution,
            movements: deriver.movements,
            gaps: deriver.coverage,
        },
        learned: deriver.learned,
    }
}
