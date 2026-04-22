//! Companion to `auto_mapping.rs` — these tests dump what the live
//! exchanges return so reviewers can eyeball discovery output. Always
//! `#[ignore]`d because they hit the network.

use anyhow::Result;
use integration_tests::init_tracing;
use rengine_types::{Symbol, Venue};

#[tokio::test]
#[ignore]
async fn dump_hyperliquid_discovery() -> Result<()> {
    init_tracing();
    let venue: Venue = "hyperliquid".into();
    let (mapping, index) = hyperliquid::discover_mapping(venue.clone(), &[]).await?;

    let instruments = mapping.instrument_mapping().get(&venue).unwrap();
    let tokens = mapping.token_mapping().get(&venue).unwrap();

    let mut perp: Vec<_> = instruments
        .iter()
        .filter(|(_, d)| d.market_type == rengine_types::MarketType::Perp)
        .collect();
    perp.sort_by_key(|(k, _)| k.as_str().to_string());

    let mut spot: Vec<_> = instruments
        .iter()
        .filter(|(_, d)| d.market_type == rengine_types::MarketType::Spot)
        .collect();
    spot.sort_by_key(|(k, _)| k.as_str().to_string());

    println!("=== Hyperliquid discover_mapping summary ===");
    println!("total instruments: {}", instruments.len());
    println!("  perps: {}", perp.len());
    println!("  spots: {}", spot.len());
    println!("token aliases: {}", tokens.len());

    println!("\n--- First 15 perps ---");
    for (native, details) in perp.iter().take(15) {
        println!(
            "  {:<10} -> base={:<8} quote={:<8} id={}",
            native.as_str(),
            details.base.as_str(),
            details.quote.as_str(),
            index.resolve(native).unwrap()
        );
    }

    println!("\n--- First 15 spot pairs ---");
    for (native, details) in spot.iter().take(15) {
        let id = index.resolve(native).ok();
        println!(
            "  {:<20} -> base={:<10} quote={:<8} id={:?}",
            native.as_str(),
            details.base.as_str(),
            details.quote.as_str(),
            id
        );
    }

    println!("\n--- Spot pairs containing 'eth' ---");
    for (native, details) in spot.iter() {
        if details.base.as_str().contains("eth") || details.quote.as_str().contains("eth") {
            println!(
                "  {:<20} -> base={:<10} quote={:<8} id={:?}",
                native.as_str(),
                details.base.as_str(),
                details.quote.as_str(),
                index.resolve(native).ok()
            );
        }
    }

    println!("\n--- Token alias examples ---");
    for upper in ["BTC", "ETH", "USDC", "PURR", "SOL"] {
        if let Some(v) = tokens.get(&Symbol::from(upper)) {
            println!("  {:<6} -> {}", upper, v.as_str());
        }
    }

    println!("\n--- Resolve probes ---");
    for key in [
        "BTC",
        "btc",
        "@0",
        "PURR/USDC",
        "ETH",
        "@107",
        "hype/usdc",
        "HYPE/USDC",
    ] {
        let r = index.resolve(&Symbol::from(key));
        println!("  {:<12} -> {:?}", key, r);
    }

    Ok(())
}
