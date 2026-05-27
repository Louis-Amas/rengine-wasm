//! Public market-data reader for Deribit (perps + options) over REST.
//!
//! Deribit has no batched book endpoint, so `fetch_book` polls
//! `get_order_book` per configured instrument and publishes top-of-book.
//! Specs, funding and metadata use the per-currency batch endpoints.

use crate::{
    client::{DeribitClient, DERIBIT_DEFAULT_HTTP},
    instrument::{self, OptionKind},
    types::{DeribitBookSummary, DeribitInstrument, DeribitOrderBook},
    ws::public as ws_public,
};
use anyhow::Result;
use async_trait::async_trait;
use chrono::{TimeZone, Utc};
use futures::future::join_all;
use rengine_interfaces::PublicExchangeReader;
use rengine_non_wasm_types::{send_changes, ChangesTx, MarketDataRegistry};
use rengine_types::{
    db::MarketMetadataDb, Action, Instrument, InstrumentDetails, Level, Mapping, MappingInner,
    MarketSpec, MarketType, Symbol, TopBookUpdate, Venue, VenueBookKey,
};
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::env;
use tokio::task::JoinHandle;
use tracing::error;

/// Pull every active perpetual + option for the given currencies and fold
/// them into a [`MappingInner`] fragment keyed by native instrument name.
pub async fn discover_mapping(venue: Venue, currencies: &[String]) -> Result<MappingInner> {
    let client = DeribitClient::public(http_base());
    let mut instruments: HashMap<Instrument, InstrumentDetails> = HashMap::new();
    let mut tokens: HashMap<Symbol, Symbol> = HashMap::new();

    for currency in currencies {
        let listed = match fetch_instruments(&client, currency).await {
            Ok(listed) => listed,
            Err(err) => {
                error!(%currency, ?err, "deribit get_instruments failed");
                continue;
            }
        };
        for inst in listed {
            let Some(details) = details_of(&inst) else {
                continue;
            };
            register_token_alias(&mut tokens, &inst.base_currency);
            register_token_alias(&mut tokens, &inst.quote_currency);
            instruments.insert(inst.instrument_name.as_str().into(), details);
        }
    }

    Ok(MappingInner::from_venue_parts(venue, instruments, tokens))
}

fn http_base() -> String {
    env::var("DERIBIT_HTTP_URL").unwrap_or_else(|_| DERIBIT_DEFAULT_HTTP.to_string())
}

fn register_token_alias(tokens: &mut HashMap<Symbol, Symbol>, raw: &str) {
    let lower: Symbol = raw.to_lowercase().as_str().into();
    tokens.insert(raw.into(), lower.clone());
    tokens.insert(lower.clone(), lower);
}

/// Map a raw Deribit instrument to canonical [`InstrumentDetails`], or `None`
/// for kinds we don't model (spot, combos, inactive).
fn details_of(inst: &DeribitInstrument) -> Option<InstrumentDetails> {
    if !inst.is_active {
        return None;
    }
    if inst.is_perpetual() {
        return Some(instrument::perp_details(
            &inst.base_currency,
            &inst.quote_currency,
        ));
    }
    if inst.is_option() {
        let kind = OptionKind::parse(inst.option_type.as_deref()?)?;
        let strike = inst.strike?;
        let expiry = inst.expiration_timestamp?;
        return Some(instrument::option_details(
            &inst.base_currency,
            &inst.quote_currency,
            expiry,
            strike,
            kind,
        ));
    }
    None
}

async fn fetch_instruments(
    client: &DeribitClient,
    currency: &str,
) -> Result<Vec<DeribitInstrument>> {
    client
        .public_get(
            "get_instruments",
            &[
                ("currency", currency.to_uppercase()),
                ("expired", "false".to_string()),
            ],
        )
        .await
}

async fn fetch_book_summary(
    client: &DeribitClient,
    currency: &str,
) -> Result<Vec<DeribitBookSummary>> {
    client
        .public_get(
            "get_book_summary_by_currency",
            &[("currency", currency.to_uppercase())],
        )
        .await
}

pub struct DeribitPublic {
    pub http: DeribitPublicReader,
    /// WS streamer (ticker) tasks. REST polling on `http` is the fallback.
    pub handles: Vec<JoinHandle<Result<()>>>,
}

impl DeribitPublic {
    pub fn new(
        venue: Venue,
        config: crate::DeribitPublicConfig,
        changes_tx: ChangesTx,
        mapping: Mapping,
        md: MarketDataRegistry,
    ) -> Self {
        let http = DeribitPublicReader {
            client: DeribitClient::public(http_base()),
            venue: venue.clone(),
            changes_tx: changes_tx.clone(),
            mapping: mapping.clone(),
            currencies: config.effective_currencies(),
            markets: config.markets,
        };

        // Live top-of-book + funding over WS; REST `fetch_book` is the
        // backstop (disabled by default — see `PublicExchangePollingConfig`).
        let natives = http.selected_native();
        let handles = ws_public::spawn(venue, changes_tx, md.top, mapping, natives);

        Self { http, handles }
    }
}

pub struct DeribitPublicReader {
    pub client: DeribitClient,
    pub venue: Venue,
    pub changes_tx: ChangesTx,
    pub mapping: Mapping,
    pub currencies: Vec<String>,
    /// Canonical instrument keys to poll books for. `None` = every mapped
    /// instrument (use sparingly: one HTTP call per instrument per poll).
    pub markets: Option<Vec<Instrument>>,
}

impl DeribitPublicReader {
    /// Native instrument names whose order book we should poll / stream.
    pub(crate) fn selected_native(&self) -> Vec<Instrument> {
        match &self.markets {
            Some(keys) => keys
                .iter()
                .filter_map(|key| self.mapping.reverse_map_instrument(&self.venue, key).ok())
                .collect(),
            None => self
                .mapping
                .instruments(&self.venue)
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default(),
        }
    }

    /// Canonical key for a native instrument, when mapped.
    fn canonical(&self, native: &Instrument) -> Option<Instrument> {
        self.mapping
            .map_instrument(&self.venue, native)
            .ok()
            .map(|details| details.key())
    }
}

#[async_trait]
impl PublicExchangeReader for DeribitPublicReader {
    async fn fetch_book(&self) -> Result<()> {
        let natives = self.selected_native();
        let futures = natives.iter().map(|native| {
            let client = &self.client;
            let params = [
                ("instrument_name", native.to_string()),
                ("depth", "1".to_string()),
            ];
            async move {
                client
                    .public_get::<DeribitOrderBook>("get_order_book", &params)
                    .await
            }
        });

        let actions: Vec<Action> = join_all(futures)
            .await
            .into_iter()
            .zip(&natives)
            .filter_map(|(result, native)| match result {
                Ok(book) => {
                    let top_bid = Level {
                        price: book.best_bid_price?,
                        size: book.best_bid_amount.unwrap_or(Decimal::ZERO),
                    };
                    let top_ask = Level {
                        price: book.best_ask_price?,
                        size: book.best_ask_amount.unwrap_or(Decimal::ZERO),
                    };
                    let key = VenueBookKey {
                        venue: self.venue.clone(),
                        instrument: native.clone(),
                    };
                    Some(Action::SetTopBook(key, TopBookUpdate { top_bid, top_ask }))
                }
                Err(err) => {
                    error!(%native, ?err, "deribit get_order_book failed");
                    None
                }
            })
            .collect();

        send_changes(&self.changes_tx, actions);
        Ok(())
    }

    async fn fetch_market_specs(&self) -> Result<()> {
        let mut actions = Vec::new();
        for currency in &self.currencies {
            let listed = match fetch_instruments(&self.client, currency).await {
                Ok(listed) => listed,
                Err(err) => {
                    error!(%currency, ?err, "deribit get_instruments failed (specs)");
                    continue;
                }
            };
            for inst in listed {
                let Some(spec) = market_spec_of(&inst) else {
                    continue;
                };
                let native: Instrument = inst.instrument_name.as_str().into();
                let Some(canonical) = self.canonical(&native) else {
                    continue;
                };
                let key = VenueBookKey {
                    venue: self.venue.clone(),
                    instrument: canonical.clone(),
                };
                let mut spec = spec;
                spec.symbol = canonical;
                actions.push(Action::SetMarketSpec(key, spec));
            }
        }
        send_changes(&self.changes_tx, actions);
        Ok(())
    }

    async fn fetch_funding(&self) -> Result<()> {
        let mut actions = Vec::new();
        for currency in &self.currencies {
            let summaries = match fetch_book_summary(&self.client, currency).await {
                Ok(summaries) => summaries,
                Err(err) => {
                    error!(%currency, ?err, "deribit book summary failed (funding)");
                    continue;
                }
            };
            for summary in summaries {
                let Some(funding) = summary.current_funding else {
                    continue;
                };
                let native: Instrument = summary.instrument_name.as_str().into();
                let Some(canonical) = self.canonical(&native) else {
                    continue;
                };
                let key = format!("{}-funding-{}", self.venue, canonical)
                    .as_str()
                    .into();
                actions.push(Action::SetIndicator(key, funding));
            }
        }
        send_changes(&self.changes_tx, actions);
        Ok(())
    }

    async fn fetch_market_metadata(&self) -> Result<Vec<MarketMetadataDb>> {
        let now = Utc::now();
        let mut out = Vec::new();

        for currency in &self.currencies {
            let listed = match fetch_instruments(&self.client, currency).await {
                Ok(listed) => listed,
                Err(err) => {
                    error!(%currency, ?err, "deribit get_instruments failed (metadata)");
                    continue;
                }
            };
            let summaries = fetch_book_summary(&self.client, currency)
                .await
                .unwrap_or_else(|err| {
                    error!(%currency, ?err, "deribit book summary failed (metadata)");
                    Vec::new()
                });
            let by_name: HashMap<&str, &DeribitBookSummary> = summaries
                .iter()
                .map(|s| (s.instrument_name.as_str(), s))
                .collect();

            for inst in &listed {
                let market_type = if inst.is_perpetual() {
                    MarketType::Perp
                } else if inst.is_option() {
                    MarketType::Option
                } else {
                    continue;
                };
                let summary = by_name.get(inst.instrument_name.as_str());
                let expiry = inst.expiration_timestamp.and_then(|ms| {
                    if market_type == MarketType::Option {
                        Utc.timestamp_millis_opt(ms).single()
                    } else {
                        None
                    }
                });
                let extra = serde_json::json!({
                    "strike": inst.strike,
                    "option_type": inst.option_type,
                    "mark_price": summary.and_then(|s| s.mark_price),
                    "mid_price": summary.and_then(|s| s.mid_price),
                    "underlying_price": summary.and_then(|s| s.underlying_price),
                    "current_funding": summary.and_then(|s| s.current_funding),
                    "funding_8h": summary.and_then(|s| s.funding_8h),
                });
                out.push(MarketMetadataDb {
                    venue: self.venue.clone(),
                    instrument: inst.instrument_name.as_str().into(),
                    market_type,
                    base_volume_24h: summary.and_then(|s| s.volume),
                    quote_volume_24h: summary.and_then(|s| s.volume_usd),
                    open_interest: summary.and_then(|s| s.open_interest),
                    expiry,
                    resolution_source: None,
                    extra_json: extra.to_string(),
                    updated_at: now,
                });
            }
        }
        Ok(out)
    }
}

/// Build a [`MarketSpec`] from a raw instrument. `symbol` is left as the
/// native name; the reader overwrites it with the canonical key.
fn market_spec_of(inst: &DeribitInstrument) -> Option<MarketSpec> {
    let market_type = if inst.is_perpetual() {
        MarketType::Perp
    } else if inst.is_option() {
        MarketType::Option
    } else {
        return None;
    };
    let tick = inst.tick_size?;
    let min_amount = inst.min_trade_amount?;
    Some(MarketSpec {
        symbol: inst.instrument_name.as_str().into(),
        size_decimals: min_amount.normalize().scale(),
        min_size: min_amount,
        size_increment: min_amount,
        price_decimals: tick.normalize().scale(),
        min_price: tick,
        price_increment: tick,
        contract_size: inst.contract_size.unwrap_or(Decimal::ONE),
        market_type,
        max_leverage: None,
        min_notional: None,
    })
}

#[cfg(test)]
mod tests {
    use super::{discover_mapping, Venue};
    use rengine_types::{InstrumentDetails, MarketType};

    /// Live smoke test against Deribit's public API. Verifies discovery
    /// returns both perpetuals and options with canonical keys. Run with
    /// `cargo test -p deribit -- --ignored` (network required).
    #[tokio::test]
    #[ignore]
    async fn deribit_discover_mapping_live() {
        let venue: Venue = "deribit".into();
        let mapping = discover_mapping(venue.clone(), &["btc".to_string(), "eth".to_string()])
            .await
            .expect("discover_mapping succeeds against live Deribit");

        let instruments = mapping
            .instrument_mapping()
            .get(&venue)
            .expect("venue populated")
            .clone();
        assert!(!instruments.is_empty(), "expected discovered instruments");

        let has_perp = instruments
            .values()
            .any(|d| d.market_type == MarketType::Perp);
        let has_option = instruments
            .values()
            .any(|d| d.market_type == MarketType::Option);
        assert!(has_perp, "expected at least one perpetual");
        assert!(has_option, "expected at least one option");

        // Option canonical keys carry the contract spec, e.g.
        // `btc-20250627-100000-c/usd-option`.
        let sample_option = instruments
            .values()
            .find(|d| d.market_type == MarketType::Option)
            .map(InstrumentDetails::key)
            .expect("an option present");
        println!(
            "deribit discovered {} instruments; sample option key = {sample_option}",
            instruments.len()
        );
    }
}
