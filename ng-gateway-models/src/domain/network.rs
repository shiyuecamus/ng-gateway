use crate::web::input::RequestInput;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::BackingOwner,
};
use serde::{Deserialize, Serialize};
use std::{alloc::Layout, fmt, io, net::IpAddr, ops, str::FromStr};
use validator::Validate;

// ─────────────────── Enums ───────────────────

/// Network interface type determined by system API (D-Bus `DeviceType` on Linux).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InterfaceKind {
    Ethernet,
    Wifi,
    Loopback,
    Bridge,
    Vlan,
    Virtual,
    Unknown,
}

/// IP configuration method.
///
/// Used in read-only contexts (e.g. [`Ipv4Config`]) to describe the current
/// method. For write operations, prefer [`IpConfig`] which carries the
/// associated configuration data as a tagged enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IpMethod {
    Dhcp,
    Static,
    Disabled,
}

/// Static IP configuration fields.
///
/// Extracted as a standalone struct so `#[serde(rename_all = "camelCase")]` applies
/// correctly to all fields. Serde's internally-tagged enum `rename_all` only affects
/// variant name matching, **not** variant-interior field names — placing the fields
/// in a separate struct with its own `rename_all` attribute is the canonical fix.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StaticIpConfig {
    pub ip_address: IpAddr,
    pub prefix_length: u8,
    pub gateway: Option<IpAddr>,
    pub dns: Option<Vec<IpAddr>>,
    /// DNS search domains (e.g. `["example.com", "corp.local"]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_domains: Option<Vec<String>>,
}

/// Unified IP configuration using tagged enum for type safety.
///
/// Both DHCP and Static variants can carry optional DNS overrides.
/// NetworkManager supports setting `ipv4.dns` and `ipv4.dns-search` in DHCP
/// mode to override/supplement DHCP-provided DNS servers.
///
/// # Serde Format
///
/// Internally tagged via `"method"`:
/// - `{ "method": "dhcp" }` — pure DHCP, DNS from server
/// - `{ "method": "dhcp", "dns": ["8.8.8.8"] }` — DHCP with DNS override
/// - `{ "method": "static", "ipAddress": "...", "prefixLength": 24, ... }`
/// - `{ "method": "disabled" }`
///
/// # Note on `rename_all`
///
/// The enum-level `rename_all` only renames variant discriminants in the tag.
/// The `Static` variant's fields live in [`StaticIpConfig`] which carries its
/// own `rename_all = "camelCase"`, ensuring correct JSON field names.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "method")]
pub enum IpConfig {
    /// Obtain IP configuration automatically via DHCP, with optional DNS overrides.
    #[serde(rename = "dhcp")]
    Dhcp {
        /// Optional DNS server overrides. When set, NM writes these to `ipv4.dns`
        /// and they take priority over DHCP-provided DNS.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dns: Option<Vec<IpAddr>>,
        /// DNS search domains override.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            rename = "searchDomains"
        )]
        search_domains: Option<Vec<String>>,
    },
    /// Manual static IP configuration.
    #[serde(rename = "static")]
    Static {
        /// Flattened static IP fields — keeps the JSON shape flat
        /// (`{ "method": "static", "ipAddress": "...", ... }`).
        #[serde(flatten)]
        config: StaticIpConfig,
    },
    /// IP stack disabled on this interface.
    #[serde(rename = "disabled")]
    Disabled,
}

impl Validate for IpConfig {
    fn validate(&self) -> Result<(), validator::ValidationErrors> {
        if let Self::Static { config } = self {
            if config.prefix_length < 1 || config.prefix_length > 32 {
                let mut errors = validator::ValidationErrors::new();
                let mut err = validator::ValidationError::new("range");
                err.message = Some("prefix must be in [1, 32]".into());
                errors.add("prefix_length", err);
                return Err(errors);
            }
        }
        Ok(())
    }
}

impl IpConfig {
    /// Return the corresponding [`IpMethod`] discriminant.
    #[inline]
    pub fn method(&self) -> IpMethod {
        match self {
            Self::Dhcp { .. } => IpMethod::Dhcp,
            Self::Static { .. } => IpMethod::Static,
            Self::Disabled => IpMethod::Disabled,
        }
    }
}

/// Interface operational state derived from kernel link flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkState {
    Up,
    Down,
    Dormant,
    Unknown,
}

/// Wi-Fi security type derived from NM AP flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum WifiSecurity {
    Open,
    Wep,
    WpaPsk,
    Wpa2Psk,
    Wpa3Sae,
    WpaEnterprise,
    Wpa2Enterprise,
    Unknown,
}

/// Wi-Fi frequency band.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WifiBand {
    #[serde(rename = "2.4ghz")]
    Band2_4Ghz,
    #[serde(rename = "5ghz")]
    Band5Ghz,
    #[serde(rename = "6ghz")]
    Band6Ghz,
    Unknown,
}

/// Wi-Fi operating mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WifiMode {
    /// Station (client) mode.
    Station,
    /// Access Point mode.
    Ap,
    /// Ad-hoc mode.
    AdHoc,
    Unknown,
}

/// STA + AP concurrency support level detected at runtime via `iw phy info`.
///
/// This is the raw hardware capability value used for diagnostics.
/// For UI decision-making, prefer [`ApMode`] which provides clearer semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StaApCapability {
    /// Single card supports simultaneous STA + AP.
    SingleCardConcurrent,
    /// Requires two separate wireless interfaces.
    DualCard,
    /// STA + AP not supported.
    NotSupported,
    /// Unable to determine (macOS/Windows or detection failed).
    Unknown,
}

/// High-level AP operating mode derived from hardware capabilities.
///
/// This drives UI behavior (warnings, confirmations) and backend logic
/// (whether to disconnect STA before starting AP).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApMode {
    /// STA + AP concurrent on a single card — no STA disruption.
    Concurrent,
    /// AP uses a dedicated second wireless card — no STA disruption.
    DedicatedCard,
    /// AP and STA are mutually exclusive (single card, driver doesn't support concurrency).
    /// Starting AP will disconnect the current Wi-Fi STA connection.
    Exclusive,
    /// AP is not available (no wireless hardware or no AP mode support).
    Unavailable,
}

impl fmt::Display for ApMode {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.write_str(match self {
            Self::Concurrent => "concurrent",
            Self::DedicatedCard => "dedicated_card",
            Self::Exclusive => "exclusive",
            Self::Unavailable => "unavailable",
        })
    }
}

impl FromStr for ApMode {
    type Err = io::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "concurrent" => Ok(Self::Concurrent),
            "dedicated_card" => Ok(Self::DedicatedCard),
            "exclusive" => Ok(Self::Exclusive),
            "unavailable" => Ok(Self::Unavailable),
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    }
}

/// Action to perform on the AP hotspot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApAction {
    Start,
    Stop,
}

/// Request to start or stop the AP hotspot.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlApRequest {
    pub action: ApAction,
}

/// Platform network management capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlatformSupport {
    /// Full support (Linux with NetworkManager): interfaces, Wi-Fi, AP.
    Full,
    /// Partial support (macOS/Windows): interface configuration, Wi-Fi STA
    /// connect/disconnect/saved-profiles, but no AP management.
    Partial,
    /// Read-only: can enumerate and query but cannot configure anything.
    ReadOnly,
    /// Not available.
    Unavailable,
}

// ─────────────────── Responses ───────────────────

/// IPv4 address with CIDR prefix length.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Ipv4AddressInfo {
    pub address: IpAddr,
    pub prefix_length: u8,
}

/// IPv4 configuration for an interface.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Ipv4Config {
    pub addresses: Vec<Ipv4AddressInfo>,
    pub gateway: Option<IpAddr>,
    pub dns: Vec<IpAddr>,
    /// DNS search domains configured on this interface.
    #[serde(default)]
    pub search_domains: Vec<String>,
    pub method: IpMethod,
}

/// IPv6 address with CIDR prefix length.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Ipv6AddressInfo {
    pub address: IpAddr,
    pub prefix_length: u8,
}

/// IPv6 configuration for an interface.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Ipv6Config {
    pub addresses: Vec<Ipv6AddressInfo>,
    pub gateway: Option<IpAddr>,
    pub dns: Vec<IpAddr>,
    pub method: IpMethod,
}

/// Network interface summary (list view).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkInterfaceSummary {
    /// System interface name (e.g. "eth0", "wlan0", "enp2s0").
    pub name: String,
    /// Human-readable display name.
    pub display_name: Option<String>,
    pub kind: InterfaceKind,
    pub link_state: LinkState,
    pub mac_address: Option<String>,
    pub ipv4: Option<Ipv4Config>,
    pub ipv6: Option<Ipv6Config>,
    /// Wi-Fi mode (if wireless).
    pub wifi_mode: Option<WifiMode>,
    /// Connected SSID (if Wi-Fi STA mode).
    pub connected_ssid: Option<String>,
    /// AP SSID (if Wi-Fi AP mode).
    pub ap_ssid: Option<String>,
    /// Signal strength in dBm (if Wi-Fi STA).
    pub signal_dbm: Option<i32>,
    /// Signal quality percentage [0-100].
    pub signal_quality: Option<u8>,
    /// Link speed in Mbps.
    pub speed_mbps: Option<u32>,
    /// Rx bytes since boot.
    pub rx_bytes: Option<u64>,
    /// Tx bytes since boot.
    pub tx_bytes: Option<u64>,
}

impl NetworkInterfaceSummary {
    /// Copy an actually selected interface into its receiving request before allocation.
    pub fn receive<T>(input: &RequestInput<T>, value: &Self) -> io::Result<RequestInput<Self>> {
        input.derive(|| {
            let mut fields =
                NetworkFields(ByteLease::new(input.origin().allocation_budget().clone()));
            let name = fields.text(&value.name)?;
            let display_name = fields.optional_text(value.display_name.as_deref())?;
            let mac_address = fields.optional_text(value.mac_address.as_deref())?;
            let connected_ssid = fields.optional_text(value.connected_ssid.as_deref())?;
            let ap_ssid = fields.optional_text(value.ap_ssid.as_deref())?;
            let ipv4 = value
                .ipv4
                .as_ref()
                .map(|value| fields.ipv4(value))
                .transpose()?;
            let ipv6 = value
                .ipv6
                .as_ref()
                .map(|value| fields.ipv6(value))
                .transpose()?;
            Ok((
                Self {
                    name,
                    display_name,
                    kind: value.kind,
                    link_state: value.link_state,
                    mac_address,
                    ipv4,
                    ipv6,
                    wifi_mode: value.wifi_mode,
                    connected_ssid,
                    ap_ssid,
                    signal_dbm: value.signal_dbm,
                    signal_quality: value.signal_quality,
                    speed_mbps: value.speed_mbps,
                    rx_bytes: value.rx_bytes,
                    tx_bytes: value.tx_bytes,
                },
                fields.0,
            ))
        })
    }
}

/// Receiving text and vector capacity follows the actual request's shared data receipt.
struct NetworkFields(ByteLease);

impl NetworkFields {
    /// Copy the complete capability payload while admitting each receiving allocation first.
    fn capabilities(&mut self, value: &NetworkCapabilities) -> io::Result<NetworkCapabilities> {
        let os = self.text(&value.os)?;
        let arch = self.text(&value.arch)?;
        let network_manager_version =
            self.optional_text(value.network_manager_version.as_deref())?;
        let mut wireless_interfaces = self.vector(value.wireless_interfaces.len())?;
        for interface in &value.wireless_interfaces {
            let name = self.text(&interface.name)?;
            let phy = self.text(&interface.phy)?;
            let mut supported_modes = self.vector(interface.supported_modes.len())?;
            for mode in &interface.supported_modes {
                supported_modes.push(self.text(mode)?);
            }
            let mut supported_bands = self.vector(interface.supported_bands.len())?;
            supported_bands.extend_from_slice(&interface.supported_bands);
            wireless_interfaces.push(WirelessInterfaceCapability {
                name,
                phy,
                supported_modes,
                supports_sta_ap_concurrent: interface.supports_sta_ap_concurrent,
                supported_bands,
                current_mode: interface.current_mode,
            });
        }
        Ok(NetworkCapabilities {
            platform: value.platform,
            os,
            arch,
            network_manager_available: value.network_manager_available,
            network_manager_version,
            can_configure_interfaces: value.can_configure_interfaces,
            can_scan_wifi: value.can_scan_wifi,
            can_connect_wifi: value.can_connect_wifi,
            can_manage_ap: value.can_manage_ap,
            ap_mode: value.ap_mode,
            sta_ap_capability: value.sta_ap_capability,
            wireless_interfaces,
        })
    }

    /// Reserve copied text before its String can allocate.
    fn text(&mut self, value: &str) -> io::Result<String> {
        if !self.0.grow(value.len()) {
            return Err(io::ErrorKind::OutOfMemory.into());
        }
        let mut text = String::new();
        text.try_reserve_exact(value.len())
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        if text.capacity() != value.len() {
            return Err(io::ErrorKind::OutOfMemory.into());
        }
        text.push_str(value);
        Ok(text)
    }

    /// Preserve absent fields without allocating a replacement.
    fn optional_text(&mut self, value: Option<&str>) -> io::Result<Option<String>> {
        value.map(|value| self.text(value)).transpose()
    }

    /// Admit the full receiving vector capacity before any element can move into it.
    fn vector<T>(&mut self, count: usize) -> io::Result<Vec<T>> {
        let bytes = Layout::array::<T>(count)
            .map_err(|_| io::ErrorKind::OutOfMemory)?
            .size();
        if !self.0.grow(bytes) {
            return Err(io::ErrorKind::OutOfMemory.into());
        }
        let mut values = Vec::new();
        values
            .try_reserve_exact(count)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        if values.capacity() != count {
            return Err(io::ErrorKind::OutOfMemory.into());
        }
        Ok(values)
    }

    /// Preserve IPv4 address, DNS, search-domain and method fields in one receiver.
    fn ipv4(&mut self, value: &Ipv4Config) -> io::Result<Ipv4Config> {
        let mut addresses = self.vector(value.addresses.len())?;
        addresses.extend(value.addresses.iter().cloned());
        let mut dns = self.vector(value.dns.len())?;
        dns.extend_from_slice(&value.dns);
        let mut search_domains = self.vector(value.search_domains.len())?;
        for value in &value.search_domains {
            search_domains.push(self.text(value)?);
        }
        Ok(Ipv4Config {
            addresses,
            gateway: value.gateway,
            dns,
            search_domains,
            method: value.method,
        })
    }

    /// Preserve IPv6 address, DNS and method fields without an unadmitted Vec clone.
    fn ipv6(&mut self, value: &Ipv6Config) -> io::Result<Ipv6Config> {
        let mut addresses = self.vector(value.addresses.len())?;
        addresses.extend(value.addresses.iter().cloned());
        let mut dns = self.vector(value.dns.len())?;
        dns.extend_from_slice(&value.dns);
        Ok(Ipv6Config {
            addresses,
            gateway: value.gateway,
            dns,
            method: value.method,
        })
    }
}

/// Detailed network interface info (detail view).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkInterfaceDetail {
    #[serde(flatten)]
    pub summary: NetworkInterfaceSummary,
    /// NetworkManager connection UUID (Linux only).
    pub nm_connection_uuid: Option<String>,
    /// MTU.
    pub mtu: Option<u32>,
    /// Driver name.
    pub driver: Option<String>,
    /// Firmware version.
    pub firmware_version: Option<String>,
    /// Rx/Tx packet counters.
    pub rx_packets: Option<u64>,
    pub tx_packets: Option<u64>,
    pub rx_errors: Option<u64>,
    pub tx_errors: Option<u64>,
}

/// Wi-Fi scan result entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WifiAccessPoint {
    /// SSID (may be empty for hidden networks).
    pub ssid: String,
    /// BSSID (MAC of AP).
    pub bssid: String,
    pub security: WifiSecurity,
    pub band: WifiBand,
    /// Channel number.
    pub channel: u32,
    /// Frequency in MHz.
    pub frequency: u32,
    /// Signal strength in dBm.
    pub signal_dbm: i32,
    /// Signal quality percentage [0-100].
    pub signal_quality: u8,
    /// Maximum bit rate in Kbps.
    pub max_bitrate_kbps: Option<u32>,
    /// Whether this AP is currently connected.
    pub is_connected: bool,
}

/// High-level Wi-Fi scan status for diagnostics and UI feedback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WifiScanStatus {
    /// Scan completed successfully. The AP list may still be empty.
    Ready,
    /// The platform requires user-granted permission before scanning can succeed.
    PermissionRequired,
    /// The current platform version or API policy restricts scanning.
    PlatformRestricted,
    /// The current process type or execution context cannot trigger scanning successfully.
    UnsupportedContext,
    /// Scan failed for an unknown or transient runtime reason.
    Failed,
}

/// Structured Wi-Fi scan response with diagnostic context.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WifiScanResult {
    /// Visible Wi-Fi access points. Can be empty even when status is `ready`.
    pub access_points: Vec<WifiAccessPoint>,
    /// Diagnostic status describing whether scan support is currently usable.
    pub status: WifiScanStatus,
    /// Human-readable diagnostic hint for the frontend to display.
    pub message: Option<String>,
}

/// Wi-Fi STA connection status.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WifiStaStatus {
    pub connected: bool,
    pub interface_name: Option<String>,
    pub ssid: Option<String>,
    pub bssid: Option<String>,
    pub security: Option<WifiSecurity>,
    pub band: Option<WifiBand>,
    pub channel: Option<u32>,
    pub frequency: Option<u32>,
    pub signal_dbm: Option<i32>,
    pub signal_quality: Option<u8>,
    pub ip_address: Option<IpAddr>,
    pub gateway: Option<IpAddr>,
    pub dns: Vec<IpAddr>,
    pub speed_mbps: Option<u32>,
    /// Connected duration in seconds.
    pub connected_secs: Option<u64>,
}

/// Saved Wi-Fi connection profile from NetworkManager.
///
/// Represents a persistent NM connection of type `802-11-wireless`.
/// Returned by `list_saved_wifi_connections` for the "saved networks" UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedWifiConnection {
    /// NetworkManager connection UUID (stable identifier).
    pub uuid: String,
    /// SSID of the saved network.
    pub ssid: String,
    /// Whether this connection is currently active.
    pub is_active: bool,
    /// Whether NetworkManager will auto-connect to this network.
    pub autoconnect: bool,
    /// Security type configured for this connection.
    pub security: WifiSecurity,
    /// IPv4 configuration (DHCP/Static/Disabled) saved in the profile.
    pub ip_config: IpConfig,
    /// Unix timestamp (seconds) of the last successful connection, if known.
    pub last_connected: Option<u64>,
}

/// Pre-flight check result for Wi-Fi connect operations.
///
/// Returned by the preflight endpoint so the frontend can display appropriate
/// confirmation dialogs before proceeding with `connect_wifi`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WifiConnectPreflight {
    /// Target SSID the user wants to connect to.
    pub ssid: String,
    /// Whether the AP hotspot is currently active and will be stopped to free the interface.
    pub ap_will_stop: bool,
    /// Whether the current management connection (the one serving this Web UI) will be lost.
    /// True when the user is connected via the AP hotspot and the AP will be stopped.
    pub connection_will_be_lost: bool,
    /// Whether the AP can be automatically restored on a virtual interface after
    /// the STA connection succeeds (probe detected concurrent STA+AP support).
    pub ap_can_restore: bool,
    /// Human-readable warnings for the frontend to display.
    pub warnings: Vec<String>,
}

impl WifiConnectPreflight {
    /// Admit the actual SSID, warning records and warning text before copying.
    pub fn receive(
        request: &RequestInput<WifiConnectRequest>,
        ap_will_stop: bool,
        connection_will_be_lost: bool,
        ap_can_restore: bool,
        warnings: &[&str],
    ) -> io::Result<RequestInput<Self>> {
        request.derive(|| {
            let mut credit = ByteLease::new(request.origin().allocation_budget().clone());
            if !credit.grow(request.ssid.len()) {
                return Err(io::ErrorKind::OutOfMemory.into());
            }
            let mut ssid = String::new();
            ssid.try_reserve_exact(request.ssid.len())
                .map_err(|_| io::ErrorKind::OutOfMemory)?;
            if ssid.capacity() != request.ssid.len() {
                return Err(io::ErrorKind::OutOfMemory.into());
            }
            ssid.push_str(&request.ssid);

            let bytes = Layout::array::<String>(warnings.len())
                .map_err(|_| io::ErrorKind::OutOfMemory)?
                .size();
            if !credit.grow(bytes) {
                return Err(io::ErrorKind::OutOfMemory.into());
            }
            let mut received = Vec::new();
            received
                .try_reserve_exact(warnings.len())
                .map_err(|_| io::ErrorKind::OutOfMemory)?;
            if received.capacity() != warnings.len() {
                return Err(io::ErrorKind::OutOfMemory.into());
            }
            for text in warnings {
                if !credit.grow(text.len()) {
                    return Err(io::ErrorKind::OutOfMemory.into());
                }
                let mut warning = String::new();
                warning
                    .try_reserve_exact(text.len())
                    .map_err(|_| io::ErrorKind::OutOfMemory)?;
                if warning.capacity() != text.len() {
                    return Err(io::ErrorKind::OutOfMemory.into());
                }
                warning.push_str(text);
                received.push(warning);
            }
            Ok((
                Self {
                    ssid,
                    ap_will_stop,
                    connection_will_be_lost,
                    ap_can_restore,
                    warnings: received,
                },
                credit,
            ))
        })
    }
}

/// AP hotspot status.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApStatus {
    pub active: bool,
    pub interface_name: Option<String>,
    pub ssid: Option<String>,
    pub band: Option<WifiBand>,
    pub channel: Option<u32>,
    pub frequency: Option<u32>,
    pub security: Option<WifiSecurity>,
    /// Number of connected clients.
    pub connected_clients: Option<u32>,
    /// IP address of the AP interface.
    pub ip_address: Option<IpAddr>,
    /// Subnet mask prefix length.
    pub prefix_length: Option<u8>,
    /// High-level AP operating mode.
    pub ap_mode: ApMode,
    /// Whether starting the AP will disconnect the current Wi-Fi STA connection.
    pub sta_will_disconnect: bool,
    /// Set to `true` if a previous `stop_ap` failed to restore the STA connection.
    /// The frontend should prompt the user to restart the network or reboot.
    #[serde(default, skip_serializing_if = "ops::Not::not")]
    pub sta_restore_failed: bool,
}

/// Platform capabilities response.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkCapabilities {
    /// Platform support level.
    pub platform: PlatformSupport,
    /// Operating system type.
    pub os: String,
    /// Architecture.
    pub arch: String,
    /// Whether NetworkManager is available.
    pub network_manager_available: bool,
    /// NetworkManager version (if available).
    pub network_manager_version: Option<String>,
    /// Whether interface configuration is supported.
    pub can_configure_interfaces: bool,
    /// Whether Wi-Fi scanning is supported.
    pub can_scan_wifi: bool,
    /// Whether Wi-Fi STA connection is supported.
    pub can_connect_wifi: bool,
    /// Whether AP management is supported.
    pub can_manage_ap: bool,
    /// High-level AP operating mode for UI decision-making.
    pub ap_mode: ApMode,
    /// Raw STA + AP concurrency support (diagnostics).
    pub sta_ap_capability: StaApCapability,
    /// List of wireless interfaces with their capabilities.
    pub wireless_interfaces: Vec<WirelessInterfaceCapability>,
}

impl NetworkCapabilities {
    /// Admit an actual response copy into its original request's receiving data receipt.
    pub fn receive<T>(input: &RequestInput<T>, value: &Self) -> io::Result<RequestInput<Self>> {
        input.derive(|| {
            let mut fields =
                NetworkFields(ByteLease::new(input.origin().allocation_budget().clone()));
            let value = fields.capabilities(value)?;
            Ok((value, fields.0))
        })
    }

    /// A cache receives independent data credit from the same domain, without retaining a request.
    /// Its backing and charge retire together, independently of response copies and HTTP authority.
    pub fn copy_for_cache(
        &self,
        original: &ByteBudget,
    ) -> io::Result<BackingOwner<Self, ByteLease>> {
        let mut fields = NetworkFields(ByteLease::new(original.clone()));
        let value = fields.capabilities(self)?;
        Ok(BackingOwner::new(value, fields.0))
    }
}

/// Wireless interface capability info.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WirelessInterfaceCapability {
    pub name: String,
    pub phy: String,
    /// Supported modes: "managed", "AP", "monitor", etc.
    pub supported_modes: Vec<String>,
    /// Whether this interface supports simultaneous STA + AP.
    pub supports_sta_ap_concurrent: bool,
    /// Supported bands.
    pub supported_bands: Vec<WifiBand>,
    /// Current mode.
    pub current_mode: Option<WifiMode>,
}

impl WirelessInterfaceCapability {
    /// Exact AP support excludes distinct native types such as AP/VLAN.
    pub fn supports_ap(&self) -> bool {
        self.supported_modes
            .iter()
            .any(|mode| mode.eq_ignore_ascii_case("AP"))
    }

    /// A management STA must actually advertise the native managed role.
    pub fn supports_sta(&self) -> bool {
        self.supported_modes
            .iter()
            .any(|mode| mode.eq_ignore_ascii_case("managed"))
    }
}

// ─────────────────── Path / Query Params ───────────────────

/// Path parameter for interface name in REST routes (e.g. `/interfaces/{name}`).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InterfaceNamePath {
    /// System interface name (e.g. "eth0", "wlan0", "enp2s0").
    pub name: String,
}

/// Optional query parameter for Wi-Fi interface selection.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WifiInterfaceQuery {
    /// Specific wireless interface to use (defaults to first available).
    pub interface: Option<String>,
}

// ─────────────────── Requests ───────────────────

/// Request to configure an interface's IP settings.
///
/// Uses the unified [`IpConfig`] tagged enum to enforce type-safe IP configuration:
/// the `Static` variant requires IP address and prefix length at the type level.
#[derive(Debug, Clone, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct ConfigureInterfaceRequest {
    /// IP configuration (DHCP, Static, or Disabled).
    #[validate(nested)]
    pub ip_config: IpConfig,
}

/// Request to connect to a Wi-Fi network.
///
/// Supports optional static IP configuration via [`IpConfig`]. When `ip_config`
/// is `None` or omitted, DHCP is used (backward-compatible default).
#[derive(Debug, Clone, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct WifiConnectRequest {
    #[validate(length(min = 1, max = 32, message = "SSID length must be in [1, 32]"))]
    pub ssid: String,
    /// Password (WPA-PSK). Required for non-open networks.
    pub password: Option<String>,
    /// Specific BSSID to connect to (optional, for multi-AP same-SSID scenarios).
    pub bssid: Option<String>,
    /// Force hidden network (send probe with SSID).
    pub hidden: Option<bool>,
    /// Which wireless interface to use (defaults to first available STA interface).
    pub interface_name: Option<String>,
    /// IP configuration for this Wi-Fi connection. Defaults to DHCP when absent.
    #[validate(nested)]
    pub ip_config: Option<IpConfig>,
}

/// Request to disconnect from the current Wi-Fi STA connection.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WifiDisconnectRequest {
    /// Specific wireless interface to disconnect (defaults to first available).
    pub interface_name: Option<String>,
    /// When true, sets `autoconnect=false` on the NM connection profile to prevent
    /// NetworkManager from automatically reconnecting. The flag is restored when the
    /// user manually reconnects via `connect_wifi`.
    #[serde(default)]
    pub disable_autoconnect: bool,
}

/// Request to forget (delete) a saved Wi-Fi connection profile.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForgetWifiRequest {
    /// NetworkManager connection UUID to delete.
    pub uuid: String,
}

/// Path parameter for Wi-Fi connection UUID in REST routes.
#[derive(Debug, Clone, Deserialize)]
pub struct WifiUuidPath {
    /// NetworkManager connection UUID.
    pub uuid: String,
}

/// Request to modify AP hotspot configuration.
///
/// Band is fixed to 2.4 GHz and not configurable via API.
#[derive(Debug, Clone, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct ConfigureApRequest {
    #[validate(length(min = 1, max = 32, message = "SSID length must be in [1, 32]"))]
    pub ssid: Option<String>,
    /// WPA2 password (8-63 chars).
    #[validate(length(min = 8, max = 63, message = "password length must be in [8, 63]"))]
    pub password: Option<String>,
    /// Wi-Fi channel number. 0 = auto (picks a sensible default based on hardware).
    /// 2.4 GHz: 1-13, 5 GHz: 36-165 (availability depends on regulatory domain).
    pub channel: Option<u32>,
    /// ISO 3166-1 alpha-2 Wi-Fi regulatory country code (e.g. "CN", "US", "JP").
    ///
    /// Overrides the value from `gateway.toml` (`general.wifi_country_code`) for this
    /// configuration update. When omitted, the configured or default value is used.
    #[validate(length(
        min = 2,
        max = 2,
        message = "country code must be exactly 2 characters"
    ))]
    pub country_code: Option<String>,
    /// Whether to restart the AP after configuration change.
    pub restart: Option<bool>,
}

// ─────────────────── Aggregated Status (best-interface) ───────────────────

/// Pre-selected best wired interface with full status.
///
/// The backend selects the "best" ethernet interface (prefer connected/up, then first),
/// so the frontend does not need to do interface selection logic.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WiredStatus {
    /// Whether any wired interface was found.
    pub available: bool,
    /// The selected best interface (if available).
    pub interface: Option<NetworkInterfaceSummary>,
    /// All ethernet interfaces (for advanced users / interface picker).
    pub all_interfaces: Vec<NetworkInterfaceSummary>,
}
