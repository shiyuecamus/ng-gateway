//! Install the original channel's complete sample admission surface in a native driver.

use super::{
    abi::{NgHostSampleBatch, NgHostSampleGeneration, NgHostSampleWork, NgSampleBatchResult},
    sample_batch::{ingress_error, NativeSampleBatch},
    sample_generation::NativeSampleGeneration,
    sample_work::NativeSampleWorkFactory,
};
use crate::{
    admission::ByteBudget,
    ingress::{
        IngressError, IngressGeneration, IngressReceipt, IngressWork, PointPatch, SampleIngress,
        TimedIngressReceipt,
    },
    northward::NorthwardData,
};

use std::{
    fmt::{Debug, Formatter, Result as FmtResult},
    time::Instant,
};

/// Original channel admission retained for the native driver's lifetime.
pub struct NativeSampleIngress {
    generation: NativeSampleGeneration,
    batch: NativeSampleBatch,
    work: NativeSampleWorkFactory,
    pending: ByteBudget,
}

impl NativeSampleIngress {
    /// Retain every original channel service before publishing the native driver.
    ///
    /// # Safety
    /// All tables belong to the same original channel, stay published through retention and
    /// account storage in the given pending-ingress domain.
    pub unsafe fn from_abi(
        generation: NgHostSampleGeneration,
        batch: NgHostSampleBatch,
        work: NgHostSampleWork,
        pending: ByteBudget,
    ) -> Result<Self, u32> {
        // SAFETY: The installing host lends this channel's complete service bundle.
        Ok(unsafe {
            Self {
                generation: NativeSampleGeneration::from_abi(generation)?,
                batch: NativeSampleBatch::from_abi(batch)?,
                work: NativeSampleWorkFactory::from_abi(work)?,
                pending,
            }
        })
    }
}

impl Debug for NativeSampleIngress {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter
            .debug_struct("NativeSampleIngress")
            .finish_non_exhaustive()
    }
}

impl SampleIngress for NativeSampleIngress {
    fn open_work(
        &self,
        generation: IngressGeneration,
        pending: &ByteBudget,
    ) -> Result<IngressWork, IngressError> {
        if !self.pending.is_same_domain(pending) {
            return Err(IngressError::Unavailable);
        }
        let work = self
            .work
            .open(generation)
            .map_err(|code| ingress_error(code, &NgSampleBatchResult::default()))?;
        Ok(IngressWork::from_native(
            generation,
            self.pending.clone(),
            work,
        ))
    }

    fn generation(&self) -> Result<IngressGeneration, IngressError> {
        self.generation.current()
    }

    fn retire_generation(&self, generation: IngressGeneration) -> Result<(), IngressError> {
        self.generation.retire(generation)
    }

    fn accept(
        &self,
        generation: IngressGeneration,
        data: &[NorthwardData],
    ) -> Result<IngressReceipt, IngressError> {
        self.batch.accept(generation, data)
    }

    fn accept_before(
        &self,
        generation: IngressGeneration,
        data: &[NorthwardData],
        deadline: Instant,
    ) -> Result<TimedIngressReceipt, IngressError> {
        self.batch.accept_before(generation, data, deadline)
    }

    fn accept_with_work(
        &self,
        generation: IngressGeneration,
        data: &[NorthwardData],
        deadline: Option<Instant>,
        work: &mut IngressWork,
    ) -> Result<TimedIngressReceipt, IngressError> {
        let reservation = work.native_reservation(generation, &self.pending)?;
        self.batch
            .accept_with_work(generation, data, deadline, reservation)
    }

    fn accept_patches(
        &self,
        generation: IngressGeneration,
        patches: &[PointPatch],
    ) -> Result<IngressReceipt, IngressError> {
        self.batch.accept_patches(generation, patches)
    }
}
