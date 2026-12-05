//! Keep CRL evidence comparison on the original host's durable authority.

use super::{
    abi::{
        NgCrlBatch, NgCrlGeneration, NgDeadline, NgHostRevocationAuthority, NgHostRevocationRead,
        NgOperationHandle, NgOperationKey, NgRevocationAdmission, NG_CRL_GENERATION_SIZE,
        NG_REVOCATION_ADMIT, NG_STATUS_CONFIGURATION, NG_STATUS_EXPIRED, NG_STATUS_INVALID_BUFFER,
        NG_STATUS_OK, NG_STATUS_RESOURCE_LIMIT, NG_STATUS_REVOCATION_CAPACITY,
        NG_STATUS_REVOCATION_VALIDATION,
    },
    client::{Call, Controls, Expectation},
    operation::Retained,
};
use crate::{
    admission::ByteBudget,
    allocation::{mutable::Mutable, Buffer},
    error::{DriverError, DriverResult},
    revocation::{Authority, Context, CrlGeneration},
};

use std::{
    ffi::c_void,
    num::NonZeroU64,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};
use tokio::time;

type Check = unsafe extern "C" fn(*mut c_void, NgCrlBatch) -> u32;
type Admit =
    unsafe extern "C" fn(*mut c_void, NgRevocationAdmission, *mut NgOperationHandle) -> u32;

impl From<CrlGeneration> for NgCrlGeneration {
    fn from(value: CrlGeneration) -> Self {
        Self {
            scope: value.scope,
            number: value.number.into(),
            reserved: 0,
            fingerprint: value.fingerprint,
            this_update: value.this_update,
            next_update: value.next_update,
        }
    }
}

impl TryFrom<&NgCrlGeneration> for CrlGeneration {
    type Error = u32;

    fn try_from(raw: &NgCrlGeneration) -> Result<Self, Self::Error> {
        if raw.reserved != 0 {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        Ok(Self {
            scope: raw.scope,
            number: raw.number.into(),
            fingerprint: raw.fingerprint,
            this_update: raw.this_update,
            next_update: raw.next_update,
        })
    }
}

impl From<NgCrlGeneration> for [u8; NG_CRL_GENERATION_SIZE] {
    fn from(record: NgCrlGeneration) -> Self {
        let mut bytes = [0; NG_CRL_GENERATION_SIZE];
        bytes[..32].copy_from_slice(&record.scope);
        bytes[32..52].copy_from_slice(&record.number);
        bytes[52..56].copy_from_slice(&record.reserved.to_le_bytes());
        bytes[56..88].copy_from_slice(&record.fingerprint);
        bytes[88..96].copy_from_slice(&record.this_update.to_le_bytes());
        bytes[96..].copy_from_slice(&record.next_update.to_le_bytes());
        bytes
    }
}

impl TryFrom<&[u8]> for NgCrlGeneration {
    type Error = u32;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        if bytes.len() != NG_CRL_GENERATION_SIZE {
            return Err(NG_STATUS_INVALID_BUFFER);
        }
        let invalid = |_| NG_STATUS_INVALID_BUFFER;
        Ok(Self {
            scope: bytes[..32].try_into().map_err(invalid)?,
            number: bytes[32..52].try_into().map_err(invalid)?,
            reserved: u32::from_le_bytes(bytes[52..56].try_into().map_err(invalid)?),
            fingerprint: bytes[56..88].try_into().map_err(invalid)?,
            this_update: i64::from_le_bytes(bytes[88..96].try_into().map_err(invalid)?),
            next_update: i64::from_le_bytes(bytes[96..].try_into().map_err(invalid)?),
        })
    }
}

/// A pre-installation authority that can only compare evidence to the original floor.
pub struct NativeRevocationCheck {
    owner: Retained,
    original: ByteBudget,
    check: Check,
}

impl NativeRevocationCheck {
    /// Retain the original read-only floor.
    ///
    /// # Safety
    /// The exact installed host context stays published through retain.
    pub unsafe fn from_abi(raw: NgHostRevocationRead, original: &ByteBudget) -> Result<Self, u32> {
        let check = raw.check.ok_or(NG_STATUS_INVALID_BUFFER)?;
        // SAFETY: The installing host publishes the exact original floor context.
        let owner = unsafe { Retained::open(raw.owner) }?;
        Ok(Self {
            owner,
            original: original.clone(),
            check,
        })
    }
}

/// Retain the original authority for durable CRL comparison and admission.
pub struct NativeRevocationAuthority {
    read: NativeRevocationCheck,
    admit: Admit,
    controls: Controls,
    generation: NonZeroU64,
    next: AtomicU64,
}

impl NativeRevocationAuthority {
    /// Retain the original authority before any comparison.
    ///
    /// # Safety
    /// This complete table comes from the installing host, which keeps it published through retain.
    pub unsafe fn from_abi(
        raw: NgHostRevocationAuthority,
        original: &ByteBudget,
    ) -> Result<Self, u32> {
        let (Some(admit), Some(cancel), Some(release), Some(generation)) = (
            raw.admit,
            raw.cancel,
            raw.release,
            NonZeroU64::new(raw.generation),
        ) else {
            return Err(NG_STATUS_INVALID_BUFFER);
        };
        // SAFETY: The installing host keeps the original context published.
        let read = unsafe {
            NativeRevocationCheck::from_abi(
                NgHostRevocationRead {
                    owner: raw.owner,
                    check: raw.check,
                },
                original,
            )
        }?;
        Ok(Self {
            read,
            admit,
            controls: Controls { cancel, release },
            generation,
            next: AtomicU64::new(1),
        })
    }
}

#[async_trait::async_trait]
impl Authority for NativeRevocationCheck {
    fn check(&self, evidence: &[CrlGeneration]) -> DriverResult<()> {
        let raw = Buffer::try_new(&self.original, evidence.len(), |index| {
            evidence[index].into()
        })
        .map_err(|_| DriverError::DataAdmission)?;
        let batch = NgCrlBatch {
            generations: raw.as_ptr(),
            count: raw.len() as u64,
        };
        // SAFETY: This retains the original host and admits the immutable batch through return.
        match unsafe { (self.check)(self.owner.context(), batch) } {
            NG_STATUS_OK => Ok(()),
            code => Err(revocation_error(code)),
        }
    }

    async fn admit(&self, _: Vec<CrlGeneration>, _: Context) -> DriverResult<()> {
        Err(DriverError::ServiceUnavailable)
    }
}

#[async_trait::async_trait]
impl Authority for NativeRevocationAuthority {
    fn check(&self, evidence: &[CrlGeneration]) -> DriverResult<()> {
        self.read.check(evidence)
    }

    async fn admit(&self, evidence: Vec<CrlGeneration>, context: Context) -> DriverResult<()> {
        if context.cancel.is_cancelled() {
            return Err(DriverError::ServiceUnavailable);
        }
        if Instant::now() >= context.deadline {
            return Err(DriverError::Timeout(Duration::ZERO));
        }
        let bytes = evidence
            .len()
            .checked_mul(NG_CRL_GENERATION_SIZE)
            .ok_or(DriverError::DataAdmission)?;
        let mut body = Mutable::with_capacity(&self.read.original, bytes)
            .map_err(|_| DriverError::DataAdmission)?;
        for item in evidence {
            let packed: [u8; NG_CRL_GENERATION_SIZE] = NgCrlGeneration::from(item).into();
            body.extend(&packed)
                .map_err(|_| DriverError::DataAdmission)?;
        }
        let key = NgOperationKey {
            id: self
                .next
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
                .map_err(|_| DriverError::DataAdmission)?,
            generation: self.generation.get(),
        };
        let call = Call::dispatch(
            &self.read.original,
            key,
            NG_REVOCATION_ADMIT,
            body.freeze(),
            self.controls,
            Expectation::Payload,
            |operation, output| {
                let deadline = NgDeadline::borrow(Some(&context.deadline));
                // SAFETY: This retained host borrows the original input, deadline and output.
                unsafe {
                    (self.admit)(
                        self.read.owner.context(),
                        NgRevocationAdmission {
                            operation,
                            deadline,
                        },
                        output,
                    )
                }
            },
        )
        .map_err(revocation_error)?;
        let confirmed = tokio::select! {
            biased;
            _ = context.cancel.cancelled() => return Err(DriverError::ServiceUnavailable),
            result = time::timeout_at(context.deadline.into(), call.payload()) => result,
        }
        .map_err(|_| DriverError::Timeout(Duration::ZERO))?
        .map_err(revocation_error)?;
        match confirmed {
            None => Ok(()),
            Some(_) => Err(DriverError::ServiceUnavailable),
        }
    }
}

fn revocation_error(code: u32) -> DriverError {
    match code {
        NG_STATUS_REVOCATION_VALIDATION => {
            DriverError::ValidationError("original CRL floor rejected complete evidence".into())
        }
        NG_STATUS_CONFIGURATION => {
            DriverError::ConfigurationError("original CRL floor rejected the configuration".into())
        }
        NG_STATUS_REVOCATION_CAPACITY | NG_STATUS_RESOURCE_LIMIT => {
            DriverError::ResourceExhausted {
                resource: "original CRL floor".into(),
            }
        }
        NG_STATUS_EXPIRED => DriverError::Timeout(Duration::ZERO),
        _ => DriverError::ServiceUnavailable,
    }
}
