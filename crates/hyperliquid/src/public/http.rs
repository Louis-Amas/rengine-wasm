use crate::{http::HttpClient, hyperliquid::MarketConfig};
use anyhow::Result;
use async_trait::async_trait;
use chrono::Utc;
use futures::future::join_all;
use rengine_interfaces::PublicExchangeReader;
use rengine_non_wasm_types::{send_changes, ChangesTx};
use rengine_types::{
    db::MarketMetadataDb, Action, Level, Mapping, MarketType, Symbol, TopBookUpdate, Venue,
    VenueBookKey,
};
use std::collections::HashSet;
use tokio::sync::broadcast::Receiver;
use tracing::error;

pub struct HyperLiquidPublicReader {
    venue: Venue,
    client: HttpClient,
    mapping: Mapping,
    markets: Vec<MarketConfig>,
    hip3_dexes: Vec<String>,
    changes_tx: ChangesTx,
}

impl HyperLiquidPublicReader {
    pub fn new(
        venue: Venue,
        changes_tx: ChangesTx,
        markets: Vec<MarketConfig>,
        hip3_dexes: Vec<String>,
        mapping: Mapping,
    ) -> Self {
        Self {
            venue,
            client: HttpClient::default(),
            markets,
            hip3_dexes,
            mapping,
            changes_tx,
        }
    }

    pub(crate) async fn run_on_reconnect(self, mut reconnect: Receiver<()>) -> Result<()> {
        loop {
            match reconnect.recv().await {
                Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    let _ = self.fetch_book().await;
                    let _ = self.fetch_funding().await;
                    let _ = self.fetch_open_interest().await;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
        Ok(())
    }


    pub(crate) async fn fetch_open_interest(&self) -> Result<()> {
        let perp_symbols: HashSet<Symbol> = self
            .markets
            .iter()
            .filter(|m| m.market_type == MarketType::Perp)
            .map(|m| m.symbol.clone())
            .collect();

        if perp_symbols.is_empty() {
            return Ok(());
        }

        let mut actions = Vec::new();

        let mut dexes: Vec<Option<&str>> = vec![None];
        dexes.extend(self.hip3_dexes.iter().map(|d| Some(d.as_str())));

        for dex in dexes {
            match self.client.perp_meta_and_asset_ctxs(dex).await {
                Ok(meta_and_ctxs) => {
                    let (meta, ctxs) = (meta_and_ctxs.0, meta_and_ctxs.1);
                    for (entry, ctx) in meta.universe.iter().zip(ctxs.iter()) {
                        if !perp_symbols.contains(&entry.name) {
                            continue;
                        }
                        let Ok(mapped) = self.mapping.map_symbol(&self.venue, &entry.name) else {
                            continue;
                        };
                        let key = format!("{}-open_interest-{}", self.venue, mapped)
                            .as_str()
                            .into();
                        actions.push(Action::SetIndicator(key, ctx.open_interest));
                    }
                }
                Err(err) => {
                    error!(?dex, "couldn't fetch open interest: {err:?}");
                }
            }
        }

        send_changes(&self.changes_tx, actions);

        Ok(())
    }
}

#[async_trait]
impl PublicExchangeReader for HyperLiquidPublicReader {
    async fn fetch_market_specs(&self) -> Result<()> {
        let mut actions = Vec::new();


        match self.client.all_perp_market_specs().await {
            Ok(specs) => {
                for (symbol, mut spec) in specs {
                    let venue_instrument = rengine_types::Instrument::new(symbol.as_str());
                    if let Ok(details) = self.mapping.map_instrument(&self.venue, &venue_instrument)
                    {
                        let mapped_symbol = details.key();
                        let key = VenueBookKey {
                            venue: self.venue.clone(),
                            instrument: mapped_symbol.clone(),
                        };
                        spec.symbol = rengine_types::Symbol::new(mapped_symbol.as_str());
                        actions.push(Action::SetMarketSpec(key, spec));
                    }
                }
            }
            Err(err) => error!("couldn't fetch perp market specs {err:?}"),
        }


        for dex in &self.hip3_dexes {
            match self.client.hip3_market_specs(dex).await {
                Ok(specs) => {
                    for (symbol, mut spec) in specs {
                        let venue_instrument = rengine_types::Instrument::new(symbol.as_str());
                        if let Ok(details) =
                            self.mapping.map_instrument(&self.venue, &venue_instrument)
                        {
                            let mapped_symbol = details.key();
                            let key = VenueBookKey {
                                venue: self.venue.clone(),
                                instrument: mapped_symbol.clone(),
                            };
                            spec.symbol = rengine_types::Symbol::new(mapped_symbol.as_str());
                            actions.push(Action::SetMarketSpec(key, spec));
                        }
                    }
                }
                Err(err) => error!(%dex, "couldn't fetch hip3 market specs {err:?}"),
            }
        }


        match self.client.all_spot_market_specs().await {
            Ok(specs) => {
                for (symbol, mut spec) in specs {
                    let venue_instrument = rengine_types::Instrument::new(symbol.as_str());
                    if let Ok(details) = self.mapping.map_instrument(&self.venue, &venue_instrument)
                    {
                        let mapped_symbol = details.key();
                        let key = VenueBookKey {
                            venue: self.venue.clone(),
                            instrument: mapped_symbol.clone(),
                        };
                        spec.symbol = rengine_types::Symbol::new(mapped_symbol.as_str());
                        actions.push(Action::SetMarketSpec(key, spec));
                    }
                }
            }
            Err(err) => error!("couldn't fetch spot market specs {err:?}"),
        }

        send_changes(&self.changes_tx, actions);

        Ok(())
    }

    async fn fetch_book(&self) -> Result<()> {
        let futures: Vec<_> = self
            .markets
            .iter()
            .map(|market| self.client.l2_snapshot(&market.symbol))
            .collect();

        let actions: Vec<_> = join_all(futures)
            .await
            .into_iter()
            .zip(&self.markets)
            .filter_map(|(result, market)| match result {
                Ok(snapshot) => {
                    let bids = snapshot.levels.bids;
                    let top_bid = bids.first().map(|o| Level {
                        size: o.sz,
                        price: o.px,
                    })?;

                    let asks = snapshot.levels.asks;
                    let top_ask = asks.first().map(|o| Level {
                        size: o.sz,
                        price: o.px,
                    })?;

                    let key = VenueBookKey {
                        venue: self.venue.clone(),
                        instrument: rengine_types::Instrument::new(market.symbol.as_str()),
                    };

                    let top_book_update = TopBookUpdate { top_bid, top_ask };

                    Some(Action::SetTopBook(key, top_book_update))
                }
                Err(err) => {
                    error!("couldn't fetch book {err:?}");
                    None
                }
            })
            .collect();

        send_changes(&self.changes_tx, actions);

        Ok(())
    }

    async fn fetch_market_metadata(&self) -> Result<Vec<MarketMetadataDb>> {
        use rust_decimal::Decimal;
        let now = Utc::now();
        let mut out: Vec<MarketMetadataDb> = Vec::new();


        let mut dexes: Vec<Option<&str>> = vec![None];
        dexes.extend(self.hip3_dexes.iter().map(|d| Some(d.as_str())));
        for dex in dexes {
            match self.client.perp_meta_and_asset_ctxs(dex).await {
                Ok(meta_and_ctxs) => {
                    let (meta, ctxs) = (meta_and_ctxs.0, meta_and_ctxs.1);
                    for (entry, ctx) in meta.universe.iter().zip(ctxs.iter()) {
                        let base_volume =
                            (ctx.mark_px > Decimal::ZERO).then(|| ctx.day_ntl_vlm / ctx.mark_px);
                        let change_pct = pct_change(ctx.prev_day_px, ctx.mark_px);


                        let open_interest_usd =
                            (ctx.mark_px > Decimal::ZERO).then(|| ctx.open_interest * ctx.mark_px);
                        let extra = serde_json::json!({
                            "mark_px": ctx.mark_px,
                            "oracle_px": ctx.oracle_px,
                            "mid_px": ctx.mid_px,
                            "prev_day_px": ctx.prev_day_px,
                            "funding": ctx.funding,
                            "premium": ctx.premium,
                            "impact_pxs": ctx.impact_pxs,
                            "change_24h_pct": change_pct,
                            "open_interest_base": ctx.open_interest,
                        });
                        out.push(MarketMetadataDb {
                            venue: self.venue.clone(),
                            instrument: entry.name.as_str().into(),
                            market_type: MarketType::Perp,
                            base_volume_24h: base_volume,
                            quote_volume_24h: Some(ctx.day_ntl_vlm),
                            open_interest: open_interest_usd,
                            expiry: None,
                            resolution_source: None,
                            extra_json: extra.to_string(),
                            updated_at: now,
                        });
                    }
                }
                Err(err) => {
                    error!(?dex, "couldn't fetch perp asset ctxs: {err:?}");
                }
            }
        }


        match self.client.spot_meta_and_asset_ctxs().await {
            Ok(meta_and_ctxs) => {
                let (meta, ctxs) = (meta_and_ctxs.0, meta_and_ctxs.1);
                for (entry, ctx) in meta.universe.iter().zip(ctxs.iter()) {
                    let base_volume =
                        (ctx.mark_px > Decimal::ZERO).then(|| ctx.day_ntl_vlm / ctx.mark_px);
                    let market_cap = (ctx.circulating_supply > Decimal::ZERO
                        && ctx.mark_px > Decimal::ZERO)
                        .then(|| ctx.circulating_supply * ctx.mark_px);
                    let change_pct = pct_change(ctx.prev_day_px, ctx.mark_px);


                    let extra = serde_json::json!({
                        "mark_px": ctx.mark_px,
                        "mid_px": ctx.mid_px,
                        "prev_day_px": ctx.prev_day_px,
                        "circulating_supply": ctx.circulating_supply,
                        "market_cap": market_cap,
                        "change_24h_pct": change_pct,
                    });
                    out.push(MarketMetadataDb {
                        venue: self.venue.clone(),
                        instrument: entry.name.as_str().into(),
                        market_type: MarketType::Spot,
                        base_volume_24h: base_volume,
                        quote_volume_24h: Some(ctx.day_ntl_vlm),
                        open_interest: None,
                        expiry: None,
                        resolution_source: None,
                        extra_json: extra.to_string(),
                        updated_at: now,
                    });
                }
            }
            Err(err) => {
                error!("couldn't fetch spot asset ctxs: {err:?}");
            }
        }

        Ok(out)
    }

    async fn fetch_funding(&self) -> Result<()> {
        let markets = self
            .markets
            .iter()
            .filter(|market| market.market_type == MarketType::Perp);

        let futures: Vec<_> = markets
            .clone()
            .map(|market| self.client.funding_rate(&market.symbol))
            .collect();

        let actions: Vec<_> = join_all(futures)
            .await
            .into_iter()
            .zip(markets)
            .filter_map(|(result, market)| match result {
                Ok(funding) => {
                    let symbol = self.mapping.map_symbol(&self.venue, &market.symbol).ok()?;
                    let key = format!("{}-funding-{}", self.venue, symbol).as_str().into();

                    Some(Action::SetIndicator(key, funding.funding_rate))
                }
                Err(err) => {
                    error!("couldn't fetch funding {err:?}");
                    None
                }
            })
            .collect();

        send_changes(&self.changes_tx, actions);


        let _ = self.fetch_open_interest().await;

        Ok(())
    }
}


fn pct_change(
    prev: rust_decimal::Decimal,
    mark: rust_decimal::Decimal,
) -> Option<rust_decimal::Decimal> {
    if prev <= rust_decimal::Decimal::ZERO {
        return None;
    }
    Some(((mark - prev) / prev) * rust_decimal::Decimal::ONE_HUNDRED)
}
