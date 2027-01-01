use crate::journal::Input;
use tokio::time;
use tracing::Span;
#[path = "support/common.rs"]
mod common;
#[path = "common/control.rs"]
mod control;
#[path = "support/journal.rs"]
mod journal;
use journal::Journal;

use common::{build_init_context, build_test_topology, init_tracing, CapturingIngress};
use control::build_test_actions;
use dnp3::{
    app::{self, control::CommandStatus, NullListener},
    link::{EndpointAddress, LinkErrorMode},
    outstation::{
        database::EventBufferConfig, DefaultControlHandler, OutstationApplication,
        OutstationConfig, OutstationInformation,
    },
    tcp::{AddressFilter, Server},
};
use ng_driver_dnp3::{
    connector::Dnp3Connector,
    types::{Command, ControlCode, Dnp3ControlMode, Dnp3Parameter},
};
use ng_gateway_models::control::{binding::PhysicalAuthorityId, phase::ControlSendPhase};
use ng_gateway_sdk::{
    control::{ControlBindingRequest, ControlOutcome},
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
use std::{error::Error, net::SocketAddr, sync::Arc, time::Duration};
use uuid::Uuid;

type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

struct Application;
impl OutstationApplication for Application {}

struct Information;
impl OutstationInformation for Information {}

#[tokio::test]
async fn gateway_master_uses_real_tcp_peer_for_sbo_and_direct_operate() -> TestResult {
    let control_input = Input::new().expect("original input/context receiving fixture");
    init_tracing();
    let mut server =
        Server::new_tcp_server(LinkErrorMode::Close, SocketAddr::from(([127, 0, 0, 1], 0)));
    let outstation_config = OutstationConfig::new(
        EndpointAddress::try_new(1)?,
        EndpointAddress::try_new(2)?,
        EventBufferConfig::all_types(8),
    );
    let (outstation, outstation_future) = server.add_outstation_no_spawn(
        outstation_config,
        Box::new(Application),
        Box::new(Information),
        DefaultControlHandler::with_status(CommandStatus::Success),
        NullListener::create(),
        AddressFilter::Any,
    )?;
    let (server_handle, server_future) = server.bind_no_spawn().await?;
    let port = server_handle
        .local_addr()
        .ok_or("missing local outstation port")?
        .port();
    let outstation_task = tokio::spawn(outstation_future);
    let server_task = tokio::spawn(server_future);

    let (channel, device, points) = build_test_topology("127.0.0.1", port, 2, 1);
    let action = build_test_actions(device.id)
        .into_iter()
        .find(|action| action.command == "control_relay")
        .ok_or("missing CROB action")?;
    let mut direct_action = action.clone();
    let mut parameter = direct_action.input_parameters[0]
        .as_any()
        .downcast_ref::<Dnp3Parameter>()
        .ok_or("CROB parameter type changed")?
        .clone();
    let Command::Output(ref mut output) = parameter.command else {
        return Err("expected output command".into());
    };
    output.mode = Dnp3ControlMode::DirectOperate;
    direct_action.input_parameters[0] = Arc::new(parameter);
    let ingress: Arc<dyn SampleIngress> = Arc::new(CapturingIngress::new());
    let (ctx, device, _) = build_init_context(channel, device, points, ingress);
    let supervisor_ingress = Arc::clone(&ctx.ingress);
    let connector = Dnp3Connector::new(ctx).await?;
    let (supervisor, _) = SupervisorLoop::new_noop_with_span(
        connector,
        SupervisorParams::default(),
        Span::none(),
        Some(supervisor_ingress),
    );
    let driver = SupervisedDriver::new(supervisor);
    driver.start().await?;
    let mut connection = driver.subscribe_connection_state();
    time::timeout(Duration::from_secs(10), async {
        while !connection.borrow().phase.is_connected() {
            connection
                .changed()
                .await
                .map_err(|_| "driver state owner closed")?;
        }
        Ok::<(), Box<dyn Error + Send + Sync>>(())
    })
    .await??;

    let parameters = ActionInputs::new(
        action.input_parameters(),
        Some(&json!(u8::from(ControlCode::PulseOffNul))),
        ActionInputLimits::new(64, 64 * 1024)?,
    )?
    .resolve(control_input.receiving())?;
    let authority_id = PhysicalAuthorityId::try_from(Uuid::from_u128(7))?;
    let binding = driver.resolve_control_binding(
        authority_id,
        ControlBindingRequest::Action {
            device: device.as_ref(),
            action: &action,
            parameters: &parameters,
        },
    )?;
    let journal = Arc::new(Journal::default());
    let sbo_context = control_input.context(binding, Arc::clone(&journal));
    let result = driver
        .execute_action(
            Arc::clone(&device),
            Arc::new(action),
            parameters
                .transfer(control_input.receiving())
                .expect("actual driver input receiving domain"),
            sbo_context,
        )
        .await?;
    assert!(matches!(result, ControlOutcome::ServiceAccepted { .. }));
    assert_eq!(
        *journal.phases.lock().await,
        vec![ControlSendPhase::Select, ControlSendPhase::Operate]
    );
    assert_eq!(journal.selected.lock().await.len(), 1);

    let direct_parameters = ActionInputs::new(
        direct_action.input_parameters(),
        Some(&json!(u8::from(ControlCode::PulseOffNul))),
        ActionInputLimits::new(64, 64 * 1024)?,
    )?
    .resolve(control_input.receiving())?;
    let direct_binding = driver.resolve_control_binding(
        authority_id,
        ControlBindingRequest::Action {
            device: device.as_ref(),
            action: &direct_action,
            parameters: &direct_parameters,
        },
    )?;
    let direct_journal = Arc::new(Journal::default());
    let direct_result = driver
        .execute_action(
            Arc::clone(&device),
            Arc::new(direct_action),
            direct_parameters
                .transfer(control_input.receiving())
                .expect("actual driver input receiving domain"),
            control_input.context(direct_binding, Arc::clone(&direct_journal)),
        )
        .await?;
    assert!(matches!(
        direct_result,
        ControlOutcome::ServiceAccepted { .. }
    ));
    assert_eq!(
        *direct_journal.phases.lock().await,
        vec![ControlSendPhase::Action]
    );
    assert!(direct_journal.selected.lock().await.is_empty());

    driver.stop().await?;
    drop(outstation);
    drop(server_handle);
    time::timeout(Duration::from_secs(5), outstation_task).await??;
    assert!(matches!(
        time::timeout(Duration::from_secs(5), server_task).await??,
        app::Shutdown
    ));
    Ok(())
}
