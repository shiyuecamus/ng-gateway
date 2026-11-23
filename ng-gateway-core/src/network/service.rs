//! High-level network service façade.
//!
//! [`NetworkService`] is the entry point consumed by REST API handlers.
//! It delegates to the platform-specific [`PlatformNetworkManager`] and manages
//! caching, capability state, and startup AP initialization.

use crate::network::platform::{self, PlatformNetworkManager};
use ng_gateway_error::NGResult;
use ng_gateway_models::domain::network::{
    ApStatus, ConfigureApRequest, ConfigureInterfaceRequest, ForgetWifiRequest, InterfaceKind,
    LinkState, NetworkCapabilities, NetworkInterfaceDetail, NetworkInterfaceSummary,
    SavedWifiConnection, WifiAccessPoint, WifiConnectPreflight, WifiConnectRequest,
    WifiDisconnectRequest, WifiScanResult, WifiScanStatus, WifiStaStatus, WiredStatus,
};
use ng_gateway_models::web::input::RequestInput;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::{BackingOwner, Shared},
};
use std::time::Instant;
use tokio::sync::{Mutex, RwLock};
use tracing::{info, instrument};

#[cfg(test)]
#[path = "../../tests/unit/network/service/mod.rs"]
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
/// Shared as `Arc<NetworkService>` by the Web owner; cache storage belongs to this facade.
pub struct NetworkService {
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
    pub async fn new(
        original: ByteBudget,
        startup: &ng_gateway_models::lifecycle::StartupContext,
        probe: &ng_gateway_models::settings::NetworkProbeSettings,
        status: ng_gateway_models::settings::NetworkStatusSettings,
        services: &ng_gateway_models::settings::NetworkServiceSettings,
        bus: ng_gateway_models::settings::NetworkBusSettings,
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

    // ─── Interface Discovery ───

    /// Preserve the caller's first stop deadline through actual native transport retirement.
    pub async fn retire(&self, deadline: Instant) -> NGResult<()> {
        self.manager.retire(deadline).await
    }

    /// Refuse foreign data scopes before a platform can start work or copy a result.
    fn check_receiving<T>(&self, receiving: &RequestInput<T>) -> NGResult<()> {
        receiving.check().map_err(platform::input_failure)?;
        if !self
            .original
            .is_same_domain(receiving.origin().allocation_budget())
        {
            return Err(platform::input_failure(
                std::io::ErrorKind::InvalidInput.into(),
            ));
        }
        Ok(())
    }

    /// List interfaces while retaining their original request and actual data receiver.
    pub async fn list_interfaces(
        &self,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<Vec<NetworkInterfaceSummary>>> {
        self.check_receiving(&receiving)?;
        self.manager.list_interfaces(receiving).await
    }

    /// Get detailed info for a specific interface.
    pub async fn get_interface(
        &self,
        name: &str,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<NetworkInterfaceDetail>> {
        self.check_receiving(&receiving)?;
        self.manager.get_interface(name, receiving).await
    }

    // ─── Capabilities ───

    /// Copy a fresh snapshot into the actual receiver; coalesce concurrent expired readers.
    pub async fn capabilities(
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
            return Err(platform::input_failure(
                std::io::ErrorKind::InvalidInput.into(),
            ));
        }
        let data = detected
            .copy_for_cache(&self.original)
            .map_err(platform::input_failure)?;
        let mut guard = self.capabilities.write().await;
        self.check_receiving(&context)?;
        *guard = Some(CachedCapabilities {
            data,
            fetched_at: Instant::now(),
        });
        // The cold reader keeps the actual detector backing; no extra response clone is needed.
        Ok(detected)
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
                NetworkCapabilities::receive(receiving, &cached.data)
                    .map_err(platform::input_failure)
            })
            .transpose()
    }

    // ─── Aggregated Status ───

    /// Get the best wired interface with enriched status (gateway, DNS filled in).
    ///
    /// Selection priority: connected (up) ethernet > first ethernet > none.
    /// This is the single source of truth for the "Wired Network" tab —
    /// the frontend does not need to do interface selection.
    pub async fn wired_status(
        &self,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<WiredStatus>> {
        self.check_receiving(&receiving)?;
        let all = self.manager.list_interfaces(receiving).await?;
        let best = all
            .iter()
            .find(|i| i.kind == InterfaceKind::Ethernet && i.link_state == LinkState::Up)
            .or_else(|| all.iter().find(|i| i.kind == InterfaceKind::Ethernet))
            .map(|value| NetworkInterfaceSummary::receive(&all.context(), value))
            .transpose()
            .map_err(platform::input_failure)?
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
    #[inline]
    pub async fn configure_interface(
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

    /// Scan for Wi-Fi access points.
    #[inline]
    pub async fn scan_wifi(&self, interface_name: Option<&str>) -> NGResult<Vec<WifiAccessPoint>> {
        self.manager.scan_wifi(interface_name).await
    }

    /// Scan for Wi-Fi access points with diagnostic status.
    pub async fn scan_wifi_result(&self, interface_name: Option<&str>) -> WifiScanResult {
        match self.manager.scan_wifi(interface_name).await {
            Ok(access_points) => classify_wifi_scan_result(access_points),
            Err(error) => {
                let message = error.to_string();
                WifiScanResult {
                    access_points: Vec::new(),
                    status: infer_wifi_scan_status(&message),
                    message: Some(message),
                }
            }
        }
    }

    /// Pre-flight check for Wi-Fi connect — returns side-effect info for the frontend.
    #[inline]
    pub async fn wifi_connect_preflight(
        &self,
        request: &RequestInput<WifiConnectRequest>,
    ) -> NGResult<RequestInput<WifiConnectPreflight>> {
        self.manager.wifi_connect_preflight(request).await
    }

    /// Connect to a Wi-Fi network with its original admitted data owner.
    ///
    /// If AP is running in exclusive mode, this will orchestrate the full
    /// stop-AP → connect-STA → (optionally restore-AP) sequence.
    pub async fn connect_wifi(
        &self,
        request: Shared<RequestInput<WifiConnectRequest>>,
    ) -> NGResult<RequestInput<WifiStaStatus>> {
        self.check_receiving(&request)?;
        self.manager.connect_wifi(request).await
    }

    /// Disconnect Wi-Fi STA.
    ///
    /// Optionally disables autoconnect on the profile and evaluates AP restore.
    #[inline]
    pub async fn disconnect_wifi(
        &self,
        request: Shared<RequestInput<WifiDisconnectRequest>>,
    ) -> NGResult<()> {
        self.manager.disconnect_wifi(request).await
    }

    /// Get Wi-Fi STA connection status.
    pub async fn wifi_sta_status(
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
    pub async fn list_saved_wifi_connections(
        &self,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<Vec<SavedWifiConnection>>> {
        self.check_receiving(&receiving)?;
        self.manager.list_saved_wifi_connections(receiving).await
    }

    /// Forget (delete) a saved Wi-Fi connection profile.
    #[inline]
    pub async fn forget_wifi(
        &self,
        request: Shared<RequestInput<ForgetWifiRequest>>,
    ) -> NGResult<()> {
        self.manager.forget_wifi(request).await
    }

    // ─── AP Hotspot ───

    /// Get AP hotspot status.
    #[inline]
    pub async fn ap_status(&self, context: &RequestInput<()>) -> NGResult<ApStatus> {
        self.check_receiving(context)?;
        self.manager.ap_status(context).await
    }

    /// Start the AP hotspot.
    #[inline]
    pub async fn start_ap(&self, context: RequestInput<()>) -> NGResult<ApStatus> {
        self.manager.start_ap(context).await
    }

    /// Stop the AP hotspot.
    #[inline]
    pub async fn stop_ap(&self, context: RequestInput<()>) -> NGResult<ApStatus> {
        self.manager.stop_ap(context).await
    }

    /// Configure AP hotspot.
    #[inline]
    pub async fn configure_ap(
        &self,
        config: RequestInput<ConfigureApRequest>,
    ) -> NGResult<ApStatus> {
        self.manager.configure_ap(config).await
    }
}

fn classify_wifi_scan_result(access_points: Vec<WifiAccessPoint>) -> WifiScanResult {
    WifiScanResult {
        access_points,
        status: WifiScanStatus::Ready,
        message: None,
    }
}

fn infer_wifi_scan_status(message: &str) -> WifiScanStatus {
    let lower = message.to_lowercase();

    if lower.contains("location services")
        || lower.contains("location permission")
        || lower.contains("permission")
        || lower.contains("access denied")
    {
        return WifiScanStatus::PermissionRequired;
    }

    if lower.contains("current process context") || lower.contains("unsupported context") {
        return WifiScanStatus::UnsupportedContext;
    }

    if lower.contains("platform restriction")
        || lower.contains("platform restricted")
        || lower.contains("recent macos restrictions")
        || lower.contains("system policy")
    {
        return WifiScanStatus::PlatformRestricted;
    }

    WifiScanStatus::Failed
}
