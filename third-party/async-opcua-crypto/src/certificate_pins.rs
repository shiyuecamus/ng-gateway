//! One strict certificate-pin boundary for configuration validation and admitted runtime owners.

use crate::{CertificateRef, CertificateStore, X509};
use base64::Engine as _;
use ng_gateway_pki::pem::{Document, Limits, Role};
use opcua_types::{
    admission::{DecodeScope, Decoded},
    EncodingResult, Error, StatusCode,
};
use sha1::Digest as _;
use std::path::{Component, Path};
use zeroize::Zeroizing;

const MAX_PINS: usize = 64;
const MAX_INPUT_BYTES: usize = 128 * 1024;
const MAX_DER_BYTES: usize = 64 * 1024;

/// Existing adapter-specific limits remain explicit at the common parsing boundary.
#[derive(Clone, Copy)]
pub struct CertificatePinLimits {
    /// Maximum certificates in the supplied configuration, including duplicates.
    pub certificates: usize,
    /// Maximum total decoded bytes, including duplicate inputs.
    pub total_bytes: usize,
}

/// All runtime backing and names retain the original caller's byte domain until materialization ends.
pub struct CertificatePins {
    entries: Decoded<Vec<(Decoded<String>, X509)>>,
}

fn invalid() -> Error {
    Error::new(
        StatusCode::BadCertificateInvalid,
        "Invalid or excessive certificate pins",
    )
}

impl CertificatePinLimits {
    fn check(self, count: usize) -> EncodingResult<()> {
        if self.certificates > MAX_PINS
            || count > self.certificates
            || self.total_bytes > MAX_PINS * MAX_DER_BYTES
        {
            return Err(invalid());
        }
        Ok(())
    }
}

/// Decode forward inside the already-owned encoded allocation using only a four-byte stack input.
/// Each quartet is decoded by the existing vetted engine before writing its earlier output range.
fn decode_in_place(bytes: &mut [u8]) -> EncodingResult<usize> {
    if bytes.is_empty() || bytes.len() > MAX_INPUT_BYTES {
        return Err(invalid());
    }
    const BEGIN: &[u8] = b"-----BEGIN CERTIFICATE-----";
    const END: &[u8] = b"-----END CERTIFICATE-----";
    let (start, end, expected) = if bytes.windows(BEGIN.len()).any(|part| part == BEGIN) {
        let document = Document::parse(
            bytes,
            Role::Certificates,
            Limits {
                encoded_bytes: MAX_INPUT_BYTES,
                decoded_block_bytes: MAX_DER_BYTES,
                decoded_total_bytes: MAX_DER_BYTES,
                blocks: 1,
            },
        )
        .map_err(|_| invalid())?;
        let block = document
            .blocks()
            .next()
            .ok_or_else(invalid)?
            .map_err(|_| invalid())?;
        let start = bytes
            .windows(BEGIN.len())
            .position(|part| part == BEGIN)
            .ok_or_else(invalid)?
            + BEGIN.len();
        let end = bytes
            .windows(END.len())
            .position(|part| part == END)
            .ok_or_else(invalid)?;
        (start, end, Some(block.decoded_len()))
    } else {
        (0, bytes.len(), None)
    };
    let mut quartet = [0u8; 4];
    let mut filled = 0usize;
    let mut written = 0usize;
    let mut padded = false;
    for index in start..end {
        let byte = bytes[index];
        if byte.is_ascii_whitespace() {
            continue;
        }
        if padded {
            return Err(invalid());
        }
        quartet[filled] = byte;
        filled += 1;
        if filled == quartet.len() {
            let target = bytes
                .get_mut(written..written.checked_add(3).ok_or_else(invalid)?)
                .ok_or_else(invalid)?;
            let count = base64::engine::general_purpose::STANDARD
                .decode_slice(quartet, target)
                .map_err(|_| invalid())?;
            written += count;
            if written > MAX_DER_BYTES {
                return Err(invalid());
            }
            padded = count != 3;
            filled = 0;
        }
    }
    if filled != 0 || expected.is_some_and(|count| count != written) {
        return Err(invalid());
    }
    CertificateRef::try_from(bytes.get(..written).ok_or_else(invalid)?)?;
    Ok(written)
}

impl CertificatePins {
    /// Validate and normalize owned configuration strings without another allocation or byte pool.
    /// Invalid uncommitted input may be consumed; no active store or committed identity is mutated.
    pub fn normalize(inputs: &mut [String], limits: CertificatePinLimits) -> EncodingResult<()> {
        limits.check(inputs.len())?;
        let mut total = 0usize;
        let mut seen = [[0u8; 20]; MAX_PINS];
        for index in 0..inputs.len() {
            let mut bytes = Zeroizing::new(std::mem::take(&mut inputs[index]).into_bytes());
            let count = decode_in_place(&mut bytes)?;
            total = total
                .checked_add(count)
                .filter(|total| *total <= limits.total_bytes)
                .ok_or_else(invalid)?;
            seen[index].copy_from_slice(&sha1::Sha1::digest(&bytes[..count]));
            let encoded = base64::encoded_len(count, true).ok_or_else(invalid)?;
            if encoded > bytes.capacity() {
                return Err(invalid());
            }
            bytes.resize(encoded, 0);
            // Reverse traversal prevents encoded output from overwriting an unread DER group.
            for group in (0..count.div_ceil(3)).rev() {
                let first = group * 3;
                let length = (count - first).min(3);
                let mut input = [0u8; 3];
                input[..length].copy_from_slice(&bytes[first..first + length]);
                let target = bytes
                    .get_mut(group * 4..group * 4 + 4)
                    .ok_or_else(invalid)?;
                let written = base64::engine::general_purpose::STANDARD
                    .encode_slice(&input[..length], target)
                    .map_err(|_| invalid())?;
                if written != 4 {
                    return Err(invalid());
                }
            }
            let normalized =
                String::from_utf8(std::mem::take(&mut *bytes)).map_err(|_| invalid())?;
            for prior in 0..index {
                if seen[prior] == seen[index] && inputs[prior] != normalized {
                    return Err(invalid());
                }
            }
            inputs[index] = normalized;
        }
        Ok(())
    }

    /// Parse pins under their real initialization owner; no raw DER or filename backing escapes it.
    pub fn parse(
        inputs: &[String],
        limits: CertificatePinLimits,
        scope: DecodeScope,
    ) -> EncodingResult<Self> {
        limits.check(inputs.len())?;
        let mut entries: Vec<(Decoded<String>, X509)> = scope.vector(inputs.len())?;
        let mut total = 0usize;
        for input in inputs {
            if input.len() > MAX_INPUT_BYTES {
                return Err(invalid());
            }
            let temporary = scope.child()?;
            let mut bytes = Zeroizing::new(temporary.vector::<u8>(input.len())?);
            bytes.extend_from_slice(input.as_bytes());
            let count = decode_in_place(&mut bytes)?;
            total = total
                .checked_add(count)
                .filter(|total| *total <= limits.total_bytes)
                .ok_or_else(invalid)?;
            let certificate = X509::from_der(&bytes[..count], scope.child()?)?;
            let filename = CertificateStore::cert_file_name(&certificate)?;
            let mut components = Path::new(filename.as_str()).components();
            if filename.contains('\\')
                || !matches!(components.next(), Some(Component::Normal(_)))
                || components.next().is_some()
            {
                return Err(invalid());
            }
            if let Some((_, previous)) = entries
                .iter()
                .find(|(name, _)| name.as_str() == filename.as_str())
            {
                if previous.as_der() != certificate.as_der() {
                    return Err(invalid());
                }
            } else {
                entries.push((filename, certificate));
            }
        }
        Ok(Self {
            entries: scope.finish(entries),
        })
    }

    /// Borrow validated filenames and exact original DER owners only while this pin set is alive.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = (&str, &X509)> + '_ {
        self.entries
            .iter()
            .map(|(name, certificate)| (name.as_str(), certificate))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ng_gateway_runtime::admission::ByteBudget;

    fn limits() -> CertificatePinLimits {
        CertificatePinLimits {
            certificates: 16,
            total_bytes: 1024 * 1024,
        }
    }

    fn pem(bytes: &[u8]) -> Result<String, pem_rfc7468::Error> {
        let length = pem_rfc7468::encoded_len("CERTIFICATE", pem_rfc7468::LineEnding::LF, bytes)?;
        let mut target = vec![0u8; length];
        Ok(pem_rfc7468::encode(
            "CERTIFICATE",
            pem_rfc7468::LineEnding::LF,
            bytes,
            &mut target,
        )?
        .to_string())
    }

    /// Configuration normalization reuses each actual allocation and preserves the DER identity.
    #[test]
    fn owned_pin_normalization_preserves_backing_and_deduplicates_admitted_runtime_material(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (certificate, _) = crate::tests::make_test_cert_2048();
        let canonical = base64::engine::general_purpose::STANDARD.encode(certificate.as_der());
        let pem = pem(certificate.as_der())?;
        let mut inputs = vec![pem, format!(" \n{canonical}\r\n"), canonical.clone()];
        let backing: Vec<_> = inputs
            .iter()
            .map(|value| (value.as_ptr(), value.capacity()))
            .collect();
        CertificatePins::normalize(&mut inputs, limits())?;
        for (input, (pointer, capacity)) in inputs.iter().zip(backing) {
            assert_eq!(input, &canonical);
            assert_eq!(input.as_ptr(), pointer);
            assert_eq!(input.capacity(), capacity);
        }
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let baseline = budget.used_bytes();
        let pins = CertificatePins::parse(&inputs, limits(), DecodeScope::new(&budget))?;
        assert_eq!(pins.iter().len(), 1);
        let (_, pin) = pins.iter().next().ok_or("normalized pin missing")?;
        let backing = pin.as_der().as_ptr();
        let observer = pin.clone();
        drop(pins);
        assert_eq!(observer.as_der().as_ptr(), backing);
        assert_eq!(observer.as_der(), certificate.as_der());
        assert!(observer.is_admitted_by(&budget));
        assert!(
            budget.used_bytes() >= baseline + observer.as_der().len(),
            "the last pin observer must retain the DER bytes in the original budget"
        );
        drop(observer);
        assert_eq!(budget.used_bytes(), baseline);
        Ok(())
    }

    /// Strict role, complete DER and complete base64 validation precede publication.
    #[test]
    fn owned_pin_normalization_refuses_mixed_trailing_and_invalid_material(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (certificate, _) = crate::tests::make_test_cert_2048();
        let pem = pem(certificate.as_der())?;
        let mut trailing = certificate.as_der().to_vec();
        trailing.push(0);
        for input in [
            format!("{pem}{pem}"),
            pem.replace("CERTIFICATE", "PRIVATE KEY"),
            format!("{pem}trailing"),
            base64::engine::general_purpose::STANDARD.encode(&trailing),
            "invalid base64".into(),
        ] {
            let error = CertificatePins::normalize(&mut [input], limits())
                .expect_err("malformed pin must not become a configuration");
            assert_eq!(error.status(), StatusCode::BadCertificateInvalid);
        }
        Ok(())
    }

    /// Exhausting the original preparation domain does not mutate inputs or fall back to another pool.
    #[test]
    fn admitted_pin_preparation_refuses_full_domain_and_recovers(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (certificate, _) = crate::tests::make_test_cert_2048();
        let inputs = vec![base64::engine::general_purpose::STANDARD.encode(certificate.as_der())];
        let original = inputs.clone();
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let full = budget
            .reserve(budget.limit() - budget.used_bytes())
            .ok_or("exhaust original pin domain")?;
        let error = match CertificatePins::parse(&inputs, limits(), DecodeScope::new(&budget)) {
            Ok(_) => return Err("full original pin domain unexpectedly allocated".into()),
            Err(error) => error,
        };
        assert_eq!(error.status(), StatusCode::BadEncodingLimitsExceeded);
        assert_eq!(inputs, original);
        drop(full);
        let pins = CertificatePins::parse(&inputs, limits(), DecodeScope::new(&budget))?;
        assert_eq!(pins.iter().len(), 1);
        drop(pins);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
