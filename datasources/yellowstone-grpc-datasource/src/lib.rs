use {
    async_trait::async_trait,
    carbon_core::{
        datasource::{
            AccountUpdate, Datasource, DatasourceDisconnection, DatasourceId, TransactionUpdate,
            Update, UpdateType,
        },
        error::CarbonResult,
        metrics::{Counter, Histogram, MetricsRegistry},
        transformers::yellowstone::{
            bank_id_from_proto, create_block_details, create_slot_status_update, create_tx_meta,
            create_tx_versioned,
        },
    },
    chrono::{DateTime, Utc},
    futures::{sink::SinkExt, StreamExt},
    solana_account::Account,
    solana_pubkey::Pubkey,
    solana_signature::Signature,
    std::{collections::HashMap, convert::TryFrom, sync::LazyLock, time::Duration},
    tokio::sync::{mpsc, mpsc::Sender},
    tokio_util::sync::CancellationToken,
    tonic::{codec::CompressionEncoding, transport::ClientTlsConfig},
    yellowstone_grpc_client::{GeyserGrpcBuilder, GeyserGrpcBuilderResult, GeyserGrpcClient},
    yellowstone_grpc_proto::geyser::{
        subscribe_update::UpdateOneof, CommitmentLevel, SlotStatus as ProtoSlotStatus,
        SubscribeRequest, SubscribeRequestFilterAccounts, SubscribeRequestFilterBlocks,
        SubscribeRequestFilterBlocksMeta, SubscribeRequestFilterSlots,
        SubscribeRequestFilterTransactions, SubscribeRequestPing, SubscribeUpdateAccountInfo,
        SubscribeUpdateTransactionInfo,
    },
};

static ACCOUNT_PROCESS_TIME_NANOS: LazyLock<Histogram> = LazyLock::new(|| {
    Histogram::new(
        "yellowstone_grpc_account_process_time_nanoseconds",
        "Time taken to process account updates in nanoseconds",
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
static ACCOUNT_UPDATES_RECEIVED: Counter = Counter::new(
    "yellowstone_grpc_account_updates_received_total",
    "Total account updates received from Yellowstone gRPC",
);
static ACCOUNT_DELETION_PROCESS_TIME_NANOS: LazyLock<Histogram> = LazyLock::new(|| {
    Histogram::new(
        "yellowstone_grpc_account_deletion_process_time_nanoseconds",
        "Time taken to process account deletions in nanoseconds",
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
static ACCOUNT_DELETIONS_RECEIVED: Counter = Counter::new(
    "yellowstone_grpc_account_deletions_received_total",
    "Total account deletions received from Yellowstone gRPC",
);
static TRANSACTION_PROCESS_TIME_NANOS: LazyLock<Histogram> = LazyLock::new(|| {
    Histogram::new(
        "yellowstone_grpc_transaction_process_time_nanoseconds",
        "Time taken to process transaction updates in nanoseconds",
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
static TRANSACTION_UPDATES_RECEIVED: Counter = Counter::new(
    "yellowstone_grpc_transaction_updates_received_total",
    "Total transaction updates received from Yellowstone gRPC",
);

fn register_yellowstone_metrics() {
    let registry = MetricsRegistry::global();
    registry.register_counter(&ACCOUNT_UPDATES_RECEIVED);
    registry.register_counter(&ACCOUNT_DELETIONS_RECEIVED);
    registry.register_counter(&TRANSACTION_UPDATES_RECEIVED);
    registry.register_histogram(&ACCOUNT_PROCESS_TIME_NANOS);
    registry.register_histogram(&ACCOUNT_DELETION_PROCESS_TIME_NANOS);
    registry.register_histogram(&TRANSACTION_PROCESS_TIME_NANOS);
}

/// Default timeout for detecting stale connections (30 seconds)
pub const DEFAULT_STREAM_TIMEOUT_SECS: u64 = 30;

/// Initial delay before resubscribing after a failed subscription or stream
const RECONNECT_INITIAL_DELAY_MS: u64 = 100;

/// Upper bound on the retry delay
const RECONNECT_MAX_DELAY_MS: u64 = 3_000;

/// Filter name for the opt-in slot subscription.
const SLOT_STATUS_FILTER: &str = "carbon-slot-status";

/// Filter name for the opt-in block-meta subscription.
const BLOCK_META_FILTER: &str = "carbon-block-meta";

#[derive(Debug)]
pub struct YellowstoneGrpcGeyserClient {
    pub endpoint: String,
    pub x_token: Option<String>,
    pub commitment: Option<CommitmentLevel>,
    pub account_filters: HashMap<String, SubscribeRequestFilterAccounts>,
    pub transaction_filters: HashMap<String, SubscribeRequestFilterTransactions>,
    pub block_filters: BlockFilters,
    pub geyser_config: YellowstoneGrpcClientConfig,
    /// Receives a `DatasourceDisconnection` on every reconnect. With the
    /// default config, its slot bounds come only from account, transaction
    /// and block updates, so on a quiet subscription they can sit well past
    /// the real outage. `YellowstoneGrpcClientConfig::with_slot_status()` and
    /// `with_block_meta()` tighten both bounds.
    pub disconnect_notifier: Option<mpsc::Sender<DatasourceDisconnection>>,
    /// Timeout for detecting hung/stale connections. Default: 30 seconds.
    pub stream_timeout: Duration,
}

#[derive(Debug, Clone)]
pub struct YellowstoneGrpcClientConfig {
    pub compression: Option<CompressionEncoding>,
    pub connect_timeout: Option<Duration>,
    pub timeout: Option<Duration>,
    pub max_decoding_message_size: Option<usize>,
    pub tls_config: Option<ClientTlsConfig>,
    pub tcp_nodelay: Option<bool>,
    /// Subscribe to slot status, which is what names the bank that won a slot.
    /// Only useful at `processed`, where competing banks are delivered. Off by
    /// default: it costs roughly 17 messages a second whether or not anything
    /// consumes them. Also tightens the `disconnect_notifier` window: slot
    /// status updates move the reconnect cursor independently of account,
    /// transaction and block activity.
    pub slot_status: bool,
    /// Subscribe to block meta, which carries a bank's blockhash and its
    /// transaction and entry counts. Off by default. Also tightens the
    /// `disconnect_notifier` window, the same way `slot_status` does.
    pub block_meta: bool,
}

impl Default for YellowstoneGrpcClientConfig {
    fn default() -> Self {
        Self {
            compression: None,
            connect_timeout: Some(Duration::from_secs(15)),
            timeout: Some(Duration::from_secs(15)),
            max_decoding_message_size: None,
            tls_config: None,
            tcp_nodelay: None,
            slot_status: false,
            block_meta: false,
        }
    }
}

#[derive(Default, Debug, Clone)]
pub struct BlockFilters {
    pub filters: HashMap<String, SubscribeRequestFilterBlocks>,
    pub failed_transactions: Option<bool>,
}

impl YellowstoneGrpcGeyserClient {
    /// Creates a new YellowstoneGrpcGeyserClient with optional stream timeout.
    /// If `stream_timeout` is None, defaults to 30 seconds.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        endpoint: String,
        x_token: Option<String>,
        commitment: Option<CommitmentLevel>,
        account_filters: HashMap<String, SubscribeRequestFilterAccounts>,
        transaction_filters: HashMap<String, SubscribeRequestFilterTransactions>,
        block_filters: BlockFilters,
        geyser_config: YellowstoneGrpcClientConfig,
        disconnect_notifier: Option<mpsc::Sender<DatasourceDisconnection>>,
        stream_timeout: Option<Duration>,
    ) -> Self {
        YellowstoneGrpcGeyserClient {
            endpoint,
            x_token,
            commitment,
            account_filters,
            transaction_filters,
            block_filters,
            geyser_config,
            disconnect_notifier,
            stream_timeout: stream_timeout
                .unwrap_or(Duration::from_secs(DEFAULT_STREAM_TIMEOUT_SECS)),
        }
    }
}

impl YellowstoneGrpcClientConfig {
    pub const fn new(
        compression: Option<CompressionEncoding>,
        connect_timeout: Option<Duration>,
        timeout: Option<Duration>,
        max_decoding_message_size: Option<usize>,
        tls_config: Option<ClientTlsConfig>,
        tcp_nodelay: Option<bool>,
    ) -> Self {
        YellowstoneGrpcClientConfig {
            compression,
            connect_timeout,
            timeout,
            max_decoding_message_size,
            tls_config,
            tcp_nodelay,
            slot_status: false,
            block_meta: false,
        }
    }

    /// Subscribe to slot status, which names the bank that won a slot. Needed
    /// only at `processed`, where competing banks are delivered. Also
    /// tightens the `disconnect_notifier` window: without it, the reconnect
    /// cursor only moves on account, transaction and block updates, which on
    /// a quiet subscription can sit well past the real outage.
    pub const fn with_slot_status(mut self) -> Self {
        self.slot_status = true;
        self
    }

    /// Subscribe to block meta, which carries a bank's blockhash and its
    /// transaction and entry counts. Also tightens the `disconnect_notifier`
    /// window, the same way `with_slot_status()` does.
    pub const fn with_block_meta(mut self) -> Self {
        self.block_meta = true;
        self
    }

    pub fn geyser_config_builder(
        &self,
        mut builder: GeyserGrpcBuilder,
    ) -> GeyserGrpcBuilderResult<GeyserGrpcBuilder> {
        builder = builder.connect_timeout(self.connect_timeout.unwrap_or(Duration::from_secs(15)));

        builder = builder.timeout(self.timeout.unwrap_or(Duration::from_secs(15)));
        builder = builder.http2_keep_alive_interval(Duration::from_secs(10));
        let tls = self
            .tls_config
            .clone()
            .unwrap_or_else(|| ClientTlsConfig::new().with_enabled_roots());
        builder = builder.tls_config(tls)?;

        if let Some(compression) = self.compression {
            builder = builder
                .send_compressed(compression)
                .accept_compressed(compression);
        }
        if let Some(val) = self.max_decoding_message_size {
            builder = builder.max_decoding_message_size(val);
        }

        if let Some(val) = self.tcp_nodelay {
            builder = builder.tcp_nodelay(val);
        }
        Ok(builder)
    }
}

#[async_trait]
impl Datasource for YellowstoneGrpcGeyserClient {
    async fn consume(
        &self,
        id: DatasourceId,
        sender: Sender<(Update, DatasourceId)>,
        cancellation_token: CancellationToken,
    ) -> CarbonResult<()> {
        register_yellowstone_metrics();
        let endpoint = self.endpoint.clone();
        let x_token = self.x_token.clone();
        let commitment = self.commitment;
        // Slot updates arrive at every commitment level; only the stream's own
        // level may move the reconnect cursor, or lagging statuses drag it back.
        let stream_slot_status = match commitment.unwrap_or(CommitmentLevel::Processed) {
            CommitmentLevel::Processed => ProtoSlotStatus::SlotProcessed,
            CommitmentLevel::Confirmed => ProtoSlotStatus::SlotConfirmed,
            CommitmentLevel::Finalized => ProtoSlotStatus::SlotFinalized,
        } as i32;
        let slot_status_enabled = self.geyser_config.slot_status;
        let block_meta_enabled = self.geyser_config.block_meta;
        let account_filters = self.account_filters.clone();
        let transaction_filters = self.transaction_filters.clone();
        let BlockFilters {
            filters,
            failed_transactions: block_failed_transactions,
        } = self.block_filters.clone();
        let retain_block_failed_transactions = block_failed_transactions.unwrap_or(true);

        let builder = GeyserGrpcClient::build_from_shared(endpoint)
            .map_err(|err| carbon_core::error::Error::FailedToConsumeDatasource(err.to_string()))?
            .x_token(x_token)
            .map_err(|err| carbon_core::error::Error::FailedToConsumeDatasource(err.to_string()))?;

        if builder.endpoint.uri().scheme().is_none() {
            return Err(carbon_core::error::Error::FailedToConsumeDatasource(
                format!(
                    "endpoint {} has no scheme, expected https:// or http://",
                    builder.endpoint.uri()
                ),
            ));
        }

        let mut geyser_client = self
            .geyser_config
            .geyser_config_builder(builder)
            .map_err(|err| carbon_core::error::Error::FailedToConsumeDatasource(err.to_string()))?
            .connect_lazy()
            .map_err(|err| carbon_core::error::Error::FailedToConsumeDatasource(err.to_string()))?;

        let disconnect_tx_clone = self.disconnect_notifier.clone();
        let stream_timeout = self.stream_timeout;

        tokio::spawn(async move {
            let subscribe_request = SubscribeRequest {
                slots: if slot_status_enabled {
                    HashMap::from([(
                        SLOT_STATUS_FILTER.to_owned(),
                        SubscribeRequestFilterSlots {
                            // Every status, not just the stream's own commitment level.
                            filter_by_commitment: Some(false),
                            // Adds CreatedBank and Dead.
                            interslot_updates: Some(true),
                        },
                    )])
                } else {
                    HashMap::new()
                },
                accounts: account_filters,
                transactions: transaction_filters,
                transactions_status: HashMap::new(),
                entry: HashMap::new(),
                blocks: filters,
                blocks_meta: if block_meta_enabled {
                    HashMap::from([(
                        BLOCK_META_FILTER.to_owned(),
                        SubscribeRequestFilterBlocksMeta {},
                    )])
                } else {
                    HashMap::new()
                },
                block_footer: HashMap::new(),
                commitment: commitment.map(|x| x as i32),
                accounts_data_slice: vec![],
                ping: None,
                from_slot: None,
            };

            let id_for_loop = id.clone();

            let mut last_disconnect_time: Option<DateTime<Utc>> = None;
            let mut last_slot_before_disconnect: Option<u64> = None;
            let mut last_processed_slot: u64 = 0;
            let mut reconnect_delay = Duration::from_millis(RECONNECT_INITIAL_DELAY_MS);

            loop {
                tokio::select! {
                    _ = cancellation_token.cancelled() => {
                        log::info!("Cancelling Yellowstone gRPC subscription.");
                        break;
                    }
                    result = geyser_client.subscribe_with_request(Some(subscribe_request.clone())) => {
                        match result {
                            Ok((mut subscribe_tx, mut stream)) => {
                                let mut first_message_after_reconnect = last_disconnect_time.is_some();

                                loop {
                                    if cancellation_token.is_cancelled() {
                                        break;
                                    }

                                    let message_result = tokio::time::timeout(
                                        stream_timeout,
                                        stream.next()
                                    ).await;

                                    let message = match message_result {
                                        Ok(Some(msg)) => msg,
                                        Ok(None) => {
                                            log::warn!("Stream closed");
                                            if last_disconnect_time.is_none() {
                                                last_disconnect_time = Some(Utc::now());
                                                last_slot_before_disconnect = Some(last_processed_slot);
                                                log::warn!("Disconnected at slot {last_processed_slot}");
                                            }
                                            break;
                                        }
                                        Err(_) => {
                                            log::warn!("Stream timeout - no messages for {stream_timeout:?}");
                                            if last_disconnect_time.is_none() {
                                                last_disconnect_time = Some(Utc::now());
                                                last_slot_before_disconnect = Some(last_processed_slot);
                                                log::warn!("Disconnected at slot {last_processed_slot} (timeout)");
                                            }
                                            break;
                                        }
                                    };

                                    match message {
                                        Ok(msg) => {
                                            if !matches!(msg.update_oneof, Some(UpdateOneof::Ping(_) | UpdateOneof::Pong(_))) {
                                                reconnect_delay = Duration::from_millis(RECONNECT_INITIAL_DELAY_MS);
                                            }
                                            if first_message_after_reconnect {
                                                let current_slot = match &msg.update_oneof {
                                                    Some(UpdateOneof::Account(ref update)) => Some(update.slot),
                                                    Some(UpdateOneof::Transaction(ref update)) => Some(update.slot),
                                                    Some(UpdateOneof::Block(ref update)) => Some(update.slot),
                                                    Some(UpdateOneof::BlockMeta(ref update)) => Some(update.slot),
                                                    Some(UpdateOneof::Slot(ref update))
                                                        if update.status == stream_slot_status =>
                                                    {
                                                        Some(update.slot)
                                                    }
                                                    _ => None,
                                                };

                                                if let Some(slot) = current_slot {
                                                    first_message_after_reconnect = false;

                                                    if let (Some(disconnect_time), Some(last_slot @ 1..)) =
                                                        (last_disconnect_time.take(), last_slot_before_disconnect.take())
                                                    {
                                                        let missed = slot.saturating_sub(last_slot);

                                                        let disconnection = DatasourceDisconnection {
                                                            source: "yellowstone-grpc".to_string(),
                                                            disconnect_time,
                                                            last_slot_before_disconnect: last_slot,
                                                            first_slot_after_reconnect: slot,
                                                            missed_slots: missed,
                                                        };

                                                        if let Some(tx) = &disconnect_tx_clone {
                                                            if let Err(e) = tx.try_send(disconnection) {
                                                                log::error!(
                                                                    "Failed to send disconnection event: {e:?}"
                                                                );
                                                            }
                                                        }

                                                        log::info!("Reconnected. Slots: {last_slot} -> {slot} (missed: {missed})");
                                                    }
                                                }
                                            }

                                            match msg.update_oneof {
                                            Some(UpdateOneof::Account(account_update)) => {
                                                last_processed_slot = account_update.slot;
                                                send_subscribe_account_update_info(
                                                    account_update.account,
                                                    &sender,
                                                    id_for_loop.clone(),
                                                    account_update.slot,
                                                    account_update.bank_id,
                                                )
                                                .await
                                            }

                                            Some(UpdateOneof::Transaction(transaction_update)) => {
                                                last_processed_slot = transaction_update.slot;
                                                send_subscribe_update_transaction_info(
                                                    transaction_update.transaction,
                                                    &sender,
                                                    id_for_loop.clone(),
                                                    transaction_update.slot,
                                                    None,
                                                    bank_id_from_proto(transaction_update.bank_id),
                                                )
                                                .await
                                            }
                                            Some(UpdateOneof::Block(block_update)) => {
                                                last_processed_slot = block_update.slot;
                                                let block_time = block_update.block_time.map(|ts| ts.timestamp);

                                                for transaction_update in block_update.transactions {
                                                    if retain_block_failed_transactions || transaction_update.meta.as_ref().map(|meta| meta.err.is_none()).unwrap_or(false) {
                                                        send_subscribe_update_transaction_info(Some(transaction_update), &sender, id_for_loop.clone(), block_update.slot, block_time, bank_id_from_proto(block_update.bank_id)).await
                                                    }
                                                }

                                                for account_info in block_update.accounts {
                                                    send_subscribe_account_update_info(
                                                        Some(account_info),
                                                        &sender,
                                                        id_for_loop.clone(),
                                                        block_update.slot,
                                                        bank_id_from_proto(block_update.bank_id),
                                                    )
                                                    .await;
                                                }
                                            }

                                            Some(UpdateOneof::BlockMeta(block_meta)) => {
                                                let slot = block_meta.slot;
                                                last_processed_slot = slot;
                                                match create_block_details(block_meta) {
                                                    Ok(block_details) => {
                                                        let update =
                                                            Update::BlockDetails(block_details);
                                                        if let Err(e) = sender
                                                            .send((update, id_for_loop.clone()))
                                                            .await
                                                        {
                                                            log::error!(
                                                                "Failed to send block details for slot {slot}: {e:?}"
                                                            );
                                                        }
                                                    }
                                                    Err(e) => log::error!(
                                                        "Failed to convert block meta for slot {slot}: {e:?}"
                                                    ),
                                                }
                                            }
                                            Some(UpdateOneof::Slot(slot_update)) => {
                                                let slot = slot_update.slot;
                                                if slot_update.status == stream_slot_status {
                                                    last_processed_slot = slot;
                                                }
                                                if let Some(slot_status) =
                                                    create_slot_status_update(slot_update)
                                                {
                                                    let update = Update::SlotStatus(slot_status);
                                                    if let Err(e) = sender
                                                        .send((update, id_for_loop.clone()))
                                                        .await
                                                    {
                                                        log::error!(
                                                            "Failed to send slot status for slot {slot}: {e:?}"
                                                        );
                                                    }
                                                }
                                            }
                                            Some(UpdateOneof::Ping(_)) => {
                                                // The server answers a ping without touching the filters; the full
                                                // request keeps the sink's remembered subscription complete.
                                                match subscribe_tx
                                                    .send(SubscribeRequest {
                                                        ping: Some(SubscribeRequestPing { id: 1 }),
                                                        ..subscribe_request.clone()
                                                    })
                                                    .await {
                                                        Ok(()) => (),
                                                        Err(error) => {
                                                            log::error!("Failed to send ping error: {error:?}");
                                                        },
                                                    }
                                            }

                                            _ => {}
                                        }
                                        }
                                        Err(error) => {
                                            log::error!("Geyser stream error: {error:?}");

                                            if last_disconnect_time.is_none() {
                                                last_disconnect_time = Some(Utc::now());
                                                last_slot_before_disconnect = Some(last_processed_slot);
                                                log::error!("Disconnected at slot {last_processed_slot}");
                                            }

                                            break;
                                        }
                                    }
                                }
                            }
                            Err(e) => {
                                log::error!("Failed to subscribe: {e:?}");

                                if last_disconnect_time.is_none() {
                                    last_disconnect_time = Some(Utc::now());
                                    last_slot_before_disconnect = Some(last_processed_slot);
                                }
                            }
                        }

                        tokio::select! {
                            _ = cancellation_token.cancelled() => {
                                log::info!("Cancelling Yellowstone gRPC subscription.");
                                break;
                            }
                            _ = tokio::time::sleep(reconnect_delay) => {}
                        }

                        reconnect_delay = (reconnect_delay * 2)
                            .min(Duration::from_millis(RECONNECT_MAX_DELAY_MS));
                    }
                }
            }
        });

        Ok(())
    }

    fn update_types(&self) -> Vec<UpdateType> {
        let mut types = vec![
            UpdateType::AccountUpdate,
            UpdateType::Transaction,
            UpdateType::AccountDeletion,
        ];
        if self.geyser_config.slot_status {
            types.push(UpdateType::SlotStatus);
        }
        if self.geyser_config.block_meta {
            types.push(UpdateType::BlockDetails);
        }
        types
    }
}

async fn send_subscribe_account_update_info(
    account_update_info: Option<SubscribeUpdateAccountInfo>,
    sender: &Sender<(Update, DatasourceId)>,
    id: DatasourceId,
    slot: u64,
    bank_id: Option<u64>,
) {
    let start_time = std::time::Instant::now();

    if let Some(account_info) = account_update_info {
        let Ok(account_pubkey) = Pubkey::try_from(account_info.pubkey) else {
            return;
        };

        let Ok(account_owner_pubkey) = Pubkey::try_from(account_info.owner) else {
            return;
        };

        let account = Account {
            lamports: account_info.lamports,
            data: account_info.data,
            owner: account_owner_pubkey,
            executable: account_info.executable,
            rent_epoch: account_info.rent_epoch,
        };

        let update = AccountUpdate {
            pubkey: account_pubkey,
            account,
            slot,
            transaction_signature: account_info
                .txn_signature
                .and_then(|sig| Signature::try_from(sig).ok()),
            bank_id,
        }
        .into_update();
        let is_deletion = matches!(&update, Update::AccountDeletion(_));

        if let Err(e) = sender.send((update, id)).await {
            log::error!(
                "Failed to send account event for pubkey {account_pubkey:?} at slot {slot}: {e:?}"
            );
        }

        if is_deletion {
            ACCOUNT_DELETION_PROCESS_TIME_NANOS.record(start_time.elapsed().as_nanos() as f64);
            ACCOUNT_DELETIONS_RECEIVED.inc();
        } else {
            ACCOUNT_PROCESS_TIME_NANOS.record(start_time.elapsed().as_nanos() as f64);
            ACCOUNT_UPDATES_RECEIVED.inc();
        }
    } else {
        log::error!("No account info in UpdateOneof::Account at slot {slot}");
    }
}

async fn send_subscribe_update_transaction_info(
    transaction_info: Option<SubscribeUpdateTransactionInfo>,
    sender: &Sender<(Update, DatasourceId)>,
    id: DatasourceId,
    slot: u64,
    block_time: Option<i64>,
    bank_id: Option<u64>,
) {
    let start_time = std::time::Instant::now();

    if let Some(transaction_info) = transaction_info {
        let Ok(signature) = Signature::try_from(transaction_info.signature) else {
            return;
        };
        let Some(yellowstone_transaction) = transaction_info.transaction else {
            return;
        };
        let Some(yellowstone_tx_meta) = transaction_info.meta else {
            return;
        };
        let Ok(versioned_transaction) = create_tx_versioned(yellowstone_transaction) else {
            return;
        };
        let meta_original = match create_tx_meta(yellowstone_tx_meta) {
            Ok(meta) => meta,
            Err(err) => {
                log::error!("Failed to create transaction meta: {err:?}");
                return;
            }
        };
        let update = Update::Transaction(Box::new(TransactionUpdate {
            signature,
            transaction: versioned_transaction,
            meta: meta_original,
            is_vote: transaction_info.is_vote,
            slot,
            index: Some(transaction_info.index),
            block_time,
            block_hash: None,
            bank_id,
        }));
        if let Err(e) = sender.send((update, id)).await {
            log::error!(
                "Failed to send transaction update with signature {signature:?} at slot {slot}: {e:?}"
            );
            return;
        }

        TRANSACTION_PROCESS_TIME_NANOS.record(start_time.elapsed().as_nanos() as f64);
        TRANSACTION_UPDATES_RECEIVED.inc();
    } else {
        log::error!("No transaction info in `UpdateOneof::Transaction` at slot {slot}");
    }
}
