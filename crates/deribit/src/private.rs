//! Private account reader for Deribit over REST.
//!
//! Deribit's account endpoints are keyed by settlement currency (plus a
//! `kind` filter), not by a single market type, so the reader walks the set
//! of currencies present in the mapping and asks for the `future` or
//! `option` slice matching the account's [`MarketType`]. A WS streamer
//! (spawned by [`DeribitPrivate::new`]) provides the same data live; this
//! REST reader is the reconnect-resync + backstop.

use crate::{
    client::{DeribitClient, DERIBIT_DEFAULT_HTTP},
    conversions,
    execution::DeribitExecutor,
    types::{DeribitAccountSummary, DeribitOpenOrder, DeribitPosition, DeribitUserTrades},
    ws::private as ws_private,
};
use anyhow::Result;
use async_trait::async_trait;
use rengine_interfaces::ExchangePrivateReader;
use rengine_non_wasm_types::{send_changes, ChangesTx};
use rengine_types::{
    Account, BalanceKey, BookKey, Decimal, Mapping, MarketType, Symbol, Timestamp, Trade, Venue,
};
use std::collections::BTreeSet;
use std::env;
use tokio::task::JoinHandle;
use tracing::error;

pub struct DeribitPrivate {
    pub exchange: DeribitExecutor,
    pub http: DeribitPrivateReader,
    /// WS streamer (user.changes / user.portfolio) tasks. The REST reader on
    /// `http` is the fallback.
    pub handles: Vec<JoinHandle<Result<()>>>,
}

impl DeribitPrivate {
    pub fn new(
        account: Account,
        changes_tx: ChangesTx,
        mapping: Mapping,
        client_id: String,
        client_secret: String,
    ) -> Self {
        let base_url =
            env::var("DERIBIT_HTTP_URL").unwrap_or_else(|_| DERIBIT_DEFAULT_HTTP.to_string());
        let client =
            DeribitClient::authenticated(base_url, client_id.clone(), client_secret.clone());
        let currencies = currencies_from_mapping(&mapping, &account.venue);

        let exchange = DeribitExecutor::new(client.clone(), changes_tx.clone());

        let handles = ws_private::spawn(
            account.clone(),
            changes_tx.clone(),
            mapping.clone(),
            currencies.clone(),
            client_id,
            client_secret,
        );

        let http = DeribitPrivateReader {
            client,
            account,
            changes_tx,
            mapping,
            currencies,
        };
        Self {
            exchange,
            http,
            handles,
        }
    }
}

/// Distinct settlement currencies (`btc`, `eth`, …) across a venue's mapped
/// instruments. Both perp (`btc`) and option (`btc-…`) bases yield the
/// leading currency token.
fn currencies_from_mapping(mapping: &Mapping, venue: &Venue) -> Vec<String> {
    let Some(instruments) = mapping.instruments(venue) else {
        return Vec::new();
    };
    let set: BTreeSet<String> = instruments
        .values()
        .map(|details| {
            details
                .base
                .split('-')
                .next()
                .unwrap_or(details.base.as_str())
                .to_lowercase()
        })
        .collect();
    set.into_iter().collect()
}

pub struct DeribitPrivateReader {
    pub client: DeribitClient,
    pub account: Account,
    pub changes_tx: ChangesTx,
    pub mapping: Mapping,
    pub currencies: Vec<String>,
}

impl DeribitPrivateReader {
    /// Deribit `kind` filter for this account's market type.
    const fn kind(&self) -> &'static str {
        match self.account.market_type {
            MarketType::Option => "option",
            _ => "future",
        }
    }
}

#[async_trait]
impl ExchangePrivateReader for DeribitPrivateReader {
    async fn fetch_open_orders(&self) -> Result<()> {
        let mut actions = Vec::new();
        for currency in &self.currencies {
            let orders: Vec<DeribitOpenOrder> = match self
                .client
                .private_get(
                    "get_open_orders_by_currency",
                    &[
                        ("currency", currency.to_uppercase()),
                        ("kind", self.kind().to_string()),
                    ],
                )
                .await
            {
                Ok(orders) => orders,
                Err(err) => {
                    error!(%currency, ?err, "deribit get_open_orders failed");
                    continue;
                }
            };
            for order in orders {
                actions.push(conversions::open_order_action(&self.account, order));
            }
        }
        send_changes(&self.changes_tx, actions);
        Ok(())
    }

    async fn fetch_balances(&self) -> Result<Vec<(BalanceKey, Decimal)>> {
        let mut balances = Vec::new();
        for currency in &self.currencies {
            let summary: DeribitAccountSummary = match self
                .client
                .private_get(
                    "get_account_summary",
                    &[("currency", currency.to_uppercase())],
                )
                .await
            {
                Ok(summary) => summary,
                Err(err) => {
                    error!(%currency, ?err, "deribit get_account_summary failed");
                    continue;
                }
            };
            let amount = summary
                .available_funds
                .or(summary.balance)
                .unwrap_or(Decimal::ZERO);
            let symbol: Symbol = summary.currency.to_lowercase().as_str().into();
            balances.push((
                BalanceKey {
                    account: self.account.clone(),
                    symbol,
                },
                amount,
            ));
        }
        Ok(balances)
    }

    async fn fetch_trades(&self) -> Result<Vec<(BookKey, Trade)>> {
        let received_at = Timestamp::now();
        let mut out = Vec::new();
        for currency in &self.currencies {
            let response: DeribitUserTrades = match self
                .client
                .private_get(
                    "get_user_trades_by_currency",
                    &[
                        ("currency", currency.to_uppercase()),
                        ("kind", self.kind().to_string()),
                        ("count", "100".to_string()),
                    ],
                )
                .await
            {
                Ok(response) => response,
                Err(err) => {
                    error!(%currency, ?err, "deribit get_user_trades failed");
                    continue;
                }
            };
            for trade in &response.trades {
                out.push(conversions::trade_tuple(
                    &self.account,
                    &self.mapping,
                    trade,
                    received_at,
                ));
            }
        }
        Ok(out)
    }

    async fn fetch_positions(&self) -> Result<()> {
        let mut actions = Vec::new();
        for currency in &self.currencies {
            let positions: Vec<DeribitPosition> = match self
                .client
                .private_get(
                    "get_positions",
                    &[
                        ("currency", currency.to_uppercase()),
                        ("kind", self.kind().to_string()),
                    ],
                )
                .await
            {
                Ok(positions) => positions,
                Err(err) => {
                    error!(%currency, ?err, "deribit get_positions failed");
                    continue;
                }
            };
            for position in &positions {
                if position.size.is_zero() {
                    continue;
                }
                actions.push(conversions::position_action(&self.account, position));
            }
        }
        send_changes(&self.changes_tx, actions);
        Ok(())
    }
}
