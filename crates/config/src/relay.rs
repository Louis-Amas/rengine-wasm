//! `[relay]` configuration: Kafka or PostgreSQL orders plus the chains, wallets
//! and assets to track. Addresses are kept as text here and validated per VM
//! by the `relay` crate at startup (`relay::config::ResolvedRelayConfig`).

use rengine_types::relay::VmKind;
use rengine_utils::duration_serde;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, time::Duration};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RelayConfig {
    /// Track balances and order-referenced transactions without wallet auditing.
    #[serde(default)]
    pub tracking_only: bool,
    /// Local recovery compaction. Default keeps 24 hours and at least 256 blocks.
    #[serde(default)]
    pub compaction: RelayCompactionConfig,
    #[serde(default)]
    pub kafka: Option<RelayKafkaConfig>,
    /// Alternative order source, using the connection in `[relay.metadata]`.
    #[serde(default)]
    pub postgres: Option<RelayPostgresConfig>,
    /// Read token metadata from PostgreSQL once per engine startup.
    pub metadata: RelayMetadataConfig,
    /// Optional in-memory inventory targets, polled using the metadata connection.
    #[serde(default)]
    pub targets: Option<RelayTargetPollingConfig>,
    /// Also load `swap_currencies` (in addition to `currencies`) into the
    /// asset registry. Conflicting decimals across the two make the asset
    /// unsupported rather than picking one.
    #[serde(default = "default_true")]
    pub load_swap_currencies: bool,
    /// Poll cadence for Solana balance checkpoints (EVM checkpoints ride the
    /// multicall block cadence, see `every_x_block`).
    #[serde(default = "default_balance_poll", with = "duration_serde")]
    pub balance_poll_interval: Duration,
    /// Poll cadence for order-independent activity discovery (wallet
    /// signature history, transfer-log scans).
    #[serde(default = "default_activity_poll", with = "duration_serde")]
    pub activity_poll_interval: Duration,
    /// Maximum chain activity page size.
    #[serde(default = "default_page_size")]
    pub activity_page_size: usize,
    /// Chains to track. For EVM the key **must** equal the venue of an
    /// `[evm_readers.<venue>]` entry — the tracker reuses that reader's RPC
    /// provider and block feed. For Solana the key is free-form.
    #[serde(default)]
    pub chains: HashMap<String, RelayChainConfig>,
}

/// Solver database connection. Metadata is read once; PostgreSQL order mode
/// also uses this connection configuration for its read-only polls.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RelayMetadataConfig {
    #[serde(deserialize_with = "rengine_utils::env_string::deserialize")]
    pub database_url: String,
    #[serde(default)]
    pub aws_profile: Option<String>,
    #[serde(default)]
    pub aws_region: Option<String>,
    #[serde(default)]
    pub root_certificate: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RelayPostgresConfig {
    /// Bound the complete paginated snapshot, independently of the per-statement timeout.
    #[serde(default = "default_snapshot_timeout", with = "duration_serde")]
    pub snapshot_timeout: Duration,
    #[serde(default = "default_order_poll", with = "duration_serde")]
    pub poll_interval: Duration,
    /// First startup includes orders created this far back. The lower bound
    /// is persisted and reused on restart, not advanced after each poll.
    #[serde(default = "default_order_lookback", with = "duration_serde")]
    pub initial_lookback: Duration,
    #[serde(default = "default_page_size")]
    pub page_size: usize,
    /// Bound each incremental batch and its in-memory comparison cache.
    #[serde(default = "default_max_orders")]
    pub max_orders: usize,
}

fn default_snapshot_timeout() -> Duration {
    Duration::from_secs(25)
}

fn default_order_poll() -> Duration {
    Duration::from_secs(5)
}
fn default_order_lookback() -> Duration {
    Duration::from_secs(600)
}
fn default_max_orders() -> usize {
    10_000
}

/// Runtime target polling uses the existing Solver database and never persists snapshots.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RelayTargetPollingConfig {
    #[serde(default = "default_targets_poll", with = "duration_serde")]
    pub poll_interval: Duration,
    #[serde(default = "default_targets_ttl", with = "duration_serde")]
    pub ttl: Duration,
    #[serde(default)]
    pub canonical_decimals: std::collections::BTreeMap<String, u8>,
}

/// Read-only target lookup. This does not read orders or write to production.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RelayTargetsConfig {
    #[serde(deserialize_with = "rengine_utils::env_string::deserialize")]
    pub database_url: String,
    /// Generate a fresh RDS token for each poll instead of embedding a password.
    #[serde(default)]
    pub aws_profile: Option<String>,
    #[serde(default)]
    pub aws_region: Option<String>,
    #[serde(default)]
    pub root_certificate: Option<String>,
    #[serde(default = "default_targets_poll", with = "duration_serde")]
    pub poll_interval: Duration,
    #[serde(default = "default_targets_ttl", with = "duration_serde")]
    pub ttl: Duration,
    /// Use liquidity_positions / liquidity_chain_balances rather than legacy
    /// chains.balanceConfiguration. Requires the separate liquidity database.
    #[serde(default)]
    pub liquidity_database: bool,
    /// Explicit canonical precision for currencies whose DB rows disagree.
    #[serde(default)]
    pub canonical_decimals: std::collections::BTreeMap<String, u8>,
}

fn default_targets_poll() -> Duration {
    Duration::from_secs(30)
}
fn default_targets_ttl() -> Duration {
    Duration::from_secs(90)
}

/// Debezium JSON topics. Each engine consumes every partition independently;
/// its local recovery store is the authoritative offset checkpoint.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RelayKafkaConfig {
    #[serde(deserialize_with = "rengine_utils::env_string::deserialize")]
    pub brokers: String,
    pub topic_prefix: String,
    pub group_id: String,
    #[serde(default = "default_kafka_timeout", with = "duration_serde")]
    pub startup_timeout: Duration,
    /// librdkafka security/transport properties (SASL, TLS, etc.).
    /// Reserved offset/assignment settings cannot be overridden.
    #[serde(default)]
    pub properties: std::collections::BTreeMap<String, String>,
}

fn default_kafka_timeout() -> Duration {
    Duration::from_secs(60)
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RelayChainConfig {
    /// EVM chains without Multicall3 can read balances directly at a pinned block.
    #[serde(default)]
    pub rpc_balance_poll: bool,
    /// Relay chain id (`currencies.chain_id`). Solana is `792703809`.
    pub chain_id: u64,
    pub vm: VmKind,
    /// Expected chain block/slot interval. Balances expire after three intervals.
    /// Required explicitly; chain IDs alone do not define a stable cadence.
    #[serde(with = "duration_serde")]
    pub block_time: Duration,
    /// JSON-RPC endpoint. Required for `svm`; ignored for `evm` (the venue's
    /// `[evm_readers.<venue>].http_url` is used).
    #[serde(
        default,
        deserialize_with = "rengine_utils::env_string::option::deserialize"
    )]
    pub rpc_url: Option<String>,
    /// Display symbol for the native asset when Relay metadata lacks a
    /// native row.
    #[serde(default)]
    pub native_symbol: Option<String>,
    /// Native-asset decimals. Optional: Relay `currencies` normally carries
    /// a native-sentinel row; when both exist they must agree. If neither is
    /// available the native asset is reported unsupported — never assumed.
    #[serde(default)]
    pub native_decimals: Option<u8>,
    /// Wallets whose holdings and activity are tracked on this chain.
    #[serde(default)]
    pub wallets: Vec<String>,
    /// Token contracts / mints to checkpoint for every wallet. Movements in
    /// other tokens are still recorded when observed, but only these get
    /// balance checkpoints and reconciliation.
    #[serde(default)]
    pub tokens: Vec<String>,
    /// EVM: balance checkpoint every N blocks via the pinned multicall.
    #[serde(default = "default_every_x_block")]
    pub every_x_block: u64,
    /// EVM: how to read internal native transfers.
    #[serde(default)]
    pub trace_internal_transfers: TraceMode,
    /// Blocks (EVM) or slots (Solana) after which an execution is treated
    /// as final.
    #[serde(default = "default_finality")]
    pub finality_confirmations: u64,
    /// Solana commitment for balance and transaction reads.
    #[serde(default = "default_commitment")]
    pub commitment: String,
    /// Solana: also scan token-account histories (not only the owner's) so
    /// movements on closed / historical token accounts are recovered.
    #[serde(default = "default_true")]
    pub scan_token_accounts: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TraceMode {
    /// Try `debug_traceTransaction` (callTracer); record a coverage gap if
    /// the endpoint refuses.
    #[default]
    Auto,
    /// Never trace; tracing is intentionally outside scope, not an RPC error.
    Off,
    DebugTrace,
    TraceFilter,
}

const fn default_true() -> bool {
    true
}

const fn default_balance_poll() -> Duration {
    Duration::from_secs(1)
}

const fn default_activity_poll() -> Duration {
    Duration::from_secs(60)
}

const fn default_page_size() -> usize {
    500
}

const fn default_every_x_block() -> u64 {
    1
}

const fn default_finality() -> u64 {
    32
}

fn default_commitment() -> String {
    "finalized".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_example_section() {
        let toml_str = r#"
kafka = { brokers = "localhost:9092", topic_prefix = "solver.public", group_id = "rengine" }
metadata = { database_url = "postgresql://localhost/solver" }

[chains.arbitrum]
chain_id = 42161
vm = "evm"
block_time = "1s"
wallets = ["0x95Dd8DB1c0C066eBA8C37Cd1c6b4c895500b20F2"]
tokens = ["0xaf88d065e77c8cC2239327C5EDb3A432268e5831"]
every_x_block = 1

[chains.solana]
chain_id = 792703809
vm = "svm"
block_time = "1s"
rpc_url = "https://api.mainnet-beta.solana.com"
native_symbol = "SOL"
native_decimals = 9
wallets = ["DRpbCBMxVnDK7maPM5tGv6MvB3v1sRMC86PZ8okm21hy"]
"#;
        let cfg: RelayConfig = toml::from_str(toml_str).unwrap();
        assert!(cfg.load_swap_currencies);
        assert!(cfg.compaction.enabled);
        assert_eq!(cfg.compaction.interval, Duration::from_secs(60));
        assert_eq!(cfg.compaction.retain_for, Duration::from_secs(86400));
        assert_eq!(cfg.compaction.retain_blocks, 256);
        assert_eq!(cfg.kafka.as_ref().unwrap().topic_prefix, "solver.public");
        let arb = &cfg.chains["arbitrum"];
        assert_eq!(arb.vm, VmKind::Evm);
        assert_eq!(arb.every_x_block, 1);
        assert_eq!(arb.trace_internal_transfers, TraceMode::Auto);
        assert!(arb.native_decimals.is_none(), "no default decimals");
        let sol = &cfg.chains["solana"];
        assert_eq!(sol.vm, VmKind::Svm);
        assert_eq!(sol.native_decimals, Some(9));
        assert_eq!(sol.commitment, "finalized");
    }
    #[test]
    fn compaction_settings_round_trip() {
        let cfg: RelayCompactionConfig = toml::from_str(
            "enabled = false\ninterval = '2m'\nretain_for = '48h'\nretain_blocks = 1024",
        )
        .unwrap();
        assert!(!cfg.enabled);
        assert_eq!(cfg.interval, Duration::from_secs(120));
        assert_eq!(cfg.retain_for, Duration::from_secs(172800));
        assert_eq!(cfg.retain_blocks, 1024);
        let parsed: RelayCompactionConfig =
            toml::from_str(&toml::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(parsed.retain_for, cfg.retain_for);
    }

    #[test]
    fn rejects_removed_sources_and_requires_metadata() {
        let base = r#"
metadata = { database_url = "postgresql://localhost/solver" }
kafka = { brokers = "localhost:9092", topic_prefix = "solver-mainnets.public", group_id = "observer" }
"#;
        assert!(toml::from_str::<RelayConfig>(base).is_ok());
        for obsolete in [
            "internal_accounts = []",
            "targets = { database_url = 'postgresql://localhost/solver' }",
        ] {
            assert!(toml::from_str::<RelayConfig>(&format!("{base}\n{obsolete}")).is_err());
        }
        let old_kafka = base.replace(
            "group_id = \"observer\"",
            "group_id = \"observer\", liquidity_operations_topic = \"solver-liquidity-operations\"",
        );
        assert!(toml::from_str::<RelayConfig>(&old_kafka).is_err());
        assert!(toml::from_str::<RelayConfig>("kafka = { brokers = 'localhost:9092', topic_prefix = 'solver.public', group_id = 'observer' }").is_err());
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct RelayCompactionConfig {
    pub enabled: bool,
    #[serde(with = "duration_serde")]
    pub interval: Duration,
    #[serde(with = "duration_serde")]
    pub retain_for: Duration,
    pub retain_blocks: u64,
}
impl Default for RelayCompactionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval: Duration::from_secs(60),
            retain_for: Duration::from_secs(86400),
            retain_blocks: 256,
        }
    }
}
