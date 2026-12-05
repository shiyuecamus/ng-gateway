//! Serialize admitted network observations without copying their retained rows or strings.

use model::{
    ApMode, ApStatus, InterfaceKind, IpConfig, IpMethod, Ipv4AddressInfo, Ipv4Config,
    Ipv6AddressInfo, Ipv6Config, LinkState, NetworkCapabilities, NetworkInterfaceDetail,
    NetworkInterfaceSummary, PlatformSupport, SavedWifiConnection, StaApCapability,
    WifiAccessPoint, WifiBand, WifiConnectPreflight, WifiMode, WifiScanResult, WifiScanStatus,
    WifiSecurity, WifiStaStatus, WiredStatus, WirelessInterfaceCapability,
};
use ng_gateway_contracts::management::{connection::DecimalU64, network::response as wire};
use ng_gateway_domain::domain::network as model;
use serde::{ser::SerializeSeq, Serialize, Serializer};
use wire::{
    ApMode as WireApMode, ApStatus as WireApStatus, InterfaceKind as WireInterfaceKind,
    IpAddressView, IpConfigView, IpMethod as WireIpMethod, Ipv4Config as WireIpv4Config,
    Ipv6Config as WireIpv6Config, LinkState as WireLinkState,
    NetworkCapabilities as WireNetworkCapabilities,
    NetworkInterfaceDetail as WireNetworkInterfaceDetail,
    NetworkInterfaceSummary as WireNetworkInterfaceSummary, PlatformSupport as WirePlatformSupport,
    SavedWifiConnection as WireSavedWifiConnection, StaApCapability as WireStaApCapability,
    StaticIpView, WifiAccessPoint as WireWifiAccessPoint, WifiBand as WireWifiBand,
    WifiConnectPreflight as WireWifiConnectPreflight, WifiMode as WireWifiMode,
    WifiScanResult as WireWifiScanResult, WifiScanStatus as WireWifiScanStatus,
    WifiSecurity as WireWifiSecurity, WifiStaStatus as WireWifiStaStatus,
    WiredStatus as WireWiredStatus, WirelessInterfaceCapability as WireWirelessInterfaceCapability,
};

/// Own the observation until transport has serialized its private view.
pub(super) struct NetworkBody<T>(pub T);

impl<T: Project> Serialize for NetworkBody<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.project().serialize(serializer)
    }
}

trait Project {
    type View<'a>: Serialize
    where
        Self: 'a;

    fn project(&self) -> Self::View<'_>;
}

/// Borrow the retained rows and emit them one at a time to the response writer.
struct Rows<'a, T>(&'a [T]);

impl<T: Project> Serialize for Rows<'_, T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut sequence = serializer.serialize_seq(Some(self.0.len()))?;
        for row in self.0 {
            sequence.serialize_element(&row.project())?;
        }
        sequence.end()
    }
}

impl<T: Project> Project for Vec<T> {
    type View<'a>
        = Rows<'a, T>
    where
        T: 'a;

    fn project(&self) -> Self::View<'_> {
        Rows(self)
    }
}

impl Project for InterfaceKind {
    type View<'a> = WireInterfaceKind;

    fn project(&self) -> Self::View<'_> {
        match self {
            Self::Ethernet => WireInterfaceKind::Ethernet,
            Self::Wifi => WireInterfaceKind::Wifi,
            Self::Loopback => WireInterfaceKind::Loopback,
            Self::Bridge => WireInterfaceKind::Bridge,
            Self::Vlan => WireInterfaceKind::Vlan,
            Self::Virtual => WireInterfaceKind::Virtual,
            Self::Unknown => WireInterfaceKind::Unknown,
        }
    }
}

impl Project for IpMethod {
    type View<'a> = WireIpMethod;

    fn project(&self) -> Self::View<'_> {
        match self {
            Self::Dhcp => WireIpMethod::Dhcp,
            Self::Static => WireIpMethod::Static,
            Self::Disabled => WireIpMethod::Disabled,
        }
    }
}

impl Project for LinkState {
    type View<'a> = WireLinkState;

    fn project(&self) -> Self::View<'_> {
        match self {
            Self::Up => WireLinkState::Up,
            Self::Down => WireLinkState::Down,
            Self::Dormant => WireLinkState::Dormant,
            Self::Unknown => WireLinkState::Unknown,
        }
    }
}

impl Project for WifiSecurity {
    type View<'a> = WireWifiSecurity;

    fn project(&self) -> Self::View<'_> {
        match self {
            Self::Open => WireWifiSecurity::Open,
            Self::Wep => WireWifiSecurity::Wep,
            Self::WpaPsk => WireWifiSecurity::WpaPsk,
            Self::Wpa2Psk => WireWifiSecurity::Wpa2Psk,
            Self::Wpa3Sae => WireWifiSecurity::Wpa3Sae,
            Self::WpaEnterprise => WireWifiSecurity::WpaEnterprise,
            Self::Wpa2Enterprise => WireWifiSecurity::Wpa2Enterprise,
            Self::Unknown => WireWifiSecurity::Unknown,
        }
    }
}

impl Project for WifiBand {
    type View<'a> = WireWifiBand;

    fn project(&self) -> Self::View<'_> {
        match self {
            Self::Band2_4Ghz => WireWifiBand::Band2_4Ghz,
            Self::Band5Ghz => WireWifiBand::Band5Ghz,
            Self::Band6Ghz => WireWifiBand::Band6Ghz,
            Self::Unknown => WireWifiBand::Unknown,
        }
    }
}

impl Project for WifiMode {
    type View<'a> = WireWifiMode;

    fn project(&self) -> Self::View<'_> {
        match self {
            Self::Station => WireWifiMode::Station,
            Self::Ap => WireWifiMode::Ap,
            Self::AdHoc => WireWifiMode::AdHoc,
            Self::Unknown => WireWifiMode::Unknown,
        }
    }
}

impl Project for StaApCapability {
    type View<'a> = WireStaApCapability;

    fn project(&self) -> Self::View<'_> {
        match self {
            Self::SingleCardConcurrent => WireStaApCapability::SingleCardConcurrent,
            Self::DualCard => WireStaApCapability::DualCard,
            Self::NotSupported => WireStaApCapability::NotSupported,
            Self::Unknown => WireStaApCapability::Unknown,
        }
    }
}

impl Project for ApMode {
    type View<'a> = WireApMode;

    fn project(&self) -> Self::View<'_> {
        match self {
            Self::Concurrent => WireApMode::Concurrent,
            Self::DedicatedCard => WireApMode::DedicatedCard,
            Self::Exclusive => WireApMode::Exclusive,
            Self::Unavailable => WireApMode::Unavailable,
        }
    }
}

impl Project for PlatformSupport {
    type View<'a> = WirePlatformSupport;

    fn project(&self) -> Self::View<'_> {
        match self {
            Self::Full => WirePlatformSupport::Full,
            Self::Partial => WirePlatformSupport::Partial,
            Self::ReadOnly => WirePlatformSupport::ReadOnly,
            Self::Unavailable => WirePlatformSupport::Unavailable,
        }
    }
}

impl Project for WifiScanStatus {
    type View<'a> = WireWifiScanStatus;

    fn project(&self) -> Self::View<'_> {
        match self {
            Self::Ready => WireWifiScanStatus::Ready,
            Self::PermissionRequired => WireWifiScanStatus::PermissionRequired,
            Self::PlatformRestricted => WireWifiScanStatus::PlatformRestricted,
            Self::UnsupportedContext => WireWifiScanStatus::UnsupportedContext,
            Self::Failed => WireWifiScanStatus::Failed,
        }
    }
}

impl Project for Ipv4AddressInfo {
    type View<'a> = IpAddressView;

    fn project(&self) -> Self::View<'_> {
        IpAddressView {
            address: self.address,
            prefix_length: self.prefix_length,
        }
    }
}

impl Project for Ipv6AddressInfo {
    type View<'a> = IpAddressView;

    fn project(&self) -> Self::View<'_> {
        IpAddressView {
            address: self.address,
            prefix_length: self.prefix_length,
        }
    }
}

impl Project for Ipv4Config {
    type View<'a> = WireIpv4Config<'a, Rows<'a, Ipv4AddressInfo>>;

    fn project(&self) -> Self::View<'_> {
        WireIpv4Config {
            addresses: self.addresses.project(),
            gateway: self.gateway,
            dns: self.dns.as_slice(),
            search_domains: self.search_domains.as_slice(),
            method: self.method.project(),
        }
    }
}

impl Project for Ipv6Config {
    type View<'a> = WireIpv6Config<'a, Rows<'a, Ipv6AddressInfo>>;

    fn project(&self) -> Self::View<'_> {
        WireIpv6Config {
            addresses: self.addresses.project(),
            gateway: self.gateway,
            dns: self.dns.as_slice(),
            method: self.method.project(),
        }
    }
}

impl Project for NetworkInterfaceSummary {
    type View<'a> = WireNetworkInterfaceSummary<
        'a,
        <Ipv4Config as Project>::View<'a>,
        <Ipv6Config as Project>::View<'a>,
    >;

    fn project(&self) -> Self::View<'_> {
        WireNetworkInterfaceSummary {
            name: &self.name,
            display_name: self.display_name.as_deref(),
            kind: self.kind.project(),
            link_state: self.link_state.project(),
            mac_address: self.mac_address.as_deref(),
            ipv4: self.ipv4.as_ref().map(Project::project),
            ipv6: self.ipv6.as_ref().map(Project::project),
            wifi_mode: self.wifi_mode.as_ref().map(Project::project),
            connected_ssid: self.connected_ssid.as_deref(),
            ap_ssid: self.ap_ssid.as_deref(),
            signal_dbm: self.signal_dbm,
            signal_quality: self.signal_quality,
            speed_mbps: self.speed_mbps,
            rx_bytes: self.rx_bytes.map(DecimalU64),
            tx_bytes: self.tx_bytes.map(DecimalU64),
        }
    }
}

impl Project for NetworkInterfaceDetail {
    type View<'a> = WireNetworkInterfaceDetail<'a, <NetworkInterfaceSummary as Project>::View<'a>>;

    fn project(&self) -> Self::View<'_> {
        WireNetworkInterfaceDetail {
            summary: self.summary.project(),
            nm_connection_uuid: self.nm_connection_uuid.as_deref(),
            mtu: self.mtu,
            driver: self.driver.as_deref(),
            firmware_version: self.firmware_version.as_deref(),
            rx_packets: self.rx_packets.map(DecimalU64),
            tx_packets: self.tx_packets.map(DecimalU64),
            rx_errors: self.rx_errors.map(DecimalU64),
            tx_errors: self.tx_errors.map(DecimalU64),
        }
    }
}

impl Project for WifiAccessPoint {
    type View<'a> = WireWifiAccessPoint<'a>;

    fn project(&self) -> Self::View<'_> {
        WireWifiAccessPoint {
            ssid: &self.ssid,
            bssid: &self.bssid,
            security: self.security.project(),
            band: self.band.project(),
            channel: self.channel,
            frequency: self.frequency,
            signal_dbm: self.signal_dbm,
            signal_quality: self.signal_quality,
            max_bitrate_kbps: self.max_bitrate_kbps,
            is_connected: self.is_connected,
        }
    }
}

impl Project for WifiScanResult {
    type View<'a> = WireWifiScanResult<'a, Rows<'a, WifiAccessPoint>>;

    fn project(&self) -> Self::View<'_> {
        WireWifiScanResult {
            access_points: self.access_points.project(),
            status: self.status.project(),
            message: self.message.as_deref(),
        }
    }
}

impl Project for WifiStaStatus {
    type View<'a> = WireWifiStaStatus<'a>;

    fn project(&self) -> Self::View<'_> {
        WireWifiStaStatus {
            connected: self.connected,
            interface_name: self.interface_name.as_deref(),
            ssid: self.ssid.as_deref(),
            bssid: self.bssid.as_deref(),
            security: self.security.as_ref().map(Project::project),
            band: self.band.as_ref().map(Project::project),
            channel: self.channel,
            frequency: self.frequency,
            signal_dbm: self.signal_dbm,
            signal_quality: self.signal_quality,
            ip_address: self.ip_address,
            gateway: self.gateway,
            dns: self.dns.as_slice(),
            speed_mbps: self.speed_mbps,
            connected_secs: self.connected_secs.map(DecimalU64),
        }
    }
}

impl Project for SavedWifiConnection {
    type View<'a> = WireSavedWifiConnection<'a>;

    fn project(&self) -> Self::View<'_> {
        WireSavedWifiConnection {
            uuid: &self.uuid,
            ssid: &self.ssid,
            is_active: self.is_active,
            autoconnect: self.autoconnect,
            security: self.security.project(),
            ip_config: self.ip_config.project(),
            last_connected: self.last_connected.map(DecimalU64),
        }
    }
}

impl Project for WifiConnectPreflight {
    type View<'a> = WireWifiConnectPreflight<'a>;

    fn project(&self) -> Self::View<'_> {
        WireWifiConnectPreflight {
            ssid: &self.ssid,
            ap_will_stop: self.ap_will_stop,
            connection_will_be_lost: self.connection_will_be_lost,
            ap_can_restore: self.ap_can_restore,
            warnings: self.warnings.as_slice(),
        }
    }
}

impl Project for ApStatus {
    type View<'a> = WireApStatus<'a>;

    fn project(&self) -> Self::View<'_> {
        WireApStatus {
            active: self.active,
            interface_name: self.interface_name.as_deref(),
            ssid: self.ssid.as_deref(),
            band: self.band.as_ref().map(Project::project),
            channel: self.channel,
            frequency: self.frequency,
            security: self.security.as_ref().map(Project::project),
            connected_clients: self.connected_clients,
            ip_address: self.ip_address,
            prefix_length: self.prefix_length,
            ap_mode: self.ap_mode.project(),
            sta_will_disconnect: self.sta_will_disconnect,
            sta_restore_failed: self.sta_restore_failed,
        }
    }
}

impl Project for NetworkCapabilities {
    type View<'a> = WireNetworkCapabilities<'a, Rows<'a, WirelessInterfaceCapability>>;

    fn project(&self) -> Self::View<'_> {
        WireNetworkCapabilities {
            platform: self.platform.project(),
            os: &self.os,
            arch: &self.arch,
            network_manager_available: self.network_manager_available,
            network_manager_version: self.network_manager_version.as_deref(),
            can_configure_interfaces: self.can_configure_interfaces,
            can_scan_wifi: self.can_scan_wifi,
            can_connect_wifi: self.can_connect_wifi,
            can_manage_ap: self.can_manage_ap,
            ap_mode: self.ap_mode.project(),
            sta_ap_capability: self.sta_ap_capability.project(),
            wireless_interfaces: self.wireless_interfaces.project(),
        }
    }
}

impl Project for WirelessInterfaceCapability {
    type View<'a> = WireWirelessInterfaceCapability<'a, Rows<'a, WifiBand>>;

    fn project(&self) -> Self::View<'_> {
        WireWirelessInterfaceCapability {
            name: &self.name,
            phy: &self.phy,
            supported_modes: self.supported_modes.as_slice(),
            supports_sta_ap_concurrent: self.supports_sta_ap_concurrent,
            supported_bands: self.supported_bands.project(),
            current_mode: self.current_mode.as_ref().map(Project::project),
        }
    }
}

impl Project for WiredStatus {
    type View<'a> = WireWiredStatus<
        <NetworkInterfaceSummary as Project>::View<'a>,
        Rows<'a, NetworkInterfaceSummary>,
    >;

    fn project(&self) -> Self::View<'_> {
        WireWiredStatus {
            available: self.available,
            interface: self.interface.as_ref().map(Project::project),
            all_interfaces: self.all_interfaces.project(),
        }
    }
}

impl Project for IpConfig {
    type View<'a> = IpConfigView<'a>;

    fn project(&self) -> Self::View<'_> {
        match self {
            Self::Dhcp {
                dns,
                search_domains,
            } => IpConfigView::Dhcp {
                dns: dns.as_deref(),
                search_domains: search_domains.as_deref(),
            },
            Self::Static { config } => IpConfigView::Static(StaticIpView {
                ip_address: config.ip_address,
                prefix_length: config.prefix_length,
                gateway: config.gateway,
                dns: config.dns.as_deref(),
                search_domains: config.search_domains.as_deref(),
            }),
            Self::Disabled => IpConfigView::Disabled,
        }
    }
}
