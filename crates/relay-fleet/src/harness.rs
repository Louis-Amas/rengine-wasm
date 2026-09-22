//! rengine's own Relay fleet: two fresh anvil chains, our own token pair, one
//! PostgreSQL metadata snapshot and order CDC broker, a solver simulator that writes the Relay rows the real
//! solver would write, and the real engine with `[relay]` enabled.
//!
//! Nothing here depends on the Solver repository, prod data or public RPCs.

use alloy::{
    network::{EthereumWallet, TransactionBuilder},
    node_bindings::{Anvil, AnvilInstance},
    primitives::{keccak256, Address as EvmAddress, TxHash, B256, U256},
    providers::{ext::AnvilApi, DynProvider, Provider, ProviderBuilder},
    rpc::types::{TransactionReceipt, TransactionRequest},
    signers::local::PrivateKeySigner,
};
use anyhow::{anyhow, bail, Context, Result};
use evm::test_utils::{deploy_erc20_mock, deploy_multicall3};
use evm_types::erc20::ERC20Mock;
use futures::{stream, StreamExt};
use mock_exchange::utils::get_available_port;
use rengine_api::events as api_events;
use rengine_config::{
    ClickHouseConfig, Config, DbConfig, EvmReaderConfig, RelayChainConfig, RelayConfig, TraceMode,
};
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
    sync::oneshot,
    task::JoinHandle,
    time::{sleep, timeout},
};

/// Blocks behind the head an execution needs before the tracker calls it
/// final on the fleet chains.
pub const FINALITY_CONFIRMATIONS: u64 = 2;
pub const CHAIN_A: u64 = 31337;
pub const CHAIN_B: u64 = 31338;
pub const VENUE_A: &str = "fleet-a";
pub const VENUE_B: &str = "fleet-b";
/// Deterministic deploy addresses (anvil account 0, nonces 0/1/2).
pub const MULTICALL: &str = "0x5fbdb2315678afecb367f032d93f642f64180aa3";
pub const TOKEN18: &str = "0xe7f1725e7734ce288f8367e1bb143e90bb3f0512";
pub const TOKEN6: &str = "0x9fe46736679d2d9a65f0992f2272de9f3c7fa6e0";

const CH_IMAGE_ENV: &str = "RELAY_TEST_CH_IMAGE";
const CH_DEFAULT_IMAGE: &str = "clickhouse/clickhouse-server:25.8-alpine";
const CH_USER: &str = "user";
const CH_PASSWORD: &str = "password";
const CH_DATABASE: &str = "rengine";

/// Wallet roles on both chains (anvil's deterministic accounts).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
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

/// One ERC-20 the fleet tracks on a chain, at its real address.
#[derive(Clone, Debug)]
pub struct TokenSpec {
    pub address: EvmAddress,
    pub symbol: String,
    pub decimals: u8,
}

/// A real chain to reproduce: one anvil with that chain id, the tracked
/// tokens installed at their real addresses.
#[derive(Clone, Debug)]
pub struct ChainSpec {
    pub venue: String,
    pub chain_id: u64,
    pub native_symbol: String,
    pub tokens: Vec<TokenSpec>,
    /// `None` = anvil's default automine: a block only when a transaction
    /// happens (plus what the fleet mines explicitly for confirmations).
    pub block_time: Option<u64>,
}

pub struct Chain {
    pub venue: String,
    pub chain_id: u64,
    pub native_symbol: String,
    /// Tracked ERC-20s (the mock pair for the scripted fleet, the real
    /// contracts for a replayed chain).
    pub tokens: Vec<TokenSpec>,
    /// Keeps the node alive for the lifetime of the chain.
    _anvil: AnvilInstance,
    pub http: String,
    pub ws: String,
    providers: HashMap<usize, DynProvider>,
    addresses: Vec<EvmAddress>,
    pub multicall: EvmAddress,
    pub token18: EvmAddress,
    pub token6: EvmAddress,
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

struct Node {
    anvil: AnvilInstance,
    http: String,
    ws: String,
    addresses: Vec<EvmAddress>,
    providers: HashMap<usize, DynProvider>,
}

/// Spawn one anvil with `chain_id` and wallets for the four roles.
/// `block_time` = `Some(secs)` for a clock; `None` for anvil's default
/// automine (one block per transaction, none otherwise).
async fn spawn_node(venue: &str, chain_id: u64, block_time: Option<u64>) -> Result<Node> {
    let port = get_available_port();
    let mut anvil = Anvil::new()
        .path(anvil_binary())
        .port(port)
        .chain_id(chain_id);
    if let Some(seconds) = block_time {
        anvil = anvil.arg("--block-time").arg(seconds.to_string());
    }
    let anvil = anvil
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
    Ok(Node {
        anvil,
        http,
        ws,
        addresses,
        providers,
    })
}

impl Chain {
    /// A real chain: anvil (automine by default, see [`ChainSpec::block_time`])
    /// with the real chain id, Multicall3 at the usual
    /// deterministic address, every tracked token installed at its real
    /// address (mock ERC-20 code; solver and user balances minted by writing
    /// storage), solver and user given a large native balance. All before the
    /// engine boots, so the opening checkpoints already contain these
    /// balances and the replay needs no funding transfers.
    pub async fn start_real(spec: &ChainSpec) -> Result<Self> {
        let node = spawn_node(&spec.venue, spec.chain_id, spec.block_time).await?;
        let deployer = node
            .providers
            .get(&0)
            .ok_or_else(|| anyhow!("no deployer provider"))?;
        let multicall = deploy_multicall3(deployer).await?;
        let solver = node.addresses[0];
        let user = node.addresses[1];
        for who in [solver, user] {
            deployer
                .anvil_set_balance(who, U256::from(SOLVER_TOKEN_SUPPLY))
                .await
                .with_context(|| format!("set native balance on {}", spec.venue))?;
        }
        for token in &spec.tokens {
            deployer
                .anvil_set_code(token.address, ERC20Mock::DEPLOYED_BYTECODE.clone())
                .await
                .with_context(|| {
                    format!(
                        "install {} at {} on {}",
                        token.symbol, token.address, spec.venue
                    )
                })?;
            // Both the solver (pays fills) and the user (pays deposits) are
            // minted a large balance: no funding transfers pollute the ledger.
            for holder in [solver, user] {
                set_token_supply(deployer, token.address, holder).await?;
            }
        }
        Ok(Self {
            venue: spec.venue.clone(),
            chain_id: spec.chain_id,
            native_symbol: spec.native_symbol.clone(),
            tokens: spec.tokens.clone(),
            _anvil: node.anvil,
            http: node.http,
            ws: node.ws,
            providers: node.providers,
            addresses: node.addresses,
            multicall,
            token18: EvmAddress::ZERO,
            token6: EvmAddress::ZERO,
        })
    }

    pub async fn start(venue: &'static str, chain_id: u64) -> Result<Self> {
        let Node {
            anvil,
            http,
            ws,
            addresses,
            providers,
        } = spawn_node(venue, chain_id, Some(1)).await?;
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
        for token in [token18, token6] {
            set_token_supply(deployer, token, addresses[0]).await?;
        }
        Ok(Self {
            venue: venue.to_string(),
            chain_id,
            native_symbol: "ETH".to_string(),
            tokens: vec![
                TokenSpec {
                    address: token18,
                    symbol: "RLA".to_string(),
                    decimals: 18,
                },
                TokenSpec {
                    address: token6,
                    symbol: "RLB".to_string(),
                    decimals: 6,
                },
            ],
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

    pub fn provider(&self, role: Role) -> DynProvider {
        self.providers[&role.index()].clone()
    }

    pub fn address(&self, role: Role) -> EvmAddress {
        self.addresses[role.index()]
    }

    pub fn relay_address(&self, role: Role) -> Address {
        Address::evm(&self.address(role).to_string()).expect("anvil address")
    }

    pub const fn native(&self) -> AssetId {
        AssetId::native(self.chain_id)
    }

    pub fn asset(&self, token: EvmAddress) -> AssetId {
        AssetId::token(
            self.chain_id,
            Address::evm(&token.to_string()).expect("token"),
        )
    }

    pub fn holding(&self, role: Role, asset: AssetId) -> HoldingKey {
        HoldingKey {
            wallet: self.relay_address(role),
            asset,
        }
    }

    /// Native transfer `from → to`, mined.
    pub async fn send_native(&self, from: Role, to: Role, wei: U256) -> Result<TransactionReceipt> {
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
    pub async fn send_token(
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
    pub async fn send_failing_token(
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

    /// Native transfer `from → to`, accepted by the node but not awaited:
    /// the hash comes back and [`Self::receipts`] collects the receipt later.
    /// Nonces are managed per signer, so many of these can be queued for one
    /// block.
    pub async fn send_native_pending(&self, from: Role, to: Role, wei: U256) -> Result<TxHash> {
        let tx = TransactionRequest::default()
            .with_to(self.address(to))
            .with_value(wei);
        let pending = self
            .provider(from)
            .send_transaction(tx)
            .await
            .context("queue native transfer")?;
        Ok(*pending.tx_hash())
    }

    /// ERC-20 transfer `from → to`, queued like [`Self::send_native_pending`].
    pub async fn send_token_pending(
        &self,
        token: EvmAddress,
        from: Role,
        to: Role,
        amount: U256,
    ) -> Result<TxHash> {
        let contract = ERC20Mock::new(token, self.provider(from));
        let pending = contract
            .transfer(self.address(to), amount)
            .send()
            .await
            .context("queue token transfer")?;
        Ok(*pending.tx_hash())
    }

    /// Reverting ERC-20 transfer (see [`Self::send_failing_token`]), queued.
    pub async fn send_failing_token_pending(
        &self,
        token: EvmAddress,
        from: Role,
        to: Role,
    ) -> Result<TxHash> {
        let contract = ERC20Mock::new(token, self.provider(from));
        let pending = contract
            .transfer(self.address(to), U256::from(10u128).pow(U256::from(30)))
            .gas(120_000)
            .send()
            .await
            .context("queue failing transfer")?;
        Ok(*pending.tx_hash())
    }

    /// Receipts of queued transactions, in the order of `hashes`. Polls with
    /// bounded concurrency until every hash is mined (the chain produces a
    /// block every second, so this is a few seconds for thousands of
    /// transactions).
    pub async fn receipts(&self, hashes: &[TxHash]) -> Result<Vec<TransactionReceipt>> {
        let provider = self.provider(Role::Solver);
        let deadline = Instant::now() + Duration::from_secs(120);
        let mut receipts: Vec<Option<TransactionReceipt>> = vec![None; hashes.len()];
        let mut stream = stream::iter(hashes.iter().copied().enumerate())
            .map(|(index, hash)| {
                let provider = provider.clone();
                async move {
                    loop {
                        if let Some(receipt) = provider.get_transaction_receipt(hash).await? {
                            return Ok::<_, anyhow::Error>((index, receipt));
                        }
                        if Instant::now() > deadline {
                            bail!("transaction {hash:#x} not mined within 120 s");
                        }
                        sleep(Duration::from_millis(200)).await;
                    }
                }
            })
            .buffer_unordered(16);
        while let Some(result) = stream.next().await {
            let (index, receipt) = result?;
            receipts[index] = Some(receipt);
        }
        receipts
            .into_iter()
            .map(|r| r.ok_or_else(|| anyhow!("missing receipt")))
            .collect()
    }

    pub async fn token_balance(&self, token: EvmAddress, who: EvmAddress) -> Result<U256> {
        let contract = ERC20Mock::new(token, self.provider(Role::Solver));
        Ok(contract.balanceOf(who).call().await?)
    }

    pub async fn native_balance(&self, who: EvmAddress) -> Result<U256> {
        Ok(self.provider(Role::Solver).get_balance(who).await?)
    }

    pub async fn set_native_balance(&self, who: EvmAddress, wei: U256) -> Result<()> {
        self.provider(Role::Solver)
            .anvil_set_balance(who, wei)
            .await?;
        Ok(())
    }

    pub async fn snapshot(&self) -> Result<U256> {
        Ok(self.provider(Role::Solver).anvil_snapshot().await?)
    }

    pub async fn revert(&self, id: U256) -> Result<bool> {
        Ok(self.provider(Role::Solver).anvil_revert(id).await?)
    }

    pub async fn mine(&self, blocks: u64) -> Result<()> {
        self.provider(Role::Solver)
            .anvil_mine(Some(blocks), None)
            .await?;
        Ok(())
    }
}

/// Exact fee of a mined transaction: `gas_used × effective_gas_price`.
pub fn receipt_fee(receipt: &TransactionReceipt) -> RawUnits {
    let fee = U256::from(receipt.gas_used) * U256::from(receipt.effective_gas_price);
    RawUnits::from_be_bytes(&fee.to_be_bytes::<32>())
}

pub fn tx_hash_hex(receipt: &TransactionReceipt) -> String {
    format!("{:#x}", receipt.transaction_hash)
}

/// Raw units with the given decimals: `units("4.9", 6)` = 4900000.
pub fn units(text: &str, decimals: u32) -> U256 {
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

/// Solver PostgreSQL fixture, with an optional order CDC broker.
pub struct FleetSource {
    _container: Option<ContainerAsync<GenericImage>>,
    pub brokers: String,
    producer: Option<rdkafka::producer::FutureProducer>,
    _metadata_container: ContainerAsync<GenericImage>,
    pub metadata_url: String,
    metadata_client: tokio_postgres::Client,
    metadata_driver: JoinHandle<()>,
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

impl FleetSource {
    pub fn mode(&self) -> &'static str {
        if self.producer.is_some() {
            "kafka"
        } else {
            "postgres"
        }
    }

    pub async fn start() -> Result<Self> {
        let mode = env::var("RELAY_FLEET_SOURCE").unwrap_or_else(|_| "kafka".into());
        anyhow::ensure!(
            matches!(mode.as_str(), "kafka" | "postgres"),
            "RELAY_FLEET_SOURCE must be kafka or postgres"
        );
        Self::start_mode(mode == "kafka").await
    }

    pub async fn start_kafka() -> Result<Self> {
        Self::start_mode(true).await
    }
    pub async fn start_postgres() -> Result<Self> {
        Self::start_mode(false).await
    }

    async fn start_mode(kafka: bool) -> Result<Self> {
        use rdkafka::{
            admin::{AdminClient, AdminOptions, NewTopic, TopicReplication},
            config::ClientConfig,
        };
        configure_docker_host();
        let (container, brokers, producer) = if kafka {
            let image = env::var("RELAY_TEST_KAFKA_IMAGE")
                .unwrap_or_else(|_| "docker.redpanda.com/redpandadata/redpanda:v26.2.2".into());
            let (repository, tag) = image
                .rsplit_once(':')
                .context("Kafka image must include a tag")?;
            let port = get_available_port();
            let container = GenericImage::new(repository, tag)
                .with_exposed_port(9092.tcp())
                .with_wait_for(WaitFor::message_on_stderr("Successfully started Redpanda!"))
                .with_mapped_port(port, 9092.tcp())
                .with_cmd([
                    "redpanda".into(),
                    "start".into(),
                    "--mode".into(),
                    "dev-container".into(),
                    "--smp".into(),
                    "1".into(),
                    "--memory".into(),
                    "512M".into(),
                    "--kafka-addr".into(),
                    "0.0.0.0:9092".into(),
                    "--advertise-kafka-addr".into(),
                    format!("127.0.0.1:{port}"),
                ])
                .with_startup_timeout(Duration::from_secs(120))
                .start()
                .await
                .context("starting fleet Kafka broker")?;
            let brokers = format!("127.0.0.1:{port}");
            let admin: AdminClient<_> = ClientConfig::new()
                .set("bootstrap.servers", &brokers)
                .create()?;
            let names: Vec<String> = ["processed_requests", "processed_request_entries"]
                .iter()
                .map(|t| format!("fleet.public.{t}"))
                .collect();
            let topics: Vec<_> = names
                .iter()
                .map(|name| NewTopic::new(name, 2, TopicReplication::Fixed(1)))
                .collect();
            for result in admin
                .create_topics(
                    &topics,
                    &AdminOptions::new().operation_timeout(Some(Duration::from_secs(30))),
                )
                .await?
            {
                result
                    .map_err(|(topic, error)| anyhow!("create Kafka topic {topic}: {error:?}"))?;
            }
            let producer = ClientConfig::new()
                .set("bootstrap.servers", &brokers)
                .set("message.timeout.ms", "30000")
                .set("enable.idempotence", "true")
                .create()?;
            (Some(container), brokers, Some(producer))
        } else {
            (None, String::new(), None)
        };
        let metadata_container = GenericImage::new("postgres", "16-alpine")
            .with_exposed_port(5432.tcp())
            .with_wait_for(WaitFor::message_on_stderr(
                "database system is ready to accept connections",
            ))
            .with_env_var("POSTGRES_PASSWORD", "fleet-metadata")
            .start()
            .await?;
        let metadata_port = metadata_container.get_host_port_ipv4(5432).await?;
        let metadata_url = format!("postgresql://postgres:fleet-metadata@127.0.0.1:{metadata_port}/postgres?sslmode=disable");
        let deadline = Instant::now() + Duration::from_secs(30);
        let (metadata_client, connection) = loop {
            match tokio_postgres::connect(&metadata_url, tokio_postgres::NoTls).await {
                Ok(c) => break c,
                Err(_) if Instant::now() < deadline => sleep(Duration::from_millis(100)).await,
                Err(error) => return Err(error.into()),
            }
        };
        let metadata_driver = tokio::spawn(async move {
            let _ = connection.await;
        });
        metadata_client.batch_execute("CREATE TABLE currencies (chain_id bigint NOT NULL, address bytea NOT NULL, symbol text NOT NULL, name text NOT NULL, decimals smallint NOT NULL, PRIMARY KEY(chain_id,address)); CREATE TABLE swap_currencies (LIKE currencies INCLUDING ALL)").await?;
        metadata_client
            .batch_execute(include_str!("solver_orders_fixture.sql"))
            .await?;
        let fleet = Self {
            _container: container,
            brokers,
            producer,
            _metadata_container: metadata_container,
            metadata_url,
            metadata_client,
            metadata_driver,
        };
        let mut currencies = Vec::new();
        for chain_id in [CHAIN_A, CHAIN_B] {
            for (address, symbol, name, decimals, id) in [
                (EvmAddress::ZERO, "ETH", "Ether", 18, "eth"),
                (TOKEN18.parse()?, "RLA", "Relay Fleet Token A", 18, "rla"),
                (TOKEN6.parse()?, "RLB", "Relay Fleet Token B", 6, "rlb"),
            ] {
                currencies.push(CurrencyRow {
                    chain_id,
                    address,
                    symbol: symbol.into(),
                    name: name.into(),
                    decimals,
                    id: Some(id.into()),
                });
            }
        }
        fleet.insert_currencies(&currencies).await?;
        Ok(fleet)
    }

    /// Publish a simulated Debezium order envelope for the fleet.
    pub async fn publish(&self, table: &str, key: Value, envelope: Value) -> Result<()> {
        use rdkafka::producer::FutureRecord;
        let topic = format!("fleet.public.{table}");
        let key = serde_json::to_vec(&key)?;
        let value = serde_json::to_vec(&envelope)?;
        self.producer
            .as_ref()
            .context("Kafka is disabled in PostgreSQL fleet mode")?
            .send(
                FutureRecord::to(&topic).key(&key).payload(&value),
                Duration::from_secs(10),
            )
            .await
            .map_err(|(e, _)| anyhow!("publish {topic}: {e}"))?;
        Ok(())
    }
    async fn upsert(&self, table: &str, key: Value, mut row: Value) -> Result<()> {
        let now = chrono::Utc::now();
        if let Some(object) = row.as_object_mut() {
            object
                .entry("created_at")
                .or_insert(json!(now.to_rfc3339()));
            object
                .entry("updated_at")
                .or_insert(json!(now.to_rfc3339()));
        }
        for field in ["request_data", "fill_data"] {
            if let Some(text) = row[field].as_str() {
                row[field] = serde_json::from_str(text)?;
            }
        }
        match table {
            "processed_requests" => {
                self.metadata_client.execute(r#"
                    INSERT INTO processed_requests (request_id,status,origin_chain_id,destination_chain_id,request_data,fill_data,created_at,updated_at)
                    SELECT r.request_id,r.status,r.origin_chain_id,r.destination_chain_id,r.request_data,r.fill_data,r.created_at,r.updated_at
                    FROM jsonb_populate_record(NULL::processed_requests, $1) r
                    ON CONFLICT (request_id) DO UPDATE SET status=EXCLUDED.status, origin_chain_id=EXCLUDED.origin_chain_id,
                    destination_chain_id=EXCLUDED.destination_chain_id, request_data=EXCLUDED.request_data,
                    fill_data=EXCLUDED.fill_data, updated_at=EXCLUDED.updated_at
                "#, &[&row]).await?;
            }
            "processed_request_entries" => {
                self.metadata_client.execute(r#"
                    INSERT INTO processed_request_entries SELECT * FROM jsonb_populate_record(NULL::processed_request_entries, $1)
                    ON CONFLICT (request_id,transaction_id) DO UPDATE SET kind=EXCLUDED.kind,chain_id=EXCLUDED.chain_id,
                    block=EXCLUDED.block,wallet=EXCLUDED.wallet,updated_at=EXCLUDED.updated_at
                "#, &[&row]).await?;
            }
            _ => anyhow::bail!("unknown fleet table {table}"),
        }
        if self.producer.is_some() {
            self.publish(table,key,json!({"before":null,"after":row,"op":"u","ts_ms":now.timestamp_millis(),"source":{"table":table,"snapshot":false}})).await?;
        }
        Ok(())
    }
    pub async fn insert_currencies(&self, rows: &[CurrencyRow]) -> Result<()> {
        for row in rows {
            self.metadata_client.execute("INSERT INTO currencies (chain_id,address,symbol,name,decimals) VALUES ($1,$2,$3,$4,$5) ON CONFLICT(chain_id,address) DO UPDATE SET symbol=EXCLUDED.symbol,name=EXCLUDED.name,decimals=EXCLUDED.decimals", &[&i64::try_from(row.chain_id)?, &row.address.as_slice(), &row.symbol, &row.name, &i16::from(row.decimals)]).await?;
        }
        Ok(())
    }
    pub async fn write_order(&self, order: &OrderSpec) -> Result<()> {
        let ins: Vec<Value> = order.in_txs.iter().map(TxRef::json).collect();
        let outs: Vec<Value> = order.out_txs.iter().map(TxRef::json).collect();
        self.upsert("processed_requests",json!({"request_id":order.request_id}),json!({
            "request_id":order.request_id,"status":order.status,"origin_chain_id":order.origin_chain_id,"destination_chain_id":order.destination_chain_id,
            "request_data":json!({"originChainId":order.origin_chain_id,"destinationChainId":order.destination_chain_id,"data":{"user":format!("{:#x}",order.user),"recipient":format!("{:#x}",order.user)}}).to_string(),
            "fill_data":json!({"inTxs":ins,"outTxs":outs,"failReason":order.fail_reason}).to_string()
        })).await?;
        for (kind, refs) in [("deposit", &order.in_txs), ("fill", &order.out_txs)] {
            for tx in refs {
                self.upsert("processed_request_entries",json!({"request_id":order.request_id,"kind":kind,"chain_id":tx.chain_id,"transaction_id":tx.hash}),json!({"request_id":order.request_id,"kind":kind,"chain_id":tx.chain_id,"transaction_id":tx.hash,"block":tx.block,"wallet":format!("{:#x}",order.user)})).await?;
            }
        }
        Ok(())
    }
}
impl Drop for FleetSource {
    fn drop(&mut self) {
        self.metadata_driver.abort();
    }
}

// ---------------------------------------------------------------------------
// ClickHouse: the analytic copy of every Relay event (`relay_event`)
// ---------------------------------------------------------------------------

/// A `ClickHouse` server for the engine's analytic offload. The engine runs
/// the migrations itself when it connects (`ClickHouseSink::try_new`).
pub struct FleetClickHouse {
    _container: ContainerAsync<GenericImage>,
    /// HTTP interface, e.g. `http://127.0.0.1:55123`.
    pub url: String,
    offload_interval: Duration,
}

impl FleetClickHouse {
    pub async fn start(offload_interval: Duration) -> Result<Self> {
        configure_docker_host();
        let image = env::var(CH_IMAGE_ENV).unwrap_or_else(|_| CH_DEFAULT_IMAGE.to_string());
        let (repository, tag) = image.rsplit_once(':').map_or_else(
            || (image.clone(), "latest".to_string()),
            |(r, t)| (r.to_string(), t.to_string()),
        );
        let container = GenericImage::new(repository.clone(), tag.clone())
            .with_exposed_port(8123.tcp())
            .with_env_var("CLICKHOUSE_USER", CH_USER)
            .with_env_var("CLICKHOUSE_PASSWORD", CH_PASSWORD)
            .with_env_var("CLICKHOUSE_DB", CH_DATABASE)
            .with_env_var("CLICKHOUSE_DEFAULT_ACCESS_MANAGEMENT", "1")
            .with_startup_timeout(Duration::from_secs(120))
            .start()
            .await
            .with_context(|| {
                format!("starting {repository}:{tag} (set {CH_IMAGE_ENV} to override)")
            })?;
        let host = container.get_host().await?;
        let port = container
            .get_host_port_ipv4(ContainerPort::Tcp(8123))
            .await?;
        let url = format!("http://{host}:{port}");
        let client = reqwest::Client::new();
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let ready = client
                .get(format!("{url}/ping"))
                .send()
                .await
                .is_ok_and(|r| r.status().is_success());
            if ready {
                break;
            }
            if Instant::now() > deadline {
                bail!("ClickHouse at {url} never answered /ping");
            }
            sleep(Duration::from_millis(500)).await;
        }
        Ok(Self {
            _container: container,
            url,
            offload_interval,
        })
    }

    /// Engine configuration pointing at this server (`ClickHouseConfig` is
    /// not `Clone`, so it is built on demand).
    pub fn config(&self) -> ClickHouseConfig {
        ClickHouseConfig {
            url: self.url.clone(),
            db_name: CH_DATABASE.to_string(),
            user: CH_USER.to_string(),
            password: CH_PASSWORD.to_string(),
            metrics_interval: Duration::from_secs(60),
            offload_interval: self.offload_interval,
            save_public_trade: false,
            save_l2_book: false,
        }
    }

    pub const fn user(&self) -> &'static str {
        CH_USER
    }

    pub const fn password(&self) -> &'static str {
        CH_PASSWORD
    }

    pub const fn database(&self) -> &'static str {
        CH_DATABASE
    }

    /// Run a read-only statement over HTTP and return the raw response body.
    /// Only `SELECT` / `SHOW` / `DESCRIBE` / `EXISTS` / `WITH` are accepted.
    pub async fn query(&self, sql: &str) -> Result<String> {
        let head = sql
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase();
        if !matches!(
            head.as_str(),
            "SELECT" | "SHOW" | "DESCRIBE" | "DESC" | "EXISTS" | "WITH"
        ) {
            bail!("only read-only statements are accepted, got `{head}`");
        }
        let response = reqwest::Client::new()
            .post(&self.url)
            .query(&[
                ("user", CH_USER),
                ("password", CH_PASSWORD),
                ("database", CH_DATABASE),
            ])
            .body(sql.to_string())
            .send()
            .await
            .context("ClickHouse HTTP request")?;
        let status = response.status();
        let body = response.text().await?;
        if !status.is_success() {
            bail!("ClickHouse {status}: {body}");
        }
        Ok(body)
    }
}

/// One row of Relay's `currencies` table.
#[derive(Clone, Debug)]
pub struct CurrencyRow {
    pub chain_id: u64,
    pub address: EvmAddress,
    pub symbol: String,
    pub name: String,
    pub decimals: u8,
    pub id: Option<String>,
}

#[derive(Clone, Debug)]
pub struct TxRef {
    pub chain_id: u64,
    pub hash: String,
    pub block: u64,
    pub status: String,
    pub refund_leg: bool,
}

impl TxRef {
    pub fn from_receipt(chain_id: u64, receipt: &TransactionReceipt) -> Self {
        Self {
            chain_id,
            hash: tx_hash_hex(receipt),
            block: receipt.block_number.unwrap_or_default(),
            status: if receipt.status() {
                "success".to_string()
            } else {
                "failure".to_string()
            },
            refund_leg: false,
        }
    }

    pub const fn refund(mut self) -> Self {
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

pub struct OrderSpec {
    pub request_id: String,
    pub status: String,
    pub user: EvmAddress,
    pub origin_chain_id: u64,
    pub destination_chain_id: u64,
    pub in_txs: Vec<TxRef>,
    pub out_txs: Vec<TxRef>,
    pub fail_reason: Option<String>,
}

// ---------------------------------------------------------------------------
// Engine
// ---------------------------------------------------------------------------

pub struct FleetEngine {
    pub state: Arc<rengine_types::SharedState>,
    /// The production HTTP API state, built exactly as `bin/trader` does, so
    /// a fleet service can serve the same routes (`/relay/*`, `/state`, ...).
    pub api: rengine_api::AppState,
    shutdown: Option<oneshot::Sender<()>>,
    crank: Option<JoinHandle<Result<()>>>,
}

fn reader_config(chain: &Chain) -> EvmReaderConfig {
    EvmReaderConfig {
        ws_url: if env::var("RELAY_FLEET_HTTP_BLOCKS").is_ok_and(|v| v == "1") {
            String::new()
        } else {
            chain.ws.clone()
        },
        http_url: chain.http.clone(),
        block_poll_interval: std::time::Duration::from_secs(1),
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
        rpc_balance_poll: env::var("RELAY_FLEET_DIRECT_BALANCES").is_ok_and(|v| v == "1"),
        chain_id: chain.chain_id,
        vm: VmKind::Evm,
        rpc_url: None,
        native_symbol: Some(chain.native_symbol.clone()),
        native_decimals: None,
        wallets: vec![
            format!("{:#x}", chain.address(Role::Solver)),
            format!("{:#x}", chain.address(Role::Solver2)),
        ],
        tokens: chain
            .tokens
            .iter()
            .map(|t| format!("{:#x}", t.address))
            .collect(),
        block_time: std::time::Duration::from_secs(1),
        every_x_block: 1,
        trace_internal_transfers: trace,
        finality_confirmations: FINALITY_CONFIRMATIONS,
        commitment: "finalized".to_string(),
        scan_token_accounts: true,
    }
}

impl FleetEngine {
    pub async fn boot(
        chains: &[&Chain],
        source: &FleetSource,
        duckdb_path: &Path,
        trace: TraceMode,
        clickhouse: Option<ClickHouseConfig>,
    ) -> Result<Self> {
        let mut config = Config {
            db: DbConfig {
                duck_db_path: duckdb_path.to_string_lossy().into_owned(),
                clickhouse,
                ..DbConfig::default()
            },
            ..Config::default()
        };
        let mut relay_chains = HashMap::new();
        for chain in chains {
            config
                .evm_readers
                .insert(chain.venue.as_str().into(), reader_config(chain));
            relay_chains.insert(chain.venue.clone(), chain_config(chain, trace));
        }
        config.relay = Some(RelayConfig {
            tracking_only: false,
            compaction: Default::default(),
            targets: None,
            metadata: rengine_config::RelayMetadataConfig {
                database_url: source.metadata_url.clone(),
                aws_profile: None,
                aws_region: None,
                root_certificate: None,
            },
            kafka: source
                .producer
                .as_ref()
                .map(|_| rengine_config::RelayKafkaConfig {
                    brokers: source.brokers.clone(),
                    topic_prefix: "fleet.public".into(),
                    group_id: "relay-fleet".into(),
                    startup_timeout: Duration::from_secs(60),
                    properties: Default::default(),
                }),
            postgres: source
                .producer
                .is_none()
                .then_some(rengine_config::RelayPostgresConfig {
                    snapshot_timeout: Duration::from_secs(25),
                    poll_interval: Duration::from_secs(1),
                    initial_lookback: Duration::from_secs(600),
                    page_size: 50,
                    max_orders: 10_000,
                }),
            load_swap_currencies: false,
            balance_poll_interval: Duration::from_secs(1),
            activity_poll_interval: Duration::from_secs(1),
            activity_page_size: 100,
            chains: relay_chains,
        });

        let events_tx = api_events::channel();
        let (mut engine, external) = Engine::new(config, events_tx.clone())
            .await
            .context("Engine::new")?;
        let state = engine.state();
        let api = rengine_api::AppState::new(
            engine.strategies_handler.clone(),
            engine.transformers_handler.clone(),
            engine.evm_readers.clone(),
            engine.state(),
            external,
            engine.venue_configurator(),
            engine.trades_repo(),
            None,
            events_tx,
        );
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let crank = tokio::spawn(async move { engine.crank(shutdown_rx).await });
        Ok(Self {
            state,
            api,
            shutdown: Some(shutdown_tx),
            crank: Some(crank),
        })
    }

    /// Stop the crank (which stops readers, drains the Relay persist task and
    /// closes `DuckDB`).
    pub async fn stop(mut self) -> Result<()> {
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
    pub async fn wait_for<T>(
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

/// Raw token units the solver holds on each chain at fleet start: enough for
/// ten minutes of real trades in any of the asset classes (the mock mints
/// only 999 tokens to its deployer and has no `mint`), and still well inside
/// the 28-digit mantissa an exact `Amount` can carry at 18 decimals.
const SOLVER_TOKEN_SUPPLY: u128 = 1_000_000_000_000_000_000_000_000_000; // 1e27

/// Write the solver's balance (`OpenZeppelin` ERC-20 layout: `_balances` at
/// slot 0, `_totalSupply` at slot 2) before the engine boots, so the opening
/// checkpoint already contains it. Verified through `balanceOf`.
async fn set_token_supply(
    provider: &DynProvider,
    token: EvmAddress,
    holder: EvmAddress,
) -> Result<()> {
    let supply = U256::from(SOLVER_TOKEN_SUPPLY);
    let mut key = [0u8; 64];
    key[12..32].copy_from_slice(holder.as_slice());
    let balance_slot = U256::from_be_bytes(keccak256(key).0);
    provider
        .anvil_set_storage_at(token, balance_slot, B256::from(supply))
        .await
        .context("set balance slot")?;
    provider
        .anvil_set_storage_at(token, U256::from(2), B256::from(supply))
        .await
        .context("set totalSupply slot")?;
    let contract = ERC20Mock::new(token, provider.clone());
    let have = contract.balanceOf(holder).call().await?;
    if have != supply {
        bail!("token {token}: balance slot write not visible (balanceOf = {have})");
    }
    Ok(())
}
