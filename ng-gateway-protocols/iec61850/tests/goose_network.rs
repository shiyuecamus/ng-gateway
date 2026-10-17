use ng_proto_iec61850::{
    engineering::{AddressParameter, GooseAddress},
    error::ProtocolError,
};
use std::error::Error;

type TestResult = Result<(), Box<dyn Error>>;
fn address(parameters: &[(&str, &str)]) -> GooseAddress {
    GooseAddress {
        access_point: "AP".into(),
        subnetwork: "LAN".into(),
        parameters: parameters
            .iter()
            .map(|(kind, value)| AddressParameter {
                kind: (*kind).into(),
                value: (*value).into(),
            })
            .collect(),
        minimum_time_ms: None,
        maximum_time_ms: None,
    }
}
#[test]
fn exact_parameters_preserve_absence_vlan_zero_and_vendor_originals() -> TestResult {
    let value = address(&[
        ("MAC-Address", "01-0C-CD-01-00-01"),
        ("APPID", "8001"),
        ("VLAN-ID", "000"),
        ("VLAN-PRIORITY", "4"),
        ("Vendor-Data", "original"),
    ]);
    let (network, work) = value.network(4096, &mut || Ok(()))?;
    assert_eq!(network.destination, Some([1, 12, 205, 1, 0, 1]));
    assert_eq!(network.app_id, Some(0x8001));
    assert_eq!(network.vlan_id, Some(0));
    assert_eq!(network.vlan_priority, Some(4));
    assert_eq!(value.parameters[4].value.as_ref(), "original");
    assert!(work > 0);
    let (absent, _) = address(&[]).network(1, &mut || Ok(()))?;
    assert_eq!(absent.destination, None);
    assert_eq!(absent.app_id, None);
    assert_eq!(absent.vlan_id, None);
    assert_eq!(absent.vlan_priority, None);
    Ok(())
}
#[test]
fn aliases_reserved_values_and_duplicate_fields_are_rejected() -> TestResult {
    for (kind, value) in [
        ("MAC-Address", "01:0C:CD:01:00:01"),
        ("MAC-Address", "01-0c-CD-01-00-01"),
        ("MAC-Address", "02-0C-CD-01-00-01"),
        ("MAC-Address", "FF-FF-FF-FF-FF-FF"),
        ("APPID", "0x01"),
        ("APPID", "800a"),
        ("VLAN-ID", "FFF"),
        ("VLAN-ID", "0000"),
        ("VLAN-PRIORITY", "8"),
        ("VLAN-PRIORITY", "04"),
    ] {
        assert!(
            matches!(
                address(&[(kind, value)]).network(4096, &mut || Ok(())),
                Err(ProtocolError::InvalidConfiguration(_))
            ),
            "accepted {kind}={value}"
        );
    }
    for (kind, value) in [
        ("MAC-Address", "01-0C-CD-01-00-01"),
        ("APPID", "0001"),
        ("VLAN-ID", "000"),
        ("VLAN-PRIORITY", "4"),
    ] {
        assert!(matches!(
            address(&[(kind, value), (kind, value)]).network(4096, &mut || Ok(())),
            Err(ProtocolError::InvalidConfiguration(_))
        ));
    }
    Ok(())
}
#[test]
fn complete_parameter_work_and_final_cancellation_are_enforced() -> TestResult {
    let value = address(&[("APPID", "0001"), ("Vendor", "original")]);
    let (_, used) = value.network(4096, &mut || Ok(()))?;
    assert!(matches!(
        value.network(used - 1, &mut || Ok(())),
        Err(ProtocolError::LimitExceeded { .. })
    ));
    let mut visits = 0;
    value.network(4096, &mut || {
        visits += 1;
        Ok(())
    })?;
    let mut calls = 0;
    let result = value.network(4096, &mut || {
        calls += 1;
        if calls == visits {
            Err(ProtocolError::InvalidConfiguration(
                "cancelled at final checkpoint",
            ))
        } else {
            Ok(())
        }
    });
    assert!(matches!(
        result,
        Err(ProtocolError::InvalidConfiguration(
            "cancelled at final checkpoint"
        ))
    ));
    Ok(())
}
