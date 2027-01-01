//! Retained operation discovery through the installed storage owner.

use crate::{
    domain::control::{
        feedback::Evidence, ControlCapacity, ControlOperation, ControlOperationEvent,
    },
    error::NGResult,
    web::input::InputRetention,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ng_gateway_models::{
    control::{binding::PhysicalAuthorityId, state::ControlOperationState},
    identity::{BusinessKey, OperationId},
};

/// Read retained history using the original request's receiving custody.
#[async_trait]
pub trait ControlHistoryReader: Send + Sync {
    /// Read one newest-first history window in the admitted request domain.
    async fn list(
        &self,
        search: ControlOperationSearch<'_>,
        retention: &InputRetention,
    ) -> NGResult<ControlHistoryPage>;

    /// Decode the complete retained operation before returning its durable identity.
    async fn find_identity(
        &self,
        principal: &str,
        scope: &str,
        key: &BusinessKey,
        limits: &ControlCapacity,
        retention: &InputRetention,
    ) -> NGResult<Option<OperationId>>;

    /// Read the original operation and its ordered events in the same read transaction.
    async fn snapshot(
        &self,
        operation_id: OperationId,
        retention: &InputRetention,
    ) -> NGResult<Option<ControlHistorySnapshot>>;
}

/// Complete retained facts from one installed audit snapshot.
pub struct ControlHistorySnapshot {
    /// Original durable control operation.
    pub operation: ControlOperation,
    /// Events selected in their original sequence order.
    pub events: Vec<ControlOperationEvent>,
    /// Declared feedback and any observations, read in the same snapshot as the operation.
    pub feedback: Vec<Evidence>,
}

/// The permanent discovery ceiling and exclusive descending continuation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ControlHistoryPosition {
    upper: i64,
    before: i64,
}

impl ControlHistoryPosition {
    /// Admit only positive SQLite sequence bounds within the same snapshot.
    pub fn new(upper: i64, before: i64) -> Option<Self> {
        (before > 0 && before <= upper).then_some(Self { upper, before })
    }

    /// Return the inclusive first-page high-water mark.
    pub fn upper(self) -> i64 {
        self.upper
    }

    /// Return the exclusive sequence already observed on the previous page.
    pub fn before(self) -> i64 {
        self.before
    }
}

/// A retained operation row read without loading its request or full protocol evidence.
#[derive(Debug, PartialEq, Eq)]
pub struct ControlHistoryRow {
    /// Checked permanent insertion sequence.
    pub record_sequence: u64,
    /// Identity of the original durable operation.
    pub operation_id: OperationId,
    /// Actor that registered the operation.
    pub principal: String,
    /// Originally recorded operation scope.
    pub scope: String,
    /// Source channel identifier.
    pub channel_id: i32,
    /// Source device identifier.
    pub device_id: i32,
    /// Physical authority associated with the operation.
    pub authority_id: PhysicalAuthorityId,
    /// Current durable operation state.
    pub state: ControlOperationState,
    /// UTC registration time.
    pub created_at: DateTime<Utc>,
    /// UTC time of the last retained update.
    pub updated_at: DateTime<Utc>,
}

/// Selected retained history and a checked continuation when more matches exist.
#[derive(Debug)]
pub struct ControlHistoryPage {
    /// Newest-first operation rows.
    pub items: Vec<ControlHistoryRow>,
    /// Fixed snapshot ceiling and exclusive boundary of the next window.
    pub continuation: Option<ControlHistoryPosition>,
}

/// Search retained audit records without loading their potentially large request bodies.
#[derive(Clone, Copy)]
pub struct ControlOperationSearch<'a> {
    pub principal: Option<&'a str>,
    pub unresolved_only: bool,
    pub state: Option<ControlOperationState>,
    pub channel_id: Option<i32>,
    pub device_id: Option<i32>,
    pub authority_id: Option<PhysicalAuthorityId>,
    pub from: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    /// Checked bounds for an already issued history window.
    pub continuation: Option<ControlHistoryPosition>,
    pub limit: u32,
}
