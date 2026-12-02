//! Capability-cache behavior at real request-data and replacement storage boundaries.

use super::*;
use async_trait::async_trait;
use ng_gateway_domain::{
    domain::network::{
        ApMode, ApStatus, ConfigureApRequest, ForgetWifiRequest, IpConfig, NetworkCapabilities,
        NetworkInterfaceDetail, NetworkInterfaceSummary, PlatformSupport, SavedWifiConnection,
        StaApCapability, WifiAccessPoint, WifiBand, WifiConnectPreflight, WifiConnectRequest,
        WifiDisconnectRequest, WifiMode, WifiStaStatus, WirelessInterfaceCapability,
    },
    error::{
        network::{NetworkAdmissionError, NetworkError},
        NGError,
    },
    web::input::RequestOrigin,
};
use ng_gateway_runtime::admission::{output::Output, ByteLease};
use std::{
    error::Error,
    io,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::sync::Notify;

/// A finite detector fixture exposes refresh count and a controlled asynchronous return.
struct Detector {
    /// Number of actual detector invocations.
    calls: Arc<AtomicUsize>,
    /// Report entry before returning native data.
    entered: Arc<Notify>,
    /// Hold only the explicitly requested detection; tests release it without sleeping.
    release: Option<Arc<Notify>>,
}

/// Populate every capability field, including ordered variable-length nested fields.
fn capabilities() -> NetworkCapabilities {
    NetworkCapabilities {
        platform: PlatformSupport::Full,
        os: "fixture-os".to_owned(),
        arch: "aarch64".to_owned(),
        network_manager_available: true,
        network_manager_version: Some("1.46.0-fixture".to_owned()),
        can_configure_interfaces: true,
        can_scan_wifi: true,
        can_connect_wifi: true,
        can_manage_ap: true,
        ap_mode: ApMode::Concurrent,
        sta_ap_capability: StaApCapability::SingleCardConcurrent,
        wireless_interfaces: vec![WirelessInterfaceCapability {
            name: "无线 wlan20".to_owned(),
            phy: "phy20".to_owned(),
            supported_modes: vec!["managed".to_owned(), "AP".to_owned(), "monitor".to_owned()],
            supports_sta_ap_concurrent: true,
            supported_bands: vec![WifiBand::Band2_4Ghz, WifiBand::Band5Ghz, WifiBand::Band6Ghz],
            current_mode: Some(WifiMode::Station),
        }],
    }
}

/// Construct the actual facade/cache with a detector that performs no OS or radio action.
fn service(
    original: &ByteBudget,
    release: Option<Arc<Notify>>,
) -> (NetworkService, Arc<AtomicUsize>, Arc<Notify>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(Notify::new());
    (
        NetworkService {
            original: original.clone(),
            manager: Box::new(Detector {
                calls: Arc::clone(&calls),
                entered: Arc::clone(&entered),
                release,
            }),
            capabilities: RwLock::new(None),
            refresh: Mutex::new(()),
        },
        calls,
        entered,
    )
}

#[async_trait]
impl PlatformNetworkManager for Detector {
    async fn detect_capabilities(
        &self,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<NetworkCapabilities>> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        let value = NetworkFields::receive_capabilities(&receiving, &capabilities())
            .map_err(NGError::network_admission)?;
        self.entered.notify_one();
        if let Some(release) = &self.release {
            release.notified().await;
        }
        Ok(value)
    }
    async fn list_interfaces(
        &self,
        _: RequestInput<()>,
    ) -> NGResult<RequestInput<Vec<NetworkInterfaceSummary>>> {
        Err(NGError::ServiceUnavailable)
    }
    async fn get_interface(
        &self,
        _: &str,
        _: RequestInput<()>,
    ) -> NGResult<RequestInput<NetworkInterfaceDetail>> {
        Err(NGError::ServiceUnavailable)
    }
    async fn configure_interface(
        &self,
        _: &str,
        _: &IpConfig,
        _: &RequestInput<()>,
    ) -> NGResult<()> {
        Err(NGError::ServiceUnavailable)
    }
    async fn scan_wifi(
        &self,
        interface_name: Option<&str>,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<Vec<WifiAccessPoint>>> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        if interface_name.is_some() {
            return Err(NetworkError::WifiScanFailed("location permission denied".into()).into());
        }
        Ok(receiving.map(|()| Vec::new()))
    }
    async fn wifi_connect_preflight(
        &self,
        _: &RequestInput<WifiConnectRequest>,
    ) -> NGResult<RequestInput<WifiConnectPreflight>> {
        Err(NGError::ServiceUnavailable)
    }
    async fn connect_wifi(
        &self,
        _: Shared<RequestInput<WifiConnectRequest>>,
    ) -> NGResult<RequestInput<WifiStaStatus>> {
        Err(NGError::ServiceUnavailable)
    }
    async fn disconnect_wifi(
        &self,
        _: Shared<RequestInput<WifiDisconnectRequest>>,
    ) -> NGResult<()> {
        Err(NGError::ServiceUnavailable)
    }
    async fn wifi_sta_status(
        &self,
        _: Option<&str>,
        _: RequestInput<()>,
    ) -> NGResult<RequestInput<WifiStaStatus>> {
        Err(NGError::ServiceUnavailable)
    }
    async fn list_saved_wifi_connections(
        &self,
        _: RequestInput<()>,
    ) -> NGResult<RequestInput<Vec<SavedWifiConnection>>> {
        Err(NGError::ServiceUnavailable)
    }
    async fn forget_wifi(&self, _: Shared<RequestInput<ForgetWifiRequest>>) -> NGResult<()> {
        Err(NGError::ServiceUnavailable)
    }
    async fn ap_status(&self, _: &RequestInput<()>) -> NGResult<ApStatus> {
        Err(NGError::ServiceUnavailable)
    }
    async fn start_ap(&self, _: RequestInput<()>) -> NGResult<ApStatus> {
        Err(NGError::ServiceUnavailable)
    }
    async fn stop_ap(&self, _: RequestInput<()>) -> NGResult<ApStatus> {
        Err(NGError::ServiceUnavailable)
    }
    async fn configure_ap(&self, _: RequestInput<ConfigureApRequest>) -> NGResult<ApStatus> {
        Err(NGError::ServiceUnavailable)
    }
}

/// Owned Wi-Fi input must reserve its original shared backing before native dispatch.
#[tokio::test]
async fn wifi_input_refuses_before_dispatch() -> Result<(), Box<dyn Error>> {
    let original = ByteBudget::try_new(64 * 1024)?;
    let root = original.used_bytes();
    let (owner, _, _) = service(&original, None);
    let request = || {
        crate::request_input_fixture::input(&original, || WifiConnectRequest {
            ssid: "fixture station".into(),
            password: None,
            bssid: None,
            hidden: None,
            interface_name: None,
            ip_config: None,
        })
    };
    let refused = request()?;
    let pressure = original
        .reserve(original.limit() - original.used_bytes())
        .ok_or("Wi-Fi admission pressure fixture")?;
    assert!(matches!(
        owner.connect_wifi(refused).await,
        Err(NGError::NetworkAdmission(NetworkAdmissionError::Capacity(error)))
            if error.kind() == io::ErrorKind::OutOfMemory
    ));
    drop(pressure);
    assert_eq!(original.used_bytes(), root);
    assert!(matches!(
        owner.connect_wifi(request()?).await,
        Err(NGError::ServiceUnavailable)
    ));
    assert_eq!(original.used_bytes(), root);
    Ok(())
}

/// A scan keeps platform diagnostics in its original receiver and refuses foreign or full budgets.
#[tokio::test]
async fn scan_retains_diagnostics() -> Result<(), Box<dyn Error>> {
    let original = ByteBudget::try_new(64 * 1024)?;
    let foreign = ByteBudget::try_new(64 * 1024)?;
    let (owner, calls, _) = service(&original, None);
    let root = original.used_bytes();
    let request = || crate::request_input_fixture::input(&original, || ());
    let wrong = crate::request_input_fixture::input(&foreign, || ())?;
    assert!(matches!(
        owner.scan_wifi_result(None, wrong).await,
        Err(NGError::NetworkAdmission(
            NetworkAdmissionError::Unavailable(_)
        ))
    ));
    assert_eq!(calls.load(Ordering::Acquire), 0);

    let empty = owner.scan_wifi_result(None, request()?).await?;
    assert_eq!(empty.status, WifiScanStatus::Ready);
    assert!(empty.access_points.is_empty() && empty.message.is_none());
    drop(empty);

    let full = request()?;
    let pressure = original
        .reserve(original.limit() - original.used_bytes())
        .ok_or("scan pressure")?;
    assert!(matches!(
        owner.scan_wifi_result(Some("fixture"), full).await,
        Err(NGError::NetworkAdmission(NetworkAdmissionError::Capacity(
            _
        )))
    ));
    drop(pressure);
    let result = owner.scan_wifi_result(Some("fixture"), request()?).await?;
    assert_eq!(result.status, WifiScanStatus::PermissionRequired);
    assert!(result.access_points.is_empty());
    assert!(result
        .message
        .as_deref()
        .is_some_and(|message| message.contains("location permission denied")));
    assert!(original.used_bytes() > root);
    drop(result);
    assert_eq!(calls.load(Ordering::Acquire), 3);
    assert_eq!(original.used_bytes(), root);
    Ok(())
}

/// Concurrent cold requests share one refresh and retain two separately admitted complete replies.
#[tokio::test]
async fn concurrent_capability_misses_coalesce_and_preserve_all_nested_fields(
) -> Result<(), Box<dyn Error>> {
    let original = ByteBudget::try_new(256 * 1024)?;
    let baseline = original.used_bytes();
    let release = Arc::new(Notify::new());
    let (service, calls, entered) = service(&original, Some(Arc::clone(&release)));
    let a = crate::request_input_fixture::input(&original, || ())?;
    let b = crate::request_input_fixture::input(&original, || ())?;
    let reads = async {
        let (a, b, ()) = tokio::join!(service.capabilities(a), service.capabilities(b), async {
            entered.notified().await;
            release.notify_one();
        });
        Ok::<_, NGError>((a?, b?))
    };
    let (a, b) = tokio::time::timeout(Duration::from_secs(2), reads).await??;
    assert_eq!(calls.load(Ordering::Acquire), 1);
    let expected = serde_json::to_value(capabilities())?;
    assert_eq!(serde_json::to_value(&*a)?, expected);
    assert_eq!(serde_json::to_value(&*b)?, expected);
    drop(a);
    drop(b);
    let cache_bytes = original.used_bytes();
    assert!(cache_bytes > baseline);
    let input = crate::request_input_fixture::input(&original, || ())?;
    let again = service.capabilities(input).await?;
    assert_eq!(calls.load(Ordering::Acquire), 1);
    drop(again);
    assert_eq!(original.used_bytes(), cache_bytes);
    drop(service);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

/// Reply refusal leaves independently held cache data intact and rejects a foreign domain.
#[tokio::test]
async fn capability_reply_refusal_and_foreign_domain_keep_cache_then_same_domain_recovers(
) -> Result<(), Box<dyn Error>> {
    let original = ByteBudget::try_new(256 * 1024)?;
    let (service, calls, _) = service(&original, None);
    drop(
        service
            .capabilities(crate::request_input_fixture::input(&original, || ())?)
            .await?,
    );
    let input = crate::request_input_fixture::input(&original, || ())?;
    let pressure = original
        .reserve(original.limit() - original.used_bytes())
        .ok_or_else(|| io::Error::from(io::ErrorKind::OutOfMemory))?;
    let used = original.used_bytes();
    assert!(matches!(
        service.capabilities(input.context()).await,
        Err(NGError::NetworkAdmission(NetworkAdmissionError::Capacity(
            _
        )))
    ));
    assert_eq!(original.used_bytes(), used);
    assert!(service
        .capabilities
        .read()
        .await
        .as_ref()
        .is_some_and(CachedCapabilities::is_valid));
    drop(pressure);
    let value = service.capabilities(input).await?;
    assert_eq!(
        serde_json::to_value(&*value)?,
        serde_json::to_value(capabilities())?
    );
    let foreign = ByteBudget::try_new(256 * 1024)?;
    let rejected = crate::request_input_fixture::input(&foreign, || ())?;
    assert!(matches!(
        service.capabilities(rejected).await,
        Err(NGError::NetworkAdmission(
            NetworkAdmissionError::Unavailable(_)
        ))
    ));
    assert_eq!(calls.load(Ordering::Acquire), 1);
    Ok(())
}

/// A refused cache replacement preserves the expired value and does not cache failure as success.
#[tokio::test]
async fn expired_cache_replacement_refusal_keeps_old_data_and_retry_really_refreshes(
) -> Result<(), Box<dyn Error>> {
    let original = ByteBudget::try_new(256 * 1024)?;
    let (service, calls, _) = service(&original, None);
    drop(
        service
            .capabilities(crate::request_input_fixture::input(&original, || ())?)
            .await?,
    );
    let old = serde_json::to_value(
        &*service
            .capabilities
            .read()
            .await
            .as_ref()
            .ok_or("missing cache")?
            .data,
    )?;
    service
        .capabilities
        .write()
        .await
        .as_mut()
        .ok_or("missing cache")?
        .fetched_at = Instant::now() - Duration::from_secs(61);
    let cache_bytes = original.used_bytes();
    let sample = NetworkFields::cache_capabilities(&capabilities(), &original)?;
    let body_bytes = original.used_bytes() - cache_bytes;
    drop(sample);
    let failed_input = crate::request_input_fixture::input(&original, || ())?;
    let pressure = original
        .reserve(original.limit() - original.used_bytes() - body_bytes)
        .ok_or_else(|| io::Error::from(io::ErrorKind::OutOfMemory))?;
    assert!(matches!(
        service.capabilities(failed_input).await,
        Err(NGError::NetworkAdmission(NetworkAdmissionError::Capacity(
            _
        )))
    ));
    {
        let guard = service.capabilities.read().await;
        let cached = guard.as_ref().ok_or("missing preserved cache")?;
        assert!(!cached.is_valid());
        assert_eq!(serde_json::to_value(&*cached.data)?, old);
    }
    drop(pressure);
    assert_eq!(original.used_bytes(), cache_bytes);
    drop(
        service
            .capabilities(crate::request_input_fixture::input(&original, || ())?)
            .await?,
    );
    assert_eq!(calls.load(Ordering::Acquire), 3);
    assert!(service
        .capabilities
        .read()
        .await
        .as_ref()
        .is_some_and(CachedCapabilities::is_valid));
    Ok(())
}

/// A revoked actual caller witness fences publication after a delayed detector returns.
#[tokio::test]
async fn revoked_capability_witness_does_not_publish_a_late_cache_value(
) -> Result<(), Box<dyn Error>> {
    let original = ByteBudget::try_new(256 * 1024)?;
    let baseline = original.used_bytes();
    let release = Arc::new(Notify::new());
    let (service, calls, entered) = service(&original, Some(Arc::clone(&release)));
    let revoked = Arc::new(AtomicBool::new(false));
    let input = revocable_input(&original, Arc::clone(&revoked))?;
    let (result, ()) = tokio::join!(service.capabilities(input), async {
        entered.notified().await;
        revoked.store(true, Ordering::Release);
        release.notify_one();
    });
    assert!(matches!(
        result,
        Err(NGError::NetworkAdmission(
            NetworkAdmissionError::Unavailable(_)
        ))
    ));
    assert_eq!(calls.load(Ordering::Acquire), 1);
    assert!(service.capabilities.read().await.is_none());
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

/// A test data origin exposes a real revocation boundary without creating a replacement budget.
#[derive(Debug)]
struct RevocableOrigin {
    /// The actual receiving process domain.
    original: ByteBudget,
    /// A controlled witness is revoked only after detector data exists.
    revoked: Arc<AtomicBool>,
    /// Original entry of this fixture operation.
    entered_at: Instant,
}
impl RequestOrigin for RevocableOrigin {
    fn allocation_budget(&self) -> &ByteBudget {
        &self.original
    }
    fn received_at(&self) -> Instant {
        self.entered_at
    }
    fn deadline(&self) -> Option<Instant> {
        None
    }
    fn check(&self) -> io::Result<()> {
        if self.revoked.load(Ordering::Acquire) {
            Err(io::ErrorKind::ConnectionAborted.into())
        } else {
            Ok(())
        }
    }
    fn output_owner(&self) -> io::Result<Output> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// Bind a controlled revocation witness to the same physical data admission domain.
fn revocable_input(
    original: &ByteBudget,
    revoked: Arc<AtomicBool>,
) -> io::Result<RequestInput<()>> {
    let origin = Shared::try_new(original, || RevocableOrigin {
        original: original.clone(),
        revoked,
        entered_at: Instant::now(),
    })?;
    let origin = Shared::map(origin, |origin| origin as &dyn RequestOrigin);
    RequestInput::new(origin, || Ok(((), ByteLease::new(original.clone()))))
}
