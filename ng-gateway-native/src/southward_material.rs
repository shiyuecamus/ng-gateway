//! Retain the original host's material work and immutable result admission.

use crate::{
    endpoint::Endpoint, engineering_compilation::EngineeringCompilerProvider,
    engineering_model::EngineeringModelInputProvider,
    engineering_original::EngineeringOriginalProvider, operation::NativeObject,
    plugin_identity::resident::ResidentImage, revocation::RevocationProvider,
};
use ng_gateway_runtime::{admission::ByteBudget, allocation::Shared};
use ng_gateway_sdk::{
    engineering::Originals,
    ffi::abi::{
        NgFactoryHandle, NgHostEngineeringSources, NgNativeObject, NgOperationHandle,
        NgRetainedContext, NgSouthwardMaterialRequest,
    },
};
use std::{io::Result as StdResult, num::NonZeroU64, sync::Arc, time::Instant};
use tokio::runtime::Handle;

pub(crate) type RetainedBytes = unsafe extern "C" fn(NgNativeObject, *mut u64) -> u32;

#[derive(Clone, Copy)]
pub(crate) struct MaterialCallbacks {
    pub(crate) start: unsafe extern "C" fn(
        NgFactoryHandle,
        NgSouthwardMaterialRequest,
        *mut NgOperationHandle,
    ) -> u32,
    pub(crate) retained: RetainedBytes,
}

/// The already admitted original byte permit for one immutable material result.
pub struct MaterialReservationProvider {
    reserved: Endpoint<Arc<dyn Send + Sync>>,
}

impl MaterialReservationProvider {
    /// Hold the original permit through the native resource's last actual owner.
    pub fn new(original: &ByteBudget, permit: Arc<dyn Send + Sync>) -> StdResult<Self> {
        let reserved = Endpoint::new(original, || permit)?;
        Ok(Self { reserved })
    }

    pub(crate) fn callbacks(&self) -> NgRetainedContext {
        self.reserved.callbacks()
    }
}

/// Resolve one operation with its actual original material owner.
pub enum MaterialRequest {
    /// Compile before installing the runtime component.
    Prepare {
        admitted_bytes: usize,
        reservation: MaterialReservationProvider,
    },
    /// Verify the exact prepared value under the active desired configuration.
    Verify { material: Shared<NativeObject> },
}

/// Original comparison, absolute deadline and count permit through actual work retirement.
pub struct MaterialServices {
    pub revocations: Shared<RevocationProvider>,
    pub engineering: Arc<dyn Originals>,
    pub host_runtime: Handle,
    pub deadline: Instant,
    pub work_owner: Arc<dyn Send + Sync>,
}

pub(crate) struct InstalledMaterialServices {
    pub(crate) revocations: Shared<RevocationProvider>,
    pub(crate) deadline: Instant,
    originals: EngineeringOriginalProvider,
    models: EngineeringModelInputProvider,
    compiler: EngineeringCompilerProvider,
    _work_owner: Arc<dyn Send + Sync>,
}

impl MaterialServices {
    pub(crate) fn bind(
        self,
        original: &ByteBudget,
        generation: NonZeroU64,
        image: Arc<ResidentImage>,
    ) -> StdResult<InstalledMaterialServices> {
        let reads = EngineeringOriginalProvider::new(
            original,
            self.host_runtime.clone(),
            generation,
            Arc::clone(&self.engineering),
        )?;
        let models = EngineeringModelInputProvider::new(
            original,
            self.host_runtime.clone(),
            generation,
            Arc::clone(&self.engineering),
        )?;
        let compiler = EngineeringCompilerProvider::new(
            original,
            self.host_runtime,
            generation,
            self.engineering,
            Some(image),
        )?;
        Ok(InstalledMaterialServices {
            revocations: self.revocations,
            deadline: self.deadline,
            originals: reads,
            models,
            compiler,
            _work_owner: self.work_owner,
        })
    }
}

impl InstalledMaterialServices {
    pub(crate) fn engineering(&self) -> NgHostEngineeringSources {
        NgHostEngineeringSources {
            originals: self.originals.callbacks(),
            models: self.models.callbacks(),
            compiler: self.compiler.callbacks(),
        }
    }
}
