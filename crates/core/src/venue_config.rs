use anyhow::{anyhow, Result};
use rengine_config::{EvmReaderConfig, ReaderKind};
use rengine_db::DuckDb;
use rengine_interfaces::db::{MarketMetadataRepository, MarketSelectionRepository};
use rengine_types::{
    db::{MarketMetadataDb, MarketSelectionDb},
    Instrument, InstrumentDetails, Mapping, MappingInner, Venue,
};
use std::{collections::HashMap, sync::Arc};
use tokio::sync::{mpsc, oneshot};

/// Commands that reach the `Engine` through the crank loop. Kept separate
/// from `ExecutionRequest` so venue-config plumbing doesn't pollute the hot
/// trading path.
pub enum VenueCommand {
    ChainSettlement {
        command: rengine_types::relay::settlement::Command,
        resp: oneshot::Sender<Result<u64>>,
    },
    /// Persist a new trade-ledger boundary without deleting historical evidence.
    ResetRelayExposure {
        resp: oneshot::Sender<Result<rengine_types::relay::ExposureReset>>,
    },
    SetEnabledMarkets {
        venue: Venue,
        markets: Vec<MarketSelectionDb>,
        resp: oneshot::Sender<Result<()>>,
    },
    /// Ask the engine to force an on-demand metadata refresh for `venue`
    /// without waiting for the next scheduled poll. Useful from the MCP
    /// surface when an agent wants the freshest volume/liquidity numbers
    /// before deciding to enable a market.
    RefreshMarketMetadata {
        venue: Venue,
        resp: oneshot::Sender<Result<usize>>,
    },
    /// Extend `venue`'s mapping with extra instruments at runtime, persist
    /// the metadata rows, append to the persisted enabled-market selection,
    /// and respawn the venue's public reader so it picks up the new
    /// subscriptions. Used when the user picks a Polymarket market from
    /// `/venues/polymarket/search` results that wasn't in the startup
    /// catalogue (capped by `max_markets`).
    ///
    /// The `mapping_fragment` is merged atomically via [`Mapping::extend`]
    /// so reads on the trading hot path see either the old or new mapping
    /// without locks.
    ExtendAndEnable {
        venue: Venue,
        mapping_fragment: MappingInner,
        metadata: Vec<MarketMetadataDb>,
        markets_to_enable: Vec<MarketSelectionDb>,
        resp: oneshot::Sender<Result<()>>,
    },
    /// Add a new EVM reader chain, or replace an existing one (same `venue`
    /// overrides — whether it was declared in TOML or added earlier from the
    /// UI). The engine validates the RPC, swaps the live reader, persists the
    /// config for restart-survival, and auto-wires the shared-signer executor.
    /// "Update the RPC url" is just this command with the same venue and new
    /// urls.
    AddOrUpdateEvmReader {
        venue: Venue,
        config: EvmReaderConfig,
        resp: oneshot::Sender<Result<()>>,
    },
    /// Tear down an EVM reader chain (and its auto-executor) and forget it.
    RemoveEvmReader {
        venue: Venue,
        resp: oneshot::Sender<Result<()>>,
    },
}

/// Clone-able handle the HTTP API and MCP server use to inspect the
/// configured venues, discover available instruments, read the persisted
/// market selection, and ask the engine to apply a new one.
#[derive(Clone)]
pub struct VenueConfigurator {
    reader_kinds: Arc<HashMap<Venue, ReaderKind>>,
    mappings: Mapping,
    db: Arc<DuckDb>,
    cmd_tx: mpsc::UnboundedSender<VenueCommand>,
}

impl VenueConfigurator {
    /// The returned journal sequence is acknowledged only after durable commit.
    pub async fn chain_settlement(
        &self,
        command: rengine_types::relay::settlement::Command,
    ) -> Result<u64> {
        let (resp, rx) = oneshot::channel();
        self.cmd_tx
            .send(VenueCommand::ChainSettlement { command, resp })
            .map_err(|_| anyhow!("engine command channel is closed"))?;
        rx.await.map_err(|_| {
            anyhow!("engine stopped before acknowledging settlement; retry the same command")
        })?
    }

    pub async fn reset_relay_exposure(&self) -> Result<rengine_types::relay::ExposureReset> {
        let (resp, rx) = oneshot::channel();
        self.cmd_tx
            .send(VenueCommand::ResetRelayExposure { resp })
            .map_err(|_| anyhow!("engine command channel is closed"))?;
        rx.await
            .map_err(|_| anyhow!("engine stopped before acknowledging exposure reset"))?
    }

    pub fn new(
        reader_kinds: HashMap<Venue, ReaderKind>,
        mappings: Mapping,
        db: Arc<DuckDb>,
        cmd_tx: mpsc::UnboundedSender<VenueCommand>,
    ) -> Self {
        Self {
            reader_kinds: Arc::new(reader_kinds),
            mappings,
            db,
            cmd_tx,
        }
    }

    /// Configured venues and their reader kind. Used for the venue-tab list
    /// in the UI.
    pub fn venues(&self) -> Vec<(Venue, ReaderKind)> {
        let mut v: Vec<_> = self
            .reader_kinds
            .iter()
            .map(|(venue, kind)| (venue.clone(), *kind))
            .collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    }

    /// Every instrument the venue's mapping knows about. This is the
    /// superset the user can pick from in the UI, regardless of what's
    /// currently enabled.
    pub fn instruments(
        &self,
        venue: &Venue,
    ) -> Vec<(rengine_types::Instrument, InstrumentDetails)> {
        let Some(instruments) = self.mappings.instruments(venue) else {
            return Vec::new();
        };
        let mut v: Vec<_> = instruments
            .iter()
            .map(|(k, d)| (k.clone(), d.clone()))
            .collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    }

    pub async fn enabled_markets(&self, venue: Venue) -> Result<Vec<MarketSelectionDb>> {
        self.db.list_markets(venue).await
    }

    /// Translate a venue-native instrument (e.g. `"ETH"`, `"@151"`) into its
    /// canonical `base/quote-market_type` form (e.g. `"eth/usdc-perp"`). Used
    /// at the API boundary so UI callers speak in canonical keys and don't
    /// leak exchange-specific symbol shapes.
    pub fn to_canonical(
        &self,
        venue: &Venue,
        native: &rengine_types::Instrument,
    ) -> Option<rengine_types::Instrument> {
        self.mappings
            .map_instrument(venue, native)
            .ok()
            .map(|d| d.key())
    }

    /// Inverse of [`Self::to_canonical`]: canonical key → venue-native.
    pub fn to_native(
        &self,
        venue: &Venue,
        canonical: &rengine_types::Instrument,
    ) -> Option<rengine_types::Instrument> {
        self.mappings.reverse_map_instrument(venue, canonical).ok()
    }

    /// Ask the engine to persist + apply a new selection for `venue`.
    /// Blocks on the engine's oneshot response so callers know whether the
    /// restart actually happened.
    pub async fn set_enabled_markets(
        &self,
        venue: Venue,
        markets: Vec<MarketSelectionDb>,
    ) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.cmd_tx
            .send(VenueCommand::SetEnabledMarkets {
                venue,
                markets,
                resp: resp_tx,
            })
            .map_err(|_| anyhow!("engine venue-command channel closed"))?;
        resp_rx.await?
    }

    /// Read every persisted [`MarketMetadataDb`] row for `venue`. Returns an
    /// empty vec when the venue hasn't populated any rows yet (e.g. fresh
    /// CEX adapter that hasn't overridden `fetch_market_metadata`).
    pub async fn market_metadata(&self, venue: Venue) -> Result<Vec<MarketMetadataDb>> {
        self.db.list_market_metadata(venue).await
    }

    /// Point-query: single-instrument metadata. Returns `None` when no row
    /// has been persisted yet.
    pub async fn market_metadata_for(
        &self,
        venue: Venue,
        instrument: Instrument,
    ) -> Result<Option<MarketMetadataDb>> {
        self.db.get_market_metadata(venue, instrument).await
    }

    /// Extend the live mapping for `venue` with extra instruments and add
    /// them to the persisted enabled-market list in one shot. Used when a
    /// user picks a market from a search result that the startup catalogue
    /// didn't materialise (because `max_markets` was below it in the
    /// volume-sorted Gamma list).
    ///
    /// The engine handles this on the crank, so the mapping update + DB
    /// writes + reader restart all happen serialised against trading
    /// activity for the venue. Returns once the new reader is up.
    pub async fn extend_and_enable(
        &self,
        venue: Venue,
        mapping_fragment: MappingInner,
        metadata: Vec<MarketMetadataDb>,
        markets_to_enable: Vec<MarketSelectionDb>,
    ) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.cmd_tx
            .send(VenueCommand::ExtendAndEnable {
                venue,
                mapping_fragment,
                metadata,
                markets_to_enable,
                resp: resp_tx,
            })
            .map_err(|_| anyhow!("engine venue-command channel closed"))?;
        resp_rx.await?
    }

    /// Add or replace an EVM reader chain at runtime. Blocks on the engine's
    /// response so the caller learns whether the RPC was reachable and the
    /// chain actually went live. Same `venue` overrides the existing chain.
    pub async fn add_or_update_evm_reader(
        &self,
        venue: Venue,
        config: EvmReaderConfig,
    ) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.cmd_tx
            .send(VenueCommand::AddOrUpdateEvmReader {
                venue,
                config,
                resp: resp_tx,
            })
            .map_err(|_| anyhow!("engine venue-command channel closed"))?;
        resp_rx.await?
    }

    /// Remove an EVM reader chain (and its auto-executor) at runtime.
    pub async fn remove_evm_reader(&self, venue: Venue) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.cmd_tx
            .send(VenueCommand::RemoveEvmReader {
                venue,
                resp: resp_tx,
            })
            .map_err(|_| anyhow!("engine venue-command channel closed"))?;
        resp_rx.await?
    }

    /// Synchronously ask the engine to refresh metadata for `venue` right
    /// now, bypassing the scheduled poll. Returns the number of rows
    /// persisted. Useful from MCP when an agent wants the freshest
    /// snapshot before making an enable/disable decision.
    pub async fn refresh_market_metadata(&self, venue: Venue) -> Result<usize> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.cmd_tx
            .send(VenueCommand::RefreshMarketMetadata {
                venue,
                resp: resp_tx,
            })
            .map_err(|_| anyhow!("engine venue-command channel closed"))?;
        resp_rx.await?
    }
}
