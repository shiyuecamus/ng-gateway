//! Manual device controls require native acceptance, exact readback and confirmed shutdown.
use anyhow::{Error as AnyhowError, Result as AnyhowResult};
use control_context::{Input, JournalProbe};
use tracing::Span;
#[path = "support/common.rs"]
mod common;
use common::{
    build_init_context, build_test_topology, init_tracing, manual_channel_config, wait_connected,
};
use ng_driver_ethernet_ip::{connector::EthernetIpConnector, types::EthernetIpAction};
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    control::method::ActionTarget,
    generation::{ActivationGeneration, ConfigEpoch, SessionEpoch, SessionGeneration},
    value::{data_type::DataType, NGValue},
};
use ng_gateway_sdk::{
    admission::ByteBudget,
    collection::{plan::CollectionPlan, CollectionContext, CollectionIdentity, CollectionOutcome},
    control::{ControlBindingRequest, ControlOutcome},
    error::DriverResult,
    ingress::IngressGeneration,
    northward::NorthwardData,
    southward::{
        model::{ActionModel, Parameter},
        supervised::SupervisedDriver,
        types::AccessMode,
        validation::{ActionInputLimits, ActionInputs},
        CollectItem, Driver, RuntimeAction,
    },
    supervision::{
        protocol::Connector,
        r#loop::{SupervisorLoop, SupervisorParams},
    },
    transform::Transform,
};

use ng_gateway_test_support::control_context;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

#[tokio::test]
#[ignore = "requires explicitly configured manual PLC; never included in the loopback gate"]
async fn downlink_write_point() -> AnyhowResult<()> {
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
        Span::current(),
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
                Input::new()
                    .expect("standalone original control input")
                    .context(
                        device.as_ref(),
                        binding,
                        Duration::from_secs(3),
                        Some(Arc::new(JournalProbe::new(Some(16 * 1024)))),
                    ),
            )
            .await?;
        assert!(matches!(outcome, ControlOutcome::ServiceAccepted { .. }));
        let items = [(Arc::clone(&device), Arc::clone(&points))];
        let observed = collect_compiled(&driver, &items, collection_context(&items)?).await?;
        assert!(observed.fully_observed());
        assert_eq!(find_value(observed.data(), &tags[0].0), Some(value));
        Ok::<_, AnyhowError>(())
    }
    .await;
    let stopped = driver.stop().await;
    exercise?;
    stopped?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires explicitly configured manual PLC; never included in the loopback gate"]
async fn execute_two_parameter_action() -> AnyhowResult<()> {
    let control_input = Input::new().expect("original input/context receiving fixture");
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
        Span::current(),
        Some(ingress),
    );
    let driver = SupervisedDriver::new(supervisor);
    driver.start().await?;
    let exercise = async {
        wait_connected(driver.subscribe_connection_state(), Duration::from_secs(10)).await?;
        let action = EthernetIpAction::try_from(ActionModel {
            target: ActionTarget::Parameters,
            id: 1,
            device_id: 1,
            name: "write setpoints".into(),
            command: "writeTag".into(),
            inputs: tags
                .iter()
                .map(|(tag, data_type)| Parameter {
                    name: tag.clone(),
                    key: tag.clone(),
                    data_type: *data_type,
                    required: true,
                    default_value: None,
                    min_value: None,
                    max_value: None,
                    transform: Transform::default(),
                    driver_config: serde_json::json!({"tagName":tag,"addressKind":"scalar"}),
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
                    Some(Arc::new(JournalProbe::new(Some(16 * 1024)))),
                ),
            )
            .await?;
        assert!(matches!(outcome, ControlOutcome::ServiceAccepted { .. }));
        let items = [(Arc::clone(&device), Arc::clone(&points))];
        let observed = collect_compiled(&driver, &items, collection_context(&items)?).await?;
        assert!(observed.fully_observed());
        assert_eq!(
            find_value(observed.data(), &tags[0].0),
            Some(NGValue::Int32(123))
        );
        assert_eq!(
            find_value(observed.data(), &tags[1].0),
            Some(NGValue::Float32(456.789))
        );
        Ok::<_, AnyhowError>(())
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
        Instant::now() + Duration::from_secs(3),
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
