use super::*;
use crate::northward::router::SubscriptionInfo;
use dashmap::DashMap;
use ng_gateway_common::metrics::NGMetricsHub;
use ng_gateway_domain::settings::Southward;
use ng_gateway_models::value::{data_type::DataType, range::NumericBound};
use ng_gateway_native::{
    budget::HostBudgetProvider, point_metadata::PointMetadataProvider,
    runtime_changes::RuntimeChangeProvider,
};
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{
    engineering,
    error::NorthwardError,
    ffi::{
        abi::{self, NG_STATUS_RESOURCE_RETIRED},
        northward_runtime::NativeRuntimeApi,
        point_metadata::NativePointMetadata,
        runtime_changes::NativeRuntimeChanges,
    },
    northward::runtime_api::{PointChange, ScopeChange},
    revocation,
    southward::{
        types::{AccessMode, DataPointType, Status},
        RuntimeDelta, RuntimeDevice, RuntimePoint,
    },
    transform::Transform,
};
use std::{error::Error, num::NonZeroU64, time::Duration};
use tokio::{
    runtime::{Builder, Handle},
    task,
    time::timeout,
};

#[derive(Debug)]
struct Device(i32);

impl RuntimeDevice for Device {
    fn id(&self) -> i32 {
        self.0
    }
    fn device_name(&self) -> &str {
        if self.0 == 3 {
            "流量计"
        } else {
            "备用"
        }
    }
    fn device_type(&self) -> &str {
        "fixture"
    }
    fn channel_id(&self) -> i32 {
        2
    }
    fn status(&self) -> Status {
        Status::Enabled
    }
}

#[derive(Debug)]
struct Point {
    id: i32,
    device: i32,
    transform: Transform,
}

const MINIMUM_BITS: u64 = 0x7ff8_0000_0000_0123;

impl RuntimePoint for Point {
    fn id(&self) -> i32 {
        self.id
    }
    fn device_id(&self) -> i32 {
        self.device
    }
    fn name(&self) -> &str {
        "Temperature"
    }
    fn key(&self) -> &str {
        "temperature"
    }
    fn r#type(&self) -> DataPointType {
        DataPointType::Telemetry
    }
    fn data_type(&self) -> DataType {
        DataType::Float64
    }
    fn access_mode(&self) -> AccessMode {
        AccessMode::ReadWrite
    }
    fn unit(&self) -> Option<&str> {
        Some("")
    }
    fn min_value(&self) -> Option<NumericBound> {
        Some(i128::MIN.into())
    }
    fn max_value(&self) -> Option<NumericBound> {
        Some(i128::MAX.into())
    }
    fn transform(&self) -> &Transform {
        &self.transform
    }
}

fn runtime_scope(
    original: &ByteBudget,
    runtime: &Handle,
) -> Result<(Arc<NGSouthwardManager>, Arc<SubscriptionRouter>), Box<dyn Error>> {
    let manager = Arc::new(NGSouthwardManager::new(
        Arc::new(DashMap::new()),
        Arc::new(NGMetricsHub::new()?),
        Arc::new(Southward::default()),
        Arc::new(revocation::Unavailable),
        Arc::new(engineering::Unavailable),
        original.clone().into(),
        runtime.clone(),
    )?);
    let router = Arc::new(SubscriptionRouter::new(original.clone()));
    Ok((manager, router))
}

#[test]
fn native_lookups_recheck_original_app_scope() -> Result<(), Box<dyn Error>> {
    let original = ByteBudget::try_new(64 * 1024 * 1024)?;
    let runtime = Builder::new_current_thread().enable_all().build()?;
    let (manager, router) = runtime_scope(&original, runtime.handle())?;
    for (id, device) in [(101, 3), (102, 4)] {
        let device_handle: Arc<dyn RuntimeDevice> = Arc::new(Device(device));
        let point: Arc<dyn RuntimePoint> = Arc::new(Point {
            id,
            device,
            transform: Transform {
                transform_data_type: Some(DataType::Int128),
                transform_scale: Some(f64::INFINITY),
                transform_offset: Some(-0.0),
                transform_negate: true,
            },
        });
        manager
            .runtime_index()
            .upsert_point_entry("line", &device_handle, &point, None);
    }
    let sdk = HostBudgetProvider::retained_sdk(&original)?;
    let scoped = Arc::new(CoreNorthwardRuntimeApi::new(
        Arc::clone(&manager),
        Arc::clone(&router),
        7,
        1,
        sdk.clone(),
    ));
    let provider = PointMetadataProvider::new(&original, scoped)?;
    // SAFETY: The installed host provider stays alive through the native lookup client.
    let client = unsafe { NativePointMetadata::from_abi(provider.callbacks(), &sdk) }
        .map_err(|status| format!("metadata retain status {status}"))?;
    assert!(client.by_id(101).map_err(lookup_error)?.is_none());
    assert!(client.list().map_err(lookup_error)?.is_empty());
    router.update(SubscriptionInfo::new(&original, 7, false, Some(&[3]), 0)?)?;
    let baseline = original.used_bytes();
    let point = client
        .by_id(101)
        .map_err(lookup_error)?
        .ok_or("visible point missing")?;
    assert_eq!(&*point.device_name, "流量计");
    assert!(NumericBound::try_from(f64::from_bits(MINIMUM_BITS)).is_err());
    assert_eq!(point.min_value, Some(i128::MIN.into()));
    assert_eq!(point.max_value, Some(i128::MAX.into()));
    assert_eq!(
        point.transform.transform_offset.map(f64::to_bits),
        Some((-0.0_f64).to_bits())
    );
    assert_eq!(point.transform.transform_data_type, Some(DataType::Int128));
    assert_eq!(point.transform.transform_scale, Some(f64::INFINITY));
    assert_eq!(point.unit.as_deref(), Some(""));
    assert!(point.description.is_none());
    // A by-ID materialization is impossible at this limit. A matching row
    // must still authorize by synchronous borrow without one metadata copy.
    let current = original.used_bytes();
    let mut renamed = point.as_ref().clone();
    renamed.point_name = "changed".into();
    let mut revoked = point.as_ref().clone();
    revoked.access_mode = AccessMode::Write;
    let mut missing_unit = point.as_ref().clone();
    missing_unit.unit = None;
    let pin = original
        .reserve(original.limit() - current)
        .ok_or("pin metadata domain")?;
    assert!(matches!(
        client.by_id(101),
        Err(abi::NG_STATUS_RESOURCE_LIMIT)
    ));
    for _ in 0..1000 {
        assert!(client.matches(point.as_ref()).map_err(lookup_error)?);
    }
    for changed in [&renamed, &revoked, &missing_unit] {
        assert!(!client.matches(changed).map_err(lookup_error)?);
    }
    assert_eq!(original.used_bytes(), original.limit());
    drop((pin, renamed, revoked, missing_unit));
    assert_eq!(original.used_bytes(), current);
    let alias = point.device_name.clone();
    drop(point);
    assert!(original.used_bytes() > baseline);
    assert_eq!(&*alias, "流量计");
    drop(alias);
    assert_eq!(original.used_bytes(), baseline);

    let by_path = client
        .by_path("line", "流量计", "temperature")
        .map_err(lookup_error)?
        .ok_or("visible path missing")?;
    assert_eq!(by_path.point_id, 101);
    assert!(client
        .by_path("line", "备用", "temperature")
        .map_err(lookup_error)?
        .is_none());
    let all = client.list().map_err(lookup_error)?;
    assert_eq!(
        all.iter().map(|row| row.point_id).collect::<Vec<_>>(),
        [101]
    );
    drop(all);

    // A renamed point can leave a reader holding the previous path while
    // the numeric ID now resolves to a different, also permitted entry.
    router.update(SubscriptionInfo::new(
        &original,
        7,
        false,
        Some(&[3, 4]),
        0,
    )?)?;
    let directory = manager.runtime_index();
    let key = directory
        .point_id_by_path
        .iter()
        .find(|item| *item.value() == 101)
        .ok_or("original reverse binding")?
        .key()
        .clone();
    directory.point_id_by_path.insert(key.clone(), 102);
    assert_eq!(
        client
            .by_path("line", "备用", "temperature")
            .map_err(lookup_error)?
            .ok_or("current point")?
            .point_id,
        102
    );
    assert!(client
        .by_path("line", "流量计", "temperature")
        .map_err(lookup_error)?
        .is_none());
    directory.point_id_by_path.insert(key, 101);

    router.update(SubscriptionInfo::new(&original, 7, false, Some(&[4]), 0)?)?;
    assert!(!client.matches(by_path.as_ref()).map_err(lookup_error)?);
    drop(by_path);
    assert!(client.by_id(101).map_err(lookup_error)?.is_none());
    assert!(client
        .by_path("line", "流量计", "temperature")
        .map_err(lookup_error)?
        .is_none());
    assert_eq!(
        client
            .list()
            .map_err(lookup_error)?
            .iter()
            .map(|row| row.point_id)
            .collect::<Vec<_>>(),
        [102]
    );
    provider.close();
    assert!(matches!(client.by_id(102), Err(NG_STATUS_RESOURCE_RETIRED)));
    Ok(())
}

fn lookup_error(status: u32) -> String {
    format!("native point lookup returned {status}")
}

#[test]
fn native_scope_notices_rescan_lag_and_end() -> Result<(), Box<dyn Error>> {
    let original = ByteBudget::try_new(64 * 1024 * 1024)?;
    let runtime = Builder::new_current_thread().enable_all().build()?;
    let (manager, router) = runtime_scope(&original, runtime.handle())?;
    let baseline = original.used_bytes();
    let sdk = HostBudgetProvider::retained_sdk(&original)?;
    let installed = Arc::new(CoreNorthwardRuntimeApi::new(
        Arc::clone(&manager),
        Arc::clone(&router),
        7,
        1,
        sdk.clone(),
    ));
    let metadata_scope = Arc::clone(&installed);
    let metadata = PointMetadataProvider::new(&original, metadata_scope)?;
    let provider = RuntimeChangeProvider::new(
        &original,
        runtime.handle().clone(),
        NonZeroU64::MIN,
        installed,
    )?;
    // SAFETY: Both host tables belong to the same retained original application.
    let native =
        unsafe { NativeRuntimeApi::from_abi(metadata.callbacks(), provider.callbacks(), &sdk) }?;
    assert!(native.list_point_meta()?.is_empty());
    let mut notices = native.subscribe_scope_changes()?;

    // Feed the actual host broadcast beyond its 256-hint window before polling its worker.
    for _ in 0..=256 {
        router.update(SubscriptionInfo::new(&original, 8, false, Some(&[3]), 0)?)?;
    }
    let first =
        runtime.block_on(async { timeout(Duration::from_secs(2), notices.next()).await })??;
    assert_eq!(first, Some(ScopeChange::All));
    router.update(SubscriptionInfo::new(&original, 8, false, Some(&[4]), 0)?)?;
    router.update(SubscriptionInfo::new(&original, 7, false, Some(&[3]), 0)?)?;
    let next =
        runtime.block_on(async { timeout(Duration::from_secs(2), notices.next()).await })??;
    assert_eq!(next, Some(ScopeChange::App(7)));

    provider.close();
    let retired =
        runtime.block_on(async { timeout(Duration::from_secs(2), notices.next()).await })??;
    assert_eq!(retired, None);
    assert!(matches!(
        native.subscribe_scope_changes(),
        Err(NorthwardError::NotConnected)
    ));
    metadata.close();
    assert!(matches!(
        native.list_point_meta(),
        Err(NorthwardError::NotConnected)
    ));
    drop(notices);
    drop(native);
    drop(provider);
    drop(metadata);
    router.clear();
    drop(sdk);
    assert_eq!(original.used_bytes(), baseline);
    drop(router);
    drop(manager);
    assert_eq!(original.used_bytes(), ByteBudget::control_bytes()?);
    Ok(())
}

#[test]
fn native_point_changes_disclose_only_authorized_ids() -> Result<(), Box<dyn Error>> {
    let original = ByteBudget::try_new(64 * 1024 * 1024)?;
    let runtime = Builder::new_current_thread().enable_all().build()?;
    let (manager, router) = runtime_scope(&original, runtime.handle())?;
    let baseline = original.used_bytes();
    router.update(SubscriptionInfo::new(&original, 7, false, Some(&[3]), 0)?)?;
    let index = manager.runtime_index();
    let sdk = HostBudgetProvider::retained_sdk(&original)?;
    let installed = Arc::new(CoreNorthwardRuntimeApi::new(
        Arc::clone(&manager),
        Arc::clone(&router),
        7,
        1,
        sdk.clone(),
    ));
    let provider = RuntimeChangeProvider::new(
        &original,
        runtime.handle().clone(),
        NonZeroU64::MIN,
        installed,
    )?;
    // SAFETY: The provider remains installed through this original app subscription.
    let changes = unsafe {
        NativeRuntimeChanges::<PointChange>::subscribe(provider.callbacks(), &sdk, NonZeroU64::MIN)
    }
    .map_err(lookup_error)?;
    let emit = |device: i32, ids: [i32; 3]| {
        let [added, updated, removed] = ids.map(|id| {
            Arc::new(Point {
                id,
                device,
                transform: Transform::default(),
            }) as Arc<dyn RuntimePoint>
        });
        index.runtime_delta_tx.send(RuntimeDelta::PointsChanged {
            device: Arc::new(Device(device)),
            added: vec![added],
            updated: vec![updated],
            removed: vec![removed],
        })
    };
    emit(4, [400, 401, 402])?;
    emit(3, [100, 101, 102])?;
    let event = runtime
        .block_on(async { timeout(Duration::from_secs(2), changes.next()).await })?
        .map_err(lookup_error)?;
    let Some(PointChange::Batch {
        device_id,
        added,
        updated,
        removed,
    }) = event
    else {
        return Err("authorized native point batch did not arrive".into());
    };
    assert_eq!(device_id, 3);
    assert_eq!(added.as_deref(), Some([100].as_slice()));
    assert_eq!(updated.as_deref(), Some([101].as_slice()));
    // Removals remain visible to their authorized preexisting device even after metadata retires.
    assert_eq!(removed.as_deref(), Some([102].as_slice()));
    drop((added, updated, removed));

    router.update(SubscriptionInfo::new(&original, 7, false, Some(&[4]), 0)?)?;
    emit(3, [103, 104, 105])?;
    emit(4, [403, 404, 405])?;
    let next = runtime
        .block_on(async { timeout(Duration::from_secs(2), changes.next()).await })?
        .map_err(lookup_error)?;
    assert!(matches!(
        next,
        Some(PointChange::Batch { device_id: 4, .. })
    ));
    drop(next);

    emit(4, [406, 407, 408])?;
    emit(4, [409, 410, 411])?;
    runtime.block_on(async { task::yield_now().await });
    let coalesced = runtime
        .block_on(async { timeout(Duration::from_secs(2), changes.next()).await })?
        .map_err(lookup_error)?;
    assert!(matches!(coalesced, Some(PointChange::Rescan)));
    provider.close();
    let terminal = runtime
        .block_on(async { timeout(Duration::from_secs(2), changes.next()).await })?
        .map_err(lookup_error)?;
    assert!(terminal.is_none());
    drop(changes);
    drop(provider);
    router.clear();
    drop(sdk);
    assert_eq!(original.used_bytes(), baseline);
    drop(index);
    drop(router);
    drop(manager);
    assert_eq!(original.used_bytes(), ByteBudget::control_bytes()?);
    Ok(())
}
