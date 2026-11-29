use crate::types::{AssetPosition, HyperLiquidSide, Trade};
use alloy::primitives::Address;
use anyhow::{anyhow, Result};
use chrono::{serde::ts_milliseconds, DateTime, Utc};
use rengine_types::{ClientOrderId, MarketSpec, MarketType, SharedStr, Symbol};
use rengine_utils::http::RequestExt;
use reqwest::{Client, Method};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::{
    de::{self, SeqAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use std::fmt;

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OpenOrdersResponse {
    pub coin: SharedStr,
    pub limit_px: Decimal,
    pub oid: u64,
    pub side: HyperLiquidSide,
    pub sz: Decimal,
    pub cloid: Option<ClientOrderId>,

}


#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UserStateResponse {
    pub asset_positions: Vec<AssetPosition>,

    pub withdrawable: Decimal,
}

#[derive(Deserialize, Debug)]
pub(crate) struct Level {

    pub px: Decimal,
    pub sz: Decimal,
}

#[derive(Debug)]
pub(crate) struct L2Book {
    pub(crate) bids: Vec<Level>,
    pub(crate) asks: Vec<Level>,
}

impl<'de> Deserialize<'de> for L2Book {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct L2BookVisitor;

        impl<'de> Visitor<'de> for L2BookVisitor {
            type Value = L2Book;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a two-element array with bids and asks")
            }

            fn visit_seq<V>(self, mut seq: V) -> Result<L2Book, V::Error>
            where
                V: SeqAccess<'de>,
            {
                let bids: Vec<Level> = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(0, &self))?;
                let asks: Vec<Level> = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(1, &self))?;
                Ok(L2Book { bids, asks })
            }
        }

        deserializer.deserialize_seq(L2BookVisitor)
    }
}

#[derive(Deserialize, Debug)]
pub(crate) struct L2SnapshotResponse {

    pub(crate) levels: L2Book,

}

#[derive(Deserialize, Debug)]
pub(crate) struct Balance {
    pub(crate) coin: Symbol,
    pub(crate) hold: Decimal,
    pub(crate) total: Decimal,
}

#[derive(Deserialize, Debug)]
pub(crate) struct BalancesResponse {
    pub(crate) balances: Vec<Balance>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FundingRateEntry {
    pub(crate) coin: Symbol,
    pub(crate) funding_rate: Decimal,
    pub(crate) premium: Decimal,
    #[serde(with = "ts_milliseconds")]
    pub(crate) time: DateTime<Utc>,
}


#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PerpUniverseEntry {
    pub name: Symbol,
    pub sz_decimals: u32,
    #[serde(default)]
    pub max_leverage: Option<u32>,
    #[serde(default)]
    pub only_isolated: Option<bool>,
}


#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub(crate) struct PerpAssetCtx {
    pub day_ntl_vlm: Decimal,
    pub funding: Decimal,
    pub impact_pxs: Option<Vec<Decimal>>,
    pub mark_px: Decimal,
    pub mid_px: Option<Decimal>,
    pub open_interest: Decimal,
    pub oracle_px: Decimal,
    pub premium: Option<Decimal>,
    pub prev_day_px: Decimal,
}


#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PerpMetaResponse {
    pub universe: Vec<PerpUniverseEntry>,
}


#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PerpDex {
    pub name: String,
    #[serde(default)]
    pub full_name: Option<String>,
    #[serde(default)]
    pub deployer: Option<String>,
    #[serde(default)]
    pub oracle_updater: Option<String>,
}


#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(dead_code)]
pub(crate) struct PerpMetaAndAssetCtxs(pub PerpMetaResponse, pub Vec<PerpAssetCtx>);


#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct EvmContract {
    pub address: String,
    pub evm_extra_wei_decimals: i32,
}


#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SpotToken {
    pub name: Symbol,
    pub sz_decimals: u32,
    pub wei_decimals: u32,
    pub index: u32,
    pub token_id: String,
    pub is_canonical: bool,
    #[serde(default)]
    pub evm_contract: Option<EvmContract>,
    #[serde(default)]
    pub full_name: Option<String>,
}


#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SpotUniverseEntry {
    pub name: Symbol,
    pub tokens: Vec<u32>,
    pub index: u32,
    pub is_canonical: bool,
}


#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SpotMetaResponse {
    pub tokens: Vec<SpotToken>,
    pub universe: Vec<SpotUniverseEntry>,
}


#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SpotAssetCtx {
    pub day_ntl_vlm: Decimal,
    pub mark_px: Decimal,
    pub mid_px: Option<Decimal>,

    pub prev_day_px: Decimal,
    pub circulating_supply: Decimal,
}


#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SpotMetaAndAssetCtxsResponse(pub SpotMetaResponse, pub Vec<SpotAssetCtx>);


fn market_spec_from_perp(entry: &PerpUniverseEntry) -> MarketSpec {
    let size_decimals = entry.sz_decimals;
    let size_increment = Decimal::new(1, size_decimals);

    let price_decimals = 6u32.saturating_sub(size_decimals);
    let price_increment = Decimal::new(1, price_decimals);

    MarketSpec {
        symbol: entry.name.clone(),
        size_decimals,
        min_size: size_increment,
        size_increment,
        price_decimals,
        min_price: price_increment,
        price_increment,
        contract_size: Decimal::ONE,
        market_type: MarketType::Perp,
        max_leverage: entry.max_leverage,
        min_notional: Some(dec!(10)),
    }
}


fn market_spec_from_spot(market: &SpotUniverseEntry, token: &SpotToken) -> MarketSpec {
    let size_decimals = token.sz_decimals;
    let size_increment = Decimal::new(1, size_decimals);

    let price_decimals = 8u32.saturating_sub(size_decimals);
    let price_increment = Decimal::new(1, price_decimals);

    MarketSpec {
        symbol: market.name.clone(),
        size_decimals,
        min_size: size_increment,
        size_increment,
        price_decimals,
        min_price: price_increment,
        price_increment,
        contract_size: Decimal::ONE,
        market_type: MarketType::Spot,
        max_leverage: None,
        min_notional: Some(dec!(10)),
    }
}

use strum::AsRefStr;

#[derive(Deserialize, Serialize, Debug, Clone, AsRefStr)]
#[serde(tag = "type")]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "snake_case")]
pub(crate) enum InfoRequest {
    #[serde(rename = "clearinghouseState")]
    UserState {
        user: Address,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dex: Option<String>,
    },
    #[serde(rename = "batchClearinghouseStates")]
    UserStates {
        users: Vec<Address>,
    },
    #[serde(rename = "spotClearinghouseState")]
    UserTokenBalances {
        user: Address,
    },
    UserFees {
        user: Address,
    },
    OpenOrders {
        user: Address,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dex: Option<String>,
    },
    OrderStatus {
        user: Address,
        oid: u64,
    },
    Meta {


        #[serde(default, skip_serializing_if = "Option::is_none")]
        dex: Option<String>,
    },
    MetaAndAssetCtxs {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dex: Option<String>,
    },
    SpotMeta,
    SpotMetaAndAssetCtxs,
    PerpDexs,
    AllMids,
    UserFills {
        user: Address,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dex: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    FundingHistory {
        coin: Symbol,
        start_time: u64,
        end_time: Option<u64>,
    },
    #[serde(rename_all = "camelCase")]
    UserFunding {
        user: Address,
        start_time: u64,
        end_time: Option<u64>,
    },
    L2Book {
        coin: String,
    },
    RecentTrades {
        coin: String,
    },
}

impl InfoRequest {
    fn label(&self) -> String {
        format!("hyperliquid_{}", self.as_ref())
    }
}

const URL: &str = "https://api.hyperliquid.xyz";

#[derive(Default)]
pub(crate) struct HttpClient {
    client: Client,
}

impl HttpClient {
    async fn send_info_request<T: for<'a> Deserialize<'a>>(
        &self,
        info_request: InfoRequest,
    ) -> Result<T> {
        let base = URL;

        let url = format!("{base}/info");
        let label = info_request.label();
        self.client
            .request(Method::POST, url)
            .json(&info_request)
            .send_ok(&label)
            .await?
            .json::<T>()
            .await
            .map_err(Into::into)
    }


    pub(crate) async fn open_orders_for_dex(
        &self,
        address: Address,
        dex: Option<&str>,
    ) -> Result<Vec<OpenOrdersResponse>> {
        let input = InfoRequest::OpenOrders {
            user: address,
            dex: dex.map(str::to_string),
        };
        self.send_info_request(input).await
    }


    pub(crate) async fn user_state_for_dex(
        &self,
        address: Address,
        dex: Option<&str>,
    ) -> Result<UserStateResponse> {
        let input = InfoRequest::UserState {
            user: address,
            dex: dex.map(str::to_string),
        };
        self.send_info_request(input).await
    }

    pub(crate) async fn l2_snapshot(&self, coin: &Symbol) -> Result<L2SnapshotResponse> {
        let input = InfoRequest::L2Book {
            coin: coin.to_string(),
        };
        self.send_info_request(input).await
    }

    pub(crate) async fn user_token_balances(&self, address: Address) -> Result<BalancesResponse> {
        let input = InfoRequest::UserTokenBalances { user: address };

        self.send_info_request(input).await
    }


    pub(crate) async fn trades_for_dex(
        &self,
        address: Address,
        dex: Option<&str>,
    ) -> Result<Vec<Trade>> {
        let input = InfoRequest::UserFills {
            user: address,
            dex: dex.map(str::to_string),
        };

        let trades = self.send_info_request::<Vec<Trade>>(input).await?;

        Ok(trades)
    }

    pub(crate) async fn funding_rate(&self, symbol: &Symbol) -> Result<FundingRateEntry> {
        let start_time = (Utc::now() - chrono::Duration::hours(1) - chrono::Duration::minutes(10))
            .timestamp_millis();

        let input = InfoRequest::FundingHistory {
            coin: symbol.clone(),
            start_time: start_time as u64,
            end_time: None,
        };

        let fundings = self
            .send_info_request::<Vec<FundingRateEntry>>(input)
            .await?;

        fundings
            .into_iter()
            .next_back()
            .ok_or_else(|| anyhow!("couldn't get funding data for {}", symbol))
    }


    pub(crate) async fn perp_meta(&self) -> Result<PerpMetaResponse> {
        let input = InfoRequest::Meta { dex: None };
        self.send_info_request(input).await
    }


    pub(crate) async fn perp_meta_for_dex(&self, dex: &str) -> Result<PerpMetaResponse> {
        let input = InfoRequest::Meta {
            dex: Some(dex.to_string()),
        };
        self.send_info_request(input).await
    }


    pub(crate) async fn perp_meta_and_asset_ctxs(
        &self,
        dex: Option<&str>,
    ) -> Result<PerpMetaAndAssetCtxs> {
        let input = InfoRequest::MetaAndAssetCtxs {
            dex: dex.map(str::to_string),
        };
        self.send_info_request(input).await
    }


    pub(crate) async fn perp_dexs(&self) -> Result<Vec<Option<PerpDex>>> {
        let input = InfoRequest::PerpDexs;
        self.send_info_request(input).await
    }


    pub(crate) async fn spot_meta(&self) -> Result<SpotMetaResponse> {
        let input = InfoRequest::SpotMeta;
        self.send_info_request(input).await
    }


    #[allow(dead_code)]
    pub(crate) async fn spot_meta_and_asset_ctxs(&self) -> Result<SpotMetaAndAssetCtxsResponse> {
        let input = InfoRequest::SpotMetaAndAssetCtxs;
        self.send_info_request(input).await
    }


    #[allow(dead_code)]
    pub(crate) async fn perp_market_spec(&self, symbol: &Symbol) -> Result<MarketSpec> {
        let meta = self.perp_meta().await?;

        let entry = meta
            .universe
            .iter()
            .find(|e| &e.name == symbol)
            .ok_or_else(|| anyhow!("couldn't find perp market spec for {}", symbol))?;

        Ok(market_spec_from_perp(entry))
    }


    #[allow(dead_code)]
    pub(crate) async fn spot_market_spec(&self, symbol: &Symbol) -> Result<MarketSpec> {
        let meta = self.spot_meta().await?;

        let market = meta
            .universe
            .iter()
            .find(|e| &e.name == symbol)
            .ok_or_else(|| anyhow!("couldn't find spot market spec for {}", symbol))?;


        let base_token_index = *market
            .tokens
            .first()
            .ok_or_else(|| anyhow!("spot market {} has no tokens", symbol))?;

        let token = meta
            .tokens
            .iter()
            .find(|t| t.index == base_token_index)
            .ok_or_else(|| anyhow!("couldn't find token for spot market {}", symbol))?;

        Ok(market_spec_from_spot(market, token))
    }


    pub(crate) async fn hip3_perp_dex_index(&self, dex: &str) -> Result<u32> {
        let dexes = self.perp_dexs().await?;
        for (idx, entry) in dexes.iter().enumerate() {
            if let Some(d) = entry {
                if d.name == dex {
                    return Ok(idx as u32);
                }
            }
        }
        Err(anyhow!("hip3 perp dex '{}' not found", dex))
    }


    pub(crate) async fn hip3_market_specs(&self, dex: &str) -> Result<Vec<(Symbol, MarketSpec)>> {
        let meta = self.perp_meta_for_dex(dex).await?;
        Ok(meta
            .universe
            .iter()
            .map(|entry| {
                let spec = market_spec_from_perp(entry);
                (entry.name.clone(), spec)
            })
            .collect())
    }


    pub(crate) async fn all_perp_market_specs(&self) -> Result<Vec<(Symbol, MarketSpec)>> {
        let meta = self.perp_meta().await?;

        Ok(meta
            .universe
            .iter()
            .map(|entry| (entry.name.clone(), market_spec_from_perp(entry)))
            .collect())
    }


    pub(crate) async fn all_spot_market_specs(&self) -> Result<Vec<(Symbol, MarketSpec)>> {
        let meta = self.spot_meta().await?;

        Ok(meta
            .universe
            .iter()
            .filter_map(|market| {
                if market.tokens.len() < 2 {
                    return None;
                }
                let base_token_index = market.tokens[0];
                let base_token = meta.tokens.iter().find(|t| t.index == base_token_index)?;

                Some((
                    market.name.clone(),
                    market_spec_from_spot(market, base_token),
                ))
            })
            .collect())
    }
}
