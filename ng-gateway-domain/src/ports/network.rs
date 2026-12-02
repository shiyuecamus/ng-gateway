//! Installed native network management and its original activation inputs.

use crate::{
    domain::network::{
        ApStatus, ConfigureApRequest, ConfigureInterfaceRequest, ForgetWifiRequest,
        NetworkCapabilities, NetworkInterfaceDetail, NetworkInterfaceSummary, SavedWifiConnection,
        WifiConnectPreflight, WifiConnectRequest, WifiDisconnectRequest, WifiScanResult,
        WifiStaStatus, WiredStatus,
    },
    error::NGResult,
    lifecycle::StartupContext,
    settings::{
        NetworkBusSettings, NetworkProbeSettings, NetworkServiceSettings, NetworkStatusSettings,
    },
    web::input::RequestInput,
};
use async_trait::async_trait;
use std::{sync::Arc, time::Instant};

/// Exact inputs lent to the selected native initializer by the original startup worker.
pub struct NetworkStart<'a> {
    /// The original deadline and cancellation witness.
    pub startup: &'a StartupContext,
    /// Interface discovery admission settings.
    pub probe: &'a NetworkProbeSettings,
    /// Status read capacities.
    pub status: NetworkStatusSettings,
    /// Native service lifetime and transport limits.
    pub services: &'a NetworkServiceSettings,
    /// Platform bus limits.
    pub bus: NetworkBusSettings,
}

/// The installed process owner prepares the network service on its runtime and budget.
pub trait NetworkStarter: Send + Sync {
    /// Start the installed native manager from its original startup witness.
    fn start_network(&self, input: NetworkStart<'_>) -> NGResult<Arc<dyn NetworkManagement>>;
}

/// Network operations on one installed platform owner.
#[async_trait]
pub trait NetworkManagement: Send + Sync {
    /// Retire native transport under the original shutdown deadline.
    async fn retire(&self, deadline: Instant) -> NGResult<()>;

    /// Enumerate interfaces into the original receiver.
    async fn list_interfaces(
        &self,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<Vec<NetworkInterfaceSummary>>>;

    /// Read one interface from the native manager.
    async fn get_interface(
        &self,
        name: &str,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<NetworkInterfaceDetail>>;

    /// Read the original installed platform capabilities.
    async fn capabilities(
        &self,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<NetworkCapabilities>>;

    /// Report the selected wired interface and available alternatives.
    async fn wired_status(
        &self,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<WiredStatus>>;

    /// Apply an admitted IP configuration to its selected interface.
    async fn configure_interface(
        &self,
        name: &str,
        config: &RequestInput<ConfigureInterfaceRequest>,
    ) -> NGResult<()>;

    /// Return scan results and platform diagnostics under the original request's data owner.
    async fn scan_wifi_result(
        &self,
        interface_name: Option<&str>,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<WifiScanResult>>;

    /// Preflight the exact connection without applying its effects.
    async fn wifi_connect_preflight(
        &self,
        request: &RequestInput<WifiConnectRequest>,
    ) -> NGResult<RequestInput<WifiConnectPreflight>>;

    /// Start a Wi-Fi connection with the original admitted request.
    async fn connect_wifi(
        &self,
        request: RequestInput<WifiConnectRequest>,
    ) -> NGResult<RequestInput<WifiStaStatus>>;

    /// Remove the active Wi-Fi connection under its original request owner.
    async fn disconnect_wifi(&self, request: RequestInput<WifiDisconnectRequest>) -> NGResult<()>;

    /// Read Wi-Fi station status into the selected receiver.
    async fn wifi_sta_status(
        &self,
        interface_name: Option<&str>,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<WifiStaStatus>>;

    /// Enumerate stored Wi-Fi connection profiles.
    async fn list_saved_wifi_connections(
        &self,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<Vec<SavedWifiConnection>>>;

    /// Retire a saved Wi-Fi profile using the admitted request.
    async fn forget_wifi(&self, request: RequestInput<ForgetWifiRequest>) -> NGResult<()>;

    /// Read the current access point state.
    async fn ap_status(&self, context: &RequestInput<()>) -> NGResult<ApStatus>;

    /// Start the access point under the original request owner.
    async fn start_ap(&self, context: RequestInput<()>) -> NGResult<ApStatus>;

    /// Stop the access point under the original request owner.
    async fn stop_ap(&self, context: RequestInput<()>) -> NGResult<ApStatus>;

    /// Apply admitted access point configuration.
    async fn configure_ap(&self, config: RequestInput<ConfigureApRequest>) -> NGResult<ApStatus>;
}
