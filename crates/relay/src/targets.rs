//! Read-only production target snapshots. Legacy per-chain inventory targets
//! never silently become global hedge targets or an opening inventory seed.
use anyhow::{ensure, Context, Result};
use chrono::{DateTime, Utc};
use rengine_config::RelayTargetsConfig;
use rengine_non_wasm_types::{send_changes, ChangesTx};
use rengine_types::{
    relay::{
        liquidity::{scale_to_18, Target, TargetSnapshot},
        Cursor, RelayAction,
    },
    Action, Timestamp,
};
use std::{collections::BTreeMap, str::FromStr, time::Duration};
use tokio::time::{interval, timeout, MissedTickBehavior};
use tokio_postgres::{config::Host, Config, IsolationLevel};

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

// Pinned to Solver's canonical-decimals.ts, not on-chain token precision.
fn known_decimals(asset: &str) -> Option<u8> {
    match asset {
        "usdc.e" | "usdc" | "usdt" | "usdg" | "pathusd" | "ausd" | "musd" | "usdc.e-cronos" => {
            Some(6)
        }
        "usde" | "usdm" | "dai" | "eusd" | "eth" | "usdc-arc" => Some(18),
        "btc" => Some(8),
        _ => None,
    }
}

fn canonical_decimals(
    asset: &str,
    config: &RelayTargetsConfig,
    rows: &BTreeMap<String, (i16, i16, Option<i16>)>,
) -> Result<u8> {
    if let Some(decimals) = config
        .canonical_decimals
        .get(asset)
        .copied()
        .or_else(|| known_decimals(asset))
    {
        return Ok(decimals);
    }
    let (min, max, global) = rows
        .get(asset)
        .with_context(|| format!("missing canonical decimals for {asset}"))?;
    let decimals = if let Some(global) = global {
        *global
    } else {
        ensure!(
            min == max,
            "ambiguous canonical decimals for {asset}; configure canonical_decimals explicitly"
        );
        *min
    };
    Ok(decimals.try_into()?)
}

pub async fn read_snapshot(
    config: &RelayTargetsConfig,
    chain_ids: &[i64],
) -> Result<TargetSnapshot> {
    // Bound the entire read, including IAM auth, connection and SQL.
    timeout(
        Duration::from_secs(25),
        read_snapshot_inner(config, chain_ids),
    )
    .await
    .context("target snapshot timed out")?
}

async fn read_snapshot_inner(
    config: &RelayTargetsConfig,
    chain_ids: &[i64],
) -> Result<TargetSnapshot> {
    let mut pg =
        Config::from_str(&config.database_url).context("invalid target database configuration")?;
    pg.connect_timeout(Duration::from_secs(10));
    pg.options("-c default_transaction_read_only=on -c statement_timeout=10000");
    if let Some(profile) = &config.aws_profile {
        let host = match pg.get_hosts() {
            [Host::Tcp(host)] => host.clone(),
            _ => anyhow::bail!("RDS requires one TCP host"),
        };
        let user = pg
            .get_user()
            .context("RDS database user required")?
            .to_string();
        let port = pg.get_ports().first().copied().unwrap_or(5432).to_string();
        let region = config
            .aws_region
            .as_deref()
            .context("RDS region required")?;
        let output = tokio::process::Command::new("aws")
            .kill_on_drop(true)
            .args([
                "--profile",
                profile,
                "--region",
                region,
                "rds",
                "generate-db-auth-token",
                "--hostname",
                &host,
                "--port",
                &port,
                "--username",
                &user,
            ])
            .output()
            .await
            .context("could not run RDS token provider")?;
        ensure!(
            output.status.success(),
            "RDS token provider failed; check AWS session"
        );
        pg.password(String::from_utf8(output.stdout)?.trim());
    }
    let mut tls = native_tls::TlsConnector::builder();
    if let Some(path) = &config.root_certificate {
        tls.add_root_certificate(native_tls::Certificate::from_pem(
            &tokio::fs::read(path).await?,
        )?);
    }
    let (mut client, connection) = pg
        .connect(postgres_native_tls::MakeTlsConnector::new(tls.build()?))
        .await
        .context("target database connection failed")?;
    // Abort the connection driver on success, failure or cancellation.
    struct Driver(tokio::task::JoinHandle<()>);
    impl Drop for Driver {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _driver = Driver(tokio::spawn(async move {
        let _ = connection.await;
    }));
    let transaction = client
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .await?;
    let observed_at = Timestamp::now();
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
        let rows = transaction.query("SELECT id, min(decimals)::smallint AS min, max(decimals)::smallint AS max, min(decimals) FILTER (WHERE chain_id=0)::smallint AS global FROM currencies WHERE id IS NOT NULL GROUP BY id",&[]).await?;
        let decimals = rows
            .into_iter()
            .map(|r| (r.get("id"), (r.get("min"), r.get("max"), r.get("global"))))
            .collect();
        let mut targets = Vec::new();
        for row in transaction.query(LEGACY_TARGETS, &[&chain_ids]).await? {
            let asset: String = row.get("asset");
            let raw: String = row.get("amount");
            let decimals = canonical_decimals(&asset, config, &decimals)?;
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
    Ok(snapshot)
}

pub async fn run(config: RelayTargetsConfig, chain_ids: Vec<i64>, changes: ChangesTx) {
    let mut timer = interval(config.poll_interval);
    timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        timer.tick().await;
        let mut actions = Vec::new();
        let health = match read_snapshot(&config, &chain_ids).await {
            Ok(snapshot) => {
                actions.push(Action::Relay(RelayAction::LiquidityTargets(snapshot)));
                "healthy"
            }
            Err(error) => {
                tracing::warn!(%error,"target snapshot unavailable");
                "failed"
            }
        };
        actions.push(Action::Relay(RelayAction::SetCursor(Cursor {
            name: "relay:targets:health".into(),
            value: health.into(),
            updated_at: Timestamp::now(),
        })));
        send_changes(&changes, actions);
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
            ("usdc".into(), (6, 18, None)),
            ("wbtc".into(), (8, 18, None)),
            ("sol".into(), (9, 9, None)),
        ]);
        assert_eq!(canonical_decimals("usdc", &config, &rows).unwrap(), 6);
        assert_eq!(
            scale_to_18(
                "2500000000",
                canonical_decimals("usdc", &config, &rows).unwrap()
            )
            .unwrap(),
            "2500000000000000000000"
        );
        assert_eq!(canonical_decimals("sol", &config, &rows).unwrap(), 9);
        assert!(canonical_decimals("wbtc", &config, &rows).is_err());
        assert!(canonical_decimals("unknown", &config, &rows).is_err());
    }
}
