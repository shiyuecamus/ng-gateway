//! Mapping engine for declarative JSON transformations.
//!
//! This module is designed to be shared by all northward plugins (MQTT/HTTP/Kafka/Pulsar...).
//! The goal is to provide a **single** canonical implementation of `mapped_json`:
//! - Compile expressions once, apply many times
//! - Pre-parse output paths to minimize per-message overhead
//! - Provide a stable input view for mapping expressions (see `build_mapping_input`)
//!
use crate::mapping::{
    control::MappingControl, dependency::MappingDependency, direct_var::DirectRenderHeader,
};
use chrono::Utc;
use jmespath::{
    Context, Control, ErrorReason, Expression, JmespathError, Limits, RuntimeError, Variable,
    DEFAULT_RUNTIME,
};
use ng_gateway_plugin_wire::envelope::EnvelopeKind;
use ng_gateway_sdk::{
    delivery_view::DeliveryView, error::NorthwardError, northward::NorthwardData, sdk,
};
use serde::{Deserialize, Serialize};
use serde_json::{Error as JsonError, Map, Value};
#[cfg(ng_measurement)]
use std::num::NonZeroU64;
use std::{collections::BTreeMap, sync::Arc};
use thiserror::Error;

/// One mapping rule: write `expr(input)` into `out_path`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MappedRule {
    /// Dot-separated output path (e.g. `payload.data.point_id`).
    pub out_path: String,
    /// JMESPath expression evaluated against the input JSON.
    pub expr: String,
}

/// Bounded mapping resource profile, serialized with each mapped payload configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct MappingLimits {
    /// Maximum ordered rules per mapping.
    pub max_rules: usize,
    /// Combined expression/output-path bytes admitted before compilation.
    pub max_expression_bytes: usize,
    /// Parser, AST, data, output-path and interpreter depth (1..=128).
    pub max_depth: usize,
    /// Logical nodes per input/intermediate/output value and AST.
    pub max_value_nodes: usize,
    /// UTF-8 data/key bytes per input/intermediate/output value.
    pub max_value_bytes: usize,
    /// Shared traversal/copy/evaluation units across all rules in one application.
    pub max_work_units: usize,
}
impl Default for MappingLimits {
    /// Finite configurable defaults, independent of native private allocation accounting.
    fn default() -> Self {
        Self {
            max_rules: 256,
            max_expression_bytes: 65536,
            max_depth: 64,
            max_value_nodes: 65536,
            max_value_bytes: 4 * 1024 * 1024,
            max_work_units: 64 * 1024 * 1024,
        }
    }
}
impl From<&MappingLimits> for Limits {
    /// Preserve one explicit profile at the actual native parser/interpreter boundary.
    fn from(limits: &MappingLimits) -> Self {
        Self {
            max_expression_bytes: limits.max_expression_bytes,
            max_depth: limits.max_depth,
            max_nodes: limits.max_value_nodes,
            max_bytes: limits.max_value_bytes,
            max_work_units: limits.max_work_units,
        }
    }
}
impl MappingLimits {
    /// Compare the limits that govern construction of the owned input tree.
    pub(crate) fn same_input_limits(&self, other: &Self) -> bool {
        self.max_depth == other.max_depth
            && self.max_value_nodes == other.max_value_nodes
            && self.max_value_bytes == other.max_value_bytes
            && self.max_work_units == other.max_work_units
    }

    /// Reject invalid profiles before any rule compilation or value copy.
    pub fn validate(&self) -> Result<(), MappingError> {
        if self.max_rules == 0 {
            return Err(MappingError::Resource("mapping rule count".into()));
        }
        Limits::from(self).validate("").map_err(native_error)
    }
    /// Validate borrowed configuration before cloning rule strings for compilation.
    pub(crate) fn validate_config(
        &self,
        config: &BTreeMap<String, String>,
    ) -> Result<(), MappingError> {
        self.validate()?;
        if config.len() > self.max_rules {
            return Err(MappingError::Resource("mapping rule count".into()));
        }
        let mut bytes = 0usize;
        for (path, expression) in config {
            bytes = bytes
                .checked_add(path.len())
                .and_then(|bytes| bytes.checked_add(expression.len()))
                .filter(|bytes| *bytes <= self.max_expression_bytes)
                .ok_or_else(|| MappingError::Resource("mapping source bytes".into()))?;
            if path
                .split('.')
                .filter(|segment| !segment.trim().is_empty())
                .count()
                > self.max_depth
            {
                return Err(MappingError::Resource("output path depth".into()));
            }
        }
        Ok(())
    }
}

pub mod control;
pub mod dependency;
mod direct_var;
pub(crate) mod input;

/// Mapping spec as a list of rules.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MappedJsonSpec {
    /// Ordered rules (stable evaluation order).
    #[serde(default)]
    pub rules: Vec<MappedRule>,
    /// Explicit whole-mapping resource profile.
    #[serde(default)]
    pub limits: MappingLimits,
}

impl From<BTreeMap<String, String>> for MappedJsonSpec {
    fn from(map: BTreeMap<String, String>) -> Self {
        let rules = map
            .into_iter()
            .map(|(out_path, expr)| MappedRule { out_path, expr })
            .collect();
        Self {
            rules,
            limits: MappingLimits::default(),
        }
    }
}

/// Conflict policy for output-path writes.
#[derive(Debug, Clone, Copy, Default)]
pub enum OutPathConflictPolicy {
    /// Overwrite conflicting nodes to keep mapping tolerant (default).
    #[default]
    Overwrite,
    /// Fail on type conflicts (recommended for strict pipelines).
    Error,
}

/// Mapping compilation/execution errors.
#[derive(Debug, Error)]
pub enum MappingError {
    /// Original attempt was revoked, never an ordinary lossy expression failure.
    #[error("mapping cancelled by original attempt")]
    Cancelled,
    /// Original absolute delivery deadline elapsed during synchronous work.
    #[error("mapping original deadline elapsed")]
    DeadlineElapsed,
    /// Preserve the original JSON parser failure.
    #[error("mapping input JSON failed: {0}")]
    InputJson(JsonError),
    /// Business resource refusal; lossy mappings must never swallow it.
    #[error("mapping resource limit exceeded: {0}")]
    Resource(String),
    /// Controlled native/SDK output backing allocation refused.
    #[error("mapping allocation failed")]
    Allocation,
    /// Rule is malformed (e.g. empty out_path or expr).
    #[error("invalid rule: {0}")]
    InvalidRule(String),
    /// Expression failed to compile.
    #[error("compile failed (expr={expr}): {error}")]
    Compile { expr: String, error: String },
    /// Expression failed to evaluate on input.
    #[error("eval failed (expr={expr}): {error}")]
    Eval { expr: String, error: String },
    /// Output path write conflict.
    #[error("out_path conflict (path={path}): {error}")]
    OutPath { path: String, error: String },
}

/// A compiled mapping ready for hot-path apply.
#[derive(Debug, Clone)]
pub struct CompiledMappedJson {
    /// Identifies this compiled activation when the isolated encoder observation is enabled.
    #[cfg(ng_measurement)]
    pub(crate) activation_trace: Option<NonZeroU64>,
    rules: Arc<[CompiledRule]>,
    conflict_policy: OutPathConflictPolicy,
    limits: MappingLimits,
    dependency: MappingDependency,
}

#[derive(Debug, Clone)]
struct CompiledRule {
    out_path: String,
    segments: Arc<[String]>,
    expr: String,
    compiled: Expression<'static>,
}

impl CompiledMappedJson {
    /// Compile a mapping spec into an executable mapping.
    pub fn compile(spec: &MappedJsonSpec, control: &MappingControl) -> Result<Self, MappingError> {
        Self::compile_with_policy(spec, OutPathConflictPolicy::default(), control)
    }

    /// Compile with a specific conflict policy.
    pub fn compile_with_policy(
        spec: &MappedJsonSpec,
        conflict_policy: OutPathConflictPolicy,
        control: &MappingControl,
    ) -> Result<Self, MappingError> {
        Self::compile_rules(
            spec.rules
                .iter()
                .map(|rule| (rule.out_path.as_str(), rule.expr.as_str())),
            &spec.limits,
            conflict_policy,
            control,
        )
    }

    /// Compile borrowed configuration in its stable sorted order.
    pub(crate) fn compile_config(
        config: &BTreeMap<String, String>,
        limits: &MappingLimits,
        control: &MappingControl,
    ) -> Result<Self, MappingError> {
        Self::compile_rules(
            config
                .iter()
                .map(|(path, expr)| (path.as_str(), expr.as_str())),
            limits,
            OutPathConflictPolicy::default(),
            control,
        )
    }

    /// Reserve application-owned rule descriptors and their construction peak.
    pub(crate) fn configuration_bytes(config: &BTreeMap<String, String>) -> Option<usize> {
        let descriptors = config.len().checked_mul(2 * size_of::<CompiledRule>())?;
        config.iter().try_fold(descriptors, |total, (path, expr)| {
            let segments = path
                .split('.')
                .filter(|segment| !segment.trim().is_empty())
                .count();
            total
                .checked_add(path.len().checked_mul(2)?)?
                .checked_add(expr.len())?
                .checked_add(segments.checked_mul(2 * size_of::<String>())?)
        })
    }

    /// Qualify every rule before constructing the retained executable mapping.
    fn compile_rules<'a>(
        rules: impl ExactSizeIterator<Item = (&'a str, &'a str)> + Clone,
        limits: &MappingLimits,
        conflict_policy: OutPathConflictPolicy,
        control: &MappingControl,
    ) -> Result<Self, MappingError> {
        control.check()?;
        limits.validate()?;
        if rules.len() > limits.max_rules {
            return Err(MappingError::Resource("mapping rule count".into()));
        }
        let mut source_bytes = 0usize;
        for (path, expr) in rules.clone() {
            source_bytes = source_bytes
                .checked_add(path.len())
                .and_then(|bytes| bytes.checked_add(expr.len()))
                .filter(|bytes| *bytes <= limits.max_expression_bytes)
                .ok_or_else(|| MappingError::Resource("mapping source bytes".into()))?;
            if path
                .split('.')
                .filter(|part| !part.trim().is_empty())
                .count()
                > limits.max_depth
            {
                return Err(MappingError::Resource("output path depth".into()));
            }
        }
        let mut out: Vec<CompiledRule> = Vec::new();
        out.try_reserve_exact(rules.len())
            .map_err(|_| MappingError::Allocation)?;
        let cancelled = || control.is_cancelled();
        for (path, expression) in rules {
            control.check()?;
            let out_path = path.trim();
            let expr = expression.trim();
            if out_path.is_empty() {
                return Err(MappingError::InvalidRule(
                    "out_path must not be empty".to_string(),
                ));
            }
            if expr.is_empty() {
                return Err(MappingError::InvalidRule(format!(
                    "expr must not be empty (out_path={out_path})"
                )));
            }

            let segments: Vec<String> = out_path
                .split('.')
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.trim().to_string())
                .collect();
            if segments.is_empty() {
                return Err(MappingError::InvalidRule(format!(
                    "out_path has no segments (out_path={out_path})"
                )));
            }

            let compiled = DEFAULT_RUNTIME
                .compile_bounded(
                    expr,
                    limits.into(),
                    Control {
                        deadline: control.deadline(),
                        cancelled: Some(&cancelled),
                    },
                )
                .map_err(|error| {
                    if matches!(
                        error.reason,
                        ErrorReason::Runtime(
                            RuntimeError::ResourceLimit(_)
                                | RuntimeError::Allocation
                                | RuntimeError::Cancelled
                                | RuntimeError::DeadlineElapsed
                        )
                    ) {
                        native_error(error)
                    } else {
                        MappingError::Compile {
                            expr: expr.into(),
                            error: error.to_string(),
                        }
                    }
                })?;
            out.push(CompiledRule {
                out_path: out_path.to_string(),
                segments: Arc::from(segments.into_boxed_slice()),
                expr: expr.to_string(),
                compiled,
            });
        }

        let dependency = MappingDependency::analyze(out.iter().map(|rule| &rule.compiled));
        Ok(Self {
            #[cfg(ng_measurement)]
            activation_trace: None,
            rules: Arc::from(out.into_boxed_slice()),
            conflict_policy,
            limits: limits.clone(),
            dependency,
        })
    }

    /// Return the static AST dependency projection computed when this rule set was compiled.
    pub fn dependency(&self) -> &MappingDependency {
        &self.dependency
    }

    /// Evaluate compiled rules directly against a borrowed [`DeliveryView`] using static
    /// AST dependency pruning and direct `jmespath::Variable` construction (zero JSON/Value round-trip).
    pub fn apply_delivery_view(
        &self,
        plugin_type: &str,
        app_id: i32,
        app_name: &str,
        view: DeliveryView<'_>,
        control: &MappingControl,
    ) -> Result<Value, MappingError> {
        control.check()?;
        if self.rules.is_empty() {
            return Ok(Value::Object(Map::new()));
        }
        let cancelled = || control.is_cancelled();
        let mut context = Context::with_limits(
            "",
            &DEFAULT_RUNTIME,
            (&self.limits).into(),
            Control {
                deadline: control.deadline(),
                cancelled: Some(&cancelled),
            },
        )
        .map_err(native_error)?;
        let input = direct_var::build_direct_variable(
            DirectRenderHeader {
                plugin_type,
                app_id,
                app_name,
            },
            view,
            &self.dependency,
            &self.limits,
            control,
            &mut context,
        )?;
        self.evaluate_against_variable(&input, false, &mut context)
    }

    /// Apply the mapping to input JSON and return the generated JSON object.
    ///
    /// This is intended to be used on hot paths. It avoids allocations by reusing compiled
    /// expressions and pre-parsed out_path segments.
    pub fn apply(&self, input: &Value, control: &MappingControl) -> Result<Value, MappingError> {
        self.apply_rules(input, false, control)
    }

    /// Tolerate ordinary expression errors while always propagating resource/allocation refusal.
    pub fn apply_lossy(
        &self,
        input: &Value,
        control: &MappingControl,
    ) -> Result<Value, MappingError> {
        self.apply_rules(input, true, control)
    }

    /// One input and one native work owner across the complete ordered rule set.
    fn apply_rules(
        &self,
        input: &Value,
        lossy: bool,
        control: &MappingControl,
    ) -> Result<Value, MappingError> {
        control.check()?;
        if self.rules.is_empty() {
            return Ok(Value::Object(Map::new()));
        }
        let cancelled = || control.is_cancelled();
        let mut context = Context::with_limits(
            "",
            &DEFAULT_RUNTIME,
            (&self.limits).into(),
            Control {
                deadline: control.deadline(),
                cancelled: Some(&cancelled),
            },
        )
        .map_err(native_error)?;
        input::check_value(input, &self.limits, &mut context)?;
        let input = native_mapping_input(input, &mut context)?;
        self.evaluate_against_variable(&input, lossy, &mut context)
    }

    fn evaluate_against_variable<'a>(
        &'a self,
        input: &Arc<Variable>,
        lossy: bool,
        context: &mut Context<'a>,
    ) -> Result<Value, MappingError> {
        let mut out = Value::Object(Map::new());
        let mut output_nodes = 1usize;
        let mut output_bytes = 0usize;
        for rule in self.rules.iter() {
            context.expression = rule.expr.as_str();
            context.offset = 0;
            let value = match eval_compiled_expr(input, &rule.compiled, &rule.expr, context) {
                Ok(value) => value,
                Err(
                    error @ (MappingError::Resource(_)
                    | MappingError::Allocation
                    | MappingError::Cancelled
                    | MappingError::DeadlineElapsed),
                ) => return Err(error),
                Err(error) => {
                    if lossy {
                        Value::Null
                    } else {
                        return Err(error);
                    }
                }
            };
            let stats = input::check_value(&value, &self.limits, context)?;
            let (nodes, bytes) = (stats.nodes, stats.bytes);
            if stats.depth.saturating_add(rule.segments.len()) > self.limits.max_depth {
                return Err(MappingError::Resource("mapped output depth".into()));
            }
            // Cumulative output admission is conservative for overwrite conflicts, and bounded.
            output_nodes = output_nodes
                .checked_add(nodes)
                .and_then(|nodes| nodes.checked_add(rule.segments.len()))
                .filter(|nodes| *nodes <= self.limits.max_value_nodes)
                .ok_or_else(|| MappingError::Resource("mapped output nodes".into()))?;
            output_bytes = output_bytes
                .checked_add(bytes)
                .and_then(|bytes| bytes.checked_add(rule.out_path.len()))
                .filter(|bytes| *bytes <= self.limits.max_value_bytes)
                .ok_or_else(|| MappingError::Resource("mapped output bytes".into()))?;
            set_out_path_segments(
                &mut out,
                &rule.out_path,
                &rule.segments,
                value,
                if lossy {
                    OutPathConflictPolicy::Overwrite
                } else {
                    self.conflict_policy
                },
            )?;
        }
        Ok(out)
    }
}

/// Preserve native resource/allocation categories without parsing an error string.
fn native_error(error: JmespathError) -> MappingError {
    match error.reason {
        ErrorReason::Runtime(RuntimeError::ResourceLimit(resource)) => {
            MappingError::Resource(resource.into())
        }
        ErrorReason::Runtime(RuntimeError::Cancelled) => MappingError::Cancelled,
        ErrorReason::Runtime(RuntimeError::DeadlineElapsed) => MappingError::DeadlineElapsed,
        ErrorReason::Runtime(RuntimeError::Allocation) => MappingError::Allocation,
        _ => MappingError::Eval {
            expr: error.expression.clone(),
            error: error.to_string(),
        },
    }
}

/// Preserve public JSON variants without Serde's feature-dependent number encoding.
fn native_mapping_input(
    input: &Value,
    context: &mut Context<'_>,
) -> Result<Arc<Variable>, MappingError> {
    context.work(1).map_err(native_error)?;
    let value = match input {
        Value::Null => Variable::Null,
        Value::Bool(value) => Variable::Bool(*value),
        Value::Number(value) => Variable::Number(value.clone()),
        Value::String(value) => {
            context.work(value.len()).map_err(native_error)?;
            Variable::String(value.clone())
        }
        Value::Array(values) => Variable::Array(
            values
                .iter()
                .map(|value| native_mapping_input(value, context))
                .collect::<Result<_, _>>()?,
        ),
        Value::Object(values) => Variable::Object(
            values
                .iter()
                .map(|(key, value)| {
                    context.work(key.len()).map_err(native_error)?;
                    Ok((key.clone(), native_mapping_input(value, context)?))
                })
                .collect::<Result<_, MappingError>>()?,
        ),
    };
    Ok(Arc::new(value))
}

fn eval_compiled_expr(
    input: &Arc<Variable>,
    compiled: &Expression<'static>,
    expr: &str,
    context: &mut Context<'_>,
) -> Result<Value, MappingError> {
    let result = jmespath::interpret(input, compiled.as_ast(), context).map_err(native_error)?;
    context.work(0).map_err(native_error)?;
    let value = serde_json::to_value(result.as_ref()).map_err(|error| MappingError::Eval {
        expr: expr.to_string(),
        error: error.to_string(),
    })?;
    context.work(0).map_err(native_error)?;
    Ok(value)
}

/// Set a nested value using pre-parsed segments.
fn set_out_path_segments(
    root: &mut Value,
    out_path: &str,
    segments: &[String],
    value: Value,
    policy: OutPathConflictPolicy,
) -> Result<(), MappingError> {
    if segments.is_empty() {
        return Err(MappingError::InvalidRule(format!(
            "out_path has no segments (out_path={out_path})"
        )));
    }

    if !root.is_object() {
        *root = Value::Object(Map::new());
    }

    let mut cur = root;
    for (idx, seg) in segments.iter().enumerate() {
        let last = idx + 1 == segments.len();
        if last {
            match cur {
                Value::Object(m) => {
                    m.insert(seg.clone(), value);
                }
                _ => {
                    return Err(MappingError::OutPath {
                        path: out_path.to_string(),
                        error: "parent is not an object".to_string(),
                    });
                }
            }
            return Ok(());
        }

        match cur {
            Value::Object(m) => {
                let needs_new = !m.contains_key(seg) || !m.get(seg).is_some_and(|v| v.is_object());
                if needs_new {
                    match policy {
                        OutPathConflictPolicy::Overwrite => {
                            m.insert(seg.clone(), Value::Object(Map::new()));
                        }
                        OutPathConflictPolicy::Error => {
                            return Err(MappingError::OutPath {
                                path: out_path.to_string(),
                                error: format!("segment {seg} conflicts with non-object value"),
                            });
                        }
                    }
                }
                let Some(next) = m.get_mut(seg) else {
                    return Err(MappingError::OutPath {
                        path: out_path.to_string(),
                        error: format!("failed to access segment {seg}"),
                    });
                };
                cur = next;
            }
            _ => {
                return Err(MappingError::OutPath {
                    path: out_path.to_string(),
                    error: "root is not an object".to_string(),
                });
            }
        }
    }
    Ok(())
}

/// Build the canonical mapping input JSON view for a `NorthwardData`.
///
/// JSON shape (stable):
/// `{ boot_contract, event_kind, ts_ms, app:{...}, device:{...}, channel?, data:{...} }`
///
/// This is the **only** recommended input shape for `mapped_json` across all plugins.
pub fn build_mapping_input(
    plugin_type: &str,
    app_id: i32,
    app_name: &str,
    data: &NorthwardData,
    limits: &MappingLimits,
    control: &MappingControl,
) -> Result<Value, MappingError> {
    #[derive(Debug, Serialize)]
    struct MappingApp<'a> {
        id: i32,
        name: &'a str,
        plugin_type: &'a str,
    }
    #[derive(Debug, Serialize)]
    struct MappingDevice<'a> {
        id: i32,
        name: &'a str,
        #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
        r#type: Option<&'a str>,
    }
    #[derive(Debug, Serialize)]
    struct MappingInput<'a> {
        boot_contract: &'static str,
        event_kind: EnvelopeKind,
        ts_ms: i64,
        app: MappingApp<'a>,
        device: MappingDevice<'a>,
        data: &'a NorthwardData,
    }

    let kind = data.envelope_kind();
    let ts_ms = match data {
        NorthwardData::DeviceConnected(_) | NorthwardData::DeviceDisconnected(_) => {
            Utc::now().timestamp_millis()
        }
        NorthwardData::Telemetry(t) => t.timestamp.timestamp_millis(),
        NorthwardData::Attributes(a) => a.timestamp.timestamp_millis(),
        NorthwardData::Alarm(a) => a.timestamp.timestamp_millis(),
        NorthwardData::RpcResponse(r) => r.timestamp.timestamp_millis(),
        NorthwardData::WritePointResponse(r) => r.completed_at.timestamp_millis(),
    };

    let (device_id, device_name, device_type) = match data {
        NorthwardData::DeviceConnected(d) => (
            d.device_id,
            d.device_name.as_str(),
            Some(d.device_type.as_str()),
        ),
        NorthwardData::DeviceDisconnected(d) => (
            d.device_id,
            d.device_name.as_str(),
            Some(d.device_type.as_str()),
        ),
        NorthwardData::Telemetry(t) => (t.device_id, t.device_name.as_str(), None),
        NorthwardData::Attributes(a) => (a.device_id, a.device_name.as_str(), None),
        NorthwardData::Alarm(a) => (a.device_id, a.device_name.as_str(), None),
        NorthwardData::RpcResponse(r) => (
            r.device_id,
            r.device_name.as_deref().unwrap_or_default(),
            None,
        ),
        NorthwardData::WritePointResponse(r) => (r.device_id, "", None),
    };

    input::from_serializable(
        &MappingInput {
            boot_contract: sdk::SDK_BOOT_CONTRACT,
            event_kind: kind,
            ts_ms,
            app: MappingApp {
                id: app_id,
                name: app_name,
                plugin_type,
            },
            device: MappingDevice {
                id: device_id,
                name: device_name,
                r#type: device_type,
            },
            data,
        },
        limits,
        control,
    )
}

impl From<MappingError> for NorthwardError {
    /// Preserve terminal control and controlled allocation categories at the SDK boundary.
    fn from(error: MappingError) -> Self {
        match error {
            MappingError::Cancelled => Self::NotConnected,
            MappingError::DeadlineElapsed => Self::Timeout {
                timeout_ms: 0,
                operation: "mapping execution".into(),
            },
            MappingError::Allocation => Self::out_of_memory(),
            error => Self::SerializationError {
                reason: format!("mapping failed: {error}"),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{CompiledMappedJson, MappedJsonSpec, MappedRule, MappingError, MappingLimits};
    use crate::mapping::control::MappingControl;
    use serde_json::{json, Value};
    use std::error::Error as StdError;

    #[test]
    fn mapping_preserves_numbers_and_private_looking_objects_across_native_queries(
    ) -> Result<(), Box<dyn StdError>> {
        let input = json!({
            "ids": [i32::MIN, i32::MAX, u64::MAX],
            "numbers": [1, 2.5, 4],
            "nested": {"$serde_json::private::Number": "ordinary user object"},
            "values": [null, true, "18446744073709551615", {"value": 55.5}]
        });
        let spec = MappedJsonSpec {
            limits: MappingLimits::default(),
            rules: vec![
                MappedRule {
                    out_path: "exact".into(),
                    expr: "@".into(),
                },
                MappedRule {
                    out_path: "selected".into(),
                    expr: "ids[2]".into(),
                },
                MappedRule {
                    out_path: "sum".into(),
                    expr: "sum(numbers)".into(),
                },
            ],
        };
        let compiled = CompiledMappedJson::compile(&spec, &MappingControl::default())?;
        let result = compiled.apply(&input, &MappingControl::default())?;
        assert_eq!(result["exact"], input);
        assert_eq!(result["selected"], json!(u64::MAX));
        assert_eq!(result["sum"], json!(7.5));
        assert_eq!(
            compiled.apply_lossy(&input, &MappingControl::default())?,
            result
        );
        Ok(())
    }

    #[test]
    fn mapping_evaluation_errors_keep_strict_and_explicit_lossy_policies_distinct(
    ) -> Result<(), Box<dyn StdError>> {
        let compiled = CompiledMappedJson::compile(
            &MappedJsonSpec {
                limits: MappingLimits::default(),
                rules: vec![MappedRule {
                    out_path: "result".into(),
                    expr: "unknown_function(@)".into(),
                }],
            },
            &MappingControl::default(),
        )?;
        assert!(matches!(
            compiled.apply(&json!({"value":7}), &MappingControl::default()),
            Err(MappingError::Eval { .. })
        ));
        assert_eq!(
            compiled.apply_lossy(&json!({"value":7}), &MappingControl::default())?,
            json!({"result":Value::Null})
        );
        Ok(())
    }

    #[test]
    fn mapping_json_literals_keep_numeric_and_ordinary_object_meaning(
    ) -> Result<(), Box<dyn StdError>> {
        let compiled = CompiledMappedJson::compile(
            &MappedJsonSpec {
                limits: MappingLimits::default(),
                rules: vec![
                    MappedRule {
                        out_path: "literal".into(),
                        expr: "`55.5`".into(),
                    },
                    MappedRule {
                        out_path: "filtered".into(),
                        expr: "sum(numbers[?@ > `1.5`])".into(),
                    },
                    MappedRule {
                        out_path: "object".into(),
                        expr: "`{\"$serde_json::private::Number\":\"ordinary literal object\"}`"
                            .into(),
                    },
                ],
            },
            &MappingControl::default(),
        )?;
        let result = compiled.apply(&json!({"numbers":[1,2.5,4]}), &MappingControl::default())?;
        assert_eq!(result["literal"], json!(55.5));
        assert_eq!(result["filtered"], json!(6.5));
        assert_eq!(
            result["object"],
            json!({"$serde_json::private::Number":"ordinary literal object"})
        );
        Ok(())
    }
}

#[cfg(test)]
mod resource_boundary_tests {
    use super::*;
    use crate::mapping::control::MappingControl;
    use serde_json::json;
    use std::error::Error as StdError;

    /// A small expression must not construct a much larger intermediate join String.
    #[test]
    fn mapped_resource_limits_refuse_join_expansion_before_owned_output(
    ) -> Result<(), Box<dyn StdError>> {
        let expression = format!("join('{}', [{}])", "x".repeat(256), ["''"; 512].join(","));
        assert!(expression.len() < 4096);
        let spec: MappedJsonSpec = serde_json::from_value(json!({
            "rules": [{"outPath":"expanded", "expr":expression}],
            "limits": {"maxRules":8,"maxExpressionBytes":4096,"maxDepth":32,
                "maxValueNodes":2048,"maxValueBytes":1024,"maxWorkUnits":1048576}
        }))?;
        let mapping = CompiledMappedJson::compile(&spec, &MappingControl::default())?;
        assert!(
            mapping
                .apply(&json!({}), &MappingControl::default())
                .is_err(),
            "JMESPath must refuse the 130816-byte intermediate join before copying its output"
        );
        Ok(())
    }
}

#[cfg(test)]
mod limit_profile_tests {
    use super::*;
    use crate::mapping::control::MappingControl;
    use serde_json::json;
    use std::error::Error as StdError;
    /// Resource denials cannot be swallowed by the explicitly lossy mapping mode.
    #[test]
    fn one_rule_set_work_budget_survives_rule_boundaries_and_lossy_mode(
    ) -> Result<(), Box<dyn StdError>> {
        let mut admitted = None;
        for units in 1..=128 {
            let spec: MappedJsonSpec = serde_json::from_value(
                json!({"rules":[{"outPath":"first","expr":"value"}],"limits":{"maxWorkUnits":units}}),
            )?;
            if let Ok(compiled) = CompiledMappedJson::compile(&spec, &MappingControl::default()) {
                if compiled
                    .apply(&json!({"value":7}), &MappingControl::default())
                    .is_ok()
                {
                    admitted = Some(spec);
                    break;
                }
            }
        }
        let mut spec = admitted.ok_or("single rule never admitted")?;
        assert_eq!(
            CompiledMappedJson::compile(&spec, &MappingControl::default())?
                .apply(&json!({"value":7}), &MappingControl::default())?,
            json!({"first":7})
        );
        spec.rules.push(MappedRule {
            out_path: "second".into(),
            expr: "value".into(),
        });
        let compiled = CompiledMappedJson::compile(&spec, &MappingControl::default())?;
        assert!(matches!(
            compiled.apply(&json!({"value":7}), &MappingControl::default()),
            Err(MappingError::Resource(_))
        ));
        assert!(matches!(
            compiled.apply_lossy(&json!({"value":7}), &MappingControl::default()),
            Err(MappingError::Resource(_))
        ));
        Ok(())
    }
    /// Public JSON variants and arbitrary-precision numbers stay distinct in the bounded decoder.
    #[test]
    fn bounded_input_preserves_private_looking_objects_and_exact_numbers(
    ) -> Result<(), Box<dyn StdError>> {
        let value = json!({"marker":{"$serde_json::private::Number":"ordinary"},"wide":u64::MAX});
        let bytes = serde_json::to_vec(&value)?;
        assert_eq!(
            input::decode(
                &bytes,
                &MappingLimits::default(),
                &MappingControl::default()
            )?,
            value
        );
        let mut limits = MappingLimits {
            max_depth: 2,
            ..MappingLimits::default()
        };
        assert!(matches!(
            input::decode(br#"{"a":{"b":[1]}}"#, &limits, &MappingControl::default()),
            Err(MappingError::Resource(_))
        ));
        limits = MappingLimits {
            max_value_nodes: 2,
            ..MappingLimits::default()
        };
        assert!(matches!(
            input::decode(b"[1,2]", &limits, &MappingControl::default()),
            Err(MappingError::Resource(_))
        ));
        assert!(matches!(
            input::decode(
                b"[1,",
                &MappingLimits::default(),
                &MappingControl::default()
            ),
            Err(MappingError::InputJson(_))
        ));
        Ok(())
    }
    /// Configuration rejects invalid counts/source/depth before rule compilation and cloning.
    #[test]
    fn explicit_limits_reject_invalid_config_and_keep_old_defaults() -> Result<(), Box<dyn StdError>>
    {
        let old: MappedJsonSpec =
            serde_json::from_value(json!({"rules":[{"outPath":"v","expr":"value"}]}))?;
        assert_eq!(
            CompiledMappedJson::compile(&old, &MappingControl::default())?
                .apply(&json!({"value":7}), &MappingControl::default())?,
            json!({"v":7})
        );
        for limits in [
            json!({"maxRules":0}),
            json!({"maxDepth":129}),
            json!({"maxExpressionBytes":1}),
        ] {
            let spec: MappedJsonSpec = serde_json::from_value(
                json!({"rules":[{"outPath":"v","expr":"value"}],"limits":limits}),
            )?;
            assert!(CompiledMappedJson::compile(&spec, &MappingControl::default()).is_err());
        }
        Ok(())
    }
}
