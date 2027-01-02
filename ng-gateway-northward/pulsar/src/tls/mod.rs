//! Bounded certificate-only input for the Pulsar client's additional trust roots.

use ng_gateway_pki::pem::{Document, Error as PemError, Limits, Role};
use ng_gateway_sdk::error::{NorthwardError, NorthwardResult};
use rustls::{pki_types::CertificateDer, RootCertStore};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::{
    fs::OpenOptions,
    io::{ErrorKind as StdErrorKind, Read},
    path::Path,
};
use tokio_util::sync::CancellationToken;

/// Read a single regular file without following a FIFO into an unbounded blocking wait.
pub(crate) fn read_ca(
    path: impl AsRef<Path>,
    max_bytes: usize,
    max_certificates: usize,
    cancel: &CancellationToken,
) -> NorthwardResult<Vec<u8>> {
    let invalid = |message: &str| NorthwardError::ConfigurationError {
        message: message.into(),
    };
    let check = || {
        if cancel.is_cancelled() {
            Err(NorthwardError::NotConnected)
        } else {
            Ok(())
        }
    };
    check()?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK);
    let mut input = options
        .open(path)
        .map_err(|_| invalid("Pulsar additional CA file cannot be opened"))?;
    let metadata = input
        .metadata()
        .map_err(|_| invalid("Pulsar additional CA file metadata cannot be read"))?;
    if !metadata.is_file() {
        return Err(invalid(
            "Pulsar additional CA material must be a regular file",
        ));
    }
    let length = usize::try_from(metadata.len())
        .map_err(|_| invalid("Pulsar additional CA file length overflow"))?;
    if length == 0 || length > max_bytes {
        return Err(invalid("Pulsar additional CA file exceeds its byte limit"));
    }
    let mut pem = Vec::new();
    pem.try_reserve_exact(length)
        .map_err(|_| NorthwardError::MemoryAdmission {
            kind: StdErrorKind::OutOfMemory,
        })?;
    let mut block = [0u8; 4096];
    loop {
        check()?;
        let read = input
            .read(&mut block)
            .map_err(|_| invalid("Pulsar additional CA file cannot be read"))?;
        if read == 0 {
            break;
        }
        if pem.len().checked_add(read).is_none_or(|size| size > length) {
            return Err(invalid(
                "Pulsar additional CA file grew during bounded read",
            ));
        }
        pem.extend_from_slice(&block[..read]);
    }
    if pem.len() != length {
        return Err(invalid(
            "Pulsar additional CA file changed during bounded read",
        ));
    }
    let invalid_pem = |_| invalid("Pulsar additional CA bundle contains invalid PEM");
    let certificates = Document::parse(
        &pem,
        Role::Certificates,
        Limits {
            encoded_bytes: max_bytes,
            decoded_block_bytes: max_bytes,
            decoded_total_bytes: max_bytes,
            blocks: max_certificates,
        },
    )
    .map_err(|error| match error {
        PemError::Empty | PemError::BlockLimit => {
            invalid("Pulsar additional CA certificate count is outside its limit")
        }
        PemError::Role => invalid("Pulsar additional CA bundle must contain certificates only"),
        error => invalid_pem(error),
    })?;
    let mut roots = RootCertStore::empty();
    let mut decoded = Vec::new();
    for certificate in certificates.blocks() {
        check()?;
        let certificate = certificate.map_err(invalid_pem)?;
        let length = certificate.decoded_len();
        decoded
            .try_reserve_exact(length.saturating_sub(decoded.len()))
            .map_err(|_| NorthwardError::MemoryAdmission {
                kind: StdErrorKind::OutOfMemory,
            })?;
        decoded.resize(length, 0);
        let der = certificate.decode_into(&mut decoded).map_err(invalid_pem)?;
        roots
            .add(CertificateDer::from(der))
            .map_err(|_| invalid("Pulsar additional CA bundle contains an invalid certificate"))?;
    }
    check()?;
    Ok(pem)
}

#[cfg(test)]
#[path = "../../tests/unit/tls.rs"]
mod tests;
