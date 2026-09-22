//! Independent consumer of the exchange's public wire protocol. In particular,
//! a terminal order event must actually arrive; an initially empty map cannot
//! satisfy a filled/cancelled assertion.

use anyhow::{anyhow, bail, ensure, Context, Result};
use futures_util::{SinkExt, StreamExt};
use mock_exchange::{
    types::{Balance, Order, OrderStatus, PositionMetrics, Trade},
    ws::AccountMessage,
};
use serde::Deserialize;
use serde_json::json;
use std::{collections::HashMap, time::Duration};
use tokio::{net::TcpStream, time::timeout};
use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};

const DEADLINE: Duration = Duration::from_secs(5);

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum AccountEvent {
    Order(Order),
    Trade(Trade),
    Position(PositionMetrics),
    Balances(Vec<Balance>),
}

#[derive(Debug, Default)]
pub(super) struct ObservedState {
    pub open_orders: HashMap<u64, Order>,
    pub last_orders: HashMap<u64, Order>,
    pub balances: HashMap<String, Balance>,
    pub position: Option<PositionMetrics>,
    pub trades: Vec<Trade>,
    balance_snapshot_received: bool,
    balance_snapshots: usize,
}

pub(super) struct LifecycleWs {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    account: String,
    pub state: ObservedState,
}

impl LifecycleWs {
    pub(super) async fn checkpoint(&mut self) -> Result<()> {
        let count = self.state.balance_snapshots;
        self.socket
            .send(Message::Text(
                json!({"method": "subscribe",
            "subscription": {"type": "balances", "accountId": self.account}})
                .to_string(),
            ))
            .await?;
        self.wait_for("balance checkpoint", |s| s.balance_snapshots > count)
            .await
    }
    pub(super) async fn connect(url: &str, account: &str) -> Result<Self> {
        let (socket, _) = timeout(DEADLINE, connect_async(url)).await??;
        let mut observer = Self {
            socket,
            account: account.to_owned(),
            state: ObservedState::default(),
        };
        // The balance snapshot acts as a subscription barrier: the server
        // processes all preceding subscriptions on this connection first.
        for channel in ["openOrders", "trades", "positions", "balances"] {
            observer
                .socket
                .send(Message::Text(
                    json!({
                        "method": "subscribe",
                        "subscription": {"type": channel, "accountId": account}
                    })
                    .to_string(),
                ))
                .await?;
        }
        observer
            .wait_for("subscription snapshots", |s| s.balance_snapshot_received)
            .await?;
        Ok(observer)
    }

    pub(super) async fn wait_for(
        &mut self,
        label: &str,
        predicate: impl Fn(&ObservedState) -> bool,
    ) -> Result<()> {
        let result = timeout(DEADLINE, async {
            while !predicate(&self.state) {
                self.receive().await?;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await;
        match result {
            Ok(result) => result.with_context(|| label.to_owned()),
            Err(_) => bail!("WS timeout waiting for {label}; observed: {:?}", self.state),
        }
    }

    async fn receive(&mut self) -> Result<()> {
        let message = self
            .socket
            .next()
            .await
            .ok_or_else(|| anyhow!("WS closed before lifecycle completed"))??;
        match message {
            Message::Text(text) => {
                let event: AccountMessage<AccountEvent> = serde_json::from_str(&text)
                    .with_context(|| format!("unexpected account frame: {text}"))?;
                ensure!(event.account == self.account, "wrong account: {event:?}");
                match event.message {
                    AccountEvent::Order(order) => {
                        match order.status {
                            OrderStatus::New | OrderStatus::Updated => {
                                self.state.open_orders.insert(order.oid, order.clone());
                            }
                            OrderStatus::Filled | OrderStatus::Cancelled => {
                                self.state.open_orders.remove(&order.oid);
                            }
                        }
                        self.state.last_orders.insert(order.oid, order);
                    }
                    AccountEvent::Trade(trade) => self.state.trades.push(trade),
                    AccountEvent::Position(position) => self.state.position = Some(position),
                    AccountEvent::Balances(balances) => {
                        self.state.balances = balances
                            .into_iter()
                            .map(|balance| (balance.currency.clone(), balance))
                            .collect();
                        self.state.balance_snapshot_received = true;
                        self.state.balance_snapshots += 1;
                    }
                }
            }
            Message::Ping(payload) => self.socket.send(Message::Pong(payload)).await?,
            Message::Pong(_) => {}
            other => bail!("unexpected WS message: {other:?}"),
        }
        Ok(())
    }
}
