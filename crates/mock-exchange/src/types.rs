use crate::utils::{duration_serde, ts_milliseconds};
use anyhow::{anyhow, bail, Result};
use chrono::{DateTime, Utc};
use rengine_types::{NonNegativeDecimal, PositiveDecimal};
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
    Ioc,
    PostOnly,
    ReduceOnly,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum OrderType {
    Market,


    ReduceOnlyMarket,
    Limit {
        price: Decimal,
        tif: TimeInForce,
    },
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

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum OrderState {
    Resting {
        remaining: PositiveDecimal,
    },
    PartiallyFilled {
        filled: PositiveDecimal,
        remaining: PositiveDecimal,
    },
    Filled {
        filled: PositiveDecimal,
    },
    Cancelled {
        filled: NonNegativeDecimal,
        cancelled_remaining: PositiveDecimal,
    },
}

impl OrderState {
    pub const fn new_resting(quantity: PositiveDecimal) -> Self {
        Self::Resting {
            remaining: quantity,
        }
    }

    pub fn from_wire(original_size: Decimal, remaining_size: Decimal) -> Result<Self> {
        let orig = PositiveDecimal::new(original_size)
            .map_err(|err| anyhow!("invalid order original_size: {err}"))?;
        let rem = NonNegativeDecimal::new(remaining_size)
            .map_err(|err| anyhow!("invalid order remaining size: {err}"))?;
        if rem.get() > orig.get() {
            bail!(
                "invalid order state: remaining {} exceeds original_size {}",
                rem,
                orig
            );
        }
        let filled_dec = orig.get() - rem.get();
        match (
            PositiveDecimal::new(filled_dec).ok(),
            rem.as_positive(),
        ) {
            (None, Some(remaining)) => Ok(Self::Resting { remaining }),
            (Some(filled), Some(remaining)) => Ok(Self::PartiallyFilled { filled, remaining }),
            (Some(filled), None) => Ok(Self::Filled { filled }),
            (None, None) => bail!("invalid zero-sized order state"),
        }
    }

    pub fn apply_fill(self, fill_qty: PositiveDecimal) -> Result<Self> {
        match self {
            Self::Resting { remaining } => {
                let next_rem = remaining
                    .checked_sub(fill_qty)
                    .ok_or_else(|| anyhow!("fill {fill_qty} exceeds resting {remaining}"))?;
                match next_rem.as_positive() {
                    Some(rem) => Ok(Self::PartiallyFilled {
                        filled: fill_qty,
                        remaining: rem,
                    }),
                    None => Ok(Self::Filled { filled: fill_qty }),
                }
            }
            Self::PartiallyFilled { filled, remaining } => {
                let next_rem = remaining
                    .checked_sub(fill_qty)
                    .ok_or_else(|| anyhow!("fill {fill_qty} exceeds remaining {remaining}"))?;
                let total_filled = filled
                    .checked_add(fill_qty)
                    .ok_or_else(|| anyhow!("filled quantity overflow"))?;
                match next_rem.as_positive() {
                    Some(rem) => Ok(Self::PartiallyFilled {
                        filled: total_filled,
                        remaining: rem,
                    }),
                    None => Ok(Self::Filled {
                        filled: total_filled,
                    }),
                }
            }
            Self::Filled { .. } => bail!("cannot fill already-filled order"),
            Self::Cancelled { .. } => bail!("cannot fill cancelled order"),
        }
    }

    pub fn cancel(self) -> Result<Self> {
        match self {
            Self::Resting { remaining } => Ok(Self::Cancelled {
                filled: NonNegativeDecimal::ZERO,
                cancelled_remaining: remaining,
            }),
            Self::PartiallyFilled { filled, remaining } => Ok(Self::Cancelled {
                filled: filled.as_non_negative(),
                cancelled_remaining: remaining,
            }),
            Self::Filled { .. } => bail!("cannot cancel already-filled order"),
            Self::Cancelled { .. } => bail!("cannot cancel already-cancelled order"),
        }
    }

    pub fn modify_remaining(self, new_remaining: PositiveDecimal) -> Result<Self> {
        match self {
            Self::Resting { .. } => Ok(Self::Resting {
                remaining: new_remaining,
            }),
            Self::PartiallyFilled { filled, .. } => Ok(Self::PartiallyFilled {
                filled,
                remaining: new_remaining,
            }),
            Self::Filled { .. } => bail!("cannot modify already-filled order"),
            Self::Cancelled { .. } => bail!("cannot modify cancelled order"),
        }
    }

    pub fn remaining(self) -> NonNegativeDecimal {
        match self {
            Self::Resting { remaining } | Self::PartiallyFilled { remaining, .. } => {
                remaining.as_non_negative()
            }
            Self::Filled { .. } | Self::Cancelled { .. } => NonNegativeDecimal::ZERO,
        }
    }

    pub fn filled(self) -> NonNegativeDecimal {
        match self {
            Self::Resting { .. } => NonNegativeDecimal::ZERO,
            Self::PartiallyFilled { filled, .. } | Self::Filled { filled } => {
                filled.as_non_negative()
            }
            Self::Cancelled { filled, .. } => filled,
        }
    }

    pub fn original_size(self) -> PositiveDecimal {
        match self {
            Self::Resting { remaining } => remaining,
            Self::PartiallyFilled { filled, remaining } => {
                PositiveDecimal::new(filled.get() + remaining.get()).unwrap_or(remaining)
            }
            Self::Filled { filled } => filled,
            Self::Cancelled {
                filled,
                cancelled_remaining,
            } => PositiveDecimal::new(filled.get() + cancelled_remaining.get())
                .unwrap_or(cancelled_remaining),
        }
    }

    pub const fn status(self) -> OrderStatus {
        match self {
            Self::Resting { .. } => OrderStatus::New,
            Self::PartiallyFilled { .. } => OrderStatus::Updated,
            Self::Filled { .. } => OrderStatus::Filled,
            Self::Cancelled { .. } => OrderStatus::Cancelled,
        }
    }

    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Filled { .. } | Self::Cancelled { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EngineOrder {
    pub id: u64,
    pub cloid: Option<String>,
    pub side: Side,
    pub order_type: OrderType,
    pub state: OrderState,
}

#[derive(Serialize, Deserialize)]
struct EngineOrderWire {
    id: u64,
    cloid: Option<String>,
    side: Side,
    order_type: OrderType,
    original_size: Decimal,
    size: Decimal,
}

impl Serialize for EngineOrder {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let wire = EngineOrderWire {
            id: self.id,
            cloid: self.cloid.clone(),
            side: self.side,
            order_type: self.order_type.clone(),
            original_size: self.original_size(),
            size: self.remaining_size(),
        };
        wire.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for EngineOrder {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = EngineOrderWire::deserialize(deserializer)?;
        let state = OrderState::from_wire(wire.original_size, wire.size)
            .map_err(de::Error::custom)?;
        Ok(Self {
            id: wire.id,
            cloid: wire.cloid,
            side: wire.side,
            order_type: wire.order_type,
            state,
        })
    }
}

impl EngineOrder {
    pub fn new(
        id: u64,
        cloid: Option<String>,
        side: Side,
        order_type: OrderType,
        quantity: PositiveDecimal,
    ) -> Self {
        Self {
            id,
            cloid,
            side,
            order_type,
            state: OrderState::new_resting(quantity),
        }
    }

    pub fn remaining_size(&self) -> Decimal {
        self.state.remaining().get()
    }

    pub fn original_size(&self) -> Decimal {
        self.state.original_size().get()
    }

    pub fn apply_fill(&mut self, fill_qty: PositiveDecimal) -> Result<()> {
        self.state = self.state.apply_fill(fill_qty)?;
        Ok(())
    }

    pub fn cancel(&mut self) -> Result<()> {
        self.state = self.state.cancel()?;
        Ok(())
    }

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
            size: self.state.remaining().get(),
            original_size: self.state.original_size().get(),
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

    pub size: Decimal,

    pub entry_price: Decimal,

    pub mm_rate: Decimal,
}

impl Position {


    pub const fn new(market: Market) -> Self {
        Self::with_mm_rate(market, dec!(0.02))
    }


    pub const fn with_mm_rate(market: Market, mm_rate: Decimal) -> Self {
        Self {
            market,
            size: Decimal::ZERO,
            entry_price: Decimal::ZERO,
            mm_rate,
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
                mark_price,
            };
        }

        let upnl = self.size * (mark_price - self.entry_price);
        let equity = wallet_balance + upnl;
        let notional = self.size.abs() * mark_price;

        let leverage = if equity <= Decimal::ZERO {
            Decimal::MAX
        } else {
            notional / equity
        };


        let mm_signed = if self.size.is_sign_positive() {
            self.mm_rate
        } else {
            -self.mm_rate
        };
        let denom = self.size * (Decimal::ONE - mm_signed);
        let liquidation_price = if denom.is_zero() {
            Decimal::ZERO
        } else {
            (self.size * self.entry_price - wallet_balance) / denom
        };

        PositionMetrics {
            market: self.market.clone(),
            upnl,
            leverage,
            liquidation_price,
            collateral: wallet_balance,
            size: self.size,
            entry_price: self.entry_price,
            mark_price,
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


    pub mark_price: Decimal,
}


#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MarketRisk {


    pub mm_rate: Decimal,


    pub max_leverage: Decimal,
}

impl Default for MarketRisk {
    fn default() -> Self {
        Self {
            mm_rate: dec!(0.02),
            max_leverage: dec!(20),
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Account {
    pub balances: BTreeMap<String, Decimal>,
    pub used_balances: BTreeMap<String, Decimal>,
    pub open_orders: HashSet<u64>,
    pub positions: HashMap<Market, Position>,
    pub trades: Vec<EngineTrade>,

    #[serde(default)]
    pub fills: Vec<Trade>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarginHealth {
    Flat {
        cash: Decimal,
    },
    Solvent {
        equity: PositiveDecimal,
        maintenance_margin: NonNegativeDecimal,
    },
    Liquidating {
        equity: Decimal,
        maintenance_margin: PositiveDecimal,
    },
}

impl Account {
    pub fn margin_health_for_quote(
        &self,
        quote: &str,
        fallback_collateral: &str,
        mut mark_price: impl FnMut(&Market) -> Option<Decimal>,
    ) -> MarginHealth {
        let wallet_balance = self
            .balances
            .get(quote)
            .copied()
            .or_else(|| self.balances.get(fallback_collateral).copied())
            .unwrap_or_default();

        let mut has_open_perp = false;
        let mut total_upnl = Decimal::ZERO;
        let mut total_mm = Decimal::ZERO;

        for (market, position) in &self.positions {
            if position.size.is_zero()
                || market.market_type != MarketType::Perp
                || market.quote != quote
            {
                continue;
            }
            let Some(mid) = mark_price(market) else {
                continue;
            };
            has_open_perp = true;
            total_upnl += position.size * (mid - position.entry_price);
            total_mm += position.mm_rate * position.size.abs() * mid;
        }

        if !has_open_perp {
            return MarginHealth::Flat {
                cash: wallet_balance,
            };
        }

        let equity = wallet_balance + total_upnl;
        if equity <= total_mm {
            let mm = PositiveDecimal::new(total_mm).unwrap_or(PositiveDecimal::ONE);
            MarginHealth::Liquidating {
                equity,
                maintenance_margin: mm,
            }
        } else {
            let eq = PositiveDecimal::new(equity).unwrap_or(PositiveDecimal::ONE);
            let mm = NonNegativeDecimal::new(total_mm).unwrap_or(NonNegativeDecimal::ZERO);
            MarginHealth::Solvent {
                equity: eq,
                maintenance_margin: mm,
            }
        }
    }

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
    pub levels: [Vec<BookLevel>; 2],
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


    Liquidation {
        account: String,
        market: Market,
        size: Decimal,
        mark_price: Decimal,
    },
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


#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct FeeSchedule {
    pub maker: Decimal,
    pub taker: Decimal,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ExchangeConfig {
    #[serde(default)]
    pub fees: FeeSchedule,
    #[serde(default)]
    pub markets: HashMap<Market, BookData>,
    pub persistence_path: Option<String>,


    #[serde(default)]
    pub risk_overrides: HashMap<Market, MarketRisk>,
    #[serde(
        default = "default_liquidation_check_interval",
        with = "duration_serde"
    )]
    pub liquidation_check_interval: Duration,
    #[serde(
        default = "default_funding_settlement_interval",
        with = "duration_serde"
    )]
    pub funding_settlement_interval: Duration,
}

const fn default_liquidation_check_interval() -> Duration {
    Duration::from_millis(1000)
}

const fn default_funding_settlement_interval() -> Duration {
    Duration::from_secs(3600)
}

impl Default for ExchangeConfig {
    fn default() -> Self {
        Self {
            fees: FeeSchedule::default(),
            markets: HashMap::new(),
            persistence_path: None,
            risk_overrides: HashMap::new(),
            liquidation_check_interval: default_liquidation_check_interval(),
            funding_settlement_interval: default_funding_settlement_interval(),
        }
    }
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
