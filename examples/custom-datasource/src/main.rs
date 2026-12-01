use {
    async_trait::async_trait,
    carbon_core::{
        datasource::{Datasource, DatasourceId, TransactionUpdate, Update, UpdateType},
        error::CarbonResult,
        instruction::InstructionProcessorInputType,
        metrics::{Counter, MetricsRegistry},
        pipeline::Pipeline,
        processor::Processor,
        transformers::transaction_metadata_from_original_meta,
    },
    carbon_jupiter_swap_decoder::{
        instructions::JupiterSwapInstruction, JupiterSwapDecoder,
        PROGRAM_ID as JUPITER_SWAP_PROGRAM_ID,
    },
    carbon_log_metrics::LogMetrics,
    solana_client::{
        client_error::ClientError, nonblocking::rpc_client::RpcClient,
        rpc_client::GetConfirmedSignaturesForAddress2Config, rpc_config::RpcTransactionConfig,
    },
    solana_commitment_config::CommitmentConfig,
    solana_pubkey::Pubkey,
    solana_signature::Signature,
    solana_transaction_status::UiTransactionEncoding,
    std::{env, error::Error, sync::Arc, time::Duration},
    tokio::sync::mpsc::Sender,
    tokio_util::sync::CancellationToken,
};

static FETCHED: Counter = Counter::new(
    "custom_http_poll_transactions_fetched_total",
    "Transactions fetched by the custom HTTP-poll datasource",
);
static FETCH_FAILURES: Counter = Counter::new(
    "custom_http_poll_fetch_failures_total",
    "Failed RPC requests of the custom HTTP-poll datasource",
);

const MAX_FETCH_ATTEMPTS: u32 = 3;

pub struct HttpPollDatasource {
    pub rpc_url: String,
    pub program: Pubkey,
    pub poll_interval: Duration,
    pub batch_limit: usize,
}

impl HttpPollDatasource {
    async fn new_signatures(
        &self,
        rpc: &RpcClient,
        until: Option<Signature>,
    ) -> Result<Vec<Signature>, Box<dyn Error + Send + Sync>> {
        let mut signatures = Vec::new();
        let mut before = None;

        loop {
            let page = rpc
                .get_signatures_for_address_with_config(
                    &self.program,
                    GetConfirmedSignaturesForAddress2Config {
                        before,
                        until,
                        limit: Some(self.batch_limit),
                        commitment: Some(CommitmentConfig::confirmed()),
                    },
                )
                .await?;
            let full_page = page.len() == self.batch_limit;

            for info in &page {
                signatures.push(info.signature.parse::<Signature>()?);
            }

            if until.is_none() || !full_page {
                return Ok(signatures);
            }
            before = signatures.last().copied();
        }
    }
}

#[async_trait]
impl Datasource for HttpPollDatasource {
    async fn consume(
        &self,
        id: DatasourceId,
        sender: Sender<(Update, DatasourceId)>,
        cancellation_token: CancellationToken,
    ) -> CarbonResult<()> {
        let registry = MetricsRegistry::global();
        registry.register_counter(&FETCHED);
        registry.register_counter(&FETCH_FAILURES);

        let rpc =
            RpcClient::new_with_commitment(self.rpc_url.clone(), CommitmentConfig::confirmed());

        let mut last_seen: Option<Signature> = None;
        let mut failed: Vec<(Signature, u32)> = Vec::new();

        loop {
            if cancellation_token.is_cancelled() {
                log::info!("custom datasource cancelled, exiting consume loop");
                return Ok(());
            }

            let signatures = match self.new_signatures(&rpc, last_seen).await {
                Ok(signatures) => signatures,
                Err(e) => {
                    FETCH_FAILURES.inc();
                    log::warn!("getSignaturesForAddress failed: {e}; backing off");
                    if cancel_aware_sleep(&cancellation_token, Duration::from_secs(5)).await {
                        return Ok(());
                    }
                    continue;
                }
            };

            if let Some(newest) = signatures.first() {
                last_seen = Some(*newest);
            }

            let mut batch = std::mem::take(&mut failed);
            batch.extend(signatures.into_iter().rev().map(|signature| (signature, 1)));

            for (signature, attempt) in batch {
                if cancellation_token.is_cancelled() {
                    return Ok(());
                }

                let update = match fetch_update(&rpc, signature).await {
                    Ok(Some(update)) => update,
                    Ok(None) => continue,
                    Err(e) => {
                        FETCH_FAILURES.inc();
                        if attempt < MAX_FETCH_ATTEMPTS {
                            log::warn!("getTransaction({signature}) failed: {e}; retrying on the next poll");
                            failed.push((signature, attempt + 1));
                        } else {
                            log::error!("getTransaction({signature}) failed {attempt} times, skipping it: {e}");
                        }
                        continue;
                    }
                };

                if sender.send((update, id.clone())).await.is_err() {
                    log::info!("pipeline closed, stopping custom datasource");
                    return Ok(());
                }
                FETCHED.inc();
            }

            if cancel_aware_sleep(&cancellation_token, self.poll_interval).await {
                return Ok(());
            }
        }
    }

    fn update_types(&self) -> Vec<UpdateType> {
        vec![UpdateType::Transaction]
    }
}

async fn fetch_update(
    rpc: &RpcClient,
    signature: Signature,
) -> Result<Option<Update>, ClientError> {
    let tx = rpc
        .get_transaction_with_config(
            &signature,
            RpcTransactionConfig {
                encoding: Some(UiTransactionEncoding::Base64),
                commitment: Some(CommitmentConfig::confirmed()),
                max_supported_transaction_version: Some(1),
                min_context_slot: None,
            },
        )
        .await?;

    let Some(decoded) = tx.transaction.transaction.decode() else {
        log::warn!("failed to decode transaction {signature}");
        return Ok(None);
    };

    let Some(meta_original) = tx.transaction.meta else {
        log::warn!("missing transaction metadata for {signature}");
        return Ok(None);
    };

    if meta_original.status.is_err() {
        log::debug!("skipping failed transaction {signature}");
        return Ok(None);
    }

    let Ok(meta) = transaction_metadata_from_original_meta(meta_original) else {
        log::warn!("failed to convert transaction metadata for {signature}");
        return Ok(None);
    };

    Ok(Some(Update::Transaction(Box::new(TransactionUpdate {
        signature,
        transaction: decoded,
        meta,
        is_vote: false,
        slot: tx.slot,
        index: None,
        block_time: tx.block_time,
        block_hash: None,
        bank_id: None,
    }))))
}

async fn cancel_aware_sleep(token: &CancellationToken, dur: Duration) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(dur) => false,
        _ = token.cancelled() => true,
    }
}

#[tokio::main]
pub async fn main() -> CarbonResult<()> {
    dotenv::dotenv().ok();
    env_logger::init();

    let datasource = HttpPollDatasource {
        rpc_url: env::var("RPC_URL").expect("RPC_URL must be set"),
        program: JUPITER_SWAP_PROGRAM_ID,
        poll_interval: Duration::from_secs(5),
        batch_limit: 100,
    };

    Pipeline::builder()
        .datasource(datasource)
        .metrics(Arc::new(LogMetrics::new()))
        .instruction(JupiterSwapDecoder, JupiterSwapInstructionProcessor)
        .shutdown_strategy(carbon_core::pipeline::ShutdownStrategy::Immediate)
        .build()?
        .run()
        .await?;

    Ok(())
}

pub struct JupiterSwapInstructionProcessor;

impl Processor<InstructionProcessorInputType<'_, JupiterSwapInstruction>>
    for JupiterSwapInstructionProcessor
{
    async fn process(
        &mut self,
        input: &InstructionProcessorInputType<'_, JupiterSwapInstruction>,
    ) -> CarbonResult<()> {
        let signature = input.metadata.transaction_metadata.signature;
        let slot = input.metadata.transaction_metadata.slot;
        log::info!(
            "ix slot={slot} sig={signature} instruction={:?}",
            input.decoded_instruction
        );
        Ok(())
    }
}
