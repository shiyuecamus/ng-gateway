//! The browser only chooses domains. Exact MMS services are issued by the archive builder.

use super::{target::interface, task::Job};
use crate::{
    engineering::capture::{Acquisition, Origin, Reader},
    southward::commissioning::Session,
};
use async_trait::async_trait;
use bytes::Bytes;
use ng_gateway_domain::{
    domain::{
        commissioning::{invalid, task::Phase, Draft},
        configuration::ConfigurationRevision,
    },
    error::{engineering::EngineeringError, NGError, NGResult},
    ports::engineering_publication::CaptureBinding,
};
use ng_gateway_sdk::southward::commissioning::{Command, MmsService, Setup};
use std::{net::IpAddr, sync::Arc, time::Instant};
use tokio_util::sync::CancellationToken;

struct Binding {
    session: Arc<Session>,
    stop: CancellationToken,
    deadline: Instant,
    interface: String,
    index: u32,
    address: IpAddr,
    generation: String,
}

impl CaptureBinding for Binding {
    fn check_runtime(&self) -> NGResult<()> {
        if self.stop.is_cancelled() {
            return Err(EngineeringError::Stopping.into());
        }
        if Instant::now() >= self.deadline {
            return Err(EngineeringError::Deadline.into());
        }
        self.session.check()
    }
}

#[async_trait]
impl Reader for Binding {
    fn max_request_bytes(&self) -> usize {
        16 * 1024
    }
    async fn read(&self, service: MmsService, request: Bytes) -> NGResult<Bytes> {
        self.check_runtime()?;
        if interface(&self.interface, self.address)? != self.index {
            return Err(invalid("isolated MMS interface changed"));
        }
        if request.len() > self.max_request_bytes() {
            return Err(EngineeringError::Capacity("MMS query").into());
        }
        let request = String::from_utf8(request.into())
            .map_err(|_| EngineeringError::Integrity("MMS request encoding"))?;
        let page = self
            .session
            .execute(Command::Mms { service, request }, self.deadline, &self.stop)
            .await?;
        self.check_runtime()?;
        if page.coverage.generation.as_ref() != Some(&self.generation) || page.coverage.gaps != 0 {
            return Err(NGError::ConfigurationConflict(
                "isolated MMS evidence changed during acquisition".into(),
            ));
        }
        page.into_mms()
    }
}

impl Job {
    /// Retain host-issued evidence for exactly one origin, then atomically seal its draft page set.
    pub(super) async fn mms(
        &mut self,
        session: Arc<Session>,
        draft: Draft,
        domains: Vec<String>,
        deadline: Instant,
    ) -> NGResult<()> {
        let Setup::Isolated(target) = &self.setup else {
            return Err(invalid("MMS requires an isolated session"));
        };
        let (driver_sha256, generation) = session.mms_identity()?;
        let origin = match (draft.channel_id, draft.base_revision) {
            (None, None) => Origin::Draft {
                draft_id: target.draft_id,
                draft_revision: target.draft_revision,
                endpoint: target.endpoint,
                driver_sha256: driver_sha256.into(),
            },
            (Some(channel_id), Some(revision)) => {
                let scope = self
                    .service
                    .store
                    .channel_scope(self.access, draft.version, true)
                    .await?;
                if scope.enabled
                    || scope.desired != revision
                    || scope.configuration.as_ref() != Some(&target.config)
                {
                    return Err(NGError::ConfigurationConflict(
                        "MMS configuration changed".into(),
                    ));
                }
                Origin::Installed {
                    channel_id,
                    revision: ConfigurationRevision::try_from(revision).map_err(|_| {
                        EngineeringError::Integrity("invalid installed MMS configuration revision")
                    })?,
                }
            }
            _ => return Err(invalid("missing MMS source identity")),
        };
        let reader = Arc::new(Binding {
            session: Arc::clone(&session),
            stop: self.stop.clone(),
            deadline,
            interface: target.interface.clone(),
            index: target.interface_index,
            address: target.source_ip,
            generation: generation.to_string(),
        });
        let info = self
            .service
            .engineering
            .capture_isolated(Acquisition {
                origin,
                domains,
                reader: Arc::clone(&reader),
                principal: self.principal.clone(),
                policy_revision: self.access.policy_revision,
                deadline,
                cancelled: self.stop.clone(),
            })
            .await?;
        self.route()?;
        reader.check_runtime()?;
        let mut acquired = self
            .service
            .asset(&draft, "mms_model".into(), info.digest)
            .await?;
        acquired.source.coverage.generation = Some(generation.to_string());
        acquired.source.coverage.endpoint = Some(target.endpoint);
        let source_id = acquired.source.id;
        let entries = u32::try_from(acquired.entries.len())?;
        reader.check_runtime()?;
        let version = self
            .service
            .attach(self.access, draft.version, acquired)
            .await?;
        let mut state = self.progress.lock();
        state.version = version;
        state.source_id = Some(source_id);
        state.entries = entries;
        state.gaps = 0;
        state.detail = Some("mms_model".into());
        if state.phase == Phase::Reading {
            state.phase = Phase::Connected;
        }
        Ok(())
    }
}
