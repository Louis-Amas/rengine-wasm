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


pub enum VenueCommand {


    SetEnabledMarkets {
        venue: Venue,
        markets: Vec<MarketSelectionDb>,
        resp: oneshot::Sender<Result<()>>,
    },


    RefreshMarketMetadata {
        venue: Venue,
        resp: oneshot::Sender<Result<usize>>,
    },


    ExtendAndEnable {
        venue: Venue,
        mapping_fragment: MappingInner,
        metadata: Vec<MarketMetadataDb>,
        markets_to_enable: Vec<MarketSelectionDb>,
        resp: oneshot::Sender<Result<()>>,
    },


    AddOrUpdateEvmReader {
        venue: Venue,
        config: EvmReaderConfig,
        resp: oneshot::Sender<Result<()>>,
    },

    RemoveEvmReader {
        venue: Venue,
        resp: oneshot::Sender<Result<()>>,
    },
}


#[derive(Clone)]
pub struct VenueConfigurator {
    reader_kinds: Arc<HashMap<Venue, ReaderKind>>,
    mappings: Mapping,
    db: Arc<DuckDb>,
    cmd_tx: mpsc::UnboundedSender<VenueCommand>,
}

impl VenueConfigurator {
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


    pub fn venues(&self) -> Vec<(Venue, ReaderKind)> {
        let mut v: Vec<_> = self
            .reader_kinds
            .iter()
            .map(|(venue, kind)| (venue.clone(), *kind))
            .collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    }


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


    pub fn to_native(
        &self,
        venue: &Venue,
        canonical: &rengine_types::Instrument,
    ) -> Option<rengine_types::Instrument> {
        self.mappings.reverse_map_instrument(venue, canonical).ok()
    }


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


    pub async fn market_metadata(&self, venue: Venue) -> Result<Vec<MarketMetadataDb>> {
        self.db.list_market_metadata(venue).await
    }


    pub async fn market_metadata_for(
        &self,
        venue: Venue,
        instrument: Instrument,
    ) -> Result<Option<MarketMetadataDb>> {
        self.db.get_market_metadata(venue, instrument).await
    }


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
