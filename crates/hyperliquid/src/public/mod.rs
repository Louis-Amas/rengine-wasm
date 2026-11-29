pub(crate) mod http;
pub(crate) mod ws;

use crate::{
    hyperliquid::HyperLiquidPublicConfig,
    public::{http::HyperLiquidPublicReader, ws::HyperLiquidPublicStreamer},
    ws::{Outgoing, Subscription, WsClient},
};
use anyhow::Result;
use rengine_non_wasm_types::{ChangesTx, MarketDataRegistry};
use rengine_types::{Level, Mapping, Venue, VenueBookKey};
use std::time::Duration;
use tokio::{
    sync::{broadcast, mpsc},
    task::JoinHandle,
};
use tracing::info;


#[derive(Clone, Debug)]
pub struct BookDepthUpdate {
    pub key: VenueBookKey,
    pub bids: Vec<Level>,
    pub asks: Vec<Level>,
}

pub struct HyperLiquidPublic {
    pub http: HyperLiquidPublicReader,
    pub handles: Vec<JoinHandle<Result<()>>>,
}

impl HyperLiquidPublic {
    pub fn new(
        venue: Venue,
        config: HyperLiquidPublicConfig,
        changes_tx: ChangesTx,
        mapping: Mapping,
        md: MarketDataRegistry,
    ) -> Self {
        Self::build(venue, config, changes_tx, mapping, md, None)
    }


    pub fn new_with_depth(
        venue: Venue,
        config: HyperLiquidPublicConfig,
        changes_tx: ChangesTx,
        mapping: Mapping,
        md: MarketDataRegistry,
        depth_tx: mpsc::UnboundedSender<BookDepthUpdate>,
    ) -> Self {
        Self::build(venue, config, changes_tx, mapping, md, Some(depth_tx))
    }

    fn build(
        venue: Venue,
        config: HyperLiquidPublicConfig,
        changes_tx: ChangesTx,
        mapping: Mapping,
        md: MarketDataRegistry,
        depth_tx: Option<mpsc::UnboundedSender<BookDepthUpdate>>,
    ) -> Self {
        let (_, outcoming_message_rx) = mpsc::unbounded_channel::<Outgoing>();

        let (incoming_msgs_tx, incoming_msgs_rx) = mpsc::unbounded_channel();

        info!("{venue} configured for markets {:?}", config.markets);

        let subs: Vec<_> = config
            .markets
            .clone()
            .into_iter()
            .flat_map(|market| {
                vec![
                    Subscription::L2Book {
                        coin: market.symbol.clone(),
                    },
                    Subscription::Trades {
                        coin: market.symbol,
                    },
                ]
            })
            .collect();

        let (reconnect_tx, reconnect_rx) = broadcast::channel::<()>(16);
        let ws_client = WsClient::new(
            subs,
            reconnect_tx,
            incoming_msgs_tx,
            outcoming_message_rx,
            Duration::from_secs(10),
        );
        let ws_run_handle = tokio::spawn(ws_client.run());

        let mut streamer_reader =
            HyperLiquidPublicStreamer::new(venue.clone(), changes_tx.clone(), md.top)
                .with_l2_registry(md.l2);
        if let Some(depth_tx) = depth_tx {
            streamer_reader = streamer_reader.with_depth_channel(depth_tx);
        }

        let handle_connection_handle =
            tokio::spawn(streamer_reader.handle_connection(incoming_msgs_rx));

        let reader = HyperLiquidPublicReader::new(
            venue.clone(),
            changes_tx.clone(),
            config.markets.clone(),
            config.hip3_dexes.clone(),
            mapping.clone(),
        );

        let run_on_reconnect_handle = tokio::spawn(reader.run_on_reconnect(reconnect_rx));

        let reader = HyperLiquidPublicReader::new(
            venue,
            changes_tx,
            config.markets,
            config.hip3_dexes,
            mapping,
        );

        Self {
            http: reader,
            handles: vec![
                ws_run_handle,
                handle_connection_handle,
                run_on_reconnect_handle,
            ],
        }
    }

    pub fn stop(&self) {
        for handle in &self.handles {
            handle.abort();
        }
    }
}
