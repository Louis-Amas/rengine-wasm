pub(crate) mod http;
pub(crate) mod ws;

use crate::{
    hyperliquid::HyperLiquidPublicConfig,
    public::{http::HyperLiquidPublicReader, ws::HyperLiquidPublicStreamer},
    ws::{ExtraData, Subscription, WsClient, WsHyperliquidMessage},
};
use anyhow::Result;
use rengine_non_wasm_types::{ChangesTx, L2DepthRegistry, TopBookRegistry};
use rengine_types::{Level, Mapping, Venue, VenueBookKey};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{broadcast, mpsc},
    task::JoinHandle,
};
use tracing::info;

/// Full-depth order book frame emitted by the public WS streamer when a
/// depth channel has been attached (see
/// [`HyperLiquidPublic::new_with_depth`]). Bids are best-first, asks are
/// best-first — both vectors start at the top of book.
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
        registry: Arc<TopBookRegistry>,
        l2_registry: Option<Arc<L2DepthRegistry>>,
    ) -> Self {
        Self::build(
            venue,
            config,
            changes_tx,
            mapping,
            registry,
            None,
            l2_registry,
        )
    }

    /// Same as [`HyperLiquidPublic::new`] but additionally forwards the full
    /// L2 book for every subscribed market through `depth_tx`. Callers that
    /// only need top-of-book should keep using [`new`](Self::new).
    pub fn new_with_depth(
        venue: Venue,
        config: HyperLiquidPublicConfig,
        changes_tx: ChangesTx,
        mapping: Mapping,
        registry: Arc<TopBookRegistry>,
        depth_tx: mpsc::UnboundedSender<BookDepthUpdate>,
    ) -> Self {
        Self::build(
            venue,
            config,
            changes_tx,
            mapping,
            registry,
            Some(depth_tx),
            None,
        )
    }

    fn build(
        venue: Venue,
        config: HyperLiquidPublicConfig,
        changes_tx: ChangesTx,
        mapping: Mapping,
        registry: Arc<TopBookRegistry>,
        depth_tx: Option<mpsc::UnboundedSender<BookDepthUpdate>>,
        l2_registry: Option<Arc<L2DepthRegistry>>,
    ) -> Self {
        let (_, outcoming_message_rx) =
            mpsc::unbounded_channel::<(WsHyperliquidMessage, Option<ExtraData>)>();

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

        let (reconnect_tx, reconnect_rx) = broadcast::channel::<()>(1);
        let ws_client = WsClient::new(
            subs,
            reconnect_tx,
            incoming_msgs_tx,
            outcoming_message_rx,
            Duration::from_secs(10),
        );
        let ws_run_handle = tokio::spawn(ws_client.run());

        let mut streamer_reader =
            HyperLiquidPublicStreamer::new(venue.clone(), changes_tx.clone(), registry);
        if let Some(depth_tx) = depth_tx {
            streamer_reader = streamer_reader.with_depth_channel(depth_tx);
        }
        if let Some(l2_registry) = l2_registry {
            streamer_reader = streamer_reader.with_l2_registry(l2_registry);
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

#[cfg(test)]
mod tests {
    use super::*;
    use rengine_interfaces::PublicExchangeReader;
    use rengine_types::Action;
    use tokio::sync::mpsc;

    #[tokio::test]
    #[ignore]
    async fn test_fetch_market_specs() {
        let (tx, mut rx) = mpsc::channel(100);

        let venue = "hyperliquid".into();
        let toml_str = r#"
[instrument_mapping]

[token_mapping."hyperliquid"]
"ETH" = "eth"
"BTC" = "btc"
"@151" = "eth-spot"
"#;
        let mapping_inner: rengine_types::MappingInner = toml::from_str(toml_str).unwrap();
        let mapping = Mapping::new(mapping_inner);
        let config = HyperLiquidPublicConfig::default();

        let reader =
            HyperLiquidPublicReader::new(venue, tx, config.markets, config.hip3_dexes, mapping);
        reader.fetch_market_specs().await.unwrap();

        // Read from channel
        println!("Reading market specs from channel...");
        let mut count = 0;
        while let Ok(actions) = rx.try_recv() {
            for action in actions {
                if let Action::SetMarketSpec(key, spec) = action {
                    println!("Received spec for {}: {:?}", key.instrument, spec);
                    count += 1;
                }
            }
        }
        println!("Total specs received: {}", count);
    }

    /// Live-check: `fetch_open_interest` pulls `metaAndAssetCtxs` from
    /// Hyperliquid and publishes one `{venue}-open_interest-{symbol}`
    /// indicator per configured perp. Requires network access, hence
    /// `#[ignore]`.
    #[tokio::test]
    #[ignore]
    async fn test_fetch_open_interest_live() {
        use crate::hyperliquid::MarketConfig;
        use rengine_types::MarketType;

        let (tx, mut rx) = mpsc::channel(100);
        let venue: Venue = "hyperliquid".into();

        let toml_str = r#"
[instrument_mapping]

[token_mapping."hyperliquid"]
"BTC" = "btc"
"ETH" = "eth"
"#;
        let mapping_inner: rengine_types::MappingInner = toml::from_str(toml_str).unwrap();
        let mapping = Mapping::new(mapping_inner);

        let markets = vec![
            MarketConfig {
                symbol: "BTC".into(),
                market_type: MarketType::Perp,
            },
            MarketConfig {
                symbol: "ETH".into(),
                market_type: MarketType::Perp,
            },
        ];

        let reader = HyperLiquidPublicReader::new(venue, tx, markets, vec![], mapping);
        reader.fetch_open_interest().await.unwrap();

        let mut btc_oi = None;
        let mut eth_oi = None;
        while let Ok(actions) = rx.try_recv() {
            for action in actions {
                if let Action::SetIndicator(key, value) = action {
                    println!("{key} = {value}");
                    match key.as_str() {
                        "hyperliquid-open_interest-btc" => btc_oi = Some(value),
                        "hyperliquid-open_interest-eth" => eth_oi = Some(value),
                        _ => {}
                    }
                }
            }
        }

        let btc = btc_oi.expect("BTC open interest not published");
        let eth = eth_oi.expect("ETH open interest not published");
        assert!(btc > rust_decimal::Decimal::ZERO);
        assert!(eth > rust_decimal::Decimal::ZERO);
    }

    /// Live-check: same as above, but for an HIP-3 builder-deployed dex.
    /// Configure with:
    ///   `HYPERLIQUID_HIP3_DEX=<dex-name> HYPERLIQUID_HIP3_SYMBOL=<dex:coin>`
    /// e.g. `HYPERLIQUID_HIP3_DEX=test HYPERLIQUID_HIP3_SYMBOL=test:BTC`.
    #[tokio::test]
    #[ignore]
    async fn test_fetch_open_interest_hip3_live() {
        use crate::hyperliquid::MarketConfig;
        use rengine_types::MarketType;
        use std::env;

        let dex = env::var("HYPERLIQUID_HIP3_DEX")
            .expect("set HYPERLIQUID_HIP3_DEX to the builder dex name");
        let symbol = env::var("HYPERLIQUID_HIP3_SYMBOL")
            .expect("set HYPERLIQUID_HIP3_SYMBOL (e.g. test:BTC)");

        let (tx, mut rx) = mpsc::channel(100);
        let venue: Venue = "hyperliquid".into();

        // Token mapping required by `map_symbol`; we map the HIP-3 symbol
        // to itself so the indicator key preserves the `dex:coin` form.
        let toml_str = format!(
            r#"
[instrument_mapping]

[token_mapping."hyperliquid"]
"{symbol}" = "{symbol}"
"#
        );
        let mapping_inner: rengine_types::MappingInner = toml::from_str(&toml_str).unwrap();
        let mapping = Mapping::new(mapping_inner);

        let markets = vec![MarketConfig {
            symbol: symbol.as_str().into(),
            market_type: MarketType::Perp,
        }];

        let reader = HyperLiquidPublicReader::new(venue, tx, markets, vec![dex.clone()], mapping);
        reader.fetch_open_interest().await.unwrap();

        let mut found = None;
        while let Ok(actions) = rx.try_recv() {
            for action in actions {
                if let Action::SetIndicator(key, value) = action {
                    println!("{key} = {value}");
                    if key.as_str() == format!("hyperliquid-open_interest-{symbol}").as_str() {
                        found = Some(value);
                    }
                }
            }
        }
        let oi = found.unwrap_or_else(|| panic!("HIP-3 open_interest for {symbol} not published"));
        assert!(oi >= rust_decimal::Decimal::ZERO);
    }
}
