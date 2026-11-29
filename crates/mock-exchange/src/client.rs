use crate::{
    http::{BalanceInput, FundingInput, OrderResponse},
    types::{
        BookData, CancelAll, CancelOrder, EngineOrder, LatencyConfig, Market, ModifyOrder,
        OrderAction, PlaceOrder, PlaceOrderMarket,
    },
};
use anyhow::{anyhow, Result};
use rust_decimal::Decimal;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    Cancelled,
    NotFound,
}

pub struct ExchangeClient {
    client: reqwest::Client,
    base_url: String,
}

impl ExchangeClient {
    pub fn new(base_url: String) -> Self {
        const TIMEOUT_S: u64 = 5;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(TIMEOUT_S))
            .build()
            .expect("build reqwest client");

        Self { client, base_url }
    }

    pub async fn set_balance(&self, currency: &str, account: &str, amount: Decimal) -> Result<()> {
        let balance = BalanceInput {
            amount,
            account: account.to_string(),
        };

        let url = format!("{}/balance/{}", self.base_url, currency);
        let res = self.client.put(&url).json(&balance).send().await?;

        if res.status().is_success() {
            Ok(())
        } else {
            Err(anyhow!("Failed to set balance: {:?}", res.status()))
        }
    }

    /// List every market the mock exchange currently knows about. The
    /// `mock-exchange-adapter` uses this to auto-populate rengine's
    /// instrument/token mapping — callers don't have to hand-write TOML.
    pub async fn list_markets(&self) -> Result<Vec<Market>> {
        let url = format!("{}/markets", self.base_url);
        let res = self.client.get(&url).send().await?;
        if !res.status().is_success() {
            return Err(anyhow!("list_markets failed: {:?}", res.status()));
        }
        Ok(res.json().await?)
    }

    pub async fn get_orderbook(&self, market: &Market) -> Result<BookData> {
        let url = format!(
            "{}/{}/{}/{}/orderbook",
            self.base_url, market.market_type, market.base, market.quote
        );

        let res = self.client.get(&url).send().await?;
        Ok(res.json().await?)
    }

    pub async fn get_open_orders(
        &self,
        market: &Market,
        account: &str,
    ) -> Result<Vec<EngineOrder>> {
        let url = format!(
            "{}/{}/{}/{}/openOrders/{}",
            self.base_url, market.market_type, market.base, market.quote, account
        );
        let res = self.client.get(&url).send().await?;
        Ok(res.json().await?)
    }

    pub async fn set_funding(&self, market: &Market, funding: Decimal) -> Result<()> {
        let url = format!(
            "{}/funding/{}/{}/{}",
            self.base_url, market.market_type, market.base, market.quote
        );

        let res = self
            .client
            .put(url)
            .json(&FundingInput { rate: funding })
            .send()
            .await?;

        if res.status().is_success() {
            Ok(())
        } else {
            Err(anyhow!("Failed to put funding: {res:?}"))
        }
    }

    pub async fn place_order(&self, market: Market, order: PlaceOrder) -> Result<u64> {
        Ok(self.place_order_detailed(market, order).await?.id)
    }

    pub async fn place_order_detailed(
        &self,
        market: Market,
        order: PlaceOrder,
    ) -> Result<OrderResponse> {
        let action = OrderAction::Place(PlaceOrderMarket { market, order });
        let url = format!("{}/", self.base_url);
        let res = self.client.post(url).json(&action).send().await?;
        if !res.status().is_success() {
            let status = res.status();
            let text = res.text().await.unwrap_or_default();
            return Err(anyhow!("place_order failed: {status} {text}"));
        }
        let response: OrderResponse = res.json().await?;
        Ok(response)
    }

    pub async fn modify_order(&self, modify: ModifyOrder) -> Result<()> {
        let action = OrderAction::Modify(modify);
        let url = format!("{}/", self.base_url);
        let res = self.client.post(url).json(&action).send().await?;
        if res.status().is_success() {
            Ok(())
        } else {
            let status = res.status();
            let text = res.text().await.unwrap_or_default();
            Err(anyhow!("modify_order failed: {status} {text}"))
        }
    }

    pub async fn cancel_order(&self, account: &str, order_id: u64) -> Result<()> {
        match self.cancel_order_status(account, order_id).await? {
            CancelOutcome::Cancelled => Ok(()),
            CancelOutcome::NotFound => Err(anyhow!("cancel_order failed: 404 Not Found")),
        }
    }

    pub async fn cancel_order_status(
        &self,
        account: &str,
        order_id: u64,
    ) -> Result<CancelOutcome> {
        let action = OrderAction::Cancel(CancelOrder {
            account: account.to_string(),
            order_id,
        });
        let url = format!("{}/", self.base_url);
        let res = self.client.post(url).json(&action).send().await?;
        if res.status().is_success() {
            Ok(CancelOutcome::Cancelled)
        } else if res.status() == reqwest::StatusCode::NOT_FOUND {
            Ok(CancelOutcome::NotFound)
        } else {
            Err(anyhow!("cancel_order failed: {:?}", res.status()))
        }
    }

    pub async fn cancel_all_orders(&self, account: &str, market: Option<Market>) -> Result<()> {
        let action = OrderAction::CancelAll(CancelAll {
            account: account.to_string(),
            market,
        });
        let url = format!("{}/", self.base_url);
        let res = self.client.post(url).json(&action).send().await?;
        if res.status().is_success() {
            Ok(())
        } else {
            Err(anyhow!("cancel_all_orders failed: {:?}", res.status()))
        }
    }

    pub async fn trigger_reconnection(&self) -> Result<()> {
        let url = format!("{}/reconnection", self.base_url);
        let res = self.client.post(url).send().await?;

        if res.status().is_success() {
            Ok(())
        } else {
            Err(anyhow!("Failed to reconnect"))
        }
    }

    pub async fn set_latency(&self, latency_config: &LatencyConfig) -> Result<()> {
        let url = format!("{}/latency", self.base_url);
        let res = self.client.post(url).json(latency_config).send().await?;

        if res.status().is_success() {
            Ok(())
        } else {
            Err(anyhow!("Failed to set latency"))
        }
    }
}
