//! rengine's own Relay fleet: two fresh anvil chains, our own token pair, one
//! Postgres snapshot, a solver simulator that writes the Relay rows the real
//! solver would write, and the real engine with `[relay]` enabled.
//!
//! Nothing here depends on the Solver repository, prod data or public RPCs.

use alloy::{
    network::{EthereumWallet, TransactionBuilder},
    node_bindings::{Anvil, AnvilInstance},
    primitives::{Address as EvmAddress, U256},
    providers::{ext::AnvilApi, DynProvider, Provider, ProviderBuilder},
    rpc::types::{TransactionReceipt, TransactionRequest},
    signers::local::PrivateKeySigner,
};
use anyhow::{anyhow, bail, Context, Result};
use evm::test_utils::{deploy_erc20_mock, deploy_multicall3};
use evm_types::erc20::ERC20Mock;
use mock_exchange::utils::get_available_port;
use parking_lot::RwLock;
use rengine_config::{Config, DbConfig, EvmReaderConfig, RelayChainConfig, RelayConfig, TraceMode};
use rengine_core::Engine;
use rengine_types::{
    relay::{Address, AssetId, HoldingKey, RawUnits, VmKind},
    State,
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    env,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use testcontainers::{
    core::{ContainerPort, IntoContainerPort, WaitFor},
    runners::AsyncRunner,
    ContainerAsync, GenericImage, ImageExt,
};
use tokio::{
    sync::{broadcast, oneshot},
    task::JoinHandle,
    time::{sleep, timeout},
};
use tokio_postgres::{Client, NoTls};

pub(crate) const CHAIN_A: u64 = 31337;
pub(crate) const CHAIN_B: u64 = 31338;
pub(crate) const VENUE_A: &str = "fleet-a";
pub(crate) const VENUE_B: &str = "fleet-b";
/// Deterministic deploy addresses (anvil account 0, nonces 0/1/2).
pub(crate) const MULTICALL: &str = "0x5fbdb2315678afecb367f032d93f642f64180aa3";
pub(crate) const TOKEN18: &str = "0xe7f1725e7734ce288f8367e1bb143e90bb3f0512";
pub(crate) const TOKEN6: &str = "0x9fe46736679d2d9a65f0992f2272de9f3c7fa6e0";

const SNAPSHOT: &str = include_str!("../../fixtures/relay_fleet_snapshot.sql");
const IMAGE_ENV: &str = "RELAY_TEST_PG_IMAGE";
const DEFAULT_IMAGE: &str = "postgres:16-alpine";

/// Wallet roles on both chains (anvil's deterministic accounts).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    /// Tracked solver wallet (account 0, deployer, holds the token supply).
    Solver,
    /// Second tracked solver wallet (account 2).
    Solver2,
    /// Untracked user (account 1).
    User,
    /// Untracked app-fee recipient (account 3).
    Recipient,
}

impl Role {
    const fn index(self) -> usize {
        match self {
            Self::Solver => 0,
            Self::User => 1,
            Self::Solver2 => 2,
            Self::Recipient => 3,
        }
    }
}

pub(crate) struct Chain {
    pub(crate) venue: &'static str,
    pub(crate) chain_id: u64,
    /// Keeps the node alive for the lifetime of the chain.
    _anvil: AnvilInstance,
    pub(crate) http: String,
    pub(crate) ws: String,
    providers: HashMap<usize, DynProvider>,
    addresses: Vec<EvmAddress>,
    pub(crate) multicall: EvmAddress,
    pub(crate) token18: EvmAddress,
    pub(crate) token6: EvmAddress,
}

fn anvil_binary() -> PathBuf {
    if let Ok(path) = env::var("FOUNDRY_BIN") {
        return Path::new(&path).join("anvil");
    }
    if let Some(home) = env::var_os("HOME") {
        let candidate = Path::new(&home).join(".foundry/bin/anvil");
        if candidate.exists() {
            return candidate;
        }
    }
    PathBuf::from("anvil")
}

impl Chain {
    pub(crate) async fn start(venue: &'static str, chain_id: u64) -> Result<Self> {
        let port = get_available_port();
        let anvil = Anvil::new()
            .path(anvil_binary())
            .port(port)
            .chain_id(chain_id)
            .arg("--block-time")
            .arg("1")
            .try_spawn()
            .with_context(|| format!("spawning anvil for {venue} (chain {chain_id})"))?;
        let http = anvil.endpoint();
        let ws = anvil.ws_endpoint();
        let addresses = anvil.addresses().to_vec();
        let mut providers = HashMap::new();
        for (index, key) in anvil.keys().iter().enumerate().take(4) {
            let signer: PrivateKeySigner = key.clone().into();
            let wallet = EthereumWallet::from(signer);
            let provider = ProviderBuilder::new()
                .wallet(wallet)
                .connect_http(http.parse()?)
                .erased();
            providers.insert(index, provider);
        }
        let deployer = providers
            .get(&0)
            .ok_or_else(|| anyhow!("no deployer provider"))?;
        let multicall = deploy_multicall3(deployer).await?;
        let token18 = deploy_erc20_mock(deployer).await?;
        let token6 = deploy_erc20_mock(deployer).await?;
        let expected = [
            (multicall, MULTICALL, "multicall3"),
            (token18, TOKEN18, "token18"),
            (token6, TOKEN6, "token6"),
        ];
        for (actual, wanted, what) in expected {
            let wanted: EvmAddress = wanted.parse()?;
            if actual != wanted {
                bail!("{what} deployed at {actual}, snapshot expects {wanted}");
            }
        }
        Ok(Self {
            venue,
            chain_id,
            _anvil: anvil,
            http,
            ws,
            providers,
            addresses,
            multicall,
            token18,
            token6,
        })
    }

    pub(crate) fn provider(&self, role: Role) -> DynProvider {
        self.providers[&role.index()].clone()
    }

    pub(crate) fn address(&self, role: Role) -> EvmAddress {
        self.addresses[role.index()]
    }

    pub(crate) fn relay_address(&self, role: Role) -> Address {
        Address::evm(&self.address(role).to_string()).expect("anvil address")
    }

    pub(crate) const fn native(&self) -> AssetId {
        AssetId::native(self.chain_id)
    }

    pub(crate) fn asset(&self, token: EvmAddress) -> AssetId {
        AssetId::token(
            self.chain_id,
            Address::evm(&token.to_string()).expect("token"),
        )
    }

    pub(crate) fn holding(&self, role: Role, asset: AssetId) -> HoldingKey {
        HoldingKey {
            wallet: self.relay_address(role),
            asset,
        }
    }

    /// Native transfer `from → to`, mined.
    pub(crate) async fn send_native(
        &self,
        from: Role,
        to: Role,
        wei: U256,
    ) -> Result<TransactionReceipt> {
        let provider = self.provider(from);
        let tx = TransactionRequest::default()
            .with_to(self.address(to))
            .with_value(wei);
        let receipt = provider
            .send_transaction(tx)
            .await?
            .get_receipt()
            .await
            .context("native transfer receipt")?;
        Ok(receipt)
    }

    /// ERC-20 transfer `from → to`, mined.
    pub(crate) async fn send_token(
        &self,
        token: EvmAddress,
        from: Role,
        to: Role,
        amount: U256,
    ) -> Result<TransactionReceipt> {
        let contract = ERC20Mock::new(token, self.provider(from));
        let receipt = contract
            .transfer(self.address(to), amount)
            .send()
            .await?
            .get_receipt()
            .await
            .context("token transfer receipt")?;
        Ok(receipt)
    }

    /// An ERC-20 transfer that reverts on chain (amount above balance) with
    /// an explicit gas limit so the node includes it as a failed tx.
    pub(crate) async fn send_failing_token(
        &self,
        token: EvmAddress,
        from: Role,
        to: Role,
    ) -> Result<TransactionReceipt> {
        let contract = ERC20Mock::new(token, self.provider(from));
        let receipt = contract
            .transfer(self.address(to), U256::from(10u128).pow(U256::from(30)))
            .gas(120_000)
            .send()
            .await?
            .get_receipt()
            .await
            .context("failing transfer receipt")?;
        if receipt.status() {
            bail!("expected the oversized transfer to revert");
        }
        Ok(receipt)
    }

    pub(crate) async fn token_balance(&self, token: EvmAddress, who: EvmAddress) -> Result<U256> {
        let contract = ERC20Mock::new(token, self.provider(Role::Solver));
        Ok(contract.balanceOf(who).call().await?)
    }

    pub(crate) async fn native_balance(&self, who: EvmAddress) -> Result<U256> {
        Ok(self.provider(Role::Solver).get_balance(who).await?)
    }

    pub(crate) async fn set_native_balance(&self, who: EvmAddress, wei: U256) -> Result<()> {
        self.provider(Role::Solver)
            .anvil_set_balance(who, wei)
            .await?;
        Ok(())
    }

    pub(crate) async fn snapshot(&self) -> Result<U256> {
        Ok(self.provider(Role::Solver).anvil_snapshot().await?)
    }

    pub(crate) async fn revert(&self, id: U256) -> Result<bool> {
        Ok(self.provider(Role::Solver).anvil_revert(id).await?)
    }

    pub(crate) async fn mine(&self, blocks: u64) -> Result<()> {
        self.provider(Role::Solver)
            .anvil_mine(Some(blocks), None)
            .await?;
        Ok(())
    }
}

/// Exact fee of a mined transaction: `gas_used × effective_gas_price`.
pub(crate) fn receipt_fee(receipt: &TransactionReceipt) -> RawUnits {
    let fee = U256::from(receipt.gas_used) * U256::from(receipt.effective_gas_price);
    RawUnits::from_be_bytes(&fee.to_be_bytes::<32>())
}

pub(crate) fn tx_hash_hex(receipt: &TransactionReceipt) -> String {
    format!("{:#x}", receipt.transaction_hash)
}

/// Raw units with the given decimals: `units("4.9", 6)` = 4900000.
pub(crate) fn units(text: &str, decimals: u32) -> U256 {
    let (int, frac) = text.split_once('.').unwrap_or((text, ""));
    let mut digits = String::from(int);
    let mut frac = frac.to_string();
    while (frac.len() as u32) < decimals {
        frac.push('0');
    }
    assert!(
        frac.len() as u32 == decimals,
        "{text} has more fractional digits than {decimals}"
    );
    digits.push_str(&frac);
    let trimmed = digits.trim_start_matches('0');
    if trimmed.is_empty() {
        return U256::ZERO;
    }
    U256::from_str_radix(trimmed, 10).expect("decimal digits")
}

// ---------------------------------------------------------------------------
// Relay database: one snapshot + the solver simulator's writes
// ---------------------------------------------------------------------------

pub(crate) struct FleetDb {
    _container: ContainerAsync<GenericImage>,
    pub(crate) url: String,
    client: Client,
    next_event_id: i64,
}

fn configure_docker_host() {
    if env::var_os("DOCKER_HOST").is_some() || Path::new("/var/run/docker.sock").exists() {
        return;
    }
    if let Some(home) = env::var_os("HOME") {
        let candidate = Path::new(&home).join(".docker/run/docker.sock");
        if candidate.exists() {
            env::set_var("DOCKER_HOST", format!("unix://{}", candidate.display()));
        }
    }
}

fn postgres_image() -> (String, String) {
    let spec = env::var(IMAGE_ENV).unwrap_or_else(|_| DEFAULT_IMAGE.to_owned());
    match spec.rsplit_once(':') {
        Some((repository, tag)) if !tag.contains('/') => (repository.to_owned(), tag.to_owned()),
        _ => (spec, "latest".to_owned()),
    }
}

fn bytea(address: EvmAddress) -> Vec<u8> {
    address.to_vec()
}

impl FleetDb {
    pub(crate) async fn start() -> Result<Self> {
        configure_docker_host();
        let (repository, tag) = postgres_image();
        let container = GenericImage::new(repository.clone(), tag.clone())
            .with_exposed_port(5432.tcp())
            .with_wait_for(WaitFor::message_on_stderr(
                "database system is ready to accept connections",
            ))
            .with_env_var("POSTGRES_USER", "relay")
            .with_env_var("POSTGRES_PASSWORD", "relay-test")
            .with_env_var("POSTGRES_DB", "relay")
            .with_startup_timeout(Duration::from_secs(120))
            .start()
            .await
            .with_context(|| {
                format!("starting {repository}:{tag} (set {IMAGE_ENV} to override)")
            })?;
        let host = container.get_host().await?;
        let port = container
            .get_host_port_ipv4(ContainerPort::Tcp(5432))
            .await?;
        let url = format!("postgres://relay:relay-test@{host}:{port}/relay?sslmode=disable");

        let deadline = Instant::now() + Duration::from_secs(90);
        let client = loop {
            match tokio_postgres::connect(&url, NoTls).await {
                Ok((client, connection)) => {
                    tokio::spawn(async move {
                        let _ = connection.await;
                    });
                    break client;
                }
                Err(error) if Instant::now() < deadline => {
                    sleep(Duration::from_millis(500)).await;
                    let _ = error;
                }
                Err(error) => return Err(error).context("postgres never became reachable"),
            }
        };
        client
            .batch_execute(SNAPSHOT)
            .await
            .context("applying fixtures/relay_fleet_snapshot.sql")?;
        Ok(Self {
            _container: container,
            url,
            client,
            next_event_id: 1,
        })
    }

    /// One `processed_requests` row plus its `processed_request_entries`,
    /// shaped like the Solver writes them (`fill_data.inTxs/outTxs` carry
    /// `chainId` + `hash` + `status`; entries carry `kind`/`block`).
    pub(crate) async fn write_order(&self, order: &OrderSpec) -> Result<()> {
        let in_txs: Vec<Value> = order.in_txs.iter().map(TxRef::json).collect();
        let out_txs: Vec<Value> = order.out_txs.iter().map(TxRef::json).collect();
        let request_data = json!({
            "originChainId": order.origin_chain_id,
            "destinationChainId": order.destination_chain_id,
            "executionKind": "cross-chain",
            "data": { "user": format!("{:#x}", order.user), "recipient": format!("{:#x}", order.user) },
        });
        let fill_data = json!({
            "inTxs": in_txs,
            "outTxs": out_txs,
            "failReason": order.fail_reason,
        });
        self.client
            .execute(
                "INSERT INTO processed_requests \
                 (request_id, request_data, wallet, status, fill_data, origin_chain_id, destination_chain_id) \
                 VALUES ($1, $2, $3, $4::text::processed_request_status_t, $5, $6, $7) \
                 ON CONFLICT (request_id) DO UPDATE SET status = EXCLUDED.status, \
                 fill_data = EXCLUDED.fill_data, updated_at = now()",
                &[
                    &order.request_id,
                    &request_data,
                    &bytea(order.user),
                    &order.status,
                    &fill_data,
                    &(order.origin_chain_id as i64),
                    &(order.destination_chain_id as i64),
                ],
            )
            .await
            .context("insert processed_requests")?;
        for (kind, refs) in [("deposit", &order.in_txs), ("fill", &order.out_txs)] {
            for tx in refs {
                self.client
                    .execute(
                        "INSERT INTO processed_request_entries \
                         (request_id, kind, chain_id, transaction_id, block, wallet) \
                         VALUES ($1, $2::text::processed_request_entries_tx_kind_t, $3, $4, $5, $6) \
                         ON CONFLICT DO NOTHING",
                        &[
                            &order.request_id,
                            &kind,
                            &(tx.chain_id as i64),
                            &tx.hash,
                            &(tx.block as i32),
                            &format!("{:#x}", order.user),
                        ],
                    )
                    .await
                    .context("insert processed_request_entries")?;
            }
        }
        Ok(())
    }

    /// One `balance_events` row. `request_in_context` mirrors the Solver's
    /// pending-amount flows, which put the request id only in
    /// `context_data.requestId`.
    pub(crate) async fn write_balance_event(
        &mut self,
        event: &BalanceEventSpec<'_>,
    ) -> Result<i64> {
        let id = self.next_event_id;
        self.next_event_id += 1;
        let (request_id, context_data): (Option<&str>, Option<Value>) = if event.request_in_context
        {
            (None, Some(json!({ "requestId": event.request_id })))
        } else {
            (Some(event.request_id), None)
        };
        self.client
            .execute(
                "INSERT INTO balance_events \
                 (id, chain_id, wallet, currency, delta, balance_after, context, request_id, context_data) \
                 VALUES ($1, $2, $3, $4, $5::text::numeric, $6::text::numeric, $7, $8, $9)",
                &[
                    &id,
                    &(event.chain_id as i32),
                    &bytea(event.wallet),
                    &bytea(event.currency),
                    &event.delta,
                    &event.balance_after,
                    &event.context,
                    &request_id,
                    &context_data,
                ],
            )
            .await
            .context("insert balance_events")?;
        Ok(id)
    }

    pub(crate) async fn write_balance(
        &self,
        chain_id: u64,
        wallet: EvmAddress,
        currency: EvmAddress,
        amount: &str,
    ) -> Result<()> {
        self.client
            .execute(
                "INSERT INTO balances (chain_id, wallet, currency, amount) VALUES ($1, $2, $3, $4::text::numeric) \
                 ON CONFLICT (chain_id, wallet, currency) DO UPDATE SET amount = EXCLUDED.amount, updated_at = now()",
                &[&(chain_id as i64), &bytea(wallet), &bytea(currency), &amount],
            )
            .await
            .context("upsert balances")?;
        Ok(())
    }

    pub(crate) async fn write_claim(&self, claim: &ClaimSpec<'_>) -> Result<()> {
        self.client
            .execute(
                "INSERT INTO app_fee_claims (claim_id, wallet, recipient, chain_id, currency, amount, tx_hash, status) \
                 VALUES ($1, $2, $3, $4, $5, $6::text::numeric, $7, $8) \
                 ON CONFLICT (claim_id) DO UPDATE SET tx_hash = EXCLUDED.tx_hash, status = EXCLUDED.status, updated_at = now()",
                &[
                    &claim.claim_id,
                    &format!("{:#x}", claim.wallet).to_lowercase(),
                    &format!("{:#x}", claim.recipient).to_lowercase(),
                    &(claim.chain_id as i32),
                    &format!("{:#x}", claim.currency).to_lowercase(),
                    &claim.amount,
                    &claim.tx_hash,
                    &claim.status,
                ],
            )
            .await
            .context("upsert app_fee_claims")?;
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub(crate) struct TxRef {
    pub(crate) chain_id: u64,
    pub(crate) hash: String,
    pub(crate) block: u64,
    pub(crate) status: &'static str,
    pub(crate) refund_leg: bool,
}

impl TxRef {
    pub(crate) fn from_receipt(chain_id: u64, receipt: &TransactionReceipt) -> Self {
        Self {
            chain_id,
            hash: tx_hash_hex(receipt),
            block: receipt.block_number.unwrap_or_default(),
            status: if receipt.status() {
                "success"
            } else {
                "failure"
            },
            refund_leg: false,
        }
    }

    pub(crate) const fn refund(mut self) -> Self {
        self.refund_leg = true;
        self
    }

    fn json(&self) -> Value {
        let mut value = json!({
            "type": "onchain",
            "chainId": self.chain_id,
            "hash": self.hash,
            "status": self.status,
        });
        if self.refund_leg {
            value["metadata"] = json!({ "refundLeg": "solver-to-depositor" });
        }
        value
    }
}

pub(crate) struct OrderSpec {
    pub(crate) request_id: String,
    pub(crate) status: &'static str,
    pub(crate) user: EvmAddress,
    pub(crate) origin_chain_id: u64,
    pub(crate) destination_chain_id: u64,
    pub(crate) in_txs: Vec<TxRef>,
    pub(crate) out_txs: Vec<TxRef>,
    pub(crate) fail_reason: Option<&'static str>,
}

pub(crate) struct BalanceEventSpec<'a> {
    pub(crate) chain_id: u64,
    pub(crate) wallet: EvmAddress,
    pub(crate) currency: EvmAddress,
    pub(crate) delta: &'a str,
    pub(crate) balance_after: &'a str,
    pub(crate) context: &'a str,
    pub(crate) request_id: &'a str,
    pub(crate) request_in_context: bool,
}

pub(crate) struct ClaimSpec<'a> {
    pub(crate) claim_id: &'a str,
    pub(crate) wallet: EvmAddress,
    pub(crate) recipient: EvmAddress,
    pub(crate) chain_id: u64,
    pub(crate) currency: EvmAddress,
    pub(crate) amount: &'a str,
    pub(crate) tx_hash: Option<String>,
    pub(crate) status: &'a str,
}

// ---------------------------------------------------------------------------
// Engine
// ---------------------------------------------------------------------------

pub(crate) struct FleetEngine {
    pub(crate) state: Arc<RwLock<State>>,
    shutdown: Option<oneshot::Sender<()>>,
    crank: Option<JoinHandle<Result<()>>>,
}

fn reader_config(chain: &Chain) -> EvmReaderConfig {
    EvmReaderConfig {
        ws_url: chain.ws.clone(),
        http_url: chain.http.clone(),
        idle_timeout: Duration::from_secs(60),
        multicall_address: chain.multicall,
        chain_id: chain.chain_id,
        tx_timeout: Duration::from_secs(60),
        tx_poll_interval: Duration::from_secs(1),
        use_default_tokens: false,
        tokens: vec![],
        monitored_accounts: vec![],
        monitored_spenders: vec![],
        generic_balance_every_x_block: 1,
        generic_allowance_every_x_block: 1,
        pin_multicall_to_trigger_block: true,
    }
}

fn chain_config(chain: &Chain, trace: TraceMode) -> RelayChainConfig {
    RelayChainConfig {
        chain_id: chain.chain_id,
        vm: VmKind::Evm,
        rpc_url: None,
        native_symbol: Some("ETH".to_string()),
        native_decimals: None,
        wallets: vec![
            format!("{:#x}", chain.address(Role::Solver)),
            format!("{:#x}", chain.address(Role::Solver2)),
        ],
        tokens: vec![
            format!("{:#x}", chain.token18),
            format!("{:#x}", chain.token6),
        ],
        every_x_block: 1,
        trace_internal_transfers: trace,
        finality_confirmations: 2,
        commitment: "finalized".to_string(),
        scan_token_accounts: true,
    }
}

impl FleetEngine {
    pub(crate) async fn boot(
        chains: &[&Chain],
        db_url: &str,
        duckdb_path: &Path,
        trace: TraceMode,
    ) -> Result<Self> {
        let mut config = Config {
            db: DbConfig {
                duck_db_path: duckdb_path.to_string_lossy().into_owned(),
                clickhouse: None,
            },
            ..Config::default()
        };
        let mut relay_chains = HashMap::new();
        for chain in chains {
            config
                .evm_readers
                .insert(chain.venue.into(), reader_config(chain));
            relay_chains.insert(chain.venue.to_string(), chain_config(chain, trace));
        }
        let solver = chains
            .first()
            .map(|c| format!("{:#x}", c.address(Role::Solver)))
            .ok_or_else(|| anyhow!("no chains"))?;
        config.relay = Some(RelayConfig {
            database_url: db_url.to_string(),
            load_swap_currencies: false,
            internal_accounts: vec![solver],
            order_poll_interval: Duration::from_secs(1),
            order_lookback: Duration::from_secs(3600),
            fee_poll_interval: Duration::from_secs(1),
            balance_poll_interval: Duration::from_secs(1),
            activity_poll_interval: Duration::from_secs(1),
            recovery_overlap: Duration::from_secs(60),
            sql_page_size: 100,
            chains: relay_chains,
        });

        let (events_tx, _events_rx) = broadcast::channel(64);
        let (mut engine, _external) = Engine::new(config, events_tx)
            .await
            .context("Engine::new")?;
        let state = engine.state();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let crank = tokio::spawn(async move { engine.crank(shutdown_rx).await });
        Ok(Self {
            state,
            shutdown: Some(shutdown_tx),
            crank: Some(crank),
        })
    }

    /// Stop the crank (which stops readers, drains the Relay persist task and
    /// closes `DuckDB`).
    pub(crate) async fn stop(mut self) -> Result<()> {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(crank) = self.crank.take() {
            timeout(Duration::from_secs(30), crank)
                .await
                .context("engine did not stop in time")??
                .context("crank error")?;
        }
        Ok(())
    }

    /// Poll the state until `check` returns `Some`, or fail with `what`.
    pub(crate) async fn wait_for<T>(
        &self,
        what: &str,
        timeout: Duration,
        mut check: impl FnMut(&State) -> Option<T>,
    ) -> Result<T> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(value) = check(&self.state.read()) {
                return Ok(value);
            }
            if Instant::now() > deadline {
                let state = self.state.read();
                let summary = state.relay.summary();
                bail!(
                    "timed out waiting for {what}; summary: holdings={} executions={} movements={} \
                     discrepancies={} unverifiable={} gaps={} coverage={:?}",
                    summary.holdings.len(),
                    summary.executions,
                    summary.movements,
                    summary.discrepancies,
                    summary.unverifiable,
                    summary.coverage_gaps,
                    state
                        .relay
                        .coverage
                        .values()
                        .map(|g| format!("{:?}/{:?}: {}", g.scope, g.kind, g.detail))
                        .collect::<Vec<_>>()
                );
            }
            sleep(Duration::from_millis(250)).await;
        }
    }
}
