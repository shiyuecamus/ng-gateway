//! Engineered native controller identity and original Logix generation boundary.
use super::EipClient;
use crate::{
    error::{EtherNetIpError, Result},
    protocol::{
        Decode,
        cip::{CipResponse, ControllerIdentity, MultipleServiceReplies},
    },
};
use std::sync::atomic::Ordering;

/// Explicit admitted symbolic service model; no profile is inferred from returned data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymbolicModel {
    /// Rockwell Logix metadata and controller-side Read Modify Write.
    Logix,
    /// Bare counted scalar services with no Logix templates or RMW capability.
    Counted,
}
/// One engineered profile and stable expected endpoint, bound to a session and route generation.
#[derive(Debug, Clone, Copy)]
pub struct ControllerPolicy {
    /// Explicit symbolic service model.
    pub model: SymbolicModel,
    /// Stable mandatory Identity Object attributes expected by engineering.
    pub identity: ControllerIdentity,
}
impl ControllerPolicy {
    pub(super) fn validate(self) -> Result<()> {
        if self.model == SymbolicModel::Logix
            && (self.identity.vendor_id != 1 || self.identity.device_type != 14)
        {
            return Err(EtherNetIpError::Protocol(
                "Logix requires an engineered Rockwell PLC identity".into(),
            ));
        }
        Ok(())
    }
}
/// Exact five controller change indicators, copied with the original operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Revision([u32; 5]);
impl TryFrom<&[u8]> for Revision {
    type Error = EtherNetIpError;
    fn try_from(reply: &[u8]) -> Result<Self> {
        let invalid =
            || EtherNetIpError::Protocol("Invalid native controller revision attributes".into());
        if reply.len() < 4 || reply[0] != 0x83 || reply[1] != 0 || reply[2] != 0 {
            return Err(invalid());
        }
        let mut rest = reply
            .get(4 + usize::from(reply[3]) * 2..)
            .ok_or_else(invalid)?;
        fn word(rest: &mut &[u8]) -> Option<u16> {
            let value = rest.get(..2)?;
            let result = u16::from_le_bytes([value[0], value[1]]);
            *rest = &rest[2..];
            Some(result)
        }
        if word(&mut rest) != Some(5) {
            return Err(invalid());
        }
        let mut values = [0u32; 5];
        for (index, attribute) in [1, 2, 3, 4, 10].into_iter().enumerate() {
            if word(&mut rest) != Some(attribute) || word(&mut rest) != Some(0) {
                return Err(invalid());
            }
            values[index] = if index < 2 {
                u32::from(word(&mut rest).ok_or_else(invalid)?)
            } else {
                let value = rest.get(..4).ok_or_else(invalid)?;
                let value = u32::from_le_bytes([value[0], value[1], value[2], value[3]]);
                rest = &rest[4..];
                value
            };
        }
        if !rest.is_empty() {
            return Err(invalid());
        }
        Ok(Self(values))
    }
}
#[derive(Clone, Copy)]
pub(super) struct Admission {
    pub(super) policy: ControllerPolicy,
    pub(super) session: u32,
    pub(super) generation: u64,
}
const IDENTITY: [u8; 6] = [1, 2, 0x20, 1, 0x24, 1];
const REVISION: [u8; 20] = [
    3, 3, 0x20, 0xAC, 0x25, 0, 1, 0, 5, 0, 1, 0, 2, 0, 3, 0, 4, 0, 10, 0,
];
impl EipClient {
    /// Check raw controller replies before projection or retained status ownership.
    fn check_controller_reply(&self, data: &[u8], service: u8) -> Result<()> {
        if let Some(operation) = self.operation.as_ref() {
            operation.check()?;
        }
        if data.len() < 4 || data[0] != service || data[1] != 0 {
            return Err(EtherNetIpError::Protocol(
                "Uncorrelated controller service header".into(),
            ));
        }
        let status_end = 4 + usize::from(data[3]) * 2;
        let status = data.get(..status_end).ok_or_else(|| {
            EtherNetIpError::Protocol("Truncated controller additional status".into())
        })?;
        if data[2] != 0 {
            return Err(EtherNetIpError::RemoteReply(CipResponse::decode(
                &mut &*status,
            )?));
        }
        Ok(())
    }

    pub(super) fn observe_controller_identity(&self, data: &[u8]) -> Result<ControllerIdentity> {
        self.check_controller_reply(data, 0x81)?;
        let reply = CipResponse::decode(&mut &*data)?;
        let identity = ControllerIdentity::try_from(&reply)?;
        if let Some(operation) = self.operation.as_ref() {
            operation.check()?;
        }
        Ok(identity)
    }

    fn observe_controller_revision(&self, data: &[u8]) -> Result<Revision> {
        self.check_controller_reply(data, 0x83)?;
        let revision = Revision::try_from(data)?;
        if let Some(operation) = self.operation.as_ref() {
            operation.check()?;
        }
        Ok(revision)
    }

    /// Verify declared identity before admitting symbolic requests on this exact session/route.
    pub async fn admit_controller(&mut self, policy: ControllerPolicy) -> Result<()> {
        policy.validate()?;
        let session = self.session_handle();
        let prior_generation = self.controller_generation.fetch_add(1, Ordering::AcqRel);
        let controller_generation = prior_generation.wrapping_add(1);
        // Keep an explicitly invalid proof while probing. Failure must not turn
        // this owner into an unconfigured legacy caller or leave clones admitted.
        self.controller = Some(Admission {
            policy,
            session,
            generation: prior_generation,
        });
        self.advance_schema_generation();
        let actual = self.controller_identity().await?;
        if session != self.session_handle()
            || controller_generation != self.controller_generation.load(Ordering::Acquire)
        {
            return Err(EtherNetIpError::Protocol(
                "Session or route changed during controller admission".into(),
            ));
        }
        if actual != policy.identity {
            return Err(EtherNetIpError::ControllerIdentityMismatch {
                expected: policy.identity,
                actual,
            });
        }
        self.controller = Some(Admission {
            policy,
            session,
            generation: controller_generation,
        });
        Ok(())
    }
    pub(super) fn validate_controller_admission(&self) -> Result<()> {
        if let Some(admission) = self.controller
            && (admission.session != self.session_handle()
                || admission.generation != self.controller_generation.load(Ordering::Acquire))
        {
            return Err(EtherNetIpError::Protocol(
                "Controller admission no longer matches session/route generation".into(),
            ));
        }
        Ok(())
    }

    pub(super) async fn controller_snapshot(&self) -> Result<Option<Revision>> {
        let Some(admission) = self.controller else {
            return Ok(None);
        };
        self.validate_controller_admission()?;
        let mut request = Vec::new();
        if admission.policy.model == SymbolicModel::Logix {
            request.extend_from_slice(&[0x0A, 2, 0x20, 2, 0x24, 1, 2, 0, 6, 0, 12, 0]);
            request.extend_from_slice(&IDENTITY);
            request.extend_from_slice(&REVISION);
        } else {
            request.extend_from_slice(&IDENTITY);
        }
        let response = self.send_metadata_request(&request).await?;
        let data = self.extract_cip_from_response(&response, request[0] | 0x80)?;
        let (identity, revision) = if admission.policy.model == SymbolicModel::Logix {
            let replies = MultipleServiceReplies::new(&data, 2)?;
            let mut leaves = replies.replies();
            let identity = leaves
                .next()
                .ok_or_else(|| EtherNetIpError::Protocol("Missing identity guard leaf".into()))?;
            let revision = leaves
                .next()
                .ok_or_else(|| EtherNetIpError::Protocol("Missing revision guard leaf".into()))?;
            (
                self.observe_controller_identity(identity)?,
                Some(self.observe_controller_revision(revision)?),
            )
        } else {
            (self.observe_controller_identity(&data)?, None)
        };
        if identity != admission.policy.identity {
            self.controller_generation.fetch_add(1, Ordering::AcqRel);
            self.advance_schema_generation();
            return Err(EtherNetIpError::ControllerIdentityMismatch {
                expected: admission.policy.identity,
                actual: identity,
            });
        }
        if admission.session != self.session_handle()
            || admission.generation != self.controller_generation.load(Ordering::Acquire)
        {
            return Err(EtherNetIpError::Protocol(
                "Controller session/route changed during guarded operation".into(),
            ));
        }
        Ok(revision)
    }
    pub(super) async fn require_controller_snapshot(
        &self,
        expected: Option<Revision>,
    ) -> Result<()> {
        if self.controller_snapshot().await? != expected {
            self.refresh_schema().await;
            return Err(EtherNetIpError::Protocol(
                "Controller revision changed; original operation cannot be published or replayed"
                    .into(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controller_generation_requires_every_successful_attribute_and_exact_count() -> Result<()> {
        let mut raw = vec![0x83, 0, 0, 0, 5, 0];
        for (index, attribute) in [1u16, 2, 3, 4, 10].into_iter().enumerate() {
            raw.extend_from_slice(&attribute.to_le_bytes());
            raw.extend_from_slice(&[0, 0]);
            if index < 2 {
                raw.extend_from_slice(&1u16.to_le_bytes());
            } else {
                raw.extend_from_slice(&1u32.to_le_bytes());
            }
        }
        let original = Revision::try_from(raw.as_slice())?;
        for length in 0..raw.len() {
            assert!(Revision::try_from(&raw[..length]).is_err());
        }
        let mut changed = raw.clone();
        changed[40] = 2;
        assert_ne!(original, Revision::try_from(changed.as_slice())?);
        for (index, value) in [(4, 2), (6, 2), (8, 1), (0, 0xCC)] {
            let mut wrong = raw.clone();
            wrong[index] = value;
            assert!(Revision::try_from(wrong.as_slice()).is_err());
        }
        Ok(())
    }

    #[test]
    fn identity_service_refusals_and_inconsistent_profile_declarations_fail_closed() -> Result<()> {
        let client = EipClient::new_unconnected_for_testing();
        assert!(
            matches!(client.observe_controller_identity(&[0x81, 0, 8, 1, 0x34, 0x12]),
            Err(EtherNetIpError::RemoteReply(reply)) if reply.service == 0x81 && reply.status == 8)
        );
        assert!(
            client
                .observe_controller_identity(&[0xCC, 0, 0, 0])
                .is_err()
        );
        let expected = ControllerIdentity {
            vendor_id: 2,
            device_type: 14,
            product_code: 0,
            revision_major: 1,
            revision_minor: 0,
            serial_number: 0,
        };
        assert!(
            ControllerPolicy {
                model: SymbolicModel::Logix,
                identity: expected
            }
            .validate()
            .is_err()
        );
        assert!(
            ControllerPolicy {
                model: SymbolicModel::Counted,
                identity: expected
            }
            .validate()
            .is_ok()
        );
        Ok(())
    }
}
