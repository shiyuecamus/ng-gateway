use control_context::Input;
use tokio::time;
use tracing::Span;
#[path = "support/common.rs"]
mod common;
#[path = "common/control.rs"]
mod control;
use ng_gateway_test_support::control_context;

use anyhow::{Context, Result as AnyhowResult};
use common::{build_init_context, build_test_topology, init_tracing, CapturingIngress};
use control::build_test_actions;
use ng_driver_dnp3::{connector::Dnp3Connector, types::ControlCode};
use ng_gateway_sdk::{
    control::ControlBindingRequest,
    ingress::SampleIngress,
    southward::{
        supervised::SupervisedDriver,
        validation::{ActionInputLimits, ActionInputs},
        Driver, RuntimeAction,
    },
    supervision::{
        protocol::Connector,
        r#loop::{SupervisorLoop, SupervisorParams},
    },
};
use serde_json::json;
use std::{env, sync::Arc, time::Duration};

/// Integration test for DNP3 actions (Control).
///
/// Requires an operator-owned simulator selected explicitly with NG_DNP3_MANUAL_HOST.
/// Config: Master Addr 1, Outstation Addr 1024.
/// Points:
/// - Binary Input (Group 1, Index 0)
/// - Analog Input (Group 30, Index 0)
#[tokio::test]
#[ignore]
async fn dnp3_execute_actions() -> AnyhowResult<()> {
    let control_input = Input::new().expect("original input/context receiving fixture");
    init_tracing();

    let host = env::var("NG_DNP3_MANUAL_HOST")
        .context("Set NG_DNP3_MANUAL_HOST to an explicitly owned manual simulator")?;
    let port = 20000;
    let master_addr = 2;
    let outstation_addr = 1;

    let (channel, device, points) = build_test_topology(&host, port, master_addr, outstation_addr);
    let actions = build_test_actions(device.id);
    let ingress = Arc::new(CapturingIngress::new());

    // We cast to the trait object type expected by build_init_context
    let pub_trait: Arc<dyn SampleIngress> = ingress.clone();

    let (ctx, device_arc, _runtime_points) = build_init_context(channel, device, points, pub_trait);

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
        driver.stop().await?;
        anyhow::bail!(
            "Timeout waiting for DNP3 connection. Ensure simulator is running at {}:{}",
            host,
            port
        );
    }
    tracing::info!("DNP3 Connected! Executing actions...");

    // 1. Test CROB (Pulse On)
    let crob_action = actions
        .iter()
        .find(|a| a.command == "control_relay")
        .context("CROB action not found")?;

    // Pulse On (value = true, or specific op type)
    // let params = json!(true);

    // tracing::info!("Executing CROB LatchOn...");
    // let result = driver
    //     .execute_action(
    //         device_arc.as_ref(),
    //         crob_action as &dyn RuntimeAction,
    //         Some(params),
    //     )
    //     .await;

    // assert!(result.is_ok(), "CROB LatchOn failed: {:?}", result.err());

    // 2. Test CROB (Pulse Off / Open) via string (scalar-only path)
    let params_off = json!(u8::from(ControlCode::PulseOffNul));

    tracing::info!("Executing CROB PulseOff...");
    let inputs = crob_action.input_parameters();
    let typed = ActionInputs::new(
        inputs,
        Some(&params_off),
        ActionInputLimits::new(64, 64 * 1024)?,
    )?
    .resolve(control_input.receiving())?;
    let binding = driver.resolve_control_binding(
        control_context::authority_id(),
        ControlBindingRequest::Action {
            device: device_arc.as_ref(),
            action: crob_action,
            parameters: &typed,
        },
    )?;
    let result = driver
        .execute_action(
            Arc::clone(&device_arc),
            Arc::new(crob_action.clone()),
            typed
                .transfer(control_input.receiving())
                .expect("actual driver input receiving domain"),
            control_input.context(device_arc.as_ref(), binding, Duration::from_secs(5), None),
        )
        .await;

    assert!(result.is_ok(), "CROB PulseOff failed: {:?}", result.err());

    // 3. Test Analog Output
    let ao_action = actions
        .into_iter()
        .find(|a| a.command == "analog_output")
        .context("Analog Output action not found")?;

    let ao_params = json!(224.912);

    tracing::info!("Executing Analog Output...");
    let inputs = ao_action.input_parameters();
    let typed = ActionInputs::new(
        inputs,
        Some(&ao_params),
        ActionInputLimits::new(64, 64 * 1024)?,
    )?
    .resolve(control_input.receiving())?;
    let binding = driver.resolve_control_binding(
        control_context::authority_id(),
        ControlBindingRequest::Action {
            device: device_arc.as_ref(),
            action: &ao_action,
            parameters: &typed,
        },
    )?;
    let result = driver
        .execute_action(
            Arc::clone(&device_arc),
            Arc::new(ao_action),
            typed
                .transfer(control_input.receiving())
                .expect("actual driver input receiving domain"),
            control_input.context(device_arc.as_ref(), binding, Duration::from_secs(5), None),
        )
        .await;

    assert!(result.is_ok(), "Analog Output failed: {:?}", result.err());

    // Stop driver
    driver.stop().await.context("Failed to stop driver")?;
    Ok(())
}
