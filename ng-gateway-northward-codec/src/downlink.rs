use crate::{
    codec::{decode_downlink_envelope, DecodeError},
    mapping::{
        control::MappingControl, input as mapping_input, CompiledMappedJson, MappingError,
        MappingLimits,
    },
    payload::{ExprDialect, MappedJsonConfig},
};
use ng_gateway_plugin_wire::envelope::EnvelopeKind;
use ng_gateway_sdk::{
    admission::{ByteBudget, ByteLease},
    error::{NorthwardError, NorthwardResult},
    northward::{
        model::{Command, ServerRpcResponse, WritePoint},
        NorthwardEvent,
    },
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{sync::Arc, time::Instant};

/// Downlink event kind used for mapping into `NorthwardEvent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownlinkKind {
    WritePoint,
    CommandReceived,
    RpcResponseReceived,
}

impl From<DownlinkKind> for EnvelopeKind {
    fn from(value: DownlinkKind) -> Self {
        match value {
            DownlinkKind::WritePoint => EnvelopeKind::WritePoint,
            DownlinkKind::CommandReceived => EnvelopeKind::CommandReceived,
            DownlinkKind::RpcResponseReceived => EnvelopeKind::RpcResponseReceived,
        }
    }
}

impl TryFrom<EnvelopeKind> for DownlinkKind {
    type Error = ();

    fn try_from(value: EnvelopeKind) -> Result<Self, Self::Error> {
        match value {
            EnvelopeKind::WritePoint => Ok(DownlinkKind::WritePoint),
            EnvelopeKind::CommandReceived => Ok(DownlinkKind::CommandReceived),
            EnvelopeKind::RpcResponseReceived => Ok(DownlinkKind::RpcResponseReceived),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownlinkConfig {
    /// Master switch for downlink subscription and mappings.
    ///
    /// NOTE: Defaults to `true` to keep backward compatibility when older configs
    /// do not contain this field.
    #[serde(default = "default_enabled_true")]
    pub enabled: bool,
    /// Downlink mappings (Pulsar -> Gateway), by `NorthwardEvent` kind.
    #[serde(default)]
    pub write_point: EventDownlink,
    #[serde(default)]
    pub command_received: EventDownlink,
    #[serde(default)]
    pub rpc_response_received: EventDownlink,
}

impl Default for DownlinkConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            write_point: EventDownlink::default(),
            command_received: EventDownlink::default(),
            rpc_response_received: EventDownlink::default(),
        }
    }
}

/// Default `true` helper for config toggles.
fn default_enabled_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EventDownlink {
    #[serde(default)]
    pub enabled: bool,
    /// Exact topic for subscription.
    ///
    /// Notes:
    /// - Downlink subscription only supports exact topics (NO templates / wildcards / regex).
    /// - Put request-scoped identifiers (e.g., request_id) in message key/properties/payload,
    ///   rather than encoding them into topic names.
    #[serde(default = "EventDownlink::default_downlink_topic")]
    pub topic: String,
    #[serde(default)]
    pub payload: DownlinkPayloadConfig,
    #[serde(default)]
    pub ack_policy: AckPolicy,
    #[serde(default)]
    pub failure_policy: FailurePolicy,
}

impl Default for EventDownlink {
    fn default() -> Self {
        Self {
            enabled: false,
            topic: EventDownlink::default_downlink_topic(),
            payload: DownlinkPayloadConfig::default(),
            ack_policy: AckPolicy::OnSuccess,
            failure_policy: FailurePolicy::Error,
        }
    }
}

impl EventDownlink {
    fn default_downlink_topic() -> String {
        // Default to a single shared downlink topic. Users can split by event-kind if desired.
        "persistent://public/default/ng.downlink".to_string()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum DownlinkPayloadConfig {
    /// Recommended stable envelope json:
    /// { boot_contract, event:{kind}, payload:{data} }
    #[default]
    EnvelopeJson,
    /// Declarative mapping from input JSON to the target event struct.
    ///
    /// IMPORTANT:
    /// - When multiple event routes share one topic, `mapped_json` should set a filter
    ///   to avoid treating other event types as mapping errors.
    MappedJson {
        /// Required even on inactive routes so stored expressions cannot change dialect silently.
        #[serde(rename = "exprDialect")]
        expr_dialect: ExprDialect,
        config: MappedJsonConfig,
        #[serde(default)]
        limits: MappingLimits,
        #[serde(default)]
        filter: MappedDownlinkFilterConfig,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum MappedDownlinkFilterConfig {
    /// No filter. The route will always attempt to map JSON into the target event struct.
    ///
    /// NOTE: If multiple routes share the same topic, leaving this as `none` may cause
    /// noisy mapping errors for messages that belong to other routes.
    #[default]
    None,
    /// Extract a discriminator from JSON using JSON Pointer and compare with the expected value.
    ///
    /// Example pointers:
    /// - `/event_type`
    /// - `/event/kind`
    JsonPointer {
        /// JSON Pointer string (RFC 6901).
        pointer: String,
        /// Expected value (string comparison).
        equals: String,
    },
    /// Compare a message property (key/value) with the expected value.
    /// (Replaced `PulsarProperty` to be generic)
    Property {
        /// Property key.
        key: String,
        /// Expected property value.
        equals: String,
    },
    /// Compare message key with the expected value.
    /// (Replaced `PulsarKey` to be generic)
    Key {
        /// Expected message key.
        equals: String,
    },
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AckPolicy {
    /// Ack only when successfully decoded and forwarded.
    #[default]
    OnSuccess,
    /// Always ack even on decode errors (drop-on-failure semantics).
    Always,
    /// Never ack (debug / external ack management).
    Never,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FailurePolicy {
    Drop,
    #[default]
    Error,
}

/// One configured event route, compiled for the lifetime of its plugin configuration.
#[derive(Debug)]
struct Route {
    kind: DownlinkKind,
    payload: PreparedPayload,
}

/// Only executable mappings and their immutable limits enter message processing.
#[derive(Debug)]
enum PreparedPayload {
    Envelope,
    Mapped {
        filter: MappedDownlinkFilterConfig,
        limits: MappingLimits,
        compiled: Box<CompiledMappedJson>,
    },
}

impl PreparedPayload {
    /// Prefer header/key routes, then pointer filters, typed envelopes, and unfiltered mappings.
    fn priority(&self) -> u8 {
        match self {
            Self::Envelope => 2,
            Self::Mapped { filter, .. } => match filter {
                MappedDownlinkFilterConfig::Property { .. }
                | MappedDownlinkFilterConfig::Key { .. } => 0,
                MappedDownlinkFilterConfig::JsonPointer { .. } => 1,
                MappedDownlinkFilterConfig::None => 3,
            },
        }
    }
}

/// Prepared logic and one acknowledgement policy for an exact subscribed topic.
#[derive(Debug)]
pub struct DownlinkTopic {
    /// Native acknowledgement policy shared by all routes on this topic.
    pub ack_policy: AckPolicy,
    /// Error handling policy shared by all routes on this topic.
    pub failure_policy: FailurePolicy,
    routes: Vec<Route>,
}

/// Configuration-scoped exact topics and their charged executable mappings.
#[derive(Debug)]
pub struct DownlinkRouteTable {
    topics: Vec<String>,
    bindings: Vec<DownlinkTopic>,
    _storage: ByteLease,
}

impl DownlinkRouteTable {
    /// Compile all enabled routes before opening a native consumer.
    pub fn compile(
        enabled: bool,
        configured: &[(DownlinkKind, &EventDownlink)],
        original: &ByteBudget,
    ) -> NorthwardResult<Option<Arc<Self>>> {
        if !enabled {
            return Ok(None);
        }
        if configured.len() > 3 {
            return Err(configuration("at most one downlink route per event kind"));
        }
        let mut selected = Vec::with_capacity(configured.len());
        let mut bytes = 0usize;
        for &(kind, route) in configured {
            if !route.enabled {
                continue;
            }
            if kind != DownlinkKind::RpcResponseReceived
                && (route.ack_policy != AckPolicy::OnSuccess
                    || route.failure_policy != FailurePolicy::Error)
            {
                return Err(configuration(
                    "control topics require on_success acknowledgement and error handling",
                ));
            }
            if selected.iter().any(|(_, other, _)| *other == kind) {
                return Err(configuration("duplicate downlink event kind"));
            }
            let topic = exact_topic(&route.topic)?;
            let mut retained = topic
                .len()
                .checked_add(size_of::<String>() + size_of::<DownlinkTopic>() + size_of::<Route>())
                .ok_or_else(NorthwardError::out_of_memory)?;
            if let DownlinkPayloadConfig::MappedJson {
                config,
                limits,
                filter,
                ..
            } = &route.payload
            {
                limits
                    .validate_shape(config)
                    .map_err(|error| configuration(error.to_string()))?;
                retained = retained
                    .checked_add(
                        CompiledMappedJson::configuration_bytes(config)
                            .ok_or_else(NorthwardError::out_of_memory)?,
                    )
                    .and_then(|total| total.checked_add(filter.bytes()?))
                    .ok_or_else(NorthwardError::out_of_memory)?;
            }
            bytes = bytes
                .checked_add(retained)
                .ok_or_else(NorthwardError::out_of_memory)?;
            selected.push((topic, kind, route));
        }
        if selected.is_empty() {
            return Ok(None);
        }
        // Sort borrowed configuration. The same topic can have only one transport policy.
        selected.sort_by_key(|(topic, _, _)| *topic);
        for pair in selected.windows(2) {
            if pair[0].0 == pair[1].0
                && (pair[0].2.ack_policy != pair[1].2.ack_policy
                    || pair[0].2.failure_policy != pair[1].2.failure_policy)
            {
                return Err(configuration(format!(
                    "conflicting downlink policies for {}",
                    pair[0].0
                )));
            }
        }
        let storage = original
            .reserve(bytes)
            .ok_or_else(NorthwardError::out_of_memory)?;
        let control = MappingControl::default();
        let mut topics = Vec::with_capacity(selected.len());
        let mut bindings = Vec::<DownlinkTopic>::with_capacity(selected.len());
        for group in selected.chunk_by(|a, b| a.0 == b.0) {
            let (topic, _, first) = group[0];
            let mut routes = Vec::with_capacity(group.len());
            for &(_, kind, route) in group {
                let payload = match &route.payload {
                    DownlinkPayloadConfig::EnvelopeJson => PreparedPayload::Envelope,
                    DownlinkPayloadConfig::MappedJson {
                        expr_dialect: ExprDialect::JqV1,
                        config,
                        limits,
                        filter,
                    } => PreparedPayload::Mapped {
                        compiled: Box::new(
                            CompiledMappedJson::compile_config(config, limits, &control).map_err(
                                |error| match error {
                                    MappingError::Allocation => NorthwardError::out_of_memory(),
                                    other => configuration(other.to_string()),
                                },
                            )?,
                        ),
                        filter: filter.clone(),
                        limits: limits.clone(),
                    },
                };
                routes.push(Route { kind, payload });
            }
            routes.sort_by_key(|route| route.payload.priority());
            topics.push(topic.to_owned());
            bindings.push(DownlinkTopic {
                ack_policy: first.ack_policy,
                failure_policy: first.failure_policy,
                routes,
            });
        }
        Ok(Some(Arc::new(Self {
            topics,
            bindings,
            _storage: storage,
        })))
    }

    /// Return the stable, sorted list required by native subscriptions.
    pub fn topics(&self) -> &[String] {
        &self.topics
    }

    /// Resolve the exact logical topic without cloning its routes or policies.
    pub fn topic(&self, name: &str) -> Option<&DownlinkTopic> {
        let index = self
            .topics
            .binary_search_by(|topic| topic.as_str().cmp(name))
            .ok()?;
        self.bindings.get(index)
    }
}

/// Native metadata borrowed for one message. The property predicate avoids a copied header list.
pub struct DownlinkMessageMeta<'a, F> {
    /// Native message or partition key when present and representable.
    pub key: Option<&'a str>,
    /// Match a key and value against the original native properties.
    pub has_property: F,
}

impl DownlinkTopic {
    /// A topic that can carry any control inherits the durable policy for every
    /// record, including malformed bytes that cannot identify a route.
    pub fn reliable(&self) -> bool {
        self.routes
            .iter()
            .any(|route| route.kind != DownlinkKind::RpcResponseReceived)
    }

    /// Try routes in specificity order. A matching discriminator fixes the event
    /// kind, and no route may recover from a violation of the single-value contract.
    pub fn decode(
        &self,
        meta: &DownlinkMessageMeta<'_, impl Fn(&str, &str) -> bool>,
        bytes: &[u8],
        original: &MappingControl,
    ) -> Result<Option<NorthwardEvent>, DecodeError> {
        let started = Instant::now();
        let mut control = original.clone();
        let mut first_error = None;
        let mut input: Option<(&MappingLimits, Option<Value>)> = None;
        let mut envelope_tried = false;
        for route in &self.routes {
            control.check()?;
            let mut claimed = false;
            let result = match &route.payload {
                PreparedPayload::Envelope => {
                    if envelope_tried {
                        continue;
                    }
                    envelope_tried = true;
                    decode_downlink_envelope(bytes, |kind| {
                        self.routes.iter().any(|route| {
                            matches!(route.payload, PreparedPayload::Envelope)
                                && EnvelopeKind::from(route.kind) == kind
                        })
                    })
                }
                PreparedPayload::Mapped {
                    filter,
                    limits,
                    compiled,
                } => {
                    // A fallback route may tighten the deadline, but cannot renew it.
                    control = compiled.event_control(&control, started)?;
                    if input
                        .as_ref()
                        .is_none_or(|(previous, _)| !limits.same_input_limits(previous))
                    {
                        // Release the previous tree before admitting one under a different contract.
                        drop(input.take());
                        let parsed = match mapping_input::decode(bytes, limits, &control) {
                            Ok(value) => Some(value),
                            Err(MappingError::InputJson(error)) => {
                                first_error.get_or_insert(DecodeError::Json(error));
                                None
                            }
                            Err(error @ MappingError::Limit(_)) => {
                                // A narrower route may reject this input before another
                                // route can decode it under its own independent limits.
                                first_error = Some(DecodeError::Mapping(error));
                                None
                            }
                            Err(error) => return Err(DecodeError::Mapping(error)),
                        };
                        input = Some((limits, parsed));
                    }
                    let Some((_, Some(value))) = &input else {
                        continue;
                    };
                    if !filter.matches(meta, value) {
                        continue;
                    }
                    claimed = !matches!(filter, MappedDownlinkFilterConfig::None);
                    compiled
                        .apply(value, &control)
                        .map_err(DecodeError::Mapping)
                        .and_then(|value| mapped_event(route.kind, value))
                }
            };
            control.check()?;
            match result {
                Ok(Some(event)) => return Ok(Some(event)),
                Ok(None) => {}
                Err(
                    error @ DecodeError::Mapping(MappingError::Limit(
                        MappingError::MULTIPLE_OUTPUTS,
                    )),
                ) => return Err(error),
                Err(error) if claimed || !error.permanent() => return Err(error),
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        control.check()?;
        first_error.map_or(Ok(None), Err)
    }
}

impl MappedDownlinkFilterConfig {
    /// Reserve only strings that are retained in the executable filter.
    fn bytes(&self) -> Option<usize> {
        match self {
            Self::None => Some(0),
            Self::JsonPointer { pointer, equals } => pointer.len().checked_add(equals.len()),
            Self::Property { key, equals } => key.len().checked_add(equals.len()),
            Self::Key { equals } => Some(equals.len()),
        }
    }

    /// Inspect a borrowed input without cloning any broker property.
    fn matches(
        &self,
        meta: &DownlinkMessageMeta<'_, impl Fn(&str, &str) -> bool>,
        input: &Value,
    ) -> bool {
        match self {
            Self::None => true,
            Self::JsonPointer { pointer, equals } => match input.pointer(pointer) {
                Some(Value::String(value)) => value == equals,
                Some(Value::Number(value)) => value.to_string() == *equals,
                Some(Value::Bool(value)) => (if *value { "true" } else { "false" }) == equals,
                _ => false,
            },
            Self::Property { key, equals } => (meta.has_property)(key, equals),
            Self::Key { equals } => meta.key.is_some_and(|key| key == equals),
        }
    }
}

/// Normalize the original topic without allocating any message-path string.
fn exact_topic(topic: &str) -> NorthwardResult<&str> {
    let topic = topic.trim();
    if topic.is_empty()
        || topic.contains("{{")
        || topic.contains("}}")
        || topic.contains('*')
        || topic.starts_with("re:")
        || topic.starts_with("regex:")
    {
        return Err(configuration(
            "downlink topic must be a nonempty exact topic",
        ));
    }
    Ok(topic)
}

fn configuration(message: impl Into<String>) -> NorthwardError {
    NorthwardError::ConfigurationError {
        message: message.into(),
    }
}

/// Move an opaque JSON field directly into the event. A second deserialization into
/// `Value` can interpret user keys as serde_json's private number or raw-value markers.
fn take_optional_json(value: &mut Value, field: &str) -> Option<Value> {
    value
        .as_object_mut()?
        .remove(field)
        .filter(|v| !v.is_null())
}

fn mapped_event(
    kind: DownlinkKind,
    mut value: Value,
) -> Result<Option<NorthwardEvent>, DecodeError> {
    let event = match kind {
        DownlinkKind::WritePoint => {
            // A private-looking object must never become a scalar control value.
            if value.get("value").is_some_and(Value::is_object) {
                return Err(DecodeError::Payload("write value must be a scalar".into()));
            }
            // Decoding Number through Value would coerce the original token -0 to i64 zero
            // before WritePoint can select the declared floating-point width.
            serde_json::to_vec(&value)
                .and_then(|bytes| serde_json::from_slice::<WritePoint>(&bytes))
                .map(NorthwardEvent::WritePoint)
        }
        DownlinkKind::CommandReceived => {
            let params = take_optional_json(&mut value, "params");
            serde_json::from_value::<Command>(value)
                .map(|command| NorthwardEvent::CommandReceived(Command { params, ..command }))
        }
        DownlinkKind::RpcResponseReceived => {
            let result = take_optional_json(&mut value, "result");
            serde_json::from_value::<ServerRpcResponse>(value).map(|response| {
                NorthwardEvent::RpcResponseReceived(ServerRpcResponse { result, ..response })
            })
        }
    };
    event
        .map(Some)
        .map_err(|error| DecodeError::Payload(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::payload::UplinkPayloadConfig;
    use ::tokio_util::sync::CancellationToken;
    use ng_gateway_models::value::{data_type::DataType, NGValue};
    use ng_gateway_sdk::cancellation::Cancellation;
    use serde_json::json;
    use std::{error::Error as StdError, io::ErrorKind as StdErrorKind, thread, time::Duration};

    type TestResult = Result<(), Box<dyn StdError>>;

    /// All three events accept the same input so an accidental fallback would succeed.
    fn mapped_route(
        kind: DownlinkKind,
        expression: &str,
        filter: MappedDownlinkFilterConfig,
    ) -> EventDownlink {
        let fields = match kind {
            DownlinkKind::WritePoint => vec![
                ("requestId", ".id"),
                ("idempotencyKey", ".intent"),
                ("pointId", ".point"),
                ("valueType", ".ty"),
                ("value", expression),
                ("timestamp", ".ts"),
            ],
            DownlinkKind::CommandReceived => vec![
                ("correlationId", ".id"),
                ("key", ".key"),
                ("targetType", ".target"),
                ("params", expression),
            ],
            DownlinkKind::RpcResponseReceived => vec![
                ("request_id", ".id"),
                ("target_type", ".target"),
                ("timestamp", ".ts"),
                ("result", expression),
            ],
        };
        EventDownlink {
            enabled: true,
            topic: "shared".into(),
            payload: DownlinkPayloadConfig::MappedJson {
                expr_dialect: ExprDialect::JqV1,
                config: fields
                    .into_iter()
                    .map(|(k, v)| (k.into(), v.into()))
                    .collect(),
                limits: MappingLimits::default(),
                filter,
            },
            ..EventDownlink::default()
        }
    }

    /// Preserve numeric spelling through the first decode, including the integer token -0.
    fn message(token: &str, ty: DataType, selected: bool) -> String {
        format!(
            r#"{{
            "id":"call-1","intent":"intent-1","point":7,"key":"read","target":"GATEWAY",
            "ts":"2026-01-02T03:04:05Z","ids":[7,8],"selected":{selected},
            "ty":{},"v":{token}
        }}"#,
            ty as i16
        )
    }

    #[test]
    fn matched_routes_own_the_event_even_when_mapping_fails() -> TestResult {
        use DownlinkKind::{CommandReceived, RpcResponseReceived, WritePoint};
        use MappedDownlinkFilterConfig::{JsonPointer, Key, Property};

        let budget = ByteBudget::try_new(1024 * 1024)?;
        let control = MappingControl::default();
        let hit = DownlinkMessageMeta {
            key: Some("chosen"),
            has_property: |k: &str, v: &str| k == "kind" && v == "chosen",
        };
        let miss = DownlinkMessageMeta {
            key: Some("other"),
            has_property: |_: &str, _: &str| false,
        };
        let selected = message("1.25", DataType::Float64, true);
        let other = message("1.25", DataType::Float64, false);
        for (kind, fallback_kind, filter) in [
            (
                CommandReceived,
                WritePoint,
                Key {
                    equals: "chosen".into(),
                },
            ),
            (
                WritePoint,
                CommandReceived,
                Property {
                    key: "kind".into(),
                    equals: "chosen".into(),
                },
            ),
            (
                CommandReceived,
                RpcResponseReceived,
                JsonPointer {
                    pointer: "/selected".into(),
                    equals: "true".into(),
                },
            ),
            (
                RpcResponseReceived,
                CommandReceived,
                Key {
                    equals: "chosen".into(),
                },
            ),
        ] {
            let fallback = mapped_route(fallback_kind, ".v", MappedDownlinkFilterConfig::None);
            for expr in [".ids[]", "empty"] {
                let first = mapped_route(kind, expr, filter.clone());
                let table = DownlinkRouteTable::compile(
                    true,
                    &[(fallback_kind, &fallback), (kind, &first)],
                    &budget,
                )?
                .ok_or("missing table")?;
                let topic = table.topic("shared").ok_or("missing topic")?;
                let result = topic.decode(&hit, selected.as_bytes(), &control);
                if expr == "empty" {
                    assert!(matches!(
                        result,
                        Err(DecodeError::Mapping(MappingError::Eval { .. }))
                    ));
                } else {
                    assert!(matches!(
                        result,
                        Err(DecodeError::Mapping(MappingError::Limit(
                            "multiple jq outputs"
                        )))
                    ));
                }
                let event = topic
                    .decode(&miss, other.as_bytes(), &control)?
                    .ok_or("lost fallback")?;
                assert_eq!(event.envelope_kind(), EnvelopeKind::from(fallback_kind));
            }
        }
        Ok(())
    }

    #[test]
    fn claimed_payload_errors_and_unfiltered_multi_value_errors_are_terminal() -> TestResult {
        let budget = ByteBudget::try_new(1024 * 1024)?;
        let control = MappingControl::default();
        let meta = DownlinkMessageMeta {
            key: Some("write"),
            has_property: |_: &str, _: &str| false,
        };
        let fallback = mapped_route(
            DownlinkKind::CommandReceived,
            ".v",
            MappedDownlinkFilterConfig::None,
        );
        let input = message("1.25", DataType::Float64, true);
        for (expr, filter) in [
            (
                ".ids",
                MappedDownlinkFilterConfig::Key {
                    equals: "write".into(),
                },
            ),
            (".ids[]", MappedDownlinkFilterConfig::None),
        ] {
            let first = mapped_route(DownlinkKind::WritePoint, expr, filter);
            let table = DownlinkRouteTable::compile(
                true,
                &[
                    (DownlinkKind::WritePoint, &first),
                    (DownlinkKind::CommandReceived, &fallback),
                ],
                &budget,
            )?
            .ok_or("missing table")?;
            let result = table.topic("shared").ok_or("missing topic")?.decode(
                &meta,
                input.as_bytes(),
                &control,
            );
            if expr == ".ids" {
                assert!(matches!(result, Err(DecodeError::Payload(_))));
            } else {
                assert!(matches!(
                    result,
                    Err(DecodeError::Mapping(MappingError::Limit(
                        "multiple jq outputs"
                    )))
                ));
            }
        }
        Ok(())
    }

    #[test]
    fn numeric_zero_keeps_its_sign_in_command_params_and_typed_writes() -> TestResult {
        let budget = ByteBudget::try_new(1024 * 1024)?;
        let control = MappingControl::default();
        let meta = DownlinkMessageMeta {
            key: None,
            has_property: |_: &str, _: &str| false,
        };
        for expr in [".v", "(.v)", ".v | ."] {
            for kind in [DownlinkKind::CommandReceived, DownlinkKind::WritePoint] {
                let route = mapped_route(kind, expr, MappedDownlinkFilterConfig::None);
                let table = DownlinkRouteTable::compile(true, &[(kind, &route)], &budget)?
                    .ok_or("missing table")?;
                let topic = table.topic("shared").ok_or("missing topic")?;
                for ty in [DataType::Float32, DataType::Float64] {
                    for token in ["0", "-0", "-0.0", "-0e42"] {
                        let raw = message(token, ty, true);
                        let event = topic
                            .decode(&meta, raw.as_bytes(), &control)?
                            .ok_or("missing event")?;
                        let expected = if token.starts_with('-') {
                            -0.0_f64
                        } else {
                            0.0_f64
                        };
                        match (kind, event) {
                            (
                                DownlinkKind::CommandReceived,
                                NorthwardEvent::CommandReceived(cmd),
                            ) => {
                                let value = cmd
                                    .params
                                    .and_then(|v| v.as_f64())
                                    .ok_or("numeric params")?;
                                assert_eq!(value.to_bits(), expected.to_bits(), "{expr}: {token}");
                            }
                            (DownlinkKind::WritePoint, NorthwardEvent::WritePoint(write)) => {
                                match (ty, write.value) {
                                    (DataType::Float32, NGValue::Float32(v)) => assert_eq!(
                                        v.to_bits(),
                                        (expected as f32).to_bits(),
                                        "{expr}: {token}"
                                    ),
                                    (DataType::Float64, NGValue::Float64(v)) => assert_eq!(
                                        v.to_bits(),
                                        expected.to_bits(),
                                        "{expr}: {token}"
                                    ),
                                    _ => return Err("wrong write type".into()),
                                }
                            }
                            _ => return Err("wrong event kind".into()),
                        }
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn mapped_payloads_require_an_explicit_jq_dialect_in_both_directions() -> TestResult {
        for marker in [
            json!({}),
            json!({"exprDialect":"unknown"}),
            json!({"expr_dialect":"jq_v1"}),
            json!({"exprDialect":null}),
            json!({"exprDialect":{"jq_v1":null}}),
            json!({"exprDialect":["jq_v1"]}),
            json!({"exprDialect":1}),
        ] {
            let mut config = marker;
            config["mode"] = json!("mapped_json");
            config["config"] = json!({"field":".x"});
            let bytes = serde_json::to_vec(&config)?;
            assert!(serde_json::from_slice::<UplinkPayloadConfig>(&bytes).is_err());
            assert!(serde_json::from_slice::<DownlinkPayloadConfig>(&bytes).is_err());
            assert!(serde_json::from_value::<UplinkPayloadConfig>(config.clone()).is_err());
            assert!(serde_json::from_value::<DownlinkPayloadConfig>(config).is_err());
        }
        let config = json!({"mode":"mapped_json", "exprDialect":"jq_v1", "config":{"field":".x"}});
        let uplink: UplinkPayloadConfig = serde_json::from_value(config.clone())?;
        let downlink: DownlinkPayloadConfig = serde_json::from_value(config)?;
        for payload in [
            serde_json::to_value(uplink)?,
            serde_json::to_value(downlink)?,
        ] {
            assert_eq!(payload["exprDialect"], "jq_v1");
            assert_eq!(payload["config"]["field"], ".x");
            assert_eq!(payload["limits"]["evalTimeoutMs"], 50);
        }
        Ok(())
    }

    #[test]
    fn mapped_downlink_preserves_opaque_objects_in_commands_and_rpc_responses() -> TestResult {
        let budget = ByteBudget::try_new(1024 * 1024)?;
        let meta = DownlinkMessageMeta {
            key: None,
            has_property: |_: &str, _: &str| false,
        };
        for (kind, config) in [
            (
                DownlinkKind::CommandReceived,
                json!({"correlationId":".id","key":".key","targetType":".target","params":".object"}),
            ),
            (
                DownlinkKind::RpcResponseReceived,
                json!({"request_id":".id","target_type":".target","timestamp":".ts","result":".object | ."}),
            ),
        ] {
            let route: EventDownlink = serde_json::from_value(json!({
                "enabled":true, "topic":"opaque",
                "payload":{"mode":"mapped_json", "exprDialect":"jq_v1", "config":config}
            }))?;
            let table = DownlinkRouteTable::compile(true, &[(kind, &route)], &budget)?
                .ok_or("missing mapping table")?;
            let topic = table.topic("opaque").ok_or("missing mapped route")?;
            for object in [
                json!({"$serde_json::private::Number":"ordinary user object"}),
                json!({"$serde_json::private::Number":"17"}),
                json!({"nested":[u64::MAX, {"$serde_json::private::Number":"17"}]}),
                Value::Null,
            ] {
                let input = serde_json::to_vec(&json!({
                    "id":"one", "key":"read", "target":"GATEWAY",
                    "ts":"2026-01-02T03:04:05Z", "object":object
                }))?;
                let event = topic.decode(&meta, &input, &MappingControl::default())?;
                let actual = match (kind, event) {
                    (DownlinkKind::CommandReceived, Some(NorthwardEvent::CommandReceived(cmd))) => {
                        cmd.params
                    }
                    (
                        DownlinkKind::RpcResponseReceived,
                        Some(NorthwardEvent::RpcResponseReceived(rpc)),
                    ) => rpc.result,
                    _ => return Err("wrong mapped event kind".into()),
                };
                assert_eq!(actual, (!object.is_null()).then_some(object));
            }
        }
        Ok(())
    }

    #[test]
    fn mapped_event_keeps_declared_scalar_and_command_field_validation() {
        let mut write = json!({
            "requestId":"id", "idempotencyKey":"intent", "pointId":7,
            "valueType":DataType::UInt8, "value":17, "timestamp":"2026-01-02T03:04:05Z"
        });
        assert!(matches!(
            mapped_event(DownlinkKind::WritePoint, write.clone()),
            Ok(Some(NorthwardEvent::WritePoint(_)))
        ));
        write["value"] = json!({"$serde_json::private::Number":"17"});
        assert!(matches!(
            mapped_event(DownlinkKind::WritePoint, write),
            Err(DecodeError::Payload(_))
        ));
        let unknown = json!({
            "correlationId":"id", "key":"read", "targetType":"GATEWAY", "params":{}, "unexpected":true
        });
        assert!(matches!(
            mapped_event(DownlinkKind::CommandReceived, unknown),
            Err(DecodeError::Payload(_))
        ));
    }

    #[test]
    fn expired_filter_cannot_turn_into_an_unmatched_delivery() -> TestResult {
        let budget = ByteBudget::try_new(64 * 1024)?;
        let route = EventDownlink {
            enabled: true,
            topic: "filtered".into(),
            payload: DownlinkPayloadConfig::MappedJson {
                expr_dialect: ExprDialect::JqV1,
                config: [("requestId".into(), ".id".into())].into(),
                limits: MappingLimits {
                    eval_timeout_ms: 1,
                    ..MappingLimits::default()
                },
                filter: MappedDownlinkFilterConfig::Property {
                    key: "kind".into(),
                    equals: "write".into(),
                },
            },
            ..EventDownlink::default()
        };
        let table =
            DownlinkRouteTable::compile(true, &[(DownlinkKind::WritePoint, &route)], &budget)?
                .ok_or("missing mapping table")?;
        let topic = table.topic("filtered").ok_or("missing route")?;
        let meta = DownlinkMessageMeta {
            key: None,
            has_property: |_: &str, _: &str| {
                thread::sleep(Duration::from_millis(2));
                false
            },
        };
        assert!(matches!(
            topic.decode(&meta, b"{}", &MappingControl::default()),
            Err(DecodeError::Mapping(MappingError::DeadlineElapsed))
        ));
        Ok(())
    }

    #[test]
    fn no_lossy_control_policy_enters_a_frozen_subscription() -> TestResult {
        let original = ByteBudget::try_new(128 * 1024)?;
        for kind in [DownlinkKind::WritePoint, DownlinkKind::CommandReceived] {
            for ack in [AckPolicy::Always, AckPolicy::Never, AckPolicy::OnSuccess] {
                for failure in [FailurePolicy::Drop, FailurePolicy::Error] {
                    let route = EventDownlink {
                        enabled: true,
                        ack_policy: ack,
                        failure_policy: failure,
                        ..Default::default()
                    };
                    let accepted = DownlinkRouteTable::compile(true, &[(kind, &route)], &original);
                    assert_eq!(
                        accepted.is_ok(),
                        ack == AckPolicy::OnSuccess && failure == FailurePolicy::Error
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn downlink_capacity_denial_recovers() -> TestResult {
        let original = ByteBudget::try_new(64 * 1024)?;
        let baseline = original.used_bytes();
        let filling = original
            .reserve(original.limit() - baseline)
            .ok_or("fixture budget must admit its remaining capacity")?;
        let config = EventDownlink {
            enabled: true,
            topic: "owned".into(),
            ..EventDownlink::default()
        };
        let routes = [(DownlinkKind::WritePoint, &config)];
        assert!(matches!(
            DownlinkRouteTable::compile(true, &routes, &original),
            Err(NorthwardError::MemoryAdmission {
                kind: StdErrorKind::OutOfMemory
            })
        ));
        assert_eq!(original.used_bytes(), original.limit());

        drop(filling);
        let prepared = DownlinkRouteTable::compile(true, &routes, &original)?
            .ok_or("the same route must be admitted once capacity is available")?;
        assert_eq!(prepared.topics(), ["owned"]);
        assert!(original.used_bytes() > baseline);
        drop(prepared);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    #[test]
    fn bad_mapping_refuses_activation_and_releases_reserved_storage() -> TestResult {
        let original = ByteBudget::try_new(64 * 1024)?;
        let baseline = original.used_bytes();
        let config = EventDownlink {
            enabled: true,
            topic: "owned".into(),
            payload: DownlinkPayloadConfig::MappedJson {
                expr_dialect: ExprDialect::JqV1,
                config: [("requestId".into(), ".foo[".into())].into(),
                limits: MappingLimits::default(),
                filter: MappedDownlinkFilterConfig::None,
            },
            ..EventDownlink::default()
        };
        assert!(matches!(
            DownlinkRouteTable::compile(true, &[(DownlinkKind::WritePoint, &config)], &original),
            Err(NorthwardError::ConfigurationError { .. })
        ));
        assert_eq!(original.used_bytes(), baseline);
        assert!(DownlinkRouteTable::compile(
            false,
            &[(DownlinkKind::WritePoint, &config)],
            &original
        )?
        .is_none());
        Ok(())
    }

    #[test]
    fn prepared_routes_keep_individual_limits_and_original_cancellation() -> TestResult {
        let original = ByteBudget::try_new(64 * 1024)?;
        let baseline = original.used_bytes();
        let preferred = EventDownlink {
            enabled: true,
            topic: "owned".into(),
            payload: DownlinkPayloadConfig::MappedJson {
                expr_dialect: ExprDialect::JqV1,
                config: [("unused".into(), ".x".into())].into(),
                limits: MappingLimits {
                    max_value_bytes: 1,
                    ..MappingLimits::default()
                },
                filter: MappedDownlinkFilterConfig::Key {
                    equals: "preferred".into(),
                },
            },
            ..EventDownlink::default()
        };
        let accepted = EventDownlink {
            payload: DownlinkPayloadConfig::MappedJson {
                expr_dialect: ExprDialect::JqV1,
                config: [
                    "requestId",
                    "idempotencyKey",
                    "pointId",
                    "value",
                    "valueType",
                    "timestamp",
                ]
                .into_iter()
                .map(|key| (key.into(), format!(".{key}")))
                .collect(),
                limits: MappingLimits::default(),
                filter: MappedDownlinkFilterConfig::None,
            },
            ..preferred.clone()
        };
        let table = DownlinkRouteTable::compile(
            true,
            &[
                (DownlinkKind::WritePoint, &accepted),
                (DownlinkKind::CommandReceived, &preferred),
            ],
            &original,
        )?
        .ok_or("missing compiled topic")?;
        assert!(original.used_bytes() > baseline);
        assert_eq!(table.topics(), ["owned"]);
        let route = table.topic("owned").ok_or("missing topic route")?;
        let meta = DownlinkMessageMeta {
            key: Some("preferred"),
            has_property: |_: &str, _: &str| false,
        };
        let wire = serde_json::to_vec(&json!({
            "requestId": "call-1", "idempotencyKey": "intent-1",
            "pointId": 7, "value": "18446744073709551615",
            "valueType": DataType::UInt64,
            "timestamp": "2026-01-02T03:04:05Z"
        }))?;
        let token = CancellationToken::new();
        let control = MappingControl::for_attempt(Cancellation::from(&token));
        let mut narrow = accepted.clone();
        if let DownlinkPayloadConfig::MappedJson { limits, .. } = &mut narrow.payload {
            limits.max_value_bytes = wire.len();
        }
        let constrained =
            DownlinkRouteTable::compile(true, &[(DownlinkKind::WritePoint, &narrow)], &original)?
                .ok_or("missing constrained route")?;
        let sole = constrained.topic("owned").ok_or("missing sole route")?;
        let mut larger = wire.clone();
        larger.push(b' ');
        let rejection = sole
            .decode(&meta, &larger, &control)
            .err()
            .ok_or("one-byte oversize bypassed fixed mapping limit")?;
        assert!(rejection.permanent());
        assert!(
            matches!(sole.decode(&meta,&wire,&control),Ok(Some(NorthwardEvent::WritePoint(point))) if point.point_id==7)
        );
        for temporary in [
            MappingError::Allocation,
            MappingError::Cancelled,
            MappingError::DeadlineElapsed,
        ] {
            assert!(!DecodeError::Mapping(temporary).permanent());
        }
        drop(constrained);
        for _ in 0..3 {
            assert!(
                matches!(route.decode(&meta, &wire, &control), Ok(Some(NorthwardEvent::WritePoint(point))) if point.point_id == 7)
            );
        }
        token.cancel();
        assert!(matches!(
            route.decode(&meta, &wire, &control),
            Err(DecodeError::Mapping(MappingError::Cancelled))
        ));
        drop(table);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }
}
