//! Verifies that `Pipeline::run` waits for datasources to stop on shutdown
//! instead of detaching their tasks.

use {
    async_trait::async_trait,
    carbon_core::{
        datasource::{Datasource, DatasourceId, Update, UpdateType},
        error::CarbonResult,
        pipeline::{Pipeline, ShutdownStrategy},
    },
    std::{
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
        time::Duration,
    },
    tokio::sync::{mpsc::Sender, Notify},
    tokio_util::sync::CancellationToken,
};

struct SlowShutdownDatasource {
    started: Arc<Notify>,
    cleaned_up: Arc<AtomicBool>,
}

#[async_trait]
impl Datasource for SlowShutdownDatasource {
    async fn consume(
        &self,
        _id: DatasourceId,
        _sender: Sender<(Update, DatasourceId)>,
        cancellation_token: CancellationToken,
    ) -> CarbonResult<()> {
        self.started.notify_one();
        cancellation_token.cancelled().await;

        // Teardown work that must be observed before `run()` returns.
        tokio::time::sleep(Duration::from_millis(100)).await;
        self.cleaned_up.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn update_types(&self) -> Vec<UpdateType> {
        vec![UpdateType::SlotStatus]
    }
}

#[tokio::test]
async fn immediate_shutdown_waits_for_datasource_teardown() {
    let started = Arc::new(Notify::new());
    let cleaned_up = Arc::new(AtomicBool::new(false));
    let cancellation_token = CancellationToken::new();

    let mut pipeline = Pipeline::builder()
        .datasource(SlowShutdownDatasource {
            started: Arc::clone(&started),
            cleaned_up: Arc::clone(&cleaned_up),
        })
        .datasource_cancellation_token(cancellation_token.clone())
        .shutdown_strategy(ShutdownStrategy::Immediate)
        .build()
        .unwrap();

    tokio::spawn(async move {
        started.notified().await;
        cancellation_token.cancel();
    });

    tokio::time::timeout(Duration::from_secs(5), pipeline.run())
        .await
        .expect("the pipeline should stop")
        .unwrap();

    assert!(
        cleaned_up.load(Ordering::SeqCst),
        "run() returned before the datasource finished its teardown"
    );
}
