//! Validation of `[relay]` config into typed identities.

use anyhow::{anyhow, bail, Context, Result};
use rengine_config::{RelayChainConfig, RelayConfig, TraceMode};
use rengine_types::relay::{Address, AssetId, ChainId, VmKind, WalletAddress};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

#[derive(Clone, Debug)]
pub struct ResolvedChain {
    pub rpc_balance_poll: bool,
    /// rengine venue name (`[evm_readers.<venue>]` for EVM).
    pub venue: String,
    pub chain_id: ChainId,
    pub vm: VmKind,
    pub block_time: Duration,
    pub rpc_url: Option<String>,
    pub native_symbol: Option<String>,
    pub native_decimals: Option<u8>,
    pub wallets: BTreeSet<WalletAddress>,
    pub tokens: BTreeSet<AssetId>,
    pub every_x_block: u64,
    pub trace_mode: TraceMode,
    pub finality_confirmations: u64,
    pub commitment: String,
    pub scan_token_accounts: bool,
}

impl ResolvedChain {
    /// Native asset plus configured tokens.
    pub fn checkpoint_assets(&self) -> BTreeSet<AssetId> {
        let mut assets = self.tokens.clone();
        assets.insert(AssetId::native(self.chain_id));
        assets
    }
}

#[derive(Clone, Debug)]
pub struct ResolvedRelayConfig {
    pub tracking_only: bool,
    pub kafka: Option<rengine_config::RelayKafkaConfig>,
    pub postgres: Option<rengine_config::RelayPostgresConfig>,
    pub metadata: rengine_config::RelayMetadataConfig,
    pub targets: Option<rengine_config::RelayTargetsConfig>,
    pub load_swap_currencies: bool,
    pub balance_poll_interval: Duration,
    pub activity_poll_interval: Duration,
    pub activity_page_size: usize,
    pub chains: BTreeMap<ChainId, ResolvedChain>,
}

impl ResolvedRelayConfig {
    pub fn resolve(config: &RelayConfig) -> Result<Self> {
        anyhow::ensure!(
            config.compaction.interval >= Duration::from_secs(1),
            "compaction interval must be at least one second"
        );
        anyhow::ensure!(
            config.compaction.retain_for >= Duration::from_secs(3600),
            "compaction must retain at least one hour"
        );
        anyhow::ensure!(
            config.compaction.retain_blocks >= 256,
            "compaction must retain at least 256 blocks"
        );
        anyhow::ensure!(
            !config.metadata.database_url.trim().is_empty(),
            "metadata database URL is required"
        );
        anyhow::ensure!(
            config.metadata.aws_profile.is_some() == config.metadata.aws_region.is_some(),
            "RDS auth requires both aws_profile and aws_region"
        );
        anyhow::ensure!(
            config.kafka.is_some() != config.postgres.is_some(),
            "configure exactly one of [relay.kafka] or [relay.postgres]"
        );
        if let Some(kafka) = &config.kafka {
            anyhow::ensure!(
                !kafka.brokers.trim().is_empty()
                    && !kafka.topic_prefix.trim().is_empty()
                    && !kafka.group_id.trim().is_empty(),
                "[relay.kafka] requires brokers, topic_prefix and group_id"
            );
            anyhow::ensure!(
                !kafka.startup_timeout.is_zero(),
                "Relay startup_timeout must be positive"
            );
        }
        if let Some(pg) = &config.postgres {
            anyhow::ensure!(
                (Duration::from_secs(1)..=Duration::from_secs(300)).contains(&pg.snapshot_timeout),
                "PostgreSQL snapshot_timeout must be between 1s and 300s"
            );
            anyhow::ensure!((Duration::from_secs(1)..=Duration::from_secs(10)).contains(&pg.poll_interval),
                "PostgreSQL poll_interval must be between 1s and 10s (source health expires after 15s)");
            anyhow::ensure!(
                !pg.initial_lookback.is_zero()
                    && pg.initial_lookback <= Duration::from_secs(86400 * 7),
                "PostgreSQL initial_lookback must be positive and at most 7 days"
            );
            anyhow::ensure!(
                (1..=5000).contains(&pg.page_size) && (2..=100_000).contains(&pg.max_orders),
                "PostgreSQL page_size must be 1..5000 and max_orders 2..100000"
            );
        }
        if config.activity_page_size == 0 {
            bail!("Relay activity_page_size must be positive");
        }
        if let Some(targets) = &config.targets {
            anyhow::ensure!(
                targets.poll_interval >= Duration::from_secs(5)
                    && targets.ttl > targets.poll_interval,
                "targets require poll_interval >= 5s and ttl > poll_interval"
            );
            anyhow::ensure!(
                targets
                    .canonical_decimals
                    .values()
                    .all(|decimals| *decimals <= 28),
                "target canonical decimals must be at most 28"
            );
        }
        let mut chains = BTreeMap::new();
        for (venue, chain) in &config.chains {
            let resolved =
                resolve_chain(venue, chain).with_context(|| format!("[relay.chains.{venue}]"))?;
            if chains.insert(resolved.chain_id, resolved).is_some() {
                bail!("[relay.chains] chain id {} declared twice", chain.chain_id);
            }
        }

        if config.tracking_only {
            for chain in chains.values_mut() {
                chain.trace_mode = rengine_config::TraceMode::Off;
            }
        }
        if chains.is_empty() {
            bail!("[relay.chains] must configure at least one required chain");
        }
        for chain in chains.values().filter(|chain| chain.vm == VmKind::Svm) {
            if config.balance_poll_interval.max(Duration::from_millis(50)) >= chain.block_time * 3 {
                bail!("Solana balance poll interval must be shorter than three block times");
            }
        }
        Ok(Self {
            kafka: config.kafka.clone(),
            postgres: config.postgres.clone(),
            metadata: config.metadata.clone(),
            targets: config
                .targets
                .as_ref()
                .map(|targets| rengine_config::RelayTargetsConfig {
                    database_url: config.metadata.database_url.clone(),
                    aws_profile: config.metadata.aws_profile.clone(),
                    aws_region: config.metadata.aws_region.clone(),
                    root_certificate: config.metadata.root_certificate.clone(),
                    poll_interval: targets.poll_interval,
                    ttl: targets.ttl,
                    canonical_decimals: targets.canonical_decimals.clone(),
                    liquidity_database: false,
                }),
            tracking_only: config.tracking_only,
            load_swap_currencies: config.load_swap_currencies,
            balance_poll_interval: config.balance_poll_interval,
            activity_poll_interval: config.activity_poll_interval,
            activity_page_size: config.activity_page_size,
            chains,
        })
    }

    pub fn chain_vms(&self) -> BTreeMap<ChainId, VmKind> {
        self.chains.iter().map(|(id, c)| (*id, c.vm)).collect()
    }

    pub fn chain_ids(&self) -> Vec<i64> {
        self.chains
            .keys()
            .filter_map(|id| i64::try_from(*id).ok())
            .collect()
    }
}

fn resolve_chain(venue: &str, chain: &RelayChainConfig) -> Result<ResolvedChain> {
    if chain.vm == VmKind::Svm && chain.rpc_url.as_deref().is_none_or(str::is_empty) {
        bail!("svm chains need `rpc_url`");
    }
    if chain.block_time.as_millis() == 0 || chain.block_time.as_millis() > (i64::MAX / 3) as u128 {
        bail!(
            "`block_time` must be positive, at least 1ms, and representable as a three-block TTL"
        );
    }
    if chain.every_x_block == 0 || chain.every_x_block >= 3 {
        bail!("`every_x_block` must be 1 or 2 to stay below the three-block TTL");
    }
    let wallets = chain
        .wallets
        .iter()
        .map(|text| Address::parse(chain.vm, text).map_err(|e| anyhow!("wallet `{text}`: {e}")))
        .collect::<Result<BTreeSet<_>>>()?;
    if wallets.is_empty() {
        bail!("required Relay chain must have at least one wallet");
    }
    let tokens = chain
        .tokens
        .iter()
        .map(|text| {
            Address::parse(chain.vm, text)
                .map(|address| AssetId::token(chain.chain_id, address))
                .map_err(|e| anyhow!("token `{text}`: {e}"))
        })
        .collect::<Result<BTreeSet<_>>>()?;
    if tokens
        .iter()
        .any(|t| t.asset.token().is_some_and(Address::is_zero))
    {
        bail!("use the native asset implicitly; do not list the zero address as a token");
    }
    Ok(ResolvedChain {
        rpc_balance_poll: chain.rpc_balance_poll,
        venue: venue.to_string(),
        chain_id: chain.chain_id,
        vm: chain.vm,
        block_time: chain.block_time,
        rpc_url: chain.rpc_url.clone(),
        native_symbol: chain.native_symbol.clone(),
        native_decimals: chain.native_decimals,
        wallets,
        tokens,
        every_x_block: chain.every_x_block,
        trace_mode: chain.trace_internal_transfers,
        finality_confirmations: chain.finality_confirmations,
        commitment: chain.commitment.clone(),
        scan_token_accounts: chain.scan_token_accounts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> RelayConfig {
        toml::from_str(
            r#"
kafka = { brokers = "localhost:9092", topic_prefix = "solver.public", group_id = "rengine" }
metadata = { database_url = "postgresql://localhost/solver" }

[chains.arbitrum]
chain_id = 42161
vm = "evm"
block_time = "1s"
wallets = ["0x95Dd8DB1c0C066eBA8C37Cd1c6b4c895500b20F2"]
tokens = ["0xaf88d065e77c8cC2239327C5EDb3A432268e5831"]

[chains.solana]
chain_id = 792703809
vm = "svm"
block_time = "1s"
rpc_url = "https://rpc"
wallets = ["DRpbCBMxVnDK7maPM5tGv6MvB3v1sRMC86PZ8okm21hy"]
tokens = ["EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v"]
"#,
        )
        .unwrap()
    }

    #[test]
    fn snapshot_deadline_is_configurable_and_bounded() {
        let mut cfg = base();
        cfg.kafka = None;
        cfg.postgres = Some(toml::from_str("").unwrap());
        assert_eq!(
            cfg.postgres.as_ref().unwrap().snapshot_timeout,
            Duration::from_secs(25)
        );
        for seconds in [0, 301] {
            cfg.postgres.as_mut().unwrap().snapshot_timeout = Duration::from_secs(seconds);
            assert!(ResolvedRelayConfig::resolve(&cfg).is_err());
        }
        cfg.postgres.as_mut().unwrap().snapshot_timeout = Duration::from_secs(180);
        assert!(ResolvedRelayConfig::resolve(&cfg).is_ok());
    }

    #[test]
    fn tracking_mode_overrides_trace_configuration() {
        let mut cfg = base();
        cfg.tracking_only = true;
        for chain in cfg.chains.values_mut() {
            chain.trace_internal_transfers = TraceMode::Auto;
        }
        let resolved = ResolvedRelayConfig::resolve(&cfg).unwrap();
        assert!(resolved.tracking_only);
        assert!(resolved
            .chains
            .values()
            .all(|chain| chain.trace_mode == TraceMode::Off));
    }

    #[test]
    fn resolves_addresses_per_vm() {
        let resolved = ResolvedRelayConfig::resolve(&base()).unwrap();
        let arb = &resolved.chains[&42161];
        assert_eq!(arb.venue, "arbitrum");
        assert_eq!(
            arb.wallets.iter().next().unwrap().as_str(),
            "0x95dd8db1c0c066eba8c37cd1c6b4c895500b20f2"
        );
        assert_eq!(arb.checkpoint_assets().len(), 2);
        let sol = &resolved.chains[&792703809];
        assert_eq!(
            sol.tokens.iter().next().unwrap().to_string(),
            "792703809:EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v"
        );
        assert_eq!(resolved.chain_ids().len(), 2);
    }

    #[test]
    fn requires_one_order_source_and_bounds_postgres_work() {
        let mut cfg = base();
        let kafka = cfg.kafka.take();
        assert!(ResolvedRelayConfig::resolve(&cfg).is_err());
        cfg.postgres = Some(toml::from_str("").unwrap());
        assert!(ResolvedRelayConfig::resolve(&cfg).is_ok());
        cfg.kafka = kafka;
        assert!(ResolvedRelayConfig::resolve(&cfg).is_err());
        cfg.kafka = None;
        let pg = cfg.postgres.as_mut().unwrap();
        pg.poll_interval = Duration::from_secs(20);
        assert!(ResolvedRelayConfig::resolve(&cfg).is_err());
        cfg.postgres.as_mut().unwrap().poll_interval = Duration::from_secs(5);
        cfg.postgres.as_mut().unwrap().page_size = 0;
        assert!(ResolvedRelayConfig::resolve(&cfg).is_err());
        cfg.postgres.as_mut().unwrap().page_size = 500;
        cfg.postgres.as_mut().unwrap().max_orders = 0;
        assert!(ResolvedRelayConfig::resolve(&cfg).is_err());
    }

    #[test]
    fn rejects_cadence_that_would_always_expire_and_empty_tracking() {
        let mut cfg = base();
        cfg.chains.get_mut("arbitrum").unwrap().every_x_block = 3;
        assert!(ResolvedRelayConfig::resolve(&cfg).is_err());
        let mut cfg = base();
        cfg.chains.get_mut("arbitrum").unwrap().block_time = Duration::ZERO;
        assert!(ResolvedRelayConfig::resolve(&cfg).is_err());
        let mut cfg = base();
        cfg.balance_poll_interval = Duration::from_secs(3);
        assert!(ResolvedRelayConfig::resolve(&cfg).is_err());
        let mut cfg = base();
        cfg.chains.clear();
        assert!(ResolvedRelayConfig::resolve(&cfg).is_err());
    }

    #[test]
    fn rejects_bad_input() {
        let mut cfg = base();
        cfg.chains.get_mut("solana").unwrap().rpc_url = None;
        assert!(ResolvedRelayConfig::resolve(&cfg).is_err());

        let mut cfg = base();
        cfg.chains.get_mut("arbitrum").unwrap().wallets = vec!["0x1234".into()];
        assert!(ResolvedRelayConfig::resolve(&cfg).is_err());

        let mut cfg = base();
        cfg.chains.get_mut("arbitrum").unwrap().tokens =
            vec!["0x0000000000000000000000000000000000000000".into()];
        assert!(ResolvedRelayConfig::resolve(&cfg).is_err());

        let mut cfg = base();
        cfg.chains.get_mut("arbitrum").unwrap().chain_id = 792703809;
        assert!(
            ResolvedRelayConfig::resolve(&cfg).is_err(),
            "duplicate chain id"
        );
    }
}
