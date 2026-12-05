use tokio::time;
use tracing::Span;
#[path = "support/common.rs"]
mod common;

use anyhow::{bail, Context, Result as AnyhowResult};
use common::{build_init_context, build_test_topology, init_tracing, CapturingIngress};
use ng_driver_dnp3::connector::Dnp3Connector;
use ng_gateway_sdk::{
    ingress::SampleIngress,
    southward::{supervised::SupervisedDriver, Driver},
    supervision::{
        protocol::Connector,
        r#loop::{SupervisorLoop, SupervisorParams},
    },
};
use std::{env, sync::Arc, time::Duration};

/// Integration test for DNP3 driver.
///
/// Requires an operator-owned simulator selected explicitly with NG_DNP3_MANUAL_HOST.
/// Config: Master Addr 1, Outstation Addr 1024.
/// Points:
/// - Binary Input (Group 1, Index 0)
/// - Analog Input (Group 30, Index 0)
#[tokio::test]
#[ignore]
async fn manual_dnp3_stream() -> AnyhowResult<()> {
    init_tracing();

    let host = env::var("NG_DNP3_MANUAL_HOST")
        .context("Set NG_DNP3_MANUAL_HOST to an explicitly owned manual simulator")?;
    let port = 20000;
    let master_addr = 2;
    let outstation_addr = 1;

    let (channel, device, points) = build_test_topology(&host, port, master_addr, outstation_addr);
    let ingress = Arc::new(CapturingIngress::new());

    // We cast to the trait object type expected by build_init_context
    let pub_trait: Arc<dyn SampleIngress> = ingress.clone();

    let (ctx, _device_arc, _runtime_points) =
        build_init_context(channel, device, points, pub_trait);

    let supervisor_ingress = Arc::clone(&ctx.ingress);
    let connector = <Dnp3Connector as Connector>::new(ctx)
        .await
        .context("Failed to create DNP3 connector")?;
    let (loop_, _state_rx) = SupervisorLoop::new_noop_with_span(
        connector,
        SupervisorParams::default(),
        Span::current(),
        Some(supervisor_ingress),
    );
    let driver: SupervisedDriver<Dnp3Connector> = SupervisedDriver::new(loop_);

    driver.start().await.context("Failed to start driver")?;

    // Run for a fixed duration after start, then stop.
    let shutdown_sleep = time::sleep(Duration::from_secs(60));
    tokio::pin!(shutdown_sleep);

    // Wait for connection
    let mut conn_rx = driver.subscribe_connection_state();
    let wait_connect = time::timeout(Duration::from_secs(10), async {
        loop {
            if conn_rx.borrow().phase.is_connected() {
                break;
            }
            if conn_rx.changed().await.is_err() {
                break;
            }
        }
    })
    .await;

    if wait_connect.is_err() {
        driver
            .stop()
            .await
            .context("Failed to stop driver after connection timeout")?;
        bail!(
            "Timeout waiting for DNP3 connection. Ensure simulator is running at {}:{}",
            host,
            port
        );
    }
    tracing::info!("DNP3 Connected! Streaming data and printing on arrival for up to 60 seconds");

    // Poll captured data and print any new items immediately (best-effort).
    // Note: CapturingIngress stores data in-memory; we avoid re-printing by
    // tracking the previously observed length.
    let mut interval = time::interval(Duration::from_millis(200));
    let mut last_len = 0usize;

    loop {
        tokio::select! {
            _ = &mut shutdown_sleep => {
                tracing::info!("Stopping DNP3 driver after 60 seconds");
                break;
            }
            _ = interval.tick() => {
                let data = ingress.get_data();
                let new_len = data.len();
                if new_len > last_len {
                    for d in &data[last_len..new_len] {
                        tracing::info!("Data: {:?}", d);
                    }
                    last_len = new_len;
                }
            }
        }
    }

    driver.stop().await.context("Failed to stop driver")?;
    Ok(())
}
