//! Host-issued local preview admission uses the same aggregate as installed observations.

use super::{CapabilityOwner, Context, NativePublication};
use async_trait::async_trait;
use ng_gateway_domain::{
    authentication::AuthenticatedSessionLease,
    domain::capability::preview::CertificatePreviewContract,
    error::{auth::AuthError, NGError, NGResult},
    ports::capability::{Observation, ObservationPublication},
};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicI64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

/// Local facts retain actual session, policy, host lifetime and allocation admission.
pub(super) struct Publication {
    owner: Arc<CapabilityOwner>,
    session: Arc<AuthenticatedSessionLease>,
    context: Context,
    policy: tokio::sync::watch::Receiver<i64>,
    verified_revision: AtomicI64,
    native_active: AtomicBool,
}
impl Publication {
    /// Reserve the existing host domain before authority waits or any upload consumption.
    pub(super) async fn admit(
        owner: Arc<CapabilityOwner>,
        observation: Observation,
    ) -> NGResult<Arc<dyn ObservationPublication>> {
        let deadline = observation
            .received_at
            .checked_add(owner.preview_timeout)
            .ok_or(NGError::ServiceUnavailable)?;
        if Instant::now() >= deadline {
            return Err(NGError::Timeout(Duration::ZERO));
        }
        let reservation = owner.reserve(0, CertificatePreviewContract::MAX_RESPONSE_BYTES)?;
        let session = owner
            .before_deadline(deadline, async {
                owner
                    .authentication
                    .session_lease(&observation.principal)
                    .await
                    .map_err(NGError::from)
            })
            .await?;
        let publication = Arc::new(Self {
            context: Context::new(deadline, session.cancellation.clone(), reservation)?,
            policy: owner.authentication.policy_events(),
            verified_revision: AtomicI64::new(-1),
            native_active: AtomicBool::new(false),
            owner,
            session,
        });
        publication.verify().await?;
        Ok(publication)
    }

    /// Identity and host shutdown invalidate upload work independently of policy refresh.
    fn check_lifetime(&self) -> NGResult<()> {
        if self.owner.stopped.is_cancelled() || self.owner.stopping.load(Ordering::Acquire) {
            return Err(NGError::ServiceUnavailable);
        }
        if self.session.cancellation.is_cancelled() {
            return Err(AuthError::InvalidSession.into());
        }
        self.context.check().map_err(Into::into)
    }
}
impl NativePublication for Publication {
    fn native_active(&self) -> &AtomicBool {
        &self.native_active
    }
}
impl Drop for Publication {
    fn drop(&mut self) {
        self.context.cancellation().cancel();
    }
}
#[async_trait]
impl ObservationPublication for Publication {
    fn spawn_blocking(
        self: Arc<Self>,
        work: ng_gateway_runtime::admission::blocking::BlockingWork,
    ) -> NGResult<ng_gateway_runtime::admission::future::AdmittedFuture<'static, NGResult<()>>>
    {
        let owner = Arc::clone(&self.owner);
        owner.spawn_blocking(self, work)
    }
    fn context(&self) -> &Context {
        &self.context
    }
    fn host_budget(&self) -> &ng_gateway_runtime::admission::ByteBudget {
        &self.owner.bytes
    }
    fn check(&self) -> NGResult<()> {
        self.check_lifetime()?;
        if *self.policy.borrow() != self.verified_revision.load(Ordering::Acquire) {
            return Err(AuthError::Forbidden.into());
        }
        Ok(())
    }
    async fn verify(&self) -> NGResult<()> {
        let mut changes = self.owner.authentication.policy_events();
        loop {
            self.check_lifetime()?;
            let principal = &self.session.principal;
            let decision = self.owner.before_deadline(self.context.deadline(), async {
                tokio::select! { biased;
                    _ = self.context.cancellation().cancelled() => Err(AuthError::InvalidSession.into()),
                    decision = self.owner.authentication.authorize(
                        principal.user_id, principal.credential_generation, &self.owner.preview_permission
                    ) => decision.map_err(NGError::from),
                }
            }).await?;
            if !decision.allowed {
                return Err(AuthError::Forbidden.into());
            }
            if *changes.borrow_and_update() == decision.policy_revision {
                self.verified_revision
                    .store(decision.policy_revision, Ordering::Release);
                return self.check();
            }
        }
    }
    fn revoked(
        self: Arc<Self>,
    ) -> ng_gateway_domain::error::NGResult<
        ng_gateway_runtime::admission::future::AdmittedFuture<'static, ()>,
    > {
        let budget = self.host_budget().clone();
        ng_gateway_runtime::admission::future::AdmittedFuture::new(&budget, move || async move {
            if self.check().is_err() {
                return;
            }
            let mut policy = self.policy.clone();
            tokio::select! { biased;
                _ = self.context.cancellation().cancelled() => {},
                _ = self.owner.stopped.cancelled() => {},
                _ = policy.changed() => {},
                _ = tokio::time::sleep_until(self.context.deadline().into()) => {},
            }
        })
        .ok_or_else(|| {
            ng_gateway_domain::error::NGError::ResourceExhausted(
                "publication revocation future".into(),
            )
        })
    }
}
