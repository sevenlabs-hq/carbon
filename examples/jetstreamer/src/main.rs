use {
    carbon_core::{
        error::CarbonResult, instruction::InstructionProcessorInputType, pipeline::Pipeline,
        processor::Processor,
    },
    carbon_jetstreamer_datasource::{
        filter::{JetstreamerFilter, TransactionFilter},
        range::JetstreamerRange,
        JetstreamerDatasource,
    },
    carbon_log_metrics::LogMetrics,
    carbon_token_2022_decoder::{instructions::Token2022Instruction, Token2022Decoder},
    std::{collections::HashSet, env, sync::Arc},
    tokio_util::sync::CancellationToken,
};

#[tokio::main]
pub async fn main() -> CarbonResult<()> {
    dotenv::dotenv().ok();
    env_logger::init();

    let start_slot = env::var("START_SLOT")
        .ok()
        .map(|value| value.parse().expect("START_SLOT is not a valid slot"))
        .unwrap_or(415_500_000);
    let end_slot = env::var("END_SLOT")
        .ok()
        .map(|value| value.parse().expect("END_SLOT is not a valid slot"))
        .unwrap_or(415_500_999);
    assert!(
        start_slot <= end_slot,
        "START_SLOT must not be after END_SLOT"
    );
    let worker_count = env::var("WORKER_COUNT")
        .ok()
        .map(|value| value.parse().expect("WORKER_COUNT is not a valid number"))
        .unwrap_or(4);
    let stats_interval_slots = env::var("STATS_INTERVAL_SLOTS")
        .ok()
        .map(|value| {
            value
                .parse()
                .expect("STATS_INTERVAL_SLOTS is not a valid number")
        })
        .unwrap_or(100);
    assert!(
        stats_interval_slots > 0,
        "STATS_INTERVAL_SLOTS must be at least 1"
    );

    let datasource = JetstreamerDatasource::new_with_old_faithful_mainnet(
        JetstreamerRange::Slot(start_slot, end_slot),
        //  JetstreamerRange::Epoch(epoch) for epoch-based backfill
        JetstreamerFilter {
            include_transactions: true,
            include_blocks: false,
            transaction_filters: vec![TransactionFilter {
                vote: Some(false),
                failed: Some(false),
                account_include: HashSet::from([carbon_token_2022_decoder::PROGRAM_ID]),
                account_exclude: HashSet::new(),
                account_required: HashSet::new(),
            }],
        },
        worker_count,
        Some(stats_interval_slots),
    );
    let cancellation_token = CancellationToken::new();

    Pipeline::builder()
        .datasource(datasource)
        .metrics(Arc::new(LogMetrics::new()))
        .instruction(Token2022Decoder, Token2022InstructionProcessor)
        .shutdown_strategy(carbon_core::pipeline::ShutdownStrategy::ProcessPending)
        .datasource_cancellation_token(cancellation_token.clone())
        .build()?
        .run()
        .await?;

    if !cancellation_token.is_cancelled() {
        log::info!("backfill complete");
    }
    Ok(())
}

pub struct Token2022InstructionProcessor;

impl Processor<InstructionProcessorInputType<'_, Token2022Instruction>>
    for Token2022InstructionProcessor
{
    async fn process(
        &mut self,
        input: &InstructionProcessorInputType<'_, Token2022Instruction>,
    ) -> CarbonResult<()> {
        let slot = input.metadata.transaction_metadata.slot;
        log::info!("token2022 slot={slot} ix={:?}", input.decoded_instruction);
        Ok(())
    }
}
