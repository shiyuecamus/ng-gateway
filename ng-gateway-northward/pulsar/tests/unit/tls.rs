//! Trust-input limits, rejection and original-domain ownership.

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
    fn read(&self, original: &ByteBudget, count: usize) -> NorthwardResult<TlsCaMaterial> {
        TlsCaMaterial::read(
            self.0
                .to_str()
                .ok_or_else(|| NorthwardError::ConfigurationError {
                    message: "fixture path is not UTF-8".into(),
                })?,
            65536,
            count,
            original,
            &CancellationToken::new(),
        )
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

/// A live material owner retains its actual input charge; the last owner releases it.
#[test]
fn valid_ca_input_is_admitted_and_released_in_the_original_domain() -> TestResult {
    let certificate = rcgen::generate_simple_self_signed(vec!["localhost".into()])?;
    let pem = certificate.cert.pem();
    let material = Material::new(pem.as_bytes())?;
    let original = ByteBudget::try_new(65536)?;
    let idle = original.used_bytes();
    let prepared = material.read(&original, 1)?;
    assert_eq!(prepared.pem, pem.as_bytes());
    assert!(prepared.receiving.is_admitted_by(&original));
    assert_eq!(original.used_bytes(), idle + pem.len());
    drop(prepared);
    assert_eq!(original.used_bytes(), idle);
    Ok(())
}

/// Count, syntax, certificate type and file size failures cannot leave admission behind.
#[test]
fn invalid_or_excess_material_releases_its_input_and_never_becomes_trust() -> TestResult {
    let certificate = rcgen::generate_simple_self_signed(vec!["localhost".into()])?;
    let pem = certificate.cert.pem();
    let original = ByteBudget::try_new(65536)?;
    let idle = original.used_bytes();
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
            material.read(&original, 1),
            Err(NorthwardError::ConfigurationError { .. })
        ));
        assert_eq!(original.used_bytes(), idle);
    }
    Ok(())
}

/// Only whitespace may surround complete certificate blocks in the trust file.
#[test]
fn ca_documents_must_consume_the_complete_file() -> TestResult {
    let certificate = rcgen::generate_simple_self_signed(vec!["localhost".into()])?;
    let pem = certificate.cert.pem();
    let original = ByteBudget::try_new(65536)?;
    let idle = original.used_bytes();
    let surrounded = Material::new(format!(" \n{pem}\t\r\n").as_bytes())?;
    drop(surrounded.read(&original, 2)?);
    assert_eq!(original.used_bytes(), idle);
    for input in [
        format!("preamble\n{pem}"),
        format!("{pem}\ntrailer"),
        format!("{pem}\n-----BEGIN CERTIFICATE-----\nAAAA\n"),
    ] {
        let material = Material::new(input.as_bytes())?;
        assert!(matches!(
            material.read(&original, 2),
            Err(NorthwardError::ConfigurationError { .. })
        ));
        assert_eq!(original.used_bytes(), idle);
    }
    Ok(())
}

/// Capacity refusal is recoverable after the original competing owner releases its charge.
#[test]
fn ca_input_refusal_then_release_recovers_without_a_replacement_budget() -> TestResult {
    let certificate = rcgen::generate_simple_self_signed(vec!["localhost".into()])?;
    let material = Material::new(certificate.cert.pem().as_bytes())?;
    let original = ByteBudget::try_new(65536)?;
    let idle = original.used_bytes();
    let held = original
        .reserve(original.limit() - idle)
        .ok_or("fixture admission")?;
    assert!(matches!(
        material.read(&original, 1),
        Err(NorthwardError::MemoryAdmission { .. })
    ));
    drop(held);
    drop(material.read(&original, 1)?);
    assert_eq!(original.used_bytes(), idle);
    Ok(())
}

/// Cancellation and non-regular paths are refused without reading an unrelated stream.
#[test]
fn cancelled_or_non_regular_ca_source_is_rejected() -> TestResult {
    let material = Material::new(b"unread material")?;
    let original = ByteBudget::try_new(65536)?;
    let idle = original.used_bytes();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let path = material.0.to_str().ok_or("fixture UTF-8")?;
    assert!(matches!(
        TlsCaMaterial::read(path, 65536, 1, &original, &cancel),
        Err(NorthwardError::NotConnected)
    ));
    let directory = material
        .0
        .parent()
        .ok_or("fixture parent")?
        .to_str()
        .ok_or("fixture UTF-8")?;
    assert!(matches!(
        TlsCaMaterial::read(directory, 65536, 1, &original, &CancellationToken::new()),
        Err(NorthwardError::ConfigurationError { .. })
    ));
    assert_eq!(original.used_bytes(), idle);
    Ok(())
}
