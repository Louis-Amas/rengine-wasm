use crate::public::types::{
    BinanceDepth, BinanceFundingRate, BinanceInstrumentsPayload, BinanceOpenInterest,
    ContractStatus, ContractType, FundingInfo, SymbolFilter,
};
use anyhow::Result;
use async_trait::async_trait;
use futures::future::join_all;
use rengine_interfaces::PublicExchangeReader;
use rengine_non_wasm_types::{send_changes, ChangesTx};
use rengine_types::{
    Action, Instrument, InstrumentDetails, Mapping, MappingInner, MarketSpec, MarketType, Symbol,
    Venue, VenueBookKey,
};
use rengine_utils::http::RequestExt;
use reqwest::Client;
use rust_decimal::Decimal;
use std::collections::HashMap;
use tracing::error;

pub const BINANCE_FUTURE_DEFAULT_HTTP: &str = "https://fapi.binance.com";

#[derive(Clone)]
pub struct HttpClient {
    client: Client,
    base_url: String,
    funding_info: HashMap<String, FundingInfo>,
}

impl Default for HttpClient {
    fn default() -> Self {
        Self {
            client: Client::new(),
            base_url: BINANCE_FUTURE_DEFAULT_HTTP.to_string(),
            funding_info: HashMap::new(),
        }
    }
}

impl HttpClient {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            client: Client::new(),
            base_url: base_url.into(),
            funding_info: HashMap::new(),
        }
    }

    pub async fn fetch_funding_info(&mut self) -> Result<()> {
        let url = format!("{}/fapi/v1/fundingInfo", self.base_url);
        let info: Vec<FundingInfo> = self
            .client
            .get(url)
            .query(&[("limit", "1000")])
            .send_ok("binance_perp_funding_info")
            .await?
            .json()
            .await?;

        self.funding_info = info
            .into_iter()
            .map(|info| (info.symbol.clone(), info))
            .collect();

        Ok(())
    }

    pub async fn exchange_info(&self) -> Result<BinanceInstrumentsPayload> {
        let url = format!("{}/fapi/v1/exchangeInfo", self.base_url);
        self.client
            .get(url)
            .send_ok("binance_perp_exchange_info")
            .await?
            .json()
            .await
            .map_err(Into::into)
    }

    pub async fn depth(&self, symbol: &str, limit: u32) -> Result<BinanceDepth> {
        let url = format!("{}/fapi/v1/depth", self.base_url);
        self.client
            .get(url)
            .query(&[("symbol", symbol), ("limit", &limit.to_string())])
            .send_ok("binance_perp_depth")
            .await?
            .json()
            .await
            .map_err(Into::into)
    }

    /// Current open interest (base-asset units) for a single perp symbol.
    /// Binance has no batched endpoint — one HTTP round-trip per symbol.
    pub async fn open_interest(&self, symbol: &str) -> Result<BinanceOpenInterest> {
        let url = format!("{}/fapi/v1/openInterest", self.base_url);
        self.client
            .get(url)
            .query(&[("symbol", symbol)])
            .send_ok("binance_perp_open_interest")
            .await?
            .json()
            .await
            .map_err(Into::into)
    }

    pub async fn funding_rates(&self) -> Result<Vec<BinanceFundingRate>> {
        let url = format!("{}/fapi/v1/fundingRate", self.base_url);
        self.client
            .get(url)
            .query(&[("limit", "1000")])
            .send_ok("binance_perp_funding_rates")
            .await?
            .json()
            .await
            .map_err(Into::into)
    }

    /// Discover the default instrument + token mapping for Binance Perp.
    ///
    /// Every TRADING perpetual from `/fapi/v1/exchangeInfo` becomes an
    /// [`InstrumentDetails`] keyed by its native symbol (e.g. `ETHUSDT`)
    /// with lowercased base/quote + uppercase→lowercase token aliases.
    pub async fn discover_mapping(&self, venue: Venue) -> Result<MappingInner> {
        let info = self.exchange_info().await?;
        let mut instruments: HashMap<Instrument, InstrumentDetails> = HashMap::new();
        let mut tokens: HashMap<Symbol, Symbol> = HashMap::new();

        for sym in info.symbols {
            if sym.contract_type != ContractType::Perpetual || sym.status != ContractStatus::Trading
            {
                continue;
            }

            let base = sym.base_asset.to_lowercase();
            let quote = sym.quote_asset.to_lowercase();
            let details = InstrumentDetails {
                base: Symbol::from(base.as_str()),
                quote: Symbol::from(quote.as_str()),
                market_type: MarketType::Perp,
            };
            instruments.insert(Instrument::from(sym.symbol.as_str()), details);
            tokens.insert(
                Symbol::from(sym.base_asset.as_str()),
                Symbol::from(base.as_str()),
            );
            tokens.insert(
                Symbol::from(sym.quote_asset.as_str()),
                Symbol::from(quote.as_str()),
            );
        }

        Ok(MappingInner::from_venue_parts(venue, instruments, tokens))
    }

    pub async fn all_market_specs(&self) -> Result<Vec<(Symbol, MarketSpec)>> {
        let info = self.exchange_info().await?;
        let mut specs = Vec::new();

        for sym in info.symbols {
            if sym.contract_type != ContractType::Perpetual || sym.status != ContractStatus::Trading
            {
                continue;
            }

            let mut price_tick_size = None;
            let mut qty_step_size = None;
            let mut min_notional = None;

            for filter in sym.filters {
                match filter {
                    SymbolFilter::PriceFilter { tick_size } => price_tick_size = Some(tick_size),
                    SymbolFilter::LotSize { step_size } => qty_step_size = Some(step_size),
                    SymbolFilter::MinNotional { notional } => min_notional = Some(notional),
                    _ => {}
                }
            }

            if let (Some(price_tick_size), Some(qty_step_size), Some(min_notional)) =
                (price_tick_size, qty_step_size, min_notional)
            {
                let price_decimals: u32 = price_tick_size.normalize().scale();
                let size_decimals: u32 = qty_step_size.normalize().scale();

                let spec = MarketSpec {
                    symbol: Symbol::from(sym.symbol.as_str()),
                    size_decimals,
                    min_size: qty_step_size,
                    size_increment: qty_step_size,
                    price_decimals,
                    min_price: price_tick_size,
                    price_increment: price_tick_size,
                    contract_size: Decimal::ONE,
                    market_type: MarketType::Perp,
                    max_leverage: None,
                    min_notional: Some(min_notional),
                };
                specs.push((Symbol::from(sym.symbol.as_str()), spec));
            }
        }

        Ok(specs)
    }
}

pub struct BinancePerpPublicReader {
    pub client: HttpClient,
    pub venue: Venue,
    pub changes_tx: ChangesTx,
    pub mapping: Mapping,
    /// Native instrument keys (e.g. `BTCUSDT`) whose open interest we poll.
    /// `None` means "every mapped perp on this venue" — matches the WS
    /// subscription-filter semantics in `BinancePerpPublicConfig::markets`.
    pub markets: Option<Vec<Instrument>>,
}

impl BinancePerpPublicReader {
    /// Poll `/fapi/v1/openInterest` per configured symbol and publish the
    /// result as `{venue}-open_interest-{symbol}` indicators. One request
    /// per symbol — Binance has no batched endpoint here — so keep the
    /// market list tight.
    pub async fn fetch_open_interest(&self) -> Result<()> {
        let symbols: Vec<Instrument> = match &self.markets {
            Some(list) => list.clone(),
            None => self
                .mapping
                .instruments(&self.venue)
                .map(|it| it.keys().cloned().collect())
                .unwrap_or_default(),
        };

        if symbols.is_empty() {
            return Ok(());
        }

        let futures: Vec<_> = symbols
            .iter()
            .map(|s| self.client.open_interest(s.as_str()))
            .collect();

        let actions: Vec<_> = join_all(futures)
            .await
            .into_iter()
            .zip(symbols.iter())
            .filter_map(|(result, sym)| match result {
                Ok(oi) => {
                    let mapped = self.mapping.map_instrument(&self.venue, sym).ok()?;
                    let key_str = mapped.key();
                    let indicator_key = format!("{}-open_interest-{}", self.venue, key_str)
                        .as_str()
                        .into();
                    Some(Action::SetIndicator(indicator_key, oi.open_interest))
                }
                Err(err) => {
                    error!(%sym, "couldn't fetch open interest: {err:?}");
                    None
                }
            })
            .collect();

        send_changes(&self.changes_tx, actions);

        Ok(())
    }
}

#[async_trait]
impl PublicExchangeReader for BinancePerpPublicReader {
    async fn fetch_book(&self) -> Result<()> {
        Ok(())
    }

    async fn fetch_funding(&self) -> Result<()> {
        // OI is a slow-moving per-market indicator — reuse the funding poll
        // cadence (5 min default) instead of adding a separate knob.
        let _ = self.fetch_open_interest().await;
        Ok(())
    }

    async fn fetch_market_specs(&self) -> Result<()> {
        match self.client.all_market_specs().await {
            Ok(specs) => {
                let mut actions = Vec::new();
                for (symbol, mut spec) in specs {
                    if let Ok(details) = self.mapping.map_instrument(&self.venue, &symbol) {
                        let mapped_symbol = details.key();
                        let key = VenueBookKey {
                            venue: self.venue.clone(),
                            instrument: mapped_symbol.clone(),
                        };
                        spec.symbol = mapped_symbol.clone();
                        actions.push(Action::SetMarketSpec(key, spec));
                    }
                }
                send_changes(&self.changes_tx, actions);
            }
            Err(err) => error!("couldn't fetch market specs {err:?}"),
        }
        Ok(())
    }
}
