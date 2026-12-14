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
    solana_client::{
        client_error::{ClientError, ClientErrorKind},
        nonblocking::rpc_client::RpcClient,
        rpc_client::SerializableTransaction,
        rpc_custom_error::{
            JSON_RPC_SERVER_ERROR_BLOCK_NOT_AVAILABLE,
            JSON_RPC_SERVER_ERROR_BLOCK_STATUS_NOT_AVAILABLE_YET,
            JSON_RPC_SERVER_ERROR_LONG_TERM_STORAGE_SLOT_SKIPPED,
            JSON_RPC_SERVER_ERROR_SLOT_SKIPPED,
        },
        rpc_request::RpcError,
    },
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
/// How long [`fetch_block`] retries a block the node does not have yet.
const BLOCK_NOT_AVAILABLE_TIMEOUT: Duration = Duration::from_secs(30);
const BLOCK_NOT_AVAILABLE_RETRY_DELAY: Duration = Duration::from_secs(1);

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

        let block_fetcher = block_fetcher(
            rpc_client,
            self.start_slot,
            self.end_slot,
            self.block_interval,
            self.block_config,
            block_sender,
            self.max_concurrent_requests,
            cancellation_token.clone(),
        );

        let task_processor = task_processor(block_receiver, sender, id, cancellation_token.clone());

        tokio::spawn(async move {
            tokio::select! {
                _ = block_fetcher => {},
                _ = task_processor => {},
            }
        });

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
) -> JoinHandle<()> {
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

            fetch_stream
                .map(|slot| {
                    let rpc_client = Arc::clone(&rpc_client);

                    async move {
                        fetch_block(
                            &rpc_client,
                            slot,
                            block_config,
                            BLOCK_NOT_AVAILABLE_RETRY_DELAY,
                            BLOCK_NOT_AVAILABLE_TIMEOUT,
                        )
                        .await
                        .map(|block| (slot, block))
                    }
                })
                .buffer_unordered(max_concurrent_requests)
                .for_each(|result| async {
                    if let Some((slot, block)) = result {
                        if let Err(e) = block_sender.send((slot, block)).await {
                            log::error!("Failed to send block: {e:?}");
                        }
                    }
                })
                .await;
        };

        tokio::select! {
            _ = cancellation_token.cancelled() => {
                log::info!("Cancelling RPC Crawler block fetcher...");
            }
            _ = fetch_stream_task => {}
        }
    })
}

/// Fetches the block at `slot`. A node answers -32004 for a slot it has not
/// confirmed yet, a skipped one included until it is rooted (then -32007), and
/// -32014 while it is still writing the block's transaction statuses. Both are
/// retried for `retry_timeout` before the slot is given up on.
async fn fetch_block(
    rpc_client: &RpcClient,
    slot: u64,
    block_config: RpcBlockConfig,
    retry_delay: Duration,
    retry_timeout: Duration,
) -> Option<UiConfirmedBlock> {
    let first_attempt = Instant::now();
    loop {
        let start = Instant::now();
        match rpc_client.get_block_with_config(slot, block_config).await {
            Ok(block) => {
                let time_taken = start.elapsed().as_millis();
                BLOCKS_FETCH_TIMES_MILLIS.record(time_taken as f64);
                BLOCKS_FETCHED.inc();
                return Some(block);
            }
            Err(e) => {
                let code = rpc_error_code(&e);
                if matches!(
                    code,
                    Some(
                        JSON_RPC_SERVER_ERROR_BLOCK_NOT_AVAILABLE
                            | JSON_RPC_SERVER_ERROR_BLOCK_STATUS_NOT_AVAILABLE_YET
                    )
                ) && first_attempt.elapsed() < retry_timeout
                {
                    tokio::time::sleep(retry_delay).await;
                    continue;
                }

                // https://support.quicknode.com/hc/en-us/articles/16459608696721-Solana-RPC-Error-Code-Reference
                if matches!(
                    code,
                    Some(
                        JSON_RPC_SERVER_ERROR_BLOCK_NOT_AVAILABLE
                            | JSON_RPC_SERVER_ERROR_SLOT_SKIPPED
                            | JSON_RPC_SERVER_ERROR_LONG_TERM_STORAGE_SLOT_SKIPPED
                    )
                ) {
                    BLOCKS_SKIPPED.inc();
                } else {
                    log::error!("Error fetching block at slot {slot}: {e:?}");
                }
                return None;
            }
        }
    }
}

fn rpc_error_code(error: &ClientError) -> Option<i64> {
    match error.kind() {
        ClientErrorKind::RpcError(RpcError::RpcResponseError { code, .. }) => Some(*code),
        _ => None,
    }
}

/// Process the block and send the transactions to the sender
fn task_processor(
    block_receiver: Receiver<(u64, UiConfirmedBlock)>,
    sender: Sender<(Update, DatasourceId)>,
    id: DatasourceId,
    cancellation_token: CancellationToken,
) -> JoinHandle<()> {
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

                                if let Err(err) = sender.send((update, id_for_loop.clone())).await {
                                    log::error!("Error sending transaction update: {err:?}");
                                    break;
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
    })
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        solana_client::{
            rpc_client::RpcClientConfig,
            rpc_request::{RpcRequest, RpcResponseErrorData},
            rpc_sender::{RpcSender, RpcTransportStats},
        },
        std::{
            collections::VecDeque,
            sync::{
                atomic::{AtomicUsize, Ordering},
                Mutex,
            },
        },
    };

    /// Answers each `getBlock` with the next scripted block or error code.
    struct ScriptedSender {
        responses: Mutex<VecDeque<Result<UiConfirmedBlock, i64>>>,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl RpcSender for ScriptedSender {
        async fn send(
            &self,
            _request: RpcRequest,
            _params: serde_json::Value,
        ) -> Result<serde_json::Value, ClientError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let mut responses = self.responses.lock().unwrap();
            // The last response repeats.
            let response = match responses.len() {
                1 => responses.front().cloned(),
                _ => responses.pop_front(),
            };
            match response.expect("no scripted response") {
                Ok(block) => Ok(serde_json::to_value(block).unwrap()),
                Err(code) => Err(ClientErrorKind::RpcError(RpcError::RpcResponseError {
                    code,
                    message: String::new(),
                    data: RpcResponseErrorData::Empty,
                })
                .into()),
            }
        }

        fn get_transport_stats(&self) -> RpcTransportStats {
            RpcTransportStats::default()
        }

        fn url(&self) -> String {
            "scripted".to_string()
        }
    }

    fn scripted_client(
        responses: Vec<Result<UiConfirmedBlock, i64>>,
    ) -> (RpcClient, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let sender = ScriptedSender {
            responses: Mutex::new(responses.into()),
            calls: calls.clone(),
        };
        let client = RpcClient::new_sender(
            sender,
            RpcClientConfig::with_commitment(CommitmentConfig::confirmed()),
        );
        (client, calls)
    }

    fn block() -> UiConfirmedBlock {
        UiConfirmedBlock {
            previous_blockhash: String::new(),
            blockhash: "11111111111111111111111111111111".to_string(),
            parent_slot: 9,
            transactions: Some(Vec::new()),
            signatures: None,
            rewards: None,
            num_reward_partitions: None,
            block_time: None,
            block_height: None,
        }
    }

    async fn fetch(client: &RpcClient, retry_timeout: Duration) -> Option<UiConfirmedBlock> {
        fetch_block(
            client,
            10,
            RpcBlockConfig::default(),
            Duration::from_millis(1),
            retry_timeout,
        )
        .await
    }

    #[tokio::test]
    async fn fetch_block_retries_a_block_that_is_not_available_yet() {
        let (client, calls) = scripted_client(vec![
            Err(JSON_RPC_SERVER_ERROR_BLOCK_NOT_AVAILABLE),
            Err(JSON_RPC_SERVER_ERROR_BLOCK_STATUS_NOT_AVAILABLE_YET),
            Ok(block()),
        ]);

        assert_eq!(fetch(&client, Duration::from_secs(5)).await, Some(block()));
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn fetch_block_does_not_retry_a_skipped_slot() {
        let (client, calls) = scripted_client(vec![Err(JSON_RPC_SERVER_ERROR_SLOT_SKIPPED)]);

        assert_eq!(fetch(&client, Duration::from_secs(5)).await, None);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn fetch_block_gives_up_on_a_block_that_never_becomes_available() {
        let (client, calls) = scripted_client(vec![Err(JSON_RPC_SERVER_ERROR_BLOCK_NOT_AVAILABLE)]);

        assert_eq!(fetch(&client, Duration::from_millis(200)).await, None);
        assert!(calls.load(Ordering::SeqCst) > 1);
    }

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
            block_fetcher.await.expect("Block fetcher should not panic");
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
            block_fetcher.await.expect("Block fetcher should not panic");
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
