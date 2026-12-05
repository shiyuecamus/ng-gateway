//! Exercise the declared route bodies and observations through their actual serializers.

use crate::management::{
    connection::DecimalU64,
    network::{
        request::{
            ConfigureApRequest, ConfigureInterfaceRequest, WifiConnectRequest,
            WifiDisconnectRequest,
        },
        response::{
            ApMode, ApStatus, InterfaceKind, IpAddressView, IpConfigView, IpMethod, Ipv4Config,
            Ipv6Config, LinkState, NetworkCapabilities, NetworkInterfaceDetail,
            NetworkInterfaceSummary, PlatformSupport, SavedWifiConnection, StaApCapability,
            StaticIpView, WifiAccessPoint, WifiBand, WifiConnectPreflight, WifiScanResult,
            WifiScanStatus, WifiSecurity, WifiStaStatus, WiredStatus, WirelessInterfaceCapability,
        },
    },
    schema,
};
use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
use serde_json::{json, Value};
use std::{borrow::Cow, env, error::Error, net::IpAddr, path::Path};
use validator::Validate;

type Ipv4 = Ipv4Config<'static, Vec<IpAddressView>>;
type Ipv6 = Ipv6Config<'static, Vec<IpAddressView>>;
type Summary = NetworkInterfaceSummary<'static, Ipv4, Ipv6>;
type Detail = NetworkInterfaceDetail<'static, Summary>;
type Wireless = WirelessInterfaceCapability<'static, Vec<WifiBand>>;
type Capabilities = NetworkCapabilities<'static, Vec<Wireless>>;
type Scan = WifiScanResult<'static, Vec<WifiAccessPoint<'static>>>;
type Wired = WiredStatus<Summary, Vec<Summary>>;

struct NetworkRequest;

impl JsonSchema for NetworkRequest {
    fn schema_name() -> Cow<'static, str> {
        "NetworkRequest".into()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "anyOf": [
                generator.subschema_for::<ConfigureInterfaceRequest>(),
                generator.subschema_for::<WifiConnectRequest>(),
                generator.subschema_for::<WifiDisconnectRequest>(),
                generator.subschema_for::<ConfigureApRequest>(),
            ]
        })
    }
}

struct NetworkView;

impl JsonSchema for NetworkView {
    fn schema_name() -> Cow<'static, str> {
        "NetworkView".into()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "anyOf": [
                generator.subschema_for::<Vec<Summary>>(),
                generator.subschema_for::<Detail>(),
                generator.subschema_for::<Capabilities>(),
                generator.subschema_for::<Wired>(),
                generator.subschema_for::<Scan>(),
                generator.subschema_for::<WifiStaStatus<'static>>(),
                generator.subschema_for::<WifiConnectPreflight<'static>>(),
                generator.subschema_for::<Vec<SavedWifiConnection<'static>>>(),
                generator.subschema_for::<ApStatus<'static>>(),
                {"type": "boolean"},
            ],
        })
    }
}

/// Preserve the exact positions currently admitted by the native object decoder.
fn allow_positions(input: &mut Value) -> Result<(), Box<dyn Error>> {
    for (name, fields, minimum) in [
        ("ConfigureInterfaceRequest", &["ip_config"][..], 1),
        (
            "WifiConnectRequest",
            &[
                "ssid",
                "password",
                "bssid",
                "hidden",
                "interface_name",
                "ip_config",
            ][..],
            6,
        ),
        (
            "WifiDisconnectRequest",
            &["interface_name", "disable_autoconnect"][..],
            1,
        ),
        (
            "ConfigureApRequest",
            &["ssid", "password", "channel", "country_code", "restart"][..],
            5,
        ),
    ] {
        let root = input["$defs"]
            .get_mut(name)
            .ok_or("missing network body schema")?;
        schema::allow_positional(root, fields, minimum)?;
    }
    Ok(())
}

fn interface(address: IpAddr) -> Summary {
    Summary {
        name: "test0",
        display_name: Some("Meter interface"),
        kind: InterfaceKind::Ethernet,
        link_state: LinkState::Up,
        mac_address: None,
        ipv4: Some(Ipv4Config {
            addresses: vec![IpAddressView {
                address,
                prefix_length: 24,
            }],
            gateway: None,
            dns: &[],
            search_domains: &[],
            method: IpMethod::Static,
        }),
        ipv6: None,
        wifi_mode: None,
        connected_ssid: None,
        ap_ssid: None,
        signal_dbm: None,
        signal_quality: None,
        speed_mbps: Some(1000),
        rx_bytes: Some(DecimalU64(u64::MAX)),
        tx_bytes: Some(DecimalU64(9_007_199_254_740_993)),
    }
}

fn observations() -> Result<Value, Box<dyn Error>> {
    let address = "192.0.2.20".parse()?;
    let detail = Detail {
        summary: interface(address),
        nm_connection_uuid: None,
        mtu: Some(1500),
        driver: None,
        firmware_version: None,
        rx_packets: Some(DecimalU64(u64::MAX)),
        tx_packets: None,
        rx_errors: None,
        tx_errors: Some(DecimalU64(0)),
    };
    let capabilities = Capabilities {
        platform: PlatformSupport::ReadOnly,
        os: "fixture",
        arch: "fixture",
        network_manager_available: false,
        network_manager_version: None,
        can_configure_interfaces: false,
        can_scan_wifi: false,
        can_connect_wifi: false,
        can_manage_ap: false,
        ap_mode: ApMode::Unavailable,
        sta_ap_capability: StaApCapability::Unknown,
        wireless_interfaces: vec![Wireless {
            name: "test1",
            phy: "radio",
            supported_modes: &[],
            supports_sta_ap_concurrent: false,
            supported_bands: vec![WifiBand::Band2_4Ghz],
            current_mode: None,
        }],
    };
    let scan = Scan {
        access_points: vec![WifiAccessPoint {
            ssid: "management",
            bssid: "00:00:00:00:00:01",
            security: WifiSecurity::Wpa2Psk,
            band: WifiBand::Band2_4Ghz,
            channel: 1,
            frequency: 2412,
            signal_dbm: -69,
            signal_quality: 71,
            max_bitrate_kbps: None,
            is_connected: false,
        }],
        status: WifiScanStatus::Ready,
        message: None,
    };
    let access_point = ApStatus {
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
        sta_restore_failed: true,
    };
    let preflight = WifiConnectPreflight {
        ssid: "management",
        ap_will_stop: true,
        connection_will_be_lost: false,
        ap_can_restore: true,
        warnings: &[],
    };
    let station = WifiStaStatus {
        connected: true,
        interface_name: Some("test1"),
        ssid: Some("management"),
        bssid: None,
        security: Some(WifiSecurity::Wpa2Psk),
        band: None,
        channel: None,
        frequency: None,
        signal_dbm: Some(-69),
        signal_quality: Some(71),
        ip_address: Some(address),
        gateway: None,
        dns: &[],
        speed_mbps: None,
        connected_secs: Some(DecimalU64(u64::MAX)),
    };
    let profile = SavedWifiConnection {
        uuid: "profile",
        ssid: "management",
        is_active: true,
        autoconnect: true,
        security: WifiSecurity::Wpa2Psk,
        ip_config: IpConfigView::Static(StaticIpView {
            ip_address: address,
            prefix_length: 24,
            gateway: None,
            dns: None,
            search_domains: None,
        }),
        last_connected: Some(DecimalU64(9_007_199_254_740_993)),
    };
    Ok(json!({
        "interfaces": serde_json::to_value([interface(address)])?,
        "detail": serde_json::to_value(detail)?,
        "capabilities": serde_json::to_value(capabilities)?,
        "wired": serde_json::to_value(Wired { available: true, interface: Some(interface(address)), all_interfaces: vec![interface(address)] })?,
        "scan": serde_json::to_value(scan)?,
        "station": serde_json::to_value(station)?,
        "profile": serde_json::to_value([profile])?,
        "preflight": serde_json::to_value(preflight)?,
        "ap": serde_json::to_value(access_point)?,
        "changed": true,
    }))
}

fn named_network_commands() -> Result<(), Box<dyn Error>> {
    let ok: ConfigureInterfaceRequest = serde_json::from_value(json!({
        "ip_config":{"method":"static","ip_address":"192.0.2.20","prefix_length":24}
    }))?;
    ok.validate()?;
    let invalid: ConfigureInterfaceRequest = serde_json::from_value(json!({
        "ip_config":{"method":"static","ip_address":"192.0.2.20","prefix_length":0}
    }))?;
    assert!(invalid.validate().is_err());
    for old in [
        json!({"ipConfig":{"method":"dhcp"}}),
        json!({"ip_config":{"method":"disabled","dns":[]}}),
        json!({"ip_config":{"method":"dhcp","searchDomains":[]}}),
        json!({"ip_config":{"method":"static","ip_address":"fe80::1%test0","prefix_length":24}}),
    ] {
        assert!(serde_json::from_value::<ConfigureInterfaceRequest>(old).is_err());
    }
    assert!(serde_json::from_value::<WifiConnectRequest>(
        json!({"ssid":"management","interfaceName":"test1"})
    )
    .is_err());
    assert!(
        serde_json::from_value::<WifiDisconnectRequest>(json!({"disableAutoconnect":true}))
            .is_err()
    );
    assert!(serde_json::from_value::<ConfigureApRequest>(json!({"countryCode":"US"})).is_err());
    Ok(())
}

#[test]
fn network_matches_wire() -> Result<(), Box<dyn Error>> {
    named_network_commands()?;
    let result = observations()?;
    assert_eq!(result["detail"]["rx_packets"], u64::MAX.to_string());
    assert_eq!(result["interfaces"][0]["tx_bytes"], "9007199254740993");
    assert_eq!(result["station"]["connected_secs"], u64::MAX.to_string());
    assert_eq!(
        result["profile"][0]["ip_config"]["ip_address"],
        "192.0.2.20"
    );
    assert_eq!(result["ap"]["sta_restore_failed"], true);
    assert!(result["profile"][0].get("password").is_none());
    let (mut input, mut output) = schema::roots::<NetworkRequest, NetworkView>()?;
    allow_positions(&mut input)?;
    input["title"] = json!("NetworkRequest");
    output["title"] = json!("NetworkView");
    if let Some(path) = env::var_os("NG_GATEWAY_NETWORK_CONFIGURATION_SCHEMA_OUTPUT") {
        schema::write(Path::new(&path), &input, &output, &result)?;
    }
    Ok(())
}
