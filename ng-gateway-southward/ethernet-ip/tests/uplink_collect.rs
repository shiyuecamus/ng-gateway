//! Explicit manual-device collection; every requested observation and shutdown must succeed.
use anyhow::{Error as AnyhowError, Result as AnyhowResult};
use tracing::Span;
#[path = "support/common.rs"]
mod common;
use common::{
    build_init_context, build_test_topology, init_tracing, manual_channel_config, wait_connected,
};
use ng_driver_ethernet_ip::{connector::EthernetIpConnector, types::EthernetIpChannel};
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    generation::{ActivationGeneration, ConfigEpoch, SessionEpoch, SessionGeneration},
    value::data_type::DataType,
};
use ng_gateway_sdk::{
    admission::ByteBudget,
    collection::{plan::CollectionPlan, CollectionContext, CollectionIdentity, CollectionOutcome},
    error::{DriverError, DriverResult},
    ingress::IngressGeneration,
    northward::NorthwardData,
    southward::{supervised::SupervisedDriver, types::AccessMode, CollectItem, Driver},
    supervision::{
        protocol::Connector,
        r#loop::{SupervisorLoop, SupervisorParams},
    },
};

use std::{
    collections::HashSet,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

#[tokio::test]
#[ignore = "requires explicitly configured manual PLC; never included in the loopback gate"]
async fn uplink_collect_data_once() -> AnyhowResult<()> {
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
        let items = [(Arc::clone(&device), Arc::clone(&points))];
        let context = CollectionContext::new(
            CollectionIdentity {
                generation: IngressGeneration {
                    config_epoch: ConfigEpoch::initial(),
                    session_epoch: SessionEpoch::initial(),
                },
                attempt: 1,
            },
            CollectionPlan::from_items(&items, {
                let root = ByteBudget::control_bytes().expect("test root layout");
                ByteBudget::try_new(
                    root.checked_add(16 * 1024 * 1024)
                        .expect("test quota total"),
                )
                .expect("test budget admission")
            })?,
            Instant::now() + Duration::from_secs(3),
            CancellationToken::new(),
        )?;
        let outcome = collect_compiled(&driver, &items, context).await?;
        assert!(outcome.fully_observed());
        let returned = outcome
            .data()
            .iter()
            .filter_map(|data| match data {
                NorthwardData::Telemetry(data) => Some(&data.values),
                _ => None,
            })
            .flatten()
            .map(|sample| sample.point_key.as_ref())
            .collect::<HashSet<_>>();
        let expected = tags
            .iter()
            .map(|(tag, _)| tag.as_str())
            .collect::<HashSet<_>>();
        assert_eq!(returned, expected);
        Ok::<_, AnyhowError>(())
    }
    .await;
    let stopped = driver.stop().await;
    exercise?;
    stopped?;
    Ok(())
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

#[tokio::test]
async fn initialization_requires_the_exact_host_catalog_capacity_without_connecting(
) -> AnyhowResult<()> {
    for missing in [true, false] {
        let config = serde_json::from_value(serde_json::json!({
            "host":"127.0.0.1","port":1,"controllerProfile":"logix5000",
            "controllerIdentity":{"vendorId":1,"deviceType":14,"productCode":4660,"revisionMajor":32,"revisionMinor":2,"serialNumber":1985229328}
        }))?;
        let (channel, device, points) = build_test_topology(config, &[], AccessMode::Read)?;
        let (mut context, _, _) = build_init_context(channel, device, points).await?;
        if missing {
            context.prepared = None;
        } else {
            let mut replacement = context
                .runtime_channel
                .downcast_ref::<EthernetIpChannel>()
                .ok_or_else(|| anyhow::anyhow!("fixture channel type changed"))?
                .clone();
            replacement.config.max_metadata_bytes += 1;
            context.runtime_channel = Arc::new(replacement);
        }
        assert!(matches!(
            EthernetIpConnector::new(context).await,
            Err(DriverError::ConfigurationError(_))
        ));
    }
    Ok(())
}
