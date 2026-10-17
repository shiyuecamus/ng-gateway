//! Explicit symbolic service contracts and standard CIP Identity projection.
//!
//! A datatype marker never grants access to a vendor's object model. Profiles
//! describe admitted wire operations, not a claim of hardware qualification.

use crate::{
    error::{EtherNetIpError, Result},
    request::{MessagingMode, RequestOptions},
    scalar, EipClient,
};

/// Explicit operation set for an engineered symbolic-tag endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControllerProfile {
    /// Rockwell Logix5000 symbolic, template and controller-side RMW services.
    Logix5000,
    /// Counted CIP scalar tags using bare single services. No template or RMW
    /// capability, connected transport or hardware-family support is inferred.
    CountedScalar,
}

impl ControllerProfile {
    /// One read-only guard binds identity and the admitted model generation.
    pub(crate) fn guard_request(self) -> Result<Vec<u8>> {
        match self {
            Self::Logix5000 => crate::scalar::msp::encode(
                [
                    IDENTITY_REQUEST.as_slice(),
                    crate::logix::CONTROLLER_REVISION_REQUEST.as_slice(),
                ]
                .into_iter(),
                crate::scalar::MAX_UNCONNECTED_REQUEST_BYTES,
            ),
            Self::CountedScalar => Ok(IDENTITY_REQUEST.to_vec()),
        }
    }
}

/// Stable mandatory Identity Object attributes, passed by value.
/// Operational status and product-name text are not identity equality fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ControllerIdentity {
    /// ODVA-assigned vendor number (Identity attribute1).
    pub vendor_id: u16,
    /// Device type (attribute2).
    pub device_type: u16,
    /// Vendor-assigned product code (attribute3).
    pub product_code: u16,
    /// Major revision octet (attribute4).
    pub revision_major: u8,
    /// Minor revision octet (attribute4).
    pub revision_minor: u8,
    /// Vendor-assigned serial number (attribute6); not cryptographic attestation.
    pub serial_number: u32,
}

/// Borrowed projection of the documented mandatory Get_Attributes_All prefix.
/// The counted name is validated. Optional subsequent attributes remain opaque;
/// this projection does not invent an object revision or decode those fields.
#[derive(Debug)]
pub struct IdentityResponse<'body> {
    /// Stable attributes compared against the engineered endpoint contract.
    pub identity: ControllerIdentity,
    /// Live operational status (attribute5), excluded from the identity pin.
    pub status: u16,
    /// Counted product-name octets, without an inferred character set.
    pub product_name: &'body [u8],
    /// Framed optional attributes, not used as capability evidence.
    pub extensions: &'body [u8],
}

impl<'body> TryFrom<&'body [u8]> for IdentityResponse<'body> {
    type Error = EtherNetIpError;

    fn try_from(reply: &'body [u8]) -> Result<Self> {
        let data = scalar::data(reply, 0x81)?;
        let fixed = data
            .get(..15)
            .ok_or_else(|| EtherNetIpError::InvalidResponse {
                reason: "incomplete standard Identity attributes".into(),
            })?;
        let end = 15 + usize::from(fixed[14]);
        let product_name = data
            .get(15..end)
            .ok_or_else(|| EtherNetIpError::InvalidResponse {
                reason: "incomplete counted Identity product name".into(),
            })?;
        Ok(Self {
            identity: ControllerIdentity {
                vendor_id: u16::from_le_bytes([fixed[0], fixed[1]]),
                device_type: u16::from_le_bytes([fixed[2], fixed[3]]),
                product_code: u16::from_le_bytes([fixed[4], fixed[5]]),
                revision_major: fixed[6],
                revision_minor: fixed[7],
                serial_number: u32::from_le_bytes([fixed[10], fixed[11], fixed[12], fixed[13]]),
            },
            status: u16::from_le_bytes([fixed[8], fixed[9]]),
            product_name,
            extensions: &data[end..],
        })
    }
}

/// Explicit profile plus expected endpoint attributes; no implicit auto profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ControllerContract {
    profile: ControllerProfile,
    expected: ControllerIdentity,
}

impl ControllerContract {
    /// Reject an internally inconsistent engineering declaration before I/O.
    pub fn new(profile: ControllerProfile, expected: ControllerIdentity) -> Result<Self> {
        if profile == ControllerProfile::Logix5000
            && (expected.vendor_id != 1 || expected.device_type != 14)
        {
            return Err(EtherNetIpError::ControllerContract {
                reason: "Logix5000 requires an explicitly expected Rockwell PLC identity",
            });
        }
        Ok(Self { profile, expected })
    }

    /// Admitted service model, independent of returned scalar markers.
    pub fn profile(self) -> ControllerProfile {
        self.profile
    }

    /// Expected standard Identity attributes.
    pub fn expected(self) -> ControllerIdentity {
        self.expected
    }
}

/// A successful identity read does not itself qualify any symbolic operation.
pub struct IdentityCompletion {
    /// Sole quiescent transport owner, still requiring explicit qualification.
    pub client: EipClient,
    /// Observed stable attributes; no automatic vendor/family guessing.
    pub identity: ControllerIdentity,
}

/// A verified contract belongs to exactly one session and messaging mode.
#[derive(Clone)]
pub(crate) struct Admission {
    pub contract: ControllerContract,
    pub session_handle: u32,
    pub mode: MessagingMode,
}

impl EipClient {
    /// Read only standard Identity attributes under the original capability.
    /// Existing model qualification is revoked before this explicit probe.
    pub async fn probe_controller(mut self, options: RequestOptions) -> Result<IdentityCompletion> {
        self.admit_transport_request(&options)?;
        self.controller = None;
        self.logix = crate::logix::catalog::Catalog::default();
        self.request_options = Some(options);
        let response = self.metadata_exchange(&IDENTITY_REQUEST).await?;
        let identity =
            IdentityResponse::try_from(self.extract_cip_from_response(&response)?)?.identity;
        self.request_options
            .as_ref()
            .ok_or(EtherNetIpError::ControllerContract {
                reason: "Identity probe lost its original capability",
            })?
            .check()?;
        self.request_options = None;
        Ok(IdentityCompletion {
            client: self,
            identity,
        })
    }

    /// Grant a declared service model only after exact standard identity matching.
    pub async fn qualify_controller(
        self,
        contract: ControllerContract,
        options: RequestOptions,
    ) -> Result<Self> {
        let mode = options.mode;
        let observed = self.probe_controller(options).await?;
        if observed.identity != contract.expected {
            return Err(EtherNetIpError::ControllerIdentityMismatch {
                expected: contract.expected,
                actual: observed.identity,
            });
        }
        let mut client = observed.client;
        client.controller = Some(Admission {
            contract,
            session_handle: client.session_handle,
            mode,
        });
        Ok(client)
    }

    /// Check the pinned target and, where admitted, its controller generation.
    /// The Logix identity and generation reads share one physical MSP exchange.
    pub(crate) async fn controller_guard(
        &mut self,
    ) -> Result<Option<crate::logix::ControllerRevision>> {
        let profile = self.controller_profile()?;
        let expected = self
            .controller
            .as_ref()
            .ok_or(EtherNetIpError::ControllerContract {
                reason: "controller guard has no identity proof",
            })?
            .contract
            .expected;
        let request = profile.guard_request()?;
        let response = self.metadata_exchange(&request).await?;
        let data = self.extract_cip_from_response(&response)?;
        let (identity, revision) = match profile {
            ControllerProfile::Logix5000 => {
                let replies = crate::scalar::msp::replies(data, 2)?;
                (
                    IdentityResponse::try_from(replies[0])?.identity,
                    Some(crate::logix::ControllerRevision::try_from(replies[1])?),
                )
            }
            ControllerProfile::CountedScalar => (IdentityResponse::try_from(data)?.identity, None),
        };
        if identity != expected {
            self.controller = None;
            self.logix = crate::logix::catalog::Catalog::default();
            return Err(EtherNetIpError::ControllerIdentityMismatch {
                expected,
                actual: identity,
            });
        }
        Ok(revision)
    }

    /// A route/session/mode change cannot inherit an earlier identity proof.
    pub(crate) fn controller_profile(&self) -> Result<ControllerProfile> {
        let admitted = self
            .controller
            .as_ref()
            .ok_or(EtherNetIpError::ControllerContract {
                reason: "symbolic operations require an explicit qualified controller contract",
            })?;
        let options = self
            .request_options
            .as_ref()
            .ok_or(EtherNetIpError::ControllerContract {
                reason: "controller profile lost its original capability",
            })?;
        if admitted.session_handle != self.session_handle || admitted.mode != options.mode {
            return Err(EtherNetIpError::ControllerContract {
                reason: "controller qualification does not match this session or messaging mode",
            });
        }
        Ok(admitted.contract.profile)
    }
}

/// Standard Identity Object, instance1, Get_Attributes_All. No symbolic service.
pub(crate) const IDENTITY_REQUEST: [u8; 6] = [1, 2, 0x20, 1, 0x24, 1];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_projection_preserves_raw_numbers_and_excludes_operational_status() -> Result<()> {
        let mut bytes = vec![
            0x81, 0, 0, 0, 1, 0, 14, 0, 0x34, 0x12, 32, 2, 5, 0x80, 0x98, 0xBA, 0xDC, 0xFE, 3,
            b'L', b'A', b'B',
        ];
        let first = IdentityResponse::try_from(bytes.as_slice())?;
        assert_eq!(
            first.identity,
            ControllerIdentity {
                vendor_id: 1,
                device_type: 14,
                product_code: 0x1234,
                revision_major: 32,
                revision_minor: 2,
                serial_number: 0xFEDCBA98
            }
        );
        assert_eq!(first.status, 0x8005);
        assert_eq!(first.product_name, b"LAB");
        let identity = first.identity;
        bytes[12..14].copy_from_slice(&0x1234u16.to_le_bytes());
        let changed = IdentityResponse::try_from(bytes.as_slice())?;
        assert_eq!(changed.identity, identity);
        assert_eq!(changed.status, 0x1234);
        for length in 0..bytes.len() {
            assert!(IdentityResponse::try_from(&bytes[..length]).is_err());
        }
        bytes.extend_from_slice(&[7, 8]);
        assert_eq!(
            IdentityResponse::try_from(bytes.as_slice())?.extensions,
            [7, 8]
        );
        Ok(())
    }

    #[test]
    fn identity_service_refusals_and_inconsistent_profile_declarations_fail_closed() -> Result<()> {
        assert!(matches!(
            IdentityResponse::try_from([0x81, 0, 8, 1, 0x34, 0x12].as_slice()),
            Err(EtherNetIpError::ServiceRejected {
                service: 0x81,
                general_status: 8,
                ..
            })
        ));
        assert!(IdentityResponse::try_from([0xCC, 0, 0, 0].as_slice()).is_err());
        let expected = ControllerIdentity {
            vendor_id: 2,
            device_type: 14,
            product_code: 0,
            revision_major: 1,
            revision_minor: 0,
            serial_number: 0,
        };
        assert!(ControllerContract::new(ControllerProfile::Logix5000, expected).is_err());
        assert_eq!(
            ControllerContract::new(ControllerProfile::CountedScalar, expected)?.profile(),
            ControllerProfile::CountedScalar
        );
        Ok(())
    }
}
