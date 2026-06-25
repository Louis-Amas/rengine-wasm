use anyhow::Result;
use rengine_interfaces::{
    db::MarketMetadataRepository, handle_balances, handle_trades, ExchangePrivateReader,
    PublicExchangeReader,
};
use rengine_non_wasm_types::ChangesTx;
use rengine_types::{Account, PrivateExchangePollingConfig, PublicExchangePollingConfig, Venue};
use std::{collections::HashMap, future::Future, sync::Arc, time::Duration};
use tokio::{
    task::{AbortHandle, JoinHandle},
    time,
};
use tracing::{error, info};

pub(crate) struct Exchanges {
    public_readers: HashMap<Venue, Arc<dyn PublicExchangeReader + Send + Sync + 'static>>,
    exchange_reader: HashMap<Account, Arc<dyn ExchangePrivateReader + Send + Sync + 'static>>,
    changes_tx: ChangesTx,
    private_handles: Vec<JoinHandle<()>>,
    /// Per-venue `AbortHandle`s for every task spawned as part of a public
    /// reader (polling tasks; WS/streamer handles are added by the engine).
    /// Keyed so we can tear down one venue without disturbing the others.
    public_venue_handles: HashMap<Venue, Vec<AbortHandle>>,
    /// Per-venue `JoinHandle`s for the public polling tasks. Held here (rather
    /// than dumped into the process-lifetime `private_handles` graveyard) so
    /// `stop_public_venue` can drop them on respawn instead of leaking one set
    /// per venue on every market-selection edit. Aborting is still driven by
    /// the matching `AbortHandle`s in `public_venue_handles`.
    public_venue_join_handles: HashMap<Venue, Vec<JoinHandle<()>>>,
}

impl Exchanges {
    pub(crate) fn new(changes_tx: ChangesTx) -> Self {
        Self {
            public_readers: Default::default(),
            exchange_reader: Default::default(),
            changes_tx,
            private_handles: Default::default(),
            public_venue_handles: Default::default(),
            public_venue_join_handles: Default::default(),
        }
    }

    /// Return the public reader for `venue` if one is currently registered.
    /// Used by the engine to drive on-demand `fetch_market_metadata` calls.
    pub(crate) fn public_reader(
        &self,
        venue: &Venue,
    ) -> Option<Arc<dyn PublicExchangeReader + Send + Sync + 'static>> {
        self.public_readers.get(venue).cloned()
    }

    pub(crate) fn stop(&self) {
        for handle in &self.private_handles {
            handle.abort();
        }
        for handles in self.public_venue_handles.values() {
            for h in handles {
                h.abort();
            }
        }
    }

    /// Abort every task registered under `venue` and drop its reader. Leaves
    /// other venues untouched. Used before re-spawning a public reader with
    /// a new subscription set.
    pub(crate) fn stop_public_venue(&mut self, venue: &Venue) {
        if let Some(handles) = self.public_venue_handles.remove(venue) {
            for h in handles {
                h.abort();
            }
        }
        // Drop the owning JoinHandles too — the tasks were just aborted above,
        // and keeping their handles around is exactly the per-respawn leak we
        // want to avoid.
        self.public_venue_join_handles.remove(venue);
        self.public_readers.remove(venue);
    }

    /// Track an additional `AbortHandle` (typically a WS or streamer task
    /// spawned outside of `register_public_exchange`) against `venue` so
    /// `stop_public_venue` can abort it.
    pub(crate) fn track_public_handle(&mut self, venue: Venue, handle: AbortHandle) {
        self.public_venue_handles
            .entry(venue)
            .or_default()
            .push(handle);
    }

    pub(crate) async fn register_public_exchange<E>(
        &mut self,
        venue: Venue,
        reader: Arc<E>,
        config: PublicExchangePollingConfig,
        metadata_repo: Option<Arc<dyn MarketMetadataRepository>>,
    ) where
        E: PublicExchangeReader + Send + Sync + 'static,
    {
        self.public_readers.insert(venue.clone(), reader.clone());
        let label_key = venue.to_string();

        let bucket = self.public_venue_handles.entry(venue.clone()).or_default();

        // Initial market-specs fetch, spawned off the crank instead of awaited
        // inline. Awaiting here stalled the whole engine for the HTTP
        // round-trip on every market-selection edit; the polling tasks below
        // are already spawned, so the one-shot init fetch follows suit. Tracked
        // via abort + join handles so `stop_public_venue` tears it down on
        // respawn.
        {
            let reader = reader.clone();
            let h = tokio::spawn(async move {
                if let Err(err) = reader.fetch_market_specs().await {
                    error!("failed to fetch market specs on init: {err:?}");
                }
            });
            bucket.push(h.abort_handle());
            self.public_venue_join_handles
                .entry(venue.clone())
                .or_default()
                .push(h);
        }

        let bucket = self.public_venue_handles.entry(venue.clone()).or_default();

        if let Some(interval) = config.fetch_book_interval {
            let h = Self::spawn_polling_task(label_key.clone(), "fetch_book", interval, {
                let reader = reader.clone();
                move || {
                    let reader = reader.clone();
                    async move { reader.fetch_book().await }
                }
            });
            bucket.push(h.abort_handle());
            // Keep the JoinHandle alive (so the task isn't detached-dropped)
            // but per-venue, so `stop_public_venue` can drop it on respawn.
            self.public_venue_join_handles
                .entry(venue.clone())
                .or_default()
                .push(h);
        }

        if let Some(interval) = config.fetch_funding_interval {
            let h = Self::spawn_polling_task(label_key.clone(), "fetch_funding", interval, {
                let reader = reader.clone();
                move || {
                    let reader = reader.clone();
                    async move { reader.fetch_funding().await }
                }
            });
            bucket.push(h.abort_handle());
            self.public_venue_join_handles
                .entry(venue.clone())
                .or_default()
                .push(h);
        }

        if let Some(repo) = metadata_repo {
            // One-shot metadata fetch at registration so the DB is populated
            // well before the first scheduled poll fires (the default interval
            // is several minutes). Spawned rather than awaited so it doesn't
            // stall the crank; the polling task below still skips its first
            // immediate tick, which this seed covers.
            {
                let reader = reader.clone();
                let repo = repo.clone();
                let venue_dbg = venue.clone();
                let h = tokio::spawn(async move {
                    match reader.fetch_market_metadata().await {
                        Ok(rows) if rows.is_empty() => {}
                        Ok(rows) => {
                            let count = rows.len();
                            if let Err(err) = repo.upsert_market_metadata(rows).await {
                                error!(venue = %venue_dbg, ?err, "initial market_metadata upsert failed");
                            } else {
                                info!(venue = %venue_dbg, count, "market_metadata seeded");
                            }
                        }
                        Err(err) => {
                            error!(venue = %venue_dbg, ?err, "initial fetch_market_metadata failed")
                        }
                    }
                });
                bucket.push(h.abort_handle());
                self.public_venue_join_handles
                    .entry(venue.clone())
                    .or_default()
                    .push(h);
            }

            if let Some(interval) = config.fetch_market_metadata_interval {
                let h = Self::spawn_metadata_polling_task(
                    label_key,
                    venue.clone(),
                    interval,
                    reader,
                    repo,
                );
                bucket.push(h.abort_handle());
                self.public_venue_join_handles
                    .entry(venue)
                    .or_default()
                    .push(h);
            }
        }
    }

    fn spawn_metadata_polling_task<E>(
        label_key: String,
        venue: Venue,
        interval: Duration,
        reader: Arc<E>,
        repo: Arc<dyn MarketMetadataRepository>,
    ) -> JoinHandle<()>
    where
        E: PublicExchangeReader + Send + Sync + 'static,
    {
        info!("[{label_key}] fetch_market_metadata initialized with interval {interval:?}");
        tokio::spawn(async move {
            let mut ticker = time::interval(interval);
            // We already did the initial fetch synchronously in
            // `register_public_exchange`, so skip the first immediate
            // tick (tokio::time::interval fires one right away).
            ticker.tick().await;
            loop {
                ticker.tick().await;
                match reader.fetch_market_metadata().await {
                    Ok(rows) if rows.is_empty() => {}
                    Ok(rows) => {
                        if let Err(err) = repo.upsert_market_metadata(rows).await {
                            error!(
                                venue = %venue,
                                ?err,
                                "failed to upsert market_metadata"
                            );
                        }
                    }
                    Err(err) => error!(
                        venue = %venue,
                        ?err,
                        "fetch_market_metadata failed"
                    ),
                }
            }
        })
    }

    pub(crate) fn register_private_exchange<E>(
        &mut self,
        account: Account,
        reader: Arc<E>,
        config: PrivateExchangePollingConfig,
    ) where
        E: ExchangePrivateReader + Send + Sync + 'static,
    {
        let label_key = account.to_string();
        self.exchange_reader.insert(account, reader.clone());
        let tx = self.changes_tx.clone();

        if let Some(interval) = config.fetch_open_orders_interval {
            self.private_handles.push(Self::spawn_polling_task(
                label_key.clone(),
                "fetch_open_orders",
                interval,
                {
                    let reader = reader.clone();
                    move || {
                        let reader = reader.clone();
                        async move { reader.fetch_open_orders().await }
                    }
                },
            ));
        }

        if let Some(interval) = config.fetch_positions_interval {
            self.private_handles.push(Self::spawn_polling_task(
                label_key.clone(),
                "fetch_positions",
                interval,
                {
                    let reader = reader.clone();
                    move || {
                        let reader = reader.clone();
                        async move { reader.fetch_positions().await }
                    }
                },
            ));
        }

        if let Some(interval) = config.fetch_balances_interval {
            self.private_handles
                .push(Self::spawn_polling_task_with_handler(
                    label_key.clone(),
                    "fetch_balances",
                    interval,
                    {
                        let reader = reader.clone();
                        move || {
                            let reader = reader.clone();
                            async move { reader.fetch_balances().await }
                        }
                    },
                    handle_balances,
                    tx.clone(),
                ));
        }

        if let Some(interval) = config.fetch_trades_interval {
            self.private_handles
                .push(Self::spawn_polling_task_with_handler(
                    label_key,
                    "fetch_trades",
                    interval,
                    {
                        let reader = reader;
                        move || {
                            let reader = reader.clone();
                            async move { reader.fetch_trades().await }
                        }
                    },
                    handle_trades,
                    tx,
                ));
        }
    }

    fn spawn_polling_task<F, Fut>(
        label_key: String,
        label: &'static str,
        interval: Duration,
        mut f: F,
    ) -> JoinHandle<()>
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        info!("[{label_key}] {label} initialized with interval {interval:?}");
        tokio::spawn(async move {
            let mut ticker = time::interval(interval);
            loop {
                ticker.tick().await;
                if let Err(err) = f().await {
                    error!("[{label_key}] {label} error: {err:?}");
                }
            }
        })
    }

    fn spawn_polling_task_with_handler<T, F, Fut, H>(
        label_key: String,
        label: &'static str,
        interval: Duration,
        mut f: F,
        handler: H,
        changes_tx: ChangesTx,
    ) -> JoinHandle<()>
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
        H: Fn(&ChangesTx, T) + Send + Sync + 'static,
        T: Send + 'static,
    {
        info!("[{label_key}] {label} initialized with interval {interval:?}");
        tokio::spawn(async move {
            let mut ticker = time::interval(interval);
            loop {
                ticker.tick().await;
                match f().await {
                    Ok(value) => handler(&changes_tx, value),
                    Err(err) => error!("[{label_key}] {label} error: {err:?}"),
                }
            }
        })
    }
}
