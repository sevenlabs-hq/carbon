pub use solana_client::rpc_config::RpcBlockConfig;
use {
    async_trait::async_trait,
    carbon_core::{
        datasource::{Datasource, DatasourceId, TransactionUpdate, Update, UpdateType},
        error::CarbonResult,
        metrics::{Counter, Histogram, MetricsRegistry},
        transformers::transaction_metadata_from_original_meta,
    },
    futures::StreamExt,
    solana_client::{nonblocking::rpc_client::RpcClient, rpc_client::SerializableTransaction},
    solana_commitment_config::CommitmentConfig,
    solana_hash::Hash,
    solana_transaction_status::UiConfirmedBlock,
    std::{
        str::FromStr,
        sync::{Arc, LazyLock},
        time::{Duration, Instant},
    },
    tokio::{
        sync::mpsc::{self, Receiver, Sender},
        task::JoinHandle,
    },
    tokio_util::sync::CancellationToken,
};

const CHANNEL_BUFFER_SIZE: usize = 1000;
const MAX_CONCURRENT_REQUESTS: usize = 10;
const BLOCK_INTERVAL: Duration = Duration::from_millis(100);

static BLOCKS_FETCH_TIMES_MILLIS: LazyLock<Histogram> = LazyLock::new(|| {
    Histogram::new(
        "block_crawler_blocks_fetch_times_milliseconds",
        "Time to fetch block in milliseconds",
        vec![1.0, 10.0, 50.0, 100.0, 500.0, 1000.0, 5000.0],
    )
});
static BLOCKS_FETCHED: Counter = Counter::new(
    "block_crawler_blocks_fetched_total",
    "Blocks fetched by block crawler",
);
static BLOCKS_SKIPPED: Counter = Counter::new(
    "block_crawler_blocks_skipped_total",
    "Blocks skipped by block crawler",
);
static BLOCKS_RECEIVED: Counter = Counter::new(
    "block_crawler_blocks_received_total",
    "Blocks received by task processor",
);
static TRANSACTION_PROCESS_TIME_NANOS: LazyLock<Histogram> = LazyLock::new(|| {
    Histogram::new(
        "block_crawler_transaction_process_time_nanoseconds",
        "Time to process transaction in nanoseconds",
        vec![
            1_000.0,
            10_000.0,
            100_000.0,
            1_000_000.0,
            10_000_000.0,
            100_000_000.0,
            1_000_000_000.0,
        ],
    )
});
static TRANSACTIONS_PROCESSED: Counter = Counter::new(
    "block_crawler_transactions_processed_total",
    "Transactions processed by block crawler",
);
static BLOCK_PROCESS_TIME_NANOS: LazyLock<Histogram> = LazyLock::new(|| {
    Histogram::new(
        "block_crawler_block_process_time_nanoseconds",
        "Time to process block in nanoseconds",
        vec![
            1_000.0,
            10_000.0,
            100_000.0,
            1_000_000.0,
            10_000_000.0,
            100_000_000.0,
            1_000_000_000.0,
        ],
    )
});
static BLOCKS_PROCESSED: Counter = Counter::new(
    "block_crawler_blocks_processed_total",
    "Blocks processed by block crawler",
);

fn register_block_crawler_metrics() {
    let registry = MetricsRegistry::global();
    registry.register_counter(&BLOCKS_FETCHED);
    registry.register_counter(&BLOCKS_SKIPPED);
    registry.register_counter(&BLOCKS_RECEIVED);
    registry.register_counter(&TRANSACTIONS_PROCESSED);
    registry.register_counter(&BLOCKS_PROCESSED);
    registry.register_histogram(&BLOCKS_FETCH_TIMES_MILLIS);
    registry.register_histogram(&TRANSACTION_PROCESS_TIME_NANOS);
    registry.register_histogram(&BLOCK_PROCESS_TIME_NANOS);
}

/// RpcBlockCrawler is a datasource that crawls the Solana blockchain for blocks
/// and sends them to the sender. It uses a channel to send blocks to the task
/// processor.
pub struct RpcBlockCrawler {
    pub rpc_url: String,
    pub start_slot: u64,
    pub end_slot: Option<u64>,
    pub block_interval: Duration,
    pub block_config: RpcBlockConfig,
    pub max_concurrent_requests: usize,
    pub channel_buffer_size: usize,
}

impl RpcBlockCrawler {
    pub fn new(
        rpc_url: String,
        start_slot: u64,
        end_slot: Option<u64>,
        block_interval: Option<Duration>,
        block_config: RpcBlockConfig,
        max_concurrent_requests: Option<usize>,
        channel_buffer_size: Option<usize>,
    ) -> Self {
        Self {
            rpc_url,
            start_slot,
            end_slot,
            block_config,
            block_interval: block_interval.unwrap_or(BLOCK_INTERVAL),
            max_concurrent_requests: max_concurrent_requests.unwrap_or(MAX_CONCURRENT_REQUESTS),
            channel_buffer_size: channel_buffer_size.unwrap_or(CHANNEL_BUFFER_SIZE),
        }
    }
}

#[async_trait]
impl Datasource for RpcBlockCrawler {
    async fn consume(
        &self,
        id: DatasourceId,
        sender: Sender<(Update, DatasourceId)>,
        cancellation_token: CancellationToken,
    ) -> CarbonResult<()> {
        register_block_crawler_metrics();
        let rpc_client = Arc::new(RpcClient::new_with_commitment(
            self.rpc_url.clone(),
            self.block_config
                .commitment
                .unwrap_or(CommitmentConfig::confirmed()),
        ));
        let (block_sender, block_receiver) = mpsc::channel(self.channel_buffer_size);

        // Internal token so we can stop the producer when the consumer exits
        // without cancelling the pipeline-wide token. It is a child token, so
        // a pipeline cancellation still propagates to both tasks.
        let internal_token = cancellation_token.child_token();

        let block_fetcher = block_fetcher(
            rpc_client,
            self.start_slot,
            self.end_slot,
            self.block_interval,
            self.block_config,
            block_sender,
            self.max_concurrent_requests,
            internal_token.clone(),
        );

        let task_processor = task_processor(block_receiver, sender, id, internal_token.clone());

        // `consume` owns the whole lifetime of the datasource: wait for both
        // tasks and surface their results instead of detaching them.
        match futures::future::select(block_fetcher, task_processor).await {
            futures::future::Either::Left((fetch_result, remaining_processor)) => {
                // The producer finished; let the consumer drain the channel.
                let process_result = remaining_processor.await;
                fetch_result.map_err(|e| {
                    carbon_core::error::Error::FailedToConsumeDatasource(e.to_string())
                })??;
                process_result.map_err(|e| {
                    carbon_core::error::Error::FailedToConsumeDatasource(e.to_string())
                })??;
            }
            futures::future::Either::Right((process_result, remaining_fetcher)) => {
                // The consumer finished; stop the producer so it does not keep
                // hitting the RPC node with nowhere to deliver.
                internal_token.cancel();
                let fetch_result = remaining_fetcher.await;
                process_result.map_err(|e| {
                    carbon_core::error::Error::FailedToConsumeDatasource(e.to_string())
                })??;
                fetch_result.map_err(|e| {
                    carbon_core::error::Error::FailedToConsumeDatasource(e.to_string())
                })??;
            }
        }

        Ok(())
    }

    fn update_types(&self) -> Vec<UpdateType> {
        vec![UpdateType::Transaction]
    }
}

#[allow(clippy::too_many_arguments)]
fn block_fetcher(
    rpc_client: Arc<RpcClient>,
    start_slot: u64,
    end_slot: Option<u64>,
    block_interval: Duration,
    block_config: RpcBlockConfig,
    block_sender: Sender<(u64, UiConfirmedBlock)>,
    max_concurrent_requests: usize,
    cancellation_token: CancellationToken,
) -> JoinHandle<CarbonResult<()>> {
    let rpc_client_clone = rpc_client.clone();
    tokio::spawn(async move {
        let fetch_stream_task = async {
            let fetch_stream = async_stream::stream! {
                let mut current_slot = start_slot;
                let mut latest_slot = current_slot;
                loop {
                    if let Some(end) = end_slot {
                        if current_slot > end {
                            break;
                        }
                    } else {
                        if current_slot >= latest_slot {
                            match rpc_client_clone.get_slot().await {
                                Ok(slot) => {
                                    latest_slot = slot;
                                    if current_slot > latest_slot {
                                        log::debug!(
                                            "Waiting for new blocks... Current: {current_slot}, Latest: {latest_slot}"
                                        );
                                        tokio::time::sleep(block_interval).await;
                                        continue;
                                    }
                                }
                                Err(e) => {
                                    log::error!("Error fetching latest slot: {e:?}");
                                    tokio::time::sleep(block_interval).await;
                                    continue;
                                }
                            }
                        }
                        if latest_slot - current_slot > 100 {
                            log::debug!(
                                "Current slot {} is behind latest slot {} by {}",
                                current_slot,
                                latest_slot,
                                latest_slot - current_slot
                            );
                        }
                    }
                    yield current_slot;
                    current_slot += 1;
                }
            };

            let mut fetch_stream = Box::pin(
                fetch_stream
                    .map(|slot| {
                        let rpc_client = Arc::clone(&rpc_client);

                        async move {
                            let start = Instant::now();
                            match rpc_client.get_block_with_config(slot, block_config).await {
                                Ok(block) => {
                                    let time_taken = start.elapsed().as_millis();
                                    BLOCKS_FETCH_TIMES_MILLIS.record(time_taken as f64);
                                    BLOCKS_FETCHED.inc();
                                    Some((slot, block))
                                }
                                Err(e) => {
                                    // https://support.quicknode.com/hc/en-us/articles/16459608696721-Solana-RPC-Error-Code-Reference
                                    // solana skippable errors
                                    // -32004, // Block not available for slot x
                                    // -32007, // Slot {} was skipped, or missing due to ledger jump to
                                    // recent snapshot -32009, // Slot
                                    // {} was skipped, or missing in long-term storage
                                    if e.to_string().contains("-32009")
                                        || e.to_string().contains("-32004")
                                        || e.to_string().contains("-32007")
                                    {
                                        BLOCKS_SKIPPED.inc();
                                    } else {
                                        log::error!("Error fetching block at slot {slot}: {e:?}");
                                    }
                                    None
                                }
                            }
                        }
                    })
                    .buffer_unordered(max_concurrent_requests),
            );

            while let Some(result) = fetch_stream.next().await {
                if let Some((slot, block)) = result {
                    if let Err(e) = block_sender.send((slot, block)).await {
                        // The consumer is gone; stop fetching instead of
                        // hammering the RPC node with nowhere to deliver.
                        log::warn!("Stopping block fetcher, consumer is gone: {e:?}");
                        break;
                    }
                }
            }

            Ok(())
        };

        tokio::select! {
            _ = cancellation_token.cancelled() => {
                log::info!("Cancelling RPC Crawler block fetcher...");
                Ok(())
            }
            result = fetch_stream_task => result,
        }
    })
}

/// Process the block and send the transactions to the sender
fn task_processor(
    block_receiver: Receiver<(u64, UiConfirmedBlock)>,
    sender: Sender<(Update, DatasourceId)>,
    id: DatasourceId,
    cancellation_token: CancellationToken,
) -> JoinHandle<CarbonResult<()>> {
    let mut block_receiver = block_receiver;
    let sender = sender.clone();
    let id_for_loop = id.clone();

    tokio::spawn(async move {
        loop {
            tokio::select! {
            _ = cancellation_token.cancelled() => {
                log::info!("Cancelling RPC Crawler task processor...");
                break;
            }
            maybe_block = block_receiver.recv() => {
                match maybe_block {
                    Some((slot, block)) => {
                        BLOCKS_RECEIVED.inc();
                        let block_start_time = Instant::now();
                        let block_hash = Hash::from_str(&block.blockhash).ok();
                        if let Some(transactions) = block.transactions {
                            for (tx_index, encoded_transaction_with_status_meta) in transactions.into_iter().enumerate() {
                                let start_time = std::time::Instant::now();

                                let meta_original = if let Some(meta) = encoded_transaction_with_status_meta.clone().meta {
                                    meta
                                } else {
                                    continue;
                                };

                                if meta_original.status.is_err() {
                                    continue;
                                }

                                let Some(decoded_transaction) = encoded_transaction_with_status_meta.transaction.decode() else {
                                    log::error!("Failed to decode transaction: {encoded_transaction_with_status_meta:?}");
                                    continue;
                                };

                                let Ok(meta_needed) = transaction_metadata_from_original_meta(meta_original) else {
                                    log::error!("Error getting metadata from transaction original meta.");
                                    continue;
                                };

                                let update = Update::Transaction(Box::new(TransactionUpdate {
                                    signature: *decoded_transaction.get_signature(),
                                    transaction: decoded_transaction.clone(),
                                    meta: meta_needed,
                                    is_vote: false,
                                    slot,
                                    index: Some(tx_index as u64),
                                    block_time: block.block_time,
                                    block_hash,
                                    bank_id: None,
                                }));

                                TRANSACTION_PROCESS_TIME_NANOS.record(start_time.elapsed().as_nanos() as f64);
                                TRANSACTIONS_PROCESSED.inc();

                                // Race the send against cancellation so a stalled
                                // pipeline cannot block shutdown forever.
                                let send_result = tokio::select! {
                                    _ = cancellation_token.cancelled() => {
                                        log::info!("Cancelling RPC Crawler task processor while sending...");
                                        return Ok(());
                                    }
                                    result = sender.send((update, id_for_loop.clone())) => result,
                                };

                                if let Err(err) = send_result {
                                    log::error!("Error sending transaction update: {err:?}");
                                    return Err(
                                        carbon_core::error::Error::FailedToConsumeDatasource(
                                            err.to_string(),
                                        ),
                                    );
                                }
                            }
                        }
                        BLOCK_PROCESS_TIME_NANOS.record(block_start_time.elapsed().as_nanos() as f64);
                        BLOCKS_PROCESSED.inc();
                    }
                    None => {
                        break;
                    }
                }
            }}
        }

        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_block_fetcher_with_end_slot() {
        let rpc_client = Arc::new(RpcClient::new_with_commitment(
            "https://api.mainnet-beta.solana.com/".to_string(),
            CommitmentConfig::confirmed(),
        ));
        let block_interval = Duration::from_millis(100);
        let cancellation_token = CancellationToken::new();
        let (block_sender, mut block_receiver) = mpsc::channel(1);

        let block_config = RpcBlockConfig {
            max_supported_transaction_version: Some(1),
            ..Default::default()
        };

        // Start block_fetcher
        let block_fetcher = block_fetcher(
            rpc_client,
            328837890,
            Some(328837901),
            block_interval,
            block_config,
            block_sender,
            1,
            cancellation_token.clone(),
        );

        // Create a task to receive blocks
        let receiver_task = tokio::spawn(async move {
            let mut received_blocks = Vec::new();

            while let Some((slot, block)) = block_receiver.recv().await {
                received_blocks.push((slot, block));

                if received_blocks.len() == 2 {
                    break;
                }
            }
            received_blocks
        });

        tokio::spawn(async move {
            block_fetcher
                .await
                .expect("Block fetcher should not panic")
                .expect("Block fetcher should not fail");
        });

        // Wait for both block_fetcher and receiver task to complete
        let exit_reason = tokio::select! {
            result = receiver_task => {
                let received_blocks = result.expect("Receiver task should not panic");
                println!("Received {} blocks", received_blocks.len());

                for (slot, block) in received_blocks {
                    println!("Block at slot {}: {} transactions",
                        slot,
                        block.transactions.map(|t| t.len()).unwrap_or(0)
                    );
                }
                "receiver_completed"
            }
            _ = cancellation_token.cancelled() => {
                println!("Cancellation token triggered");
                "cancellation_token"
            }
            _ = tokio::time::sleep(Duration::from_secs(30)) => {
                println!("Timeout");
                "timeout"
            }
        };

        assert_eq!(
            exit_reason, "receiver_completed",
            "Test should exit because block fetcher completed"
        );
    }

    #[tokio::test]
    async fn test_block_fetcher_without_end_slot() {
        let rpc_client = Arc::new(RpcClient::new_with_commitment(
            "https://api.mainnet-beta.solana.com/".to_string(),
            CommitmentConfig::confirmed(),
        ));
        let latest_slot = rpc_client
            .get_slot()
            .await
            .expect("Failed to get last slot");

        let block_interval = Duration::from_millis(100);
        let cancellation_token = CancellationToken::new();
        let (block_sender, mut block_receiver) = mpsc::channel(1);

        let block_config = RpcBlockConfig {
            max_supported_transaction_version: Some(1),
            ..Default::default()
        };

        // Start block_fetcher
        let block_fetcher = block_fetcher(
            rpc_client,
            latest_slot,
            None,
            block_interval,
            block_config,
            block_sender,
            2,
            cancellation_token.clone(),
        );

        // Create a task to receive blocks
        let receiver_task = tokio::spawn(async move {
            let mut received_blocks = Vec::new();

            while let Some((slot, block)) = block_receiver.recv().await {
                println!("Received block at slot {slot}");
                received_blocks.push((slot, block));

                if received_blocks.len() == 2 {
                    break;
                }
            }
            received_blocks
        });

        tokio::spawn(async move {
            block_fetcher
                .await
                .expect("Block fetcher should not panic")
                .expect("Block fetcher should not fail");
        });

        // Wait for both block_fetcher and receiver task to complete
        let exit_reason = tokio::select! {
            result = receiver_task => {
                let received_blocks = result.expect("Receiver task should not panic");
                println!("Received {} blocks", received_blocks.len());

                for (slot, block) in received_blocks {
                    println!("Block at slot {}: {} transactions",
                        slot,
                        block.transactions.map(|t| t.len()).unwrap_or(0)
                    );
                }
                "receiver_completed"
            }
            _ = cancellation_token.cancelled() => {
                println!("Cancellation token triggered");
                "cancellation_token"
            }
            _ = tokio::time::sleep(Duration::from_secs(30)) => {
                println!("Timeout");
                "timeout"
            }
        };

        assert_eq!(
            exit_reason, "receiver_completed",
            "Test should exit because block fetcher completed"
        );
    }
}
