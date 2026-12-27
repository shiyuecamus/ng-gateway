//! Exact committed source roles, independent of model or document interpretation.

use crate::{
    admission::{ByteBudget, ByteLease},
    allocation::BackingOwner,
    engineering::{CapturedDeclarationProvenance, NsdIdentity, Original, Provenance},
    ffi::abi::{
        NgByteSlice, NgEngineeringOriginalView, NgNsdOriginalIdentity, NgSampleUtc,
        NG_ORIGINAL_DOCUMENT, NG_ORIGINAL_DRAFT_MMS, NG_ORIGINAL_MMS,
        NG_ORIGINAL_MMS_DECLARATION_PRESENT, NG_ORIGINAL_NSD, NG_ORIGINAL_NSD_APPLICABILITY,
        NG_ORIGINAL_NSD_DATA, NG_ORIGINAL_NSD_SERVICE, NG_ORIGINAL_SCL, NG_STATUS_CONFIGURATION,
        NG_STATUS_INVALID_BUFFER, NG_STATUS_RESOURCE_LIMIT,
    },
};

use chrono::{DateTime, Utc};
use std::{slice, str};
use uuid::Uuid;

impl NgEngineeringOriginalView {
    pub(in crate::ffi) fn borrow(original: &Original) -> Self {
        let mut result = Self {
            digest: original.digest.into(),
            bytes: bytes(&original.bytes),
            profile_or_schema: NgByteSlice::absent(),
            nsd_identity: NgNsdOriginalIdentity::absent(),
            capture_id: [0; 16],
            declaration_digest: [0; 32],
            configuration_revision: 0,
            configuration_epoch: 0,
            association_epoch: 0,
            started_at: NgSampleUtc::default(),
            completed_at: NgSampleUtc::default(),
            channel_id: 0,
            draft_id: [0; 16],
            draft_revision: 0,
            draft_endpoint: NgByteSlice::absent(),
            draft_driver_sha256: [0; 32],
            role: NG_ORIGINAL_DOCUMENT,
            flags: 0,
            reserved: 0,
        };
        match original.provenance() {
            Provenance::Document => {}
            Provenance::Scl { profile } => {
                result.role = NG_ORIGINAL_SCL;
                result.profile_or_schema = bytes(profile.as_bytes());
            }
            Provenance::Nsd { schema, identity } => {
                result.role = NG_ORIGINAL_NSD;
                result.profile_or_schema = bytes(schema.as_bytes());
                result.nsd_identity = NgNsdOriginalIdentity::borrow(identity);
            }
            Provenance::DraftMms {
                draft_id,
                draft_revision,
                endpoint,
                driver_sha256,
                capture_id,
                configuration_epoch,
                association_epoch,
                started_at,
                completed_at,
            } => {
                result.role = NG_ORIGINAL_DRAFT_MMS;
                result.draft_id = *draft_id.as_bytes();
                result.draft_revision = *draft_revision;
                result.draft_endpoint = bytes(endpoint.as_bytes());
                result.draft_driver_sha256 = *driver_sha256;
                result.capture_id = *capture_id.as_bytes();
                result.configuration_epoch = *configuration_epoch;
                result.association_epoch = *association_epoch;
                result.started_at = Some(*started_at).into();
                result.completed_at = Some(*completed_at).into();
            }
            Provenance::Mms {
                channel_id,
                configuration_revision,
                capture_id,
                configuration_epoch,
                association_epoch,
                started_at,
                completed_at,
                declarations,
            } => {
                result.role = NG_ORIGINAL_MMS;
                result.channel_id = *channel_id;
                result.configuration_revision = *configuration_revision;
                result.capture_id = *capture_id.as_bytes();
                result.configuration_epoch = *configuration_epoch;
                result.association_epoch = *association_epoch;
                result.started_at = Some(*started_at).into();
                result.completed_at = Some(*completed_at).into();
                if let CapturedDeclarationProvenance::Published { snapshot_digest } = declarations {
                    result.flags = NG_ORIGINAL_MMS_DECLARATION_PRESENT;
                    result.declaration_digest = (*snapshot_digest).into();
                }
            }
        }
        result
    }

    /// # Safety
    /// The exact original owner keeps each borrowed metadata extent valid.
    pub(in crate::ffi) unsafe fn receive_provenance(
        &self,
        budget: &ByteBudget,
    ) -> Result<BackingOwner<Provenance, ByteLease>, u32> {
        if self.role != NG_ORIGINAL_NSD && !self.nsd_identity.is_absent() {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        if self.role != NG_ORIGINAL_DRAFT_MMS
            && (self.draft_id != [0; 16]
                || self.draft_revision != 0
                || !self.draft_endpoint.is_absent()
                || self.draft_driver_sha256 != [0; 32])
        {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        if !matches!(self.role, NG_ORIGINAL_DRAFT_MMS | NG_ORIGINAL_MMS) && !self.mms_absent()? {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        let mut credit = ByteLease::new(budget.clone());
        let source = match self.role {
            NG_ORIGINAL_DOCUMENT if self.profile_or_schema.is_absent() => Provenance::Document,
            NG_ORIGINAL_SCL => {
                // SAFETY: The original lends the complete role-specific profile.
                Provenance::Scl {
                    // SAFETY: The caller lends the SCL profile through conversion and the receiver checks its length.
                    profile: unsafe { receive_text(self.profile_or_schema, &mut credit) }?,
                }
            }
            NG_ORIGINAL_NSD => {
                // SAFETY: The original lends both complete source-role records.
                let (schema, identity) = unsafe {
                    (
                        receive_text(self.profile_or_schema, &mut credit)?,
                        self.nsd_identity.receive(&mut credit)?,
                    )
                };
                identity
                    .validate(&schema)
                    .map_err(|_| NG_STATUS_CONFIGURATION)?;
                Provenance::Nsd { schema, identity }
            }
            NG_ORIGINAL_DRAFT_MMS if self.profile_or_schema.is_absent() => {
                if self.draft_endpoint.len > 128 {
                    return Err(NG_STATUS_INVALID_BUFFER);
                }
                // SAFETY: The caller lends this complete bounded endpoint during synchronous decoding.
                let endpoint = unsafe { receive_text(self.draft_endpoint, &mut credit) }?;
                let draft_id = Uuid::from_bytes(self.draft_id);
                let capture_id = Uuid::from_bytes(self.capture_id);
                let started_at = Option::<DateTime<Utc>>::try_from(self.started_at)?
                    .ok_or(NG_STATUS_INVALID_BUFFER)?;
                let completed_at = Option::<DateTime<Utc>>::try_from(self.completed_at)?
                    .ok_or(NG_STATUS_INVALID_BUFFER)?;
                if self.draft_revision > i64::MAX as u64
                    || self.draft_revision != self.configuration_epoch
                    || draft_id.is_nil()
                    || capture_id.is_nil()
                    || self.channel_id != 0
                    || self.configuration_revision != 0
                    || self.configuration_epoch == 0
                    || self.association_epoch == 0
                    || self.flags != 0
                    || self.declaration_digest != [0; 32]
                    || self.draft_driver_sha256 == [0; 32]
                    || completed_at < started_at
                    || endpoint
                        .parse::<std::net::SocketAddr>()
                        .ok()
                        .is_none_or(|v| {
                            v.to_string() != endpoint
                                || v.port() == 0
                                || v.ip().is_unspecified()
                                || v.ip().is_multicast()
                        })
                {
                    return Err(NG_STATUS_INVALID_BUFFER);
                }
                Provenance::DraftMms {
                    draft_id,
                    draft_revision: self.draft_revision,
                    endpoint,
                    driver_sha256: self.draft_driver_sha256,
                    capture_id,
                    configuration_epoch: self.configuration_epoch,
                    association_epoch: self.association_epoch,
                    started_at,
                    completed_at,
                }
            }
            NG_ORIGINAL_MMS if self.profile_or_schema.is_absent() => self.mms()?,
            _ => return Err(NG_STATUS_INVALID_BUFFER),
        };
        Ok(BackingOwner::new(source, credit))
    }

    fn mms_absent(&self) -> Result<bool, u32> {
        Ok(self.flags == 0
            && self.channel_id == 0
            && self.configuration_revision == 0
            && self.configuration_epoch == 0
            && self.association_epoch == 0
            && self.capture_id == [0; 16]
            && self.declaration_digest == [0; 32]
            && Option::<DateTime<Utc>>::try_from(self.started_at)?.is_none()
            && Option::<DateTime<Utc>>::try_from(self.completed_at)?.is_none())
    }

    fn mms(&self) -> Result<Provenance, u32> {
        let declarations = match self.flags {
            0 if self.declaration_digest == [0; 32] => CapturedDeclarationProvenance::Unrecorded {},
            NG_ORIGINAL_MMS_DECLARATION_PRESENT => CapturedDeclarationProvenance::Published {
                snapshot_digest: self.declaration_digest.into(),
            },
            _ => return Err(NG_STATUS_INVALID_BUFFER),
        };
        let started_at =
            Option::<DateTime<Utc>>::try_from(self.started_at)?.ok_or(NG_STATUS_INVALID_BUFFER)?;
        let completed_at = Option::<DateTime<Utc>>::try_from(self.completed_at)?
            .ok_or(NG_STATUS_INVALID_BUFFER)?;
        let capture_id = Uuid::from_bytes(self.capture_id);
        if self.channel_id <= 0
            || self.configuration_revision == 0
            || self.configuration_epoch == 0
            || self.association_epoch == 0
            || capture_id.is_nil()
            || started_at > completed_at
        {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        Ok(Provenance::Mms {
            channel_id: self.channel_id,
            configuration_revision: self.configuration_revision,
            configuration_epoch: self.configuration_epoch,
            association_epoch: self.association_epoch,
            capture_id,
            started_at,
            completed_at,
            declarations,
        })
    }
}

impl NgNsdOriginalIdentity {
    fn absent() -> Self {
        Self {
            namespace: NgByteSlice::absent(),
            namespace_type: NgByteSlice::absent(),
            publication_stage: NgByteSlice::absent(),
            date: NgByteSlice::absent(),
            version: 0,
            revision_unicode: 0,
            release: 0,
            role: 0,
        }
    }

    fn is_absent(&self) -> bool {
        self.namespace.is_absent()
            && self.namespace_type.is_absent()
            && self.publication_stage.is_absent()
            && self.date.is_absent()
            && self.version == 0
            && self.revision_unicode == 0
            && self.release == 0
            && self.role == 0
    }

    fn borrow(identity: &NsdIdentity) -> Self {
        match identity {
            NsdIdentity::Data {
                namespace,
                namespace_type,
                version,
                revision,
                release,
                publication_stage,
            } => Self {
                namespace: bytes(namespace.as_bytes()),
                namespace_type: namespace_type
                    .as_ref()
                    .map_or_else(NgByteSlice::absent, |name| bytes(name.as_bytes())),
                publication_stage: bytes(publication_stage.as_bytes()),
                version: u32::from(*version),
                revision_unicode: u32::from(*revision),
                release: u32::from(*release),
                role: NG_ORIGINAL_NSD_DATA,
                ..Self::absent()
            },
            NsdIdentity::Service {
                namespace,
                version,
                revision,
                release,
                publication_stage,
            } => Self {
                namespace: bytes(namespace.as_bytes()),
                publication_stage: bytes(publication_stage.as_bytes()),
                version: u32::from(*version),
                revision_unicode: u32::from(*revision),
                release: u32::from(*release),
                role: NG_ORIGINAL_NSD_SERVICE,
                ..Self::absent()
            },
            NsdIdentity::Applicability { version, date } => Self {
                version: *version,
                date: bytes(date.as_bytes()),
                role: NG_ORIGINAL_NSD_APPLICABILITY,
                ..Self::absent()
            },
        }
    }

    /// # Safety
    /// The committed namespace identity retains every role-specific borrowed field.
    unsafe fn receive(&self, credit: &mut ByteLease) -> Result<NsdIdentity, u32> {
        if self.role == NG_ORIGINAL_NSD_APPLICABILITY {
            if !self.namespace.is_absent()
                || !self.namespace_type.is_absent()
                || !self.publication_stage.is_absent()
                || self.revision_unicode != 0
                || self.release != 0
            {
                return Err(NG_STATUS_INVALID_BUFFER);
            }
            // SAFETY: This applicability role retains its complete original date field.
            let date = unsafe { receive_text(self.date, credit) }?;
            return Ok(NsdIdentity::Applicability {
                version: self.version,
                date,
            });
        }
        if !self.date.is_absent()
            || !matches!(self.role, NG_ORIGINAL_NSD_DATA | NG_ORIGINAL_NSD_SERVICE)
        {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        let version = u16::try_from(self.version).map_err(|_| NG_STATUS_INVALID_BUFFER)?;
        let revision = char::from_u32(self.revision_unicode).ok_or(NG_STATUS_INVALID_BUFFER)?;
        let release = u8::try_from(self.release).map_err(|_| NG_STATUS_INVALID_BUFFER)?;
        // SAFETY: The retained original supplies all committed component fields.
        let (namespace, publication_stage) = unsafe {
            (
                receive_text(self.namespace, credit)?,
                receive_text(self.publication_stage, credit)?,
            )
        };
        match self.role {
            NG_ORIGINAL_NSD_DATA => {
                let namespace_type = if self.namespace_type.is_absent() {
                    None
                } else {
                    // SAFETY: The original also retains its optional namespace type.
                    Some(unsafe { receive_text(self.namespace_type, credit) }?)
                };
                Ok(NsdIdentity::Data {
                    namespace,
                    namespace_type,
                    version,
                    revision,
                    release,
                    publication_stage,
                })
            }
            NG_ORIGINAL_NSD_SERVICE if self.namespace_type.is_absent() => {
                Ok(NsdIdentity::Service {
                    namespace,
                    version,
                    revision,
                    release,
                    publication_stage,
                })
            }
            _ => Err(NG_STATUS_INVALID_BUFFER),
        }
    }
}

fn bytes(input: &[u8]) -> NgByteSlice {
    NgByteSlice {
        data: input.as_ptr(),
        len: input.len() as u64,
    }
}

/// # Safety
/// The original store keeps the complete raw extent live.
unsafe fn receive_text(raw: NgByteSlice, credit: &mut ByteLease) -> Result<String, u32> {
    let length = usize::try_from(raw.len).map_err(|_| NG_STATUS_INVALID_BUFFER)?;
    if raw.data.is_null() || length > isize::MAX as usize {
        return Err(NG_STATUS_INVALID_BUFFER);
    }
    if !credit.grow(length) {
        return Err(NG_STATUS_RESOURCE_LIMIT);
    }
    // SAFETY: The original store lends this exact bounded extent for the synchronous copy.
    let input = str::from_utf8(unsafe { slice::from_raw_parts(raw.data, length) })
        .map_err(|_| NG_STATUS_INVALID_BUFFER)?;
    let mut text = String::new();
    text.try_reserve_exact(length)
        .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
    if text.capacity() != length {
        return Err(NG_STATUS_RESOURCE_LIMIT);
    }
    text.push_str(input);
    Ok(text)
}
