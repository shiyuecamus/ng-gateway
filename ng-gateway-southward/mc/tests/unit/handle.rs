//! Actual pool I/O must execute each native frame once, independent of point aliases.

use super::*;
use crate::{
    connection::{Connection, ConnectionConfig},
    types::{McAddress, McChannelConfig},
};
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    generation::{ActivationGeneration, SessionGeneration},
    value::data_type::DataType,
};
use ng_gateway_sdk::{
    admission::ByteBudget,
    collection::{plan::CollectionPlan, CollectionIdentity},
    ingress::IngressGeneration,
    southward::{
        model::ConnectionPolicy,
        types::{CollectionType, DataPointType, ReportType, Status},
    },
    transform::Transform,
};
use ng_proto_mc::device::Address;

use std::{
    error::Error,
    io::Error as IoError,
    str::FromStr,
    sync::atomic::AtomicUsize,
    time::{Duration, Instant},
};
use tokio::io::{self, AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn aliased_points_share_one_native_frame_across_the_connection_pool(
) -> Result<(), Box<dyn Error>> {
    let config: McChannelConfig = serde_json::from_value(serde_json::json!({
        "host":"127.0.0.1", "series":"qL", "frame":"3e", "connectionCount":2,
        "maxOperationBytes":2, "maxBytesPerFrame":256,
    }))?;
    let limits = config.limits()?;
    let native_config = Arc::new(ConnectionConfig {
        limits,
        route: config.route.into(),
        monitoring_timer: config.monitoring_timer,
        read_timeout: Duration::from_secs(1),
        write_timeout: Duration::from_secs(1),
        queue_items: 2,
        queue_bytes: 512,
    });
    let channel = Arc::new(McChannel {
        id: 1,
        name: "owned-lab".into(),
        driver_id: 1,
        collection_type: CollectionType::Collection,
        report_type: ReportType::Always,
        period: Some(100),
        status: Status::Enabled,
        connection_policy: ConnectionPolicy::default(),
        config,
    });
    let handle = McHandle::new(channel);
    let observed_frames = Arc::new(AtomicUsize::new(0));
    let mut sessions = Vec::new();
    let mut owners = Vec::new();
    let mut peers = Vec::new();
    for _ in 0..2 {
        let (transport, mut peer) = io::duplex(256);
        let (session, task) = Connection::with_stream(Arc::clone(&native_config), transport)?;
        owners.push(task.spawn());
        assert!(session.wait_for_active().await);
        sessions.push(session);
        let observed_frames = Arc::clone(&observed_frames);
        peers.push(tokio::spawn(async move {
            let mut wire = [0u8; 21];
            while peer.read_exact(&mut wire).await.is_ok() {
                assert_eq!(&wire[..2], &[0x50, 0]);
                assert_eq!(&wire[11..], &[1, 4, 0, 0, 100, 0, 0, 0xa8, 1, 0]);
                observed_frames.fetch_add(1, Ordering::Relaxed);
                peer.write_all(&[0xd0, 0, 0, 0xff, 0xff, 3, 0, 4, 0, 0, 0, 0x34, 0x12])
                    .await?;
            }
            Ok::<_, IoError>(())
        }));
    }
    handle.attach_pool(Arc::new(McSessionPool::new(
        sessions.iter().map(Arc::clone).collect(),
    )?));
    let device: Arc<dyn RuntimeDevice> = Arc::new(McDevice {
        id: 1,
        channel_id: 1,
        device_name: "lab".into(),
        device_type: "memory".into(),
        status: Status::Enabled,
    });
    let mut points: Vec<Arc<dyn RuntimePoint>> = Vec::new();
    for id in [1, 2] {
        points.push(Arc::new(McPoint {
            id,
            device_id: 1,
            name: format!("Alias{id}"),
            key: format!("alias-{id}"),
            r#type: DataPointType::Telemetry,
            data_type: DataType::UInt16,
            access_mode: AccessMode::Read,
            unit: None,
            min_value: None,
            max_value: None,
            transform: Transform::default(),
            address: McAddress {
                raw: "D100".into(),
                logical: Some(Address::from_str("D100")?),
            },
            string_len_bytes: None,
        }));
    }
    let items = vec![(device, Arc::from(points))];
    let context = CollectionContext::new(
        CollectionIdentity {
            generation: IngressGeneration {
                config_epoch: 1,
                session_epoch: 1,
            },
            attempt: 1,
        },
        CollectionPlan::from_items(&items, {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        })?,
        Instant::now() + Duration::from_secs(2),
        CancellationToken::new(),
    )?;
    let plan_budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
            .expect("test budget admission")
    };
    let caps = handle
        .session_capabilities()
        .unwrap_or_else(SessionCapabilities::static_default);
    let key = CollectionPlanCacheKey {
        activation_generation: ActivationGeneration::initial(),
        session_generation: SessionGeneration::initial(),
        capabilities: caps,
        concurrency_profile: 1,
    };
    let compiled = handle.compile_collection_plan(&items, context.plan(), key, &plan_budget)?;
    let outcome = handle.execute_compiled_plan(&compiled, context).await?;
    let count = observed_frames.load(Ordering::Relaxed);
    handle.detach_pool();
    for session in sessions {
        session.shutdown();
    }
    for owner in owners {
        owner.await?;
    }
    for peer in peers {
        peer.await??;
    }
    assert!(outcome.fully_observed());
    assert_eq!(
        count, 1,
        "one qualified global plan must not be discarded and re-planned per source slice"
    );
    Ok(())
}
