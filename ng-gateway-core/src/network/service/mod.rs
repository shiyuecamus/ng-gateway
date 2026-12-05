//! High-level network service façade.
//!
//! The installed network port is consumed by the HTTP transport.
//! It delegates to the platform-specific [`PlatformNetworkManager`] and manages
//! caching, capability state, and startup AP initialization.

use super::{
    platform::{self, PlatformNetworkManager},
    receiving::NetworkFields,
};
use async_trait::async_trait;
use ng_gateway_domain::{
    domain::network::{
        ApStatus, ConfigureApRequest, ConfigureInterfaceRequest, ForgetWifiRequest, InterfaceKind,
        LinkState, NetworkCapabilities, NetworkInterfaceDetail, NetworkInterfaceSummary,
        SavedWifiConnection, WifiConnectPreflight, WifiConnectRequest, WifiDisconnectRequest,
        WifiScanResult, WifiScanStatus, WifiStaStatus, WiredStatus,
    },
    error::{NGError, NGResult},
    lifecycle::StartupContext,
    ports::network::NetworkManagement,
    settings::{
        NetworkBusSettings, NetworkProbeSettings, NetworkServiceSettings, NetworkStatusSettings,
    },
    web::input::RequestInput,
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::{BackingOwner, Shared},
};
use std::{io::ErrorKind as StdErrorKind, time::Instant};
use tokio::sync::{Mutex, RwLock};
use tracing::{info, instrument};

#[cfg(test)]
#[path = "../../../tests/unit/network/service.rs"]
mod tests;

/// How long cached capabilities remain valid before requiring a refresh.
const CAPABILITIES_TTL_SECS: u64 = 60;

/// Cached capabilities with timestamp for TTL-based invalidation.
struct CachedCapabilities {
    /// Independent cache storage never retains an HTTP origin or response receipt.
    data: BackingOwner<NetworkCapabilities, ByteLease>,
    /// Successful publication starts the original sixty-second TTL.
    fetched_at: Instant,
}

impl CachedCapabilities {
    fn is_valid(&self) -> bool {
        self.fetched_at.elapsed().as_secs() < CAPABILITIES_TTL_SECS
    }
}

/// High-level network management service.
///
/// Owns the native manager and the retained capability cache.
pub(crate) struct NetworkService {
    /// The process domain used by the real platform service and its read receivers.
    original: ByteBudget,
    /// Platform-specific network manager.
    manager: Box<dyn PlatformNetworkManager>,
    /// Cached platform capabilities with TTL (refreshed on startup, on demand, or after expiry).
    capabilities: RwLock<Option<CachedCapabilities>>,
    /// One bounded service refresh coalesces concurrent misses; native work remains in its caller.
    refresh: Mutex<()>,
}

impl NetworkService {
    /// Create and initialize the network service.
    #[instrument(
        name = "network-service-init",
        skip(original, startup, probe, status, services, bus)
    )]
    pub(crate) async fn new(
        original: ByteBudget,
        startup: &StartupContext,
        probe: &NetworkProbeSettings,
        status: NetworkStatusSettings,
        services: &NetworkServiceSettings,
        bus: NetworkBusSettings,
    ) -> NGResult<Self> {
        startup.check()?;
        info!("Initializing network service...");

        let manager = platform::create_platform_manager(
            original.clone(),
            startup,
            probe,
            status,
            services,
            bus,
        )
        .await?;
        startup.check()?;

        let service = Self {
            original,
            manager,
            capabilities: RwLock::new(None),
            refresh: Mutex::new(()),
        };

        info!("Network service initialized");
        Ok(service)
    }

    /// Refuse foreign data scopes before a platform can start work or copy a result.
    fn check_receiving<T>(&self, receiving: &RequestInput<T>) -> NGResult<()> {
        receiving.check().map_err(NGError::network_admission)?;
        if !self
            .original
            .is_same_domain(receiving.origin().allocation_budget())
        {
            return Err(NGError::network_admission(
                StdErrorKind::InvalidInput.into(),
            ));
        }
        Ok(())
    }

    fn retain_wifi_input<T: Send + Sync + 'static>(
        request: RequestInput<T>,
    ) -> NGResult<Shared<RequestInput<T>>> {
        let original = request.origin().allocation_budget().clone();
        Shared::try_new(&original, move || request).map_err(NGError::network_admission)
    }

    /// Borrow a still-valid cache while admitting every field of an independent response copy.
    async fn cached_capabilities(
        &self,
        receiving: &RequestInput<()>,
    ) -> NGResult<Option<RequestInput<NetworkCapabilities>>> {
        let guard = self.capabilities.read().await;
        guard
            .as_ref()
            .filter(|cached| cached.is_valid())
            .map(|cached| {
                NetworkFields::receive_capabilities(receiving, &cached.data)
                    .map_err(NGError::network_admission)
            })
            .transpose()
    }
}

#[async_trait]
impl NetworkManagement for NetworkService {
    // ─── Interface Discovery ───

    /// Preserve the caller's first stop deadline through actual native transport retirement.
    async fn retire(&self, deadline: Instant) -> NGResult<()> {
        self.manager.retire(deadline).await
    }

    /// List interfaces while retaining their original request and actual data receiver.
    async fn list_interfaces(
        &self,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<Vec<NetworkInterfaceSummary>>> {
        self.check_receiving(&receiving)?;
        self.manager.list_interfaces(receiving).await
    }

    /// Get detailed info for a specific interface.
    async fn get_interface(
        &self,
        name: &str,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<NetworkInterfaceDetail>> {
        self.check_receiving(&receiving)?;
        self.manager.get_interface(name, receiving).await
    }

    // ─── Capabilities ───

    /// Copy a fresh snapshot into the actual receiver; coalesce concurrent expired readers.
    async fn capabilities(
        &self,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<NetworkCapabilities>> {
        self.check_receiving(&receiving)?;
        if let Some(value) = self.cached_capabilities(&receiving).await? {
            return Ok(value);
        }
        let _refresh = self.refresh.lock().await;
        self.check_receiving(&receiving)?;
        if let Some(value) = self.cached_capabilities(&receiving).await? {
            return Ok(value);
        }
        let context = receiving.context();
        let detected = self.manager.detect_capabilities(receiving).await?;
        self.check_receiving(&context)?;
        if !Shared::ptr_eq(detected.origin(), context.origin()) {
            return Err(NGError::network_admission(
                StdErrorKind::InvalidInput.into(),
            ));
        }
        let data = NetworkFields::cache_capabilities(&detected, &self.original)
            .map_err(NGError::network_admission)?;
        let mut guard = self.capabilities.write().await;
        self.check_receiving(&context)?;
        *guard = Some(CachedCapabilities {
            data,
            fetched_at: Instant::now(),
        });
        // The cold reader keeps the actual detector backing; no extra response clone is needed.
        Ok(detected)
    }

    // ─── Aggregated Status ───

    /// Get the best wired interface with enriched status (gateway, DNS filled in).
    ///
    /// Selection priority: connected (up) ethernet > first ethernet > none.
    /// This is the single source of truth for the "Wired Network" tab —
    /// the frontend does not need to do interface selection.
    async fn wired_status(
        &self,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<WiredStatus>> {
        self.check_receiving(&receiving)?;
        let all = self.manager.list_interfaces(receiving).await?;
        let best = all
            .iter()
            .find(|i| i.kind == InterfaceKind::Ethernet && i.link_state == LinkState::Up)
            .or_else(|| all.iter().find(|i| i.kind == InterfaceKind::Ethernet))
            .map(|value| NetworkFields::receive_interface(&all.context(), value))
            .transpose()
            .map_err(NGError::network_admission)?
            .map(|value| value.into_parts().value);
        Ok(all.map(|mut ethernet| {
            ethernet.retain(|item| item.kind == InterfaceKind::Ethernet);
            WiredStatus {
                available: !ethernet.is_empty(),
                interface: best,
                all_interfaces: ethernet,
            }
        }))
    }

    // ─── Interface Configuration ───

    /// Configure IP settings for an interface.
    async fn configure_interface(
        &self,
        name: &str,
        config: &RequestInput<ConfigureInterfaceRequest>,
    ) -> NGResult<()> {
        let context = config.context();
        self.manager
            .configure_interface(name, &config.ip_config, &context)
            .await
    }

    // ─── Wi-Fi ───

    /// Scan for Wi-Fi access points with diagnostic status.
    async fn scan_wifi_result(
        &self,
        interface_name: Option<&str>,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<WifiScanResult>> {
        self.check_receiving(&receiving)?;
        match self
            .manager
            .scan_wifi(interface_name, receiving.context())
            .await
        {
            Ok(access_points) => Ok(access_points.map(|access_points| WifiScanResult {
                access_points,
                status: WifiScanStatus::Ready,
                message: None,
            })),
            Err(error @ (NGError::NetworkAdmission(_) | NGError::DataAdmission)) => Err(error),
            Err(error) => {
                receiving.check().map_err(NGError::network_admission)?;
                let message = receiving
                    .storage_credit()
                    .format(format_args!("{error}"))
                    .map_err(NGError::network_admission)?;
                Ok(receiving.map(|()| WifiScanResult {
                    access_points: Vec::new(),
                    status: infer_wifi_scan_status(&message),
                    message: Some(message),
                }))
            }
        }
    }

    /// Pre-flight check for Wi-Fi connect — returns side-effect info for the frontend.
    async fn wifi_connect_preflight(
        &self,
        request: &RequestInput<WifiConnectRequest>,
    ) -> NGResult<RequestInput<WifiConnectPreflight>> {
        self.manager.wifi_connect_preflight(request).await
    }

    /// Connect to a Wi-Fi network with its original admitted data owner.
    ///
    /// If AP is running in exclusive mode, this will orchestrate the full
    /// stop-AP → connect-STA → (optionally restore-AP) sequence.
    async fn connect_wifi(
        &self,
        request: RequestInput<WifiConnectRequest>,
    ) -> NGResult<RequestInput<WifiStaStatus>> {
        let request = Self::retain_wifi_input(request)?;
        self.check_receiving(&request)?;
        self.manager.connect_wifi(request).await
    }

    /// Disconnect Wi-Fi STA.
    ///
    /// Optionally disables autoconnect on the profile and evaluates AP restore.
    async fn disconnect_wifi(&self, request: RequestInput<WifiDisconnectRequest>) -> NGResult<()> {
        let request = Self::retain_wifi_input(request)?;
        self.manager.disconnect_wifi(request).await
    }

    /// Get Wi-Fi STA connection status.
    async fn wifi_sta_status(
        &self,
        interface_name: Option<&str>,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<WifiStaStatus>> {
        self.check_receiving(&receiving)?;
        self.manager
            .wifi_sta_status(interface_name, receiving)
            .await
    }

    /// List all saved Wi-Fi connection profiles.
    async fn list_saved_wifi_connections(
        &self,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<Vec<SavedWifiConnection>>> {
        self.check_receiving(&receiving)?;
        self.manager.list_saved_wifi_connections(receiving).await
    }

    /// Forget (delete) a saved Wi-Fi connection profile.
    async fn forget_wifi(&self, request: RequestInput<ForgetWifiRequest>) -> NGResult<()> {
        let request = Self::retain_wifi_input(request)?;
        self.manager.forget_wifi(request).await
    }

    // ─── AP Hotspot ───

    /// Get AP hotspot status.
    async fn ap_status(&self, context: &RequestInput<()>) -> NGResult<ApStatus> {
        self.check_receiving(context)?;
        self.manager.ap_status(context).await
    }

    /// Start the AP hotspot.
    async fn start_ap(&self, context: RequestInput<()>) -> NGResult<ApStatus> {
        self.manager.start_ap(context).await
    }

    /// Stop the AP hotspot.
    async fn stop_ap(&self, context: RequestInput<()>) -> NGResult<ApStatus> {
        self.manager.stop_ap(context).await
    }

    /// Configure AP hotspot.
    async fn configure_ap(&self, config: RequestInput<ConfigureApRequest>) -> NGResult<ApStatus> {
        self.manager.configure_ap(config).await
    }
}

fn infer_wifi_scan_status(message: &str) -> WifiScanStatus {
    // Platform status tokens are ASCII. Keep the original diagnostic bytes for the response.
    let contains = |token: &str| {
        message
            .as_bytes()
            .windows(token.len())
            .any(|part| part.eq_ignore_ascii_case(token.as_bytes()))
    };

    if contains("location services")
        || contains("location permission")
        || contains("permission")
        || contains("access denied")
    {
        return WifiScanStatus::PermissionRequired;
    }

    if contains("current process context") || contains("unsupported context") {
        return WifiScanStatus::UnsupportedContext;
    }

    if contains("platform restriction")
        || contains("platform restricted")
        || contains("recent macos restrictions")
        || contains("system policy")
    {
        return WifiScanStatus::PlatformRestricted;
    }

    WifiScanStatus::Failed
}
