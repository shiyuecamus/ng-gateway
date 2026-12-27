//! Authorized lifecycle diagnostics, including the previous installation run.

use super::{connection::DecimalU64, metrics::DecimalI64};
use ng_gateway_models::lifecycle::{
    FaultScope, ForwardingWatermark, ProcessInspection, TaskCancellation, TaskExit, TaskLifetime,
    TaskOwner, TaskSpec,
};
use serde::Serialize;
use uuid::Uuid;

/// Local forwarding evidence through producer retirement.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ForwardingView {
    pub publication_wakes: DecimalU64,
    pub final_dispatches: DecimalU64,
    pub fully_admitted_dispatches: DecimalU64,
}

impl From<ForwardingWatermark> for ForwardingView {
    fn from(end: ForwardingWatermark) -> Self {
        Self {
            publication_wakes: DecimalU64(end.publication_wakes),
            final_dispatches: DecimalU64(end.final_dispatches),
            fully_admitted_dispatches: DecimalU64(end.fully_admitted_dispatches),
        }
    }
}

/// A missing terminal receipt leaves the prior process unconfirmed even if its producer watermark exists.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct PriorRunView {
    pub run_id: String,
    pub started_at_ms: DecimalI64,
    pub outcome: &'static str,
    pub forwarding: Option<ForwardingView>,
    pub deliveries: Option<DeliveryDrainView>,
}

/// Actual completion boundaries for work already issued at the retirement fence.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct DeliveryDrainView {
    pub captured: DecimalU64,
    pub broker_acknowledged: DecimalU64,
    pub transport_flushed: DecimalU64,
    pub applied_locally: DecimalU64,
    pub not_applicable: DecimalU64,
    pub rejected: DecimalU64,
    pub unconfirmed: DecimalU64,
}

/// Identity of a supervised owner; process UUIDs and numeric resource IDs stay distinct.
#[derive(Serialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "id")]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub enum TaskOwnerView {
    Process(#[cfg_attr(test, schemars(with = "String"))] Uuid),
    Channel(i32),
    Application(i32),
}

/// One current instance or retained terminal, bound to its original owner and generation.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct TaskView {
    pub installed_at: &'static str,
    pub lifetime: &'static str,
    pub cancellation: &'static str,
    pub role: &'static str,
    pub owner: TaskOwnerView,
    pub generation: DecimalU64,
    pub fault_scope: &'static str,
    pub state: &'static str,
}

impl From<(TaskSpec, Option<TaskExit>)> for TaskView {
    fn from((spec, exit): (TaskSpec, Option<TaskExit>)) -> Self {
        Self {
            installed_at: spec.installed_at.label(),
            lifetime: match spec.lifetime {
                TaskLifetime::Once => "once",
                TaskLifetime::Resident => "resident",
            },
            cancellation: match spec.cancellation {
                TaskCancellation::AtStop => "at_stop",
                TaskCancellation::JoinOnly => "join_only",
            },
            role: spec.key.role.label(),
            generation: DecimalU64(spec.key.generation),
            owner: match spec.key.owner {
                TaskOwner::Process(id) => TaskOwnerView::Process(id),
                TaskOwner::Channel(id) => TaskOwnerView::Channel(id),
                TaskOwner::Application(id) => TaskOwnerView::Application(id),
            },
            fault_scope: match spec.fault_scope {
                FaultScope::Process => "process",
                FaultScope::Owner => "owner",
            },
            state: exit.map_or("running", TaskExit::label),
        }
    }
}

/// Capabilities and supervised instances from the running installation.
/// Staged, active and retiring model charges share the managed aggregate with runtime storage.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct LifecycleView {
    pub phase: &'static str,
    pub startup_stage: &'static str,
    pub live: bool,
    pub management_ready: bool,
    pub persistence_ready: bool,
    pub managed_bytes_used: DecimalU64,
    pub managed_bytes_limit: DecimalU64,
    pub runtime_bytes_used: DecimalU64,
    pub runtime_bytes_limit: DecimalU64,
    pub driver_model_bytes_used: DecimalU64,
    pub driver_model_bytes_limit: DecimalU64,
    pub control_ready: bool,
    pub configuration_ready: bool,
    pub channels: DecimalU64,
    pub connected_channels: DecimalU64,
    pub run_id: Option<String>,
    pub previous_run: Option<PriorRunView>,
    pub tasks: Vec<TaskView>,
}

impl From<ProcessInspection> for LifecycleView {
    fn from(status: ProcessInspection) -> Self {
        Self {
            phase: status.phase,
            startup_stage: status.startup_stage,
            live: status.live,
            management_ready: status.management,
            persistence_ready: status.persistence,
            managed_bytes_used: DecimalU64(status.managed_memory.0 as u64),
            managed_bytes_limit: DecimalU64(status.managed_memory.1 as u64),
            runtime_bytes_used: DecimalU64(status.runtime_memory.0 as u64),
            runtime_bytes_limit: DecimalU64(status.runtime_memory.1 as u64),
            driver_model_bytes_used: DecimalU64(status.driver_model_memory.0 as u64),
            driver_model_bytes_limit: DecimalU64(status.driver_model_memory.1 as u64),
            control_ready: status.business.control,
            configuration_ready: status.business.configuration,
            channels: DecimalU64(status.business.channels as u64),
            connected_channels: DecimalU64(status.business.connected_channels as u64),
            run_id: status.run_id.map(|id| id.to_string()),
            tasks: Vec::new(),
            previous_run: status.previous.map(|prior| PriorRunView {
                run_id: prior.id.to_string(),
                started_at_ms: DecimalI64(prior.started_at_ms),
                outcome: status.previous_outcome.unwrap_or("unconfirmed"),
                forwarding: prior.watermark.map(Into::into),
                deliveries: status.previous_deliveries.map(|d| DeliveryDrainView {
                    captured: DecimalU64(d.captured),
                    broker_acknowledged: DecimalU64(d.broker_acknowledged),
                    transport_flushed: DecimalU64(d.transport_flushed),
                    applied_locally: DecimalU64(d.applied_locally),
                    not_applicable: DecimalU64(d.not_applicable),
                    rejected: DecimalU64(d.rejected),
                    unconfirmed: DecimalU64(d.unconfirmed),
                }),
            }),
        }
    }
}

/// The authenticated read has no JSON request body.
#[derive(serde::Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct LifecycleRequest;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::management::schema;
    use ng_gateway_models::lifecycle::{BusinessReadiness, RunRecord};
    use std::{env, error::Error, path::Path};
    use uuid::Uuid;

    #[test]
    fn prior_run_identity_and_forwarding_evidence_keep_full_precision() -> Result<(), Box<dyn Error>>
    {
        let id = Uuid::from_u128(7);
        let view = LifecycleView::from(ProcessInspection {
            phase: "ready",
            startup_stage: "web_start",
            live: true,
            management: true,
            persistence: true,
            managed_memory: (4096, 8192),
            runtime_memory: (512, 1024),
            driver_model_memory: (3072, 7168),
            business: BusinessReadiness {
                control: false,
                configuration: true,
                channels: 2,
                connected_channels: 1,
            },
            run_id: Some(Uuid::from_u128(8)),
            previous: Some(RunRecord {
                id,
                started_at_ms: i64::MIN,
                watermark: Some(ForwardingWatermark {
                    publication_wakes: u64::MAX,
                    final_dispatches: 2,
                    fully_admitted_dispatches: 1,
                }),
            }),
            previous_deliveries: Some(Default::default()),
            previous_outcome: None,
        });
        let value = serde_json::to_value(view)?;
        assert_eq!(value["previous_run"]["outcome"], "unconfirmed");
        assert_eq!(value["driver_model_bytes_used"], "3072");
        assert_eq!(value["driver_model_bytes_limit"], "7168");
        assert_eq!(value["managed_bytes_used"], "4096");
        assert_eq!(value["runtime_bytes_used"], "512");
        assert_eq!(value["previous_run"]["started_at_ms"], i64::MIN.to_string());
        assert_eq!(
            value["previous_run"]["forwarding"]["publication_wakes"],
            u64::MAX.to_string()
        );
        let (request, response) = schema::roots::<LifecycleRequest, LifecycleView>()?;
        if let Some(directory) = env::var_os("NG_GATEWAY_LIFECYCLE_STATUS_SCHEMA_OUTPUT") {
            schema::write(Path::new(&directory), &request, &response, &value)?;
        }
        Ok(())
    }
}
