//! All material is synthetic. No fixture reads the live device root.
use super::{issue, qr, Request};
use std::num::NonZeroU16;

const INSTALL: &str = r#"{"installation_id":"84946968-3445-445e-ba88-0d3a44cd3a5b"}"#;
const ADMIN: &str = r#"{"installation_id":"84946968-3445-445e-ba88-0d3a44cd3a5b","username":"admin","password":"test-only"}"#;
const AP: &str = "AP_IFACE=\"wlan0\"\nAP_IP=\"10.47.0.1\"\n";

fn host(ssid: &str) -> String {
    format!(
        "interface=wlan0\nssid={ssid}\nwpa_passphrase={}\nap_isolate=1\n",
        "e".repeat(48)
    )
}

fn sample<'a>(config: &'a str) -> Request<'a> {
    Request {
        serial: "fixture-1",
        ap: AP,
        host: config,
        installation: INSTALL,
        admin: ADMIN,
        port: NonZeroU16::new(8978).expect("fixture port"),
    }
}

#[test]
fn private_binding_and_redacted_manifest_keep_their_original_roles() {
    let source = host("fixture;one");
    let record = issue(sample(&source)).expect("synthetic valid installation");
    assert!(record.private.contains("10.47.0.1:8978/"));
    assert!(record.private.contains("test-only"));
    assert!(record.private.contains(r#"S:fixture\\;one;"#));
    assert!(!record.public.contains("test-only"));
    assert!(!record.public.contains("WIFI:"));
    assert!(!record.public.contains(&"e".repeat(48)));
    assert_eq!(qr(r#"a\b;c,d"e:f"#).as_str(), r#"a\\b\;c\,d\"e\:f"#);
    assert!(issue(sample(&host(&"界".repeat(11)))).is_err());
    assert!(issue(sample(&host(&"界".repeat(10)))).is_ok());
}

#[test]
fn duplicate_missing_or_foreign_identity_never_yields_a_label() {
    let source = host("qa");
    for bad in [
        ADMIN.replace("84946968", "84946969"),
        ADMIN.replace("test-only", ""),
        ADMIN.replace("84946968-3445-445e-ba88-0d3a44cd3a5b", "not-a-uuid"),
        ADMIN.replace("}", ",\"password\":\"extra\"}"),
        ADMIN.replace("admin", ""),
    ] {
        assert!(issue(Request {
            admin: &bad,
            ..sample(&source)
        })
        .is_err());
    }
    let nil = "00000000-0000-0000-0000-000000000000";
    let empty = INSTALL.replace("84946968-3445-445e-ba88-0d3a44cd3a5b", nil);
    let matching = ADMIN.replace("84946968-3445-445e-ba88-0d3a44cd3a5b", nil);
    assert!(issue(Request {
        admin: &matching,
        installation: &empty,
        ..sample(&source)
    })
    .is_err());
    for bad in [
        AP.replace("wlan0", "other"),
        AP.replace("10.47.0.1", "0.0.0.300"),
        format!("{AP}AP_IP=10.47.0.1\n"),
    ] {
        assert!(issue(Request {
            ap: &bad,
            ..sample(&source)
        })
        .is_err());
    }
    for bad in [
        host(""),
        source.replace("ap_isolate=1", "ap_isolate=0"),
        source.replace(&"e".repeat(48), &"F".repeat(48)),
    ] {
        assert!(issue(sample(&bad)).is_err());
    }
    for serial in ["", "/device", "_a", "a\nb", &"a".repeat(65)] {
        assert!(issue(Request {
            serial,
            ..sample(&source)
        })
        .is_err());
    }
}
