#[path = "support/common.rs"]
mod common;

use common::{build_init_context, build_profile_topology, init_tracing};
use ng_driver_cjt188::{connector::Cjt188Connector, types::Cjt188Profile};
use ng_gateway_sdk::{
    southward::{supervised::SupervisedDriver, Driver},
    supervision::{
        protocol::Connector,
        r#loop::{SupervisorLoop, SupervisorParams},
    },
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

/// Manual integration test: CJ/T 188-2004 short disconnect and reconnect.
///
/// This test expects a CJ/T 188-2004 slave simulator to be running locally on
/// the configured host/port.
#[tokio::test]
#[ignore]
async fn reconnect_and_collect() {
    init_tracing();

    // Adjust these values to match your local CJ/T 188 slave simulator setup.
    let host = "127.0.0.1";
    let port: u16 = 5679;
    // Type 10 (Water) + Logical Address
    let device_address = "00000000000001";

    // 901F: Accumulated Flow (Water)
    // Adjust according to simulator capabilities
    let point_dis = ["901F"];

    let (channel, device, points) = build_profile_topology(
        Cjt188Profile::Standard2004,
        host,
        port,
        device_address,
        &point_dis,
    );

    let (ctx, device_arc, runtime_points) = build_init_context(channel, device, points);

    let supervisor_ingress = Arc::clone(&ctx.ingress);
    let connector = <Cjt188Connector as Connector>::new(ctx)
        .await
        .unwrap_or_else(|e| panic!("create connector failed: {e}"));
    let (loop_, _state_rx) = SupervisorLoop::new_noop_with_span(
        connector,
        SupervisorParams::default(),
        tracing::Span::current(),
        Some(supervisor_ingress),
    );
    let driver: SupervisedDriver<Cjt188Connector> = SupervisedDriver::new(loop_);

    if let Err(e) = driver.start().await {
        panic!("Cjt188Driver::start (2004) failed: {e}");
    }

    let mut conn_rx = driver.subscribe_connection_state();
    let wait_res = tokio::time::timeout(Duration::from_secs(10), async move {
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
        panic!("timeout waiting for CJ/T 188-2004 driver to connect, please check simulator");
    }

    let start = Instant::now();
    let duration = Duration::from_secs(30);
    let mut iteration: u32 = 0;

    while start.elapsed() < duration {
        iteration = iteration.saturating_add(1);
        let res = driver
            .collect_data(
                &[(Arc::clone(&device_arc), runtime_points.clone())],
                collection_context(&[(Arc::clone(&device_arc), runtime_points.clone())])
                    .expect("valid collection fixture context"),
            )
            .await;
        match res {
            Ok(outcome) => {
                let values = outcome.data();
                tracing::info!(
                    target: "cjt188::test",
                    iteration,
                    count = values.len(),
                    data = ?values,
                    "CJT188-2004 collect_data succeeded"
                );
            }
            Err(e) => {
                tracing::warn!(
                    target: "cjt188::test",
                    iteration,
                    error = %e,
                    "CJT188-2004 collect_data error"
                );
            }
        }

        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    let stop_res = driver.stop().await;
    if let Err(e) = stop_res {
        tracing::warn!(
            target: "cjt188::test",
            error = %e,
            "Cjt188Driver::stop (2004) returned error"
        );
    }
}

/// Issue an explicit collection identity for this external read-only fixture.
fn collection_context(
    items: &[ng_gateway_sdk::southward::CollectItem],
) -> ng_gateway_sdk::error::DriverResult<ng_gateway_sdk::collection::CollectionContext> {
    ng_gateway_sdk::collection::CollectionContext::new(
        ng_gateway_sdk::collection::CollectionIdentity {
            generation: ng_gateway_sdk::ingress::IngressGeneration {
                config_epoch: 1,
                session_epoch: 1,
            },
            attempt: 1,
        },
        ng_gateway_sdk::collection::plan::CollectionPlan::from_items(items, {
            let root =
                ng_gateway_sdk::admission::ByteBudget::control_bytes().expect("test root layout");
            ng_gateway_sdk::admission::ByteBudget::try_new(
                root.checked_add(16 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        })?,
        std::time::Instant::now() + std::time::Duration::from_secs(30),
        tokio_util::sync::CancellationToken::new(),
    )
}
