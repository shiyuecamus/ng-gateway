//! Install the host's original engineering authority for one native material operation.

use super::{
    abi::{NgHostEngineeringSources, NG_STATUS_RESOURCE_RETIRED},
    engineering_compilation::NativeEngineeringCompiler,
    engineering_model::NativeEngineeringModelInputs,
    engineering_original::NativeEngineeringOriginals,
};
use crate::{
    admission::ByteBudget,
    engineering::{
        model_input::ModelInput, AssetDigest, Compilation, CompilationOutput, Original, Originals,
        ReadContext,
    },
    error::DriverResult,
};

use std::{sync::Arc, time::Instant};
use tokio_util::sync::CancellationToken;

pub(super) struct NativeEngineeringSources {
    originals: NativeEngineeringOriginals,
    models: NativeEngineeringModelInputs,
    compiler: NativeEngineeringCompiler,
}

impl NativeEngineeringSources {
    /// # Safety
    /// The exact host scopes remain published throughout their initial retain.
    pub(super) unsafe fn from_abi(
        raw: NgHostEngineeringSources,
        generation: u64,
        budget: &ByteBudget,
    ) -> Result<Self, u32> {
        if [
            raw.originals.generation,
            raw.models.generation,
            raw.compiler.generation,
        ]
        .into_iter()
        .any(|actual| actual != generation)
        {
            return Err(NG_STATUS_RESOURCE_RETIRED);
        }
        // SAFETY: The original material reception retains all three issued host scopes.
        unsafe {
            Ok(Self {
                originals: NativeEngineeringOriginals::from_abi(raw.originals, budget)?,
                models: NativeEngineeringModelInputs::from_abi(raw.models, budget)?,
                compiler: NativeEngineeringCompiler::from_abi(raw.compiler, budget)?,
            })
        }
    }
}

#[async_trait::async_trait]
impl Originals for NativeEngineeringSources {
    async fn read(&self, digest: AssetDigest, context: ReadContext) -> DriverResult<Original> {
        self.originals.read(digest, context).await
    }

    async fn model_input(
        &self,
        digest: AssetDigest,
        context: ReadContext,
    ) -> DriverResult<ModelInput> {
        self.models.read(digest, context).await
    }

    async fn compile(
        &self,
        job: Box<dyn Compilation>,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> DriverResult<Arc<CompilationOutput>> {
        self.compiler.compile(job, deadline, cancel).await
    }
}
