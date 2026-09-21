//! Shared read-only PostgreSQL connection, including optional RDS IAM auth.
use anyhow::{ensure, Context, Result};
use rengine_config::RelayMetadataConfig;
use std::{str::FromStr, time::Duration};
use tokio_postgres::{config::Host, Config};

pub(crate) struct Driver(tokio::task::JoinHandle<()>);
impl Drop for Driver {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(crate) async fn connect(
    config: &RelayMetadataConfig,
) -> Result<(tokio_postgres::Client, Driver)> {
    let mut pg =
        Config::from_str(&config.database_url).context("invalid solver database configuration")?;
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
    let (client, connection) = pg
        .connect(postgres_native_tls::MakeTlsConnector::new(tls.build()?))
        .await
        .context("solver database connection failed")?;
    let driver = Driver(tokio::spawn(async move {
        let _ = connection.await;
    }));
    Ok((client, driver))
}
