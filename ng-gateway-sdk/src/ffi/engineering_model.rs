//! Borrow verified model originals and the exact installed parser bounds.

use super::{
    abi::{
        NgByteSlice, NgDeadline, NgEngineeringModelInputRequest, NgEngineeringModelInputView,
        NgEngineeringOriginalView, NgHostEngineeringModelInputs, NgNativeObject, NgOperationHandle,
        NgOperationKey, NG_ENGINEERING_READ_MODEL_INPUT, NG_OBJECT_ENGINEERING_MODEL_INPUT,
        NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_RESOURCE_LIMIT,
    },
    client::{ByteExtent, Call, Controls, Expectation, HostObject, ReleaseObject},
    engineering_original::{check, read_error},
    object::OfferedObject,
    operation::{Reply, Retained},
    owned, wire,
};
use crate::{
    admission::{ByteBudget, ByteLease},
    allocation::Shared,
    engineering::{
        declarations::{IedContract, MAX_CONTRACT_BYTES},
        model_input::{ModelBounds, ModelInput},
        AssetDigest, CapturedDeclarationProvenance, Compiled, DeclarationSource, Original,
        Provenance, ReadContext,
    },
    error::{DriverError, DriverResult},
    ffi::owned::Prepared,
};
use tokio::time;

use bytes::Bytes;
use std::{
    ffi::c_void,
    mem::{size_of, MaybeUninit},
    num::NonZeroU64,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

type Read = unsafe extern "C" fn(
    *mut c_void,
    NgEngineeringModelInputRequest,
    *mut NgOperationHandle,
) -> u32;
type View = unsafe extern "C" fn(NgNativeObject, *mut NgEngineeringModelInputView) -> u32;

/// Retain the installed host's source verifier for original model input.
pub struct NativeEngineeringModelInputs {
    owner: Retained,
    read: Read,
    view: View,
    controls: Controls,
    release_input: ReleaseObject,
    generation: NonZeroU64,
    next: AtomicU64,
    original: ByteBudget,
}

impl NativeEngineeringModelInputs {
    /// Install the original host's source verifier.
    ///
    /// # Safety
    /// The exact host-issued original table remains published through retention.
    pub unsafe fn from_abi(
        raw: NgHostEngineeringModelInputs,
        original: &ByteBudget,
    ) -> Result<Self, u32> {
        let (
            Some(read),
            Some(view),
            Some(cancel),
            Some(release),
            Some(release_input),
            Some(generation),
        ) = (
            raw.read,
            raw.view,
            raw.cancel,
            raw.release,
            raw.release_input,
            NonZeroU64::new(raw.generation),
        )
        else {
            return Err(NG_STATUS_INVALID_BUFFER);
        };
        // SAFETY: The host keeps its complete original source owner published during retention.
        let owner = unsafe { Retained::open(raw.owner) }?;
        Ok(Self {
            owner,
            read,
            view,
            controls: Controls { cancel, release },
            release_input,
            generation,
            next: AtomicU64::new(1),
            original: original.clone(),
        })
    }

    /// Read the original after the host validates its digest and role-specific evidence.
    pub async fn read(
        &self,
        digest: AssetDigest,
        context: ReadContext,
    ) -> DriverResult<ModelInput> {
        check(&context)?;
        let id = self
            .next
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| DriverError::DataAdmission)?;
        let key = NgOperationKey {
            id,
            generation: self.generation.get(),
        };
        let operation = Call::dispatch(
            &self.original,
            key,
            NG_ENGINEERING_READ_MODEL_INPUT,
            Bytes::new(),
            self.controls,
            Expectation::Object {
                kind: NG_OBJECT_ENGINEERING_MODEL_INPUT,
                release: self.release_input,
            },
            |operation, output| {
                // SAFETY: The exact original scope, deadline and result remain published during dispatch.
                unsafe {
                    (self.read)(
                        self.owner.context(),
                        NgEngineeringModelInputRequest {
                            operation,
                            digest: digest.into(),
                            deadline: NgDeadline::borrow(Some(&context.deadline)),
                            max_bytes: context.max_bytes as u64,
                            max_model_bytes: context.max_model_bytes as u64,
                        },
                        output,
                    )
                }
            },
        )
        .map_err(read_error)?;
        let object = tokio::select! {
            biased;
            _ = context.cancel.cancelled() => return Err(DriverError::ServiceUnavailable),
            _ = time::sleep_until(context.deadline.into()) => return Err(DriverError::Timeout(Duration::ZERO)),
            result = operation.object() => result.map_err(read_error)?,
        };
        let mut raw = MaybeUninit::<NgEngineeringModelInputView>::zeroed();
        // SAFETY: This exact issued source remains retained during the borrowed projection.
        let status = unsafe { (self.view)(object.borrow(), raw.as_mut_ptr()) };
        if status != NG_STATUS_OK {
            return Err(read_error(status));
        }
        // SAFETY: The initialized record uses zero-valid integers and raw pointers.
        let source = unsafe { raw.assume_init() };
        if source.source.digest != <[u8; 32]>::from(digest)
            || source.source.reserved != 0
            || source.source.bytes.len == 0
        {
            return Err(read_error(NG_STATUS_INVALID_BUFFER));
        }
        let extent =
            ByteExtent::receive(source.source.bytes, context.max_bytes).map_err(read_error)?;
        // SAFETY: The issued object retains every original provenance field for this copy.
        let provenance =
            unsafe { source.source.receive_provenance(&self.original) }.map_err(read_error)?;
        let normalization_limit =
            usize::try_from(source.normalization_limit).map_err(|_| DriverError::DataAdmission)?;
        let bounds = match &*provenance {
            Provenance::Scl { .. }
                if source.nsd_limits == Default::default()
                    && source.mms_max_model_bytes == 0
                    && source.captured_contract.is_absent()
                    && source.source.bytes.len <= source.normalization_limit
                    && source.scl_limits.max_input_bytes > 0
                    && source.scl_limits.max_input_bytes <= source.normalization_limit
                    && source.scl_limits.max_model_bytes > 0
                    && source.scl_limits.max_model_bytes <= context.max_model_bytes as u64 =>
            {
                ModelBounds::Scl {
                    normalization_limit,
                    limits: source.scl_limits,
                }
            }
            Provenance::Nsd { .. }
                if source.scl_limits == Default::default()
                    && normalization_limit == 0
                    && source.mms_max_model_bytes == 0
                    && source.captured_contract.is_absent()
                    && source.nsd_limits.max_input_bytes == source.source.bytes.len
                    && source.nsd_limits.max_bytes > 0
                    && source.nsd_limits.max_bytes <= context.max_model_bytes as u64 =>
            {
                ModelBounds::Nsd(source.nsd_limits)
            }
            Provenance::Mms { .. } | Provenance::DraftMms { .. }
                if source.scl_limits == Default::default()
                    && source.nsd_limits == Default::default()
                    && normalization_limit == 0
                    && source.mms_max_model_bytes > 0
                    && source.mms_max_model_bytes <= context.max_model_bytes as u64 =>
            {
                ModelBounds::Mms {
                    max_bytes: usize::try_from(source.mms_max_model_bytes)
                        .map_err(|_| DriverError::DataAdmission)?,
                }
            }
            _ => return Err(read_error(NG_STATUS_INVALID_BUFFER)),
        };
        let (bytes, declarations) = match &*provenance {
            Provenance::Mms {
                declarations: CapturedDeclarationProvenance::Published { snapshot_digest },
                ..
            } => self.receive_contract(
                object,
                extent,
                source.captured_contract,
                *snapshot_digest,
                &provenance,
            )?,
            Provenance::Mms { .. } | Provenance::DraftMms { .. }
                if source.captured_contract.is_absent() =>
            {
                // SAFETY: The issued model input retains the complete immutable original.
                (
                    unsafe { object.into_bytes(extent) },
                    DeclarationSource::Unrecorded,
                )
            }
            Provenance::Scl { .. } | Provenance::Nsd { .. } => {
                // SAFETY: The issued model input retains the complete immutable original.
                (
                    unsafe { object.into_bytes(extent) },
                    DeclarationSource::NotApplicable,
                )
            }
            _ => return Err(read_error(NG_STATUS_INVALID_BUFFER)),
        };
        check(&context)?;
        Ok(ModelInput {
            source: Original::received(digest, provenance, bytes),
            bounds,
            declarations,
        })
    }

    fn receive_contract(
        &self,
        object: HostObject,
        original: ByteExtent,
        wire: NgByteSlice,
        snapshot_digest: AssetDigest,
        provenance: &Provenance,
    ) -> DriverResult<(Bytes, DeclarationSource)> {
        if wire.len == 0 {
            return Err(read_error(NG_STATUS_INVALID_BUFFER));
        }
        let extent = ByteExtent::receive(wire, MAX_CONTRACT_BYTES).map_err(read_error)?;
        let mut local = self
            .original
            .reserve(MAX_CONTRACT_BYTES * 2)
            .ok_or_else(|| read_error(NG_STATUS_RESOURCE_LIMIT))?;
        // SAFETY: Both extents are immutable parts of this exact issued model input.
        let contract: IedContract = serde_json::from_slice(unsafe { extent.borrow(&object) })
            .map_err(|_| read_error(NG_STATUS_INVALID_BUFFER))?;
        let reserved = contract
            .retained_bytes()
            .ok()
            .and_then(|bytes| {
                bytes.checked_add(
                    size_of::<Compiled<IedContract>>()
                        + size_of::<ReceivedContract>()
                        + 2 * size_of::<usize>(),
                )
            })
            .filter(|bytes| *bytes <= local.bytes())
            .ok_or_else(|| read_error(NG_STATUS_RESOURCE_LIMIT))?;
        let host = Shared::try_new(&self.original, || object)
            .map_err(|_| read_error(NG_STATUS_RESOURCE_LIMIT))?;
        let declarations = DeclarationSource::Published {
            snapshot_digest,
            contract: Arc::new(Compiled::new(
                contract,
                reserved,
                Box::new(ReceivedContract {
                    _host: host.clone(),
                    _local: local
                        .split(reserved)
                        .ok_or_else(|| read_error(NG_STATUS_RESOURCE_LIMIT))?,
                }),
            )),
        };
        declarations.validate(provenance)?;
        drop(local);
        // SAFETY: The original host object remains shared by the two independent result owners.
        let bytes = unsafe { HostObject::shared_bytes(host, original) };
        Ok((bytes, declarations))
    }
}

struct ReceivedContract {
    _host: Shared<HostObject>,
    _local: ByteLease,
}

pub(super) struct HostedModelInput {
    input: ModelInput,
    declaration: Bytes,
}

/// Hold the already verified source and its original output permit.
pub fn offer(input: ModelInput, original: &ByteBudget) -> Result<Reply, u32> {
    let declaration = match &input.declarations {
        DeclarationSource::Published { contract, .. } => {
            wire::bounded_json(original, MAX_CONTRACT_BYTES, contract.model())
                .map_err(|_| NG_STATUS_RESOURCE_LIMIT)?
        }
        DeclarationSource::NotApplicable | DeclarationSource::Unrecorded => Bytes::new(),
    };
    let storage =
        Prepared::<HostedModelInput>::new(original).map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
    Ok(Reply::offered(OfferedObject::model_input(
        storage,
        HostedModelInput { input, declaration },
    )))
}

/// Borrow exact original bytes and the parser bounds from the originally issued source.
///
/// # Safety
/// The caller retains this exact source and lends all of the output exclusively.
pub unsafe extern "C" fn view(
    raw: NgNativeObject,
    output: *mut NgEngineeringModelInputView,
) -> u32 {
    if raw.kind != NG_OBJECT_ENGINEERING_MODEL_INPUT
        || raw.reserved != 0
        || output.is_null()
        || !output.is_aligned()
    {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The original store issued this exact live typed source.
    let Some(source) = (unsafe { owned::borrow::<HostedModelInput>(raw.handle) }) else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let (normalization_limit, scl_limits, nsd_limits, mms_max_model_bytes) =
        match source.input.bounds {
            ModelBounds::Scl {
                normalization_limit,
                limits,
            } => (normalization_limit as u64, limits, Default::default(), 0),
            ModelBounds::Nsd(limits) => (0, Default::default(), limits, 0),
            ModelBounds::Mms { max_bytes } => {
                (0, Default::default(), Default::default(), max_bytes as u64)
            }
        };
    let captured_contract = if source.declaration.is_empty() {
        NgByteSlice::absent()
    } else {
        NgByteSlice {
            data: source.declaration.as_ptr(),
            len: source.declaration.len() as u64,
        }
    };
    // SAFETY: Immutable backing stays live while the caller retains this source.
    unsafe {
        output.write(NgEngineeringModelInputView {
            source: NgEngineeringOriginalView::borrow(&source.input.source),
            normalization_limit,
            scl_limits,
            nsd_limits,
            mms_max_model_bytes,
            captured_contract,
        })
    };
    NG_STATUS_OK
}
