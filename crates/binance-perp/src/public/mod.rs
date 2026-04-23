pub mod book;
pub mod http;
pub mod types;
pub mod ws;

use crate::public::{
    book::run_book_tracker,
    types::{BinanceDepthWsMessage, BinancePublicMessage},
    ws::BinancePerpPublicStreamer,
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
use http::{BinancePerpPublicReader, HttpClient};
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

pub struct BinancePerpPublic {
    pub http: BinancePerpPublicReader,
    pub handles: Vec<JoinHandle<Result<()>>>,
}

impl BinancePerpPublic {
    pub async fn new(
        venue: Venue,
        config: crate::BinancePerpPublicConfig,
        changes_tx: ChangesTx,
        mapping: Mapping,
        registry: Arc<TopBookRegistry>,
        l2_registry: Option<Arc<L2DepthRegistry>>,
    ) -> Self {
        let (incoming_msgs_tx, incoming_msgs_rx) =
            mpsc::unbounded_channel::<BinancePublicMessage>();

        let http = BinancePerpPublicReader {
            client: HttpClient::default(),
            venue: venue.clone(),
            changes_tx: changes_tx.clone(),
            mapping: mapping.clone(),
            markets: config.markets.clone(),
        };

        let venue_clone = venue.clone();
        let subscription_filter = config.markets;
        let subscription_filter_for_tracker = subscription_filter.clone();
        let mapping_for_ws = mapping.clone();

        let ws_handle = tokio::spawn(async move {
            let mapping = mapping_for_ws;
            let (_request_tx, request_rx) = mpsc::unbounded_channel::<String>();
            let request_stream = UnboundedReceiverStream::new(request_rx);

            type PerpConnectHandler = ConnectHandler<
                frunk::HList![ForwarderState<BinancePublicMessage>, LastMsg, ContextState],
            >;

            let on_connect: PerpConnectHandler = Box::new(move |ws, state| {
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
                        for (instrument, details) in instruments {
                            if let Some(allow) = allow.as_ref() {
                                if !allow.contains(instrument) {
                                    continue;
                                }
                            }
                            let symbol =
                                format!("{}{}", details.base, details.quote).to_lowercase();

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
            let context_state = ContextState::new("BinancePerpPublic");
            let state = frunk::hlist![forwarder_state, LastMsg::default(), context_state];

            static PARSER: JsonParser<BinancePublicMessage> = JsonParser::new();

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
                "wss://fstream.binance.com/ws".to_string(),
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

        let mut depth_routes: HashMap<String, mpsc::UnboundedSender<BinanceDepthWsMessage>> =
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
                        http.client.clone(),
                        symbol_on_wire,
                        venue_key,
                        l2_registry.clone(),
                        rx,
                    ));
                    tracker_handles.push(handle);
                }
            }
        }

        let streamer = BinancePerpPublicStreamer::new(venue, changes_tx, registry)
            .with_depth_routes(depth_routes);
        let handle_connection_handle = tokio::spawn(streamer.handle_connection(incoming_msgs_rx));

        let mut handles = vec![ws_handle, handle_connection_handle];
        handles.extend(tracker_handles);

        Self { http, handles }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore]
    async fn test_binance_perp_fetch_market_specs() {
        let http = HttpClient::default();
        let specs = http.all_market_specs().await.unwrap();

        println!("Binance Perpetual markets: {} total", specs.len());
        for (symbol, spec) in specs.iter().take(5) {
            println!("{symbol} {spec:?}");
        }

        assert!(!specs.is_empty());
    }

    #[tokio::test]
    #[ignore]
    async fn test_binance_perp_discover_mapping_from_live_api() {
        use rengine_types::{Instrument, MarketType};
        let http = HttpClient::default();
        let venue: Venue = "binance-perp".into();
        let mapping = http
            .discover_mapping(venue.clone())
            .await
            .expect("discover_mapping succeeds against live Binance futures");

        let instruments = mapping
            .instrument_mapping()
            .get(&venue)
            .expect("venue populated");
        assert!(
            instruments.len() > 100,
            "Binance perp should expose hundreds of markets (got {})",
            instruments.len()
        );

        let key = Instrument::from("BTCUSDT");
        let btcusdt = instruments.get(&key).expect("BTCUSDT perp present");
        assert_eq!(btcusdt.base.as_str(), "btc");
        assert_eq!(btcusdt.quote.as_str(), "usdt");
        assert_eq!(btcusdt.market_type, MarketType::Perp);
    }

    #[tokio::test]
    #[ignore]
    async fn test_binance_perp_fetch_open_interest_http() {
        let http = HttpClient::default();
        let oi = http
            .open_interest("BTCUSDT")
            .await
            .expect("binance perp open interest fetch");

        println!("{} OI: {} @ {}", oi.symbol, oi.open_interest, oi.time);
        assert_eq!(oi.symbol, "BTCUSDT");
        assert!(oi.open_interest > rust_decimal::Decimal::ZERO);
    }

    #[tokio::test]
    #[ignore]
    async fn test_binance_perp_reader_publishes_open_interest() {
        use rengine_types::MappingInner;

        let venue: Venue = "binance-perp".into();
        let (changes_tx, mut changes_rx) = tokio::sync::mpsc::channel(100);

        let toml_str = r#"
[instrument_mapping."binance-perp".BTCUSDT]
base = "btc"
quote = "usdt"
marketType = "perp"

[token_mapping]
"#;
        let mapping_inner: MappingInner = toml::from_str(toml_str).unwrap();
        let mapping = Mapping::new(mapping_inner);

        let reader = BinancePerpPublicReader {
            client: HttpClient::default(),
            venue: venue.clone(),
            changes_tx,
            mapping,
            markets: Some(vec!["BTCUSDT".into()]),
        };

        reader.fetch_open_interest().await.expect("fetch OI");

        // Drain actions and check we got an OI indicator
        let mut found = false;
        while let Ok(action) =
            tokio::time::timeout(Duration::from_millis(200), changes_rx.recv()).await
        {
            let Some(actions) = action else { break };
            for act in actions {
                if let rengine_types::Action::SetIndicator(key, val) = act {
                    println!("indicator {key} = {val}");
                    if key.as_str() == "binance-perp-open_interest-btc/usdt-perp" {
                        assert!(val > rust_decimal::Decimal::ZERO);
                        found = true;
                    }
                }
            }
        }
        assert!(found, "expected open_interest indicator for btcusdt-perp");
    }

    #[tokio::test]
    #[ignore]
    async fn test_binance_perp_fetch_funding_rates() {
        let http = HttpClient::default();
        let funding_rates = http.funding_rates().await.unwrap();

        println!(
            "Binance Perpetual funding rates: {} total",
            funding_rates.len()
        );
        for rate in funding_rates.iter().take(5) {
            println!(
                "{}: {} at {:?}",
                rate.symbol, rate.funding_rate, rate.funding_time
            );
        }

        assert!(!funding_rates.is_empty());
    }

    #[tokio::test]
    #[ignore]
    async fn test_book_ticker_stream() {
        let venue: Venue = "binance-perp".into();
        let (changes_tx, _changes_rx) = tokio::sync::mpsc::channel(100);
        let mapping = Mapping::default();
        let (registry, mut register_rx) = TopBookRegistry::new();

        let exchange = BinancePerpPublic::new(
            venue,
            crate::BinancePerpPublicConfig::default(),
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
    async fn test_agg_perp_trade_stream() {
        use rengine_types::MappingInner;

        let venue: Venue = "binance-perp".into();
        let (changes_tx, mut changes_rx) = tokio::sync::mpsc::channel(100);

        let toml_str = r#"
[instrument_mapping."binance-perp".BTCUSDT]
base = "btc"
quote = "usdt"
marketType = "perp"

[token_mapping]
"#;
        let mapping_inner: MappingInner = toml::from_str(toml_str).unwrap();
        let mapping = Mapping::new(mapping_inner);

        let (registry, _register_rx) = TopBookRegistry::new();

        let exchange = BinancePerpPublic::new(
            venue,
            crate::BinancePerpPublicConfig::default(),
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
