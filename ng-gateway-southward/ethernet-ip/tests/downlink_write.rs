//! Manual device controls require native acceptance, exact readback and confirmed shutdown.
use ng_gateway_sdk::collection::plan::CollectionPlan;
mod common;
#[path = "../../../ng-gateway-sdk/tests/support/control_context.rs"]
mod control_context;
use common::{
    build_init_context, build_test_topology, init_tracing, manual_channel_config, wait_connected,
};
use ng_driver_ethernet_ip::{connector::EthernetIpConnector, types::EthernetIpAction};
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{
    collection::{CollectionContext, CollectionIdentity},
    control::{ControlBindingRequest, ControlOutcome},
    ingress::IngressGeneration,
    northward::NorthwardData,
    southward::{
        supervised::SupervisedDriver,
        types::{AccessMode, DataType},
        validation::{ActionInputLimits, ActionInputs},
        Driver, RuntimeAction,
    },
    supervision::{
        protocol::Connector,
        r#loop::{SupervisorLoop, SupervisorParams},
    },
    transform::Transform,
    value::NGValue,
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

#[tokio::test]
#[ignore = "requires explicitly configured manual PLC; never included in the loopback gate"]
async fn downlink_write_point() -> anyhow::Result<()> {
    init_tracing();
    let tags = vec![("MyTag1".into(), DataType::Int32)];
    let value = NGValue::Int32(123);
    let (channel, device, points) =
        build_test_topology(manual_channel_config()?, &tags, AccessMode::ReadWrite)?;
    let (ctx, device, points) = build_init_context(channel, device, points).await?;
    let ingress = Arc::clone(&ctx.ingress);
    let connector = EthernetIpConnector::new(ctx).await?;
    let (supervisor, _) = SupervisorLoop::new_noop_with_span(
        connector,
        SupervisorParams::default(),
        tracing::Span::current(),
        Some(ingress),
    );
    let driver = SupervisedDriver::new(supervisor);
    driver.start().await?;
    let exercise = async {
        wait_connected(driver.subscribe_connection_state(), Duration::from_secs(10)).await?;
        let point = Arc::clone(&points[0]);
        let binding = driver.resolve_control_binding(
            control_context::authority_id(),
            ControlBindingRequest::Point {
                device: device.as_ref(),
                point: point.as_ref(),
                value: &value,
            },
        )?;
        let outcome = driver
            .write_point(
                Arc::clone(&device),
                point,
                &value,
                control_context::Input::new()
                    .expect("standalone original control input")
                    .context(
                        device.as_ref(),
                        binding,
                        Duration::from_secs(3),
                        Some(Arc::new(control_context::JournalProbe::new(Some(
                            16 * 1024,
                        )))),
                    ),
            )
            .await?;
        assert!(matches!(outcome, ControlOutcome::ServiceAccepted { .. }));
        let items = [(Arc::clone(&device), Arc::clone(&points))];
        let observed = driver
            .collect_data(&items, collection_context(&items)?)
            .await?;
        assert!(observed.fully_observed());
        assert_eq!(find_value(observed.data(), &tags[0].0), Some(value));
        Ok::<_, anyhow::Error>(())
    }
    .await;
    let stopped = driver.stop().await;
    exercise?;
    stopped?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires explicitly configured manual PLC; never included in the loopback gate"]
async fn downlink_execute_action_two_parameters() -> anyhow::Result<()> {
    let control_input =
        control_context::Input::new().expect("original input/context receiving fixture");
    init_tracing();
    let tags = vec![
        ("MyTag1".into(), DataType::Int32),
        ("MyTag2".into(), DataType::Float32),
    ];
    let (channel, device, points) =
        build_test_topology(manual_channel_config()?, &tags, AccessMode::Read)?;
    let (ctx, device, points) = build_init_context(channel, device, points).await?;
    let ingress = Arc::clone(&ctx.ingress);
    let connector = EthernetIpConnector::new(ctx).await?;
    let (supervisor, _) = SupervisorLoop::new_noop_with_span(
        connector,
        SupervisorParams::default(),
        tracing::Span::current(),
        Some(ingress),
    );
    let driver = SupervisedDriver::new(supervisor);
    driver.start().await?;
    let exercise =
        async {
            wait_connected(driver.subscribe_connection_state(), Duration::from_secs(10)).await?;
            let action = EthernetIpAction::try_from(ng_gateway_sdk::southward::model::ActionModel {
            id: 1,
            device_id: 1,
            name: "write setpoints".into(),
            command: "writeTag".into(),
            inputs: tags
                .iter()
                .map(|(tag, data_type)| ng_gateway_sdk::southward::model::Parameter {
                    name: tag.clone(),
                    key: tag.clone(),
                    data_type: *data_type,
                    required: true,
                    default_value: None,
                    min_value: None,
                    max_value: None,
                    transform: Transform::default(),
                    driver_config:serde_json::json!({"tagName":tag,"addressKind":"scalar"}),
                })
                .collect(),
        })?;
            let typed = ActionInputs::new(
                action.input_parameters(),
                Some(&serde_json::json!({"MyTag1":123,"MyTag2":456.789f32})),
                ActionInputLimits::new(64, 64 * 1024)?,
            )?
            .resolve(control_input.receiving())?;
            let binding = driver.resolve_control_binding(
                control_context::authority_id(),
                ControlBindingRequest::Action {
                    device: device.as_ref(),
                    action: &action,
                    parameters: &typed,
                },
            )?;
            let outcome = driver
                .execute_action(
                    Arc::clone(&device),
                    Arc::new(action),
                    typed
                        .transfer(control_input.receiving())
                        .expect("actual driver input receiving domain"),
                    control_input.context(
                        device.as_ref(),
                        binding,
                        Duration::from_secs(3),
                        Some(Arc::new(control_context::JournalProbe::new(Some(
                            16 * 1024,
                        )))),
                    ),
                )
                .await?;
            assert!(matches!(outcome, ControlOutcome::ServiceAccepted { .. }));
            let items = [(Arc::clone(&device), Arc::clone(&points))];
            let observed = driver
                .collect_data(&items, collection_context(&items)?)
                .await?;
            assert!(observed.fully_observed());
            assert_eq!(
                find_value(observed.data(), &tags[0].0),
                Some(NGValue::Int32(123))
            );
            assert_eq!(
                find_value(observed.data(), &tags[1].0),
                Some(NGValue::Float32(456.789))
            );
            Ok::<_, anyhow::Error>(())
        }
        .await;
    let stopped = driver.stop().await;
    exercise?;
    stopped?;
    Ok(())
}

fn find_value(data: &[NorthwardData], key: &str) -> Option<NGValue> {
    data.iter()
        .filter_map(|data| match data {
            NorthwardData::Telemetry(data) => Some(&data.values),
            _ => None,
        })
        .flatten()
        .find(|sample| sample.point_key.as_ref() == key)
        .and_then(|sample| sample.value.clone())
}
fn collection_context(
    items: &[ng_gateway_sdk::southward::CollectItem],
) -> ng_gateway_sdk::error::DriverResult<CollectionContext> {
    CollectionContext::new(
        CollectionIdentity {
            generation: IngressGeneration {
                config_epoch: 1,
                session_epoch: 1,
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
        Instant::now() + Duration::from_secs(3),
        CancellationToken::new(),
    )
}
