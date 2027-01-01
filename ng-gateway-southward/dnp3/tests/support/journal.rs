use ng_gateway_models::{
    control::{binding::ControlBinding, phase::ControlSendPhase},
    generation::{ConfigEpoch, SessionEpoch},
    identity::OperationId,
};
use ng_gateway_sdk::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::Shared,
    control::{
        ControlContext, ControlIdentity, ControlOutcome, ControlProgress, ControlTarget,
        ProtocolCompletion,
    },
    error::{DriverError, DriverResult},
    ingress::IngressGeneration,
};

use serde_json::Value;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
#[derive(Default)]
pub struct Journal {
    pub phases: Mutex<Vec<ControlSendPhase>>,
    pub selected: Mutex<Vec<Value>>,
}

#[async_trait::async_trait]
impl ControlProgress for Journal {
    async fn validate_completion_evidence(&self, evidence: Value) -> DriverResult<()> {
        let size = serde_json::to_vec(&evidence)
            .map_err(|e| DriverError::ValidationError(e.to_string()))?
            .len();
        if size > 16 * 1024 - 512 || !evidence["driverCompletion"]["evidence"].is_object() {
            return Err(DriverError::ValidationError(
                "invalid DNP3 completion bound".into(),
            ));
        }
        Ok(())
    }
    async fn record_dispatch(&self, phase: ControlSendPhase) -> DriverResult<()> {
        self.phases.lock().await.push(phase);
        Ok(())
    }

    async fn record_selected(&self, evidence: Value) -> DriverResult<()> {
        self.selected.lock().await.push(evidence);
        Ok(())
    }

    async fn record_awaiting_termination(&self, _: Value) -> DriverResult<()> {
        Err(DriverError::ValidationError(
            "unexpected termination phase".into(),
        ))
    }

    async fn record_termination(&self, _: ProtocolCompletion, _: Value) -> DriverResult<()> {
        Err(DriverError::ValidationError(
            "unexpected termination result".into(),
        ))
    }
    async fn record_release_pending(&self, _: ControlOutcome) -> DriverResult<()> {
        Err(DriverError::ValidationError(
            "DNP3 selection has no operate-many release".into(),
        ))
    }
    async fn record_selection_released(&self, _: Value) -> DriverResult<()> {
        Err(DriverError::ValidationError(
            "DNP3 selection has no IEC Cancel response".into(),
        ))
    }

    async fn record_selection_cancelled(&self, evidence: Value) -> DriverResult<()> {
        drop(evidence);
        Err(DriverError::ValidationError(
            "DNP3 selection has no IEC Cancel response".into(),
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
    pub fn context(&self, binding: ControlBinding, journal: Arc<Journal>) -> ControlContext {
        let operation_id = OperationId::try_from(Uuid::new_v4()).expect("fixture operation");
        ControlContext::new(
            ControlIdentity {
                operation_id,
                principal: Arc::from("local-peer-test"),
                scope: Arc::from("control"),
                idempotency_key: operation_id.to_string().parse().expect("fixture key"),
            },
            ControlTarget {
                channel_id: 1i32.try_into().expect("valid fixture channel_id"),
                device_id: 1i32.try_into().expect("valid fixture device_id"),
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
            Instant::now() + Duration::from_secs(5),
            CancellationToken::new(),
            journal as Arc<dyn ControlProgress>,
            self.receiving().clone(),
        )
    }
}
