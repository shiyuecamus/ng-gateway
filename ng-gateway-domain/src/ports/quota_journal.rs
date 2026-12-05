//! Installed access to the durable quota workflow and its typed intents.

use crate::{
    domain::resource_quota::{
        app_configuration::AppConfigurationQuotaPatch,
        auth_admission::AuthAdmissionQuotaPatch,
        authorization_policy::AuthorizationPolicyQuotaPatch,
        capability_admission::CapabilityAdmissionQuotaPatch,
        control_admission::ControlAdmissionQuotaPatch,
        engineering_admission::EngineeringAdmissionQuotaPatch,
        engineering_assets::EngineeringAssetQuotaPatch,
        engineering_browse::EngineeringBrowseQuotaPatch,
        engineering_comparison::EngineeringComparisonQuotaPatch,
        engineering_mapping::EngineeringMappingQuotaPatch,
        engineering_publication::EngineeringPublicationQuotaPatch,
        engineering_source::EngineeringSourceQuotaPatch,
        engineering_validator::EngineeringValidatorQuotaPatch,
        ethernet_capture::EthernetCaptureQuotaPatch,
        login_admission::LoginAdmissionQuotaPatch,
        native_libraries::NativeLibraryQuotaPatch,
        northward_events::NorthwardEventsQuotaPatch,
        northward_queue::NorthwardEventQueueQuotaPatch,
        session_admission::SessionAdmissionQuotaPatch,
        southward_configuration::SouthwardConfigurationQuotaPatch,
        southward_materials::SouthwardMaterialQuotaPatch,
        southward_retained_state::SouthwardRetainedStateQuotaPatch,
        web_http_ingress::HttpIngressQuotaPatch,
        web_template_transport::WebTemplateTransportQuotaPatch,
        web_template_workbook::WebTemplateWorkbookQuotaPatch,
        web_tls::{WebTlsPemQuotaPatch, WebTlsWorkQuotaPatch},
        web_ui_preparation::WebUiPreparationQuotaPatch,
        web_ui_response::WebUiResponseQuotaPatch,
        websocket_admission::WebSocketAdmissionQuotaPatch,
        websocket_traffic::WebSocketTrafficQuotaPatch,
        ExtensionStoreQuotaPatch, GlobalQuotaPatch, GlobalQuotaResource, QuotaAmount,
        QuotaChangePhase::{
            self, Applied, DesiredCommitted, PermissionRevoked, Prepared, RecoveryRequired,
            SourceConflict,
        },
        QuotaChangeReceipt, QuotaEdit, QuotaPendingActivation, QuotaPolicyWitness,
        QuotaWriterAvailability,
    },
    error::{NGError, NGResult},
    ports::quota_journal::family::Registered,
};
use async_trait::async_trait;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use uuid::Uuid;

/// The exact observed file and policy intent, before a durable replacement.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(bound(serialize = "", deserialize = ""))]
pub struct QuotaIntent<P: GlobalQuotaPatch> {
    /// Hash of the canonical startup path.
    pub source_id: String,
    /// Hash of the bytes expected after the write.
    pub source_after: String,
    /// Authorized edit, including source and live-owner witnesses.
    pub edit: QuotaEdit<P>,
    /// Complete policy before the edit.
    pub previous: P::Values,
    /// Complete policy required after the edit.
    pub desired: P::Values,
}

/// Run an operation that needs the concrete type of one registered quota family.
pub trait QuotaIntentOperation {
    type Output;

    fn run<P: QuotaIntentFamily>(self) -> Self::Output;
}

mod family {
    pub trait Registered {}
}

/// A quota patch admitted by the installed journal's closed production roster.
pub trait QuotaIntentFamily: GlobalQuotaPatch + Registered {
    fn pack(intent: QuotaIntent<Self>) -> QuotaJournalIntent;

    fn unpack(intent: QuotaJournalIntent) -> NGResult<QuotaIntent<Self>>;

    fn borrow(intent: &QuotaJournalIntent) -> NGResult<&QuotaIntent<Self>>;
}

// Each existing patch's RESOURCE constant supplies its family identity.
macro_rules! quota_intent_families {
    ($($patch:ident),+ $(,)?) => {
        /// One typed intent crossing the installed repository port.
        pub enum QuotaJournalIntent {
            $($patch(Box<QuotaIntent<$patch>>)),+
        }

        impl QuotaJournalIntent {
            pub fn resource(&self) -> GlobalQuotaResource {
                match self {
                    $(Self::$patch(_) => <$patch as GlobalQuotaPatch>::RESOURCE),+
                }
            }

            pub fn dispatch<O: QuotaIntentOperation>(
                resource: GlobalQuotaResource,
                operation: O,
            ) -> O::Output {
                match resource {
                    $(<$patch as GlobalQuotaPatch>::RESOURCE => operation.run::<$patch>()),+
                }
            }
        }

        $(
            impl family::Registered for $patch {}

            impl QuotaIntentFamily for $patch {
                fn pack(intent: QuotaIntent<Self>) -> QuotaJournalIntent {
                    QuotaJournalIntent::$patch(Box::new(intent))
                }

                fn unpack(intent: QuotaJournalIntent) -> NGResult<QuotaIntent<Self>> {
                    match intent {
                        QuotaJournalIntent::$patch(intent) => Ok(*intent),
                        _ => Err(journal_invalid()),
                    }
                }

                fn borrow(intent: &QuotaJournalIntent) -> NGResult<&QuotaIntent<Self>> {
                    match intent {
                        QuotaJournalIntent::$patch(intent) => Ok(intent.as_ref()),
                        _ => Err(journal_invalid()),
                    }
                }
            }
        )+
    };
}

quota_intent_families!(
    ExtensionStoreQuotaPatch,
    NorthwardEventsQuotaPatch,
    NorthwardEventQueueQuotaPatch,
    AppConfigurationQuotaPatch,
    SouthwardRetainedStateQuotaPatch,
    SouthwardConfigurationQuotaPatch,
    SouthwardMaterialQuotaPatch,
    EthernetCaptureQuotaPatch,
    ControlAdmissionQuotaPatch,
    NativeLibraryQuotaPatch,
    EngineeringAdmissionQuotaPatch,
    EngineeringAssetQuotaPatch,
    EngineeringBrowseQuotaPatch,
    EngineeringComparisonQuotaPatch,
    EngineeringMappingQuotaPatch,
    EngineeringPublicationQuotaPatch,
    EngineeringSourceQuotaPatch,
    EngineeringValidatorQuotaPatch,
    AuthAdmissionQuotaPatch,
    HttpIngressQuotaPatch,
    LoginAdmissionQuotaPatch,
    SessionAdmissionQuotaPatch,
    AuthorizationPolicyQuotaPatch,
    WebSocketAdmissionQuotaPatch,
    WebSocketTrafficQuotaPatch,
    WebUiPreparationQuotaPatch,
    WebUiResponseQuotaPatch,
    WebTlsPemQuotaPatch,
    WebTlsWorkQuotaPatch,
    WebTemplateTransportQuotaPatch,
    WebTemplateWorkbookQuotaPatch,
    CapabilityAdmissionQuotaPatch,
);

/// Ways to retrieve a durable operation without unpacking an unrelated resource.
pub enum QuotaSelection {
    /// Read this exact operation.
    Operation(Uuid),
    /// Read the request inside the authenticated actor's idempotency namespace.
    Request { actor_id: i32, request_id: Uuid },
    /// Read the single unresolved operation for the selected resource.
    Unresolved,
}

/// Journal state accompanying the already decoded intent.
pub struct QuotaJournalRow {
    pub operation_id: Uuid,
    pub actor_id: i32,
    pub phase: QuotaChangePhase,
    pub applied: Option<QuotaPolicyWitness>,
    pub created_at_ms: QuotaAmount,
    pub updated_at_ms: QuotaAmount,
}

impl QuotaJournalRow {
    pub fn timestamp(value: i64) -> NGResult<QuotaAmount> {
        u64::try_from(value)
            .ok()
            .filter(|value| *value != 0)
            .map(QuotaAmount)
            .ok_or_else(journal_invalid)
    }
}

/// The original prepared row and its optional authorization-revision condition.
pub struct PreparedQuotaChange {
    pub operation_id: Uuid,
    pub actor_id: i32,
    pub request_id: Uuid,
    pub intent: QuotaJournalIntent,
    pub at_ms: i64,
}

/// A single compare-and-set against the original operation.
pub struct QuotaJournalStep {
    pub operation_id: Uuid,
    pub previous_phase: QuotaChangePhase,
    pub phase: QuotaChangePhase,
    pub applied: Option<QuotaPolicyWitness>,
    pub at_ms: i64,
}

/// Persistence adapter owned by the installed repository; business callers retain QuotaChanges.
#[async_trait]
pub trait QuotaJournal: Send + Sync {
    async fn writer_availability(&self) -> NGResult<QuotaWriterAvailability>;

    async fn unresolved_resource(&self) -> NGResult<Option<GlobalQuotaResource>>;

    async fn read(
        &self,
        resource: GlobalQuotaResource,
        selection: QuotaSelection,
    ) -> NGResult<Option<(QuotaJournalRow, QuotaJournalIntent)>>;

    async fn insert(&self, change: PreparedQuotaChange) -> NGResult<QuotaJournalIntent>;

    async fn advance(&self, step: QuotaJournalStep) -> NGResult<()>;
}

/// Typed access to the quota journal installed by this application.
#[derive(Clone)]
pub struct QuotaChanges {
    journal: Arc<dyn QuotaJournal>,
}

impl QuotaChanges {
    /// Retain the exact journal adapter installed with the original pool.
    pub fn new(journal: Arc<dyn QuotaJournal>) -> Self {
        Self { journal }
    }

    pub async fn writer_availability(&self) -> NGResult<QuotaWriterAvailability> {
        self.journal.writer_availability().await
    }

    pub async fn unresolved_resource(&self) -> NGResult<Option<GlobalQuotaResource>> {
        self.journal.unresolved_resource().await
    }

    /// Retrieve a typed operation from the installed store.
    pub async fn read<P: QuotaIntentFamily>(
        &self,
        selection: QuotaSelection,
    ) -> NGResult<Option<QuotaChange<P>>> {
        let Some((facts, intent)) = self.journal.read(P::RESOURCE, selection).await? else {
            return Ok(None);
        };
        Ok(Some(QuotaChange::new(
            facts,
            P::unpack(intent)?,
            Arc::clone(&self.journal),
        )))
    }

    /// Register the exact before/after values before performing any filesystem work.
    pub async fn prepare<P: QuotaIntentFamily>(
        &self,
        actor_id: i32,
        request_id: Uuid,
        intent: QuotaIntent<P>,
    ) -> NGResult<QuotaChange<P>> {
        let operation_id = Uuid::new_v4();
        let at_ms = Utc::now().timestamp_millis();
        let intent = P::pack(intent);
        let intent = self
            .journal
            .insert(PreparedQuotaChange {
                operation_id,
                actor_id,
                request_id,
                intent,
                at_ms,
            })
            .await?;
        let at = QuotaJournalRow::timestamp(at_ms)?;
        Ok(QuotaChange::new(
            QuotaJournalRow {
                operation_id,
                actor_id,
                phase: Prepared,
                applied: None,
                created_at_ms: at,
                updated_at_ms: at,
            },
            P::unpack(intent)?,
            Arc::clone(&self.journal),
        ))
    }
}

/// A typed durable change that can advance only through its original journal.
pub struct QuotaChange<P: GlobalQuotaPatch> {
    pub intent: QuotaIntent<P>,
    actor_id: i32,
    receipt: QuotaChangeReceipt<P>,
    journal: Arc<dyn QuotaJournal>,
}

impl<P: GlobalQuotaPatch> QuotaChange<P> {
    fn new(facts: QuotaJournalRow, intent: QuotaIntent<P>, journal: Arc<dyn QuotaJournal>) -> Self {
        Self {
            actor_id: facts.actor_id,
            receipt: QuotaChangeReceipt {
                operation_id: facts.operation_id,
                phase: facts.phase,
                pending_activation: pending_activation::<P>(facts.phase),
                source_before: intent.edit.expected_source_hash.clone(),
                source_after: intent.source_after.clone(),
                patch: intent.edit.patch,
                applied: facts.applied,
                created_at_ms: facts.created_at_ms,
                updated_at_ms: facts.updated_at_ms,
            },
            intent,
            journal,
        }
    }

    pub fn actor_id(&self) -> i32 {
        self.actor_id
    }

    pub fn receipt(&self) -> &QuotaChangeReceipt<P> {
        &self.receipt
    }

    /// Move one durable phase while retaining the original row and journal identity.
    pub async fn advance(
        &mut self,
        phase: QuotaChangePhase,
        applied: Option<QuotaPolicyWitness>,
    ) -> NGResult<()> {
        validate_transition(self.receipt.phase, phase, applied.is_some())?;
        let at_ms = Utc::now().timestamp_millis();
        self.journal
            .advance(QuotaJournalStep {
                operation_id: self.receipt.operation_id,
                previous_phase: self.receipt.phase,
                phase,
                applied,
                at_ms,
            })
            .await?;
        self.receipt.phase = phase;
        self.receipt.pending_activation = pending_activation::<P>(phase);
        self.receipt.applied = applied;
        self.receipt.updated_at_ms = QuotaAmount(
            QuotaJournalRow::timestamp(at_ms)?
                .0
                .max(self.receipt.updated_at_ms.0),
        );
        Ok(())
    }
}

fn pending_activation<P: GlobalQuotaPatch>(
    phase: QuotaChangePhase,
) -> Option<QuotaPendingActivation> {
    (phase == DesiredCommitted && P::REQUIRES_PROCESS_RESTART)
        .then_some(QuotaPendingActivation::ProcessRestart)
}

fn validate_transition(
    current: QuotaChangePhase,
    next: QuotaChangePhase,
    acknowledge_owner: bool,
) -> NGResult<()> {
    let allowed = match (current, next) {
        (Prepared, RecoveryRequired)
        | (Prepared | RecoveryRequired, DesiredCommitted)
        | (Prepared | RecoveryRequired, PermissionRevoked)
        | (Prepared | RecoveryRequired | DesiredCommitted, SourceConflict) => !acknowledge_owner,
        (DesiredCommitted, Applied) => acknowledge_owner,
        _ => false,
    };
    if !allowed {
        return Err(journal_invalid());
    }
    Ok(())
}

fn journal_invalid() -> NGError {
    NGError::InvalidStateError("Resource quota journal facts are invalid".into())
}
