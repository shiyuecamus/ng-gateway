//! Additional CA file limits, certificate validation and cancellation.

use super::*;
use std::{
    env,
    error::Error as StdError,
    fs,
    io::Result as StdResult,
    path::PathBuf,
    process,
    sync::atomic::{AtomicU64, Ordering},
};

type TestResult = Result<(), Box<dyn StdError + Send + Sync>>;

/// Exclusive fixture directory; cleanup never touches a shared trust store.
struct Material(PathBuf);
impl Material {
    fn new(bytes: &[u8]) -> StdResult<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let directory = env::temp_dir().join(format!(
            "ng-pulsar-ca-{}-{}",
            process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&directory)?;
        let path = directory.join("ca.pem");
        fs::write(&path, bytes)?;
        Ok(Self(path))
    }
    fn read(&self, count: usize) -> NorthwardResult<Vec<u8>> {
        read_ca(&self.0, 65536, count, &CancellationToken::new())
    }
}
impl Drop for Material {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
        if let Some(directory) = self.0.parent() {
            let _ = fs::remove_dir(directory);
        }
    }
}

/// The native client receives the complete validated certificate bundle.
#[test]
fn valid_ca_input_preserves_pem_bytes() -> TestResult {
    let certificate = rcgen::generate_simple_self_signed(vec!["localhost".into()])?;
    let pem = certificate.cert.pem();
    let material = Material::new(pem.as_bytes())?;
    assert_eq!(material.read(1)?, pem.as_bytes());
    Ok(())
}

/// Count, syntax, certificate type and file size are enforced together.
#[test]
fn invalid_or_excess_material_never_becomes_trust() -> TestResult {
    let certificate = rcgen::generate_simple_self_signed(vec!["localhost".into()])?;
    let pem = certificate.cert.pem();
    for bytes in [
        Vec::new(),
        b"not a certificate".to_vec(),
        b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n".to_vec(),
        [pem.as_bytes(), pem.as_bytes()].concat(),
        [
            pem.as_bytes(),
            certificate.signing_key.serialize_pem().as_bytes(),
        ]
        .concat(),
        vec![0u8; 65537],
    ] {
        let material = Material::new(&bytes)?;
        assert!(matches!(
            material.read(1),
            Err(NorthwardError::ConfigurationError { .. })
        ));
    }
    Ok(())
}

/// Only whitespace may surround complete certificate blocks in the trust file.
#[test]
fn ca_documents_must_consume_the_complete_file() -> TestResult {
    let certificate = rcgen::generate_simple_self_signed(vec!["localhost".into()])?;
    let pem = certificate.cert.pem();
    let surrounded = Material::new(format!(" \n{pem}\t\r\n").as_bytes())?;
    drop(surrounded.read(2)?);
    for input in [
        format!("preamble\n{pem}"),
        format!("{pem}\ntrailer"),
        format!("{pem}\n-----BEGIN CERTIFICATE-----\nAAAA\n"),
    ] {
        let material = Material::new(input.as_bytes())?;
        assert!(matches!(
            material.read(2),
            Err(NorthwardError::ConfigurationError { .. })
        ));
    }
    Ok(())
}

/// The cap counts the whole PEM file, including surrounding whitespace.
#[test]
fn ca_file_size_is_checked_at_the_configured_boundary() -> TestResult {
    let pem = rcgen::generate_simple_self_signed(vec!["localhost".into()])?
        .cert
        .pem();
    let material = Material::new(pem.as_bytes())?;
    let cancel = CancellationToken::new();
    assert!(matches!(
        read_ca(&material.0, pem.len() - 1, 1, &cancel),
        Err(NorthwardError::ConfigurationError { .. })
    ));
    assert_eq!(read_ca(&material.0, pem.len(), 1, &cancel)?, pem.as_bytes());
    Ok(())
}

/// Cancellation and non-regular paths are refused without reading an unrelated stream.
#[test]
fn cancelled_or_non_regular_ca_source_is_rejected() -> TestResult {
    let material = Material::new(b"unread material")?;
    let cancel = CancellationToken::new();
    cancel.cancel();
    let path = material.0.to_str().ok_or("fixture UTF-8")?;
    assert!(matches!(
        read_ca(path, 65536, 1, &cancel),
        Err(NorthwardError::NotConnected)
    ));
    let directory = material
        .0
        .parent()
        .ok_or("fixture parent")?
        .to_str()
        .ok_or("fixture UTF-8")?;
    assert!(matches!(
        read_ca(directory, 65536, 1, &CancellationToken::new()),
        Err(NorthwardError::ConfigurationError { .. })
    ));
    Ok(())
}
