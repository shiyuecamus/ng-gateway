use tokio::time;
use tokio_util::sync::CancellationToken;
use tracing::Span;
#[path = "support/common.rs"]
mod common;

use common::{build_init_context, build_versioned_topology, init_tracing};
use ng_driver_dlt645::{connector::Dl645Connector, types::Dl645Version};
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    generation::{ActivationGeneration, ConfigEpoch, SessionEpoch, SessionGeneration},
};
use ng_gateway_sdk::{
    admission::ByteBudget,
    collection::{plan::CollectionPlan, CollectionContext, CollectionIdentity, CollectionOutcome},
    error::DriverResult,
    ingress::IngressGeneration,
    southward::{supervised::SupervisedDriver, CollectItem, Driver},
    supervision::{
        protocol::Connector,
        r#loop::{SupervisorLoop, SupervisorParams},
    },
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

/// Manual integration test: DL/T 645-1997 short disconnect and reconnect.
///
/// This test expects a DL/T 645-1997 slave simulator to be running locally on
/// the configured host/port. It starts the `Dl645Driver`, waits for the
/// connection to reach `Connected` state and then performs a 30-second loop
/// issuing one `collect_data` call per second. During this time you can
/// manually stop and restart the simulator to observe reconnect behavior.
#[tokio::test]
#[ignore]
async fn reconnect_and_collect() {
    // Initialize tracing so that driver and test logs are visible when running
    // this integration test with `--nocapture`.
    init_tracing();
    // Adjust these values to match your local DL/T 645-1997 slave simulator.
    let host = "127.0.0.1";
    let port: u16 = 5679;
    let device_address = "000000000000";
    // DI used for the test point; update it according to the simulator setup.
    let point_dis = ["9010", "9011"];

    let (channel, device, points) =
        build_versioned_topology(Dl645Version::V1997, host, port, device_address, &point_dis);

    let (ctx, device_arc, runtime_points) = build_init_context(channel, device, points);

    let supervisor_ingress = Arc::clone(&ctx.ingress);
    let connector = <Dl645Connector as Connector>::new(ctx)
        .await
        .unwrap_or_else(|e| panic!("create connector failed: {e}"));
    let (loop_, _state_rx) = SupervisorLoop::new_noop_with_span(
        connector,
        SupervisorParams::default(),
        Span::current(),
        Some(supervisor_ingress),
    );
    let driver: SupervisedDriver<Dl645Connector> = SupervisedDriver::new(loop_);

    if let Err(e) = driver.start().await {
        panic!("Dl645Driver::start (1997) failed: {e}");
    }

    let mut conn_rx = driver.subscribe_connection_state();
    let wait_res = time::timeout(Duration::from_secs(10), async move {
        loop {
            let state = conn_rx.borrow().clone();
            if state.phase.is_connected() {
                break;
            }
            if conn_rx.changed().await.is_err() {
                break;
            }
        }
    })
    .await;

    if wait_res.is_err() {
        panic!("timeout waiting for DL/T 645-1997 driver to connect, please check simulator");
    }

    let start = Instant::now();
    let duration = Duration::from_secs(30);
    let mut iteration: u32 = 0;

    while start.elapsed() < duration {
        iteration = iteration.saturating_add(1);
        let items = [(Arc::clone(&device_arc), runtime_points.clone())];
        let ctx = collection_context(&items).expect("valid collection fixture context");
        let res = collect_compiled(&driver, &items, ctx).await;
        match res {
            Ok(outcome) => {
                let values = outcome.data();
                tracing::info!(
                    target: "dlt645::test",
                    iteration,
                    count = values.len(),
                    data = ?values,
                    "DLT645-1997 collect_data succeeded"
                );
            }
            Err(e) => {
                tracing::warn!(
                    target: "dlt645::test",
                    iteration,
                    error = %e,
                    "DLT645-1997 collect_data error"
                );
            }
        }

        time::sleep(Duration::from_secs(1)).await;
    }

    let stop_res = driver.stop().await;
    if let Err(e) = stop_res {
        tracing::warn!(
            target: "dlt645::test",
            error = %e,
            "Dl645Driver::stop (1997) returned error"
        );
    }
}

/// Issue an explicit collection identity for this external read-only fixture.
fn collection_context(items: &[CollectItem]) -> DriverResult<CollectionContext> {
    CollectionContext::new(
        CollectionIdentity {
            generation: IngressGeneration {
                config_epoch: ConfigEpoch::initial(),
                session_epoch: SessionEpoch::initial(),
            },
            attempt: 1,
        },
        CollectionPlan::from_items(items, {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(16 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        })?,
        Instant::now() + Duration::from_secs(30),
        CancellationToken::new(),
    )
}

async fn collect_compiled(
    driver: &impl Driver,
    items: &[CollectItem],
    context: CollectionContext,
) -> DriverResult<CollectionOutcome> {
    let generation = context.identity().generation;
    let caps = driver
        .session_capabilities(generation)?
        .unwrap_or_else(SessionCapabilities::static_default);
    let key = CollectionPlanCacheKey {
        activation_generation: ActivationGeneration::initial(),
        session_generation: SessionGeneration::initial(),
        capabilities: caps,
        concurrency_profile: 1,
    };
    let root = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let compiled =
        driver.compile_collection_plan(generation, items, context.plan(), key, &budget)?;
    driver.execute_compiled_plan(&compiled, context).await
}
