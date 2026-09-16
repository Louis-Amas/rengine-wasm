//! Pure mapping from `getMultipleAccounts` snapshots to
//! [`BalanceCheckpoint`]s.
//!
//! * Native SOL = lamports of the wallet's own system account. Lamports
//!   sitting on token accounts (rent, wrapped-SOL backing) are never added.
//! * A token holding = sum of `tokenAmount.amount` over every token account
//!   of `(owner, mint)` that still exists in the snapshot, reported with
//!   [`ObservationSource::SolanaTokenAccounts`].
//! * The chain point is the slot the node **returned**; `pinned` is false
//!   when batches answered at different slots or when the caller asked for a
//!   specific slot and the node answered at another one.
//! * The token accounts are listed *before* the snapshot, so an account
//!   created in between is missing from the sum although the checkpoint
//!   claims to be pinned. The caller therefore lists them once more *after*
//!   the snapshot ([`unpin_drifted_holdings`]): a holding stays pinned only
//!   when both listings agree and their slots bracket the snapshot slot.

use crate::chain::TrackedSet;
use rengine_types::{
    relay::{
        Address, Amount, AssetId, AssetRef, AssetRegistry, BalanceCheckpoint, ChainId, ChainPoint,
        ConversionError, CoverageGap, CoverageScope, GapKind, HoldingKey, ObservationSource,
        RawUnits, WalletAddress, WalletKey,
    },
    Timestamp,
};
use solana::{Account, KeyedAccount, TokenProgram};
use std::collections::{BTreeMap, BTreeSet};

/// Token account found through `getTokenAccountsByOwner`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DiscoveredTokenAccount {
    pub pubkey: String,
    pub owner: Address,
    pub mint: Address,
    pub program: TokenProgram,
    /// Token-2022 extension caveats (`ExtensionReport::issues`).
    pub extension_issues: Vec<String>,
}

/// Inclusive range of context slots a set of RPC answers was served at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SlotSpan {
    pub min: u64,
    pub max: u64,
}

impl SlotSpan {
    pub(crate) const fn single(slot: u64) -> Self {
        Self {
            min: slot,
            max: slot,
        }
    }

    /// `None` for no slots at all.
    pub(crate) fn of(slots: impl IntoIterator<Item = u64>) -> Option<Self> {
        let mut slots = slots.into_iter();
        let first = slots.next()?;
        Some(slots.fold(Self::single(first), |span, slot| Self {
            min: span.min.min(slot),
            max: span.max.max(slot),
        }))
    }

    /// Every slot of `self` is at or before every slot of `other`.
    pub(crate) const fn precedes(self, other: Self) -> bool {
        self.max <= other.min
    }
}

/// One wallet's token accounts as listed by `getTokenAccountsByOwner`
/// (both programs), with the slots of the listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TokenAccountListing {
    pub slots: SlotSpan,
    pub accounts: Vec<DiscoveredTokenAccount>,
}

/// Pure part of token-account discovery: keeps the parsed token accounts
/// that really belong to `wallet`; everything else in the answer becomes a
/// wallet-scoped gap instead of being dropped silently.
pub(crate) fn classify_token_accounts(
    chain_id: ChainId,
    wallet: &WalletAddress,
    keyed: Vec<KeyedAccount>,
    now: Timestamp,
) -> (Vec<DiscoveredTokenAccount>, Vec<CoverageGap>) {
    let scope = || {
        CoverageScope::Wallet(WalletKey {
            chain_id,
            wallet: wallet.clone(),
        })
    };
    let mut discovered = Vec::with_capacity(keyed.len());
    let mut gaps = Vec::new();
    for keyed in keyed {
        let parsed = match keyed.account.token_account() {
            Ok(Some(parsed)) => parsed,
            Ok(None) => {
                gaps.push(CoverageGap::new(
                    scope(),
                    GapKind::Other,
                    format!(
                        "getTokenAccountsByOwner returned {} which is not a parsed token account",
                        keyed.pubkey
                    ),
                    now,
                ));
                continue;
            }
            Err(e) => {
                gaps.push(CoverageGap::new(
                    scope(),
                    GapKind::Other,
                    format!("token account {} not decodable: {e}", keyed.pubkey),
                    now,
                ));
                continue;
            }
        };
        let (Ok(owner), Ok(mint)) = (
            Address::svm(&parsed.info.owner),
            Address::svm(&parsed.info.mint),
        ) else {
            gaps.push(CoverageGap::new(
                scope(),
                GapKind::Other,
                format!(
                    "token account {} has an undecodable owner or mint",
                    keyed.pubkey
                ),
                now,
            ));
            continue;
        };
        if &owner != wallet {
            gaps.push(CoverageGap::new(
                scope(),
                GapKind::Other,
                format!(
                    "getTokenAccountsByOwner({wallet}) returned {} owned by {owner}",
                    keyed.pubkey
                ),
                now,
            ));
            continue;
        }
        discovered.push(DiscoveredTokenAccount {
            pubkey: keyed.pubkey,
            owner,
            mint,
            program: parsed.program,
            extension_issues: parsed.info.extension_report().issues(),
        });
    }
    (discovered, gaps)
}

/// Post-snapshot check for one wallet: compares the token accounts listed
/// `before` the snapshot with the ones listed `after` it (`Err` = the
/// re-listing failed). A tracked mint whose account set changed, or every
/// tracked mint when the listings cannot be trusted to bracket the snapshot,
/// gets its checkpoint marked `pinned = false` plus an
/// [`GapKind::Unpinned`] gap saying why. Native SOL is never affected: the
/// wallet's system account is always part of the snapshot.
pub(crate) fn unpin_drifted_holdings(
    ctx: &BalanceContext<'_>,
    wallet: &WalletAddress,
    snapshot: SlotSpan,
    before: &TokenAccountListing,
    after: Result<&TokenAccountListing, &str>,
    checkpoints: &mut [BalanceCheckpoint],
) -> Vec<CoverageGap> {
    let mints = tracked_mints(ctx.tracked, ctx.chain_id);
    let all_mints = |reason: String| -> BTreeMap<Address, String> {
        mints
            .iter()
            .map(|mint| (mint.clone(), reason.clone()))
            .collect()
    };
    let reasons: BTreeMap<Address, String> = match after {
        Err(e) => all_mints(format!(
            "token accounts could not be re-listed after the snapshot at slot {}..={}: {e}",
            snapshot.min, snapshot.max
        )),
        Ok(after) if !before.slots.precedes(snapshot) || !snapshot.precedes(after.slots) => {
            all_mints(format!(
                "token-account listings (slots {}..={} before, {}..={} after) do not bracket the \
                 snapshot at slot {}..={}; an account created or closed meanwhile may be missing \
                 from the sum",
                before.slots.min,
                before.slots.max,
                after.slots.min,
                after.slots.max,
                snapshot.min,
                snapshot.max
            ))
        }
        Ok(after) => {
            let accounts_of = |listing: &TokenAccountListing, mint: &Address| -> BTreeSet<String> {
                listing
                    .accounts
                    .iter()
                    .filter(|a| &a.owner == wallet && &a.mint == mint)
                    .map(|a| a.pubkey.clone())
                    .collect()
            };
            mints
                .iter()
                .filter_map(|mint| {
                    let was = accounts_of(before, mint);
                    let is = accounts_of(after, mint);
                    if was == is {
                        return None;
                    }
                    let added: Vec<&str> = is.difference(&was).map(String::as_str).collect();
                    let removed: Vec<&str> = was.difference(&is).map(String::as_str).collect();
                    Some((
                        mint.clone(),
                        format!(
                            "token accounts for {mint} changed between discovery (slot {}..={}) \
                             and re-listing (slot {}..={}): added [{}], removed [{}]; the snapshot \
                             at slot {}..={} may miss one of them",
                            before.slots.min,
                            before.slots.max,
                            after.slots.min,
                            after.slots.max,
                            added.join(", "),
                            removed.join(", "),
                            snapshot.min,
                            snapshot.max
                        ),
                    ))
                })
                .collect()
        }
    };

    let mut gaps = Vec::new();
    for checkpoint in checkpoints
        .iter_mut()
        .filter(|c| &c.key.wallet == wallet && c.key.asset.chain_id == ctx.chain_id)
    {
        let Some(reason) = checkpoint
            .key
            .asset
            .asset
            .token()
            .and_then(|mint| reasons.get(mint))
        else {
            continue;
        };
        checkpoint.at.pinned = false;
        gaps.push(CoverageGap::new(
            CoverageScope::Holding(checkpoint.key.clone()),
            GapKind::Unpinned,
            reason.clone(),
            ctx.now,
        ));
    }
    gaps
}

/// One `getMultipleAccounts` answer: the context slot plus the requested
/// pubkeys with what the node returned for each.
#[derive(Clone, Debug)]
pub(crate) struct AccountBatch {
    pub slot: u64,
    pub accounts: Vec<(String, Option<Account>)>,
}

pub(crate) struct BalanceContext<'a> {
    pub chain_id: ChainId,
    pub tracked: &'a TrackedSet,
    pub registry: &'a AssetRegistry,
    /// Slot the caller asked to observe at (`None` = latest).
    pub requested_at: Option<u64>,
    pub now: Timestamp,
}

#[derive(Debug, Default)]
pub(crate) struct Checkpoints {
    pub checkpoints: Vec<BalanceCheckpoint>,
    pub gaps: Vec<CoverageGap>,
}

/// Mints on this chain that get checkpoints.
pub(crate) fn tracked_mints(tracked: &TrackedSet, chain_id: ChainId) -> BTreeSet<Address> {
    tracked
        .assets
        .iter()
        .filter(|asset| asset.chain_id == chain_id)
        .filter_map(|asset| match &asset.asset {
            AssetRef::Token(mint) => Some(mint.clone()),
            AssetRef::Native => None,
        })
        .collect()
}

pub(crate) fn build_checkpoints(
    ctx: &BalanceContext<'_>,
    discovered: &[DiscoveredTokenAccount],
    batches: &[AccountBatch],
) -> Checkpoints {
    let mut out = Checkpoints::default();
    let Some(first) = batches.first() else {
        return out;
    };
    let slot = first.slot;
    let consistent = batches.iter().all(|b| b.slot == slot);
    if !consistent {
        let slots: Vec<u64> = batches.iter().map(|b| b.slot).collect();
        out.gaps.push(CoverageGap::new(
            CoverageScope::Source("solana".into()),
            GapKind::Unpinned,
            format!("getMultipleAccounts batches answered at different slots {slots:?}"),
            ctx.now,
        ));
    }
    let pinned = consistent && ctx.requested_at.is_none_or(|at| at == slot);
    let at = ChainPoint {
        number: slot,
        pinned,
        hash: None,
    };
    let snapshot: BTreeMap<&str, Option<&Account>> = batches
        .iter()
        .flat_map(|b| b.accounts.iter())
        .map(|(pubkey, account)| (pubkey.as_str(), account.as_ref()))
        .collect();

    let native = AssetId::native(ctx.chain_id);
    let want_native = ctx.tracked.assets.contains(&native);
    let mints = tracked_mints(ctx.tracked, ctx.chain_id);

    for wallet in &ctx.tracked.wallets {
        if want_native {
            native_checkpoint(ctx, &mut out, &snapshot, wallet, &native, &at);
        }
        for mint in &mints {
            token_checkpoint(ctx, &mut out, &snapshot, discovered, wallet, mint, &at);
        }
    }
    out
}

fn holding(wallet: &WalletAddress, asset: &AssetId) -> HoldingKey {
    HoldingKey {
        wallet: wallet.clone(),
        asset: asset.clone(),
    }
}

fn conversion_gap(ctx: &BalanceContext<'_>, key: HoldingKey, err: &ConversionError) -> CoverageGap {
    let kind = match err {
        ConversionError::Unsupported { .. } => GapKind::UnsupportedAsset,
        ConversionError::Amount { .. } => GapKind::AccountingError,
    };
    CoverageGap::new(CoverageScope::Holding(key), kind, err.to_string(), ctx.now)
}

fn native_checkpoint(
    ctx: &BalanceContext<'_>,
    out: &mut Checkpoints,
    snapshot: &BTreeMap<&str, Option<&Account>>,
    wallet: &WalletAddress,
    native: &AssetId,
    at: &ChainPoint,
) {
    let key = holding(wallet, native);
    let lamports = match snapshot.get(wallet.as_str()) {
        Some(Some(account)) => u128::from(account.lamports),
        // No account at this slot means zero lamports: that is the chain's
        // answer, not a default.
        Some(None) => 0,
        None => {
            out.gaps.push(CoverageGap::new(
                CoverageScope::Holding(key),
                GapKind::RpcError,
                "wallet account missing from the getMultipleAccounts snapshot",
                ctx.now,
            ));
            return;
        }
    };
    match ctx.registry.convert(native, &RawUnits::from_u128(lamports)) {
        Ok(balance) => out.checkpoints.push(BalanceCheckpoint {
            key,
            balance,
            at: at.clone(),
            observed_at: ctx.now,
            source: ObservationSource::SolanaAccount,
        }),
        Err(e) => out.gaps.push(conversion_gap(ctx, key, &e)),
    }
}

fn token_checkpoint(
    ctx: &BalanceContext<'_>,
    out: &mut Checkpoints,
    snapshot: &BTreeMap<&str, Option<&Account>>,
    discovered: &[DiscoveredTokenAccount],
    wallet: &WalletAddress,
    mint: &Address,
    at: &ChainPoint,
) {
    let asset = AssetId::token(ctx.chain_id, mint.clone());
    let key = holding(wallet, &asset);
    let decimals = match ctx.registry.decimals(&asset) {
        Ok(decimals) => decimals,
        Err(e) => {
            out.gaps.push(conversion_gap(ctx, key, &e));
            return;
        }
    };
    let mut total = match Amount::zero(decimals) {
        Ok(zero) => zero,
        Err(e) => {
            out.gaps.push(CoverageGap::new(
                CoverageScope::Holding(key),
                GapKind::AccountingError,
                e.to_string(),
                ctx.now,
            ));
            return;
        }
    };
    let mut counted: u32 = 0;
    for account in discovered
        .iter()
        .filter(|d| &d.owner == wallet && &d.mint == mint)
    {
        let parsed = match snapshot.get(account.pubkey.as_str()) {
            Some(Some(raw)) => raw.token_account(),
            // Closed between discovery and the snapshot: it holds nothing at
            // this slot.
            Some(None) => continue,
            None => {
                out.gaps.push(CoverageGap::new(
                    CoverageScope::Holding(key),
                    GapKind::RpcError,
                    format!(
                        "token account {} missing from the getMultipleAccounts snapshot",
                        account.pubkey
                    ),
                    ctx.now,
                ));
                return;
            }
        };
        let info = match parsed {
            Ok(Some(parsed)) => parsed.info,
            Ok(None) => {
                out.gaps.push(CoverageGap::new(
                    CoverageScope::Holding(key),
                    GapKind::Other,
                    format!("{} is no longer a token account", account.pubkey),
                    ctx.now,
                ));
                return;
            }
            Err(e) => {
                out.gaps.push(CoverageGap::new(
                    CoverageScope::Holding(key),
                    GapKind::Other,
                    format!("token account {} not decodable: {e}", account.pubkey),
                    ctx.now,
                ));
                return;
            }
        };
        if info.owner != wallet.as_str() || info.mint != mint.as_str() {
            out.gaps.push(CoverageGap::new(
                CoverageScope::Holding(key),
                GapKind::Other,
                format!(
                    "token account {} changed owner/mint between discovery and snapshot",
                    account.pubkey
                ),
                ctx.now,
            ));
            return;
        }
        if info.token_amount.decimals != decimals {
            out.gaps.push(CoverageGap::new(
                CoverageScope::Asset(asset),
                GapKind::MetadataConflict,
                format!(
                    "rpc reports {} decimals for {mint}, registry has {decimals}",
                    info.token_amount.decimals
                ),
                ctx.now,
            ));
            return;
        }
        let amount = match info
            .token_amount
            .raw()
            .map_err(|source| ConversionError::Amount {
                id: asset.clone(),
                source,
            })
            .and_then(|raw| ctx.registry.convert(&asset, &raw))
        {
            Ok(amount) => amount,
            Err(e) => {
                out.gaps.push(conversion_gap(ctx, key, &e));
                return;
            }
        };
        total = match total.checked_add(&amount) {
            Ok(total) => total,
            Err(e) => {
                out.gaps.push(CoverageGap::new(
                    CoverageScope::Holding(key),
                    GapKind::AccountingError,
                    e.to_string(),
                    ctx.now,
                ));
                return;
            }
        };
        counted += 1;
        if !account.extension_issues.is_empty() {
            out.gaps.push(CoverageGap::new(
                CoverageScope::Holding(key.clone()),
                GapKind::Other,
                format!(
                    "token-2022 extensions on {}: {}",
                    account.pubkey,
                    account.extension_issues.join("; ")
                ),
                ctx.now,
            ));
        }
        if info.is_frozen() {
            out.gaps.push(CoverageGap::new(
                CoverageScope::Holding(key.clone()),
                GapKind::Other,
                format!(
                    "token account {} is frozen; balance counted but not spendable",
                    account.pubkey
                ),
                ctx.now,
            ));
        }
    }
    out.checkpoints.push(BalanceCheckpoint {
        key,
        balance: total,
        at: at.clone(),
        observed_at: ctx.now,
        source: ObservationSource::SolanaTokenAccounts { accounts: counted },
    });
}
