//! Per-chain operation timing. A sample may contain multiple RPC calls.
use super::*;

pub(crate) struct MonitoredReader(pub Arc<dyn RelayChainReader>);

#[async_trait]
impl RelayChainReader for MonitoredReader {
    fn chain_id(&self) -> ChainId {
        self.0.chain_id()
    }
    fn vm(&self) -> VmKind {
        self.0.vm()
    }

    async fn head(&self) -> Result<ChainHead> {
        rengine_metrics::observe(format!("relay|{}|head", self.chain_id()), self.0.head()).await
    }

    async fn observe_balances(
        &self,
        tracked: &TrackedSet,
        at: Option<u64>,
    ) -> Result<Vec<BalanceCheckpoint>> {
        rengine_metrics::observe(
            format!("relay|{}|balances", self.chain_id()),
            self.0.observe_balances(tracked, at),
        )
        .await
    }

    async fn fetch_execution(
        &self,
        tx: &TxId,
        tracked: &TrackedSet,
    ) -> Result<Option<ExecutionEvidence>> {
        let result = rengine_metrics::observe(
            format!("relay|{}|execution", self.chain_id()),
            self.0.fetch_execution(tx, tracked),
        )
        .await;
        if matches!(result, Ok(None)) {
            rengine_metrics::counters::increment_counter(format!(
                "relay|{}|execution|not_found",
                self.chain_id()
            ));
        }
        result
    }

    async fn discover_activity(
        &self,
        wallet: &WalletAddress,
        cursor: Option<&str>,
        window: &DiscoveryWindow,
    ) -> Result<ActivityPage> {
        rengine_metrics::observe(
            format!("relay|{}|activity", self.chain_id()),
            self.0.discover_activity(wallet, cursor, window),
        )
        .await
    }
}
