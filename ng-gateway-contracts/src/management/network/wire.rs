//! Exercise the declared route bodies and observations through their actual serializers.

use super::{request, response as view};
use crate::management::{connection::DecimalU64, schema};
use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
use serde_json::{json, Value};
use std::{borrow::Cow, env, error::Error, net::IpAddr, path::Path};
use validator::Validate;

type Ipv4 = view::Ipv4Config<'static, Vec<view::IpAddressView>>;
type Ipv6 = view::Ipv6Config<'static, Vec<view::IpAddressView>>;
type Summary = view::NetworkInterfaceSummary<'static, Ipv4, Ipv6>;
type Detail = view::NetworkInterfaceDetail<'static, Summary>;
type Wireless = view::WirelessInterfaceCapability<'static, Vec<view::WifiBand>>;
type Capabilities = view::NetworkCapabilities<'static, Vec<Wireless>>;
type Scan = view::WifiScanResult<'static, Vec<view::WifiAccessPoint<'static>>>;
type Wired = view::WiredStatus<Summary, Vec<Summary>>;

struct NetworkRequest;

impl JsonSchema for NetworkRequest {
    fn schema_name() -> Cow<'static, str> {
        "NetworkRequest".into()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "anyOf": [
                generator.subschema_for::<request::ConfigureInterfaceRequest>(),
                generator.subschema_for::<request::WifiConnectRequest>(),
                generator.subschema_for::<request::WifiDisconnectRequest>(),
                generator.subschema_for::<request::ConfigureApRequest>(),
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
                generator.subschema_for::<view::WifiStaStatus<'static>>(),
                generator.subschema_for::<view::WifiConnectPreflight<'static>>(),
                generator.subschema_for::<Vec<view::SavedWifiConnection<'static>>>(),
                generator.subschema_for::<view::ApStatus<'static>>(),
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
        kind: view::InterfaceKind::Ethernet,
        link_state: view::LinkState::Up,
        mac_address: None,
        ipv4: Some(view::Ipv4Config {
            addresses: vec![view::IpAddressView {
                address,
                prefix_length: 24,
            }],
            gateway: None,
            dns: &[],
            search_domains: &[],
            method: view::IpMethod::Static,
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
        platform: view::PlatformSupport::ReadOnly,
        os: "fixture",
        arch: "fixture",
        network_manager_available: false,
        network_manager_version: None,
        can_configure_interfaces: false,
        can_scan_wifi: false,
        can_connect_wifi: false,
        can_manage_ap: false,
        ap_mode: view::ApMode::Unavailable,
        sta_ap_capability: view::StaApCapability::Unknown,
        wireless_interfaces: vec![Wireless {
            name: "test1",
            phy: "radio",
            supported_modes: &[],
            supports_sta_ap_concurrent: false,
            supported_bands: vec![view::WifiBand::Band2_4Ghz],
            current_mode: None,
        }],
    };
    let scan = Scan {
        access_points: vec![view::WifiAccessPoint {
            ssid: "management",
            bssid: "00:00:00:00:00:01",
            security: view::WifiSecurity::Wpa2Psk,
            band: view::WifiBand::Band2_4Ghz,
            channel: 1,
            frequency: 2412,
            signal_dbm: -69,
            signal_quality: 71,
            max_bitrate_kbps: None,
            is_connected: false,
        }],
        status: view::WifiScanStatus::Ready,
        message: None,
    };
    let access_point = view::ApStatus {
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
        ap_mode: view::ApMode::Unavailable,
        sta_will_disconnect: false,
        sta_restore_failed: true,
    };
    let preflight = view::WifiConnectPreflight {
        ssid: "management",
        ap_will_stop: true,
        connection_will_be_lost: false,
        ap_can_restore: true,
        warnings: &[],
    };
    let station = view::WifiStaStatus {
        connected: true,
        interface_name: Some("test1"),
        ssid: Some("management"),
        bssid: None,
        security: Some(view::WifiSecurity::Wpa2Psk),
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
    let profile = view::SavedWifiConnection {
        uuid: "profile",
        ssid: "management",
        is_active: true,
        autoconnect: true,
        security: view::WifiSecurity::Wpa2Psk,
        ip_config: view::IpConfigView::Static(view::StaticIpView {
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
    let ok: request::ConfigureInterfaceRequest = serde_json::from_value(json!({
        "ip_config":{"method":"static","ip_address":"192.0.2.20","prefix_length":24}
    }))?;
    ok.validate()?;
    let invalid: request::ConfigureInterfaceRequest = serde_json::from_value(json!({
        "ip_config":{"method":"static","ip_address":"192.0.2.20","prefix_length":0}
    }))?;
    assert!(invalid.validate().is_err());
    for old in [
        json!({"ipConfig":{"method":"dhcp"}}),
        json!({"ip_config":{"method":"disabled","dns":[]}}),
        json!({"ip_config":{"method":"dhcp","searchDomains":[]}}),
        json!({"ip_config":{"method":"static","ip_address":"fe80::1%test0","prefix_length":24}}),
    ] {
        assert!(serde_json::from_value::<request::ConfigureInterfaceRequest>(old).is_err());
    }
    assert!(serde_json::from_value::<request::WifiConnectRequest>(
        json!({"ssid":"management","interfaceName":"test1"})
    )
    .is_err());
    assert!(serde_json::from_value::<request::WifiDisconnectRequest>(
        json!({"disableAutoconnect":true})
    )
    .is_err());
    assert!(
        serde_json::from_value::<request::ConfigureApRequest>(json!({"countryCode":"US"})).is_err()
    );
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
