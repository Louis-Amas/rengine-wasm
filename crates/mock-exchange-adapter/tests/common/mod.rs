//! Shared test harness: spin up a `MockExchange` + the rengine adapter, drain
//! events into a real `State` via a minimal replayer, and expose a few
//! strategy-friendly helpers (reading top book / open orders from state).

#![allow(dead_code)] // individual test binaries use only a subset of helpers

use anyhow::Result;
use mock_exchange::{
    client::ExchangeClient, types::ExchangeConfig, utils::get_available_port, MockExchange,
};
use mock_exchange_adapter::{MockExchangeAdapter, SubscriptionSpec};
use parking_lot::RwLock;
use rengine_types::{
    state::Action, Account, AccountId, BookKey, ExecutionResult, Instrument, InstrumentDetails,
    Mapping, MappingInner, MarketType, OrderInfo, OrderbookResults, State, Symbol, TopBookUpdate,
    Venue, VenueBookKey,
};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::{
    sync::mpsc,
    time::{sleep, timeout, Instant},
};

pub const VENUE: &str = "hyperliquid";
pub const ACCOUNT_ID: &str = "hotwallet";

pub fn build_eth_usdc_mapping() -> Mapping {
    let toml_str = format!(
        r#"
[instrument_mapping."{v}"."eth/usdc-spot"]
base = "eth"
quote = "usdc"
marketType = "spot"

[instrument_mapping."{v}"."eth/usdc-perp"]
base = "eth"
quote = "usdc"
marketType = "perp"

[token_mapping."{v}"]
ETH = "eth"
USDC = "usdc"
eth = "eth"
usdc = "usdc"
"#,
        v = VENUE
    );
    let inner: MappingInner = toml::from_str(&toml_str).expect("mapping parses");
    Mapping::new(inner)
}

pub fn spot_account() -> Account {
    Account {
        venue: Venue::from(VENUE),
        market_type: MarketType::Spot,
        account_id: AccountId::from(ACCOUNT_ID),
    }
}

pub fn perp_account() -> Account {
    Account {
        venue: Venue::from(VENUE),
        market_type: MarketType::Perp,
        account_id: AccountId::from(ACCOUNT_ID),
    }
}

pub fn spot_instrument() -> Instrument {
    Instrument::from("eth/usdc-spot")
}

pub fn perp_instrument() -> Instrument {
    Instrument::from("eth/usdc-perp")
}

pub fn spot_instrument_key() -> Instrument {
    // Rengine-side canonical key: "base/quote-market_type" after mapping.
    InstrumentDetails {
        base: Symbol::from("eth"),
        quote: Symbol::from("usdc"),
        market_type: MarketType::Spot,
    }
    .key()
}

pub fn perp_instrument_key() -> Instrument {
    InstrumentDetails {
        base: Symbol::from("eth"),
        quote: Symbol::from("usdc"),
        market_type: MarketType::Perp,
    }
    .key()
}

pub fn spot_book_key() -> BookKey {
    BookKey {
        account: spot_account(),
        instrument: spot_instrument_key(),
    }
}

pub fn perp_book_key() -> BookKey {
    BookKey {
        account: perp_account(),
        instrument: perp_instrument_key(),
    }
}

pub fn spot_venue_book_key() -> VenueBookKey {
    VenueBookKey {
        venue: Venue::from(VENUE),
        instrument: spot_instrument_key(),
    }
}

pub fn perp_venue_book_key() -> VenueBookKey {
    VenueBookKey {
        venue: Venue::from(VENUE),
        instrument: perp_instrument_key(),
    }
}

/// Replayer: mirrors `rengine_core::engine::Engine::handle_actions` for the
/// `Action` variants the adapter emits. Panics on anything unexpected so the
/// test fails loudly if we add a new action without teaching the replayer.
pub fn apply_action(state: &mut State, action: Action) {
    match action {
        Action::SetBalance(key, value) => {
            state.balances.insert(key, value);
        }
        Action::SetIndicator(key, value) => {
            state.indicators.insert(key, value);
        }
        Action::SetTopBook(key, book) => {
            state.book.insert(key, book);
        }
        Action::SetOpenOrder(book_key, id, open_order) => {
            state
                .open_orders
                .entry(book_key)
                .or_default()
                .insert(id, open_order.info);
        }
        Action::RemoveOpenOrder(book_key, id) => {
            if let Some(orders) = state.open_orders.get_mut(&book_key) {
                orders.remove(&id);
            }
        }
        Action::UpdateOpenOrder(book_key, id, size) => {
            if let Some(orders) = state.open_orders.get_mut(&book_key) {
                if let Some(order) = orders.get_mut(&id) {
                    order.size = size;
                }
            }
        }
        Action::SetPerpPosition(book_key, size) => {
            state.positions.insert(book_key, size);
        }
        Action::SetMarketSpec(key, spec) => {
            state.market_specs.insert(key, spec);
        }
        Action::RecordTrades(_) | Action::HandleExecutionResult(_) => {
            // Not directly observable in public State at this layer.
        }
        other => panic!("unexpected action variant: {other:?}"),
    }
}

pub async fn drain_for(
    rx: &mut mpsc::Receiver<Vec<Action>>,
    state: &Arc<RwLock<State>>,
    duration: Duration,
) -> Vec<Action> {
    let mut all = Vec::new();
    let deadline = Instant::now() + duration;
    loop {
        let remaining = match deadline.checked_duration_since(Instant::now()) {
            Some(d) if !d.is_zero() => d,
            _ => break,
        };
        match timeout(remaining, rx.recv()).await {
            Ok(Some(actions)) => {
                let mut state_guard = state.write();
                for action in &actions {
                    apply_action(&mut state_guard, action.clone());
                }
                all.extend(actions);
            }
            _ => break,
        }
    }
    all
}

pub struct Harness {
    pub exchange: MockExchange,
    pub client: ExchangeClient,
    pub adapter: Arc<MockExchangeAdapter>,
    pub state: Arc<RwLock<State>>,
    pub changes_rx: mpsc::Receiver<Vec<Action>>,
    pub mapping: Mapping,
}

impl Harness {
    /// Start a mock exchange + adapter harness subscribed to both the spot and
    /// perp views of the same (hyperliquid, hotwallet) account. Ready for
    /// strategy-level tests.
    pub async fn start() -> Result<Self> {
        let http_port = get_available_port();
        let ws_port = get_available_port();
        let exchange =
            MockExchange::new(http_port, ws_port, Some(ExchangeConfig::default())).await?;
        sleep(Duration::from_millis(100)).await;

        let client = ExchangeClient::new(format!("http://127.0.0.1:{http_port}"));
        let (changes_tx, changes_rx) = mpsc::channel::<Vec<Action>>(2048);
        let mapping = build_eth_usdc_mapping();
        let state: Arc<RwLock<State>> = Default::default();

        let subscriptions = vec![
            SubscriptionSpec {
                account: spot_account(),
                instruments: vec![spot_instrument()],
            },
            SubscriptionSpec {
                account: perp_account(),
                instruments: vec![perp_instrument()],
            },
        ];

        let adapter = Arc::new(
            MockExchangeAdapter::new(
                format!("http://127.0.0.1:{http_port}"),
                format!("ws://127.0.0.1:{ws_port}"),
                mapping.clone(),
                changes_tx,
                subscriptions,
            )
            .await?,
        );

        sleep(Duration::from_millis(200)).await;

        Ok(Self {
            exchange,
            client,
            adapter,
            state,
            changes_rx,
            mapping,
        })
    }

    pub async fn drain(&mut self, duration: Duration) -> Vec<Action> {
        drain_for(&mut self.changes_rx, &self.state, duration).await
    }

    pub async fn stop(mut self) {
        self.exchange.stop().await;
        self.adapter.ws_handle.abort();
    }

    /// Read a top-of-book snapshot from state (what the strategy's `get_book`
    /// effectively returns).
    pub fn read_top_book(&self, key: &VenueBookKey) -> Option<TopBookUpdate> {
        self.state.read().book.get(key).cloned()
    }

    /// Read open orders for a book_key (what `get_open_orders` returns).
    pub fn read_open_orders(&self, key: &BookKey) -> HashMap<String, OrderInfo> {
        self.state
            .read()
            .open_orders
            .get(key)
            .cloned()
            .unwrap_or_default()
    }
}

/// Count how many distinct orders the adapter reports as Resting for this batch
/// of actions. Handy for asserting that post_orders went through without errors.
pub fn count_resting_posts(actions: &[Action]) -> usize {
    use rengine_types::BulkPostStatus;
    actions
        .iter()
        .filter_map(|a| match a {
            Action::HandleExecutionResult(ExecutionResult::Orderbook(r)) => match &r.data {
                OrderbookResults::BulkPost(posts) => Some(posts),
                OrderbookResults::BulkCancel(_) => None,
            },
            _ => None,
        })
        .flat_map(|posts| posts.iter())
        .filter(|p| matches!(p.status, BulkPostStatus::Resting { .. }))
        .count()
}
