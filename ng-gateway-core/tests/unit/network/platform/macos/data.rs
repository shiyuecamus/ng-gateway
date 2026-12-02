//! Actual DTO projection, receiving refusal and native text lifetime regressions.

use super::{
    super::{received_cf_text, received_ns_text},
    *,
};
use ng_gateway_domain::error::network::NetworkAdmissionError;
use ng_gateway_runtime::admission::ByteBudget;
use objc2_foundation::NSString;
use system_configuration::core_foundation::string::CFString;

/// Native/user service labels retain the original lowercase-and-contains classification.
#[test]
fn unicode_hardware_keywords_keep_original_classification_without_a_copy() {
    for label in [
        "Wi-Fi",
        "本地 WIFI",
        "WiFİ",
        "USB Ethernet",
        "Thunderbolt",
        "无线网络",
        "USB🦀",
        "AIRPORT",
    ] {
        for keywords in [super::super::WIFI_KEYWORDS, super::super::ETHERNET_KEYWORDS] {
            assert_eq!(
                super::super::str_contains_any(label, keywords),
                keywords
                    .iter()
                    .any(|keyword| label.to_lowercase().contains(keyword)),
                "{label}"
            );
        }
    }
}

/// Multiple addresses, native-service classification and existing filtering survive projection.
#[test]
fn complete_interface_fields_and_all_address_rows_survive_receiving(
) -> Result<(), Box<dyn std::error::Error>> {
    let original = ByteBudget::try_new(64 * 1024)?;
    let baseline = original.used_bytes();
    let receiving = crate::request_input_fixture::input(&original, || ())?;
    let mut rows = InterfaceRows::new(&receiving, 3)?;
    let mut services = BTreeMap::new();
    services.insert(
        "en20".to_owned(),
        MacosServiceInfo {
            service_name: "本地 USB Ethernet".to_owned(),
            hardware_port: Some("Ethernet".to_owned()),
        },
    );
    for interface in [
        Interface {
            index: 1,
            name: "lo0",
            mac: None,
        },
        Interface {
            index: 20,
            name: "en20",
            mac: Some([2, 0, 0, 0, 0, 20]),
        },
        Interface {
            index: 21,
            name: "en21",
            mac: None,
        },
    ] {
        rows.push_interface(interface, &services, &HashSet::from(["en21".to_owned()]))?;
    }
    for (index, ip, mask) in [
        (1, "127.0.0.1", Some("255.0.0.0")),
        (20, "192.0.2.20", Some("255.255.255.0")),
        (20, "198.51.100.20", None),
        (20, "2001:db8::20", Some("ffff:ffff:ffff:ffff::")),
        (20, "fe80::20", None),
    ] {
        rows.push_address(Address {
            index,
            ip: ip.parse()?,
            netmask: mask.map(str::parse).transpose()?,
        })?;
    }
    let values = rows.finish()?;
    assert_eq!(values.len(), 2);
    let wired = &values[0];
    assert_eq!(wired.name, "en20");
    assert_eq!(wired.display_name.as_deref(), Some("本地 USB Ethernet"));
    assert_eq!(wired.kind, InterfaceKind::Ethernet);
    assert_eq!(wired.link_state, LinkState::Up);
    assert_eq!(wired.mac_address.as_deref(), Some("02:00:00:00:00:14"));
    let ipv4 = wired.ipv4.as_ref().ok_or("IPv4 omitted")?;
    assert_eq!(ipv4.addresses.len(), 2);
    assert_eq!(ipv4.addresses[0].prefix_length, 24);
    assert_eq!(ipv4.addresses[1].prefix_length, 24);
    assert_eq!(ipv4.method, IpMethod::Dhcp);
    let ipv6 = wired.ipv6.as_ref().ok_or("IPv6 omitted")?;
    assert_eq!(ipv6.addresses.len(), 2);
    assert!(ipv6
        .addresses
        .iter()
        .all(|address| address.prefix_length == 64));
    assert_eq!(values[1].kind, InterfaceKind::Wifi);
    assert_eq!(values[1].wifi_mode, Some(WifiMode::Station));
    assert_eq!(values[1].link_state, LinkState::Down);
    assert!(values[1].mac_address.is_none());
    assert!(original.used_bytes() > baseline);
    drop(values);
    drop(receiving);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

/// Both initial rows and later address growth reject pressure before publishing partial output.
#[test]
fn dto_refusal_recovers_same_domain_and_retains_existing_address_backing(
) -> Result<(), Box<dyn std::error::Error>> {
    let original = ByteBudget::try_new(64 * 1024)?;
    let baseline = original.used_bytes();
    let receiving = crate::request_input_fixture::input(&original, || ())?;
    let pressure = original
        .reserve(original.limit() - original.used_bytes())
        .ok_or_else(|| io::Error::from(io::ErrorKind::OutOfMemory))?;
    assert!(matches!(
        InterfaceRows::new(&receiving, 1),
        Err(ng_gateway_domain::error::NGError::NetworkAdmission(
            NetworkAdmissionError::Capacity(_)
        ))
    ));
    drop(pressure);
    let mut rows = InterfaceRows::new(&receiving, 1)?;
    rows.push_interface(
        Interface {
            index: 20,
            name: "en20",
            mac: None,
        },
        &BTreeMap::new(),
        &HashSet::new(),
    )?;
    let address = Address {
        index: 20,
        ip: "192.0.2.20".parse()?,
        netmask: None,
    };
    for _ in 0..4 {
        rows.push_address(address)?;
    }
    let pressure = original
        .reserve(original.limit() - original.used_bytes())
        .ok_or_else(|| io::Error::from(io::ErrorKind::OutOfMemory))?;
    let used = original.used_bytes();
    assert!(matches!(
        rows.push_address(address),
        Err(ng_gateway_domain::error::NGError::NetworkAdmission(
            NetworkAdmissionError::Capacity(_)
        ))
    ));
    assert_eq!(rows.rows[0].ipv4.len(), 4);
    assert_eq!(original.used_bytes(), used);
    drop(pressure);
    rows.push_address(address)?;
    let values = rows.finish()?;
    assert_eq!(
        values[0]
            .ipv4
            .as_ref()
            .ok_or("IPv4 omitted")?
            .addresses
            .len(),
        5
    );
    drop(values);
    drop(receiving);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

/// Direct CF/NSString copying preserves complete UTF-8, embedded NUL and receiver-owned credit.
#[test]
fn native_text_copies_admit_before_growth_and_transfer_the_actual_utf8_backing(
) -> Result<(), Box<dyn std::error::Error>> {
    let original = ByteBudget::try_new(64 * 1024)?;
    let baseline = original.used_bytes();
    for text in ["", "en0", "本地 Wi-Fi 🦀", "before\0after"] {
        let receiving = crate::request_input_fixture::input(&original, || ())?;
        let cf = CFString::new(text);
        let ns = NSString::from_str(text);
        assert_eq!(received_cf_text(&receiving, &cf)?, text);
        assert_eq!(received_ns_text(&receiving, &ns)?, text);
        if !text.is_empty() {
            let pressure = original
                .reserve(original.limit() - original.used_bytes())
                .ok_or_else(|| io::Error::from(io::ErrorKind::OutOfMemory))?;
            assert!(matches!(
                received_cf_text(&receiving, &cf),
                Err(ng_gateway_domain::error::NGError::NetworkAdmission(
                    NetworkAdmissionError::Capacity(_)
                ))
            ));
            assert!(matches!(
                received_ns_text(&receiving, &ns),
                Err(ng_gateway_domain::error::NGError::NetworkAdmission(
                    NetworkAdmissionError::Capacity(_)
                ))
            ));
            drop(pressure);
            assert_eq!(received_cf_text(&receiving, &cf)?, text);
        }
        drop(receiving);
        assert_eq!(original.used_bytes(), baseline);
    }
    Ok(())
}
