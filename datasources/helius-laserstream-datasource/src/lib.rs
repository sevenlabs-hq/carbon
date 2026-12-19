use {
    async_trait::async_trait,
    carbon_core::{
        datasource::{
            AccountUpdate, Datasource, DatasourceId, TransactionUpdate, Update, UpdateType,
        },
        error::CarbonResult,
        metrics::{Counter, Histogram, MetricsRegistry},
        transformers::yellowstone::{
            bank_id_from_proto, create_block_details, create_slot_status_update, create_tx_meta,
            create_tx_versioned,
        },
    },
    futures::{sink::SinkExt, StreamExt},
    solana_account::Account,
    solana_pubkey::Pubkey,
    solana_signature::Signature,
    std::{collections::HashMap, convert::TryFrom, sync::LazyLock, time::Duration},
    tokio::{sync::mpsc::Sender, time::sleep},
    tokio_util::sync::CancellationToken,
    tonic::{codec::CompressionEncoding, transport::ClientTlsConfig},
    uuid::Uuid,
    yellowstone_grpc_client::{GeyserGrpcBuilder, GeyserGrpcBuilderResult, GeyserGrpcClient},
    yellowstone_grpc_proto::geyser::{
        subscribe_update::UpdateOneof, CommitmentLevel, SubscribeRequest,
        SubscribeRequestFilterAccounts, SubscribeRequestFilterBlocks,
        SubscribeRequestFilterBlocksMeta, SubscribeRequestFilterSlots,
        SubscribeRequestFilterTransactions, SubscribeRequestPing, SubscribeUpdateAccountInfo,
        SubscribeUpdateTransactionInfo,
    },
};

/// Filter name for the opt-in slot subscription.
const SLOT_STATUS_FILTER: &str = "carbon-slot-status";

/// Filter name for the opt-in block-meta subscription.
const BLOCK_META_FILTER: &str = "carbon-block-meta";

const MAX_RECONNECTION_ATTEMPTS: u32 = 10;
const RECONNECTION_DELAY_MS: u64 = 3000;

static ACCOUNT_PROCESS_TIME_NANOS: LazyLock<Histogram> = LazyLock::new(|| {
    Histogram::new(
        "laserstream_account_process_time_nanoseconds",
        "Time to process account update in nanoseconds",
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
    "laserstream_account_updates_received_total",
    "Account updates received from Laserstream",
);
static ACCOUNT_DELETION_PROCESS_TIME_NANOS: LazyLock<Histogram> = LazyLock::new(|| {
    Histogram::new(
        "laserstream_account_deletion_process_time_nanoseconds",
        "Time to process account deletions in nanoseconds",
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
    "laserstream_account_deletions_received_total",
    "Account deletions received from Laserstream",
);
static TRANSACTION_PROCESS_TIME_NANOS: LazyLock<Histogram> = LazyLock::new(|| {
    Histogram::new(
        "laserstream_transaction_process_time_nanoseconds",
        "Time to process transaction update in nanoseconds",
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
    "laserstream_transaction_updates_received_total",
    "Transaction updates received from Laserstream",
);

fn register_laserstream_metrics() {
    let registry = MetricsRegistry::global();
    registry.register_counter(&ACCOUNT_UPDATES_RECEIVED);
    registry.register_counter(&ACCOUNT_DELETIONS_RECEIVED);
    registry.register_counter(&TRANSACTION_UPDATES_RECEIVED);
    registry.register_histogram(&ACCOUNT_PROCESS_TIME_NANOS);
    registry.register_histogram(&ACCOUNT_DELETION_PROCESS_TIME_NANOS);
    registry.register_histogram(&TRANSACTION_PROCESS_TIME_NANOS);
}

#[derive(Debug)]
pub struct LaserStreamGeyserClient {
    pub endpoint: String,
    pub x_token: Option<String>,
    pub commitment: Option<CommitmentLevel>,
    pub account_filters: HashMap<String, SubscribeRequestFilterAccounts>,
    pub transaction_filters: HashMap<String, SubscribeRequestFilterTransactions>,
    pub block_filters: BlockFilters,
    pub geyser_config: LaserStreamClientConfig,
}

#[derive(Debug, Clone)]
pub struct LaserStreamClientConfig {
    pub compression: Option<CompressionEncoding>,
    pub connect_timeout: Option<Duration>,
    pub timeout: Option<Duration>,
    pub max_decoding_message_size: Option<usize>,
    pub tls_config: Option<ClientTlsConfig>,
    pub tcp_nodelay: Option<bool>,
    pub replay_enabled: bool,
    pub from_slot: Option<u64>,
    pub slot_status: bool,
    pub block_meta: bool,
}

impl Default for LaserStreamClientConfig {
    fn default() -> Self {
        Self {
            compression: None,
            connect_timeout: Some(Duration::from_secs(15)),
            timeout: Some(Duration::from_secs(15)),
            max_decoding_message_size: None,
            tls_config: None,
            tcp_nodelay: None,
            replay_enabled: true,
            from_slot: None,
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

impl LaserStreamGeyserClient {
    #[allow(clippy::too_many_arguments)]
    pub const fn new(
        endpoint: String,
        x_token: Option<String>,
        commitment: Option<CommitmentLevel>,
        account_filters: HashMap<String, SubscribeRequestFilterAccounts>,
        transaction_filters: HashMap<String, SubscribeRequestFilterTransactions>,
        block_filters: BlockFilters,
        geyser_config: LaserStreamClientConfig,
    ) -> Self {
        LaserStreamGeyserClient {
            endpoint,
            x_token,
            commitment,
            account_filters,
            transaction_filters,
            block_filters,
            geyser_config,
        }
    }
}

impl LaserStreamClientConfig {
    #[allow(clippy::too_many_arguments)]
    pub const fn new(
        compression: Option<CompressionEncoding>,
        connect_timeout: Option<Duration>,
        timeout: Option<Duration>,
        max_decoding_message_size: Option<usize>,
        tls_config: Option<ClientTlsConfig>,
        tcp_nodelay: Option<bool>,
        replay_enabled: bool,
        from_slot: Option<u64>,
    ) -> Self {
        LaserStreamClientConfig {
            compression,
            connect_timeout,
            timeout,
            max_decoding_message_size,
            tls_config,
            tcp_nodelay,
            replay_enabled,
            from_slot,
            slot_status: false,
            block_meta: false,
        }
    }

    pub const fn with_slot_status(mut self) -> Self {
        self.slot_status = true;
        self
    }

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
impl Datasource for LaserStreamGeyserClient {
    async fn consume(
        &self,
        id: DatasourceId,
        sender: Sender<(Update, DatasourceId)>,
        cancellation_token: CancellationToken,
    ) -> CarbonResult<()> {
        register_laserstream_metrics();
        let endpoint = self.endpoint.clone();
        let x_token = self.x_token.clone();
        let commitment = self.commitment;
        let account_filters = self.account_filters.clone();
        let transaction_filters = self.transaction_filters.clone();
        let BlockFilters {
            filters,
            failed_transactions: block_failed_transactions,
        } = self.block_filters.clone();
        let retain_block_failed_transactions = block_failed_transactions.unwrap_or(true);
        let geyser_config = self.geyser_config.clone();
        let replay_enabled = geyser_config.replay_enabled;
        let slot_status_enabled = geyser_config.slot_status;
        let block_meta_enabled = geyser_config.block_meta;

        let builder = GeyserGrpcClient::build_from_shared(endpoint.clone())
            .map_err(|err| carbon_core::error::Error::FailedToConsumeDatasource(err.to_string()))?
            .x_token(x_token.clone())
            .map_err(|err| carbon_core::error::Error::FailedToConsumeDatasource(err.to_string()))?;

        if builder.endpoint.uri().scheme().is_none() {
            return Err(carbon_core::error::Error::FailedToConsumeDatasource(
                format!(
                    "endpoint {} has no scheme, expected https:// or http://",
                    builder.endpoint.uri()
                ),
            ));
        }

        let mut geyser_client = geyser_config
            .geyser_config_builder(builder)
            .map_err(|err| carbon_core::error::Error::FailedToConsumeDatasource(err.to_string()))?
            .connect_lazy()
            .map_err(|err| carbon_core::error::Error::FailedToConsumeDatasource(err.to_string()))?;

        async move {
            let mut reconnect_attempts = 0;
            let mut tracked_slot: u64 = 0;

            let mut subscribe_request = SubscribeRequest {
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
                from_slot: geyser_config.from_slot,
            };

            let internal_slot_sub_id = if replay_enabled {
                let slot_id = format!(
                    "internal-{}",
                    Uuid::new_v4().to_string().split('-').next().unwrap()
                );
                subscribe_request.slots.insert(
                    slot_id.clone(),
                    SubscribeRequestFilterSlots {
                        filter_by_commitment: Some(true),
                        ..Default::default()
                    },
                );
                Some(slot_id)
            } else {
                None
            };

            let id_for_loop = id.clone();

            loop {
                tokio::select! {
                    _ = cancellation_token.cancelled() => {
                        log::info!("Cancelling Laserstream subscription.");
                        break;
                    }
                    result = async {
                        // Apply slot replay logic if enabled
                        if reconnect_attempts > 0 && tracked_slot > 0 && replay_enabled {
                            let commitment_level = subscribe_request.commitment.unwrap_or(0);
                            let from_slot = match commitment_level {
                                0 => tracked_slot.saturating_sub(31), // PROCESSED: rewind by 31 slots
                                1 | 2 => tracked_slot,                 // CONFIRMED/FINALIZED: exact slot
                                _ => tracked_slot.saturating_sub(31),  // Unknown: default to safe behavior
                            };
                            subscribe_request.from_slot = Some(from_slot);
                        } else if !replay_enabled {
                            subscribe_request.from_slot = None;
                        }



                        match geyser_client.subscribe_with_request(Some(subscribe_request.clone())).await {
                            Ok((mut subscribe_tx, mut stream)) => {
                                let session_start = std::time::Instant::now();
                                while let Some(message) = stream.next().await {
                                    if cancellation_token.is_cancelled() {
                                        return Ok(());
                                    }

                                    if message.as_ref().is_ok_and(|msg| !matches!(msg.update_oneof, Some(UpdateOneof::Ping(_) | UpdateOneof::Pong(_)))) {
                                        reconnect_attempts = 0;
                                    }

                                    match message {
                                        Ok(msg) => match msg.update_oneof {
                                            Some(UpdateOneof::Account(account_update)) => {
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
                                                send_subscribe_update_transaction_info(
                                                    transaction_update.transaction,
                                                    &sender,
                                                    id_for_loop.clone(),
                                                    transaction_update.slot,
                                                    None,
                                                    bank_id_from_proto(transaction_update.bank_id),
                                                ).await
                                            }
                                            Some(UpdateOneof::Block(block_update)) => {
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
                                                // Only the internal subscription may move the
                                                // cursor; the status one runs ahead of it.
                                                if let Some(ref internal_id) = internal_slot_sub_id {
                                                    if msg.filters.contains(internal_id) {
                                                        tracked_slot = slot_update.slot;
                                                    }
                                                }

                                                let slot = slot_update.slot;
                                                if let Some(slot_status) = slot_status_enabled
                                                    .then(|| create_slot_status_update(slot_update))
                                                    .flatten()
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
                                        },
                                        Err(error) => {
                                            log::error!("Geyser stream error, will reconnect: {error:?}");
                                            if session_start.elapsed() >= Duration::from_millis(RECONNECTION_DELAY_MS) {
                                                reconnect_attempts = 0;
                                            }
                                            return Err(carbon_core::error::Error::FailedToConsumeDatasource(error.to_string()));
                                        }
                                    }
                                }
                                if session_start.elapsed() >= Duration::from_millis(RECONNECTION_DELAY_MS) {
                                    reconnect_attempts = 0;
                                }
                                Err(carbon_core::error::Error::FailedToConsumeDatasource("the server closed the stream".to_string()))
                            }
                            Err(e) => {
                                log::error!("Failed to subscribe, will retry after {RECONNECTION_DELAY_MS} ms: {e:?}");
                                Err(carbon_core::error::Error::FailedToConsumeDatasource(e.to_string()))
                            }
                        }
                    } => {
                        reconnect_attempts += 1;
                        if reconnect_attempts >= MAX_RECONNECTION_ATTEMPTS {
                            log::error!("Max reconnection attempts reached: {MAX_RECONNECTION_ATTEMPTS}");
                            return result;
                        }

                        let delay = Duration::from_millis(RECONNECTION_DELAY_MS);
                        tokio::select! {
                            _ = cancellation_token.cancelled() => {
                                log::info!("Cancelling Laserstream subscription.");
                                return Ok(());
                            }
                            _ = sleep(delay) => {}
                        }
                    }
                }
            }
            Ok(())
        }
        .await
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
