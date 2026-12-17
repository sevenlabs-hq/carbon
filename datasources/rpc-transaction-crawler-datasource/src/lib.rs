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
        nonblocking::rpc_client::RpcClient, rpc_client::GetConfirmedSignaturesForAddress2Config,
        rpc_config::RpcTransactionConfig,
    },
    solana_commitment_config::CommitmentConfig,
    solana_pubkey::Pubkey,
    solana_signature::Signature,
    solana_transaction_status::{
        EncodedConfirmedTransactionWithStatusMeta, UiLoadedAddresses, UiTransactionEncoding,
    },
    std::{
        collections::HashSet,
        str::FromStr,
        sync::{Arc, LazyLock},
        time::Duration,
    },
    tokio::{
        sync::mpsc::{self, Receiver, Sender},
        task::JoinHandle,
        time::Instant,
    },
    tokio_util::sync::CancellationToken,
};

static SIGNATURES_FETCH_TIMES_MILLIS: LazyLock<Histogram> = LazyLock::new(|| {
    Histogram::new(
        "transaction_crawler_signatures_fetch_times_milliseconds",
        "Time to fetch signatures in milliseconds",
        vec![1.0, 10.0, 50.0, 100.0, 500.0, 1000.0, 5000.0],
    )
});
static SIGNATURES_FETCHED: Counter = Counter::new(
    "transaction_crawler_signatures_fetched_total",
    "Signatures fetched by transaction crawler",
);
static TRANSACTION_FETCH_TIMES_MILLIS: LazyLock<Histogram> = LazyLock::new(|| {
    Histogram::new(
        "transaction_crawler_transaction_fetch_times_milliseconds",
        "Time to fetch transaction in milliseconds",
        vec![1.0, 10.0, 50.0, 100.0, 500.0, 1000.0, 5000.0],
    )
});
static TRANSACTIONS_FETCHED: Counter = Counter::new(
    "transaction_crawler_transactions_fetched_total",
    "Transactions fetched by transaction crawler",
);
static TRANSACTION_PROCESS_TIME_MILLIS: LazyLock<Histogram> = LazyLock::new(|| {
    Histogram::new(
        "transaction_crawler_transaction_process_time_milliseconds",
        "Time to process transaction in milliseconds",
        vec![1.0, 10.0, 50.0, 100.0, 500.0, 1000.0, 5000.0],
    )
});

fn register_transaction_crawler_metrics() {
    let registry = MetricsRegistry::global();
    registry.register_counter(&SIGNATURES_FETCHED);
    registry.register_counter(&TRANSACTIONS_FETCHED);
    registry.register_histogram(&SIGNATURES_FETCH_TIMES_MILLIS);
    registry.register_histogram(&TRANSACTION_FETCH_TIMES_MILLIS);
    registry.register_histogram(&TRANSACTION_PROCESS_TIME_MILLIS);
}

#[derive(Debug, Clone)]
pub struct Filters {
    pub accounts: Option<Vec<Pubkey>>,
    pub before_signature: Option<Signature>,
    pub until_signature: Option<Signature>,
}

impl Filters {
    pub const fn new(
        accounts: Option<Vec<Pubkey>>,
        before_signature: Option<Signature>,
        until_signature: Option<Signature>,
    ) -> Self {
        Filters {
            accounts,
            before_signature,
            until_signature,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RetryConfig {
    pub max_retries: u32,
    pub initial_backoff_ms: u64,
    pub max_backoff_ms: u64,
    pub backoff_multiplier: f64,
}

impl RetryConfig {
    pub const fn new(
        max_retries: u32,
        initial_backoff_ms: u64,
        max_backoff_ms: u64,
        backoff_multiplier: f64,
    ) -> Self {
        RetryConfig {
            max_retries,
            initial_backoff_ms,
            max_backoff_ms,
            backoff_multiplier,
        }
    }

    pub const fn default() -> Self {
        RetryConfig {
            max_retries: 3,
            initial_backoff_ms: 1000,
            max_backoff_ms: 10000,
            backoff_multiplier: 2.0,
        }
    }

    pub const fn no_retry() -> Self {
        RetryConfig {
            max_retries: 0,
            initial_backoff_ms: 0,
            max_backoff_ms: 0,
            backoff_multiplier: 0.0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ConnectionConfig {
    pub batch_limit: usize,
    pub polling_interval: Duration,
    pub max_concurrent_requests: usize,
    pub max_signature_channel_size: Option<usize>,
    pub max_transaction_channel_size: Option<usize>,
    pub retry_config: RetryConfig,
    /// When false, updates are dropped with a warning while the pipeline's channel is full.
    pub blocking_send: bool,
}

impl ConnectionConfig {
    pub const fn new(
        batch_limit: usize,
        polling_interval: Duration,
        max_concurrent_requests: usize,
        retry_config: RetryConfig,
        max_signature_channel_size: Option<usize>, // None will default to 1000
        max_transaction_channel_size: Option<usize>, // None will default to 1000
        blocking_send: bool,
    ) -> Self {
        ConnectionConfig {
            batch_limit,
            polling_interval,
            max_concurrent_requests,
            retry_config,
            max_signature_channel_size,
            max_transaction_channel_size,
            blocking_send,
        }
    }

    pub const fn default() -> Self {
        ConnectionConfig {
            batch_limit: 100,
            polling_interval: Duration::from_secs(5),
            max_concurrent_requests: 5,
            retry_config: RetryConfig::default(),
            max_signature_channel_size: None,
            max_transaction_channel_size: None,
            blocking_send: true,
        }
    }
}

pub struct RpcTransactionCrawler {
    pub rpc_url: String,
    pub account: Pubkey,
    pub connection_config: ConnectionConfig,
    pub filters: Filters,
    pub commitment: Option<CommitmentConfig>,
}

impl RpcTransactionCrawler {
    pub const fn new(
        rpc_url: String,
        account: Pubkey,
        connection_config: ConnectionConfig,
        filters: Filters,
        commitment: Option<CommitmentConfig>,
    ) -> Self {
        RpcTransactionCrawler {
            rpc_url,
            account,
            connection_config,
            filters,
            commitment,
        }
    }
}

#[async_trait]
impl Datasource for RpcTransactionCrawler {
    async fn consume(
        &self,
        id: DatasourceId,
        sender: Sender<(Update, DatasourceId)>,
        cancellation_token: CancellationToken,
    ) -> CarbonResult<()> {
        register_transaction_crawler_metrics();
        let rpc_client = Arc::new(RpcClient::new_with_commitment(
            self.rpc_url.clone(),
            self.commitment.unwrap_or(CommitmentConfig::confirmed()),
        ));
        let account = self.account;
        let filters = self.filters.clone();
        let sender = sender.clone();
        let commitment = self.commitment;

        let (signature_sender, signature_receiver) = mpsc::channel(
            self.connection_config
                .max_signature_channel_size
                .unwrap_or(1000),
        );
        let (transaction_sender, transaction_receiver) = mpsc::channel(
            self.connection_config
                .max_transaction_channel_size
                .unwrap_or(1000),
        );

        // Internal token so we can stop the upstream stages when the last one
        // exits, without cancelling the pipeline-wide token. It is a child
        // token, so a pipeline cancellation still propagates to every stage.
        let internal_token = cancellation_token.child_token();

        let signature_fetcher = signature_fetcher(
            rpc_client.clone(),
            account,
            self.connection_config.clone(),
            signature_sender,
            filters.clone(),
            commitment,
            internal_token.clone(),
        );

        let transaction_fetcher = transaction_fetcher(
            rpc_client,
            signature_receiver,
            transaction_sender,
            self.connection_config.clone(),
            commitment,
            internal_token.clone(),
        );

        let task_processor = task_processor(
            transaction_receiver,
            sender,
            id,
            filters,
            internal_token.clone(),
            self.connection_config.clone(),
        );

        // The three stages form a chain:
        //   signature_fetcher -> transaction_fetcher -> task_processor
        // `consume` owns the whole lifetime of the datasource. Wait for the
        // last stage first: if it exits, stop the upstream stages and wait for
        // them. If an upstream stage exits on its own, the channels close and
        // the cascade ends the downstream stages naturally.
        let process_result = task_processor.await;
        internal_token.cancel();
        let fetch_result = transaction_fetcher.await;
        let signature_result = signature_fetcher.await;

        let join_error = |e: tokio::task::JoinError| {
            carbon_core::error::Error::FailedToConsumeDatasource(e.to_string())
        };
        process_result.map_err(join_error)??;
        fetch_result.map_err(join_error)??;
        signature_result.map_err(join_error)??;

        Ok(())
    }

    fn update_types(&self) -> Vec<UpdateType> {
        vec![UpdateType::Transaction]
    }
}

#[allow(clippy::too_many_arguments)]
fn signature_fetcher(
    rpc_client: Arc<RpcClient>,
    account: Pubkey,
    connection_config: ConnectionConfig,
    signature_sender: Sender<Signature>,
    filters: Filters,
    commitment: Option<CommitmentConfig>,
    cancellation_token: CancellationToken,
) -> JoinHandle<CarbonResult<()>> {
    let rpc_client = Arc::clone(&rpc_client);
    let filters = filters.clone();
    let signature_sender = signature_sender.clone();

    tokio::spawn(async move {
        let mut last_fetched_signature = filters.before_signature;
        let mut until_signature = filters.until_signature;
        let mut most_recent_signature: Option<Signature> = None;
        loop {
            tokio::select! {
                _ = cancellation_token.cancelled() => {
                    log::info!("Cancelling RPC Crawler signature fetcher...");
                    break;
                }
                result = async {
                    let mut retries = 0;
                    let mut backoff = connection_config.retry_config.initial_backoff_ms;

                    loop {
                        match rpc_client.get_signatures_for_address_with_config(
                            &account,
                            GetConfirmedSignaturesForAddress2Config {
                                before: last_fetched_signature,
                                until: until_signature,
                                limit: Some(connection_config.batch_limit),
                                commitment: Some(commitment.unwrap_or(CommitmentConfig::confirmed())),
                            }
                        ).await {
                            Ok(signatures) => {
                                let start = Instant::now();

                                if signatures.is_empty() {
                                    // no more signatures to fetch, so we've gone through
                                    // all transactions that have been sent up until we started polling for signatures
                                    // update `last_fetched_signature` to None so we can detect newly sent transactions
                                    last_fetched_signature = None;
                                    if most_recent_signature.is_some() {
                                            // set the `until` signature to the most recent signature
                                            // this will prevent reindexing old transactions
                                            until_signature = most_recent_signature;
                                            // set the most recent signature to None
                                            // this will prevent reindexing old transactions
                                            // after we run out of new
                                            most_recent_signature = None;
                                    }
                                     tokio::time::sleep(connection_config.polling_interval).await;
                                    break;
                                }

                                // if we have not seen a signature, then update the most recent signature
                                // on subsequent loop's, this will prevent us from reindexing already seen transactions
                                if most_recent_signature.is_none() {
                                    match Signature::from_str(&signatures[0].signature) {
                                        Ok(sig) => most_recent_signature = Some(sig),
                                        Err(e) => {
                                            log::error!("Invalid signature: {e:?}");
                                        }
                                    }
                                }

                                for sig_info in signatures.iter() {
                                    let signature = match Signature::from_str(&sig_info.signature) {
                                        Ok(sig) => sig,
                                        Err(e) => {
                                            log::error!("Invalid signature: {e:?}");
                                            continue;
                                        }
                                    };

                                    if let Err(e) = signature_sender.send(signature).await {
                                        // A closed channel during shutdown is not a
                                        // failure, so stop cleanly.
                                        if cancellation_token.is_cancelled() {
                                            return Ok(());
                                        }
                                        log::warn!(
                                            "Stopping signature fetcher, consumer is gone: {e:?}"
                                        );
                                        return Err(
                                            carbon_core::error::Error::FailedToConsumeDatasource(
                                                e.to_string(),
                                            ),
                                        );
                                    }
                                }

                                last_fetched_signature = signatures
                                    .last()
                                    .and_then(|s| Signature::from_str(&s.signature).ok());

                                let time_taken = start.elapsed().as_millis();
                                SIGNATURES_FETCH_TIMES_MILLIS.record(time_taken as f64);
                                SIGNATURES_FETCHED.inc_by(signatures.len() as u64);

                                break;
                            }
                            Err(e) => {
                                if retries >= connection_config.retry_config.max_retries {
                                    log::error!("Failed to fetch signatures after {retries} retries: {e:?}");
                                    break;
                                }

                                log::warn!(
                                    "Failed to fetch signatures (attempt {}/{}), retrying in {}ms: {:?}",
                                    retries + 1,
                                    connection_config.retry_config.max_retries,
                                    backoff,
                                    e
                                );

                                tokio::time::sleep(Duration::from_millis(backoff)).await;
                                retries += 1;
                                backoff = (backoff as f64 * connection_config.retry_config.backoff_multiplier) as u64;
                                backoff = backoff.min(connection_config.retry_config.max_backoff_ms);
                            }
                        }
                    }

                    Ok(())
                } => result?,
            }
        }

        Ok(())
    })
}

fn transaction_fetcher(
    rpc_client: Arc<RpcClient>,
    signature_receiver: Receiver<Signature>,
    transaction_sender: Sender<(Signature, EncodedConfirmedTransactionWithStatusMeta)>,
    connection_config: ConnectionConfig,
    commitment: Option<CommitmentConfig>,
    cancellation_token: CancellationToken,
) -> JoinHandle<CarbonResult<()>> {
    let rpc_client = Arc::clone(&rpc_client);
    let transaction_sender = transaction_sender.clone();
    let mut signature_receiver = signature_receiver;

    tokio::spawn(async move {
        let fetch_stream_task = async {
            let fetch_stream = async_stream::stream! {
                while let Some(signature) = signature_receiver.recv().await {
                    yield signature;
                }
            };

            let mut fetch_stream = Box::pin(
                fetch_stream
                    .map(|signature| {
                        let connection_config = connection_config.clone();
                        let rpc_client = Arc::clone(&rpc_client);
                        async move {
                            let start = Instant::now();
                            let mut retries = 0;
                            let mut backoff = connection_config.retry_config.initial_backoff_ms;

                            loop {
                                match rpc_client.get_transaction_with_config(
                                    &signature,
                                    RpcTransactionConfig {
                                        encoding: Some(UiTransactionEncoding::Base64),
                                        commitment: Some(
                                            commitment.unwrap_or(CommitmentConfig::confirmed()),
                                        ),
                                        max_supported_transaction_version: Some(1),
                                        min_context_slot: None,
                                    },
                                ).await {
                                    Ok(tx) => {
                                        let time_taken = start.elapsed().as_millis();
                                        TRANSACTION_FETCH_TIMES_MILLIS.record(time_taken as f64);
                                        return Some((signature, tx));
                                    }
                                    Err(e) => {
                                        if retries >= connection_config.retry_config.max_retries {
                                            log::error!("Failed to fetch transaction {signature} after {retries} retries: {e:?}");
                                            return None;
                                        }

                                        log::warn!(
                                            "Failed to fetch transaction {} (attempt {}/{}), retrying in {}ms: {:?}",
                                            signature,
                                            retries + 1,
                                            connection_config.retry_config.max_retries,
                                            backoff,
                                            e
                                        );

                                        tokio::time::sleep(Duration::from_millis(backoff)).await;
                                        retries += 1;
                                        backoff = (backoff as f64 * connection_config.retry_config.backoff_multiplier) as u64;
                                        backoff = backoff.min(connection_config.retry_config.max_backoff_ms);
                                    }
                                }
                            }
                        }
                    })
                    .buffer_unordered(connection_config.max_concurrent_requests),
            );

            while let Some(result) = fetch_stream.next().await {
                TRANSACTIONS_FETCHED.inc();
                if let Some((signature, fetched_transaction)) = result {
                    if let Err(e) = transaction_sender
                        .send((signature, fetched_transaction))
                        .await
                    {
                        // The next stage is gone; stop fetching transactions.
                        log::warn!("Stopping transaction fetcher, consumer is gone: {e:?}");
                        break;
                    }
                }
            }

            Ok(())
        };

        tokio::select! {
            _ = cancellation_token.cancelled() => {
                log::info!("Cancelling RPC Crawler transaction fetcher...");
                Ok(())
            }
            result = fetch_stream_task => result,
        }
    })
}

fn task_processor(
    transaction_receiver: Receiver<(Signature, EncodedConfirmedTransactionWithStatusMeta)>,
    sender: Sender<(Update, DatasourceId)>,
    id: DatasourceId,
    filters: Filters,
    cancellation_token: CancellationToken,
    connection_config: ConnectionConfig,
) -> JoinHandle<CarbonResult<()>> {
    let mut transaction_receiver = transaction_receiver;
    let sender = sender.clone();
    let id_for_loop = id.clone();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = cancellation_token.cancelled() => {
                    log::info!("Cancelling RPC Crawler task processor...");
                    break;
                }
                maybe_transaction = transaction_receiver.recv() => {
                    // `None` means upstream closed the channel and nothing is
                    // left to process, so this stage is done. Using a pattern
                    // here (`Some(..) =`) would silently disable the branch and
                    // leave this stage waiting for cancellation forever.
                    let Some((signature, fetched_transaction)) = maybe_transaction else {
                        break;
                    };
                    let start = Instant::now();
                    let transaction = fetched_transaction.transaction;

                    let meta_original = if let Some(meta) = transaction.clone().meta {
                        meta
                    } else {
                        log::warn!("Meta is malformed for transaction: {signature:?}");
                        continue;
                    };

                    if meta_original.status.is_err() {
                        continue;
                    }

                    let Some(decoded_transaction) = transaction.transaction.decode() else {
                        log::error!("Failed to decode transaction: {transaction:?}");
                        continue;
                    };

                    if let Some(accounts) = &filters.accounts {
                        let account_set: HashSet<Pubkey> = accounts.iter().cloned().collect();

                        let static_accounts = decoded_transaction.message.static_account_keys();

                        let loaded_addresses =
                            meta_original
                                .loaded_addresses
                                .clone()
                                .unwrap_or_else(|| UiLoadedAddresses {
                                    writable: vec![],
                                    readonly: vec![],
                                });

                        let all_accounts: HashSet<Pubkey> = static_accounts
                            .iter()
                            .cloned()
                            .chain(
                                loaded_addresses
                                    .writable
                                    .iter()
                                    .filter_map(|s| Pubkey::from_str(s).ok()),
                            )
                            .chain(
                                loaded_addresses
                                    .readonly
                                    .iter()
                                    .filter_map(|s| Pubkey::from_str(s).ok()),
                            )
                            .collect();

                        if !all_accounts
                            .iter()
                            .any(|account| account_set.contains(account))
                        {
                            continue;
                        }
                    }

                    let Ok(meta_needed) = transaction_metadata_from_original_meta(meta_original) else {
                        log::error!("Error getting metadata from transaction original meta.");
                        continue;
                    };

                    let update = Update::Transaction(Box::new(TransactionUpdate {
                        signature,
                        transaction: decoded_transaction.clone(),
                        meta: meta_needed,
                        is_vote: false,
                        slot: fetched_transaction.slot,
                        index: None,
                        block_time: fetched_transaction.block_time,
                        block_hash: None,
                        bank_id: None,
                    }));

                    TRANSACTION_PROCESS_TIME_MILLIS.record(start.elapsed().as_millis() as f64);

                    if connection_config.blocking_send {
                        // Race the send against cancellation so a stalled
                        // pipeline cannot block shutdown forever.
                        let send_result = tokio::select! {
                            _ = cancellation_token.cancelled() => {
                                log::info!("Cancelling RPC Crawler task processor while sending...");
                                return Ok(());
                            }
                            result = sender.send((update.clone(), id_for_loop.clone())) => result,
                        };

                        if let Err(e) = send_result {
                            log::error!("Failed to send update: {e:?}");
                            return Err(
                                carbon_core::error::Error::FailedToConsumeDatasource(
                                    e.to_string(),
                                ),
                            );
                        }
                    } else {
                        match sender.try_send((update.clone(), id_for_loop.clone())) {
                            Ok(()) => {}
                            // Dropping an update is the configured behaviour of
                            // the non-blocking mode, so keep going.
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                log::warn!("Dropping update: pipeline channel is full");
                            }
                            // A closed pipeline channel is a real failure.
                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                log::error!("Failed to send update: pipeline channel closed");
                                return Err(
                                    carbon_core::error::Error::FailedToConsumeDatasource(
                                        "pipeline channel closed".to_string(),
                                    ),
                                );
                            }
                        }
                    }
                }
            }
        }

        Ok(())
    })
}
