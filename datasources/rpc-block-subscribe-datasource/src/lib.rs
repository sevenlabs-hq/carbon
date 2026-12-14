use {
    async_trait::async_trait,
    carbon_core::{
        datasource::{
            BlockDetails, Datasource, DatasourceDisconnection, DatasourceId, TransactionUpdate,
            Update, UpdateType,
        },
        error::CarbonResult,
        metrics::{Counter, Histogram, MetricsRegistry},
        transformers::transaction_metadata_from_original_meta,
    },
    chrono::Utc,
    core::time::Duration,
    futures::StreamExt,
    solana_client::{
        nonblocking::pubsub_client::PubsubClient,
        rpc_client::SerializableTransaction,
        rpc_config::{RpcBlockSubscribeConfig, RpcBlockSubscribeFilter},
    },
    solana_hash::Hash,
    std::{str::FromStr, sync::LazyLock},
    tokio::sync::{mpsc, mpsc::Sender},
    tokio_util::sync::CancellationToken,
};

const MAX_RECONNECTION_ATTEMPTS: u32 = 10;
const RECONNECTION_DELAY_MS: u64 = 3000;

static TRANSACTION_PROCESS_TIME_NANOS: LazyLock<Histogram> = LazyLock::new(|| {
    Histogram::new(
        "block_subscribe_transaction_process_time_nanoseconds",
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
    "block_subscribe_transactions_processed_total",
    "Transactions processed by block subscribe",
);
static BLOCK_PROCESS_TIME_NANOS: LazyLock<Histogram> = LazyLock::new(|| {
    Histogram::new(
        "block_subscribe_block_process_time_nanoseconds",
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
static BLOCKS_RECEIVED: Counter = Counter::new(
    "block_subscribe_blocks_received_total",
    "Blocks received by block subscribe",
);

fn register_block_subscribe_metrics() {
    let registry = MetricsRegistry::global();
    registry.register_counter(&TRANSACTIONS_PROCESSED);
    registry.register_counter(&BLOCKS_RECEIVED);
    registry.register_histogram(&TRANSACTION_PROCESS_TIME_NANOS);
    registry.register_histogram(&BLOCK_PROCESS_TIME_NANOS);
}

#[derive(Debug, Clone)]
pub struct Filters {
    /// With `MentionsAccountOrProgram`, transaction updates have no `index`,
    /// because the node sends only the matching transactions of each block.
    pub block_filter: RpcBlockSubscribeFilter,
    pub block_subscribe_config: Option<RpcBlockSubscribeConfig>,
}

impl Filters {
    pub const fn new(
        block_filter: RpcBlockSubscribeFilter,
        block_subscribe_config: Option<RpcBlockSubscribeConfig>,
    ) -> Self {
        Filters {
            block_filter,
            block_subscribe_config,
        }
    }
}

/// Index of a transaction in its block, given its `position` in the block
/// update.
///
/// With `MentionsAccountOrProgram`, the node drops the other transactions
/// before sending the block, so the position is not the block index and the
/// index is unknown.
fn transaction_index(block_filter: &RpcBlockSubscribeFilter, position: usize) -> Option<u64> {
    match block_filter {
        RpcBlockSubscribeFilter::All => Some(position as u64),
        RpcBlockSubscribeFilter::MentionsAccountOrProgram(_) => None,
    }
}

/// Default timeout for detecting stale connections (30 seconds)
pub const DEFAULT_STREAM_TIMEOUT_SECS: u64 = 30;

pub struct RpcBlockSubscribe {
    pub rpc_ws_url: String,
    pub filters: Filters,
    pub disconnect_notifier: Option<mpsc::Sender<DatasourceDisconnection>>,
    /// Timeout for detecting hung/stale connections. Default: 30 seconds.
    pub stream_timeout: Duration,
}

impl RpcBlockSubscribe {
    /// Creates a new RpcBlockSubscribe with default settings.
    /// Uses default stream timeout (30 seconds) and no disconnect notifier.
    pub fn new(rpc_ws_url: String, filters: Filters) -> Self {
        Self {
            rpc_ws_url,
            filters,
            disconnect_notifier: None,
            stream_timeout: Duration::from_secs(DEFAULT_STREAM_TIMEOUT_SECS),
        }
    }

    /// Creates a new RpcBlockSubscribe with a disconnect notifier.
    /// Allows tracking connection drops and missed slots.
    pub fn with_disconnect_notifier(
        rpc_ws_url: String,
        filters: Filters,
        disconnect_notifier: mpsc::Sender<DatasourceDisconnection>,
    ) -> Self {
        Self {
            rpc_ws_url,
            filters,
            disconnect_notifier: Some(disconnect_notifier),
            stream_timeout: Duration::from_secs(DEFAULT_STREAM_TIMEOUT_SECS),
        }
    }

    /// Sets a custom stream timeout for detecting stale connections.
    pub fn with_stream_timeout(mut self, timeout: Duration) -> Self {
        self.stream_timeout = timeout;
        self
    }
}

#[async_trait]
impl Datasource for RpcBlockSubscribe {
    async fn consume(
        &self,
        id: DatasourceId,
        sender: Sender<(Update, DatasourceId)>,
        cancellation_token: CancellationToken,
    ) -> CarbonResult<()> {
        register_block_subscribe_metrics();

        let mut reconnection_attempts = 0;
        let mut last_processed_slot = 0u64;
        let mut last_disconnect_time = None;
        let mut last_slot_before_disconnect = None;
        let disconnect_tx_clone = self.disconnect_notifier.clone();

        loop {
            if cancellation_token.is_cancelled() {
                log::info!("Cancellation requested, stopping reconnection attempts");
                break;
            }

            let client = match PubsubClient::new(&self.rpc_ws_url).await {
                Ok(client) => client,
                Err(err) => {
                    log::error!("Failed to create RPC subscribe client: {err}");
                    reconnection_attempts += 1;
                    if reconnection_attempts >= MAX_RECONNECTION_ATTEMPTS {
                        return Err(carbon_core::error::Error::Custom(format!(
                            "Failed to create RPC subscribe client after {MAX_RECONNECTION_ATTEMPTS} attempts: {err}"
                        )));
                    }
                    tokio::time::sleep(Duration::from_millis(RECONNECTION_DELAY_MS)).await;
                    continue;
                }
            };

            let filters = self.filters.clone();
            let block_filter = filters.block_filter.clone();
            let sender_clone = sender.clone();
            let id_for_loop = id.clone();

            let (mut block_stream, _block_unsub) = match client
                .block_subscribe(filters.block_filter, filters.block_subscribe_config)
                .await
            {
                Ok(subscription) => subscription,
                Err(err) => {
                    log::error!("Failed to subscribe to block updates: {err:?}");
                    reconnection_attempts += 1;
                    if reconnection_attempts > MAX_RECONNECTION_ATTEMPTS {
                        return Err(carbon_core::error::Error::Custom(format!(
                            "Failed to subscribe after {MAX_RECONNECTION_ATTEMPTS} attempts: {err}"
                        )));
                    }
                    tokio::time::sleep(Duration::from_millis(RECONNECTION_DELAY_MS)).await;
                    continue;
                }
            };

            reconnection_attempts = 0;

            loop {
                tokio::select! {
                    _ = cancellation_token.cancelled() => {
                        log::info!("Cancellation requested, stopping subscription...");
                        return Ok(());
                    }
                    block_event_result = tokio::time::timeout(
                        self.stream_timeout,
                        block_stream.next()
                    ) => {
                        let block_event = match block_event_result {
                            Ok(Some(event)) => event,
                            Ok(None) => {
                                log::warn!("Block stream closed");
                                if last_disconnect_time.is_none() {
                                    last_disconnect_time = Some(Utc::now());
                                    last_slot_before_disconnect = Some(last_processed_slot);
                                    log::warn!("Disconnected at slot {last_processed_slot}");
                                }
                                break;
                            }
                            Err(_) => {
                                log::warn!("Block stream timeout - no messages for {:?}", self.stream_timeout);
                                if last_disconnect_time.is_none() {
                                    last_disconnect_time = Some(Utc::now());
                                    last_slot_before_disconnect = Some(last_processed_slot);
                                    log::warn!("Disconnected at slot {last_processed_slot} (timeout)");
                                }
                                break;
                            }
                        };

                        match Some(block_event) {
                            Some(tx_event) => {
                                let slot = tx_event.context.slot;

                                if last_processed_slot > 0 {
                                    if let (Some(disconnect_time), Some(last_slot)) =
                                        (last_disconnect_time.take(), last_slot_before_disconnect.take())
                                    {
                                        let missed = slot.saturating_sub(last_slot);

                                        log::warn!("Reconnected: last_slot={last_slot}, new_slot={slot}, missed={missed}");

                                        let disconnection = DatasourceDisconnection {
                                            source: "rpc-websocket".to_string(),
                                            disconnect_time,
                                            last_slot_before_disconnect: last_slot,
                                            first_slot_after_reconnect: slot,
                                            missed_slots: missed,
                                        };

                                        if let Some(tx) = &disconnect_tx_clone {
                                            match tx.try_send(disconnection) {
                                                Ok(_) => log::warn!("Disconnection event sent successfully"),
                                                Err(e) => log::error!("Failed to send disconnection event: {e:?}"),
                                            }
                                        } else {
                                            log::warn!("No disconnect channel configured");
                                        }
                                    }
                                }

                                last_processed_slot = slot;

                                if let Some(block) = tx_event.value.block {
                                    let block_start_time = std::time::Instant::now();
                                    let block_hash = Hash::from_str(&block.blockhash).ok();
                                    let previous_block_hash = Hash::from_str(&block.previous_blockhash).ok();

                                    let block_deteils = Update::BlockDetails( BlockDetails {
                                                slot,
                                                block_hash,
                                                previous_block_hash,
                                                rewards: block.rewards,
                                                num_reward_partitions: block.num_reward_partitions,
                                                block_time: block.block_time,
                                                block_height: block.block_height,
                                        bank_id: None,
                                        executed_transaction_count: None,
                                        entries_count: None,
                                    });

                                    if let Err(err) = sender_clone.send((block_deteils, id_for_loop.clone())).await {
                                        log::error!("Error sending block details: {err:?}");
                                        break;
                                    }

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
                                                index: transaction_index(&block_filter, tx_index),
                                                block_time: block.block_time,
                                                block_hash,
                                                bank_id: None,
                                            }));

                                            TRANSACTION_PROCESS_TIME_NANOS.record(start_time.elapsed().as_nanos() as f64);
                                            TRANSACTIONS_PROCESSED.inc();

                                            if let Err(err) = sender_clone.send((update, id_for_loop.clone())).await {
                                                log::error!("Error sending transaction update: {err:?}");
                                                break;
                                            }
                                        }
                                    }

                                    BLOCK_PROCESS_TIME_NANOS.record(block_start_time.elapsed().as_nanos() as f64);
                                    BLOCKS_RECEIVED.inc();
                                }
                            }
                            None => {
                                log::warn!("Block stream has been closed, attempting to reconnect...");
                                break;
                            }
                        }
                    }
                }
            }

            tokio::time::sleep(Duration::from_millis(RECONNECTION_DELAY_MS)).await;
        }

        Ok(())
    }

    fn update_types(&self) -> Vec<UpdateType> {
        vec![UpdateType::Transaction, UpdateType::BlockDetails]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transaction_index_is_the_position_when_the_block_is_not_filtered() {
        assert_eq!(transaction_index(&RpcBlockSubscribeFilter::All, 3), Some(3));
    }

    #[test]
    fn transaction_index_is_unknown_when_the_node_filters_the_block() {
        let filter = RpcBlockSubscribeFilter::MentionsAccountOrProgram(
            "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA".to_string(),
        );
        assert_eq!(transaction_index(&filter, 0), None);
        assert_eq!(transaction_index(&filter, 3), None);
    }
}
