//! L2 order book tracker for Binance Spot.
//!
//! Binance publishes `<symbol>@depth@100ms` diffs on the WebSocket. Each
//! diff carries a monotonic window `[U, u]` of update ids. To build a
//! consistent local book we follow the official protocol:
//!
//!   1. Subscribe to the diff stream and buffer every event.
//!   2. Fetch a REST depth snapshot with its own `lastUpdateId = S`.
//!   3. Drop buffered events with `u <= S`.
//!   4. The first applied diff must satisfy `U <= S + 1 <= u`; if not, the
//!      snapshot is stale and we retry.
//!   5. Each subsequent diff must satisfy `U == prev_u + 1`. A gap means
//!      we lost messages and must re-snapshot.
//!
//! On every applied diff the tracker materialises a trimmed [`OrderBook`]
//! (top `max_depth` levels, best-first) and publishes it through the
//! [`L2DepthRegistry`] watch channel.

use crate::public::{http::HttpClient, types::DepthUpdate};
use anyhow::Result;
use chrono::Utc;
use rengine_non_wasm_types::L2DepthRegistry;
use rengine_types::{Level, OrderBook, VenueBookKey};
use rust_decimal::Decimal;
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::{mpsc::UnboundedReceiver, watch},
    time::{sleep, timeout, Instant as TokioInstant},
};
use tracing::{debug, info, warn};

/// REST snapshot depth. 1000 is the max Binance allows without a weight
/// penalty large enough to matter for the handful of markets we track.
const SNAPSHOT_LIMIT: u32 = 1000;

/// How long to let diffs accumulate before the first snapshot attempt —
/// ensures at least one diff is in the buffer so we can satisfy the
/// `U <= S + 1 <= u` continuity check.
const INITIAL_BUFFER_WAIT: Duration = Duration::from_secs(2);

/// Book state for one market. Bids/asks are stored as `BTreeMap<price, size>`
/// so we can efficiently find the N best levels on each update.
#[derive(Default)]
struct BookState {
    bids: BTreeMap<Decimal, Decimal>,
    asks: BTreeMap<Decimal, Decimal>,
    last_update_id: u64,
}

impl BookState {
    fn apply(&mut self, bids: &[[Decimal; 2]], asks: &[[Decimal; 2]]) {
        for [price, size] in bids {
            if size.is_zero() {
                self.bids.remove(price);
            } else {
                self.bids.insert(*price, *size);
            }
        }
        for [price, size] in asks {
            if size.is_zero() {
                self.asks.remove(price);
            } else {
                self.asks.insert(*price, *size);
            }
        }
    }

    fn snapshot(&self, max_depth: usize, sequence: u64) -> OrderBook {
        let bids: Vec<Level> = self
            .bids
            .iter()
            .rev()
            .take(max_depth)
            .map(|(price, size)| Level {
                price: *price,
                size: *size,
            })
            .collect();
        let asks: Vec<Level> = self
            .asks
            .iter()
            .take(max_depth)
            .map(|(price, size)| Level {
                price: *price,
                size: *size,
            })
            .collect();
        OrderBook {
            bids,
            asks,
            sequence,
            received_at_ms: Utc::now().timestamp_millis() as u64,
        }
    }
}

/// Drive the book tracker for one market until the incoming stream ends.
///
/// `symbol_on_wire` is the uppercase native Binance symbol (`"ETHUSDT"`) —
/// used for the REST snapshot and for filtering stream events. `venue_key`
/// is what the engine sees and is what the [`L2DepthRegistry`] keys on.
pub async fn run_book_tracker(
    http: HttpClient,
    symbol_on_wire: String,
    venue_key: VenueBookKey,
    l2_registry: Arc<L2DepthRegistry>,
    mut diffs: UnboundedReceiver<DepthUpdate>,
) -> Result<()> {
    let max_depth = l2_registry.max_depth();
    let sender = l2_registry.get_sender(venue_key.clone());

    loop {
        // Buffer a short window of diffs so the first snapshot has
        // something to line up against. Without this we'd race the
        // snapshot against the first diff.
        let mut buffer: VecDeque<DepthUpdate> = VecDeque::new();
        let buffer_deadline = TokioInstant::now() + INITIAL_BUFFER_WAIT;
        while TokioInstant::now() < buffer_deadline {
            let remaining = buffer_deadline.saturating_duration_since(TokioInstant::now());
            match timeout(remaining, diffs.recv()).await {
                Ok(Some(diff)) => buffer.push_back(diff),
                Ok(None) => return Ok(()),
                Err(_) => break,
            }
        }

        let snapshot = match http.depth(&symbol_on_wire, SNAPSHOT_LIMIT).await {
            Ok(s) => s,
            Err(err) => {
                warn!(%symbol_on_wire, ?err, "failed to fetch L2 snapshot, retrying");
                sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        let s = snapshot.last_update_id;

        // Seed state from the REST snapshot.
        let mut state = BookState {
            last_update_id: s,
            ..Default::default()
        };
        for [price, size] in snapshot.bids {
            if !size.is_zero() {
                state.bids.insert(price, size);
            }
        }
        for [price, size] in snapshot.asks {
            if !size.is_zero() {
                state.asks.insert(price, size);
            }
        }

        // Skip diffs entirely older than the snapshot, pulling from the
        // buffer first and then from the live channel. The WS stream often
        // trails the REST snapshot by a handful of updates, so the bridging
        // diff may still be queued behind stale ones. Spot rule is
        // `U <= S + 1 <= u`, so anything with `u <= s` is stale.
        let first = loop {
            let candidate = match buffer.pop_front() {
                Some(d) => d,
                None => match diffs.recv().await {
                    Some(d) => d,
                    None => return Ok(()),
                },
            };
            if candidate.last_update_id <= s {
                continue;
            }
            break candidate;
        };

        if !(first.first_update_id <= s + 1 && s < first.last_update_id) {
            warn!(
                %symbol_on_wire,
                snap = s,
                first_u = first.first_update_id,
                first_last = first.last_update_id,
                "snapshot does not align with diffs, resyncing"
            );
            continue;
        }

        state.apply(&first.bids, &first.asks);
        state.last_update_id = first.last_update_id;
        let mut sequence: u64 = 1;
        let _ = sender.send(state.snapshot(max_depth, sequence));
        debug!(%symbol_on_wire, "L2 book primed from snapshot id {s}");

        let result = pump_diffs(
            &mut state,
            &mut buffer,
            &mut diffs,
            &sender,
            max_depth,
            &mut sequence,
            &symbol_on_wire,
        )
        .await;

        match result {
            PumpOutcome::Closed => return Ok(()),
            PumpOutcome::Gap => {
                info!(%symbol_on_wire, "detected diff gap, resyncing book");
            }
        }
    }
}

enum PumpOutcome {
    /// Upstream diff channel closed — shut the tracker down cleanly.
    Closed,
    /// Lost a diff in the sequence — caller should re-snapshot.
    Gap,
}

async fn pump_diffs(
    state: &mut BookState,
    buffer: &mut VecDeque<DepthUpdate>,
    diffs: &mut UnboundedReceiver<DepthUpdate>,
    sender: &watch::Sender<OrderBook>,
    max_depth: usize,
    sequence: &mut u64,
    symbol_on_wire: &str,
) -> PumpOutcome {
    // Drain any remaining buffered diffs before consuming fresh ones.
    loop {
        let diff = match buffer.pop_front() {
            Some(d) => d,
            None => match diffs.recv().await {
                Some(d) => d,
                None => return PumpOutcome::Closed,
            },
        };

        if diff.last_update_id <= state.last_update_id {
            continue;
        }
        if diff.first_update_id != state.last_update_id + 1 {
            warn!(
                %symbol_on_wire,
                expected = state.last_update_id + 1,
                got_first = diff.first_update_id,
                got_last = diff.last_update_id,
                "diff continuity broken"
            );
            return PumpOutcome::Gap;
        }

        state.apply(&diff.bids, &diff.asks);
        state.last_update_id = diff.last_update_id;
        *sequence += 1;
        if sender.send(state.snapshot(max_depth, *sequence)).is_err() {
            // No more subscribers — not fatal, but log and keep pumping so
            // state stays fresh for future subscribers.
            debug!(%symbol_on_wire, "no L2 subscribers, continuing to maintain state");
        }
    }
}
