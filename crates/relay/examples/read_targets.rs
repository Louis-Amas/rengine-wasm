//! Read one target snapshot without starting Kafka or the engine.
//! cargo run -p relay --example read_targets -- /path/to/targets.toml 1 10
use anyhow::{Context, Result};

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let path = args
        .next()
        .context("usage: read_targets targets.toml chain_id ...")?;
    let config = toml::from_str(&std::fs::read_to_string(path)?)?;
    let chains = args
        .map(|s| s.parse())
        .collect::<std::result::Result<Vec<i64>, _>>()?;
    anyhow::ensure!(!chains.is_empty(), "at least one chain id required");
    let snapshot = relay::targets::read_snapshot(&config, &chains).await?;
    println!("{}", serde_json::to_string_pretty(&snapshot)?);
    Ok(())
}
