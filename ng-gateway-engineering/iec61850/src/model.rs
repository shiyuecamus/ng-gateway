//! Rebuild the protocol graph in its issuing image under the original host's CPU admission.

use super::{mms_input, nsd_input, scl_input};
use ng_gateway_sdk::{
    engineering::{
        model_input::{ModelBounds, ModelInput},
        Artifact, Compilation, CompilationValue, CompileContext, Compiled, Originals, ReadContext,
    },
    error::{DriverError, DriverResult},
};
use ng_proto_iec61850::{engineering::Model, nsd};
use nsd::Error as NsdError;
use std::{sync::Arc, time::Instant};

/// Submit one exact original to the host worker and retain its typed graph with the host lease.
pub async fn compile<T: Send + Sync + 'static>(
    originals: &dyn Originals,
    input: ModelInput,
    relationship_work: usize,
    context: &ReadContext,
) -> DriverResult<Arc<Compiled<T>>> {
    let bytes = usize::try_from(input.bounds.max_model_bytes())
        .ok()
        .filter(|limit| *limit > 0 && *limit <= context.max_model_bytes)
        .ok_or_else(|| DriverError::ResourceExhausted {
            resource: "original engineering graph construction".into(),
        })?;
    let work = match input.bounds {
        ModelBounds::Nsd(bounds) => {
            usize::try_from(bounds.max_work).map_err(|_| DriverError::DataAdmission)?
        }
        ModelBounds::Scl { .. } | ModelBounds::Mms { .. } => relationship_work,
    };
    originals
        .compile(
            Box::new(Job { input, bytes, work }),
            context.deadline,
            context.cancel.clone(),
        )
        .await?
        .into_compiled()
}

struct Job {
    input: ModelInput,
    bytes: usize,
    work: usize,
}

impl Compilation for Job {
    fn max_bytes(&self) -> usize {
        self.bytes
    }

    fn max_work(&self) -> usize {
        self.work
    }

    fn execute(self: Box<Self>, context: CompileContext<'_>) -> DriverResult<CompilationValue> {
        context.check()?;
        if context.max_bytes != self.bytes || context.max_work != self.work {
            return Err(DriverError::ResourceExhausted {
                resource: "original engineering graph worker admission".into(),
            });
        }
        let (value, retained_bytes): (Box<dyn Artifact>, usize) = match self.input.bounds {
            ModelBounds::Scl { .. } => self.graph(scl_input::compile(&self.input)?)?,
            ModelBounds::Mms { .. } => self.graph(mms_input::compile(&self.input, &context)?)?,
            ModelBounds::Nsd(_) => {
                let document = nsd_input::compile(&self.input, &mut || {
                    if context.is_cancelled() || Instant::now() >= context.deadline {
                        Err(NsdError::Cancelled)
                    } else {
                        Ok(())
                    }
                });
                context.check()?;
                let document = document?;
                let retained_bytes = document.retained_bytes();
                (Box::new(document), retained_bytes)
            }
        };
        context.check()?;
        Ok(CompilationValue {
            value,
            retained_bytes,
        })
    }
}

impl Job {
    fn graph(&self, model: Model) -> DriverResult<(Box<dyn Artifact>, usize)> {
        let retained_bytes =
            model
                .retained_bytes(self.bytes)
                .map_err(|error| DriverError::ResourceExhausted {
                    resource: error.to_string(),
                })?;
        Ok((Box::new(model), retained_bytes))
    }
}
