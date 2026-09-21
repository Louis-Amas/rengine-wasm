//! Read-only order snapshots for local observation without Kafka access.
//!
//! Rescan a fixed creation-time window, including entries, in one consistent
//! transaction. Advancing an updated_at watermark would lose late commits and
//! entries whose parent was not updated. This bounded mode is not a CDC log.
use crate::{
    config::ResolvedRelayConfig,
    kafka::decode::{decode, Row},
    source::{OrderEntryRow, OrderRow},
};
use anyhow::{ensure, Context, Result};
use chrono::{DateTime, Utc};
use rengine_config::{RelayMetadataConfig, RelayPostgresConfig};
use rengine_types::{
    relay::{Cursor, RelayAction},
    Timestamp,
};
use serde::{Deserialize, Serialize};
use smol_str::SmolStr;
use std::{collections::BTreeMap, time::Duration};
use tokio_postgres::IsolationLevel;

const WINDOW: &str = "relay:postgres:window";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservedOrder {
    pub order: OrderRow,
    pub entries: Vec<OrderEntryRow>,
}

#[derive(Serialize, Deserialize)]
struct Window {
    since: DateTime<Utc>,
    identity: String,
    chains: Vec<i64>,
}

pub struct PostgresSource {
    connection: RelayMetadataConfig,
    pub config: RelayPostgresConfig,
    window: Window,
    /// Startup must read the source successfully before the engine can start.
    pub initial: BTreeMap<String, ObservedOrder>,
    pub(crate) initial_at: Timestamp,
}

impl PostgresSource {
    pub async fn connect(
        config: &ResolvedRelayConfig,
        cursors: &BTreeMap<SmolStr, Cursor>,
    ) -> Result<Self> {
        tokio::time::timeout(
            Duration::from_secs(25),
            Self::connect_inner(config, cursors),
        )
        .await
        .context("PostgreSQL order bootstrap timed out")?
    }

    async fn connect_inner(
        config: &ResolvedRelayConfig,
        cursors: &BTreeMap<SmolStr, Cursor>,
    ) -> Result<Self> {
        let settings = config
            .postgres
            .clone()
            .context("missing [relay.postgres]")?;
        let pg: tokio_postgres::Config = config.metadata.database_url.parse()?;
        // No password, URL, or IAM token is written to the recovery store.
        let identity = format!(
            "{:?}/{:?}/{:?}/{:?}",
            pg.get_hosts(),
            pg.get_ports(),
            pg.get_dbname(),
            pg.get_user()
        );
        let chains = config.chain_ids();
        let window = if let Some(cursor) = cursors.get(WINDOW) {
            let saved: Window = serde_json::from_str(&cursor.value)
                .context("invalid PostgreSQL observation window")?;
            ensure!(
                saved.identity == identity && saved.chains == chains,
                "PostgreSQL database or chain selection changed; use a new DuckDB file"
            );
            saved
        } else {
            let (client, _driver) = crate::postgres_connection::connect(&config.metadata).await?;
            let now: DateTime<Utc> = client
                .query_one("SELECT clock_timestamp()", &[])
                .await?
                .try_get(0)?;
            Window {
                since: now - chrono::Duration::from_std(settings.initial_lookback)?,
                identity,
                chains,
            }
        };
        let mut source = Self {
            connection: config.metadata.clone(),
            config: settings,
            window,
            initial: BTreeMap::new(),
            initial_at: Timestamp::now(),
        };
        source.initial = source.snapshot().await?;
        Ok(source)
    }

    pub fn window_action(&self) -> Result<RelayAction> {
        Ok(crate::tracker::cursor_action(
            WINDOW,
            serde_json::to_string(&self.window)?,
        ))
    }

    pub async fn snapshot(&self) -> Result<BTreeMap<String, ObservedOrder>> {
        tokio::time::timeout(Duration::from_secs(25), self.read_snapshot())
            .await
            .context("PostgreSQL order poll timed out")?
    }

    async fn read_snapshot(&self) -> Result<BTreeMap<String, ObservedOrder>> {
        let (mut client, _driver) = crate::postgres_connection::connect(&self.connection).await?;
        let tx = client
            .build_transaction()
            .read_only(true)
            .isolation_level(IsolationLevel::RepeatableRead)
            .start()
            .await?;
        let mut rows = BTreeMap::new();
        let mut after_time: Option<DateTime<Utc>> = None;
        let mut after_id = String::new();
        let limit = self.config.page_size as i64;
        loop {
            // Fields and types verified against solver's existing migrations.
            // Cast enums through JSON, and fetch only the columns used by the decoder.
            let page = tx.query(r#"
                SELECT row_to_json(r)::jsonb AS data, r.created_at, r.request_id FROM (
                    SELECT request_id, status, origin_chain_id, destination_chain_id,
                           jsonb_build_object('data', jsonb_build_object(
                               'user', request_data->'data'->'user',
                               'recipient', request_data->'data'->'recipient'),
                               'sponsor', request_data->'sponsor') AS request_data,
                           jsonb_build_object('inTxs', CASE WHEN jsonb_typeof(fill_data->'inTxs') = 'array' THEN (
                                   SELECT COALESCE(jsonb_agg(CASE WHEN jsonb_typeof(item) = 'object'
                                       THEN jsonb_build_object('chainId', item->'chainId', 'hash', item->'hash',
                                           'status', item->'status', 'fee', item->'fee',
                                           'metadata', jsonb_build_object('refundLeg', item->'metadata'->'refundLeg'))
                                       ELSE item END ORDER BY ord), '[]'::jsonb)
                                   FROM jsonb_array_elements(fill_data->'inTxs') WITH ORDINALITY refs(item, ord)
                               ) ELSE fill_data->'inTxs' END, 'outTxs', CASE WHEN jsonb_typeof(fill_data->'outTxs') = 'array' THEN (
                                   SELECT COALESCE(jsonb_agg(CASE WHEN jsonb_typeof(item) = 'object'
                                       THEN jsonb_build_object('chainId', item->'chainId', 'hash', item->'hash',
                                           'status', item->'status', 'fee', item->'fee',
                                           'metadata', jsonb_build_object('refundLeg', item->'metadata'->'refundLeg'))
                                       ELSE item END ORDER BY ord), '[]'::jsonb)
                                   FROM jsonb_array_elements(fill_data->'outTxs') WITH ORDINALITY refs(item, ord)
                               ) ELSE fill_data->'outTxs' END,
                               'failReason', fill_data->'failReason', 'failedTxHash', fill_data->'failedTxHash',
                               'failedTxBlockNumber', fill_data->'failedTxBlockNumber',
                               'refundChainId', fill_data->'refundChainId',
                               'manualRefundReview', fill_data->'manualRefundReview') AS fill_data,
                           created_at, updated_at
                    FROM public.processed_requests
                    WHERE created_at >= $1
                      AND (origin_chain_id = ANY($2::bigint[]) OR destination_chain_id = ANY($2::bigint[]))
                      AND ($3::timestamptz IS NULL OR (created_at, request_id) > ($3, $4::text))
                    ORDER BY created_at, request_id LIMIT $5
                ) r ORDER BY r.created_at, r.request_id
            "#, &[&self.window.since, &self.window.chains, &after_time, &after_id, &limit]).await.context("reading processed_requests page")?;
            if page.is_empty() {
                break;
            }
            ensure!(rows.len() + page.len() <= self.config.max_orders,
                "PostgreSQL observation window exceeds max_orders; increase the limit or start a new DuckDB session with a smaller initial_lookback");
            let ids = page
                .iter()
                .map(|r| r.try_get::<_, String>("request_id"))
                .collect::<Result<Vec<_>, _>>()?;
            let mut entries: BTreeMap<String, Vec<OrderEntryRow>> = BTreeMap::new();
            for row in tx
                .query(
                    r#"
                SELECT row_to_json(e)::jsonb AS data FROM (
                    SELECT request_id, kind, chain_id, transaction_id, block, wallet, updated_at
                    FROM public.processed_request_entries WHERE request_id = ANY($1::text[])
                    ORDER BY request_id, transaction_id
                ) e
            "#,
                    &[&ids],
                )
                .await
                .context("reading processed_request_entries page")?
            {
                if let Row::Entry(entry) =
                    decode("processed_request_entries", &row.try_get("data")?)?
                {
                    entries
                        .entry(entry.request_id.clone())
                        .or_default()
                        .push(entry);
                }
            }
            for row in &page {
                if let Row::Order(order) = decode("processed_requests", &row.try_get("data")?)? {
                    let child_rows = entries.remove(&order.request_id).unwrap_or_default();
                    rows.insert(
                        order.request_id.clone(),
                        ObservedOrder {
                            order,
                            entries: child_rows,
                        },
                    );
                }
            }
            let last = page.last().expect("nonempty page");
            after_time = Some(last.try_get("created_at")?);
            after_id = last.try_get("request_id")?;
            if page.len() < self.config.page_size {
                break;
            }
        }
        tx.commit().await?;
        Ok(rows)
    }
}
