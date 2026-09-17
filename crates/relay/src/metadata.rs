//! Asset-registry loading: Relay `currencies` (+ `swap_currencies`) rows and
//! configured native assets → immutable [`AssetRegistry`].
//!
//! Rules:
//! * Rows for chains that are not in `config.chains` are skipped (the
//!   [`RelaySource`] contract returns every chain).
//! * `address` bytes are decoded with the configured VM of the chain
//!   ([`AssetRef::from_relay_bytes`]): the all-zero address becomes
//!   [`AssetRef::Native`]; a length that does not match the VM (e.g. a
//!   16-byte hypevm sentinel) is reported in the [`LoadReport`] and ignored.
//! * A configured `native_decimals` becomes a [`MetadataSource::Config`] row
//!   for the chain's native asset, so a disagreement with the DB is detected
//!   by [`AssetRegistry::build`] as a conflict (asset unsupported) instead of
//!   being resolved silently. Nothing here ever assumes decimals.
//! * Negative `decimals` cannot be represented and are reported, not mapped.
//!
//! [`build_registry`] is the pure, unit-tested core; [`load_registry`] adds
//! the I/O and logging.

use crate::{
    config::ResolvedRelayConfig,
    source::{CurrencyRow, RelaySource},
};
use anyhow::{bail, Result};
use rengine_types::relay::{
    AssetId, AssetRef, AssetRegistry, AssetRow, ChainId, MetadataSource, VmKind,
};
use smol_str::SmolStr;
use std::collections::BTreeMap;
use tracing::{info, warn};

/// Symbol used for a config-declared native asset when neither the config
/// nor the DB provides one. Display only; identity is the [`AssetId`].
const NATIVE_FALLBACK_SYMBOL: &str = "native";

/// Everything that happened while turning source rows into registry rows.
/// Counts and rejects are reported explicitly rather than swallowed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoadReport {
    /// Rows returned by the source (all chains).
    pub source_rows: usize,
    /// Rows for chains not present in the configuration.
    pub skipped_unconfigured_chain: usize,
    /// Rows whose `address` bytes do not decode for the chain's VM.
    pub undecodable: Vec<UndecodableRow>,
    /// Rows whose `decimals` are negative.
    pub invalid_decimals: Vec<InvalidDecimals>,
    /// Native rows synthesized from `native_decimals` in the configuration.
    pub config_rows: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UndecodableRow {
    pub chain_id: i64,
    pub vm: VmKind,
    /// Raw address bytes as lowercase hex (for logs; not an identity).
    pub address_hex: String,
    pub source: MetadataSource,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidDecimals {
    pub id: AssetId,
    pub decimals: i16,
    pub source: MetadataSource,
}

/// Load metadata once. Rows for chains not in `config.chains` are skipped.
/// Native sentinel rows (all-zero address) map to `AssetRef::Native`; a
/// configured `native_decimals` becomes a `MetadataSource::Config` row so a
/// disagreement with the DB is detected as a conflict instead of resolved
/// silently.
pub async fn load_registry(
    source: &dyn RelaySource,
    config: &ResolvedRelayConfig,
) -> Result<AssetRegistry> {
    let rows = source.load_currencies(config.load_swap_currencies).await?;
    if rows.is_empty() {
        bail!(
            "Relay `currencies` returned no rows (swap_currencies included: {}); \
             refusing to start with an empty asset registry — wrong database?",
            config.load_swap_currencies
        );
    }
    let (registry, report) = build_registry(&rows, config);
    log_report(&registry, &report);
    Ok(registry)
}

/// Pure core of [`load_registry`]: rows + config → registry + report.
pub fn build_registry(
    rows: &[CurrencyRow],
    config: &ResolvedRelayConfig,
) -> (AssetRegistry, LoadReport) {
    let (asset_rows, report) = asset_rows(rows, config);
    (AssetRegistry::build(asset_rows, config.chain_vms()), report)
}

/// Decode source rows into [`AssetRow`]s for the configured chains and add
/// the configured native rows.
pub fn asset_rows(
    rows: &[CurrencyRow],
    config: &ResolvedRelayConfig,
) -> (Vec<AssetRow>, LoadReport) {
    let mut out = Vec::with_capacity(rows.len() + config.chains.len());
    let mut report = LoadReport {
        source_rows: rows.len(),
        ..LoadReport::default()
    };
    // Display fields of the DB's native rows, used when the config declares
    // `native_decimals` without a `native_symbol`.
    let mut native_display: BTreeMap<ChainId, (MetadataSource, SmolStr, SmolStr)> = BTreeMap::new();

    for row in rows {
        let Some((chain_id, chain)) = ChainId::try_from(row.chain_id)
            .ok()
            .and_then(|id| config.chains.get(&id).map(|chain| (id, chain)))
        else {
            report.skipped_unconfigured_chain += 1;
            continue;
        };
        let asset = match AssetRef::from_relay_bytes(chain.vm, &row.address) {
            Ok(asset) => asset,
            Err(error) => {
                report.undecodable.push(UndecodableRow {
                    chain_id: row.chain_id,
                    vm: chain.vm,
                    address_hex: hex_lower(&row.address),
                    source: row.source,
                    reason: error.to_string(),
                });
                continue;
            }
        };
        let id = AssetId { chain_id, asset };
        let Ok(decimals) = u16::try_from(row.decimals) else {
            report.invalid_decimals.push(InvalidDecimals {
                id,
                decimals: row.decimals,
                source: row.source,
            });
            continue;
        };
        let symbol = SmolStr::new(&row.symbol);
        let name = SmolStr::new(&row.name);
        if id.is_native() {
            let candidate = (row.source, symbol.clone(), name.clone());
            native_display
                .entry(chain_id)
                .and_modify(|current| {
                    if source_rank(row.source) < source_rank(current.0) {
                        *current = candidate.clone();
                    }
                })
                .or_insert(candidate);
        }
        out.push(AssetRow {
            id,
            decimals,
            symbol,
            name,
            source: row.source,
        });
    }

    for (chain_id, chain) in &config.chains {
        let Some(decimals) = chain.native_decimals else {
            continue;
        };
        let (symbol, name) = match (&chain.native_symbol, native_display.get(chain_id)) {
            (Some(symbol), Some((_, _, name))) => (SmolStr::new(symbol), name.clone()),
            (Some(symbol), None) => (SmolStr::new(symbol), SmolStr::new(symbol)),
            (None, Some((_, symbol, name))) => (symbol.clone(), name.clone()),
            (None, None) => (
                SmolStr::new_static(NATIVE_FALLBACK_SYMBOL),
                SmolStr::new_static(NATIVE_FALLBACK_SYMBOL),
            ),
        };
        out.push(AssetRow {
            id: AssetId::native(*chain_id),
            decimals: u16::from(decimals),
            symbol,
            name,
            source: MetadataSource::Config,
        });
        report.config_rows += 1;
    }

    (out, report)
}

fn log_report(registry: &AssetRegistry, report: &LoadReport) {
    for conflict in registry.conflicts() {
        warn!(
            asset = %conflict.id,
            candidates = ?conflict.candidates,
            "conflicting decimals across metadata sources; asset unsupported"
        );
    }
    for (id, decimals) in registry.out_of_range() {
        warn!(asset = %id, decimals, "decimals exceed the supported maximum; asset unsupported");
    }
    for row in &report.undecodable {
        warn!(
            chain_id = row.chain_id,
            vm = %row.vm,
            address = %row.address_hex,
            source = ?row.source,
            reason = %row.reason,
            "cannot decode Relay address for the chain's VM; row ignored"
        );
    }
    for row in &report.invalid_decimals {
        warn!(
            asset = %row.id,
            decimals = row.decimals,
            source = ?row.source,
            "negative decimals; row ignored"
        );
    }
    info!(
        supported = registry.supported_len(),
        conflicts = registry.conflicts().count(),
        out_of_range = registry.out_of_range().count(),
        source_rows = report.source_rows,
        skipped_unconfigured_chain = report.skipped_unconfigured_chain,
        undecodable = report.undecodable.len(),
        invalid_decimals = report.invalid_decimals.len(),
        config_rows = report.config_rows,
        "relay asset registry loaded"
    );
}

/// Lower rank wins for display fields (same order as the registry).
const fn source_rank(source: MetadataSource) -> u8 {
    match source {
        MetadataSource::Config => 0,
        MetadataSource::Currencies => 1,
        MetadataSource::SwapCurrencies => 2,
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2 + 2);
    out.push_str("0x");
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::{
        BalanceEventRow, BalanceRow, ClaimRow, OrderCursor, OrderEntryRow, OrderRow,
    };
    use async_trait::async_trait;
    use chrono::{DateTime, Utc};
    use rengine_config::RelayConfig;
    use rengine_types::relay::{
        Address, AssetStatus, ConversionError, RawUnits, UnsupportedReason, SOLANA_CHAIN_ID,
    };

    const BASE: ChainId = 8453;
    const BASE_USDC: &str = "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913";
    const SOL_USDC: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";

    fn config(toml_text: &str) -> ResolvedRelayConfig {
        let raw: RelayConfig = toml::from_str(toml_text).unwrap();
        ResolvedRelayConfig::resolve(&raw).unwrap()
    }

    fn base_and_solana(native_decimals_base: Option<u8>) -> ResolvedRelayConfig {
        let base_decimals = native_decimals_base
            .map(|d| format!("native_decimals = {d}"))
            .unwrap_or_default();
        config(&format!(
            r#"
database_url = "postgres://ro@localhost/relay"

[chains.base]
chain_id = 8453
vm = "evm"
block_time = "1s"
{base_decimals}
wallets = ["0x95Dd8DB1c0C066eBA8C37Cd1c6b4c895500b20F2"]
tokens = ["{BASE_USDC}"]

[chains.solana]
chain_id = 792703809
vm = "svm"
block_time = "1s"
rpc_url = "https://rpc.invalid"
native_symbol = "SOL"
native_decimals = 9
wallets = ["DRpbCBMxVnDK7maPM5tGv6MvB3v1sRMC86PZ8okm21hy"]
tokens = ["{SOL_USDC}"]
"#
        ))
    }

    fn row(
        chain_id: i64,
        address: Vec<u8>,
        symbol: &str,
        decimals: i16,
        source: MetadataSource,
    ) -> CurrencyRow {
        CurrencyRow {
            chain_id,
            address,
            symbol: symbol.to_owned(),
            name: format!("{symbol} name"),
            decimals,
            source,
        }
    }

    fn evm(text: &str) -> Vec<u8> {
        Address::evm(text).unwrap().to_bytes()
    }

    fn svm(text: &str) -> Vec<u8> {
        Address::svm(text).unwrap().to_bytes()
    }

    fn base_usdc() -> AssetId {
        AssetId::token(BASE, Address::evm(BASE_USDC).unwrap())
    }

    fn sol_usdc() -> AssetId {
        AssetId::token(SOLANA_CHAIN_ID, Address::svm(SOL_USDC).unwrap())
    }

    #[test]
    fn sentinels_become_native_and_config_rows_merge_when_they_agree() {
        let cfg = base_and_solana(Some(18));
        let rows = vec![
            row(8453, evm(BASE_USDC), "USDC", 6, MetadataSource::Currencies),
            row(8453, vec![0; 20], "ETH", 18, MetadataSource::Currencies),
            row(
                8453,
                evm(BASE_USDC),
                "usdc-swap",
                6,
                MetadataSource::SwapCurrencies,
            ),
            row(
                792_703_809,
                svm(SOL_USDC),
                "USDC",
                6,
                MetadataSource::Currencies,
            ),
            row(
                792_703_809,
                vec![0; 32],
                "WSOL?",
                9,
                MetadataSource::SwapCurrencies,
            ),
        ];
        let (registry, report) = build_registry(&rows, &cfg);

        assert_eq!(report.source_rows, 5);
        assert_eq!(report.config_rows, 2);
        assert!(report.undecodable.is_empty());
        assert_eq!(registry.supported_len(), 4);

        let eth = registry.meta(&AssetId::native(BASE)).unwrap();
        assert_eq!(eth.decimals, 18);
        assert_eq!(
            eth.sources.iter().copied().collect::<Vec<_>>(),
            vec![MetadataSource::Currencies, MetadataSource::Config]
        );
        assert_eq!(
            eth.symbol, "ETH",
            "config without native_symbol borrows the DB display symbol"
        );

        let sol = registry.meta(&AssetId::native(SOLANA_CHAIN_ID)).unwrap();
        assert_eq!(sol.decimals, 9);
        assert_eq!(sol.symbol, "SOL", "configured symbol wins");
        assert_eq!(sol.name, "WSOL? name", "name still comes from the DB row");

        let usdc = registry.meta(&base_usdc()).unwrap();
        assert_eq!(usdc.symbol, "USDC", "currencies beats swap_currencies");
        assert_eq!(usdc.sources.len(), 2);
        assert_eq!(
            registry
                .convert(&sol_usdc(), &RawUnits::parse("1500000").unwrap())
                .unwrap()
                .to_string(),
            "1.500000"
        );
        assert_eq!(registry.vm_of_chain(SOLANA_CHAIN_ID), Some(VmKind::Svm));
    }

    #[test]
    fn config_disagreeing_with_db_is_a_conflict_not_a_choice() {
        let cfg = base_and_solana(Some(9));
        let rows = vec![row(
            8453,
            vec![0; 20],
            "ETH",
            18,
            MetadataSource::Currencies,
        )];
        let (registry, _) = build_registry(&rows, &cfg);
        assert_eq!(
            registry.lookup(&AssetId::native(BASE)),
            AssetStatus::Unsupported(UnsupportedReason::ConflictingMetadata(vec![
                (MetadataSource::Currencies, 18),
                (MetadataSource::Config, 9),
            ]))
        );
        assert!(matches!(
            registry.convert(&AssetId::native(BASE), &RawUnits::ZERO),
            Err(ConversionError::Unsupported { .. })
        ));
    }

    #[test]
    fn config_alone_can_declare_a_native_asset_without_assuming_anything_else() {
        let cfg = base_and_solana(None);
        let rows = vec![row(
            8453,
            evm(BASE_USDC),
            "USDC",
            6,
            MetadataSource::Currencies,
        )];
        let (registry, report) = build_registry(&rows, &cfg);
        assert_eq!(
            report.config_rows, 1,
            "only solana declares native_decimals"
        );
        let sol = registry.meta(&AssetId::native(SOLANA_CHAIN_ID)).unwrap();
        assert_eq!((sol.decimals, sol.symbol.as_str()), (9, "SOL"));
        assert_eq!(
            registry.lookup(&AssetId::native(BASE)),
            AssetStatus::Unsupported(UnsupportedReason::UnknownAsset),
            "no DB row and no config decimals ⇒ unknown, never a default 18"
        );
    }

    #[test]
    fn unconfigured_chains_bad_lengths_and_negative_decimals_are_reported() {
        let cfg = base_and_solana(Some(18));
        let rows = vec![
            row(1, evm(BASE_USDC), "USDC", 6, MetadataSource::Currencies),
            row(-5, evm(BASE_USDC), "NEG", 6, MetadataSource::Currencies),
            row(8453, vec![0; 16], "HYPE", 18, MetadataSource::Currencies),
            row(
                8453,
                evm(BASE_USDC),
                "USDC",
                -1,
                MetadataSource::SwapCurrencies,
            ),
            row(
                792_703_809,
                vec![0; 20],
                "SOL",
                9,
                MetadataSource::Currencies,
            ),
        ];
        let (registry, report) = build_registry(&rows, &cfg);
        assert_eq!(report.skipped_unconfigured_chain, 2);
        assert_eq!(report.undecodable.len(), 2);
        assert_eq!(
            report.undecodable[0].address_hex,
            format!("0x{}", "00".repeat(16))
        );
        assert_eq!(report.undecodable[0].vm, VmKind::Evm);
        assert_eq!(report.undecodable[1].vm, VmKind::Svm);
        assert_eq!(
            report.invalid_decimals,
            vec![InvalidDecimals {
                id: base_usdc(),
                decimals: -1,
                source: MetadataSource::SwapCurrencies,
            }]
        );
        // Only the two config-declared natives survive.
        assert_eq!(registry.supported_len(), 2);
        assert_eq!(
            registry.lookup(&base_usdc()),
            AssetStatus::Unsupported(UnsupportedReason::UnknownAsset)
        );
        assert_eq!(
            registry.meta(&AssetId::native(BASE)).unwrap().symbol,
            NATIVE_FALLBACK_SYMBOL,
            "no symbol anywhere ⇒ neutral fallback"
        );
    }

    #[test]
    fn out_of_range_decimals_stay_explicit() {
        let cfg = base_and_solana(None);
        let rows = vec![row(
            8453,
            evm(BASE_USDC),
            "BIG",
            29,
            MetadataSource::Currencies,
        )];
        let (registry, _) = build_registry(&rows, &cfg);
        assert_eq!(
            registry.lookup(&base_usdc()),
            AssetStatus::Unsupported(UnsupportedReason::DecimalsOutOfRange(29))
        );
    }

    struct FakeSource(Vec<CurrencyRow>);

    #[async_trait]
    impl RelaySource for FakeSource {
        async fn load_currencies(&self, include_swap: bool) -> Result<Vec<CurrencyRow>> {
            Ok(self
                .0
                .iter()
                .filter(|row| include_swap || row.source == MetadataSource::Currencies)
                .cloned()
                .collect())
        }

        async fn orders_updated_since(
            &self,
            _cursor: &OrderCursor,
            _chain_ids: &[i64],
            _limit: i64,
        ) -> Result<Vec<OrderRow>> {
            Ok(Vec::new())
        }

        async fn order_entries(&self, _request_ids: &[String]) -> Result<Vec<OrderEntryRow>> {
            Ok(Vec::new())
        }

        async fn balance_events_after(
            &self,
            _after_id: i64,
            _wallets: &[Vec<u8>],
            _limit: i64,
        ) -> Result<Vec<BalanceEventRow>> {
            Ok(Vec::new())
        }

        async fn balances_for(&self, _wallets: &[Vec<u8>]) -> Result<Vec<BalanceRow>> {
            Ok(Vec::new())
        }

        async fn app_fee_claims_for(
            &self,
            _wallets_lowercase: &[String],
            _updated_after: Option<DateTime<Utc>>,
        ) -> Result<Vec<ClaimRow>> {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn load_registry_reads_swap_rows_per_config_and_refuses_empty_sources() {
        let rows = vec![
            row(8453, evm(BASE_USDC), "USDC", 6, MetadataSource::Currencies),
            row(
                8453,
                evm(BASE_USDC),
                "USDC",
                18,
                MetadataSource::SwapCurrencies,
            ),
        ];
        let source = FakeSource(rows);

        let with_swap = load_registry(&source, &base_and_solana(None))
            .await
            .unwrap();
        assert!(matches!(
            with_swap.lookup(&base_usdc()),
            AssetStatus::Unsupported(UnsupportedReason::ConflictingMetadata(_))
        ));

        let mut without_swap_cfg = base_and_solana(None);
        without_swap_cfg.load_swap_currencies = false;
        let without_swap = load_registry(&source, &without_swap_cfg).await.unwrap();
        assert_eq!(without_swap.decimals(&base_usdc()).unwrap(), 6);

        let error = load_registry(&FakeSource(Vec::new()), &base_and_solana(None))
            .await
            .expect_err("an empty currencies table is a misconfiguration");
        assert!(error.to_string().contains("no rows"), "{error}");
    }
}
