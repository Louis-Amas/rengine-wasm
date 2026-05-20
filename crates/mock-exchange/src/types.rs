use crate::utils::{duration_serde, ts_milliseconds};
use anyhow::{anyhow, bail, Result};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::{de, Deserialize, Deserializer, Serialize, Serializer};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt,
    str::FromStr,
    time::Duration,
};
use strum::{AsRefStr, Display, EnumString};
use tokio::{sync::mpsc, time::sleep};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub enum Side {
    #[serde(rename = "bid")]
    Buy,
    #[serde(rename = "ask")]
    Sell,
}

impl Side {
    pub const fn reverse(self) -> Self {
        match self {
            Self::Buy => Self::Sell,
            Self::Sell => Self::Buy,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Hash)]
#[serde(rename_all = "camelCase")]
pub enum TimeInForce {
    Gtc,
    PostOnly,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum OrderType {
    Market,
    Limit { price: Decimal, tif: TimeInForce },
}

#[derive(
    Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, EnumString, Display, AsRefStr,
)]
#[strum(serialize_all = "lowercase")]
#[serde(rename_all = "camelCase")]
pub enum MarketType {
    Spot,
    Perp,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Market {
    pub base: String,
    pub quote: String,
    pub market_type: MarketType,
}

impl fmt::Display for Market {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}-{}", self.base, self.quote, self.market_type)
    }
}

impl FromStr for Market {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (base_quote, ty_str) = s
            .rsplit_once('-')
            .ok_or_else(|| anyhow!("invalid format expected: base/quote-market_type"))?;

        let (base, quote) = base_quote
            .split_once('/')
            .ok_or_else(|| anyhow!("invalid format base/quote-market_type"))?;

        let market_type = MarketType::from_str(ty_str)?;

        Ok(Self {
            base: base.to_string(),
            quote: quote.to_string(),
            market_type,
        })
    }
}

impl Serialize for Market {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Market {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        s.parse().map_err(de::Error::custom)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct EngineOrder {
    pub id: u64,
    pub cloid: Option<String>,
    pub side: Side,
    pub order_type: OrderType,
    pub original_size: Decimal,
    pub size: Decimal,
}

impl EngineOrder {
    pub fn into_order(
        self,
        coin: String,
        now: DateTime<Utc>,
        status: OrderStatus,
    ) -> Result<Order> {
        let OrderType::Limit { price, tif } = self.order_type else {
            bail!("can only convert limit order to order");
        };

        Ok(Order {
            coin,
            oid: self.id,
            cloid: self.cloid,
            side: self.side,
            price,
            size: self.size,
            original_size: self.original_size,
            timestamp: now,
            tif,
            status,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Order {
    pub coin: String,
    pub oid: u64,
    pub cloid: Option<String>,
    pub side: Side,
    #[serde(rename = "limitPx")]
    pub price: Decimal,
    #[serde(rename = "sz")]
    pub size: Decimal,
    #[serde(rename = "origSz")]
    pub original_size: Decimal,
    #[serde(with = "ts_milliseconds")]
    pub timestamp: DateTime<Utc>,
    pub tif: TimeInForce,
    pub status: OrderStatus,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum OrderStatus {
    #[default]
    New,
    Updated,
    Filled,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineTrade {
    pub trade_id: u64,
    pub buy_id: u64,
    pub buy_cloid: Option<String>,
    pub buy_is_finished: bool,
    pub sell_id: u64,
    pub sell_cloid: Option<String>,
    pub sell_is_finished: bool,
    pub price: Decimal,
    pub quantity: Decimal,
}

impl EngineTrade {
    pub fn into_trade(self, coin: String, now: DateTime<Utc>, is_buy: bool) -> Trade {
        Trade {
            coin,
            side: if is_buy { Side::Buy } else { Side::Sell },
            price: self.price,
            size: self.quantity,
            time: now,
            oid: if is_buy { self.buy_id } else { self.sell_id },
            cloid: if is_buy {
                self.buy_cloid
            } else {
                self.sell_cloid
            },
            fee: Decimal::ZERO,
            fee_token: "USD".to_string(),
            tid: self.trade_id,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Position {
    pub market: Market,
    /// positive = long, negative = short
    pub size: Decimal,
    /// weighted-average entry price
    pub entry_price: Decimal,
    /// maintenance-margin rate
    pub mm_rate: Decimal,
}

impl Position {
    pub fn new(market: Market) -> Self {
        Self {
            market,
            size: Default::default(),
            entry_price: Default::default(),
            mm_rate: dec!(0.02),
        }
    }

    pub fn metrics(&self, mark_price: Decimal, wallet_balance: Decimal) -> PositionMetrics {
        if self.size.is_zero() {
            return PositionMetrics {
                market: self.market.clone(),
                upnl: Decimal::ZERO,
                leverage: Decimal::ZERO,
                liquidation_price: Decimal::ZERO,
                collateral: wallet_balance,
                size: self.size,
                entry_price: self.entry_price,
            };
        }

        let upnl = self.size * (mark_price - self.entry_price);
        let equity = wallet_balance + upnl;
        let notional = self.size.abs() * mark_price;

        let leverage = if equity.is_zero() {
            Decimal::MAX
        } else {
            notional / equity
        };

        let denom = self.size * (Decimal::ONE - self.mm_rate);
        let liquidation_price = if denom.is_zero() {
            Decimal::ZERO
        } else {
            (wallet_balance - self.size * self.entry_price) / denom
        };

        PositionMetrics {
            market: self.market.clone(),
            upnl,
            leverage,
            liquidation_price,
            collateral: wallet_balance,
            size: self.size,
            entry_price: self.entry_price,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PositionMetrics {
    pub market: Market,
    pub size: Decimal,
    pub entry_price: Decimal,
    pub collateral: Decimal,
    pub leverage: Decimal,
    pub liquidation_price: Decimal,
    pub upnl: Decimal,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Account {
    pub balances: BTreeMap<String, Decimal>,
    pub used_balances: BTreeMap<String, Decimal>,
    pub open_orders: HashSet<u64>,
    pub positions: HashMap<Market, Position>,
    pub trades: Vec<EngineTrade>,
}

impl Account {
    pub fn get_balances(&self) -> Vec<Balance> {
        let mut balances = Vec::new();
        for (currency, total) in &self.balances {
            let locked = self
                .used_balances
                .get(currency)
                .copied()
                .unwrap_or_default();

            balances.push(Balance {
                currency: currency.clone(),
                total: *total,
                locked,
            });
        }
        balances
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Trade {
    pub coin: String,
    pub side: Side,
    #[serde(rename = "px")]
    pub price: Decimal,
    #[serde(rename = "sz")]
    pub size: Decimal,
    #[serde(with = "ts_milliseconds")]
    pub time: DateTime<Utc>,
    pub oid: u64,
    pub cloid: Option<String>,
    pub fee: Decimal,
    pub fee_token: String,
    pub tid: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct BookLevel {
    #[serde(rename = "px")]
    pub price: Decimal,
    #[serde(rename = "sz")]
    pub size: Decimal,
}

#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct BookData {
    pub coin: String,
    pub sequence_number: u64,
    #[serde(with = "ts_milliseconds")]
    pub time: DateTime<Utc>,
    pub levels: [Vec<BookLevel>; 2], // index[0]: bids, index[1]:asks
}

impl BookData {
    pub fn new(coin: String) -> Self {
        Self {
            coin,
            sequence_number: Default::default(),
            time: Utc::now(),
            levels: Default::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FundingData {
    pub market: Market,
    pub funding: Decimal,
}

#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct Balance {
    pub currency: String,
    pub locked: Decimal,
    pub total: Decimal,
}

#[derive(Debug, Clone)]
pub enum ExchangeEvent {
    Book(BookData),
    OpenOrders(String, Order),
    Trades(String, Trade),
    Balances(String, Vec<Balance>),
    Positions(String, PositionMetrics),
    FundingRate(Market, Decimal),
}

pub type EventReceiver = mpsc::UnboundedReceiver<ExchangeEvent>;
pub type EventSender = mpsc::UnboundedSender<ExchangeEvent>;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PlaceOrder {
    pub account: String,
    pub side: Side,
    pub order_type: OrderType,
    pub quantity: Decimal,
    pub cloid: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PlaceOrderMarket {
    pub market: Market,
    pub order: PlaceOrder,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ModifyOrder {
    pub order_id: u64,
    pub order: PlaceOrder,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename = "camelCase", tag = "type")]
pub struct CancelOrder {
    pub account: String,
    pub order_id: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename = "camelCase", tag = "type")]
pub struct CancelAll {
    pub account: String,
    pub market: Option<Market>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "action", content = "data", rename_all = "camelCase")]
pub enum OrderAction {
    Place(PlaceOrderMarket),
    Modify(ModifyOrder),
    Cancel(CancelOrder),
    CancelAll(CancelAll),
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ExchangeConfig {
    #[serde(default)]
    pub markets: HashMap<Market, BookData>,
    pub persistence_path: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct LatencyConfig {
    #[serde(with = "duration_serde")]
    pub ws_latency: Duration,
    #[serde(with = "duration_serde")]
    pub http_latency: Duration,
}

impl LatencyConfig {
    pub async fn wait_http_latency(&self) {
        sleep(self.http_latency).await;
    }

    pub async fn wait_ws_latency(&self) {
        sleep(self.ws_latency).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use rust_decimal_macros::dec;

    #[test]
    fn test_order_serialization() {
        let order = Order {
            coin: "eth/usdc-perp".to_string(),
            oid: 1234567890,
            cloid: Some("order_1234567890".to_string()),
            side: Side::Sell,
            price: Decimal::from(1600),
            size: dec!(0.05),
            original_size: dec!(0.05),
            timestamp: Utc.timestamp_millis_opt(1747039787755).unwrap(),
            tif: TimeInForce::Gtc,
            status: OrderStatus::New,
        };

        let serialized = serde_json::to_string(&order).unwrap();

        let expected = r#"{"coin":"eth/usdc-perp","oid":1234567890,"cloid":"order_1234567890","side":"ask","limitPx":"1600","sz":"0.05","origSz":"0.05","timestamp":1747039787755,"tif":"gtc","status":"new"}"#;
        assert_eq!(serialized, expected);
    }

    #[test]
    fn test_trade_serialization() {
        let trade = Trade {
            coin: "eth/usdc-spot".to_string(),
            side: Side::Buy,
            price: Decimal::from(1820),
            size: dec!(0.1),
            time: Utc.timestamp_millis_opt(1746689701962).unwrap(),
            oid: 1001,
            cloid: Some("1002".to_string()),
            fee: dec!(0.01),
            fee_token: "usd".to_string(),
            tid: 1,
        };

        let serialized = serde_json::to_string(&trade).unwrap();

        let expected = r#"{"coin":"eth/usdc-spot","side":"bid","px":"1820","sz":"0.1","time":1746689701962,"oid":1001,"cloid":"1002","fee":"0.01","feeToken":"usd","tid":1}"#;
        assert_eq!(serialized, expected);
    }

    #[test]
    fn test_market_parsing() {
        let market: Market = "ETH/USDC-spot".parse().unwrap();
        assert_eq!(market.base, "ETH");
        assert_eq!(market.quote, "USDC");
        assert_eq!(market.market_type, MarketType::Spot);
        assert_eq!(market.to_string(), "ETH/USDC-spot");

        let market: Market = "BTC/USDC-perp".parse().unwrap();
        assert_eq!(market.market_type, MarketType::Perp);
    }
}
