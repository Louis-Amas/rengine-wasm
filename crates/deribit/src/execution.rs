//! Order execution for Deribit over REST.
//!
//! The engine reverse-maps canonical keys to native instrument names before
//! calling these methods, so `instrument` here is already a Deribit name
//! (`BTC-PERPETUAL`, `BTC-27JUN25-100000-C`). Each call publishes a
//! [`BulkPostResult`] / [`BulkCancelResult`] / [`BulkModifyResult`] back
//! through `changes_tx`.

use crate::{client::DeribitClient, instrument, types::DeribitTradeResponse};
use anyhow::Result;
use async_trait::async_trait;
use rengine_interfaces::ExchangeExecution;
use rengine_non_wasm_types::{send_changes, ChangesTx};
use rengine_types::{
    Action, BulkCancelResult, BulkCancelStatus, BulkModifyResult, BulkPostResult, BulkPostStatus,
    Decimal, ExecutionResult, Instrument, OrderInfo, OrderReference, OrderType, OrderbookResults,
    Side, TimeInForce, Timestamp, TimestampedData,
};
use std::time::Duration;

#[derive(Clone)]
pub struct DeribitExecutor {
    client: DeribitClient,
    changes_tx: ChangesTx,
}

impl DeribitExecutor {
    pub const fn new(client: DeribitClient, changes_tx: ChangesTx) -> Self {
        Self { client, changes_tx }
    }

    fn emit(&self, results: OrderbookResults) {
        let action = Action::HandleExecutionResult(ExecutionResult::Orderbook(TimestampedData {
            data: results,
            emited_at: Timestamp::now(),
            received_at: Timestamp::now(),
        }));
        send_changes(&self.changes_tx, vec![action]);
    }
}

/// Translate a rengine order into Deribit's `buy`/`sell` query params.
fn order_params(instrument: &Instrument, order: &OrderInfo) -> Vec<(&'static str, String)> {
    let mut params = vec![
        ("instrument_name", instrument.to_string()),
        ("amount", order.size.normalize().to_string()),
    ];

    match order.order_type {
        OrderType::Market => params.push(("type", "market".to_string())),
        OrderType::Limit | OrderType::Pegged => {
            params.push(("type", "limit".to_string()));
            params.push(("price", order.price.normalize().to_string()));
        }
    }

    match order.tif {
        TimeInForce::PostOnly => {
            params.push(("time_in_force", "good_til_cancelled".to_string()));
            params.push(("post_only", "true".to_string()));
        }
        TimeInForce::ReduceOnly => {
            params.push(("time_in_force", "good_til_cancelled".to_string()));
            params.push(("reduce_only", "true".to_string()));
        }
        TimeInForce::ImmediateOrCancel => {
            params.push(("time_in_force", "immediate_or_cancel".to_string()));
        }
        TimeInForce::GoodUntilCancelled | TimeInForce::Unknown => {
            params.push(("time_in_force", "good_til_cancelled".to_string()));
        }
    }

    if let Some(label) = &order.client_order_id {
        params.push(("label", label.to_string()));
    }
    params
}

fn post_status(response: &DeribitTradeResponse) -> BulkPostStatus {
    let order = &response.order;
    if order.order_state.as_deref() == Some("filled") {
        BulkPostStatus::Filled {
            order_id: order.order_id.clone(),
            size: order.filled_amount.unwrap_or(Decimal::ZERO),
            average_price: order.average_price.unwrap_or(Decimal::ZERO),
        }
    } else {
        BulkPostStatus::Resting {
            order_id: order.order_id.clone(),
        }
    }
}

#[async_trait]
impl ExchangeExecution for DeribitExecutor {
    async fn post_orders(&self, orders: Vec<(Instrument, OrderInfo)>) -> Result<()> {
        for (instrument, order) in orders {
            let method = match order.side {
                Side::Bid => "buy",
                Side::Ask => "sell",
            };
            let params = order_params(&instrument, &order);
            let status = match self
                .client
                .private_get::<DeribitTradeResponse>(method, &params)
                .await
            {
                Ok(response) => post_status(&response),
                Err(err) => BulkPostStatus::Error(err.to_string()),
            };
            self.emit(OrderbookResults::BulkPost(vec![BulkPostResult {
                instrument,
                order,
                status,
            }]));
        }
        Ok(())
    }

    async fn cancel_orders(&self, cancels: Vec<(Instrument, OrderReference)>) -> Result<()> {
        for (instrument, order_ref) in cancels {
            let (method, params) = match &order_ref {
                OrderReference::ExternalOrderId(id) => {
                    ("cancel", vec![("order_id", id.to_string())])
                }
                OrderReference::ClientOrderId(label) => (
                    "cancel_by_label",
                    vec![
                        ("label", label.to_string()),
                        (
                            "currency",
                            instrument::currency_of(&instrument).to_uppercase(),
                        ),
                    ],
                ),
            };
            let status = match self
                .client
                .private_get::<serde_json::Value>(method, &params)
                .await
            {
                Ok(_) => BulkCancelStatus::Success,
                Err(err) => BulkCancelStatus::Error(err.to_string()),
            };
            self.emit(OrderbookResults::BulkCancel(vec![BulkCancelResult {
                instrument,
                order_id: order_ref,
                status,
            }]));
        }
        Ok(())
    }

    async fn modify_orders(
        &self,
        modifies: Vec<(Instrument, OrderReference, OrderInfo)>,
    ) -> Result<()> {
        for (instrument, order_ref, order) in modifies {
            let OrderReference::ExternalOrderId(id) = &order_ref else {
                self.emit(OrderbookResults::BulkModify(vec![BulkModifyResult {
                    instrument,
                    order_id: order_ref,
                    order,
                    status: BulkPostStatus::Error(
                        "deribit edit requires an exchange order id".to_string(),
                    ),
                }]));
                continue;
            };
            let params = vec![
                ("order_id", id.to_string()),
                ("amount", order.size.normalize().to_string()),
                ("price", order.price.normalize().to_string()),
            ];
            let status = match self
                .client
                .private_get::<DeribitTradeResponse>("edit", &params)
                .await
            {
                Ok(response) => post_status(&response),
                Err(err) => BulkPostStatus::Error(err.to_string()),
            };
            self.emit(OrderbookResults::BulkModify(vec![BulkModifyResult {
                instrument,
                order_id: order_ref,
                order,
                status,
            }]));
        }
        Ok(())
    }

    fn max_response_duration(&self) -> Duration {
        Duration::from_secs(2)
    }
}
