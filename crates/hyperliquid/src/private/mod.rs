pub(crate) mod http;
pub(crate) mod ws;

use crate::{
    assets::HyperliquidAssetIndex,
    hyperliquid::HyperLiquidPrivateConfig,
    private::{
        http::{HyperLiquidPrivateReader, PerpPositionCache},
        ws::HyperLiquidPrivateStreamer,
    },
    ws_hub::HyperliquidWsHub,
    HyperLiquidPerp,
};
use anyhow::Result;
use rengine_non_wasm_types::{reconciliation::OrderCache, ChangesTx};
use rengine_types::{Account, Mapping};
use tokio::task::JoinHandle;
use tracing::info;

pub struct HyperLiquidPrivate {
    pub http: HyperLiquidPrivateReader,
    pub exchange: HyperLiquidPerp,
    pub handles: Vec<JoinHandle<Result<()>>>,
}

impl HyperLiquidPrivate {
    pub async fn new(
        account: Account,
        config: HyperLiquidPrivateConfig,
        mappings: Mapping,
        asset_index: HyperliquidAssetIndex,
        changes_tx: ChangesTx,
        hip3_dexes: Vec<String>,
        ws_hub: &mut HyperliquidWsHub,
    ) -> Self {
        let trading_address = config.trading_account.signer.address();
        info!("new hyperliquid {account} with trading address {trading_address}");

        let ws_handle = ws_hub.register(trading_address, &hip3_dexes);

        // Single cache shared between the WS streamer (merges deltas) and
        // both `HyperLiquidPrivateReader` clones (the reconnect-loop reader
        // and the one stored on `Self.http` used by polling). Without the
        // shared cache, the WS reader would never see fresh REST snapshots.
        let position_cache: PerpPositionCache = Default::default();

        let order_cache: OrderCache = Default::default();

        let streamer = HyperLiquidPrivateStreamer::new(
            account.clone(),
            mappings.clone(),
            changes_tx.clone(),
            position_cache.clone(),
            order_cache.clone(),
        );

        let handle_connection_handle =
            tokio::spawn(streamer.handle_connection(ws_handle.incoming_rx));

        let reader = HyperLiquidPrivateReader::new_with_cache(
            account.clone(),
            changes_tx.clone(),
            config.account_address,
            mappings.clone(),
            hip3_dexes.clone(),
            position_cache.clone(),
            order_cache.clone(),
        );
        let run_on_reconnect_handle = tokio::spawn(reader.run_on_reconnect(ws_handle.reconnect_rx));

        let reader = HyperLiquidPrivateReader::new_with_cache(
            account,
            changes_tx.clone(),
            config.account_address,
            mappings.clone(),
            hip3_dexes,
            position_cache,
            order_cache,
        );

        let exchange = HyperLiquidPerp::new(
            config.trading_account.signer,
            mappings,
            asset_index,
            ws_handle.outgoing_tx,
            config.max_response_duration,
            ws_handle.ws_id,
            ws_handle.pending_posts,
            changes_tx,
        );

        Self {
            http: reader,
            exchange,
            handles: vec![run_on_reconnect_handle, handle_connection_handle],
        }
    }

    pub fn stop(&self) {
        for handle in &self.handles {
            handle.abort();
        }
    }
}
