//! Public WS streamer: live top-of-book + funding from `ticker.*`.

use crate::instrument;
use crate::ws::{subscribe_msg, ws_base, DeribitTicker, DeribitWsEnvelope};
use anyhow::Result;
use frunk_ws::{
    engine::{bind_stream, run_ws_loop},
    handler::to_handler,
    handlers::{
        forwarder::{forward_messages, ForwarderState, JsonParser},
        logging::{check_last_msg_timeout, update_last_msg, LastMsg},
    },
    on_connect::subscription::{send_subscriptions, SubscriptionState},
    types::{ConnectHandler, ContextState},
};
use rengine_non_wasm_types::{send_changes, ChangesTx, TopBookRegistry};
use rengine_types::{
    Action, Instrument, Level, Mapping, MarketType, TopBookUpdate, Venue, VenueBookKey,
};
use rust_decimal::Decimal;
use std::{sync::Arc, time::Duration};
use tokio::{sync::mpsc, task::JoinHandle, time};
use tokio_stream::wrappers::IntervalStream;
use tracing::error;

/// Deribit accepts large channel arrays, but chunking keeps individual
/// subscribe frames small and bounds re-subscribe cost on reconnect.
const CHANNELS_PER_SUBSCRIBE: usize = 100;

type PubState = frunk::HList![
    ForwarderState<DeribitWsEnvelope>,
    SubscriptionState,
    LastMsg,
    ContextState
];

/// Spawn the public ticker streamer. Returns the WS-loop + consumer handles.
pub fn spawn(
    venue: Venue,
    changes_tx: ChangesTx,
    top: Arc<TopBookRegistry>,
    mapping: Mapping,
    native_instruments: Vec<Instrument>,
) -> Vec<JoinHandle<Result<()>>> {
    let (incoming_tx, mut incoming_rx) = mpsc::unbounded_channel::<DeribitWsEnvelope>();

    let subscriptions: Vec<String> = native_instruments
        .chunks(CHANNELS_PER_SUBSCRIBE)
        .enumerate()
        .map(|(i, chunk)| {
            // `100ms` (not `raw`): Deribit rejects `raw` intervals on an
            // unauthenticated connection (`raw_subscriptions_not_available_for_unauthorized`),
            // so 10 Hz is the fastest a public/no-creds stream can get. The
            // private streamer, being authenticated, uses `raw`.
            let channels: Vec<String> = chunk
                .iter()
                .map(|native| format!("ticker.{native}.100ms"))
                .collect();
            subscribe_msg(i as i64 + 1, true, &channels)
        })
        .collect();

    let ws_handle = tokio::spawn(async move {
        let state: PubState = frunk::hlist![
            ForwarderState {
                sender: incoming_tx
            },
            SubscriptionState { subscriptions },
            LastMsg::default(),
            ContextState::new("DeribitPublic"),
        ];

        static PARSER: JsonParser<DeribitWsEnvelope> = JsonParser::new();
        let handler = frunk::hlist![
            to_handler(move |ws, state, msg| forward_messages(ws, state, msg, &PARSER, |_| false)),
            to_handler(update_last_msg),
        ];

        let on_connect: ConnectHandler<PubState> =
            Box::new(|ws, state| send_subscriptions(ws, state));

        let watchdog_stream = IntervalStream::new(time::interval(Duration::from_millis(500)));
        let watchdog = bind_stream(watchdog_stream, |ws, state, _| {
            check_last_msg_timeout(ws, state, Duration::from_secs(15))
        });

        if let Err(e) =
            run_ws_loop(ws_base(), state, vec![on_connect], handler, vec![watchdog]).await
        {
            error!("deribit public ws loop failed: {e}");
        }
        Ok(())
    });

    let consumer = tokio::spawn(async move {
        while let Some(env) = incoming_rx.recv().await {
            if env.method.as_deref() != Some("subscription") {
                continue;
            }
            let Some(params) = env.params else { continue };
            let Some(channel) = params.channel else {
                continue;
            };
            if !channel.starts_with("ticker.") {
                continue;
            }
            let Some(data) = params.data else { continue };
            match serde_json::from_value::<DeribitTicker>(data) {
                Ok(ticker) => handle_ticker(&venue, &changes_tx, &top, &mapping, &ticker),
                Err(err) => error!(%channel, ?err, "deribit ticker parse failed"),
            }
        }
        Ok(())
    });

    vec![ws_handle, consumer]
}

fn handle_ticker(
    venue: &Venue,
    changes_tx: &ChangesTx,
    top: &Arc<TopBookRegistry>,
    mapping: &Mapping,
    ticker: &DeribitTicker,
) {
    let native: Instrument = ticker.instrument_name.as_str().into();

    if let (Some(bid), Some(ask)) = (ticker.best_bid_price, ticker.best_ask_price) {
        let update = TopBookUpdate {
            top_bid: Level {
                price: bid,
                size: ticker.best_bid_amount.unwrap_or(Decimal::ZERO),
            },
            top_ask: Level {
                price: ask,
                size: ticker.best_ask_amount.unwrap_or(Decimal::ZERO),
            },
        };
        let key = VenueBookKey {
            venue: venue.clone(),
            instrument: native.clone(),
        };
        let _ = top.get_sender(key).send(update);
    }

    let Ok(details) = mapping.map_instrument(venue, &native) else {
        return;
    };
    let canonical = details.key();
    let mut actions = Vec::new();

    if let Some(funding) = ticker.current_funding {
        actions.push(Action::SetIndicator(
            indicator_key(venue, "funding", &canonical),
            funding,
        ));
    }

    // Option analytics: publish the Black-Scholes inputs a transformer needs
    // (mark IV as a fraction, the expiry forward, and the expiry instant) so
    // it can compute N(d2) itself using the `now` host clock.
    if details.market_type == MarketType::Option {
        if let Some(iv_pct) = ticker.mark_iv {
            actions.push(Action::SetIndicator(
                indicator_key(venue, "iv", &canonical),
                iv_pct / Decimal::ONE_HUNDRED,
            ));
        }
        if let Some(forward) = ticker.underlying_price {
            actions.push(Action::SetIndicator(
                indicator_key(venue, "fwd", &canonical),
                forward,
            ));
        }
        if let Some(parsed) = instrument::parse_option_name(native.as_str()) {
            actions.push(Action::SetIndicator(
                indicator_key(venue, "expiry-ms", &canonical),
                Decimal::from(parsed.expiration_ms),
            ));
        }
    }

    send_changes(changes_tx, actions);
}

/// `{venue}-{field}-{canonical}` indicator key.
fn indicator_key(
    venue: &Venue,
    field: &str,
    canonical: &Instrument,
) -> rengine_types::IndicatorKey {
    format!("{venue}-{field}-{canonical}").as_str().into()
}

#[cfg(test)]
mod tests {
    use super::spawn;
    use crate::public::discover_mapping;
    use rengine_non_wasm_types::MarketDataRegistry;
    use rengine_types::{Mapping, Venue};
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;
    use std::time::Duration;
    use tokio::sync::mpsc;
    use tokio::time::{timeout, Instant};

    /// Live: connect to Deribit's public WS, subscribe to the BTC perpetual
    /// ticker, and assert a top-of-book update arrives through the registry.
    /// Run with `cargo test -p deribit -- --ignored` (network required).
    #[tokio::test]
    #[ignore]
    async fn deribit_public_ws_topbook_live() {
        let venue: Venue = "deribit".into();
        let (changes_tx, _changes_rx) = mpsc::channel(100);
        let (md, mut receivers) = MarketDataRegistry::new();

        let handles = spawn(
            venue,
            changes_tx,
            md.top.clone(),
            Mapping::default(),
            vec!["BTC-PERPETUAL".into()],
        );

        let (key, mut book_rx) = timeout(Duration::from_secs(20), receivers.top_rx.recv())
            .await
            .expect("timed out waiting for book registration")
            .expect("registry closed");
        timeout(Duration::from_secs(20), book_rx.changed())
            .await
            .expect("timed out waiting for top-of-book update")
            .expect("watch channel closed");

        let book = book_rx.borrow().clone();
        println!(
            "{key:?}: bid {} / ask {}",
            book.top_bid.price, book.top_ask.price
        );
        assert!(
            book.top_ask.price > Decimal::ZERO,
            "expected a non-zero ask from live Deribit"
        );

        for handle in handles {
            handle.abort();
        }
    }

    /// Live: discover a real active BTC option, stream its ticker, and assert
    /// the connector emits sane `deribit-iv-/fwd-/expiry-ms-` indicators.
    /// Run with `cargo test -p deribit -- --ignored` (network required).
    #[tokio::test]
    #[ignore]
    async fn deribit_option_iv_emission_live() {
        use rengine_types::{Action, MarketType};

        let venue: Venue = "deribit".into();
        let fragment = discover_mapping(venue.clone(), &["btc".to_string()])
            .await
            .expect("discover");
        let mapping = Mapping::new(fragment);
        let instruments = mapping.instruments(&venue).expect("venue mapped");
        let option_native = instruments
            .iter()
            .find(|(_, d)| d.market_type == MarketType::Option)
            .map(|(native, _)| native.clone())
            .expect("an option in the mapping");
        println!("streaming option {option_native}");

        let (changes_tx, mut changes_rx) = mpsc::channel(1000);
        let (md, _receivers) = MarketDataRegistry::new();
        let handles = spawn(
            venue,
            changes_tx,
            md.top.clone(),
            mapping,
            vec![option_native],
        );

        let mut iv = None;
        let mut fwd = None;
        let mut expiry = None;
        let deadline = Instant::now() + Duration::from_secs(25);
        while iv.is_none() || fwd.is_none() || expiry.is_none() {
            let Ok(Some(actions)) = timeout(
                deadline.saturating_duration_since(Instant::now()),
                changes_rx.recv(),
            )
            .await
            else {
                break;
            };
            for action in actions {
                if let Action::SetIndicator(key, value) = action {
                    if key.contains("-iv-") {
                        iv = Some(value);
                    } else if key.contains("-fwd-") {
                        fwd = Some(value);
                    } else if key.contains("-expiry-ms-") {
                        expiry = Some(value);
                    }
                }
            }
        }

        println!("iv={iv:?} fwd={fwd:?} expiry_ms={expiry:?}");
        let iv = iv.expect("iv indicator emitted");
        let fwd = fwd.expect("fwd indicator emitted");
        let expiry = expiry.expect("expiry indicator emitted");
        assert!(
            iv > Decimal::ZERO && iv < dec!(10),
            "iv fraction sane: {iv}"
        );
        assert!(fwd > Decimal::ZERO, "forward positive: {fwd}");
        assert!(
            expiry > dec!(1_600_000_000_000),
            "expiry is epoch ms: {expiry}"
        );

        for handle in handles {
            handle.abort();
        }
    }
}
