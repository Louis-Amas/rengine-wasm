//! Private WS streamer: authenticates, then streams orders, positions,
//! trades and balances from `user.changes.*` / `user.portfolio.*`.

use crate::{
    conversions,
    ws::{
        auth_msg, subscribe_msg, test_msg, ws_base, DeribitChanges, DeribitPortfolio,
        DeribitWsEnvelope,
    },
};
use anyhow::Result;
use frunk_ws::{
    engine::{bind_stream, run_ws_loop},
    handler::to_handler,
    handlers::{
        forwarder::{forward_messages, ForwarderState, JsonParser},
        logging::{check_last_msg_timeout, update_last_msg, LastMsg},
    },
    types::{ConnectHandler, ContextState, HandlerOutcome, WsStream},
};
use futures::future::BoxFuture;
use futures::{FutureExt, SinkExt};
use rengine_non_wasm_types::{send_changes, ChangesTx};
use rengine_types::{Account, Action, BalanceKey, Decimal, Mapping, MarketType, Symbol, Timestamp};
use std::time::Duration;
use tokio::{sync::mpsc, task::JoinHandle, time};
use tokio_stream::wrappers::IntervalStream;
use tokio_tungstenite::tungstenite::Message;
use tracing::error;

const AUTH_ID: i64 = 1;
const SUBSCRIBE_ID: i64 = 2;
const TEST_ID: i64 = 99;

type PrivState = frunk::HList![
    ForwarderState<DeribitWsEnvelope>,
    PrivateAuthState,
    LastMsg,
    ContextState
];

/// Auth/subscribe bookkeeping carried in the WS state hlist.
#[derive(Clone)]
struct PrivateAuthState {
    auth_msg: String,
    subscribe_msg: String,
    subscribed: bool,
}

/// Spawn the authenticated user-data streamer. Returns the WS-loop + consumer
/// handles.
pub fn spawn(
    account: Account,
    changes_tx: ChangesTx,
    mapping: Mapping,
    currencies: Vec<String>,
    client_id: String,
    client_secret: String,
) -> Vec<JoinHandle<Result<()>>> {
    let (incoming_tx, mut incoming_rx) = mpsc::unbounded_channel::<DeribitWsEnvelope>();

    let kind = match account.market_type {
        MarketType::Option => "option",
        _ => "future",
    };
    let mut channels = Vec::new();
    for currency in &currencies {
        channels.push(format!(
            "user.changes.{kind}.{}.raw",
            currency.to_uppercase()
        ));
        channels.push(format!("user.portfolio.{}", currency.to_lowercase()));
    }

    let auth_state = PrivateAuthState {
        auth_msg: auth_msg(AUTH_ID, &client_id, &client_secret),
        subscribe_msg: subscribe_msg(SUBSCRIBE_ID, false, &channels),
        subscribed: false,
    };

    let ws_handle = tokio::spawn(async move {
        let state: PrivState = frunk::hlist![
            ForwarderState {
                sender: incoming_tx
            },
            auth_state,
            LastMsg::default(),
            ContextState::new("DeribitPrivate"),
        ];

        static PARSER: JsonParser<DeribitWsEnvelope> = JsonParser::new();
        let handler = frunk::hlist![
            to_handler(move |ws, state, msg| forward_messages(ws, state, msg, &PARSER, |_| false)),
            to_handler(auth_then_subscribe),
            to_handler(update_last_msg),
        ];

        // On (re)connect, re-authenticate and arm the subscribe-on-auth flow.
        let on_connect: ConnectHandler<PrivState> = Box::new(|ws, state: &mut PrivState| {
            async move {
                let auth: &mut PrivateAuthState = state.get_mut();
                auth.subscribed = false;
                let msg = auth.auth_msg.clone();
                if let Err(e) = ws.send(Message::Text(msg)).await {
                    error!("deribit private auth send failed: {e}");
                }
            }
            .boxed()
        });

        // Keepalive: a periodic no-op so an idle private socket isn't culled
        // and the watchdog stays satisfied.
        let keepalive_stream = IntervalStream::new(time::interval(Duration::from_secs(20)));
        let keepalive = bind_stream(keepalive_stream, |ws, _state: &mut PrivState, _| {
            async move {
                let _ = ws.send(Message::Text(test_msg(TEST_ID))).await;
                HandlerOutcome::Continue
            }
            .boxed()
        });

        let watchdog_stream = IntervalStream::new(time::interval(Duration::from_secs(5)));
        let watchdog = bind_stream(watchdog_stream, |ws, state, _| {
            check_last_msg_timeout(ws, state, Duration::from_secs(60))
        });

        if let Err(e) = run_ws_loop(
            ws_base(),
            state,
            vec![on_connect],
            handler,
            vec![keepalive, watchdog],
        )
        .await
        {
            error!("deribit private ws loop failed: {e}");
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
            let Some(data) = params.data else { continue };
            if channel.starts_with("user.changes.") {
                handle_changes(&account, &changes_tx, &mapping, data);
            } else if channel.starts_with("user.portfolio.") {
                handle_portfolio(&account, &changes_tx, data);
            }
        }
        Ok(())
    });

    vec![ws_handle, consumer]
}

/// On the authentication success reply, fire the queued subscribe request.
fn auth_then_subscribe<'a>(
    ws: &'a mut WsStream,
    state: &'a mut PrivState,
    msg: &'a Message,
) -> BoxFuture<'a, Result<HandlerOutcome>> {
    async move {
        if let Message::Text(text) = msg {
            let auth: &mut PrivateAuthState = state.get_mut();
            if !auth.subscribed {
                if let Ok(env) = serde_json::from_str::<DeribitWsEnvelope>(text) {
                    if env.id == Some(AUTH_ID) && env.result.is_some() {
                        auth.subscribed = true;
                        let sub = auth.subscribe_msg.clone();
                        if let Err(e) = ws.send(Message::Text(sub)).await {
                            error!("deribit private subscribe send failed: {e}");
                        }
                    }
                }
            }
        }
        Ok(HandlerOutcome::Continue)
    }
    .boxed()
}

fn handle_changes(
    account: &Account,
    changes_tx: &ChangesTx,
    mapping: &Mapping,
    data: serde_json::Value,
) {
    let changes: DeribitChanges = match serde_json::from_value(data) {
        Ok(changes) => changes,
        Err(err) => {
            error!(?err, "deribit user.changes parse failed");
            return;
        }
    };

    let mut actions = Vec::new();
    for order in changes.orders {
        actions.push(conversions::open_order_action(account, order));
    }
    for pos in &changes.positions {
        if pos.size.is_zero() {
            continue;
        }
        actions.push(conversions::position_action(account, pos));
    }
    if !changes.trades.is_empty() {
        let received_at = Timestamp::now();
        let trades = changes
            .trades
            .iter()
            .map(|trade| conversions::trade_tuple(account, mapping, trade, received_at))
            .collect();
        actions.push(Action::RecordTrades(trades));
    }
    send_changes(changes_tx, actions);
}

fn handle_portfolio(account: &Account, changes_tx: &ChangesTx, data: serde_json::Value) {
    let portfolio: DeribitPortfolio = match serde_json::from_value(data) {
        Ok(portfolio) => portfolio,
        Err(err) => {
            error!(?err, "deribit user.portfolio parse failed");
            return;
        }
    };
    let amount = portfolio
        .available_funds
        .or(portfolio.balance)
        .unwrap_or(Decimal::ZERO);
    let symbol: Symbol = portfolio.currency.to_lowercase().as_str().into();
    let key = BalanceKey {
        account: account.clone(),
        symbol,
    };
    send_changes(changes_tx, vec![Action::SetBalance(key, amount)]);
}
