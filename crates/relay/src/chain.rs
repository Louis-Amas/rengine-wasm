//! Chain-reader contract shared by the EVM and Solana Relay readers.
//!
//! Implementations turn raw chain data into the typed evidence
//! (`rengine_types::relay`) the tracker feeds through `Action::Relay`. They
//! must:
//!
//! * tie every balance observation to an explicit
//!   [`ChainPoint`](rengine_types::relay::ChainPoint) and mark it
//!   `pinned = false` when the read could not be pinned;
//! * convert every amount through the [`AssetRegistry`] (never default
//!   decimals, never floats, never `uiAmount`);
//! * report what they could not establish as [`CoverageGap`]s / evidence
//!   gaps instead of silently omitting it.

pub mod evm;
pub(crate) mod monitored;
pub mod solana;

use anyhow::Result;
use async_trait::async_trait;
use rengine_types::{
    relay::{
        AssetId, AssetRegistry, BalanceCheckpoint, ChainId, CoverageGap, Execution, HoldingKey,
        Movement, TxId, VmKind, WalletAddress,
    },
    Timestamp,
};
use std::{collections::BTreeSet, sync::Arc};

/// Latest chain position.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChainHead {
    /// Block number (EVM) / slot (Solana).
    pub number: u64,
    /// Finalized block/slot when the RPC exposes one.
    pub finalized: Option<u64>,
    pub hash: Option<String>,
    pub timestamp: Option<Timestamp>,
}

/// Wallets and assets the tracker watches on one chain, plus the registry
/// used to convert amounts.
#[derive(Clone)]
pub struct TrackedSet {
    pub chain_id: ChainId,
    pub vm: VmKind,
    pub wallets: BTreeSet<WalletAddress>,
    /// Assets that get balance checkpoints. Movements in other supported
    /// assets are still recorded when observed.
    pub assets: BTreeSet<AssetId>,
    pub registry: Arc<AssetRegistry>,
}

impl TrackedSet {
    pub fn is_tracked(&self, wallet: &WalletAddress) -> bool {
        self.wallets.contains(wallet)
    }

    /// Every (wallet, asset) pair to checkpoint.
    pub fn holdings(&self) -> Vec<HoldingKey> {
        self.wallets
            .iter()
            .flat_map(|wallet| {
                self.assets.iter().map(move |asset| HoldingKey {
                    wallet: wallet.clone(),
                    asset: asset.clone(),
                })
            })
            .collect()
    }
}

/// Everything a reader established about one execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutionEvidence {
    pub execution: Execution,
    /// Movements affecting tracked wallets only.
    pub movements: Vec<Movement>,
    /// Coverage problems discovered while reading (unsupported assets,
    /// tracing unavailable, ...). Evidence gaps that concern only this
    /// execution also live in `execution.gaps`.
    pub gaps: Vec<CoverageGap>,
}

/// Bounds for order-independent activity discovery.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiscoveryWindow {
    /// Inclusive lower bound (block / slot). `None` = as far back as the
    /// reader can go.
    pub from: Option<u64>,
    /// Inclusive upper bound. `None` = head.
    pub to: Option<u64>,
    /// Max transactions per page.
    pub limit: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActivityPage {
    pub txs: Vec<TxId>,
    /// Opaque cursor to persist and hand back on the next call (EVM: last
    /// scanned block; Solana: a JSON document with per-account bounds).
    /// Readers return it even when nothing new was found — callers detect
    /// "nothing more" by an unchanged cursor plus empty `txs`, never by
    /// `None`, which only means the reader has no position to resume from.
    pub next_cursor: Option<String>,
    /// False when the reader knows it did not see everything in the window
    /// (RPC history limits, missing tracing, closed token accounts). The
    /// specifics are in `gaps`.
    pub complete: bool,
    pub gaps: Vec<CoverageGap>,
}

#[async_trait]
pub trait RelayChainReader: Send + Sync {
    fn chain_id(&self) -> ChainId;
    fn vm(&self) -> VmKind;

    async fn head(&self) -> Result<ChainHead>;

    /// Observe the balances of every tracked holding at one explicit chain
    /// point. `at = None` means "latest, but report the block/slot actually
    /// used". Returned checkpoints must all carry the same `at.number` and
    /// `at.pinned` must reflect whether the read was really pinned there.
    async fn observe_balances(
        &self,
        tracked: &TrackedSet,
        at: Option<u64>,
    ) -> Result<Vec<BalanceCheckpoint>>;

    /// Fetch a transaction and derive its movements for `tracked` wallets.
    /// `Ok(None)` when the chain does not know the transaction (yet).
    async fn fetch_execution(
        &self,
        tx: &TxId,
        tracked: &TrackedSet,
    ) -> Result<Option<ExecutionEvidence>>;

    /// Discover transactions touching `wallet` independently of Relay order
    /// references (incoming transfers, manual movements, refunds without an
    /// order link).
    async fn discover_activity(
        &self,
        wallet: &WalletAddress,
        cursor: Option<&str>,
        window: &DiscoveryWindow,
    ) -> Result<ActivityPage>;
}
