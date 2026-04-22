use crate::public::types::{BinanceDepth, BinanceInstrumentsPayload, SymbolFilter};
use anyhow::Result;
use async_trait::async_trait;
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

pub const BINANCE_SPOT_DEFAULT_HTTP: &str = "https://api.binance.com";

#[derive(Clone)]
pub struct HttpClient {
    client: Client,
    base_url: String,
}

impl Default for HttpClient {
    fn default() -> Self {
        Self {
            client: Client::new(),
            base_url: BINANCE_SPOT_DEFAULT_HTTP.to_string(),
        }
    }
}

impl HttpClient {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            client: Client::new(),
            base_url: base_url.into(),
        }
    }

    pub const fn client(&self) -> &Client {
        &self.client
    }

    pub fn get(&self, path: &str) -> reqwest::RequestBuilder {
        let url = format!("{}{}", self.base_url, path);
        self.client.get(url)
    }

    pub async fn exchange_info(&self) -> Result<BinanceInstrumentsPayload> {
        let url = format!("{}/api/v3/exchangeInfo", self.base_url);
        self.client
            .get(url)
            .query(&[("permissions", "SPOT"), ("symbolStatus", "TRADING")])
            .send_ok("binance_spot_exchange_info")
            .await?
            .json()
            .await
            .map_err(Into::into)
    }

    pub async fn depth(&self, symbol: &str, limit: u32) -> Result<BinanceDepth> {
        let url = format!("{}/api/v3/depth", self.base_url);
        self.client
            .get(url)
            .query(&[("symbol", symbol), ("limit", &limit.to_string())])
            .send_ok("binance_spot_depth")
            .await?
            .json()
            .await
            .map_err(Into::into)
    }

    /// Discover the default instrument + token mapping for Binance Spot.
    ///
    /// Each TRADING SPOT symbol returned by `/api/v3/exchangeInfo` maps its
    /// concatenated ticker (e.g. `ETHUSDT`) onto an [`InstrumentDetails`]
    /// with lowercased `base`/`quote`, plus token aliases from the uppercase
    /// asset names back to the lowercase form used internally.
    pub async fn discover_mapping(&self, venue: Venue) -> Result<MappingInner> {
        let info = self.exchange_info().await?;
        let mut instruments: HashMap<Instrument, InstrumentDetails> = HashMap::new();
        let mut tokens: HashMap<Symbol, Symbol> = HashMap::new();

        for sym in info.symbols {
            let base = sym.base_asset.to_lowercase();
            let quote = sym.quote_asset.to_lowercase();
            let details = InstrumentDetails {
                base: Symbol::from(base.as_str()),
                quote: Symbol::from(quote.as_str()),
                market_type: MarketType::Spot,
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
            let mut price_tick_size = None;
            let mut qty_step_size = None;
            let mut min_notional = None;

            for filter in sym.filters {
                match filter {
                    SymbolFilter::PriceFilter { tick_size } => price_tick_size = Some(tick_size),
                    SymbolFilter::LotSize { step_size } => qty_step_size = Some(step_size),
                    SymbolFilter::Notional { min_notional: m } => min_notional = Some(m),
                    _ => {}
                }
            }

            if let (Some(price_tick_size), Some(qty_step_size), Some(min_notional)) =
                (price_tick_size, qty_step_size, min_notional)
            {
                // Calculate decimals from tick_size/step_size
                let price_decimals = price_tick_size.normalize().scale();
                let size_decimals = qty_step_size.normalize().scale();

                let spec = MarketSpec {
                    symbol: Symbol::from(sym.symbol.as_str()),
                    size_decimals,
                    min_size: qty_step_size,
                    size_increment: qty_step_size,
                    price_decimals,
                    min_price: price_tick_size,
                    price_increment: price_tick_size,
                    contract_size: Decimal::ONE,
                    market_type: MarketType::Spot,
                    max_leverage: None,
                    min_notional: Some(min_notional),
                };

                specs.push((Symbol::from(sym.symbol.as_str()), spec));
            }
        }

        Ok(specs)
    }
}

pub struct BinanceSpotPublicReader {
    pub client: HttpClient,
    pub venue: Venue,
    pub changes_tx: ChangesTx,
    pub mapping: Mapping,
}

#[async_trait]
impl PublicExchangeReader for BinanceSpotPublicReader {
    async fn fetch_book(&self) -> Result<()> {
        // Not supported
        Ok(())
    }

    async fn fetch_funding(&self) -> Result<()> {
        // Not supported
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
