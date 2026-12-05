//! Inspect the management cache through the engineering service's admitted worker.

use super::{source_provenance, source_read_error, EngineeringService};
use ng_gateway_domain::{domain::engineering::AssetSource, error::engineering::EngineeringError};
use ng_gateway_sdk::{
    engineering::{AssetDigest, DeclarationSource, Graph, Provenance, ReadContext},
    error::{DriverError, DriverResult},
};
use std::sync::Arc;
use tokio_util::context::TokioContext;

pub(in crate::engineering) struct InspectedModel {
    pub digest: AssetDigest,
    pub provenance: Provenance,
    pub graph: Arc<dyn Graph>,
    pub declarations: DeclarationSource,
}

impl EngineeringService {
    pub(in crate::engineering) async fn inspect_model(
        &self,
        digest: AssetDigest,
        context: ReadContext,
    ) -> DriverResult<InspectedModel> {
        let ReadContext {
            cancel,
            deadline,
            max_bytes,
            max_model_bytes,
        } = context;
        let run = move |service: Arc<Self>, mut job, cancelled, deadline| async move {
            service.check(&cancelled, deadline)?;
            let info = service.info(digest).await?;
            if info.size_bytes > max_bytes as u64
                || service.settings.max_model_bytes > max_model_bytes
            {
                return Err(
                    EngineeringError::Capacity("requested source original/model bounds").into(),
                );
            }
            let graph: Arc<dyn Graph> = if matches!(info.source, AssetSource::Nsd { .. }) {
                service
                    .load_namespace(&mut job, &info, &cancelled, deadline)
                    .await?
            } else {
                service
                    .load_model(&mut job, &info, &cancelled, deadline)
                    .await?
            };
            let declarations = service
                .native_declarations(&mut job, &info, None, &cancelled, deadline)
                .await?;
            let provenance = source_provenance(info.source)?;
            drop(job);
            Ok(InspectedModel {
                digest,
                provenance,
                graph,
                declarations,
            })
        };
        TokioContext::new(async {
            if cancel.is_cancelled() {
                return Err(DriverError::ServiceUnavailable);
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(DriverError::ServiceUnavailable),
                result = self.submit_job(Some(deadline.into()), run) => result.map_err(source_read_error),
            }
        }, self.runtime.clone()).await
    }
}
