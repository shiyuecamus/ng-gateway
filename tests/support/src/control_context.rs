//! Control progress fixtures for unit and explicitly invoked protocol tests only.
use ng_gateway_models::{
    control::{
        binding::{ControlBinding, PhysicalAuthorityId},
        phase::ControlSendPhase,
    },
    generation::{ConfigEpoch, SessionEpoch},
    identity::OperationId,
};
use ng_gateway_sdk::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::Shared,
    control::{
        self, ControlContext, ControlIdentity, ControlOutcome, ControlProgress, ControlTarget,
        ProtocolCompletion,
    },
    error::{DriverError, DriverResult},
    ingress::IngressGeneration,
    southward::RuntimeDevice,
};
use serde_json::{json, Value};
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Check the protocol portion of batch admission independently against the
/// serialized terminal outcome, including byte escapes and every nested value.
pub fn assert_batch_fits(bound: Value, outcome: &ControlOutcome) {
    fn shape(value: &Value) -> (usize, usize) {
        let visit = |(count, depth): (usize, usize), child| {
            let (nodes, height) = shape(child);
            (count + nodes, depth.max(height + 1))
        };
        match value {
            Value::Object(fields) => fields.values().fold((1, 1), visit),
            Value::Array(items) => items.iter().fold((1, 1), visit),
            _ => (1, 1),
        }
    }
    let envelope = json!({"driverCompletion":{
        "kind":"partialProtocolCompletion","evidence":bound,
        "reason":"x".repeat(control::DIAGNOSTIC_BYTES)
    }});
    let actual = json!({"driverCompletion":outcome});
    let (nodes, depth) = shape(&actual);
    let (admitted_nodes, admitted_depth) = shape(&envelope);
    assert!(nodes <= admitted_nodes && depth <= admitted_depth);
    assert!(actual.to_string().len() <= envelope.to_string().len());
}

pub struct JournalProbe {
    pub dispatches: AtomicUsize,
    pub preflights: AtomicUsize,
    pub max_admitted_completion_bytes: AtomicUsize,
    completion_byte_limit: Option<usize>,
}

impl Default for JournalProbe {
    fn default() -> Self {
        Self::new(Some(16 * 1024))
    }
}

impl JournalProbe {
    pub fn new(completion_byte_limit: Option<usize>) -> Self {
        Self {
            dispatches: AtomicUsize::new(0),
            preflights: AtomicUsize::new(0),
            max_admitted_completion_bytes: AtomicUsize::new(0),
            completion_byte_limit,
        }
    }
}

#[async_trait::async_trait]
impl ControlProgress for JournalProbe {
    async fn validate_completion_evidence(&self, evidence: Value) -> DriverResult<()> {
        self.preflights.fetch_add(1, Ordering::AcqRel);
        let limit = self.completion_byte_limit.ok_or_else(|| {
            DriverError::ValidationError("unexpected audit-budget preflight".into())
        })?;
        let encoded = serde_json::to_vec(&evidence)
            .map_err(|error| DriverError::ValidationError(error.to_string()))?;
        if encoded.len() > limit {
            return Err(DriverError::ResourceExhausted {
                resource: "fixture retained control audit".into(),
            });
        }
        self.max_admitted_completion_bytes
            .fetch_max(encoded.len(), Ordering::AcqRel);
        Ok(())
    }
    async fn record_dispatch(&self, _: ControlSendPhase) -> DriverResult<()> {
        self.dispatches.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
    async fn record_selected(&self, _: Value) -> DriverResult<()> {
        Err(DriverError::ExecutionError(
            "unexpected test selection".into(),
        ))
    }
    async fn record_awaiting_termination(&self, _: Value) -> DriverResult<()> {
        Err(DriverError::ExecutionError(
            "unexpected test enhanced control".into(),
        ))
    }
    async fn record_termination(&self, _: ProtocolCompletion, _: Value) -> DriverResult<()> {
        Err(DriverError::ExecutionError(
            "unexpected test termination".into(),
        ))
    }
    async fn record_release_pending(&self, _: ControlOutcome) -> DriverResult<()> {
        Err(DriverError::ExecutionError(
            "unexpected retained selection".into(),
        ))
    }
    async fn record_selection_released(&self, _: Value) -> DriverResult<()> {
        Err(DriverError::ExecutionError(
            "unexpected selection release".into(),
        ))
    }

    async fn record_selection_cancelled(&self, evidence: Value) -> DriverResult<()> {
        drop(evidence);
        Err(DriverError::ExecutionError(
            "unexpected selection cancellation".into(),
        ))
    }
}

/// One actual original input owner can precede binding resolution in the protocol fixture.
pub struct Input {
    receiving: Shared<DataLease>,
}
impl Input {
    /// Admit the real original input capability before resolving any parameter.
    pub fn new() -> DriverResult<Self> {
        let original = ByteBudget::try_new(1024 * 1024).map_err(|_| DriverError::DataAdmission)?;
        let receiving = Shared::try_new(&original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })
        .map_err(|_| DriverError::DataAdmission)?;
        Ok(Self { receiving })
    }
    /// Borrow the same capability later stored in the actual driver context.
    pub fn receiving(&self) -> &Shared<DataLease> {
        &self.receiving
    }
    /// Construct this fixture context with the original input token, without replacing its domain.
    pub fn context(
        &self,
        device: &dyn RuntimeDevice,
        binding: ControlBinding,
        timeout: Duration,
        journal: Option<Arc<JournalProbe>>,
    ) -> ControlContext {
        let operation_id = OperationId::try_from(Uuid::new_v4()).expect("fixture operation");
        ControlContext::new(
            ControlIdentity {
                operation_id,
                principal: Arc::from("protocol-test"),
                scope: Arc::from("isolated-fixture"),
                idempotency_key: operation_id.to_string().parse().expect("fixture key"),
            },
            ControlTarget {
                channel_id: device
                    .channel_id()
                    .try_into()
                    .expect("valid fixture channel_id"),
                device_id: device.id().try_into().expect("valid fixture device_id"),
                binding,
                authority_binding_revision: 1u64
                    .try_into()
                    .expect("valid fixture authority_binding_revision"),
                configuration_revision: 1u64
                    .try_into()
                    .expect("valid fixture configuration_revision"),
                generation: IngressGeneration {
                    config_epoch: ConfigEpoch::initial(),
                    session_epoch: SessionEpoch::initial(),
                },
            },
            Instant::now() + timeout,
            CancellationToken::new(),
            journal.unwrap_or_else(|| Arc::new(JournalProbe::default())),
            self.receiving().clone(),
        )
    }
}

pub fn authority_id() -> PhysicalAuthorityId {
    Uuid::from_u128(1)
        .try_into()
        .expect("non-nil fixture authority")
}
