//! Read-only compilation of immutable channel resources before configuration commit.

use super::RuntimeChannel;
use crate::{
    allocation::Shared,
    engineering::Originals,
    error::{DriverError, DriverResult},
    ffi::operation::Retained,
    installation::InstallationRoot,
    revocation::Authority,
};

use downcast_rs::{impl_downcast, DowncastSync};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

/// One host-owned preparation, without network access or acquisition leases.
#[derive(Clone)]
pub struct Context {
    /// Immutable installation binding of the factory, never supplied in a channel payload.
    pub installation_root: InstallationRoot,
    /// Host-owned digest-verified originals; callers cannot supply forged source roles.
    pub originals: Arc<dyn Originals>,
    /// Converted channel; preparation must not depend on disposable database identifiers.
    pub channel: Arc<dyn RuntimeChannel>,
    /// Read-only floor comparison; compilation must not admit new revocation knowledge.
    pub revocations: Arc<dyn Authority>,
    /// Original absolute authority, shared by every preparation stage.
    pub deadline: Instant,
    /// Host retirement cancels admission; started IO remains owned until completion.
    pub cancel: CancellationToken,
}

impl Context {
    /// Check authority without constructing a timer on a foreign native runtime.
    pub fn check(&self) -> DriverResult<()> {
        if self.cancel.is_cancelled() {
            return Err(DriverError::ServiceUnavailable);
        }
        if Instant::now() >= self.deadline {
            return Err(DriverError::Timeout(Duration::ZERO));
        }
        Ok(())
    }
}

/// Native immutable compiled resources; acceptance must bind every material policy field.
#[async_trait::async_trait]
pub trait Resources: DowncastSync + Send + Sync {
    /// Logical bytes retained by immutable state and its maximum live verification staging.
    /// Compilation reserves a larger envelope; the host releases excess only after completion.
    fn retained_bytes(&self) -> usize;
    /// Reject reuse with another policy even if channel IDs or business names coincide.
    fn accepts(&self, channel: &dyn RuntimeChannel) -> bool;
    /// Recheck exact original files, time bounds and committed security floors before writing.
    /// The host owns this future through actual completion; review never publishes knowledge.
    async fn verify(&self, context: Context) -> DriverResult<()>;
}
impl_downcast!(sync Resources);

/// Resource ownership retains the host's byte reservation through native retirement.
#[derive(Clone)]
pub struct Prepared {
    resources: Arc<dyn Resources>,
    _reservation: Reservation,
}

#[derive(Clone)]
enum Reservation {
    Local { _owner: Arc<dyn Send + Sync> },
    Native { _owner: Shared<Retained> },
}

impl Prepared {
    /// Attach the host reservation before the compiled value crosses an async boundary.
    pub fn new(resources: Arc<dyn Resources>, reservation: Arc<dyn Send + Sync>) -> Self {
        Self {
            resources,
            _reservation: Reservation::Local {
                _owner: reservation,
            },
        }
    }

    pub(crate) fn with_native(
        resources: Arc<dyn Resources>,
        reservation: Shared<Retained>,
    ) -> Self {
        Self {
            resources,
            _reservation: Reservation::Native {
                _owner: reservation,
            },
        }
    }

    /// Borrow the compiled value without transferring its accounting owner.
    pub fn resources(&self) -> &Arc<dyn Resources> {
        &self.resources
    }
}
