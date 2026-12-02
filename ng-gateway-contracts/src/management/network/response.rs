//! Network observations projected from the original response backing.

use super::super::connection::DecimalU64;
use serde::Serialize;
use std::net::IpAddr;

/// Native interface classification.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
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

/// Configured address assignment method.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum IpMethod {
    Dhcp,
    Static,
    Disabled,
}

/// Link state reported by the platform.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum LinkState {
    Up,
    Down,
    Dormant,
    Unknown,
}

/// Security reported for the association.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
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

/// Wireless frequency band.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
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

/// Wireless operating mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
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

/// Reported station and access-point concurrency.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum StaApCapability {
    /// Single card supports simultaneous STA + AP.
    SingleCardConcurrent,
    /// Requires two separate wireless interfaces.
    DualCard,
    /// STA + AP not supported.
    NotSupported,
    /// Unable to determine (macOS or detection failed).
    Unknown,
}

/// Current access-point operating mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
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

/// Installed network management support.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PlatformSupport {
    /// Full support (Linux with NetworkManager): interfaces, Wi-Fi, AP.
    Full,
    /// Partial support (macOS): interface configuration, Wi-Fi STA
    /// connect/disconnect/saved-profiles, but no AP management.
    Partial,
    /// Read-only: can enumerate and query but cannot configure anything.
    ReadOnly,
    /// Not available.
    Unavailable,
}

/// Current wireless scan outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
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

/// An interface address and its prefix.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct IpAddressView {
    /// Address.
    pub address: IpAddr,
    /// Prefix length.
    pub prefix_length: u8,
}

/// Current IPv4 addressing and DNS information.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct Ipv4Config<'a, Addresses> {
    /// Addresses.
    pub addresses: Addresses,
    /// Gateway.
    pub gateway: Option<IpAddr>,
    /// Dns.
    pub dns: &'a [IpAddr],
    /// DNS search domains configured on this interface.
    pub search_domains: &'a [String],
    /// Method.
    pub method: IpMethod,
}

/// Current IPv6 addressing and DNS information.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct Ipv6Config<'a, Addresses> {
    /// Addresses.
    pub addresses: Addresses,
    /// Gateway.
    pub gateway: Option<IpAddr>,
    /// Dns.
    pub dns: &'a [IpAddr],
    /// Method.
    pub method: IpMethod,
}

/// Current state of a native network interface.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct NetworkInterfaceSummary<'a, Ipv4, Ipv6> {
    /// System interface name (e.g. "eth0", "wlan0", "enp2s0").
    pub name: &'a str,
    /// Human-readable display name.
    pub display_name: Option<&'a str>,
    /// Kind.
    pub kind: InterfaceKind,
    /// Link state.
    pub link_state: LinkState,
    /// Mac address.
    pub mac_address: Option<&'a str>,
    /// Current IPv4 configuration when known.
    pub ipv4: Option<Ipv4>,
    /// Current IPv6 configuration when known.
    pub ipv6: Option<Ipv6>,
    /// Wi-Fi mode (if wireless).
    pub wifi_mode: Option<WifiMode>,
    /// Connected SSID (if Wi-Fi STA mode).
    pub connected_ssid: Option<&'a str>,
    /// AP SSID (if Wi-Fi AP mode).
    pub ap_ssid: Option<&'a str>,
    /// Signal strength in dBm (if Wi-Fi STA).
    pub signal_dbm: Option<i32>,
    /// Signal quality percentage [0-100].
    pub signal_quality: Option<u8>,
    /// Link speed in Mbps.
    pub speed_mbps: Option<u32>,
    /// Rx bytes since boot.
    pub rx_bytes: Option<DecimalU64>,
    /// Tx bytes since boot.
    pub tx_bytes: Option<DecimalU64>,
}

/// Interface state with its driver and packet counters.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct NetworkInterfaceDetail<'a, Summary> {
    /// Summary.
    #[serde(flatten)]
    pub summary: Summary,
    /// NetworkManager connection UUID (Linux only).
    pub nm_connection_uuid: Option<&'a str>,
    /// MTU.
    pub mtu: Option<u32>,
    /// Driver name.
    pub driver: Option<&'a str>,
    /// Firmware version.
    pub firmware_version: Option<&'a str>,
    /// Rx/Tx packet counters.
    pub rx_packets: Option<DecimalU64>,
    /// Tx packets.
    pub tx_packets: Option<DecimalU64>,
    /// Rx errors.
    pub rx_errors: Option<DecimalU64>,
    /// Tx errors.
    pub tx_errors: Option<DecimalU64>,
}

/// Visible access point reported during a wireless scan.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct WifiAccessPoint<'a> {
    /// SSID (may be empty for hidden networks).
    pub ssid: &'a str,
    /// BSSID (MAC of AP).
    pub bssid: &'a str,
    /// Security.
    pub security: WifiSecurity,
    /// Band.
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

/// A wireless scan and its platform diagnostic.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct WifiScanResult<'a, AccessPoints> {
    /// Visible Wi-Fi access points. Can be empty even when status is `ready`.
    pub access_points: AccessPoints,
    /// Diagnostic status describing whether scan support is currently usable.
    pub status: WifiScanStatus,
    /// Human-readable diagnostic hint for the frontend to display.
    pub message: Option<&'a str>,
}

/// Current station association and network observations.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct WifiStaStatus<'a> {
    /// Connected.
    pub connected: bool,
    /// Interface name.
    pub interface_name: Option<&'a str>,
    /// Ssid.
    pub ssid: Option<&'a str>,
    /// Bssid.
    pub bssid: Option<&'a str>,
    /// Security.
    pub security: Option<WifiSecurity>,
    /// Band.
    pub band: Option<WifiBand>,
    /// Channel.
    pub channel: Option<u32>,
    /// Frequency.
    pub frequency: Option<u32>,
    /// Signal dbm.
    pub signal_dbm: Option<i32>,
    /// Signal quality.
    pub signal_quality: Option<u8>,
    /// Ip address.
    pub ip_address: Option<IpAddr>,
    /// Gateway.
    pub gateway: Option<IpAddr>,
    /// Dns.
    pub dns: &'a [IpAddr],
    /// Speed mbps.
    pub speed_mbps: Option<u32>,
    /// Connected duration in seconds.
    pub connected_secs: Option<DecimalU64>,
}

/// A saved association profile without its credential.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct SavedWifiConnection<'a> {
    /// NetworkManager connection UUID (stable identifier).
    pub uuid: &'a str,
    /// SSID of the saved network.
    pub ssid: &'a str,
    /// Whether this connection is currently active.
    pub is_active: bool,
    /// Whether NetworkManager will auto-connect to this network.
    pub autoconnect: bool,
    /// Security type configured for this connection.
    pub security: WifiSecurity,
    /// IPv4 configuration (DHCP/Static/Disabled) saved in the profile.
    pub ip_config: IpConfigView<'a>,
    /// Unix timestamp (seconds) of the last successful connection, if known.
    pub last_connected: Option<DecimalU64>,
}

/// Management access and access-point effects of the requested association.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct WifiConnectPreflight<'a> {
    /// Target SSID the user wants to connect to.
    pub ssid: &'a str,
    /// Whether the AP hotspot is currently active and will be stopped to free the interface.
    pub ap_will_stop: bool,
    /// Whether the current management connection (the one serving this Web UI) will be lost.
    /// True when the user is connected via the AP hotspot and the AP will be stopped.
    pub connection_will_be_lost: bool,
    /// Whether the AP can be automatically restored on a virtual interface after
    /// the STA connection succeeds (probe detected concurrent STA+AP support).
    pub ap_can_restore: bool,
    /// Human-readable warnings for the frontend to display.
    pub warnings: &'a [String],
}

/// Current access-point state and station recovery status.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ApStatus<'a> {
    /// Active.
    pub active: bool,
    /// Interface name.
    pub interface_name: Option<&'a str>,
    /// Ssid.
    pub ssid: Option<&'a str>,
    /// Band.
    pub band: Option<WifiBand>,
    /// Channel.
    pub channel: Option<u32>,
    /// Frequency.
    pub frequency: Option<u32>,
    /// Security.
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
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub sta_restore_failed: bool,
}

/// Network operations available on the installed platform.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct NetworkCapabilities<'a, WirelessInterfaces> {
    /// Platform support level.
    pub platform: PlatformSupport,
    /// Operating system type.
    pub os: &'a str,
    /// Architecture.
    pub arch: &'a str,
    /// Whether NetworkManager is available.
    pub network_manager_available: bool,
    /// NetworkManager version (if available).
    pub network_manager_version: Option<&'a str>,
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
    pub wireless_interfaces: WirelessInterfaces,
}

/// Native capabilities of one wireless interface.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct WirelessInterfaceCapability<'a, Bands> {
    /// Name.
    pub name: &'a str,
    /// Phy.
    pub phy: &'a str,
    /// Supported modes: "managed", "AP", "monitor", etc.
    pub supported_modes: &'a [String],
    /// Whether this interface supports simultaneous STA + AP.
    pub supports_sta_ap_concurrent: bool,
    /// Supported bands.
    pub supported_bands: Bands,
    /// Current mode.
    pub current_mode: Option<WifiMode>,
}

/// Selected wired interface and available alternatives.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct WiredStatus<Interface, Interfaces> {
    /// Whether any wired interface was found.
    pub available: bool,
    /// The selected best interface (if available).
    pub interface: Option<Interface>,
    /// All ethernet interfaces (for advanced users / interface picker).
    pub all_interfaces: Interfaces,
}

/// Saved static configuration and its optional DNS overrides.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct StaticIpView<'a> {
    /// Address configured for the interface.
    pub ip_address: IpAddr,
    /// Configured prefix length.
    pub prefix_length: u8,
    /// Optional default gateway.
    pub gateway: Option<IpAddr>,
    /// Optional DNS servers.
    pub dns: Option<&'a [IpAddr]>,
    /// Saved DNS search list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search_domains: Option<&'a [String]>,
}

/// Saved addressing mode and its corresponding values.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum IpConfigView<'a> {
    /// Automatic addressing with optional overrides.
    Dhcp {
        /// Saved DNS servers.
        #[serde(skip_serializing_if = "Option::is_none")]
        dns: Option<&'a [IpAddr]>,
        /// Saved DNS search list.
        #[serde(skip_serializing_if = "Option::is_none")]
        search_domains: Option<&'a [String]>,
    },
    /// Manual address configuration.
    Static(StaticIpView<'a>),
    /// Address assignment is disabled.
    Disabled,
}
