//! Read-only production target snapshots. Legacy per-chain inventory targets
//! never silently become global hedge targets or an opening inventory seed.
use anyhow::{ensure, Context, Result};
use chrono::{DateTime, Utc};
use rengine_config::RelayTargetsConfig;
use rengine_non_wasm_types::{send_changes, ChangesTx};
use rengine_types::{
    relay::{
        liquidity::{
            integer, scale_to_18, Target, TargetPollSnapshot, TargetSnapshot, UnresolvedTarget,
        },
        RelayAction,
    },
    Action, Timestamp,
};
use std::{collections::BTreeMap, time::Duration};
use tokio::time::{interval, timeout, MissedTickBehavior};
use tokio_postgres::IsolationLevel;

// NULL preserves missing targets. ->> returns exact numeric JSON text, avoiding f64.
const LEGACY_TARGETS: &str = r#"
WITH explicit AS (
    SELECT c.id AS chain_id, e.key AS asset, e.value->>'targetBalance' AS amount,
           'chains.metadata.balanceConfiguration'::text AS source
    FROM chains c CROSS JOIN LATERAL jsonb_each(COALESCE(c.metadata->'balanceConfiguration','{}'::jsonb)) e
    WHERE c.id = ANY($1::bigint[]) AND jsonb_typeof(e.value) = 'object'
      AND e.value->>'targetBalance' IS NOT NULL
), native AS (
    SELECT DISTINCT c.id AS chain_id, a.id AS asset, c.target_balance::text AS amount,
           'chains.target_balance'::text AS source
    FROM chains c JOIN currencies a ON a.chain_id=c.id
    WHERE c.id = ANY($1::bigint[]) AND a.id IS NOT NULL AND c.target_balance IS NOT NULL
      AND a.address = decode(repeat('00',octet_length(a.address)),'hex')
      AND NOT EXISTS (SELECT 1 FROM explicit e WHERE e.chain_id=c.id AND e.asset=a.id)
)
SELECT chain_id, asset, amount, source FROM explicit
UNION ALL SELECT chain_id, asset, amount, source FROM native
UNION ALL
SELECT NULL::bigint, 'usdg'::text,
       metadata->'balanceConfiguration'->'usdg'->'totalInventory'->>'targetBalance',
       'chains.metadata.balanceConfiguration.usdg.totalInventory.targetBalance'::text
FROM chains WHERE id=1
  AND metadata->'balanceConfiguration'->'usdg'->'totalInventory'->>'targetBalance' IS NOT NULL
ORDER BY chain_id,asset
"#;

// Solver balance-check uses canonical precision for accumulable currencies,
// and the currency deployment precision for all other per-chain targets.
fn known_decimals(asset: &str) -> Option<u8> {
    match asset {
        "usdc.e" | "usdc" | "usdt" | "usdg" | "pathusd" | "ausd" | "musd" | "usdc.e-cronos" => {
            Some(6)
        }
        "usde" | "usdm" | "dai" | "eusd" => Some(18),
        _ => None,
    }
}

fn canonical_decimals(
    asset: &str,
    chain_id: Option<i64>,
    config: &RelayTargetsConfig,
    rows: &BTreeMap<(String, i64), (i16, i16)>,
) -> Result<u8> {
    if let Some(decimals) = config
        .canonical_decimals
        .get(asset)
        .copied()
        .or_else(|| known_decimals(asset))
    {
        return Ok(decimals);
    }
    let chain_id = chain_id.context("global targets need known canonical decimals")?;
    let (min, max) = rows
        .get(&(asset.to_string(), chain_id))
        .with_context(|| format!("missing target decimals for {asset} on chain {chain_id}"))?;
    ensure!(min == max,
        "ambiguous target decimals for {asset} on chain {chain_id}; configure canonical_decimals explicitly");
    let decimals = *min;
    Ok(decimals.try_into()?)
}

pub async fn read_snapshot(
    config: &RelayTargetsConfig,
    chain_ids: &[i64],
) -> Result<TargetSnapshot> {
    let poll = read_inventory_snapshot(config, chain_ids).await?;
    ensure!(
        poll.unresolved.is_empty(),
        "{} target currencies have unresolved units",
        poll.unresolved.len()
    );
    Ok(poll.snapshot)
}

pub async fn read_inventory_snapshot(
    config: &RelayTargetsConfig,
    chain_ids: &[i64],
) -> Result<TargetPollSnapshot> {
    // Bound the entire read, including IAM auth, connection and SQL.
    rengine_metrics::observe("relay|postgres|targets", async {
        timeout(
            Duration::from_secs(25),
            read_snapshot_inner(config, chain_ids),
        )
        .await
        .context("target snapshot timed out")?
    })
    .await
}

async fn read_snapshot_inner(
    config: &RelayTargetsConfig,
    chain_ids: &[i64],
) -> Result<TargetPollSnapshot> {
    let connection = rengine_config::RelayMetadataConfig {
        database_url: config.database_url.clone(),
        aws_profile: config.aws_profile.clone(),
        aws_region: config.aws_region.clone(),
        root_certificate: config.root_certificate.clone(),
    };
    let (mut client, _driver) = crate::postgres_connection::connect(&connection).await?;
    let transaction = client
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .await?;
    let observed_at = Timestamp::now();
    let mut unresolved = Vec::new();
    let targets = if config.liquidity_database {
        let mut targets = Vec::new();
        for row in transaction.query("SELECT asset, target_amount::text AS amount FROM liquidity_positions ORDER BY asset",&[]).await? {
            targets.push(Target {asset:row.get("asset"),chain_id:None,amount:row.get("amount"),source:"liquidity_positions.target_amount".into()});
        }
        for row in transaction.query("SELECT asset, chain_id::bigint AS chain_id, target_amount::text AS amount FROM liquidity_chain_balances WHERE chain_id=ANY($1::bigint[]) ORDER BY asset,chain_id",&[&chain_ids]).await? {
            targets.push(Target {asset:row.get("asset"),chain_id:Some(u64::try_from(row.get::<_,i64>("chain_id"))?),amount:row.get("amount"),source:"liquidity_chain_balances.target_amount".into()});
        }
        targets
    } else {
        let target_rows = transaction.query(LEGACY_TARGETS, &[&chain_ids]).await?;
        let assets: Vec<String> = target_rows.iter().map(|row| row.get("asset")).collect();
        let rows = transaction.query("SELECT id, chain_id::bigint AS chain_id, min(decimals)::smallint AS min, max(decimals)::smallint AS max FROM currencies WHERE id=ANY($1::text[]) GROUP BY id,chain_id",&[&assets]).await?;
        let decimals = rows
            .into_iter()
            .map(|r| {
                (
                    (r.get("id"), r.get("chain_id")),
                    (r.get("min"), r.get("max")),
                )
            })
            .collect();
        let mut targets = Vec::new();
        for row in target_rows {
            let asset: String = row.get("asset");
            let raw: String = row.get("amount");
            integer(&raw).with_context(|| format!("invalid target for {asset}"))?;
            let decimals = match canonical_decimals(&asset, row.get("chain_id"), config, &decimals)
            {
                Ok(decimals) => decimals,
                Err(error) => {
                    unresolved.push(UnresolvedTarget {
                        asset,
                        chain_id: row
                            .get::<_, Option<i64>>("chain_id")
                            .map(u64::try_from)
                            .transpose()?,
                        raw_amount: raw,
                        source: row.get("source"),
                        reason: error.to_string(),
                    });
                    continue;
                }
            };
            let amount = scale_to_18(&raw, decimals)
                .with_context(|| format!("invalid target for {asset}"))?;
            targets.push(Target {
                asset,
                chain_id: row
                    .get::<_, Option<i64>>("chain_id")
                    .map(u64::try_from)
                    .transpose()?,
                amount,
                source: row.get("source"),
            });
        }
        targets
    };
    transaction.commit().await?;
    let expires_at = DateTime::<Utc>::from(observed_at)
        .checked_add_signed(chrono::TimeDelta::milliseconds(
            config.ttl.as_millis().try_into()?,
        ))
        .context("target expiry overflow")?
        .into();
    let snapshot = TargetSnapshot {
        targets,
        observed_at,
        expires_at,
    };
    snapshot.validate()?;
    Ok(TargetPollSnapshot {
        snapshot,
        unresolved,
    })
}

pub async fn run(config: RelayTargetsConfig, chain_ids: Vec<i64>, changes: ChangesTx) {
    let task = rengine_metrics::operational::Task::new("inventory_targets");
    let mut timer = interval(config.poll_interval);
    timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        timer.tick().await;
        let snapshot = match read_inventory_snapshot(&config, &chain_ids).await {
            Ok(snapshot) => Some(snapshot),
            Err(error) => {
                tracing::warn!(%error, "target snapshot unavailable");
                None
            }
        };
        task.progress();
        send_changes(
            &changes,
            vec![Action::Relay(RelayAction::RefreshTargets(snapshot))],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn canonical_precision_ignores_chain_peg_decimals_and_refuses_ambiguous_fallback() {
        let config: RelayTargetsConfig =
            toml::from_str("database_url='postgresql://localhost/test'").unwrap();
        let rows = BTreeMap::from([
            (("usdc".into(), 56), (18, 18)),
            (("wbtc".into(), 1), (8, 18)),
            (("sol".into(), 792703809), (9, 9)),
            (("pengu".into(), 2741), (18, 18)),
            (("pengu".into(), 792703809), (6, 6)),
        ]);
        assert_eq!(
            canonical_decimals("usdc", Some(56), &config, &rows).unwrap(),
            6
        );
        assert_eq!(
            scale_to_18("2500000000", 6).unwrap(),
            "2500000000000000000000"
        );
        assert_eq!(
            canonical_decimals("sol", Some(792703809), &config, &rows).unwrap(),
            9
        );
        assert_eq!(
            canonical_decimals("pengu", Some(2741), &config, &rows).unwrap(),
            18
        );
        assert_eq!(
            canonical_decimals("pengu", Some(792703809), &config, &rows).unwrap(),
            6
        );
        assert!(canonical_decimals("wbtc", Some(1), &config, &rows).is_err());
        assert!(canonical_decimals("unknown", Some(1), &config, &rows).is_err());
    }
}
