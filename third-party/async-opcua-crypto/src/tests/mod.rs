use crate::rsa_key::PrivateKey;
use ng_gateway_runtime::admission::ByteBudget;
use opcua_types::admission::DecodeScope;
use std::sync::Mutex;
use tempfile::TempDir;

use crate::CertificateStore;

use crate::x509::{X509Data, X509};

/// Coordinate unit fixtures that share the production certificate-verification slot.
pub(crate) static CERTIFICATE_VALIDATION_TEST_CPU: Mutex<()> = Mutex::new(());

const APPLICATION_URI: &str = "urn:testapplication";
const APPLICATION_HOSTNAME: &str = "testhost";

fn make_certificate_store() -> (TempDir, CertificateStore) {
    let tmp_dir = tempfile::tempdir().expect("certificate store fixture directory");
    let cert_store = CertificateStore::new(tmp_dir.path(), {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(
            root.checked_add(16 * 1024 * 1024)
                .expect("test quota total"),
        )
        .expect("test budget admission")
    });
    assert!(cert_store.ensure_pki_path().is_ok());
    (tmp_dir, cert_store)
}

fn make_test_cert(key_size: u32) -> (X509, PrivateKey) {
    let mut names = crate::x509::AlternateNames::new();
    names.add_uri(APPLICATION_URI);
    names.add_addresses(&[
        "foo".into(),
        "foo2".into(),
        APPLICATION_HOSTNAME.into(),
        "foo3".into(),
    ]);
    let args = X509Data {
        key_size,
        common_name: "x".to_string(),
        organization: "x.org".to_string(),
        organizational_unit: "x.org ops".to_string(),
        country: "EN".to_string(),
        state: "London".to_string(),
        alt_host_names: names,
        certificate_duration_days: 60,
    };
    let cert = X509::cert_and_pkey(&args, fixture_scope());
    cert.unwrap()
}

fn make_test_cert_1024() -> (X509, PrivateKey) {
    make_test_cert(1024)
}

pub(crate) fn make_test_cert_2048() -> (X509, PrivateKey) {
    make_test_cert(2048)
}

mod authentication;
mod crypto;
mod security_policy;

pub(crate) fn fixture_scope() -> DecodeScope {
    DecodeScope::new(&{
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(
            root.checked_add(16 * 1024 * 1024)
                .expect("test quota total"),
        )
        .expect("test budget admission")
    })
}
