//! macOS network platform implementation.
//!
//! Primary API sources:
//! - **CoreWLAN** (`objc2-core-wlan`): Wi-Fi STA status, connect, disconnect,
//!   scan, saved network profiles, power management.
//! - **SystemConfiguration** (`system-configuration` + `core-foundation`):
//!   BSD-interface → network-service mapping, IPv4/IPv6/DNS/Gateway reading,
//!   link-state monitoring.
//! - **Darwin routing sysctl**: Complete interface/address snapshots copied into
//!   an admitted caller buffer before checked, allocation-free decoding.
//!
//! CLI tools (`networksetup`, `ifconfig`) provide bounded service-order/link/MTU
//! read fallbacks and IP configuration writes (DHCP/Static/DNS), because
//! SystemConfiguration's `SCNetworkConfigurationOverride` API requires
//! entitlements that a non-bundled binary typically does not have.

use env::consts;
mod data;
mod snapshot;

#[cfg(test)]
#[path = "../../../../tests/unit/network/platform/macos/service_map.rs"]
mod service_map_tests;

use self::{
    data::InterfaceRows,
    snapshot::{InterfaceSnapshot, Record},
};
use super::settings_data::SavedConnections;
use crate::network::{
    platform::{
        self, command_batch, interface_commands::InterfaceCommands, settings_data,
        PlatformNetworkManager,
    },
    receiving::NetworkFields,
};
use async_trait::async_trait;
use ng_gateway_domain::{
    domain::network::{
        ApMode, ApStatus, ConfigureApRequest, ForgetWifiRequest, InterfaceKind, IpConfig, IpMethod,
        LinkState, NetworkCapabilities, NetworkInterfaceDetail, NetworkInterfaceSummary,
        PlatformSupport, SavedWifiConnection, StaApCapability, WifiAccessPoint, WifiBand,
        WifiConnectPreflight, WifiConnectRequest, WifiDisconnectRequest, WifiMode, WifiSecurity,
        WifiStaStatus, WirelessInterfaceCapability,
    },
    error::{network::NetworkError, NGError, NGResult},
    web::input::RequestInput,
};
use ng_gateway_runtime::{
    admission::ByteLease,
    allocation::{BackingOwner, Buffer, Shared},
};
use objc2::rc::Retained;
use objc2_core_wlan::{
    CWChannelBand, CWConfiguration, CWNetwork, CWNetworkProfile, CWSecurity, CWWiFiClient,
};
use objc2_foundation::{NSArray, NSData, NSOrderedSet, NSSet, NSString};
use std::{
    alloc::Layout,
    cmp::Reverse,
    collections::{BTreeMap, HashSet},
    env,
    fmt::Arguments,
    io::{Error as IoError, ErrorKind as StdErrorKind},
    mem,
    net::IpAddr,
    ptr,
    time::{Duration, Instant},
};
use system_configuration::{
    core_foundation::{
        array::CFArray,
        base::{CFRange, CFType, TCFType},
        dictionary::CFDictionary,
        string::{kCFStringEncodingUTF8, CFString, CFStringGetBytes},
    },
    dynamic_store::SCDynamicStoreBuilder,
    network_configuration::SCNetworkService,
    preferences::SCPreferences,
    sys::network_configuration::{SCNetworkServiceGetEnabled, SCNetworkServiceGetName},
};
use tokio::{runtime::Handle, time};
use tracing::info;

/// macOS network manager backed by CoreWLAN + SystemConfiguration.
///
/// All Wi-Fi control-plane operations go through CoreWLAN natively.
/// Interface/IP discovery uses SystemConfiguration and a bounded Darwin snapshot.
/// IP configuration writes still delegate to `networksetup` CLI as a pragmatic
/// fallback (the SC write APIs require root + entitlements on modern macOS).
pub struct MacosNetworkManager;

impl Default for MacosNetworkManager {
    fn default() -> Self {
        Self
    }
}

impl MacosNetworkManager {
    /// Submit one native read through the existing host registry and original data scope.
    async fn native_read<T, F>(
        &self,
        receiving: RequestInput<()>,
        make: F,
    ) -> NGResult<RequestInput<T>>
    where
        T: Send + 'static,
        F: FnOnce(&RequestInput<()>, &Handle) -> NGResult<T> + Send + 'static,
    {
        let original = receiving.origin().allocation_budget().clone();
        let request =
            Shared::try_new(&original, move || receiving).map_err(NGError::network_admission)?;
        platform::native_input(request, move |request| {
            // PreparedBlockingTask enters the actual owning runtime before invoking this callback.
            let runtime = Handle::try_current().map_err(|_| NGError::ServiceUnavailable)?;
            make(request, &runtime)
        })
        .await
    }

    /// Resolve the native map first, then use the bounded, reaped CLI fallback if needed.
    async fn resolve_service_name(
        &self,
        name: &str,
        receiving: &RequestInput<()>,
    ) -> NGResult<String> {
        let name = received_text(receiving, name)?;
        let native_name = received_text(receiving, &name)?;
        let native = self
            .native_read(receiving.context(), move |receiving, _| {
                Ok(build_service_map_native(receiving)?
                    .remove(&native_name)
                    .map(|info| info.service_name))
            })
            .await?;
        if let Some(name) = native.into_parts().value {
            return Ok(name);
        }
        networksetup_service_map(receiving)
            .await?
            .remove(&name)
            .map(|info| info.service_name)
            .ok_or_else(|| {
                NetworkError::InterfaceNotFound(format!(
                    "No macOS network service found for interface '{name}'"
                ))
                .into()
            })
    }
    /// Read the complete interface snapshot only inside the existing host native owner.
    async fn read_interfaces(
        &self,
        receiving: &RequestInput<()>,
    ) -> NGResult<Vec<NetworkInterfaceSummary>> {
        let snapshot =
            InterfaceSnapshot::read(receiving.origin().allocation_budget(), || receiving.check())
                .map_err(NGError::network_admission)?;
        let count = snapshot
            .records()
            .try_fold(0usize, |count, record| {
                let record = record?;
                if matches!(record, Record::Interface(_)) {
                    count
                        .checked_add(1)
                        .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))
                } else {
                    Ok(count)
                }
            })
            .map_err(NGError::network_admission)?;
        let mut service_map = build_service_map_native(receiving)?;
        // Native services retain precedence over the original CLI fallback.
        for (bsd, info) in networksetup_service_map(receiving).await? {
            service_map.entry(bsd).or_insert(info);
        }
        let mut sc_ip_map = read_sc_ip_state(receiving)?;
        let wifi_names = received_wifi_names(receiving)?;
        let mut merged = InterfaceRows::new(receiving, count)?;
        for record in snapshot.records() {
            match record.map_err(NGError::network_admission)? {
                Record::Interface(interface) => {
                    merged.push_interface(interface, &service_map, &wifi_names)?
                }
                Record::Address(address) => merged.push_address(address)?,
            }
        }
        let mut interfaces = merged.finish()?;
        // Enrich with SystemConfiguration dynamic store data (gateway, DNS, method).
        for summary in &mut interfaces {
            let iface_name = &summary.name;
            if let Some(sc) = sc_ip_map.remove(iface_name.as_str()) {
                if let Some(ref mut v4) = summary.ipv4 {
                    if v4.gateway.is_none() {
                        v4.gateway = sc.gateway;
                    }
                    if v4.dns.is_empty() {
                        v4.dns = sc.dns;
                    }
                    if !sc.search_domains.is_empty() {
                        v4.search_domains = sc.search_domains;
                    }
                    v4.method = sc.method;
                }
            }

            // For Wi-Fi interfaces: enrich with CoreWLAN status (SSID, signal).
            if summary.kind == InterfaceKind::Wifi {
                {
                    let wifi_info = CoreWlanIfaceStatus::read(Some(iface_name), receiving)?;
                    summary.connected_ssid = wifi_info.ssid;
                    summary.signal_dbm = wifi_info.signal_dbm;
                    summary.signal_quality = wifi_info.signal_quality;
                    summary.speed_mbps = wifi_info.speed_mbps;
                }
            }

            // Link state fallback via ifconfig when no IP address is present.
            if summary.link_state == LinkState::Down {
                if let Some(up) = check_interface_up(receiving, iface_name).await? {
                    if up {
                        summary.link_state = LinkState::Up;
                    }
                }
            }
        }

        Ok(interfaces)
    }
    /// Resolve and enrich one interface within the same admitted native operation.
    async fn read_interface(
        &self,
        name: &str,
        receiving: &RequestInput<()>,
    ) -> NGResult<NetworkInterfaceDetail> {
        let interfaces = self.read_interfaces(receiving).await?;
        let summary = match interfaces
            .into_iter()
            .find(|interface| interface.name == name)
        {
            Some(summary) => summary,
            None => {
                return Err(NetworkError::InterfaceNotFound(received_text(receiving, name)?).into())
            }
        };

        let mtu = get_interface_mtu(receiving, name).await?;

        Ok(NetworkInterfaceDetail {
            summary,
            nm_connection_uuid: None,
            mtu,
            driver: None,
            firmware_version: None,
            rx_packets: None,
            tx_packets: None,
            rx_errors: None,
            tx_errors: None,
        })
    }
    /// Enrich CoreWLAN state without nesting another blocking task or losing the receiver.
    async fn read_wifi_status(
        &self,
        interface_name: Option<&str>,
        receiving: &RequestInput<()>,
    ) -> NGResult<WifiStaStatus> {
        let iface_name_owned = interface_name
            .map(|name| received_text(receiving, name))
            .transpose()?;

        // Read CoreWLAN state on a blocking thread.
        let cw_status = CoreWlanIfaceStatus::read(interface_name, receiving)?;

        // Read IP/DNS/Gateway from interface list for the Wi-Fi interface.
        let interfaces =
            optional_native(self.read_interfaces(receiving).await)?.unwrap_or_default();
        let iface_name_ref = cw_status
            .interface_name
            .as_deref()
            .or(iface_name_owned.as_deref());

        let ipv4 = iface_name_ref
            .and_then(|name| {
                interfaces
                    .into_iter()
                    .find(|interface| interface.name == name)
            })
            .and_then(|interface| interface.ipv4)
            .filter(|_| cw_status.connected);
        let (ip_address, gateway, dns) = ipv4.map_or((None, None, Vec::new()), |ipv4| {
            (
                ipv4.addresses.first().map(|value| value.address),
                ipv4.gateway,
                ipv4.dns,
            )
        });

        Ok(WifiStaStatus {
            connected: cw_status.connected,
            interface_name: cw_status.interface_name,
            ssid: cw_status.ssid,
            bssid: cw_status.bssid,
            security: cw_status.security,
            band: cw_status.band,
            channel: cw_status.channel,
            frequency: cw_status.frequency,
            signal_dbm: cw_status.signal_dbm,
            signal_quality: cw_status.signal_quality,
            ip_address,
            gateway,
            dns,
            speed_mbps: cw_status.speed_mbps,
            connected_secs: None,
        })
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// CoreWLAN helpers — run blocking ObjC calls on a dedicated thread.
//
// CoreWLAN methods are synchronous and must not block the Tokio runtime.
// We use `spawn_blocking` consistently to isolate them.
// ═══════════════════════════════════════════════════════════════════════════

// ═══════════════════════════════════════════════════════════════════════════
// PlatformNetworkManager implementation
// ═══════════════════════════════════════════════════════════════════════════

#[async_trait]
impl PlatformNetworkManager for MacosNetworkManager {
    // ─── Discovery ───

    async fn list_interfaces(
        &self,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<Vec<NetworkInterfaceSummary>>> {
        self.native_read(receiving, |receiving, runtime| {
            runtime.block_on(Self.read_interfaces(receiving))
        })
        .await
    }

    async fn get_interface(
        &self,
        name: &str,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<NetworkInterfaceDetail>> {
        let name = received_text(&receiving, name)?;
        self.native_read(receiving, move |receiving, runtime| {
            runtime.block_on(Self.read_interface(&name, receiving))
        })
        .await
    }

    async fn detect_capabilities(
        &self,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<NetworkCapabilities>> {
        self.native_read(receiving, |receiving, _| {
            let names = wifi_interface_names();
            let count = names.as_ref().map_or(0, |names| names.len());
            let original = receiving.origin().allocation_budget();
            let mut wireless =
                Buffer::try_with_capacity(original, count).map_err(NGError::network_admission)?;
            if let Some(names) = names {
                for name in names.iter() {
                    let name = received_ns_text(receiving, &name)?;
                    let mode = received_text(receiving, "managed")?;
                    let mut modes = Buffer::try_with_capacity(original, 1)
                        .map_err(NGError::network_admission)?;
                    modes
                        .try_push_with(|| mode)
                        .map_err(NGError::network_admission)?;
                    let mut bands = Buffer::try_with_capacity(original, 2)
                        .map_err(NGError::network_admission)?;
                    bands
                        .try_push_with(|| WifiBand::Band2_4Ghz)
                        .map_err(NGError::network_admission)?;
                    bands
                        .try_push_with(|| WifiBand::Band5Ghz)
                        .map_err(NGError::network_admission)?;
                    let supported_modes = modes
                        .transfer(receiving.storage_credit())
                        .map_err(NGError::network_admission)?;
                    let supported_bands = bands
                        .transfer(receiving.storage_credit())
                        .map_err(NGError::network_admission)?;
                    wireless
                        .try_push_with(|| WirelessInterfaceCapability {
                            name,
                            phy: String::new(),
                            supported_modes,
                            supports_sta_ap_concurrent: false,
                            supported_bands,
                            current_mode: Some(WifiMode::Station),
                        })
                        .map_err(NGError::network_admission)?;
                }
            }
            let has_wifi = !wireless.is_empty();
            Ok(NetworkCapabilities {
                platform: PlatformSupport::Partial,
                os: received_text(receiving, "macos")?,
                arch: received_text(receiving, consts::ARCH)?,
                network_manager_available: false,
                network_manager_version: None,
                can_configure_interfaces: true,
                can_scan_wifi: has_wifi,
                can_connect_wifi: has_wifi,
                can_manage_ap: false,
                ap_mode: ApMode::Unavailable,
                sta_ap_capability: StaApCapability::Unknown,
                wireless_interfaces: wireless
                    .transfer(receiving.storage_credit())
                    .map_err(NGError::network_admission)?,
            })
        })
        .await
    }

    // ─── Interface Configuration ───

    async fn configure_interface(
        &self,
        name: &str,
        ip_config: &IpConfig,
        context: &RequestInput<()>,
    ) -> NGResult<()> {
        let service_name = self.resolve_service_name(name, context).await?;
        let commands = InterfaceCommands::macos(context, &service_name, ip_config)
            .map_err(NGError::network_admission)?;
        command_batch::run("networksetup", commands).await
    }

    async fn scan_wifi(
        &self,
        interface_name: Option<&str>,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<Vec<WifiAccessPoint>>> {
        let name = interface_name
            .map(|name| received_text(&receiving, name))
            .transpose()?;
        self.native_read(receiving, move |receiving, _| {
            receiving.check().map_err(NGError::network_admission)?;
            // SAFETY: CoreWLAN returns retained objects used synchronously in this native worker.
            let client = unsafe { CWWiFiClient::sharedWiFiClient() };
            let iface = if let Some(name) = name {
                let ns = NSString::from_str(&name);
                // SAFETY: The retained client and borrowed NSString live until the named interface is retained.
                unsafe { client.interfaceWithName(Some(&ns)) }.ok_or_else(|| {
                    NetworkError::InterfaceNotFound(format!("Wi-Fi interface '{name}' not found"))
                })?
            } else {
                // SAFETY: The client remains retained while CoreWLAN returns its optional default interface.
                unsafe { client.interface() }.ok_or_else(|| {
                    NetworkError::InterfaceNotFound("No Wi-Fi interface".to_owned())
                })?
            };
            // SAFETY: The interface remains retained through the synchronous scan and error conversion.
            let scan_set: Retained<NSSet<CWNetwork>> = unsafe {
                iface.scanForNetworksWithSSID_error(None)
            }
            .map_err(|error| NetworkError::CommandFailed {
                command: "CWInterface::scanForNetworksWithSSID".to_owned(),
                reason: format!("{error}"),
            })?;
            receiving.check().map_err(NGError::network_admission)?;
            // SAFETY: The interface remains retained while its optional SSID is acquired.
            let current_ssid = unsafe { iface.ssid() }
                .map(|ssid| received_ns_text(receiving, &ssid))
                .transpose()?;
            let mut rows =
                Buffer::try_with_capacity(receiving.origin().allocation_budget(), scan_set.len())
                    .map_err(NGError::network_admission)?;
            for network in scan_set.iter() {
                receiving.check().map_err(NGError::network_admission)?;
                if let Some(row) = convert_cw_network(receiving, &network, current_ssid.as_deref())?
                {
                    rows.try_push_with(|| row)
                        .map_err(NGError::network_admission)?;
                }
            }
            let mut rows = rows
                .transfer(receiving.storage_credit())
                .map_err(NGError::network_admission)?;
            rows.sort_unstable_by_key(|row| Reverse(row.signal_quality));
            rows.dedup_by(|a, b| a.ssid == b.ssid && a.bssid == b.bssid && a.channel == b.channel);
            Ok(rows)
        })
        .await
    }

    async fn wifi_connect_preflight(
        &self,
        request: &RequestInput<WifiConnectRequest>,
    ) -> NGResult<RequestInput<WifiConnectPreflight>> {
        NetworkFields::preflight(request, false, false, false, &[])
            .map_err(NGError::network_admission)
    }

    async fn connect_wifi(
        &self,
        request: Shared<RequestInput<WifiConnectRequest>>,
    ) -> NGResult<RequestInput<WifiStaStatus>> {
        info!(ssid = %request.ssid, bssid = ?request.bssid, "Connecting to Wi-Fi via CoreWLAN");

        // Scan for the target network and connect via CoreWLAN.
        let connect_iface_name = platform::native_input(request.clone(), |request| {
            let ssid = &request.ssid;
            let password = &request.password;
            let bssid = &request.bssid;
            let iface_name = &request.interface_name;
            // SAFETY: The linked CoreWLAN class returns a retained client inside this autorelease pool.
            let client = unsafe { CWWiFiClient::sharedWiFiClient() };
            let iface = if let Some(name) = iface_name {
                let ns = NSString::from_str(name);
                // SAFETY: The retained client and borrowed NSString live until the named interface is retained.
                unsafe { client.interfaceWithName(Some(&ns)) }.ok_or(
                    NetworkError::InterfaceNotFound(format!("Wi-Fi interface '{name}' not found")),
                )?
            } else {
                // SAFETY: The client remains retained while CoreWLAN returns its optional default interface.
                unsafe { client.interface() }.ok_or(NetworkError::InterfaceNotFound(
                    "No Wi-Fi interface".to_string(),
                ))?
            };

            // SAFETY: The live interface owns the name until the returned string is retained.
            let native_name = unsafe { iface.interfaceName() };
            let resolved_name = request
                .derive(|| {
                    let mut credit = ByteLease::new(request.origin().allocation_budget().clone());
                    let value = match native_name {
                        Some(ref value) => {
                            settings_data::formatted(&mut credit, format_args!("{}", **value))?
                        }
                        None => settings_data::text(&mut credit, "en0")?,
                    };
                    Ok((value, credit))
                })
                .map_err(NGError::network_admission)?
                .into_parts()
                .value;

            // Ensure Wi-Fi power is on.
            // SAFETY: The retained interface is queried synchronously on the platform worker.
            let power_on = unsafe { iface.powerOn() };
            if !power_on {
                // SAFETY: The interface outlives the call and the binding manages the error out-parameter.
                unsafe { iface.setPower_error(true) }.map_err(|e| {
                    NetworkError::WifiError(format!("Failed to enable Wi-Fi power: {e}"))
                })?;
            }

            // Scan to find the target network.
            let ssid_data = NSData::with_bytes(ssid.as_bytes());
            // SAFETY: The interface remains retained through the synchronous scan and error conversion.
            let scan_set: Retained<NSSet<CWNetwork>> = unsafe {
                iface.scanForNetworksWithSSID_error(Some(&ssid_data))
            }
            .map_err(|e| NetworkError::WifiError(format!("Scan for target SSID failed: {e}")))?;

            let mut networks =
                Buffer::try_with_capacity(request.origin().allocation_budget(), scan_set.len())
                    .map_err(NGError::network_admission)?;
            // Official NSSet::to_vec uses the same iterator/order; admit visible Rust records first.
            for network in scan_set.iter() {
                networks
                    .try_push_with(|| network)
                    .map_err(NGError::network_admission)?;
            }

            if networks.is_empty() {
                return Err(NetworkError::WifiError(format!(
                    "Target SSID '{ssid}' not found in scan results"
                ))
                .into());
            }

            // Preserve first matching BSSID and original first-network fallback.
            let mut target = networks.first();
            if let Some(target_bssid) = bssid {
                for network in networks.iter() {
                    // SAFETY: The scan collection retains this network while its BSSID is copied.
                    if let Some(native_bssid) = unsafe { network.bssid() } {
                        let mut credit =
                            ByteLease::new(request.origin().allocation_budget().clone());
                        let value = settings_data::formatted(
                            &mut credit,
                            format_args!("{}", *native_bssid),
                        )
                        .map_err(NGError::network_admission)?;
                        let value = BackingOwner::new(value, credit);
                        if value.eq_ignore_ascii_case(target_bssid) {
                            target = Some(network);
                            break;
                        }
                    }
                }
            }
            let target = target.ok_or(NetworkError::WifiError(format!(
                "No matching network for SSID '{ssid}'"
            )))?;

            // Connect using CoreWLAN native API.
            let ns_password = password.as_deref().map(NSString::from_str);
            // SAFETY: The selected network, interface and optional password stay live throughout association.
            unsafe { iface.associateToNetwork_password_error(target, ns_password.as_deref()) }
                .map_err(|e| {
                    NetworkError::WifiError(format!("CoreWLAN association failed: {e}"))
                })?;

            Ok(resolved_name)
        })
        .await?;

        // Poll until the association is confirmed and IP is ready.
        let connect_deadline = Instant::now() + Duration::from_secs(15);
        let mut status = loop {
            let current = self
                .wifi_sta_status(Some(&connect_iface_name), request.context())
                .await?;
            if current.connected && current.ssid.as_deref() == Some(request.ssid.as_str()) {
                break current;
            }
            if Instant::now() >= connect_deadline {
                return Err(NetworkError::WifiError(format!(
                    "Wi-Fi association timed out (target SSID: {})",
                    request.ssid
                ))
                .into());
            }
            time::sleep(Duration::from_millis(500)).await;
        };

        // Apply static IP if requested.
        if let Some(ref ip_config) = request.ip_config {
            self.configure_interface(&connect_iface_name, ip_config, &request.context())
                .await?;
            time::sleep(Duration::from_millis(500)).await;
            status = self
                .wifi_sta_status(Some(&connect_iface_name), request.context())
                .await?;
        }

        info!(ssid = %request.ssid, "Wi-Fi connection established via CoreWLAN");
        Ok(status)
    }

    async fn disconnect_wifi(
        &self,
        request: Shared<RequestInput<WifiDisconnectRequest>>,
    ) -> NGResult<()> {
        info!(interface = ?request.interface_name, "Disconnecting Wi-Fi via CoreWLAN");

        let completed = platform::native_input(request, |request| {
            // SAFETY: The linked CoreWLAN class returns a retained client inside this autorelease pool.
            let client = unsafe { CWWiFiClient::sharedWiFiClient() };
            let iface = if let Some(name) = request.interface_name.as_deref() {
                let ns = NSString::from_str(name);
                // SAFETY: The retained client and borrowed NSString live until the named interface is retained.
                unsafe { client.interfaceWithName(Some(&ns)) }.ok_or(
                    NetworkError::InterfaceNotFound(format!("Wi-Fi interface '{name}' not found")),
                )?
            } else {
                // SAFETY: The client remains retained while CoreWLAN returns its optional default interface.
                unsafe { client.interface() }.ok_or(NetworkError::InterfaceNotFound(
                    "No Wi-Fi interface".to_string(),
                ))?
            };
            // SAFETY: The platform worker retains the interface through disassociation.
            unsafe { iface.disassociate() };
            Ok(())
        })
        .await?;
        drop(completed);

        info!("Wi-Fi disconnected via CoreWLAN");
        Ok(())
    }

    async fn wifi_sta_status(
        &self,
        interface_name: Option<&str>,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<WifiStaStatus>> {
        let name = interface_name
            .map(|name| received_text(&receiving, name))
            .transpose()?;
        self.native_read(receiving, move |receiving, runtime| {
            runtime.block_on(Self.read_wifi_status(name.as_deref(), receiving))
        })
        .await
    }

    async fn list_saved_wifi_connections(
        &self,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<Vec<SavedWifiConnection>>> {
        let current_status =
            optional_native(self.wifi_sta_status(None, receiving.context()).await)?;
        let current_iface = self.list_interfaces(receiving.context()).await;
        let current_iface = optional_native(current_iface)?.and_then(|ifaces| {
            ifaces
                .into_parts()
                .value
                .into_iter()
                .find(|i| i.kind == InterfaceKind::Wifi)
        });

        let original = receiving.origin().allocation_budget().clone();
        let request =
            Shared::try_new(&original, move || receiving).map_err(NGError::network_admission)?;
        let saved = platform::native_input(
            request,
            move |request| -> NGResult<Vec<SavedWifiConnection>> {
                // SAFETY: The linked CoreWLAN class returns a retained client inside this autorelease pool.
                let client = unsafe { CWWiFiClient::sharedWiFiClient() };
                // SAFETY: The client remains retained while CoreWLAN returns its optional default interface.
                let iface = unsafe { client.interface() }.ok_or(
                    NetworkError::InterfaceNotFound("No Wi-Fi interface".to_string()),
                )?;

                let config: Retained<CWConfiguration> =
                    // SAFETY: The live interface returns an independently retained configuration snapshot.
                    unsafe { iface.configuration() }.ok_or(NetworkError::CommandFailed {
                        command: "CWInterface::configuration".to_string(),
                        reason: "Failed to get Wi-Fi configuration".to_string(),
                    })?;

                let profiles: Retained<NSOrderedSet<CWNetworkProfile>> =
                    // SAFETY: The retained configuration owns an ordered set of CWNetworkProfile objects.
                    unsafe { config.networkProfiles() };

                let current_ssid = current_status.as_ref().and_then(|s| s.ssid.as_deref());

                // Iterate via objectEnumerator since NSOrderedSet doesn't
                // expose to_vec() in objc2-foundation.
                // SAFETY: The immutable set is kept alive and unchanged for the entire enumeration.
                let enumerator = unsafe { profiles.objectEnumerator() };
                let mut connections = SavedConnections::new(request.origin().allocation_budget());
                loop {
                    let profile = match enumerator.nextObject() {
                        Some(p) => p,
                        None => break,
                    };

                    // SAFETY: The enumerator returned a retained network profile of the declared class.
                    let Some(native_ssid) = (unsafe { profile.ssid() }) else {
                        continue;
                    };
                    let ssid = connections
                        .formatted(format_args!("{}", *native_ssid))
                        .map_err(NGError::network_admission)?;
                    if ssid.is_empty() {
                        continue;
                    }

                    connections
                        .reserve_row()
                        .map_err(NGError::network_admission)?;
                    let is_active = current_ssid == Some(ssid.as_str());
                    // SAFETY: The enumerated profile remains live through this scalar read.
                    let security = corewlan_wifi_security(unsafe { profile.security() });

                    let ip_config = if is_active {
                        current_iface
                            .as_ref()
                            .and_then(|iface| iface.ipv4.as_ref())
                            .map(|value| connections.ipv4(value))
                            .transpose()
                            .map_err(NGError::network_admission)?
                            .unwrap_or(IpConfig::Dhcp {
                                dns: None,
                                search_domains: None,
                            })
                    } else {
                        IpConfig::Dhcp {
                            dns: None,
                            search_domains: None,
                        }
                    };

                    let uuid = connections
                        .text(&ssid)
                        .map_err(NGError::network_admission)?;
                    connections
                        .push(SavedWifiConnection {
                            uuid,
                            ssid,
                            is_active,
                            autoconnect: true,
                            security,
                            ip_config,
                            last_connected: None,
                        })
                        .map_err(NGError::network_admission)?;
                }

                connections
                    .finish(request.storage_credit())
                    .map_err(NGError::network_admission)
            },
        )
        .await?;
        Ok(saved)
    }

    async fn forget_wifi(&self, request: Shared<RequestInput<ForgetWifiRequest>>) -> NGResult<()> {
        info!(ssid = %request.uuid, "Forgetting Wi-Fi network via CoreWLAN");
        let iface = platform::native_input(request.clone(), |request| {
            // SAFETY: The linked CoreWLAN class returns a retained client inside this autorelease pool.
            let client = unsafe { CWWiFiClient::sharedWiFiClient() };
            // SAFETY: The client remains retained while CoreWLAN returns its optional default interface.
            let iface = unsafe { client.interface() }.ok_or(NetworkError::InterfaceNotFound(
                "No Wi-Fi interface".to_string(),
            ))?;
            // SAFETY: The live interface owns the name until the returned string is retained.
            let native_name = unsafe { iface.interfaceName() }.ok_or_else(|| {
                NetworkError::InterfaceNotFound("Wi-Fi interface name unknown".to_string())
            })?;
            let name = request
                .derive(|| {
                    let mut credit = ByteLease::new(request.origin().allocation_budget().clone());
                    let value =
                        settings_data::formatted(&mut credit, format_args!("{}", *native_name))?;
                    Ok((value, credit))
                })
                .map_err(NGError::network_admission)?
                .into_parts()
                .value;
            Ok(name)
        })
        .await?;
        let commands = InterfaceCommands::forget(&request.context(), &iface, &request.uuid)
            .map_err(NGError::network_admission)?;
        command_batch::run("networksetup", commands).await?;
        info!(ssid = %request.uuid, "Wi-Fi network forgotten via CoreWLAN");
        Ok(())
    }

    async fn ap_status(&self, _context: &RequestInput<()>) -> NGResult<ApStatus> {
        Ok(ApStatus {
            active: false,
            interface_name: None,
            ssid: None,
            band: None,
            channel: None,
            frequency: None,
            security: None,
            connected_clients: None,
            ip_address: None,
            prefix_length: None,
            ap_mode: ApMode::Unavailable,
            sta_will_disconnect: false,
            sta_restore_failed: false,
        })
    }

    async fn start_ap(&self, _context: RequestInput<()>) -> NGResult<ApStatus> {
        Err(
            NetworkError::PlatformNotSupported("AP mode is not available on macOS".to_string())
                .into(),
        )
    }

    async fn stop_ap(&self, _context: RequestInput<()>) -> NGResult<ApStatus> {
        Err(
            NetworkError::PlatformNotSupported("AP mode is not available on macOS".to_string())
                .into(),
        )
    }

    async fn configure_ap(&self, _config: RequestInput<ConfigureApRequest>) -> NGResult<ApStatus> {
        Err(
            NetworkError::PlatformNotSupported("AP mode is not available on macOS".to_string())
                .into(),
        )
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// CoreWLAN data extraction helpers
// ═══════════════════════════════════════════════════════════════════════════

/// Intermediate CoreWLAN interface status.
struct CoreWlanIfaceStatus {
    connected: bool,
    interface_name: Option<String>,
    ssid: Option<String>,
    bssid: Option<String>,
    security: Option<WifiSecurity>,
    band: Option<WifiBand>,
    channel: Option<u32>,
    frequency: Option<u32>,
    signal_dbm: Option<i32>,
    signal_quality: Option<u8>,
    speed_mbps: Option<u32>,
}

/// Read Wi-Fi status from CoreWLAN for the named (or default) interface.
impl CoreWlanIfaceStatus {
    /// Read native state on the actual owning callback; no nested blocking task is created.
    fn read(interface_name: Option<&str>, receiving: &RequestInput<()>) -> NGResult<Self> {
        let name_owned = interface_name
            .map(|name| received_text(receiving, name))
            .transpose()?;
        // SAFETY: The linked CoreWLAN class returns a retained client inside this autorelease pool.
        let client = unsafe { CWWiFiClient::sharedWiFiClient() };
        let iface = if let Some(ref name) = name_owned {
            let ns = NSString::from_str(name);
            // SAFETY: The retained client and borrowed NSString live until the named interface is retained.
            unsafe { client.interfaceWithName(Some(&ns)) }
        } else {
            // SAFETY: The client remains retained while CoreWLAN returns its optional default interface.
            unsafe { client.interface() }
        };

        let iface = match iface {
            Some(i) => i,
            None => {
                return Ok(CoreWlanIfaceStatus {
                    connected: false,
                    interface_name: name_owned,
                    ssid: None,
                    bssid: None,
                    security: None,
                    band: None,
                    channel: None,
                    frequency: None,
                    signal_dbm: None,
                    signal_quality: None,
                    speed_mbps: None,
                });
            }
        };

        // SAFETY: The live interface owns the name until the returned string is retained.
        let resolved_name = unsafe { iface.interfaceName() }
            .as_ref()
            .map(|value| received_ns_text(receiving, value))
            .transpose()?
            .or(name_owned);
        // SAFETY: The interface remains retained while its optional SSID is acquired.
        let ssid = unsafe { iface.ssid() }
            .as_ref()
            .map(|value| received_ns_text(receiving, value))
            .transpose()?;
        // SAFETY: The interface remains retained while its optional BSSID is acquired.
        let bssid = unsafe { iface.bssid() }
            .as_ref()
            .map(|value| received_ns_text(receiving, value))
            .transpose()?;
        let connected = ssid.is_some();
        let security = if connected {
            // SAFETY: The receiver is a retained CWInterface and returns a scalar security identifier.
            Some(corewlan_wifi_security(unsafe { iface.security() }))
        } else {
            None
        };

        let rssi = if connected {
            // SAFETY: The retained CoreWLAN object outlives this scalar signal-strength query.
            Some(unsafe { iface.rssiValue() } as i32)
        } else {
            None
        };
        let signal_quality = rssi.map(platform::rssi_to_quality);

        let tx_rate = if connected {
            // SAFETY: The retained interface is valid for this synchronous scalar rate query.
            let rate = unsafe { iface.transmitRate() };
            if rate > 0.0 {
                Some(rate as u32)
            } else {
                None
            }
        } else {
            None
        };

        // SAFETY: The receiver remains live while the optional channel object is retained.
        let (channel_num, band, frequency) = if let Some(ch) = unsafe { iface.wlanChannel() } {
            // SAFETY: The channel belongs to the retained result and is non-null in this branch.
            let num = unsafe { ch.channelNumber() } as u32;
            // SAFETY: The same retained channel is used for both its number and its band.
            let band_enum = unsafe { ch.channelBand() };
            let band = match band_enum {
                CWChannelBand::Band2GHz => Some(WifiBand::Band2_4Ghz),
                CWChannelBand::Band5GHz => Some(WifiBand::Band5Ghz),
                CWChannelBand::Band6GHz => Some(WifiBand::Band6Ghz),
                _ => Some(WifiBand::Unknown),
            };
            let freq = channel_to_frequency(num, band);
            (Some(num), band, freq)
        } else {
            (None, None, None)
        };

        Ok(CoreWlanIfaceStatus {
            connected,
            interface_name: resolved_name,
            ssid,
            bssid,
            security,
            band,
            channel: channel_num,
            frequency,
            signal_dbm: rssi,
            signal_quality,
            speed_mbps: tx_rate,
        })
    }
}

/// Convert a `CWNetwork` scan result to our domain `WifiAccessPoint`.
fn convert_cw_network(
    receiving: &RequestInput<()>,
    net: &CWNetwork,
    current_ssid: Option<&str>,
) -> NGResult<Option<WifiAccessPoint>> {
    // SAFETY: The retained scan result lends its optional network name through this read.
    let Some(native_ssid) = (unsafe { net.ssid() }) else {
        return Ok(None);
    };
    let ssid = received_ns_text(receiving, &native_ssid)?;
    if ssid.is_empty() {
        return Ok(None);
    }

    // SAFETY: The scan result remains alive until the BSSID has been retained.
    let bssid = unsafe { net.bssid() }
        .map(|value| received_ns_text(receiving, &value))
        .transpose()?
        .unwrap_or_default();
    // SAFETY: The retained CoreWLAN object outlives this scalar signal-strength query.
    let rssi = unsafe { net.rssiValue() } as i32;
    let signal_quality = platform::rssi_to_quality(rssi);

    // SAFETY: The receiver remains live while the optional channel object is retained.
    let (channel, band, frequency) = if let Some(ch) = unsafe { net.wlanChannel() } {
        // SAFETY: The channel belongs to the retained result and is non-null in this branch.
        let num = unsafe { ch.channelNumber() } as u32;
        // SAFETY: The same retained channel is used for both its number and its band.
        let band_enum = unsafe { ch.channelBand() };
        let band = match band_enum {
            CWChannelBand::Band2GHz => WifiBand::Band2_4Ghz,
            CWChannelBand::Band5GHz => WifiBand::Band5Ghz,
            CWChannelBand::Band6GHz => WifiBand::Band6Ghz,
            _ => WifiBand::Unknown,
        };
        let freq = channel_to_frequency(num, Some(band)).unwrap_or(0);
        (num, band, freq)
    } else {
        (0, WifiBand::Unknown, 0)
    };

    let security = detect_network_security(net);
    let is_connected = current_ssid == Some(ssid.as_str());

    Ok(Some(WifiAccessPoint {
        ssid,
        bssid,
        security,
        band,
        channel,
        frequency,
        signal_dbm: rssi,
        signal_quality,
        max_bitrate_kbps: None,
        is_connected,
    }))
}

/// Detect security type of a `CWNetwork` by probing supported security modes.
fn detect_network_security(net: &CWNetwork) -> WifiSecurity {
    // SAFETY: The scan retains the network throughout these synchronous security queries.
    let supports = |mode| unsafe { net.supportsSecurity(mode) };
    // Probe in order of preference (strongest first).
    if supports(CWSecurity::WPA3Personal) {
        WifiSecurity::Wpa3Sae
    } else if supports(CWSecurity::WPA2Enterprise) {
        WifiSecurity::Wpa2Enterprise
    } else if supports(CWSecurity::WPA2Personal) {
        WifiSecurity::Wpa2Psk
    } else if supports(CWSecurity::WPAEnterprise) || supports(CWSecurity::WPAEnterpriseMixed) {
        WifiSecurity::WpaEnterprise
    } else if supports(CWSecurity::WPAPersonal) || supports(CWSecurity::WPAPersonalMixed) {
        WifiSecurity::WpaPsk
    } else if supports(CWSecurity::WEP) {
        WifiSecurity::Wep
    } else if supports(CWSecurity::None) {
        WifiSecurity::Open
    } else {
        WifiSecurity::Unknown
    }
}

/// Convert `CWSecurity` enum to our domain `WifiSecurity`.
///
/// macOS may return `CWSecurity::Personal` (generic) for saved profiles when the
/// exact type (WPA2/WPA3) is not stored; we map it to Wpa2Psk as the common case.
fn corewlan_wifi_security(sec: CWSecurity) -> WifiSecurity {
    match sec {
        CWSecurity::None => WifiSecurity::Open,
        CWSecurity::WEP => WifiSecurity::Wep,
        CWSecurity::WPAPersonal | CWSecurity::WPAPersonalMixed => WifiSecurity::WpaPsk,
        CWSecurity::WPA2Personal | CWSecurity::Personal => WifiSecurity::Wpa2Psk,
        CWSecurity::WPA3Personal => WifiSecurity::Wpa3Sae,
        CWSecurity::WPA3Transition => WifiSecurity::Wpa2Psk, // WPA3/WPA2 mixed
        CWSecurity::WPAEnterprise | CWSecurity::WPAEnterpriseMixed => WifiSecurity::WpaEnterprise,
        CWSecurity::WPA2Enterprise | CWSecurity::Enterprise => WifiSecurity::Wpa2Enterprise,
        CWSecurity::WPA3Enterprise => WifiSecurity::Wpa2Enterprise,
        CWSecurity::DynamicWEP => WifiSecurity::Wep,
        CWSecurity::OWE | CWSecurity::OWETransition => WifiSecurity::Open, // Enhanced Open
        CWSecurity::Unknown => WifiSecurity::Unknown,
        _ => WifiSecurity::Unknown,
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// SystemConfiguration: interface → service mapping, IP/DNS/Gateway state
// ═══════════════════════════════════════════════════════════════════════════

/// Metadata about a macOS network service (obtained from SystemConfiguration).
#[derive(Debug, Clone)]
struct MacosServiceInfo {
    /// The macOS network service name (e.g. "Wi-Fi", "Thunderbolt Ethernet").
    service_name: String,
    /// The hardware port type if known.
    hardware_port: Option<String>,
}

/// IP state read from the SystemConfiguration dynamic store.
#[derive(Debug, Clone)]
struct ScIpState {
    gateway: Option<IpAddr>,
    dns: Vec<IpAddr>,
    search_domains: Vec<String>,
    method: IpMethod,
}

/// Get the user-visible name of an SCNetworkService (e.g. "Wi-Fi", "Ethernet").
fn sc_service_name(service: &SCNetworkService) -> Option<CFString> {
    // SAFETY: The live typed network service remains borrowed through this call.
    let name_ref = unsafe { SCNetworkServiceGetName(service.as_concrete_TypeRef()) };
    if name_ref.is_null() {
        return None;
    }
    // SAFETY: The Get-rule value is retained while its original network service is alive.
    let cf_str = unsafe { CFString::wrap_under_get_rule(name_ref) };
    Some(cf_str)
}

/// Build a BSD interface → network service mapping using SystemConfiguration's
/// `SCNetworkService` API. This is the authoritative source on macOS, replacing
/// the old `networksetup -listnetworkserviceorder` CLI parsing.
fn build_service_map_native(
    receiving: &RequestInput<()>,
) -> NGResult<BTreeMap<String, MacosServiceInfo>> {
    let prefs = SCPreferences::default(&CFString::new("ng-gateway"));
    service_map(&prefs, receiving)
}

/// Project the opened preference session through the original request's budget.
fn service_map(
    prefs: &SCPreferences,
    receiving: &RequestInput<()>,
) -> NGResult<BTreeMap<String, MacosServiceInfo>> {
    let mut map = BTreeMap::new();
    let services = SCNetworkService::get_services(prefs);

    for service in services.iter() {
        // SAFETY: The typed service borrow stays live in the retained service array.
        if unsafe { SCNetworkServiceGetEnabled(service.as_concrete_TypeRef()) } == 0 {
            continue;
        }
        let service_name = match sc_service_name(&service) {
            Some(name) => received_cf_text(receiving, &name)?,
            None => continue,
        };
        if let Some(iface) = service.network_interface() {
            if let Some(bsd_name) = iface.bsd_name() {
                let bsd = received_cf_text(receiving, &bsd_name)?;
                let hw_type = iface
                    .interface_type_string()
                    .as_ref()
                    .map(|value| received_cf_text(receiving, value))
                    .transpose()?;
                if !map.contains_key(&bsd) {
                    receiving
                        .reserve(mem::size_of::<(String, MacosServiceInfo)>())
                        .map_err(NGError::network_admission)?;
                }
                map.insert(
                    bsd,
                    MacosServiceInfo {
                        service_name,
                        hardware_port: hw_type,
                    },
                );
            }
        }
    }

    Ok(map)
}

/// Read IP state for all interfaces from the SystemConfiguration dynamic store.
///
/// Queries `State:/Network/Service/<id>/IPv4` and `State:/Network/Service/<id>/DNS`
/// for each known service, building a `bsd_name → ScIpState` map.
fn read_sc_ip_state(receiving: &RequestInput<()>) -> NGResult<BTreeMap<String, ScIpState>> {
    let mut result = BTreeMap::new();

    let store = match SCDynamicStoreBuilder::new("ng-gateway").build() {
        Some(s) => s,
        None => return Ok(result),
    };
    let prefs = SCPreferences::default(&CFString::new("ng-gateway"));
    let services = SCNetworkService::get_services(&prefs);

    for service in services.iter() {
        let service_id = match service.id() {
            Some(id) => received_cf_text(receiving, &id)?,
            None => continue,
        };
        let bsd_name = service
            .network_interface()
            .and_then(|interface| interface.bsd_name())
            .as_ref()
            .map(|name| received_cf_text(receiving, name))
            .transpose()?;
        let bsd_name = match bsd_name {
            Some(n) => n,
            None => continue,
        };

        let ipv4_key = received_formatted(
            receiving,
            format_args!("State:/Network/Service/{service_id}/IPv4"),
        )?;
        let dns_key = received_formatted(
            receiving,
            format_args!("State:/Network/Service/{service_id}/DNS"),
        )?;
        let setup_ipv4_key = received_formatted(
            receiving,
            format_args!("Setup:/Network/Service/{service_id}/IPv4"),
        )?;

        let mut state = ScIpState {
            gateway: None,
            dns: Vec::new(),
            search_domains: Vec::new(),
            method: IpMethod::Dhcp,
        };

        // Read IPv4 state (router/gateway, method).
        if let Some(val) = store.get(ipv4_key.as_str()) {
            if let Some(dict) = val.downcast_into::<CFDictionary>() {
                state.gateway = get_cf_dict_string(receiving, &dict, "Router")?
                    .and_then(|s| s.parse::<IpAddr>().ok());

                if let Some(method) = get_cf_dict_string(receiving, &dict, "ConfigMethod")? {
                    if method.contains("Manual") {
                        state.method = IpMethod::Static;
                    }
                }
            }
        }

        // Check setup (configured) method — distinguishes DHCP-with-overrides from Static.
        if state.method == IpMethod::Dhcp {
            if let Some(val) = store.get(setup_ipv4_key.as_str()) {
                if let Some(dict) = val.downcast_into::<CFDictionary>() {
                    if let Some(method) = get_cf_dict_string(receiving, &dict, "ConfigMethod")? {
                        if method.contains("Manual") {
                            state.method = IpMethod::Static;
                        }
                    }
                }
            }
        }

        // Read DNS state.
        if let Some(val) = store.get(dns_key.as_str()) {
            if let Some(dict) = val.downcast_into::<CFDictionary>() {
                let names = copy_cf_string_array(receiving, &dict, "ServerAddresses")?;
                let mut dns =
                    Buffer::try_with_capacity(receiving.origin().allocation_budget(), names.len())
                        .map_err(NGError::network_admission)?;
                for name in names {
                    if let Ok(address) = name.parse::<IpAddr>() {
                        dns.try_push_with(|| address)
                            .map_err(NGError::network_admission)?;
                    }
                }
                state.dns = dns
                    .transfer(receiving.storage_credit())
                    .map_err(NGError::network_admission)?;
                state.search_domains = copy_cf_string_array(receiving, &dict, "SearchDomains")?;
            }
        }

        if !result.contains_key(&bsd_name) {
            receiving
                .reserve(mem::size_of::<(String, ScIpState)>())
                .map_err(NGError::network_admission)?;
        }
        result.insert(bsd_name, state);
    }

    Ok(result)
}

/// Build BSD interface → service mapping by parsing `networksetup -listnetworkserviceorder`.
///
/// Used as fallback when SystemConfiguration API returns empty or lacks an interface
/// (e.g. when the process runs without full preferences access).
async fn networksetup_service_map(
    receiving: &RequestInput<()>,
) -> NGResult<BTreeMap<String, MacosServiceInfo>> {
    let mut map = BTreeMap::new();
    let owner = receiving
        .origin()
        .output_owner()
        .map_err(NGError::network_admission)?;
    let result = command_batch::read_child(
        receiving,
        &owner,
        "networksetup",
        &["-listnetworkserviceorder"],
        &[],
    )
    .await;
    let Some(output) = optional_native(result)? else {
        return Ok(map);
    };
    let stdout = command_batch::lossy_text(receiving, output.as_ref())?;
    let mut current_service: Option<String> = None;
    for line in stdout.lines() {
        let line = line.trim();
        // Match "(N) Service Name" — e.g. "(3) Wi-Fi".
        if line.starts_with('(') {
            if let Some(close) = line.find(')') {
                let after = line[close + 1..].trim();
                if !after.is_empty()
                    && !after
                        .get(..8)
                        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("hardware"))
                {
                    current_service = Some(received_text(receiving, after)?);
                }
            }
        }
        // Match "Device: en0" — e.g. "(Hardware Port: Wi-Fi, Device: en0)".
        if let Some(idx) = line.find("Device:") {
            let device_str = line[idx + 7..].trim().trim_end_matches(')').trim();
            if !device_str.is_empty() {
                let hw_start = line.find("Hardware Port:").map(|i| i + 13).unwrap_or(0);
                let hw_end = line.find("Device:").unwrap_or(line.len());
                let hw_port = line[hw_start..hw_end].trim().trim_end_matches(',').trim();
                if let Some(ref svc) = current_service {
                    if !map.contains_key(device_str) {
                        receiving
                            .reserve(mem::size_of::<(String, MacosServiceInfo)>())
                            .map_err(NGError::network_admission)?;
                    }
                    map.insert(
                        received_text(receiving, device_str)?,
                        MacosServiceInfo {
                            service_name: received_text(receiving, svc)?,
                            hardware_port: if hw_port.is_empty() {
                                None
                            } else {
                                Some(received_text(receiving, hw_port)?)
                            },
                        },
                    );
                }
            }
        }
    }
    Ok(map)
}

// ═══════════════════════════════════════════════════════════════════════════
// CoreFoundation dictionary extraction helpers
// ═══════════════════════════════════════════════════════════════════════════

/// Extract a string value from a CFDictionary by key.
fn get_cf_dict_string(
    receiving: &RequestInput<()>,
    dict: &CFDictionary,
    key: &'static str,
) -> NGResult<Option<String>> {
    let key = CFString::from_static_string(key);
    let Some(value) = dict.find(key.as_CFTypeRef()) else {
        return Ok(None);
    };
    // SAFETY: CFDictionary retains each returned CFType value through this synchronous projection.
    let value = unsafe { CFType::wrap_under_get_rule(*value as _) };
    value
        .downcast::<CFString>()
        .as_ref()
        .map(|text| received_cf_text(receiving, text))
        .transpose()
}

/// Copy a validated native string array only after admitting the complete destination array.
fn copy_cf_string_array(
    receiving: &RequestInput<()>,
    dict: &CFDictionary,
    key: &'static str,
) -> NGResult<Vec<String>> {
    let key = CFString::from_static_string(key);
    let Some(value) = dict.find(key.as_CFTypeRef()) else {
        return Ok(Vec::new());
    };
    // SAFETY: the native dictionary retains the returned CFType while this function borrows it.
    let value = unsafe { CFType::wrap_under_get_rule(*value as _) };
    let Some(array) = value.downcast::<CFArray>() else {
        return Ok(Vec::new());
    };
    let count = usize::try_from(array.len())
        .map_err(|_| NGError::network_admission(StdErrorKind::InvalidData.into()))?;
    let mut values = Buffer::try_with_capacity(receiving.origin().allocation_budget(), count)
        .map_err(NGError::network_admission)?;
    for value in array.iter() {
        // SAFETY: the retained native CFArray owns each borrowed CFType during this iteration.
        let value = unsafe { CFType::wrap_under_get_rule(*value) };
        if let Some(value) = value.downcast::<CFString>() {
            let text = received_cf_text(receiving, &value)?;
            values
                .try_push_with(|| text)
                .map_err(NGError::network_admission)?;
        }
    }
    values
        .transfer(receiving.storage_credit())
        .map_err(NGError::network_admission)
}

// ═══════════════════════════════════════════════════════════════════════════
// CLI fallback helpers — minimal use for IP configuration writes
// ═══════════════════════════════════════════════════════════════════════════

// ═══════════════════════════════════════════════════════════════════════════
// Interface classification and filtering — string-based heuristics
// ═══════════════════════════════════════════════════════════════════════════

/// BSD interface name prefixes to exclude from enumeration.
/// Order does not matter; use `starts_with` for matching.
const SKIP_INTERFACE_PREFIXES: &[&str] = &[
    "lo",     // loopback (lo0, lo1, etc.)
    "utun",   // User-mode tunnel (VPN, etc.)
    "awdl",   // Apple Wireless Direct Link
    "llw",    // Low-latency Wi-Fi
    "anpi",   // Apple Neural Processing
    "bridge", // Bridge (bridge0, bridge100, etc.)
    "gif",    // Generic tunnel
    "stf",    // 6to4 tunnel
    "XHC",    // USB controller
    "ap",     // AP mode interface (ap1)
    "pktap",  // Packet tap
    "ipsec",  // IPsec tunnel
    "tun",    // Tunnel (tun0, etc.)
    "tap",    // TAP device
];

/// Virtual/hosted network interface prefixes (VMware, Docker, etc.).
const VIRTUAL_INTERFACE_PREFIXES: &[&str] = &[
    "vmenet", // VMware
    "vmnet",  // VMware (alternative)
    "veth",   // Docker/Linux virtual eth
    "vnic",   // Virtual NIC
    "virbr",  // libvirt bridge
];

/// Keywords indicating Wi-Fi hardware (hardware_port or service_name).
const WIFI_KEYWORDS: &[&str] = &["wi-fi", "wifi", "airport", "ieee80211"];

/// Keywords indicating Ethernet hardware (Thunderbolt, USB LAN, etc.).
const ETHERNET_KEYWORDS: &[&str] = &["ethernet", "thunderbolt", "usb"];

/// Match the existing BSD prefix policy without an intermediate string.
fn matches_any_prefix(name: &str, prefixes: &[&str]) -> bool {
    prefixes.iter().any(|p| name.starts_with(p))
}

/// Preserve Unicode lowercasing of hardware labels without an owned lowercase copy.
fn str_contains_any(s: &str, keywords: &[&str]) -> bool {
    let ascii = s.is_ascii();
    keywords.iter().any(|keyword| {
        if keyword.is_empty() {
            return true;
        }
        if ascii {
            s.as_bytes()
                .windows(keyword.len())
                .any(|value| value.eq_ignore_ascii_case(keyword.as_bytes()))
        } else {
            s.char_indices().any(|(offset, _)| {
                let mut lowered = s[offset..].chars().flat_map(char::to_lowercase);
                keyword
                    .chars()
                    .all(|expected| lowered.next() == Some(expected))
            })
        }
    })
}

/// Interfaces to exclude from enumeration.
fn should_skip_interface(name: &str) -> bool {
    matches_any_prefix(name, SKIP_INTERFACE_PREFIXES)
}

/// Classify interface kind using CoreWLAN (authoritative for Wi-Fi) and
/// SystemConfiguration hardware-port metadata (for Ethernet, Thunderbolt, etc.).
fn classify_interface(
    name: &str,
    service_map: &BTreeMap<String, MacosServiceInfo>,
    wifi_names: &HashSet<String>,
) -> InterfaceKind {
    // CoreWLAN is the authoritative source for Wi-Fi on macOS.
    if wifi_names.contains(name) {
        return InterfaceKind::Wifi;
    }

    // Virtual interfaces (VMware, Docker, libvirt, etc.).
    if matches_any_prefix(name, VIRTUAL_INTERFACE_PREFIXES) {
        return InterfaceKind::Virtual;
    }

    if let Some(info) = service_map.get(name) {
        if let Some(ref hw) = info.hardware_port {
            if str_contains_any(hw, WIFI_KEYWORDS) {
                return InterfaceKind::Wifi;
            }
            if str_contains_any(hw, ETHERNET_KEYWORDS) {
                return InterfaceKind::Ethernet;
            }
        }
        // Fallback: check service name.
        if str_contains_any(&info.service_name, WIFI_KEYWORDS) {
            return InterfaceKind::Wifi;
        }
        if str_contains_any(&info.service_name, ETHERNET_KEYWORDS) {
            return InterfaceKind::Ethernet;
        }
    }

    // No definitive classification: avoid guessing.
    InterfaceKind::Unknown
}

// ═══════════════════════════════════════════════════════════════════════════
// Network math and conversion utilities
// ═══════════════════════════════════════════════════════════════════════════

/// Convert a channel number and band to frequency in MHz.
fn channel_to_frequency(channel: u32, band: Option<WifiBand>) -> Option<u32> {
    match band {
        Some(WifiBand::Band2_4Ghz) | None if channel <= 14 => {
            if channel == 14 {
                Some(2484)
            } else if channel >= 1 {
                Some(2407 + channel * 5)
            } else {
                None
            }
        }
        Some(WifiBand::Band5Ghz) if (32..=177).contains(&channel) => Some(5000 + channel * 5),
        Some(WifiBand::Band6Ghz) if channel >= 1 => Some(5950 + channel * 5),
        _ => None,
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// Thin CLI helpers for link state and MTU
// ═══════════════════════════════════════════════════════════════════════════

/// Copy UTF-8 directly into admitted caller storage, without CFString's eager Display buffer.
fn received_cf_text(receiving: &RequestInput<()>, value: &CFString) -> NGResult<String> {
    receiving.check().map_err(NGError::network_admission)?;
    let range = CFRange {
        location: 0,
        length: value.char_len(),
    };
    let mut required = 0;
    // SAFETY: the retained immutable string and stack range/length remain live. A null output
    // requests only the UTF-8 size; replacement bytes and external representation are disabled.
    let converted = unsafe {
        CFStringGetBytes(
            value.as_concrete_TypeRef(),
            range,
            kCFStringEncodingUTF8,
            0,
            0,
            ptr::null_mut(),
            0,
            &mut required,
        )
    };
    if converted != range.length || required < 0 {
        return Err(NGError::network_admission(StdErrorKind::InvalidData.into()));
    }
    let length = usize::try_from(required)
        .map_err(|_| NGError::network_admission(StdErrorKind::InvalidData.into()))?;
    let mut bytes = Buffer::try_new(receiving.origin().allocation_budget(), length, |_| 0)
        .map_err(NGError::network_admission)?;
    let mut used = 0;
    // SAFETY: the immutable input cannot grow between calls. The uniquely borrowed output has
    // exactly the admitted, initialized `required` bytes and is not retained by CoreFoundation.
    let converted = unsafe {
        CFStringGetBytes(
            value.as_concrete_TypeRef(),
            range,
            kCFStringEncodingUTF8,
            0,
            0,
            bytes.as_mut_ptr(),
            required,
            &mut used,
        )
    };
    if converted != range.length || used != required {
        return Err(NGError::network_admission(StdErrorKind::InvalidData.into()));
    }
    receiving.check().map_err(NGError::network_admission)?;
    let bytes = bytes
        .transfer(receiving.storage_credit())
        .map_err(NGError::network_admission)?;
    String::from_utf8(bytes)
        .map_err(|_| NGError::network_admission(StdErrorKind::InvalidData.into()))
}

/// NSString and CFString share Apple's public toll-free bridge; retain through the direct copy.
fn received_ns_text(receiving: &RequestInput<()>, value: &NSString) -> NGResult<String> {
    // SAFETY: NSString is toll-free bridged to CFString. The get-rule retain keeps the native
    // object live, and this synchronous projection never mutates either representation.
    let value = unsafe { CFString::wrap_under_get_rule((value as *const NSString).cast()) };
    received_cf_text(receiving, &value)
}

/// Read Wi-Fi interface names with the selector supported by the running OS.
#[expect(
    deprecated,
    reason = "CoreWLAN requires the class selector before macOS 13"
)]
fn wifi_interface_names() -> Option<Retained<NSArray<NSString>>> {
    if objc2::available!(macos = 13) {
        // SAFETY: The system singleton is a retained CWWiFiClient on supported macOS.
        let client = unsafe { CWWiFiClient::sharedWiFiClient() };
        // SAFETY: The version check covers the instance selector and the receiver is live.
        unsafe { client.interfaceNames() }
    } else {
        // SAFETY: The class selector is available from macOS 10.10 and retains its result.
        unsafe { CWWiFiClient::interfaceNames_class() }
    }
}

/// Admit all owned interface-name rows before iterating the native CoreWLAN array.
fn received_wifi_names(receiving: &RequestInput<()>) -> NGResult<HashSet<String>> {
    receiving.check().map_err(NGError::network_admission)?;
    let Some(names) = wifi_interface_names() else {
        return Ok(HashSet::new());
    };
    let bytes = Layout::array::<String>(names.len())
        .map_err(|_| NGError::network_admission(StdErrorKind::OutOfMemory.into()))?
        .size();
    receiving
        .reserve(bytes)
        .map_err(NGError::network_admission)?;
    let mut result = HashSet::new();
    result
        .try_reserve(names.len())
        .map_err(|_| NGError::network_admission(StdErrorKind::OutOfMemory.into()))?;
    for name in names.iter() {
        result.insert(received_ns_text(receiving, &name)?);
    }
    Ok(result)
}

/// Copy a receiving field only after its actual request has admitted the data bytes.
fn received_text(receiving: &RequestInput<()>, value: &str) -> NGResult<String> {
    receiving
        .derive(|| {
            let mut credit = ByteLease::new(receiving.origin().allocation_budget().clone());
            let value = settings_data::text(&mut credit, value)?;
            Ok((value, credit))
        })
        .map(|value| value.into_parts().value)
        .map_err(NGError::network_admission)
}

/// Format native text directly into already admitted destination storage.
fn received_formatted(receiving: &RequestInput<()>, value: Arguments<'_>) -> NGResult<String> {
    receiving
        .derive(|| {
            let mut credit = ByteLease::new(receiving.origin().allocation_budget().clone());
            let value = settings_data::formatted(&mut credit, value)?;
            Ok((value, credit))
        })
        .map(|value| value.into_parts().value)
        .map_err(NGError::network_admission)
}

/// Native absence remains best effort; capacity, cancellation and deadline outcomes remain failures.
fn optional_native<T>(result: NGResult<T>) -> NGResult<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(
            error @ (NGError::NetworkAdmission(_)
            | NGError::DataAdmission
            | NGError::ServiceUnavailable),
        ) => Err(error),
        Err(error) => {
            tracing::warn!(error = %error, "Optional native network observation failed");
            Ok(None)
        }
    }
}

/// Read one native tool only while its output and real child wait have their original owner.
async fn interface_output(receiving: &RequestInput<()>, name: &str) -> NGResult<Option<String>> {
    let owner = receiving
        .origin()
        .output_owner()
        .map_err(NGError::network_admission)?;
    let result = command_batch::read_child(receiving, &owner, "ifconfig", &[name], &[]).await;
    optional_native(result)?
        .map(|bytes| command_batch::lossy_text(receiving, bytes.as_ref()))
        .transpose()
}

/// Check the original UP token while preserving native best-effort absence.
async fn check_interface_up(receiving: &RequestInput<()>, name: &str) -> NGResult<Option<bool>> {
    Ok(interface_output(receiving, name)
        .await?
        .and_then(|output| output.lines().next().map(|line| line.contains("UP"))))
}

/// Read the original MTU token from bounded and actually retired native output.
async fn get_interface_mtu(receiving: &RequestInput<()>, name: &str) -> NGResult<Option<u32>> {
    let Some(stdout) = interface_output(receiving, name).await? else {
        return Ok(None);
    };
    for line in stdout.lines() {
        if let Some(pos) = line.find("mtu ") {
            let mtu = &line[pos + 4..];
            let value = match mtu.find(|c: char| !c.is_ascii_digit()) {
                Some(end) => mtu[..end].parse().ok(),
                None => mtu.trim().parse().ok(),
            };
            return Ok(value);
        }
    }
    Ok(None)
}
