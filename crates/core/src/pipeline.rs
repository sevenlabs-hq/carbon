//! Pipeline orchestrator — central runtime that wires datasources,
//! pipes, filters, and metrics into a single `run()` loop.
//!
//! # Components
//!
//! - [`Pipeline`] — built type that owns all datasources, pipes, and exporters.
//!   Driven by [`Pipeline::run`].
//! - [`PipelineBuilder`] — fluent constructor returning `Pipeline` via
//!   `.build()`. Every framework user starts here.
//! - [`ShutdownStrategy`] — `Immediate` (drop in-flight on ctrl-C) vs
//!   `ProcessPending` (drain the channel before exit).
//!
//! # Flow
//!
//! 1. `run()` spawns one tokio task per datasource and collects updates on an
//!    MPSC channel.
//! 2. For each `(Update, DatasourceId)` it calls every registered pipe whose
//!    update type matches and whose filters return `Accept`.
//! 3. Each pipe decodes the payload (where applicable) and invokes its
//!    `Processor`.
//! 4. Crate-wide metrics (received / processed / successful / failed / queued /
//!    processing-time histograms) are updated per iteration.
//! 5. Shutdown via the supplied `CancellationToken` or ctrl-C; behaviour
//!    governed by [`ShutdownStrategy`].

use {
    crate::{
        account::{
            AccountDecoder, AccountMetadata, AccountPipe, AccountPipes, AccountProcessorInputType,
        },
        account_deletion::{AccountDeletionPipe, AccountDeletionPipes},
        block_details::{BlockDetailsPipe, BlockDetailsPipes},
        collection::InstructionDecoderCollection,
        datasource::{
            AccountDeletion, BlockDetails, Datasource, DatasourceId, SlotStatusUpdate, Update,
        },
        error::{CarbonResult, Error},
        filter::{Filter, FilterContext, FilterResult},
        instruction::{
            InstructionDecoder, InstructionPipe, InstructionPipes, InstructionProcessorInputType,
            InstructionsWithMetadata, NestedInstructions,
        },
        metrics::{Counter, Gauge, Histogram, MetricsExporter, MetricsRegistry},
        processor::Processor,
        slot_status::{SlotStatusPipe, SlotStatusPipes},
        transaction::{
            TransactionMetadata, TransactionPipe, TransactionPipes, TransactionProcessorInputType,
        },
        transformers,
    },
    std::{
        convert::TryInto,
        sync::{Arc, LazyLock},
        time::{Duration, Instant},
    },
    tokio_util::sync::CancellationToken,
};

/// How long to wait for each datasource to stop after cancellation before
/// aborting it during pipeline shutdown.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

static UPDATES_RECEIVED: Counter = Counter::new(
    "carbon_updates_received_total",
    "Total updates pulled from datasources",
);

static UPDATES_PROCESSED: Counter = Counter::new(
    "carbon_updates_processed_total",
    "Total updates processed by the pipeline",
);

static UPDATES_SUCCESSFUL: Counter = Counter::new(
    "carbon_updates_successful_total",
    "Updates processed without error",
);

static UPDATES_FAILED: Counter = Counter::new(
    "carbon_updates_failed_total",
    "Updates that errored during processing",
);

static UPDATES_QUEUED: Gauge = Gauge::new(
    "carbon_updates_queued",
    "Updates waiting in queue after the last processed update",
);

static ACCOUNT_UPDATES_PROCESSED: Counter = Counter::new(
    "carbon_account_updates_processed_total",
    "Total account updates processed",
);

static TRANSACTION_UPDATES_PROCESSED: Counter = Counter::new(
    "carbon_transaction_updates_processed_total",
    "Total transaction updates processed",
);

static ACCOUNT_DELETIONS_PROCESSED: Counter = Counter::new(
    "carbon_account_deletions_processed_total",
    "Total account deletions processed",
);

static BLOCK_DETAILS_PROCESSED: Counter = Counter::new(
    "carbon_block_details_processed_total",
    "Total block details processed",
);

static SLOT_STATUS_UPDATES_PROCESSED: Counter = Counter::new(
    "carbon_slot_status_updates_processed_total",
    "Total slot status updates processed",
);

static PROCESSING_TIME_NANOS: LazyLock<Histogram> = LazyLock::new(|| {
    Histogram::new(
        "carbon_updates_process_time_nanoseconds",
        "Time taken to process updates in nanoseconds",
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
static PROCESSING_TIME_MILLIS: LazyLock<Histogram> = LazyLock::new(|| {
    Histogram::new(
        "carbon_updates_process_time_milliseconds",
        "Time taken to process updates in milliseconds",
        vec![1.0, 5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1000.0],
    )
});

fn register_pipeline_metrics() {
    let registry = MetricsRegistry::global();
    registry.register_counter(&UPDATES_RECEIVED);
    registry.register_counter(&UPDATES_PROCESSED);
    registry.register_counter(&UPDATES_SUCCESSFUL);
    registry.register_counter(&UPDATES_FAILED);
    registry.register_gauge(&UPDATES_QUEUED);
    registry.register_histogram(&PROCESSING_TIME_NANOS);
    registry.register_histogram(&PROCESSING_TIME_MILLIS);
    registry.register_counter(&ACCOUNT_UPDATES_PROCESSED);
    registry.register_counter(&TRANSACTION_UPDATES_PROCESSED);
    registry.register_counter(&ACCOUNT_DELETIONS_PROCESSED);
    registry.register_counter(&BLOCK_DETAILS_PROCESSED);
    registry.register_counter(&SLOT_STATUS_UPDATES_PROCESSED);
}

/// Shutdown semantics on ctrl-C or external cancellation.
///
/// - `Immediate` — cancel datasources, flush metrics, exit; in-flight updates
///   may be dropped.
/// - `ProcessPending` — cancel datasources, then drain the channel through the
///   registered pipes before exiting. Default.
#[derive(Default, PartialEq, Debug)]
pub enum ShutdownStrategy {
    Immediate,
    #[default]
    ProcessPending,
}

/// Default capacity of the MPSC channel between datasources and the
/// pipeline loop. Override with [`PipelineBuilder::channel_buffer_size`].
pub const DEFAULT_CHANNEL_BUFFER_SIZE: usize = 1_000;

/// Built pipeline ready to execute. Construct via [`Pipeline::builder`].
///
/// Owns every datasource, pipe, and exporter for the lifetime of
/// [`run`](Self::run). Fields are public for advanced introspection but
/// the standard construction path is the builder.
pub struct Pipeline {
    pub datasources: Vec<(DatasourceId, Arc<dyn Datasource>)>,
    pub account_pipes: Vec<Box<dyn AccountPipes>>,
    pub account_deletion_pipes: Vec<Box<dyn AccountDeletionPipes>>,
    pub slot_status_pipes: Vec<Box<dyn SlotStatusPipes>>,
    pub block_details_pipes: Vec<Box<dyn BlockDetailsPipes>>,
    pub instruction_pipes: Vec<Box<dyn for<'a> InstructionPipes<'a>>>,
    pub transaction_pipes: Vec<Box<dyn for<'a> TransactionPipes<'a>>>,
    pub exporters: Vec<Arc<dyn MetricsExporter>>,
    pub datasource_cancellation_token: Option<CancellationToken>,
    pub shutdown_strategy: ShutdownStrategy,
    pub channel_buffer_size: usize,
}

impl Pipeline {
    pub fn builder() -> PipelineBuilder {
        PipelineBuilder::default()
    }

    pub async fn run(&mut self) -> CarbonResult<()> {
        log::info!("starting pipeline. num_datasources: {}, num_exporters: {}, num_account_pipes: {}, num_account_deletion_pipes: {}, num_slot_status_pipes: {}, num_block_details_pipes: {}, num_instruction_pipes: {}, num_transaction_pipes: {}",
            self.datasources.len(),
            self.exporters.len(),
            self.account_pipes.len(),
            self.account_deletion_pipes.len(),
            self.slot_status_pipes.len(),
            self.block_details_pipes.len(),
            self.instruction_pipes.len(),
            self.transaction_pipes.len(),
        );

        for exporter in &self.exporters {
            let exporter = Arc::clone(exporter);
            MetricsExporter::initialize(exporter)?;
        }
        let mut exporters_guard = ExportersGuard {
            exporters: self.exporters.clone(),
            armed: true,
        };
        let (update_sender, mut update_receiver) =
            tokio::sync::mpsc::channel::<(Update, DatasourceId)>(self.channel_buffer_size);

        let cancellation_token = self
            .datasource_cancellation_token
            .clone()
            .unwrap_or_default();
        let datasource_cancellation_token = cancellation_token.child_token();
        let _guard = datasource_cancellation_token.clone().drop_guard();

        let mut datasource_tasks = Vec::with_capacity(self.datasources.len());
        for datasource in &self.datasources {
            let datasource_cancellation_token_clone = datasource_cancellation_token.clone();
            let sender_clone = update_sender.clone();
            let datasource_clone = Arc::clone(&datasource.1);
            let datasource_id = datasource.0.clone();

            datasource_tasks.push(tokio::spawn(async move {
                let result = datasource_clone
                    .consume(
                        datasource_id,
                        sender_clone,
                        datasource_cancellation_token_clone,
                    )
                    .await;
                if let Err(e) = &result {
                    log::error!("error consuming datasource: {e:?}");
                }
                result
            }));
        }

        drop(update_sender);

        let mut draining = false;
        let ctrl_c = tokio::signal::ctrl_c();
        tokio::pin!(ctrl_c);

        loop {
            tokio::select! {
                biased;
                _ = datasource_cancellation_token.cancelled(), if !draining => {
                    if self.shutdown_strategy == ShutdownStrategy::Immediate {
                        log::info!("shutting down the pipeline immediately.");
                        exporters_guard.armed = false;
                        self.export_metrics()?;
                        self.shutdown_exporters()?;
                        break;
                    }

                    log::info!("shutting down the pipeline after processing pending updates.");
                    draining = true;
                }
                _ = &mut ctrl_c, if !datasource_cancellation_token.is_cancelled() => {
                    cancellation_token.cancel();
                }
                update = update_receiver.recv() => {
                    match update {
                        Some((update, datasource_id)) => {
                            UPDATES_RECEIVED.inc();

                            let transaction = match &update {
                                Update::Transaction(transaction_update) => {
                                    Some((transaction_update.signature, transaction_update.slot))
                                }
                                _ => None,
                            };

                            let start = Instant::now();
                            let process_result = self.process(update, &datasource_id).await;
                            let time_taken_nanoseconds = start.elapsed().as_nanos();
                            let time_taken_milliseconds = time_taken_nanoseconds / 1_000_000;

                            PROCESSING_TIME_NANOS.record(time_taken_nanoseconds as f64);
                            PROCESSING_TIME_MILLIS.record(time_taken_milliseconds as f64);

                            match process_result {
                                Ok(_) => {
                                    UPDATES_SUCCESSFUL.inc();
                                }
                                Err(error) => {
                                    log::error!("error processing update (datasource: {datasource_id:?}, transaction: {transaction:?}): {error:?}");
                                    UPDATES_FAILED.inc();
                                }
                            };

                            UPDATES_PROCESSED.inc();
                            UPDATES_QUEUED.set(update_receiver.len() as f64);
                        }
                        None => {
                            log::info!("update_receiver closed, shutting down.");
                            exporters_guard.armed = false;
                            self.export_metrics()?;
                            self.shutdown_exporters()?;
                            break;
                        }
                    }
                }
            }
        }

        // Always wait for every datasource task to stop. Previously unfinished
        // tasks were skipped here, which dropped their `JoinHandle` and
        // detached them. Datasources now own their work and only return once it
        // has stopped, so this is where their real lifetime is observed.
        datasource_cancellation_token.cancel();

        let mut first_error = None;
        for mut task in datasource_tasks {
            let result = match tokio::time::timeout(SHUTDOWN_GRACE, &mut task).await {
                Ok(joined) => joined,
                Err(_) => {
                    // A datasource that ignores cancellation must not keep the
                    // pipeline from shutting down, so abort it and make sure it
                    // is joined rather than detached.
                    log::warn!("datasource did not stop within {SHUTDOWN_GRACE:?}; aborting it");
                    task.abort();
                    let _ = task.await;
                    continue;
                }
            };

            let error = match result {
                Ok(Ok(())) => continue,
                Ok(Err(error)) => error,
                Err(join_error) => Error::FailedToConsumeDatasource(join_error.to_string()),
            };
            if first_error.is_none() {
                first_error = Some(error);
            }
        }

        log::info!("pipeline shutdown complete.");

        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn export_metrics(&self) -> CarbonResult<()> {
        let snapshot = MetricsRegistry::global().snapshot();
        for exporter in &self.exporters {
            exporter.export(&snapshot)?;
        }
        Ok(())
    }

    fn shutdown_exporters(&self) -> CarbonResult<()> {
        for exporter in &self.exporters {
            exporter.shutdown()?;
        }
        Ok(())
    }

    async fn process(&mut self, update: Update, datasource_id: &DatasourceId) -> CarbonResult<()> {
        let mut errors = Vec::new();

        match update {
            Update::Account(account_update) => {
                let account_metadata = AccountMetadata {
                    slot: account_update.slot,
                    pubkey: account_update.pubkey,
                    transaction_signature: account_update.transaction_signature,
                    bank_id: account_update.bank_id,
                };

                let context = FilterContext { datasource_id };

                for pipe in self.account_pipes.iter_mut() {
                    if pipe.filters().iter().all(|filter| {
                        matches!(
                            filter.filter_account(
                                &context,
                                &account_metadata,
                                &account_update.account
                            ),
                            FilterResult::Accept
                        )
                    }) {
                        if let Err(error) =
                            pipe.run(&account_metadata, &account_update.account).await
                        {
                            errors.push(error);
                        }
                    }
                }

                ACCOUNT_UPDATES_PROCESSED.inc();
            }
            Update::Transaction(transaction_update) => {
                let transaction_metadata: Arc<TransactionMetadata> =
                    Arc::new((*transaction_update).try_into()?);

                let instructions_with_metadata: InstructionsWithMetadata =
                    transformers::extract_instructions_from_parts(
                        &transaction_metadata,
                        &transaction_metadata.message,
                        &transaction_metadata.meta,
                    );

                let (nested_instructions, instructions_with_metadata): (NestedInstructions, _) =
                    if self.transaction_pipes.is_empty() {
                        (instructions_with_metadata.into(), Vec::new())
                    } else {
                        (
                            instructions_with_metadata.clone().into(),
                            instructions_with_metadata,
                        )
                    };
                let mut all_instructions = Vec::new();
                Self::flatten_nested_instructions(&nested_instructions, &mut all_instructions);

                let context = FilterContext { datasource_id };

                for pipe in self.instruction_pipes.iter_mut() {
                    for &nested_instruction in &all_instructions {
                        if pipe.filters().iter().all(|filter| {
                            matches!(
                                filter.filter_instruction(&context, nested_instruction),
                                FilterResult::Accept
                            )
                        }) {
                            if let Err(error) = pipe.run(nested_instruction).await {
                                errors.push(error);
                            }
                        }
                    }
                }

                for pipe in self.transaction_pipes.iter_mut() {
                    if pipe.filters().iter().all(|filter| {
                        matches!(
                            filter.filter_transaction(
                                &context,
                                &transaction_metadata,
                                &nested_instructions
                            ),
                            FilterResult::Accept
                        )
                    }) {
                        if let Err(error) = pipe
                            .run(transaction_metadata.clone(), &instructions_with_metadata)
                            .await
                        {
                            errors.push(error);
                        }
                    }
                }

                TRANSACTION_UPDATES_PROCESSED.inc();
            }
            Update::AccountDeletion(account_deletion) => {
                let context = FilterContext { datasource_id };

                for pipe in self.account_deletion_pipes.iter_mut() {
                    if pipe.filters().iter().all(|filter| {
                        matches!(
                            filter.filter_account_deletion(&context, &account_deletion),
                            FilterResult::Accept
                        )
                    }) {
                        if let Err(error) = pipe.run(&account_deletion).await {
                            errors.push(error);
                        }
                    }
                }

                ACCOUNT_DELETIONS_PROCESSED.inc();
            }
            Update::BlockDetails(block_details) => {
                let context = FilterContext { datasource_id };

                for pipe in self.block_details_pipes.iter_mut() {
                    if pipe.filters().iter().all(|filter| {
                        matches!(
                            filter.filter_block_details(&context, &block_details),
                            FilterResult::Accept
                        )
                    }) {
                        if let Err(error) = pipe.run(&block_details).await {
                            errors.push(error);
                        }
                    }
                }

                BLOCK_DETAILS_PROCESSED.inc();
            }
            Update::SlotStatus(slot_status) => {
                let context = FilterContext { datasource_id };

                for pipe in self.slot_status_pipes.iter_mut() {
                    if pipe.filters().iter().all(|filter| {
                        matches!(
                            filter.filter_slot_status(&context, &slot_status),
                            FilterResult::Accept
                        )
                    }) {
                        if let Err(error) = pipe.run(&slot_status).await {
                            errors.push(error);
                        }
                    }
                }

                SLOT_STATUS_UPDATES_PROCESSED.inc();
            }
        };

        match errors.len() {
            0 => Ok(()),
            1 => Err(errors.remove(0)),
            _ => Err(Error::Custom(format!("{errors:?}"))),
        }
    }

    fn flatten_nested_instructions<'a>(
        nested_instructions: &'a NestedInstructions,
        flat: &mut Vec<&'a crate::instruction::NestedInstruction>,
    ) {
        for nested_instruction in nested_instructions.iter() {
            flat.push(nested_instruction);
            Self::flatten_nested_instructions(&nested_instruction.inner_instructions, flat);
        }
    }
}

/// Drop guard that gives the exporters their final export and shutdown
/// when `run()` is dropped or a processor panics.
struct ExportersGuard {
    exporters: Vec<Arc<dyn MetricsExporter>>,
    armed: bool,
}

impl Drop for ExportersGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let snapshot = MetricsRegistry::global().snapshot();
        for exporter in &self.exporters {
            if let Err(error) = exporter.export(&snapshot) {
                log::error!("error exporting metrics: {error:?}");
            }
        }
        for exporter in &self.exporters {
            if let Err(error) = exporter.shutdown() {
                log::error!("error shutting down metrics exporter: {error:?}");
            }
        }
    }
}

pub struct PipelineBuilder {
    pub datasources: Vec<(DatasourceId, Arc<dyn Datasource>)>,
    pub account_pipes: Vec<Box<dyn AccountPipes>>,
    pub account_deletion_pipes: Vec<Box<dyn AccountDeletionPipes>>,
    pub slot_status_pipes: Vec<Box<dyn SlotStatusPipes>>,
    pub block_details_pipes: Vec<Box<dyn BlockDetailsPipes>>,
    pub instruction_pipes: Vec<Box<dyn for<'a> InstructionPipes<'a>>>,
    pub transaction_pipes: Vec<Box<dyn for<'a> TransactionPipes<'a>>>,
    pub exporters: Vec<Arc<dyn MetricsExporter>>,
    pub datasource_cancellation_token: Option<CancellationToken>,
    pub shutdown_strategy: ShutdownStrategy,
    pub channel_buffer_size: usize,
}

impl Default for PipelineBuilder {
    fn default() -> Self {
        Self {
            datasources: Vec::new(),
            account_pipes: Vec::new(),
            account_deletion_pipes: Vec::new(),
            slot_status_pipes: Vec::new(),
            block_details_pipes: Vec::new(),
            instruction_pipes: Vec::new(),
            transaction_pipes: Vec::new(),
            exporters: Vec::new(),
            datasource_cancellation_token: None,
            shutdown_strategy: ShutdownStrategy::default(),
            channel_buffer_size: DEFAULT_CHANNEL_BUFFER_SIZE,
        }
    }
}

impl PipelineBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn datasource(mut self, datasource: impl Datasource + 'static) -> Self {
        self.datasources
            .push((DatasourceId::new_unique(), Arc::new(datasource)));
        self
    }

    pub fn datasource_with_id(
        mut self,
        datasource: impl Datasource + 'static,
        id: DatasourceId,
    ) -> Self {
        self.datasources.push((id, Arc::new(datasource)));
        self
    }

    pub fn shutdown_strategy(mut self, shutdown_strategy: ShutdownStrategy) -> Self {
        self.shutdown_strategy = shutdown_strategy;
        self
    }

    pub fn account<T, P>(
        mut self,
        decoder: impl for<'a> AccountDecoder<'a, AccountType = T> + Send + Sync + 'static,
        processor: P,
    ) -> Self
    where
        T: Send + Sync + 'static,
        P: for<'a> Processor<AccountProcessorInputType<'a, T>> + Send + Sync + 'static,
    {
        self.account_pipes.push(Box::new(AccountPipe::new(
            Box::new(decoder),
            processor,
            Vec::new(),
        )));
        self
    }

    pub fn account_with_filters<T, P>(
        mut self,
        decoder: impl for<'a> AccountDecoder<'a, AccountType = T> + Send + Sync + 'static,
        processor: P,
        filters: Vec<Box<dyn Filter + 'static>>,
    ) -> Self
    where
        T: Send + Sync + 'static,
        P: for<'a> Processor<AccountProcessorInputType<'a, T>> + Send + Sync + 'static,
    {
        self.account_pipes.push(Box::new(AccountPipe::new(
            Box::new(decoder),
            processor,
            filters,
        )));
        self
    }

    pub fn account_deletions<P>(mut self, processor: P) -> Self
    where
        P: Processor<AccountDeletion> + Send + Sync + 'static,
    {
        self.account_deletion_pipes
            .push(Box::new(AccountDeletionPipe::new(processor, Vec::new())));
        self
    }

    pub fn account_deletions_with_filters<P>(
        mut self,
        processor: P,
        filters: Vec<Box<dyn Filter + 'static>>,
    ) -> Self
    where
        P: Processor<AccountDeletion> + Send + Sync + 'static,
    {
        self.account_deletion_pipes
            .push(Box::new(AccountDeletionPipe::new(processor, filters)));
        self
    }

    pub fn slot_status<P>(mut self, processor: P) -> Self
    where
        P: Processor<SlotStatusUpdate> + Send + Sync + 'static,
    {
        self.slot_status_pipes
            .push(Box::new(SlotStatusPipe::new(processor, Vec::new())));
        self
    }

    pub fn slot_status_with_filters<P>(
        mut self,
        processor: P,
        filters: Vec<Box<dyn Filter + 'static>>,
    ) -> Self
    where
        P: Processor<SlotStatusUpdate> + Send + Sync + 'static,
    {
        self.slot_status_pipes
            .push(Box::new(SlotStatusPipe::new(processor, filters)));
        self
    }

    pub fn block_details<P>(mut self, processor: P) -> Self
    where
        P: Processor<BlockDetails> + Send + Sync + 'static,
    {
        self.block_details_pipes
            .push(Box::new(BlockDetailsPipe::new(processor, Vec::new())));
        self
    }

    pub fn block_details_with_filters<P>(
        mut self,
        processor: P,
        filters: Vec<Box<dyn Filter + 'static>>,
    ) -> Self
    where
        P: Processor<BlockDetails> + Send + Sync + 'static,
    {
        self.block_details_pipes
            .push(Box::new(BlockDetailsPipe::new(processor, filters)));
        self
    }

    pub fn instruction<T, P>(
        mut self,
        decoder: impl for<'a> InstructionDecoder<'a, InstructionType = T> + Send + Sync + 'static,
        processor: P,
    ) -> Self
    where
        T: Send + Sync + 'static,
        P: for<'a> Processor<InstructionProcessorInputType<'a, T>> + Send + Sync + 'static,
    {
        self.instruction_pipes.push(Box::new(InstructionPipe::new(
            Box::new(decoder),
            processor,
            Vec::new(),
        )));
        self
    }

    pub fn instruction_with_filters<T, P>(
        mut self,
        decoder: impl for<'a> InstructionDecoder<'a, InstructionType = T> + Send + Sync + 'static,
        processor: P,
        filters: Vec<Box<dyn Filter + 'static>>,
    ) -> Self
    where
        T: Send + Sync + 'static,
        P: for<'a> Processor<InstructionProcessorInputType<'a, T>> + Send + Sync + 'static,
    {
        self.instruction_pipes.push(Box::new(InstructionPipe::new(
            Box::new(decoder),
            processor,
            filters,
        )));
        self
    }

    pub fn transaction<T, P>(mut self, processor: P) -> Self
    where
        T: InstructionDecoderCollection + 'static,
        P: for<'a> Processor<TransactionProcessorInputType<'a, T>> + Send + Sync + 'static,
    {
        self.transaction_pipes
            .push(Box::new(TransactionPipe::<T, P>::new(
                processor,
                Vec::new(),
            )));
        self
    }

    pub fn transaction_with_filters<T, P>(
        mut self,
        processor: P,
        filters: Vec<Box<dyn Filter + 'static>>,
    ) -> Self
    where
        T: InstructionDecoderCollection + 'static,
        P: for<'a> Processor<TransactionProcessorInputType<'a, T>> + Send + Sync + 'static,
    {
        self.transaction_pipes
            .push(Box::new(TransactionPipe::<T, P>::new(processor, filters)));
        self
    }

    pub fn metrics(mut self, exporter: Arc<dyn MetricsExporter>) -> Self {
        self.exporters.push(exporter);
        self
    }

    pub fn datasource_cancellation_token(mut self, cancellation_token: CancellationToken) -> Self {
        self.datasource_cancellation_token = Some(cancellation_token);
        self
    }

    pub fn channel_buffer_size(mut self, size: usize) -> Self {
        self.channel_buffer_size = size;
        self
    }

    pub fn build(self) -> CarbonResult<Pipeline> {
        if self.channel_buffer_size == 0
            || self.channel_buffer_size > tokio::sync::Semaphore::MAX_PERMITS
        {
            return Err(Error::Custom(format!(
                "channel_buffer_size must be between 1 and {}",
                tokio::sync::Semaphore::MAX_PERMITS
            )));
        }

        register_pipeline_metrics();
        #[cfg(feature = "postgres")]
        crate::postgres::processors::register_postgres_metrics();
        Ok(Pipeline {
            datasources: self.datasources,
            account_pipes: self.account_pipes,
            account_deletion_pipes: self.account_deletion_pipes,
            slot_status_pipes: self.slot_status_pipes,
            block_details_pipes: self.block_details_pipes,
            instruction_pipes: self.instruction_pipes,
            transaction_pipes: self.transaction_pipes,
            exporters: self.exporters,
            datasource_cancellation_token: self.datasource_cancellation_token,
            shutdown_strategy: self.shutdown_strategy,
            channel_buffer_size: self.channel_buffer_size,
        })
    }
}
