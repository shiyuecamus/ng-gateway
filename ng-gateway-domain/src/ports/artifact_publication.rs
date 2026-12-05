//! Durable intent for the verified local file belonging to a single native installation.

use crate::error::NGResult;
use async_trait::async_trait;
use std::path::Path;
use uuid::Uuid;

/// Outcome known by the owner of the registration transaction.
#[derive(Clone, Copy)]
pub enum PublicationOutcome {
    Registered,
    RolledBack,
    Unconfirmed { writer_operation: Uuid },
}

/// One process-owned upload intent, retained across the filesystem and SQLite boundaries.
#[async_trait]
pub trait PendingPublication: Send {
    /// Persist the submission boundary before starting any catalog transaction.
    async fn submitting(&mut self) -> NGResult<()>;
    /// Retire only confirmed facts, retaining unresolved evidence across process restarts.
    async fn resolve(self: Box<Self>, outcome: PublicationOutcome) -> NGResult<()>;
}

/// Prepare an exclusive upload in the role-specific installation directory.
#[async_trait]
pub trait ArtifactPublication: Send + Sync {
    async fn prepare_publication(
        &self,
        temporary: &Path,
        target: &Path,
        digest: &str,
    ) -> NGResult<Box<dyn PendingPublication>>;
}
