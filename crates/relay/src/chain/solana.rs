//! Solana implementation of [`RelayChainReader`] on top of the `solana`
//! JSON-RPC crate.
//!
//! * `observe_balances`: `getTokenAccountsByOwner` (both token programs) per
//!   tracked wallet, then one `getMultipleAccounts` per batch of
//!   `[wallet system accounts + token accounts of tracked (owner, mint)]`,
//!   then `getTokenAccountsByOwner` once more: a token account created or
//!   closed around the snapshot cannot be summed correctly, so the affected
//!   holding's checkpoint is returned `pinned = false` with an `Unpinned`
//!   gap (see the private `balances` module). The **returned** context slot
//!   is the [`ChainPoint`](rengine_types::relay::ChainPoint); `at` is never
//!   used as `minContextSlot`, it only decides whether the read counts as
//!   pinned. Native SOL = system-account lamports only; a token holding =
//!   sum over all token accounts of `(owner, mint)`; wrapped SOL counts as
//!   the WSOL token only.
//! * `fetch_execution`: `getTransaction` → [`ExecutionEvidence`] (see the
//!   private `evidence` module); the fee payer's lamport diff already
//!   includes the fee.
//! * `discover_activity`: paginated `getSignaturesForAddress` walks over the
//!   owner and, when `scan_token_accounts` is on, every known token account
//!   (see the private `activity` module). With `scan_token_accounts` off a
//!   page is never `complete` and carries a wallet gap: incoming SPL
//!   transfers touch the wallet's token accounts without referencing the
//!   owner, so owner-only history cannot discover them. One page per account
//!   per call; `next_cursor` is always `Some` (an opaque JSON document
//!   holding the per-account bounds, like the EVM reader's "last scanned
//!   block"), `window.from` / `window.to` are slot bounds and the first
//!   `from` is remembered in the cursor as the floor of all later walks.
//!   Gaps collected by `observe_balances` (which has no gap channel of its
//!   own) are attached to the next activity page that is actually returned
//!   (a failed call leaves them pending) and can also be drained with
//!   [`SolanaRelayReader::take_gaps`].
//!
//! Every amount goes through the [`AssetRegistry`]; unknown mints, decimal
//! mismatches between node and registry, unparsable amounts and unsupported
//! Token-2022 extensions are reported as gaps instead of being guessed.

mod activity;
mod balances;
mod evidence;
#[cfg(test)]
mod tests;

pub use evidence::TokenAccountRef;

use self::{
    activity::{
        apply_page, page_limit, page_request, resolve_verification, ActivityCursor, PageOutcome,
        Verification, WalkCursor,
    },
    balances::{
        build_checkpoints, classify_token_accounts, tracked_mints, unpin_drifted_holdings,
        AccountBatch, BalanceContext, SlotSpan, TokenAccountListing,
    },
    evidence::{derive_execution, EvidenceContext},
};
use crate::{
    chain::{
        ActivityPage, ChainHead, DiscoveryWindow, ExecutionEvidence, RelayChainReader, TrackedSet,
    },
    config::ResolvedChain,
};
use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use parking_lot::Mutex;
use rengine_types::{
    relay::{
        Address, AssetId, AssetRegistry, BalanceCheckpoint, ChainId, CoverageGap, CoverageScope,
        GapKind, HoldingKey, TxId, VmKind, WalletAddress, WalletKey,
    },
    Timestamp,
};
use solana::{Commitment, RpcClient, RpcError, MAX_MULTIPLE_ACCOUNTS};
use std::{
    collections::{BTreeMap, BTreeSet},
    mem,
    sync::Arc,
};

pub struct SolanaRelayReader {
    rpc: RpcClient,
    chain: ResolvedChain,
    registry: Arc<AssetRegistry>,
    /// Token accounts seen through discovery or transaction history.
    token_accounts: Mutex<BTreeMap<String, TokenAccountRef>>,
    /// Gaps found where the trait offers no gap channel, keyed by
    /// [`CoverageGap::key`] so the buffer stays bounded.
    pending_gaps: Mutex<BTreeMap<String, CoverageGap>>,
}

impl SolanaRelayReader {
    pub fn new(rpc_url: &str, chain: ResolvedChain, registry: Arc<AssetRegistry>) -> Result<Self> {
        if chain.vm != VmKind::Svm {
            bail!(
                "[relay.chains.{}] SolanaRelayReader needs vm = svm, got {}",
                chain.venue,
                chain.vm
            );
        }
        let commitment: Commitment = chain
            .commitment
            .parse()
            .map_err(|e: RpcError| anyhow!("[relay.chains.{}].commitment: {e}", chain.venue))?;
        let rpc = RpcClient::new(rpc_url, commitment)
            .with_context(|| format!("[relay.chains.{}].rpc_url", chain.venue))?;
        Ok(Self {
            rpc,
            chain,
            registry,
            token_accounts: Mutex::new(BTreeMap::new()),
            pending_gaps: Mutex::new(BTreeMap::new()),
        })
    }

    pub const fn commitment(&self) -> Commitment {
        self.rpc.commitment()
    }

    /// Coverage gaps recorded by `observe_balances` / token-account
    /// discovery since the last drain. Also attached to the next
    /// `discover_activity` page that is returned successfully.
    pub fn take_gaps(&self) -> Vec<CoverageGap> {
        mem::take(&mut *self.pending_gaps.lock())
            .into_values()
            .collect()
    }

    /// Snapshot of the token accounts known to this reader.
    pub fn known_token_accounts(&self) -> BTreeMap<String, TokenAccountRef> {
        self.token_accounts.lock().clone()
    }

    fn record_gaps(&self, gaps: impl IntoIterator<Item = CoverageGap>) {
        let mut pending = self.pending_gaps.lock();
        for gap in gaps {
            let key = gap.key();
            match pending.get_mut(&key) {
                Some(existing) => {
                    existing.last_seen = gap.last_seen;
                    existing.detail = gap.detail;
                    existing.occurrences = existing.occurrences.saturating_add(1);
                }
                None => {
                    pending.insert(key, gap);
                }
            }
        }
    }

    fn wallet_scope(&self, wallet: &WalletAddress) -> CoverageScope {
        CoverageScope::Wallet(WalletKey {
            chain_id: self.chain.chain_id,
            wallet: wallet.clone(),
        })
    }

    fn holding_scope(&self, wallet: &WalletAddress, mint: &Address) -> CoverageScope {
        CoverageScope::Holding(HoldingKey {
            wallet: wallet.clone(),
            asset: AssetId::token(self.chain.chain_id, mint.clone()),
        })
    }

    /// `getTokenAccountsByOwner` for both token programs; refreshes the
    /// cache (accounts no longer listed are marked not live). Malformed or
    /// foreign entries become wallet gaps (`pending_gaps`).
    async fn refresh_token_accounts(
        &self,
        wallet: &WalletAddress,
        now: Timestamp,
    ) -> Result<TokenAccountListing> {
        let listed = self
            .rpc
            .list_token_accounts_by_owner(wallet.as_str())
            .await
            .with_context(|| format!("getTokenAccountsByOwner({wallet})"))?;
        let slots = SlotSpan {
            min: listed.min_slot,
            max: listed.max_slot,
        };
        let (discovered, gaps) =
            classify_token_accounts(self.chain.chain_id, wallet, listed.accounts, now);
        self.record_gaps(gaps);

        let mut cache = self.token_accounts.lock();
        for entry in cache.values_mut().filter(|r| &r.owner == wallet) {
            entry.live = false;
        }
        for account in &discovered {
            cache.insert(
                account.pubkey.clone(),
                TokenAccountRef {
                    owner: account.owner.clone(),
                    mint: account.mint.clone(),
                    program: Some(account.program),
                    live: true,
                    extension_issues: account.extension_issues.clone(),
                },
            );
        }
        drop(cache);
        Ok(TokenAccountListing {
            slots,
            accounts: discovered,
        })
    }

    /// `scan_token_accounts = false`: the owner's history alone misses every
    /// transaction that touches the wallet's token accounts without
    /// referencing the owner (incoming SPL transfers above all). Keyed by
    /// wallet scope + kind, so the state keeps one entry per wallet however
    /// often it is reported.
    fn owner_only_gap(&self, wallet: &WalletAddress, now: Timestamp) -> CoverageGap {
        CoverageGap::new(
            self.wallet_scope(wallet),
            GapKind::Other,
            "scan_token_accounts = false: only the owner's signature history is walked; \
             transactions that touch the wallet's token accounts without referencing the owner \
             (incoming SPL transfers) are not discovered",
            now,
        )
    }

    /// `getMultipleAccounts` in batches of [`MAX_MULTIPLE_ACCOUNTS`].
    async fn snapshot(&self, pubkeys: &[String]) -> Result<Vec<AccountBatch>> {
        let mut batches = Vec::new();
        for chunk in pubkeys.chunks(MAX_MULTIPLE_ACCOUNTS) {
            let keys: Vec<&str> = chunk.iter().map(String::as_str).collect();
            let (slot, accounts) = self
                .rpc
                .get_multiple_accounts(&keys)
                .await
                .context("getMultipleAccounts")?;
            batches.push(AccountBatch {
                slot,
                accounts: chunk.iter().cloned().zip(accounts).collect(),
            });
        }
        Ok(batches)
    }

    fn merge_learned(&self, learned: BTreeMap<String, TokenAccountRef>) {
        let mut cache = self.token_accounts.lock();
        for (pubkey, learned) in learned {
            match cache.get_mut(&pubkey) {
                Some(existing) => {
                    existing.owner = learned.owner;
                    existing.mint = learned.mint;
                    if existing.program.is_none() {
                        existing.program = learned.program;
                    }
                    if !learned.live {
                        existing.live = false;
                    }
                }
                None => {
                    cache.insert(pubkey, learned);
                }
            }
        }
    }

    /// One page of one account's signature walk, including the completeness
    /// probe when the walk ends.
    async fn walk_page(
        &self,
        account: &str,
        walk: &WalkCursor,
        window: &DiscoveryWindow,
        limit: usize,
        scope: &CoverageScope,
        now: Timestamp,
    ) -> Result<(PageOutcome, bool), RpcError> {
        let (before, until) = page_request(walk);
        let entries = self
            .rpc
            .get_signatures_for_address(account, before, until, limit)
            .await?;
        let mut outcome = apply_page(walk, &entries, window, limit, scope, now);
        let mut complete = true;
        if let Some(verification) = outcome.verify.take() {
            let probe = match &verification {
                Verification::AfterOldest { oldest, .. } => {
                    self.rpc
                        .get_signatures_for_address(account, Some(&oldest.signature), None, 1)
                        .await?
                }
                Verification::Newest { .. } => {
                    self.rpc
                        .get_signatures_for_address(account, None, None, 1)
                        .await?
                }
            };
            if let Some(gap) = resolve_verification(&verification, &probe, scope, now) {
                outcome.gaps.push(gap);
                complete = false;
            }
        }
        Ok((outcome, complete))
    }
}

#[async_trait]
impl RelayChainReader for SolanaRelayReader {
    fn chain_id(&self) -> ChainId {
        self.chain.chain_id
    }

    fn vm(&self) -> VmKind {
        VmKind::Svm
    }

    async fn head(&self) -> Result<ChainHead> {
        let number = self.rpc.get_slot().await.context("getSlot")?;
        let finalized = if self.rpc.commitment() == Commitment::Finalized {
            Some(number)
        } else {
            match self.rpc.get_slot_at(Commitment::Finalized).await {
                Ok(slot) => Some(slot),
                Err(e) => {
                    tracing::warn!(error = %e, "solana: getSlot(finalized) failed");
                    None
                }
            }
        };
        Ok(ChainHead {
            number,
            finalized,
            hash: None,
            timestamp: None,
        })
    }

    async fn observe_balances(
        &self,
        tracked: &TrackedSet,
        at: Option<u64>,
    ) -> Result<Vec<BalanceCheckpoint>> {
        let now = Timestamp::now();
        let chain_id = self.chain.chain_id;
        let native = AssetId::native(chain_id);
        let want_native = tracked.assets.contains(&native);
        let mints = tracked_mints(tracked, chain_id);

        let mut listings: BTreeMap<WalletAddress, TokenAccountListing> = BTreeMap::new();
        let mut discovered = Vec::new();
        for wallet in &tracked.wallets {
            let listing = self.refresh_token_accounts(wallet, now).await?;
            discovered.extend(
                listing
                    .accounts
                    .iter()
                    .filter(|account| mints.contains(&account.mint))
                    .cloned(),
            );
            listings.insert(wallet.clone(), listing);
        }

        let mut pubkeys: Vec<String> = Vec::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        if want_native {
            for wallet in &tracked.wallets {
                if seen.insert(wallet.as_str().to_string()) {
                    pubkeys.push(wallet.as_str().to_string());
                }
            }
        }
        for account in &discovered {
            if seen.insert(account.pubkey.clone()) {
                pubkeys.push(account.pubkey.clone());
            }
        }
        if pubkeys.is_empty() {
            return Ok(Vec::new());
        }
        let batches = self.snapshot(&pubkeys).await?;
        let ctx = BalanceContext {
            chain_id,
            tracked,
            registry: &self.registry,
            requested_at: at,
            now,
        };
        let mut result = build_checkpoints(&ctx, &discovered, &batches);

        // A token account created or closed while the snapshot was taken is
        // invisible to the sum: list the accounts once more and unpin the
        // holdings whose account set moved (or whose listings cannot be
        // shown to bracket the snapshot).
        if let Some(snapshot) = SlotSpan::of(batches.iter().map(|b| b.slot)) {
            for (wallet, before) in &listings {
                let after = match self.refresh_token_accounts(wallet, now).await {
                    Ok(listing) => Ok(listing),
                    Err(e) => Err(format!("{e:#}")),
                };
                let gaps = unpin_drifted_holdings(
                    &ctx,
                    wallet,
                    snapshot,
                    before,
                    after.as_ref().map_err(String::as_str),
                    &mut result.checkpoints,
                );
                result.gaps.extend(gaps);
            }
        }
        self.record_gaps(result.gaps);
        Ok(result.checkpoints)
    }

    async fn fetch_execution(
        &self,
        tx: &TxId,
        tracked: &TrackedSet,
    ) -> Result<Option<ExecutionEvidence>> {
        let network_timer = rengine_metrics::operational::Timer::new(format!(
            "relay|{}|execution_network",
            self.chain.chain_id
        ));
        let Some(transaction) = self
            .rpc
            .get_transaction(tx.as_str())
            .await
            .with_context(|| format!("getTransaction({tx})"))?
        else {
            return Ok(None);
        };
        let head_slot = self.rpc.get_slot().await.context("getSlot")?;
        let known = self.known_token_accounts();
        drop(network_timer);
        let _decode = rengine_metrics::operational::Timer::new(format!(
            "relay|{}|execution_decode",
            self.chain.chain_id
        ));
        let derived = derive_execution(
            tx,
            &transaction,
            &EvidenceContext {
                chain_id: self.chain.chain_id,
                tracked,
                registry: &self.registry,
                known_token_accounts: &known,
                head_slot,
                finality_confirmations: self.chain.finality_confirmations,
                now: Timestamp::now(),
            },
        );
        self.merge_learned(derived.learned);
        Ok(Some(derived.evidence))
    }

    async fn discover_activity(
        &self,
        wallet: &WalletAddress,
        cursor: Option<&str>,
        window: &DiscoveryWindow,
    ) -> Result<ActivityPage> {
        let mut page = self.discover_page(wallet, cursor, window).await?;
        // Gaps parked by `observe_balances` ride on a page that is actually
        // returned; when this call fails they stay pending for the next one.
        let mut gaps = self.take_gaps();
        gaps.append(&mut page.gaps);
        page.gaps = gaps;
        Ok(page)
    }
}

impl SolanaRelayReader {
    /// One `discover_activity` page without the pending-gap handover.
    async fn discover_page(
        &self,
        wallet: &WalletAddress,
        cursor: Option<&str>,
        window: &DiscoveryWindow,
    ) -> Result<ActivityPage> {
        let now = Timestamp::now();
        let limit = page_limit(window);
        let mut cursor = ActivityCursor::parse(cursor);
        let wallet_scope = self.wallet_scope(wallet);
        let mut page = ActivityPage {
            txs: Vec::new(),
            next_cursor: None,
            complete: true,
            gaps: Vec::new(),
        };
        let mut seen: BTreeSet<TxId> = BTreeSet::new();

        let (outcome, complete) = self
            .walk_page(
                wallet.as_str(),
                &cursor.owner,
                window,
                limit,
                &wallet_scope,
                now,
            )
            .await
            .with_context(|| format!("getSignaturesForAddress({wallet})"))?;
        page.complete &= complete;
        page.gaps.extend(outcome.gaps);
        for tx in outcome.txs {
            if seen.insert(tx.clone()) {
                page.txs.push(tx);
            }
        }
        cursor.owner = outcome.walk;

        if self.chain.scan_token_accounts {
            let live = self.refresh_token_accounts(wallet, now).await?.accounts;
            let live_keys: BTreeSet<&str> = live.iter().map(|d| d.pubkey.as_str()).collect();
            // Live accounts, accounts remembered from history and accounts
            // already in the cursor: closed accounts keep being walked so
            // their history is not lost.
            let mut candidates: BTreeMap<String, Option<Address>> = live
                .iter()
                .map(|d| (d.pubkey.clone(), Some(d.mint.clone())))
                .collect();
            for (pubkey, known) in self.known_token_accounts() {
                if &known.owner == wallet {
                    candidates.entry(pubkey).or_insert(Some(known.mint));
                }
            }
            for pubkey in cursor.token_accounts.keys() {
                candidates.entry(pubkey.clone()).or_insert(None);
            }

            for (pubkey, mint) in candidates {
                let scope = mint.as_ref().map_or_else(
                    || wallet_scope.clone(),
                    |mint| self.holding_scope(wallet, mint),
                );
                let mut walk = cursor
                    .token_accounts
                    .get(&pubkey)
                    .cloned()
                    .unwrap_or_default();
                let is_live = live_keys.contains(pubkey.as_str());
                if is_live {
                    // Re-created (e.g. an ATA opened again): walk it like a
                    // live account from now on.
                    walk.closed_final = false;
                }
                if !walk.needs_walk(is_live) {
                    cursor.token_accounts.insert(pubkey, walk);
                    continue;
                }
                match self
                    .walk_page(&pubkey, &walk, window, limit, &scope, now)
                    .await
                {
                    Ok((mut outcome, complete)) => {
                        if !is_live && walk.is_fresh() && outcome.page_len == 0 {
                            page.gaps.push(CoverageGap::new(
                                scope,
                                GapKind::ClosedAccountUnrecoverable,
                                format!(
                                    "token account {pubkey} no longer exists and the node lists no history for it"
                                ),
                                now,
                            ));
                            page.complete = false;
                        }
                        page.complete &= complete;
                        page.gaps.extend(outcome.gaps);
                        for tx in outcome.txs {
                            if seen.insert(tx.clone()) {
                                page.txs.push(tx);
                            }
                        }
                        if !is_live && !outcome.more {
                            outcome.walk.closed_final = true;
                        }
                        cursor.token_accounts.insert(pubkey, outcome.walk);
                    }
                    Err(e) => {
                        let kind = if is_live {
                            GapKind::RpcError
                        } else {
                            GapKind::ClosedAccountUnrecoverable
                        };
                        page.gaps.push(CoverageGap::new(
                            scope,
                            kind,
                            format!("getSignaturesForAddress({pubkey}): {e}"),
                            now,
                        ));
                        page.complete = false;
                        cursor.token_accounts.insert(pubkey, walk);
                    }
                }
            }
        } else {
            page.gaps.push(self.owner_only_gap(wallet, now));
            page.complete = false;
        }

        page.next_cursor = Some(cursor.encode());
        Ok(page)
    }
}
