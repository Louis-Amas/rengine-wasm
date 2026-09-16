//! Relay Postgres implementation of [`RelaySource`].
//!
//! * Read-only by construction: every session runs
//!   `SET default_transaction_read_only = on` ([`queries::SESSION_READ_ONLY`]).
//! * Every statement is a fixed parameterized projection from [`queries`];
//!   `NUMERIC(78,0)` columns are read as text and never converted here.
//!   Address bytes are returned raw; the tracker decodes them per VM.
//! * One connection, driven by a spawned task. A statement that fails because
//!   the connection is gone (closed socket, I/O error) triggers exactly one
//!   reconnect and one retry; SQL errors surface immediately. Concurrent
//!   callers share the reconnect through a mutex.
//! * TLS is negotiated per the connection string's `sslmode` with the
//!   platform trust store via `native-tls`. Standard libpq spellings are
//!   accepted: `verify-ca` / `verify-full` map to `require` (`native-tls`
//!   always verifies chain and host name), `sslrootcert=<pem>` adds root
//!   certificates, other libpq-only options are dropped with a warning
//!   (see `libpq`). The password never reaches the logs.
//! * Connecting is bounded: `connect_timeout` defaults to
//!   [`DEFAULT_CONNECT_TIMEOUT`] when the connection string has none, and
//!   the whole open (TCP, TLS handshake, authentication, read-only `SET`)
//!   runs under `tokio::time::timeout`, so a black-holed host or a stalled
//!   handshake fails at startup instead of hanging.
//! * [`decode`] holds the pure JSON projections (unit-tested on fixtures);
//!   `tests/postgres.rs` runs the whole source against a containerized
//!   Postgres with the Solver schema subset.

pub mod decode;
mod libpq;
pub mod queries;

use crate::source::{
    BalanceEventRow, BalanceRow, ClaimRow, CurrencyRow, OrderCursor, OrderEntryRow, OrderRow,
    RelaySource,
};
use anyhow::{anyhow, ensure, Context, Result};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use native_tls::{Certificate, TlsConnector};
use postgres_native_tls::MakeTlsConnector;
use rengine_types::relay::MetadataSource;
use std::{error::Error as StdError, fmt, io, iter, path::Path, sync::Arc, time::Duration};
use tokio::{fs, sync::Mutex, time::timeout};
use tokio_postgres::{
    config::Host,
    types::{FromSql, ToSql},
    Client, Config, Row,
};
use tracing::{debug, info, warn};

/// Default Postgres port, used only to describe hosts without an explicit
/// port in log lines.
const DEFAULT_PORT: u16 = 5432;

/// `connect_timeout` applied when the connection string has none. Like
/// libpq's it is a per-host budget: one connection attempt is bounded by
/// this (or the configured value) times the number of hosts.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Read-only Relay Postgres client. Every query is a fixed, parameterized
/// projection ([`queries`]); `NUMERIC` columns are read as text.
pub struct PostgresRelaySource {
    config: Config,
    tls: MakeTlsConnector,
    client: Mutex<Option<Arc<Client>>>,
    /// `host:port/dbname` without credentials, for logs.
    target: String,
}

impl fmt::Debug for PostgresRelaySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PostgresRelaySource")
            .field("target", &self.target)
            .field("ssl_mode", &self.config.get_ssl_mode())
            .finish_non_exhaustive()
    }
}

impl PostgresRelaySource {
    /// Connect with the given libpq URL or `key=value` string (TLS per
    /// `sslmode`; see the module docs for the accepted spellings). Fails
    /// fast on an unparsable connection string, an unreadable `sslrootcert`
    /// or an unreachable server so a misconfiguration surfaces at startup
    /// rather than on the first poll.
    pub async fn connect(database_url: &str) -> Result<Self> {
        let (config, normalized) = parse_config(database_url)?;
        for key in &normalized.dropped {
            warn!(
                key,
                "libpq-only connection option is not supported by tokio-postgres; ignoring it"
            );
        }
        if let Some((from, to)) = &normalized.ssl_mode_rewrite {
            info!(
                from,
                to, "mapped libpq TLS mode (native-tls always verifies chain and host name)"
            );
        }
        let connector = tls_connector(normalized.root_cert.as_deref()).await?;
        let source = Self {
            target: describe(&config),
            config,
            tls: MakeTlsConnector::new(connector),
            client: Mutex::new(None),
        };
        let client = source.open().await?;
        *source.client.lock().await = Some(client);
        info!(
            target = %source.target,
            ssl_mode = ?source.config.get_ssl_mode(),
            "connected to Relay Postgres (read-only session)"
        );
        Ok(source)
    }

    /// Liveness probe on the current connection (reconnects if needed).
    pub async fn ping(&self) -> Result<()> {
        self.query("ping", queries::PING, &[]).await.map(drop)
    }

    /// `currencies` (+ `swap_currencies`) rows restricted to `chain_ids`.
    /// The [`RelaySource`] trait method has no chain parameter and returns
    /// every row; this is the filtered variant for callers that know their
    /// chains up front.
    pub async fn load_currencies_for_chains(
        &self,
        chain_ids: &[i64],
        include_swap: bool,
    ) -> Result<Vec<CurrencyRow>> {
        if chain_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut rows = self
            .currency_rows(
                "currencies_for_chains",
                queries::CURRENCIES_FOR_CHAINS,
                &[&chain_ids],
                MetadataSource::Currencies,
            )
            .await?;
        if include_swap {
            rows.extend(
                self.currency_rows(
                    "swap_currencies_for_chains",
                    queries::SWAP_CURRENCIES_FOR_CHAINS,
                    &[&chain_ids],
                    MetadataSource::SwapCurrencies,
                )
                .await?,
            );
        }
        Ok(rows)
    }

    /// Open a fresh connection, spawn its driver task and mark the session
    /// read-only. The whole sequence runs under [`Self::open_timeout`]:
    /// `tokio-postgres` bounds only the TCP connect with `connect_timeout`,
    /// so the TLS handshake, authentication and the first statement need
    /// this outer bound.
    async fn open(&self) -> Result<Arc<Client>> {
        let bound = self.open_timeout();
        let timed_out = || {
            anyhow!(
                "connecting to Relay Postgres at {} timed out after {bound:?} \
                 (TCP connect, TLS handshake or authentication)",
                self.target
            )
        };
        let (client, connection) = timeout(bound, self.config.connect(self.tls.clone()))
            .await
            .map_err(|_| timed_out())?
            .with_context(|| format!("connecting to Relay Postgres at {}", self.target))?;
        let target = self.target.clone();
        tokio::spawn(async move {
            match connection.await {
                Ok(()) => debug!(%target, "relay postgres connection closed"),
                Err(error) => {
                    warn!(%target, %error, "relay postgres connection ended with an error");
                }
            }
        });
        timeout(bound, client.batch_execute(queries::SESSION_READ_ONLY))
            .await
            .map_err(|_| timed_out())?
            .context("marking the Relay Postgres session read-only")?;
        Ok(Arc::new(client))
    }

    /// Bound on one connection attempt: the per-host `connect_timeout`
    /// (always set by [`parse_config`]) times the number of hosts, as libpq
    /// applies it.
    fn open_timeout(&self) -> Duration {
        let per_host = self
            .config
            .get_connect_timeout()
            .copied()
            .unwrap_or(DEFAULT_CONNECT_TIMEOUT);
        let hosts = self
            .config
            .get_hosts()
            .len()
            .max(self.config.get_hostaddrs().len())
            .max(1);
        per_host.saturating_mul(u32::try_from(hosts).unwrap_or(u32::MAX))
    }

    /// Current client, reconnecting when the previous connection is gone.
    async fn client(&self) -> Result<Arc<Client>> {
        let mut guard = self.client.lock().await;
        if let Some(client) = guard.as_ref() {
            if !client.is_closed() {
                return Ok(Arc::clone(client));
            }
            warn!(target = %self.target, "relay postgres connection is closed; reconnecting");
        }
        let client = self.open().await?;
        *guard = Some(Arc::clone(&client));
        Ok(client)
    }

    /// Forget `client` if it is still the current one, so the next call
    /// reconnects.
    async fn discard(&self, client: &Arc<Client>) {
        let mut guard = self.client.lock().await;
        if guard
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, client))
        {
            *guard = None;
        }
    }

    /// Run one statement; on a connection-level failure reconnect once and
    /// retry once.
    async fn query(
        &self,
        name: &'static str,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Row>> {
        let client = self.client().await?;
        match client.query(sql, params).await {
            Ok(rows) => Ok(rows),
            Err(error) if is_connection_error(&error) => {
                warn!(
                    target = %self.target,
                    query = name,
                    %error,
                    "relay postgres query failed on a broken connection; reconnecting once"
                );
                self.discard(&client).await;
                let client = self.client().await?;
                client
                    .query(sql, params)
                    .await
                    .with_context(|| format!("relay sql `{name}` failed after reconnect"))
            }
            Err(error) => Err(error).with_context(|| format!("relay sql `{name}` failed")),
        }
    }

    async fn currency_rows(
        &self,
        name: &'static str,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
        source: MetadataSource,
    ) -> Result<Vec<CurrencyRow>> {
        self.query(name, sql, params)
            .await?
            .iter()
            .map(|row| currency_row(row, source))
            .collect()
    }
}

#[async_trait]
impl RelaySource for PostgresRelaySource {
    async fn load_currencies(&self, include_swap: bool) -> Result<Vec<CurrencyRow>> {
        let mut rows = self
            .currency_rows(
                "currencies",
                queries::CURRENCIES,
                &[],
                MetadataSource::Currencies,
            )
            .await?;
        if include_swap {
            rows.extend(
                self.currency_rows(
                    "swap_currencies",
                    queries::SWAP_CURRENCIES,
                    &[],
                    MetadataSource::SwapCurrencies,
                )
                .await?,
            );
        }
        Ok(rows)
    }

    async fn orders_updated_since(
        &self,
        cursor: &OrderCursor,
        chain_ids: &[i64],
        limit: i64,
    ) -> Result<Vec<OrderRow>> {
        ensure!(limit > 0, "orders page limit must be positive, got {limit}");
        if chain_ids.is_empty() {
            return Ok(Vec::new());
        }
        self.query(
            "orders_updated_since",
            queries::ORDERS_UPDATED_SINCE,
            &[&cursor.updated_at, &cursor.request_id, &chain_ids, &limit],
        )
        .await?
        .iter()
        .map(order_row)
        .collect()
    }

    async fn order_entries(&self, request_ids: &[String]) -> Result<Vec<OrderEntryRow>> {
        if request_ids.is_empty() {
            return Ok(Vec::new());
        }
        self.query("order_entries", queries::ORDER_ENTRIES, &[&request_ids])
            .await?
            .iter()
            .map(entry_row)
            .collect()
    }

    async fn balance_events_after(
        &self,
        after_id: i64,
        wallets: &[Vec<u8>],
        limit: i64,
    ) -> Result<Vec<BalanceEventRow>> {
        ensure!(
            limit > 0,
            "balance events page limit must be positive, got {limit}"
        );
        if wallets.is_empty() {
            return Ok(Vec::new());
        }
        self.query(
            "balance_events_after",
            queries::BALANCE_EVENTS_AFTER,
            &[&after_id, &wallets, &limit],
        )
        .await?
        .iter()
        .map(balance_event_row)
        .collect()
    }

    async fn balances_for(&self, wallets: &[Vec<u8>]) -> Result<Vec<BalanceRow>> {
        if wallets.is_empty() {
            return Ok(Vec::new());
        }
        self.query("balances_for", queries::BALANCES_FOR, &[&wallets])
            .await?
            .iter()
            .map(balance_row)
            .collect()
    }

    async fn app_fee_claims_for(
        &self,
        wallets_lowercase: &[String],
        updated_after: Option<DateTime<Utc>>,
    ) -> Result<Vec<ClaimRow>> {
        if wallets_lowercase.is_empty() {
            return Ok(Vec::new());
        }
        self.query(
            "app_fee_claims_for",
            queries::APP_FEE_CLAIMS_FOR,
            &[&wallets_lowercase, &updated_after],
        )
        .await?
        .iter()
        .map(claim_row)
        .collect()
    }
}

// ---------------------------------------------------------------------------
// Row mappers (positional; see the column lists in `queries`)
// ---------------------------------------------------------------------------

fn column<'a, T: FromSql<'a>>(row: &'a Row, index: usize, name: &str) -> Result<T> {
    row.try_get(index)
        .with_context(|| format!("column {index} `{name}`"))
}

/// Integer column that may be `BIGINT`, `INT` or `SMALLINT`: Relay widened
/// chain ids table by table, and `block` is still `INT`.
fn int_column(row: &Row, index: usize, name: &str) -> Result<i64> {
    if let Ok(value) = row.try_get::<_, i64>(index) {
        return Ok(value);
    }
    if let Ok(value) = row.try_get::<_, i32>(index) {
        return Ok(i64::from(value));
    }
    row.try_get::<_, i16>(index)
        .map(i64::from)
        .with_context(|| format!("column {index} `{name}` is not an integer"))
}

/// Nullable variant of [`int_column`].
fn opt_int_column(row: &Row, index: usize, name: &str) -> Result<Option<i64>> {
    if let Ok(value) = row.try_get::<_, Option<i64>>(index) {
        return Ok(value);
    }
    if let Ok(value) = row.try_get::<_, Option<i32>>(index) {
        return Ok(value.map(i64::from));
    }
    row.try_get::<_, Option<i16>>(index)
        .map(|value| value.map(i64::from))
        .with_context(|| format!("column {index} `{name}` is not a nullable integer"))
}

fn currency_row(row: &Row, source: MetadataSource) -> Result<CurrencyRow> {
    let decimals = int_column(row, 4, "decimals")?;
    Ok(CurrencyRow {
        chain_id: int_column(row, 0, "chain_id")?,
        address: column(row, 1, "address")?,
        symbol: column(row, 2, "symbol")?,
        name: column(row, 3, "name")?,
        decimals: i16::try_from(decimals)
            .with_context(|| format!("decimals {decimals} do not fit SMALLINT"))?,
        source,
    })
}

fn order_row(row: &Row) -> Result<OrderRow> {
    let request_id: String = column(row, 0, "request_id")?;
    let in_txs: serde_json::Value = column(row, 8, "in_txs")?;
    let out_txs: serde_json::Value = column(row, 9, "out_txs")?;
    let in_txs = decode::tx_refs(&in_txs, &request_id, "inTxs");
    let out_txs = decode::tx_refs(&out_txs, &request_id, "outTxs");
    let mut malformed_tx_refs = in_txs.malformed;
    malformed_tx_refs.extend(out_txs.malformed);
    Ok(OrderRow {
        status: column(row, 1, "status")?,
        origin_chain_id: opt_int_column(row, 2, "origin_chain_id")?,
        destination_chain_id: opt_int_column(row, 3, "destination_chain_id")?,
        user: column(row, 4, "user")?,
        recipient: column(row, 5, "recipient")?,
        sponsor: column(row, 6, "sponsor")?,
        fail_reason: column(row, 7, "fail_reason")?,
        in_txs: in_txs.rows,
        out_txs: out_txs.rows,
        failed_tx_hash: column(row, 10, "failed_tx_hash")?,
        failed_tx_block: column(row, 11, "failed_tx_block")?,
        refund_chain_id: column(row, 12, "refund_chain_id")?,
        manual_refund_tx_hash: column(row, 13, "manual_refund_tx_hash")?,
        malformed_tx_refs,
        created_at: column(row, 14, "created_at")?,
        updated_at: column(row, 15, "updated_at")?,
        request_id,
    })
}

fn entry_row(row: &Row) -> Result<OrderEntryRow> {
    Ok(OrderEntryRow {
        request_id: column(row, 0, "request_id")?,
        kind: column(row, 1, "kind")?,
        chain_id: int_column(row, 2, "chain_id")?,
        transaction_id: column(row, 3, "transaction_id")?,
        block: int_column(row, 4, "block")?,
        wallet: column(row, 5, "wallet")?,
        updated_at: column(row, 6, "updated_at")?,
    })
}

fn balance_event_row(row: &Row) -> Result<BalanceEventRow> {
    Ok(BalanceEventRow {
        id: int_column(row, 0, "id")?,
        chain_id: int_column(row, 1, "chain_id")?,
        wallet: column(row, 2, "wallet")?,
        currency: column(row, 3, "currency")?,
        delta: column(row, 4, "delta")?,
        balance_after: column(row, 5, "balance_after")?,
        context: column(row, 6, "context")?,
        request_id: column(row, 7, "request_id")?,
        context_request_id: column(row, 8, "context_request_id")?,
        context_data: column(row, 9, "context_data")?,
        created_at: column(row, 10, "created_at")?,
    })
}

fn balance_row(row: &Row) -> Result<BalanceRow> {
    Ok(BalanceRow {
        chain_id: int_column(row, 0, "chain_id")?,
        wallet: column(row, 1, "wallet")?,
        currency: column(row, 2, "currency")?,
        amount: column(row, 3, "amount")?,
        updated_at: column(row, 4, "updated_at")?,
    })
}

fn claim_row(row: &Row) -> Result<ClaimRow> {
    Ok(ClaimRow {
        claim_id: column(row, 0, "claim_id")?,
        wallet: column(row, 1, "wallet")?,
        recipient: column(row, 2, "recipient")?,
        chain_id: int_column(row, 3, "chain_id")?,
        currency: column(row, 4, "currency")?,
        amount: column(row, 5, "amount")?,
        tx_hash: column(row, 6, "tx_hash")?,
        status: column(row, 7, "status")?,
        created_at: column(row, 8, "created_at")?,
        updated_at: column(row, 9, "updated_at")?,
    })
}

// ---------------------------------------------------------------------------
// Connection helpers
// ---------------------------------------------------------------------------

/// Parse `database_url` after libpq normalisation and apply the defaults
/// (`application_name`, `connect_timeout`). Pure: no I/O.
fn parse_config(database_url: &str) -> Result<(Config, libpq::Normalized)> {
    let normalized = libpq::normalize(database_url);
    let mut config: Config = normalized
        .connection_string
        .parse()
        .context("invalid Relay Postgres connection string")?;
    if config.get_application_name().is_none() {
        config.application_name("rengine-relay");
    }
    if config.get_connect_timeout().is_none() {
        config.connect_timeout(DEFAULT_CONNECT_TIMEOUT);
    }
    Ok((config, normalized))
}

/// Platform trust store plus the PEM certificate(s) from `sslrootcert`, if
/// any. Client certificates (`sslcert` / `sslkey`) are not supported.
async fn tls_connector(root_cert: Option<&Path>) -> Result<TlsConnector> {
    let mut builder = TlsConnector::builder();
    if let Some(path) = root_cert {
        let pem = fs::read(path)
            .await
            .with_context(|| format!("reading sslrootcert {}", path.display()))?;
        let certificates = Certificate::stack_from_pem(&pem)
            .with_context(|| format!("parsing sslrootcert {} as PEM", path.display()))?;
        ensure!(
            !certificates.is_empty(),
            "sslrootcert {} contains no PEM certificates",
            path.display()
        );
        info!(
            path = %path.display(),
            count = certificates.len(),
            "adding sslrootcert root certificates to the Relay Postgres TLS connector"
        );
        for certificate in certificates {
            builder.add_root_certificate(certificate);
        }
    }
    builder
        .build()
        .context("building the TLS connector for Relay Postgres")
}

/// True when the error means the connection itself is unusable (as opposed
/// to a SQL / decoding error, which a retry would only repeat).
fn is_connection_error(error: &tokio_postgres::Error) -> bool {
    error.is_closed() || StdError::source(error).is_some_and(|source| source.is::<io::Error>())
}

/// `host:port,...` + `/dbname` without credentials.
fn describe(config: &Config) -> String {
    let ports = config.get_ports();
    let hosts: Vec<String> = config
        .get_hosts()
        .iter()
        .zip(ports.iter().chain(iter::repeat(&DEFAULT_PORT)))
        .map(|(host, port)| match host {
            Host::Tcp(name) => format!("{name}:{port}"),
            #[cfg(unix)]
            Host::Unix(path) => path.display().to_string(),
        })
        .collect();
    format!(
        "{}/{}",
        hosts.join(","),
        config.get_dbname().unwrap_or("<default db>")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use tokio_postgres::config::SslMode;

    #[test]
    fn describe_redacts_credentials_and_honors_sslmode() {
        let config: Config = "postgres://ro:s3cret@db.internal:6432/relay?sslmode=require"
            .parse()
            .unwrap();
        let text = describe(&config);
        assert_eq!(text, "db.internal:6432/relay");
        assert!(!text.contains("s3cret"));
        assert_eq!(config.get_ssl_mode(), SslMode::Require);

        let plain: Config = "postgres://ro@localhost/relay".parse().unwrap();
        assert_eq!(describe(&plain), "localhost:5432/relay");
        assert_eq!(plain.get_ssl_mode(), SslMode::Prefer, "libpq default");

        let off: Config = "host=127.0.0.1 user=ro dbname=relay sslmode=disable"
            .parse()
            .unwrap();
        assert_eq!(off.get_ssl_mode(), SslMode::Disable);
    }

    const ROOT_CA: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/relay_test_root_ca.pem"
    );
    const NOT_A_CERT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/relay_seed.sql");

    #[test]
    fn parse_config_applies_defaults_and_libpq_normalisation() {
        let (config, normalized) = parse_config("postgres://ro@db.internal/relay").unwrap();
        assert_eq!(config.get_connect_timeout(), Some(&DEFAULT_CONNECT_TIMEOUT));
        assert_eq!(config.get_application_name(), Some("rengine-relay"));
        assert_eq!(normalized.root_cert, None);
        assert!(normalized.dropped.is_empty());

        let (config, normalized) = parse_config(
            "postgres://ro@db.internal/relay?sslmode=verify-full&sslrootcert=/etc/ssl/ca.pem&connect_timeout=2&application_name=ops&sslsni=1",
        )
        .unwrap();
        assert_eq!(
            config.get_connect_timeout(),
            Some(&Duration::from_secs(2)),
            "explicit values win over the defaults"
        );
        assert_eq!(config.get_application_name(), Some("ops"));
        assert_eq!(config.get_ssl_mode(), SslMode::Require);
        assert_eq!(
            normalized.root_cert.as_deref(),
            Some(Path::new("/etc/ssl/ca.pem"))
        );
        assert_eq!(normalized.dropped, ["sslsni"]);

        let error = parse_config("postgres://ro@db/relay?sslmod=require").unwrap_err();
        assert!(
            format!("{error:#}").contains("invalid Relay Postgres connection string"),
            "typos are not silently dropped: {error:#}"
        );
    }

    #[test]
    fn open_timeout_is_the_per_host_budget_times_the_hosts() {
        let source = |url: &str| {
            let (config, _) = parse_config(url).unwrap();
            PostgresRelaySource {
                target: describe(&config),
                config,
                tls: MakeTlsConnector::new(TlsConnector::new().unwrap()),
                client: Mutex::new(None),
            }
        };
        assert_eq!(
            source("postgres://ro@a/relay").open_timeout(),
            DEFAULT_CONNECT_TIMEOUT
        );
        assert_eq!(
            source("postgres://ro@a,b,c/relay?connect_timeout=3").open_timeout(),
            Duration::from_secs(9)
        );
        assert_eq!(
            source("hostaddr=10.0.0.1,10.0.0.2 user=ro connect_timeout=4").open_timeout(),
            Duration::from_secs(8)
        );
    }

    #[tokio::test]
    async fn tls_connector_loads_pem_root_certificates() {
        tls_connector(None).await.expect("platform store only");
        tls_connector(Some(Path::new(ROOT_CA)))
            .await
            .expect("the fixture root CA loads");

        let error = tls_connector(Some(Path::new(NOT_A_CERT)))
            .await
            .expect_err("SQL is not PEM");
        assert!(
            format!("{error:#}").contains("relay_seed.sql"),
            "the offending path is named: {error:#}"
        );

        let error = tls_connector(Some(Path::new("/nonexistent/relay-ca.pem")))
            .await
            .expect_err("missing file");
        let text = format!("{error:#}");
        assert!(
            text.contains("reading sslrootcert /nonexistent/relay-ca.pem"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn connect_fails_fast_on_bad_input() {
        let error = PostgresRelaySource::connect("definitely not a connection string")
            .await
            .expect_err("unparsable URL is rejected before any I/O");
        assert!(
            error
                .to_string()
                .contains("invalid Relay Postgres connection string"),
            "{error:#}"
        );

        // A libpq TLS URL parses; the unreadable root certificate is reported
        // before any I/O.
        let error = PostgresRelaySource::connect(
            "postgres://relay:pw@127.0.0.1:1/relay?sslmode=verify-full&sslrootcert=/nonexistent/relay-ca.pem",
        )
        .await
        .expect_err("a missing sslrootcert is a startup error");
        let text = format!("{error:#}");
        assert!(
            text.contains("reading sslrootcert /nonexistent/relay-ca.pem"),
            "{text}"
        );

        // Port 1 is closed on loopback: the connection is refused immediately
        // instead of surfacing on the first poll. With the fixture root CA a
        // libpq TLS string (key=value syntax here) gets as far as the socket.
        for url in [
            "postgres://relay:pw@127.0.0.1:1/relay?sslmode=disable&connect_timeout=2".to_owned(),
            format!(
                "host=127.0.0.1 port=1 user=relay password=pw dbname=relay \
                 sslmode=verify-full sslrootcert='{ROOT_CA}' connect_timeout=2"
            ),
        ] {
            let error = PostgresRelaySource::connect(&url)
                .await
                .expect_err("unreachable server is an error at connect time");
            let text = format!("{error:#}");
            assert!(text.contains("127.0.0.1:1/relay"), "{text}");
            assert!(!text.contains("pw@"), "password must not be logged: {text}");
            assert!(!text.contains("password=pw"), "{text}");
        }
    }

    /// `10.255.255.1` is not routable from a typical network: the SYN is
    /// dropped and only the timeout ends the attempt. Where the network
    /// answers with an ICMP unreachable instead, the failure is immediate;
    /// either way it must stay within the bound.
    #[tokio::test]
    async fn connect_times_out_on_a_black_hole_address() {
        let started = Instant::now();
        let error = PostgresRelaySource::connect(
            "postgres://relay:pw@10.255.255.1:5432/relay?sslmode=disable&connect_timeout=1",
        )
        .await
        .expect_err("a black-holed host cannot be connected to");
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(5),
            "took {elapsed:?}: {error:#}"
        );
        let text = format!("{error:#}");
        assert!(text.contains("10.255.255.1:5432/relay"), "{text}");
        assert!(!text.contains("pw@"), "password must not be logged: {text}");
    }
}
