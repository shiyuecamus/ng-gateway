//! Compile jq mappings once per route and apply them under one event deadline.
use self::control::MappingControl;
use jaq_core::{data::JustLut, unwrap_valr, Ctx, Filter, Vars};
use jaq_json::Val;
use ng_gateway_plugin_wire::envelope::EnvelopeKind;
use ng_gateway_sdk::{
    delivery_view::{BorrowedMetadata, DeliveryView},
    error::NorthwardError,
    northward::NorthwardData,
    sdk,
};
use serde::{Deserialize, Serialize};
use serde_json::{Error as JsonError, Map, Value};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt,
    sync::Arc,
    time::Instant,
};
use thiserror::Error;

/// Cooperative cancellation and absolute deadlines for synchronous mapping.
pub mod control;
pub(crate) mod input;
mod jq;
mod value;

/// One mapping rule: write `expr(input)` into `out_path`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MappedRule {
    /// Dot-separated output path (e.g. `payload.data.point_id`).
    pub out_path: String,
    /// jq expression evaluated against the input JSON.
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
    /// Maximum parser, AST, JSON and output-path depth (1..=128).
    pub max_depth: usize,
    /// Maximum logical nodes in the input, user AST or mapped output.
    pub max_value_nodes: usize,
    /// Limit on JSON content bytes and the serialized mapped object.
    pub max_value_bytes: usize,
    /// Cooperative time budget shared by all rules for one event, in milliseconds.
    pub eval_timeout_ms: u64,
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
            eval_timeout_ms: 50,
        }
    }
}
impl MappingLimits {
    /// Compare the limits that govern construction of the owned input tree.
    pub(crate) fn same_input_limits(&self, other: &Self) -> bool {
        self.max_depth == other.max_depth
            && self.max_value_nodes == other.max_value_nodes
            && self.max_value_bytes == other.max_value_bytes
    }

    /// Reject invalid profiles before any rule compilation or value copy.
    pub fn validate(&self) -> Result<(), MappingError> {
        if self.max_rules == 0
            || self.max_expression_bytes == 0
            || !(1..=128).contains(&self.max_depth)
            || self.max_value_nodes == 0
            || self.max_value_bytes == 0
            || self.eval_timeout_ms == 0
        {
            return Err(MappingError::Limit("invalid mapping limits"));
        }
        Ok(())
    }

    /// Check every configured route before persistence, including disabled routes.
    /// Use the activation compiler and release each filter before checking the next.
    pub fn validate_config(&self, config: &BTreeMap<String, String>) -> Result<(), MappingError> {
        self.validate_shape(config)?;
        for expr in config.values() {
            Expression::compile(expr.trim(), self)?;
        }
        Ok(())
    }

    /// Check borrowed sizes before reserving storage for an executable route.
    pub(crate) fn validate_shape(
        &self,
        config: &BTreeMap<String, String>,
    ) -> Result<(), MappingError> {
        self.validate_rules(
            config
                .iter()
                .map(|(path, expr)| (path.as_str(), expr.as_str())),
        )
    }

    fn validate_rules<'a>(
        &self,
        rules: impl ExactSizeIterator<Item = (&'a str, &'a str)>,
    ) -> Result<(), MappingError> {
        self.validate()?;
        if rules.len() > self.max_rules {
            return Err(MappingError::Limit("mapping rule count"));
        }
        let mut bytes = 0usize;
        for (path, expression) in rules {
            bytes = bytes
                .checked_add(path.len())
                .and_then(|total| total.checked_add(expression.len()))
                .filter(|total| *total <= self.max_expression_bytes)
                .ok_or(MappingError::Limit("mapping source bytes"))?;
            if path.split('.').count() > self.max_depth {
                return Err(MappingError::Limit("output path depth"));
            }
            if path.split('.').any(|part| part.trim().is_empty()) || expression.trim().is_empty() {
                return Err(MappingError::InvalidRule(
                    "empty output segment or jq expression".into(),
                ));
            }
        }
        Ok(())
    }
}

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
    /// Reject duplicate assignments and paths that overlap another rule's output.
    Error,
}

/// Mapping compilation/execution errors.
#[derive(Debug, Error)]
pub enum MappingError {
    /// Original attempt was revoked, never an ordinary lossy expression failure.
    #[error("mapping cancelled by original attempt")]
    Cancelled,
    /// The original deadline or the shared event budget elapsed.
    #[error("mapping deadline elapsed")]
    DeadlineElapsed,
    /// Preserve the original JSON parser failure.
    #[error("mapping input JSON failed: {0}")]
    InputJson(JsonError),
    /// Deterministic limit of the approved mapping. Allocation pressure is separate.
    #[error("mapping resource limit exceeded: {0}")]
    Limit(&'static str),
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

impl MappingError {
    /// A second value terminates the entire message, including unfiltered fallback routes.
    pub(crate) const MULTIPLE_OUTPUTS: &'static str = "multiple jq outputs";
}

/// A compiled mapping ready for hot-path apply.
#[derive(Debug, Clone)]
pub struct CompiledMappedJson {
    rules: Arc<[CompiledRule]>,
    conflict_policy: OutPathConflictPolicy,
    limits: MappingLimits,
}

#[derive(Debug)]
struct CompiledRule {
    out_path: String,
    segments: Box<[String]>,
    /// A parent written by a rule is distinct from an object created for a sibling path.
    assigned_parent: bool,
    expr: String,
    compiled: Expression,
}

/// Only bare jq field identifiers bypass the parser and VM.
enum Expression {
    DirectPath(Box<[String]>),
    Jq(Filter<JustLut<Val>>),
}

impl fmt::Debug for Expression {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DirectPath(path) => f.debug_tuple("DirectPath").field(path).finish(),
            Self::Jq(_) => f.write_str("Jq"),
        }
    }
}

impl Expression {
    fn compile(expr: &str, limits: &MappingLimits) -> Result<Self, MappingError> {
        if let Some(path) = expr.strip_prefix('.') {
            let parts = path.split('.');
            if parts.clone().all(|name| {
                let mut bytes = name.bytes();
                matches!(bytes.next(), Some(b'a'..=b'z' | b'A'..=b'Z' | b'_'))
                    && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
            }) {
                let depth = parts.clone().count();
                if depth > limits.max_depth {
                    return Err(MappingError::Limit("jq path depth"));
                }
                if depth >= limits.max_value_nodes {
                    return Err(MappingError::Limit("jq AST nodes"));
                }
                return Ok(Self::DirectPath(parts.map(str::to_owned).collect()));
            }
        }
        jq::compile(expr, limits).map(Self::Jq)
    }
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
        limits.validate_rules(rules.clone())?;
        let mut out = Vec::new();
        out.try_reserve_exact(rules.len())
            .map_err(|_| MappingError::Allocation)?;
        for (path, expression) in rules {
            control.check()?;
            let out_path = path.trim();
            let expr = expression.trim();
            let compiled = Expression::compile(expr, limits)?;
            out.push(CompiledRule {
                out_path: out_path.to_owned(),
                segments: out_path.split('.').map(|s| s.trim().to_owned()).collect(),
                assigned_parent: false,
                expr: expr.to_owned(),
                compiled,
            });
        }
        if matches!(conflict_policy, OutPathConflictPolicy::Error) {
            let mut assigned = BTreeSet::new();
            for rule in &mut out {
                let path = rule.segments.as_ref();
                rule.assigned_parent = (1..path.len()).any(|end| assigned.contains(&path[..end]));
                assigned.insert(path);
            }
        }
        control.check()?;
        Ok(Self {
            rules: out.into(),
            conflict_policy,
            limits: limits.clone(),
        })
    }

    /// Anchor the mapping budget at event admission. Re-entry may only shorten it.
    pub(crate) fn event_control(
        &self,
        original: &MappingControl,
        started: Instant,
    ) -> Result<MappingControl, MappingError> {
        original.limited(started, self.limits.eval_timeout_ms)
    }

    /// Build the same canonical mapping input for owned samples and borrowed delivery frames.
    pub fn apply_delivery_view(
        &self,
        plugin_type: &str,
        app_id: i32,
        app_name: &str,
        view: DeliveryView<'_>,
        control: &MappingControl,
    ) -> Result<Value, MappingError> {
        let control = self.event_control(control, Instant::now())?;
        if self.rules.is_empty() {
            return self.apply_rules(&Value::Null, false, &control);
        }
        let input = mapping_input(plugin_type, app_id, app_name, view, &self.limits, &control)?;
        self.apply_rules(&input, false, &control)
    }

    /// Apply each rule strictly. A missing field is one JSON null, unlike an empty jq stream.
    pub fn apply(&self, input: &Value, control: &MappingControl) -> Result<Value, MappingError> {
        self.apply_rules(input, false, &self.event_control(control, Instant::now())?)
    }

    /// Substitute null only for ordinary evaluation failures, never resource or control errors.
    pub fn apply_lossy(
        &self,
        input: &Value,
        control: &MappingControl,
    ) -> Result<Value, MappingError> {
        self.apply_rules(input, true, &self.event_control(control, Instant::now())?)
    }

    fn apply_rules(
        &self,
        input: &Value,
        lossy: bool,
        control: &MappingControl,
    ) -> Result<Value, MappingError> {
        control.check()?;
        input::check_value(input, &self.limits, control)?;
        let mut out = Map::new();
        let mut vm_input = None;
        let mut nodes = 1usize;
        let mut bytes = 0usize;
        for rule in self.rules.iter() {
            control.check()?;
            let result = rule.evaluate(input, &mut vm_input, &self.limits, control);
            control.check()?;
            let value = match result {
                Err(MappingError::Eval { .. }) if lossy => Value::Null,
                other => other?,
            };
            let stats = input::check_value(&value, &self.limits, control)?;
            if stats.depth.saturating_add(rule.segments.len()) > self.limits.max_depth {
                return Err(MappingError::Limit("mapped output depth"));
            }
            nodes = nodes
                .checked_add(stats.nodes)
                .and_then(|total| total.checked_add(rule.segments.len().saturating_sub(1)))
                .filter(|total| *total <= self.limits.max_value_nodes)
                .ok_or(MappingError::Limit("mapped output nodes"))?;
            bytes = bytes
                .checked_add(stats.bytes)
                .and_then(|total| total.checked_add(rule.out_path.len()))
                .filter(|total| *total <= self.limits.max_value_bytes)
                .ok_or(MappingError::Limit("mapped output bytes"))?;
            rule.insert(&mut out, value, self.conflict_policy)?;
        }
        control.check()?;
        let out = Value::Object(out);
        input::check_encoded_size(&out, self.limits.max_value_bytes, control)?;
        Ok(out)
    }
}

impl CompiledRule {
    /// An Eval may be lossy. Structural refusal, cancellation and resource errors are terminal.
    fn evaluate(
        &self,
        input: &Value,
        vm_input: &mut Option<Val>,
        limits: &MappingLimits,
        control: &MappingControl,
    ) -> Result<Value, MappingError> {
        let filter = match &self.compiled {
            Expression::DirectPath(segments) => {
                let mut current = input;
                for segment in segments {
                    current = match current {
                        Value::Object(fields) => match fields.get(segment) {
                            Some(value) => value,
                            None => return Ok(Value::Null),
                        },
                        Value::Null => return Ok(Value::Null),
                        _ => return Err(self.eval_error("field access requires an object")),
                    };
                }
                return Ok(current.clone());
            }
            Expression::Jq(filter) => filter,
        };
        let root = match vm_input {
            Some(root) => root,
            None => vm_input.insert(value::to_jaq(input, control)?),
        };
        control.check()?;
        let ctx = Ctx::<JustLut<Val>>::new(&filter.lut, Vars::new([]));
        let mut stream = filter.id.run((ctx, root.clone())).map(unwrap_valr);
        control.check()?;
        let first = stream.next();
        control.check()?;
        let Some(Ok(first)) = first else {
            return Err(self.eval_error(if first.is_none() {
                "jq produced no value"
            } else {
                "jq evaluation failed"
            }));
        };
        // No draining: a second JSON value is a contract violation in both modes.
        let second = stream.next();
        control.check()?;
        match second {
            Some(Ok(_)) => Err(MappingError::Limit(MappingError::MULTIPLE_OUTPUTS)),
            Some(Err(_)) => Err(self.eval_error("jq failed after its first result")),
            None => value::to_json(&first, limits, control, &self.expr),
        }
    }

    fn eval_error(&self, reason: &str) -> MappingError {
        MappingError::Eval {
            expr: self.expr.clone(),
            error: reason.to_owned(),
        }
    }

    /// Create missing parents, preserving all prior assignments under the strict policy.
    fn insert(
        &self,
        mut target: &mut Map<String, Value>,
        value: Value,
        policy: OutPathConflictPolicy,
    ) -> Result<(), MappingError> {
        let Some((leaf, parents)) = self.segments.split_last() else {
            return Err(MappingError::InvalidRule("missing output path".into()));
        };
        for segment in parents {
            let child = target
                .entry(segment.clone())
                .or_insert_with(|| Value::Object(Map::new()));
            if !child.is_object() && matches!(policy, OutPathConflictPolicy::Overwrite) {
                *child = Value::Object(Map::new());
            }
            target = child.as_object_mut().ok_or_else(|| MappingError::OutPath {
                path: self.out_path.clone(),
                error: format!("segment {segment} conflicts with a non-object value"),
            })?;
        }
        if matches!(policy, OutPathConflictPolicy::Error)
            && (self.assigned_parent || target.contains_key(leaf))
        {
            return Err(MappingError::OutPath {
                path: self.out_path.clone(),
                error: "output path overlaps an earlier assignment".into(),
            });
        }
        target.insert(leaf.clone(), value);
        Ok(())
    }
}

/// Build the canonical input shared by plugin deliveries and offline mapping tools.
pub fn build_mapping_input(
    plugin_type: &str,
    app_id: i32,
    app_name: &str,
    data: &NorthwardData,
    limits: &MappingLimits,
    control: &MappingControl,
) -> Result<Value, MappingError> {
    let control = control.limited(Instant::now(), limits.eval_timeout_ms)?;
    mapping_input(
        plugin_type,
        app_id,
        app_name,
        DeliveryView::from_data(data),
        limits,
        &control,
    )
}

fn mapping_input(
    plugin_type: &str,
    app_id: i32,
    app_name: &str,
    view: DeliveryView<'_>,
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
        data: DeliveryView<'a>,
    }

    control.check()?;
    // Decode borrowed raw metadata as public JSON before the SDK's generic Value deserializer
    // can classify a user key as serde_json's private arbitrary-precision marker.
    let mut metadata = HashMap::new();
    let view = match view {
        DeliveryView::Telemetry(mut telemetry) => {
            if let BorrowedMetadata::RawJson(raw) = telemetry.metadata {
                let Value::Object(fields) = input::decode(raw.as_bytes(), limits, control)? else {
                    return Err(MappingError::InvalidRule(
                        "telemetry metadata must be an object".into(),
                    ));
                };
                metadata
                    .try_reserve(fields.len())
                    .map_err(|_| MappingError::Allocation)?;
                metadata.extend(fields);
                telemetry.metadata = BorrowedMetadata::Map(&metadata);
            }
            DeliveryView::Telemetry(telemetry)
        }
        other => other,
    };
    input::from_serializable(
        &MappingInput {
            boot_contract: sdk::SDK_BOOT_CONTRACT,
            event_kind: view.envelope_kind(),
            ts_ms: view.timestamp_ms(),
            app: MappingApp {
                id: app_id,
                name: app_name,
                plugin_type,
            },
            device: MappingDevice {
                id: view.device_id(),
                name: view.device_name(),
                r#type: view.device_type(),
            },
            data: view,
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
mod tests;
