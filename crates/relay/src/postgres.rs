//! Read-only order snapshots for local observation without Kafka access.
//!
//! Read bounded pages of parent/entry updates plus a rotating historical sweep.
//! Both positions are persisted after delivery. The sweep catches commits with
//! old timestamps that a timestamp watermark alone would miss. This is not CDC.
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
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};
use tokio_postgres::IsolationLevel;

const WINDOW: &str = "relay:postgres:window";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservedOrder {
    pub order: OrderRow,
    pub entries: Vec<OrderEntryRow>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Window {
    since: DateTime<Utc>,
    identity: String,
    chains: Vec<i64>,
    #[serde(default)]
    progress: Option<Progress>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Position {
    at: DateTime<Utc>,
    id: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct Progress {
    changes_from: DateTime<Utc>,
    changes_through: DateTime<Utc>,
    changes_after: Option<Position>,
    sweep_through: DateTime<Utc>,
    sweep_after: Option<Position>,
    sweep_completed_at: Option<DateTime<Utc>>,
}

pub struct PostgresSource {
    connection: RelayMetadataConfig,
    pub config: RelayPostgresConfig,
    window: Window,
    /// Startup must read the source successfully before the engine can start.
    pub initial: BTreeMap<String, ObservedOrder>,
    pub(crate) initial_at: Timestamp,
    pub(crate) replayed: BTreeSet<String>,
}

impl PostgresSource {
    pub async fn connect(
        config: &ResolvedRelayConfig,
        cursors: &BTreeMap<SmolStr, Cursor>,
    ) -> Result<Self> {
        tokio::time::timeout(
            config
                .postgres
                .as_ref()
                .map_or(Duration::from_secs(25), |pg| pg.snapshot_timeout)
                + Duration::from_secs(10),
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
                progress: None,
            }
        };
        let mut source = Self {
            connection: config.metadata.clone(),
            config: settings,
            window,
            initial: BTreeMap::new(),
            initial_at: Timestamp::now(),
            replayed: BTreeSet::new(),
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

    pub(crate) fn caught_up(&self) -> bool {
        self.window
            .progress
            .as_ref()
            .is_some_and(|p| {
                p.changes_after.is_none()
                    && Utc::now().signed_duration_since(p.changes_through)
                        <= chrono::Duration::seconds(15)
            })
    }

    pub async fn snapshot(&mut self) -> Result<BTreeMap<String, ObservedOrder>> {
        let result = rengine_metrics::observe("relay|postgres|snapshot", async {
            tokio::time::timeout(self.config.snapshot_timeout, self.read_snapshot())
                .await
                .context("PostgreSQL order poll timed out")?
        })
        .await;
        if let Ok(rows) = &result {
            rengine_metrics::counters::set_gauge(
                "relay|postgres|snapshot_orders",
                rows.len() as u64,
            );
        }
        result
    }

    async fn read_snapshot(&mut self) -> Result<BTreeMap<String, ObservedOrder>> {
        let (mut client, _driver) = crate::postgres_connection::connect(&self.connection).await?;
        let tx = client
            .build_transaction()
            .read_only(true)
            .isolation_level(IsolationLevel::RepeatableRead)
            .start()
            .await?;
        // Fix both scans to the same read-only snapshot. A frozen upper bound
        // lets a bounded delta page make progress even while new writes arrive.
        let now: DateTime<Utc> = tx
            .query_one("SELECT transaction_timestamp()", &[])
            .await?
            .get(0);
        let mut progress = self.window.progress.clone().unwrap_or(Progress {
            changes_from: now - chrono::Duration::seconds(10),
            changes_through: now,
            changes_after: None,
            sweep_through: now,
            sweep_after: None,
            sweep_completed_at: None,
        });
        if progress.changes_after.is_none() {
            progress.changes_through =
                now.min(progress.changes_from + chrono::Duration::seconds(60));
        }
        if progress.sweep_after.is_none() {
            progress.sweep_through = now;
        }
        let after_time = progress.changes_after.as_ref().map(|p| p.at);
        let after_id = progress
            .changes_after
            .as_ref()
            .map_or("", |p| p.id.as_str());
        let limit = self
            .config
            .page_size
            .min(self.config.max_orders.div_ceil(2)) as i64;
        let query_started = std::time::Instant::now();
        let changed = tx.query(r#"
            SELECT max(changed_at) AS changed_at, request_id FROM (
                SELECT updated_at AS changed_at, request_id FROM public.processed_requests
                WHERE updated_at >= $1 AND updated_at <= $2 AND created_at >= $3
                  AND (origin_chain_id = ANY($4::bigint[]) OR destination_chain_id = ANY($4::bigint[]))
                  AND ($5::timestamptz IS NULL OR (updated_at,request_id) > ($5,$6::text))
                UNION
                SELECT e.updated_at AS changed_at, e.request_id
                FROM public.processed_request_entries e
                JOIN public.processed_requests r ON r.request_id=e.request_id
                WHERE e.updated_at >= $1 AND e.updated_at <= $2 AND r.created_at >= $3
                  AND (r.origin_chain_id = ANY($4::bigint[]) OR r.destination_chain_id = ANY($4::bigint[]))
                  AND ($5::timestamptz IS NULL OR (e.updated_at,e.request_id) > ($5,$6::text))
            ) changes GROUP BY request_id ORDER BY changed_at,request_id LIMIT $7
        "#, &[&progress.changes_from,&progress.changes_through,&self.window.since,
            &self.window.chains,&after_time,&after_id,&limit]).await.context("reading order and entry changes")?;
        rengine_metrics::latencies::record_latency("relay|postgres|changes_query", query_started);
        let mut ids = BTreeSet::new();
        for row in &changed {
            ids.insert(row.try_get::<_, String>("request_id")?);
        }
        if changed.len() == limit as usize {
            let last = changed.last().expect("nonempty change page");
            progress.changes_after = Some(Position {
                at: last.try_get("changed_at")?,
                id: last.try_get("request_id")?,
            });
        } else {
            // Overlap covers ordinary commit/snapshot races. The rotating sweep
            // provides eventual recovery even for transactions older than this.
            progress.changes_from = progress.changes_through - chrono::Duration::seconds(10);
            progress.changes_after = None;
        }
        let after_time = progress.sweep_after.as_ref().map(|p| p.at);
        let after_id = progress.sweep_after.as_ref().map_or("", |p| p.id.as_str());
        // Use spare projection capacity for replay so ordinary polls fetch
        // one order/entry page. Always reserve at least one replay candidate
        // under sustained change traffic; historical recovery must progress.
        let sweep_limit = (self.config.max_orders.saturating_sub(ids.len()))
            .min((limit as usize).saturating_sub(ids.len()).max(1)) as i64;
        let query_started = std::time::Instant::now();
        let sweep = tx
            .query(
                r#"
            SELECT created_at,request_id FROM public.processed_requests
            WHERE created_at >= $1 AND created_at <= $2
              AND (origin_chain_id=ANY($3::bigint[]) OR destination_chain_id=ANY($3::bigint[]))
              AND ($4::timestamptz IS NULL OR (created_at,request_id)>($4,$5::text))
            ORDER BY created_at,request_id LIMIT $6
        "#,
                &[
                    &self.window.since,
                    &progress.sweep_through,
                    &self.window.chains,
                    &after_time,
                    &after_id,
                    &sweep_limit,
                ],
            )
            .await
            .context("reading historical order sweep")?;
        rengine_metrics::latencies::record_latency("relay|postgres|sweep_query", query_started);
        let mut replayed = BTreeSet::new();
        for row in &sweep {
            let id = row.try_get::<_, String>("request_id")?;
            if ids.insert(id.clone()) {
                replayed.insert(id);
            }
        }
        if sweep_limit > 0 {
            if sweep.len() == sweep_limit as usize {
                let last = sweep.last().expect("nonempty sweep page");
                progress.sweep_after = Some(Position {
                    at: last.try_get("created_at")?,
                    id: last.try_get("request_id")?,
                });
            } else {
                progress.sweep_after = None;
                progress.sweep_completed_at = Some(now);
            }
        }
        let ids: Vec<_> = ids.into_iter().collect();
        let mut rows = BTreeMap::new();
        for selected in ids.chunks(self.config.page_size) {
            // Fields and types verified against solver's existing migrations.
            // Cast enums through JSON, and fetch only the columns used by the decoder.
            let query_started = std::time::Instant::now();
            let page = tx.query(r#"
                SELECT row_to_json(r)::jsonb AS data, r.request_id FROM (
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
                    WHERE request_id = ANY($1::text[])
                    ORDER BY request_id
                ) r ORDER BY r.request_id
            "#, &[&selected]).await.context("reading processed_requests page")?;
            rengine_metrics::latencies::record_latency(
                "relay|postgres|orders_query",
                query_started,
            );
            rengine_metrics::counters::add_counter(
                "relay|postgres|order_rows_read",
                page.len() as u64,
            );
            ensure!(
                rows.len() + page.len() <= self.config.max_orders,
                "PostgreSQL incremental batch exceeds max_orders"
            );
            let ids = page
                .iter()
                .map(|r| r.try_get::<_, String>("request_id"))
                .collect::<Result<Vec<_>, _>>()?;
            let mut entries: BTreeMap<String, Vec<OrderEntryRow>> = BTreeMap::new();
            let query_started = std::time::Instant::now();
            let entry_rows = tx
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
                .context("reading processed_request_entries page")?;
            rengine_metrics::latencies::record_latency(
                "relay|postgres|entries_query",
                query_started,
            );
            rengine_metrics::counters::add_counter(
                "relay|postgres|entry_rows_read",
                entry_rows.len() as u64,
            );
            let decode_started = std::time::Instant::now();
            for row in entry_rows {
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
            rengine_metrics::latencies::record_latency("relay|postgres|decode", decode_started);
        }
        tx.commit().await?;
        rengine_metrics::counters::set_gauge(
            "relay|postgres|change_candidates",
            changed.len() as u64,
        );
        rengine_metrics::counters::set_gauge("relay|postgres|sweep_candidates", sweep.len() as u64);
        rengine_metrics::counters::set_gauge(
            "relay|postgres|catching_up",
            u64::from(progress.changes_after.is_some()
                || Utc::now().signed_duration_since(progress.changes_through)
                    > chrono::Duration::seconds(15)),
        );
        rengine_metrics::counters::set_gauge(
            "relay|postgres|change_lag_ms",
            (Utc::now() - progress.changes_after.as_ref().map_or(progress.changes_through, |p| p.at))
                .num_milliseconds().max(0) as u64,
        );
        if let Some(at) = progress.sweep_completed_at {
            rengine_metrics::counters::set_gauge(
                "relay|postgres|sweep_completed_unix_ms",
                at.timestamp_millis().max(0) as u64,
            );
        }
        // No progress is exposed on query/decode/commit failure. The tracker
        // appends window_action AFTER all corresponding order actions.
        self.window.progress = Some(progress);
        self.replayed = replayed;
        Ok(rows)
    }
}
