pub mod book;
pub mod http;
pub mod types;
pub mod ws;

use crate::public::{
    book::run_book_tracker,
    http::{BinanceSpotPublicReader, HttpClient},
    types::BinanceSpotPublicMessage,
    ws::BinanceSpotPublicStreamer,
};
use anyhow::Result;
use frunk_ws::{
    engine::{bind_stream, run_ws_loop},
    handler::to_handler,
    handlers::{
        forwarder::{forward_messages, ForwarderState, JsonParser},
        logging::{check_last_msg_timeout, update_last_msg, LastMsg},
    },
    types::{ConnectHandler, ContextState, HandlerOutcome},
};
use futures::{FutureExt, SinkExt};
use rengine_non_wasm_types::{ChangesTx, L2DepthRegistry, TopBookRegistry};
use rengine_types::{Mapping, Venue, VenueBookKey};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};
use tokio::{sync::mpsc, task::JoinHandle, time};
use tokio_stream::wrappers::{IntervalStream, UnboundedReceiverStream};
use tokio_tungstenite::tungstenite::Message;
use tracing::error;

pub struct BinanceSpotPublic {
    pub http: BinanceSpotPublicReader,
    pub handles: Vec<JoinHandle<Result<()>>>,
}

impl BinanceSpotPublic {
    pub async fn new(
        venue: Venue,
        config: crate::BinanceSpotPublicConfig,
        changes_tx: ChangesTx,
        mapping: Mapping,
        registry: Arc<TopBookRegistry>,
        l2_registry: Option<Arc<L2DepthRegistry>>,
    ) -> Self {
        let (incoming_msgs_tx, incoming_msgs_rx) =
            mpsc::unbounded_channel::<BinanceSpotPublicMessage>();

        let reader = BinanceSpotPublicReader {
            client: HttpClient::default(),
            venue: venue.clone(),
            changes_tx: changes_tx.clone(),
            mapping: mapping.clone(),
        };

        let venue_clone = venue.clone();
        let subscription_filter = config.markets;
        let subscription_filter_for_tracker = subscription_filter.clone();
        let mapping_for_ws = mapping.clone();

        let ws_handle = tokio::spawn(async move {
            let mapping = mapping_for_ws;
            let (_request_tx, request_rx) = mpsc::unbounded_channel::<String>();
            let request_stream = UnboundedReceiverStream::new(request_rx);

            type SpotConnectHandler = ConnectHandler<
                frunk::HList![
                    ForwarderState<BinanceSpotPublicMessage>,
                    LastMsg,
                    ContextState,
                ],
            >;

            let on_connect: SpotConnectHandler = Box::new(move |ws, state| {
                let mapping = mapping.clone();
                let venue = venue_clone.clone();
                let subscription_filter = subscription_filter.clone();
                async move {
                    let last: &mut LastMsg = state.get_mut();
                    last.last_msg = chrono::Utc::now();

                    if let Some(instruments) = mapping.instruments(&venue) {
                        let allow: Option<HashSet<_>> = subscription_filter
                            .as_ref()
                            .map(|v| v.iter().cloned().collect());
                        for instrument in instruments.keys() {
                            if let Some(allow) = allow.as_ref() {
                                if !allow.contains(instrument) {
                                    continue;
                                }
                            }
                            let symbol = instrument.to_lowercase();
                            let book_stream = format!("{}@bookTicker", symbol);
                            let trade_stream = format!("{}@aggTrade", symbol);
                            let depth_stream = format!("{}@depth@100ms", symbol);
                            let subscribe_msg = serde_json::json!({
                                "method": "SUBSCRIBE",
                                "params": [book_stream, trade_stream, depth_stream],
                                "id": 1
                            })
                            .to_string();

                            if let Err(e) = ws.send(Message::Text(subscribe_msg)).await {
                                error!("Failed to send subscription request: {}", e);
                            }
                        }
                    }
                }
                .boxed()
            });

            let forwarder_state = ForwarderState {
                sender: incoming_msgs_tx.clone(),
            };
            let context_state = ContextState::new("BinanceSpotPublic");
            let state = frunk::hlist![forwarder_state, LastMsg::default(), context_state];
            static PARSER: JsonParser<BinanceSpotPublicMessage> = JsonParser::new();

            let handler = frunk::hlist![
                to_handler(move |ws, state, msg| {
                    forward_messages(ws, state, msg, &PARSER, |_| false)
                }),
                to_handler(update_last_msg)
            ];

            let request_stream = bind_stream(request_stream, |ws, _state, msg| {
                async move {
                    if let Err(e) = ws.send(Message::Text(msg)).await {
                        error!("Failed to send request: {}", e);
                    }
                    HandlerOutcome::Continue
                }
                .boxed()
            });

            let watchdog_stream = IntervalStream::new(time::interval(Duration::from_millis(500)));
            let action_watchdog = bind_stream(watchdog_stream, |ws, state, _| {
                check_last_msg_timeout(ws, state, Duration::from_secs(1))
            });

            if let Err(e) = run_ws_loop(
                "wss://stream.binance.com:9443/ws".to_string(),
                state,
                vec![on_connect],
                handler,
                vec![request_stream, action_watchdog],
            )
            .await
            {
                error!("WS loop failed: {}", e);
            }
            Ok(())
        });

        // Build one book-tracker task per subscribed market if an L2
        // registry was supplied. Each task owns an mpsc of `DepthUpdate`
        // that the streamer routes to by uppercase symbol.
        let mut depth_routes: HashMap<String, mpsc::UnboundedSender<types::DepthUpdate>> =
            HashMap::new();
        let mut tracker_handles: Vec<JoinHandle<Result<()>>> = Vec::new();

        if let Some(l2_registry) = l2_registry {
            if let Some(instruments) = mapping.instruments(&venue) {
                let allow: Option<HashSet<_>> = subscription_filter_for_tracker
                    .as_ref()
                    .map(|v| v.iter().cloned().collect());
                for instrument in instruments.keys() {
                    if let Some(allow) = allow.as_ref() {
                        if !allow.contains(instrument) {
                            continue;
                        }
                    }
                    let symbol_on_wire = instrument.as_str().to_uppercase();
                    let (tx, rx) = mpsc::unbounded_channel();
                    depth_routes.insert(symbol_on_wire.clone(), tx);

                    let venue_key = VenueBookKey {
                        venue: venue.clone(),
                        instrument: instrument.clone(),
                    };
                    let handle = tokio::spawn(run_book_tracker(
                        reader.client.clone(),
                        symbol_on_wire,
                        venue_key,
                        l2_registry.clone(),
                        rx,
                    ));
                    tracker_handles.push(handle);
                }
            }
        }

        let streamer = BinanceSpotPublicStreamer::new(venue, changes_tx, registry)
            .with_depth_routes(depth_routes);
        let handle_connection_handle = tokio::spawn(streamer.handle_connection(incoming_msgs_rx));

        let mut handles = vec![ws_handle, handle_connection_handle];
        handles.extend(tracker_handles);

        Self {
            http: reader,
            handles,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore]
    async fn test_binance_spot_discover_mapping_from_live_api() {
        use rengine_types::{Instrument, Symbol};
        let http = HttpClient::default();
        let venue: Venue = "binance-spot".into();
        let mapping = http
            .discover_mapping(venue.clone())
            .await
            .expect("discover_mapping succeeds against live Binance");

        let instruments = mapping
            .instrument_mapping()
            .get(&venue)
            .expect("venue populated");
        assert!(
            instruments.len() > 100,
            "Binance spot should expose hundreds of markets (got {})",
            instruments.len()
        );

        let ethusdt = instruments
            .get(&Instrument::from("ETHUSDT"))
            .expect("ETHUSDT present");
        assert_eq!(ethusdt.base.as_str(), "eth");
        assert_eq!(ethusdt.quote.as_str(), "usdt");

        let tokens = mapping.token_mapping().get(&venue).unwrap();
        assert_eq!(
            tokens.get(&Symbol::from("USDT")).map(|s| s.as_str()),
            Some("usdt")
        );
    }

    #[tokio::test]
    #[ignore]
    async fn test_binance_spot_fetch_market_specs() {
        let http = HttpClient::default();
        let specs = http.all_market_specs().await.unwrap();

        println!("Binance Spot markets: {} total", specs.len());
        for (symbol, spec) in specs.iter().take(5) {
            println!("{symbol} {spec:?}");
        }

        assert!(!specs.is_empty());
    }
    #[tokio::test]
    #[ignore]
    async fn test_book_ticker_stream() {
        let venue: Venue = "binance-spot".into();
        let (changes_tx, _changes_rx) = tokio::sync::mpsc::channel(100);
        let mapping = Mapping::default();
        let (registry, mut register_rx) = TopBookRegistry::new();

        let exchange = BinanceSpotPublic::new(
            venue,
            crate::BinanceSpotPublicConfig::default(),
            changes_tx,
            mapping,
            registry,
            None,
        )
        .await;

        // Wait for registration
        let (key, mut receiver) = tokio::time::timeout(Duration::from_secs(10), register_rx.recv())
            .await
            .expect("timeout waiting for registration")
            .expect("register_rx closed");

        println!("Registered key: {:?}", key);

        // Wait for update
        tokio::time::timeout(Duration::from_secs(10), receiver.changed())
            .await
            .expect("timeout waiting for update")
            .expect("receiver closed");

        let book = receiver.borrow().clone();
        println!("Received book: {:?}", book);

        // Clean up handles
        for handle in exchange.handles {
            handle.abort();
        }
    }

    #[tokio::test]
    #[ignore]
    async fn test_agg_trade_stream() {
        use rengine_types::MappingInner;

        let venue: Venue = "binance-spot".into();
        let (changes_tx, mut changes_rx) = tokio::sync::mpsc::channel(100);

        let toml_str = r#"
[instrument_mapping."binance-spot".BTCUSDT]
base = "btc"
quote = "usdt"
marketType = "spot"

[token_mapping]
"#;
        let mapping_inner: MappingInner = toml::from_str(toml_str).unwrap();
        let mapping = Mapping::new(mapping_inner);

        let (registry, _register_rx) = TopBookRegistry::new();

        let exchange = BinanceSpotPublic::new(
            venue,
            crate::BinanceSpotPublicConfig::default(),
            changes_tx,
            mapping,
            registry,
            None,
        )
        .await;

        // Wait for trade flow action
        let action = tokio::time::timeout(Duration::from_secs(10), changes_rx.recv())
            .await
            .expect("timeout waiting for trade flow")
            .expect("changes_rx closed");

        println!("Received action: {:?}", action);

        // Clean up handles
        for handle in exchange.handles {
            handle.abort();
        }
    }
}
