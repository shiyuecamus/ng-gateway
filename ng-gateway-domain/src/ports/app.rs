//! Durable application storage capabilities for the northward configuration owner.

use crate::{
    domain::{
        app::{AppActivation, NewApp, UpdateApp},
        app_sub::AppSubInfo,
        resource_quota::northward_app_queue::{
            AppQueueQuotaChangeRequest, AppQueueQuotaPhase, AppQueueQuotaReceipt,
            StoredAppQueueQuota,
        },
    },
    enums::common::Status,
    error::{NGError, NGResult, StorageResult},
    ports::runtime_quotas::QuotaPublicationGrant,
    web::input::RequestOrigin,
};
use async_trait::async_trait;
use ng_gateway_runtime::{admission::ByteLease, allocation::Shared};
use ng_gateway_sdk::northward::model::QueuePolicy;
use serde_json::Value;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use uuid::Uuid;

/// App and subscription read together from the original startup topology.
pub struct AppStartupRow {
    /// Validation outcome consumed when the startup owner reaches this row.
    pub activation: NGResult<AppActivation>,
    /// Unique selection or an ambiguity that prevents this app from starting.
    pub subscription: NGResult<Option<AppSubInfo>>,
    /// Retain the decoded row and device selection until actor activation returns.
    pub storage: ByteLease,
}

/// Stored values used to validate an app edit before attempting its revision update.
pub struct AppConfigurationPreimage {
    /// Owning installed plugin.
    pub plugin_id: i32,
    /// Exact configuration used by the current durable row.
    pub config: Value,
    /// Exact stored delivery policy, decoded after the revision check.
    pub queue_policy: Value,
    /// Revision validation reported at the original point after checking the plugin.
    pub revision: NGResult<u64>,
}

/// Result of work on one committed app revision.
pub enum AppActivationUpdate<'a> {
    /// Start the committed configuration activation.
    Activating,
    /// The actor was created or removed according to the persisted status.
    Applied(Status),
    /// Runtime activation failed with the retained diagnostic.
    Failed(&'a str),
}

/// Persist app edits and their activation state within the installed repository.
#[async_trait]
pub trait AppConfigurationStore: Send + Sync {
    /// Read one installed application and its unique selection in primary-key order.
    async fn next_startup_app(&self, after: Option<i32>) -> NGResult<Option<AppStartupRow>>;

    /// Read the current inputs for a guarded configuration change.
    async fn preimage(&self, app_id: i32) -> NGResult<Option<AppConfigurationPreimage>>;

    /// Commit a new app and return its exact actor input.
    async fn create(&self, app: NewApp) -> NGResult<AppActivation>;

    /// Replace mutable configuration at the original expected revision.
    async fn update(&self, app: UpdateApp, expected: u64) -> NGResult<AppActivation>;

    /// Commit a status change at the original expected revision.
    async fn change_status(
        &self,
        app_id: i32,
        status: Status,
        expected: u64,
    ) -> NGResult<AppActivation>;

    /// Record activation progress for the same committed revision.
    async fn record_activation(
        &self,
        app_id: i32,
        revision: u64,
        update: AppActivationUpdate<'_>,
    ) -> NGResult<()>;
}

/// Delete an application and its dependent records in the installed repository.
#[async_trait]
pub trait AppDeletionStore: Send + Sync {
    /// Commit application, extension, subscription, and alarm cleanup together.
    async fn delete(&self, app_id: i32) -> NGResult<()>;
}

/// Inspect durable application references from the original installed pool.
#[async_trait]
pub trait AppReferenceReader: Send + Sync {
    /// Check whether any persisted application refers to the selected plugin.
    async fn references_plugin(&self, plugin_id: i32) -> StorageResult<bool>;
}

/// Scope of an app queue receipt in its original authenticated namespace.
#[derive(Clone, Copy)]
pub struct AppQueueScope {
    /// Selected application.
    pub app_id: i32,
    /// Original authenticated principal.
    pub actor_id: i32,
}

/// Select an original receipt by its scoped client or server key.
#[derive(Clone, Copy)]
pub enum AppQueueKey {
    /// Original request key.
    Request(Uuid),
    /// Durable operation key.
    Operation(Uuid),
}

/// Durable receipt and a matching currently persisted source eligible for a live witness.
pub struct AppQueueStatus {
    /// Original committed receipt.
    pub receipt: AppQueueQuotaReceipt,
    /// Current enabled and applied source, when it matches that exact receipt and policy.
    pub current: Option<StoredAppQueueQuota>,
}

/// Commit result owned while Core completes runtime activation and settles the receipt.
pub struct AppQueueCommit {
    receipt: AppQueueQuotaReceipt,
    /// Exact returned row fields needed by the original actor launch.
    pub activation: AppActivation,
    /// Exact requested policy recorded in the durable intent.
    pub desired: QueuePolicy,
}

impl AppQueueCommit {
    /// Carry one receipt with the app revision returned by its CAS.
    pub fn new(
        receipt: AppQueueQuotaReceipt,
        activation: AppActivation,
        desired: QueuePolicy,
    ) -> Self {
        Self {
            receipt,
            activation,
            desired,
        }
    }

    /// Observe the original immutable operation identity and receipt.
    pub fn receipt(&self) -> AppQueueQuotaReceipt {
        self.receipt
    }
}

/// Read app quota projections from the repository installed for this process.
#[async_trait]
pub trait AppQueueReader: Send + Sync {
    /// Read the editable source without selecting plugin configuration.
    async fn source(&self, app_id: i32) -> NGResult<Option<StoredAppQueueQuota>>;

    /// Read the scoped original receipt, then its matching current app source.
    async fn status(
        &self,
        scope: AppQueueScope,
        key: AppQueueKey,
    ) -> NGResult<Option<AppQueueStatus>>;
}

/// A fixed authenticated origin checked by the commit owner after staging the exact app edit.
pub struct AppQueueAuthority {
    pub request: Shared<dyn RequestOrigin>,
    pub stopping: Arc<AtomicBool>,
    pub grant: QuotaPublicationGrant,
}

impl AppQueueAuthority {
    pub fn check(&self) -> NGResult<()> {
        if self.stopping.load(Ordering::Acquire) || self.request.check().is_err() {
            return Err(NGError::ServiceUnavailable);
        }
        self.grant.check()
    }
}

/// Persist and settle one app queue change through its installed repository.
#[async_trait]
pub trait AppQueueStore: Send + Sync {
    /// Atomically advance the app and register its receipt; identical replay returns `None`.
    async fn commit(
        &self,
        scope: AppQueueScope,
        request: AppQueueQuotaChangeRequest,
        check: AppQueueAuthority,
    ) -> NGResult<Option<AppQueueCommit>>;

    /// Settle this original operation once after runtime activation.
    async fn settle(
        &self,
        committed: AppQueueCommit,
        phase: AppQueueQuotaPhase,
        owner: Option<Uuid>,
    ) -> NGResult<()>;
}
