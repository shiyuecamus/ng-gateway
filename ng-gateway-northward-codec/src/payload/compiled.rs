//! Activation-time pre-compiled uplink payload and routing plans.
//!
//! Compiles routing templates (with app-invariant constant folding) and JMESPath `MappedJson`
//! specs **once** when a plugin activates, charging retained plan memory against the plugin's
//! original [`ByteBudget`]. Hot-path deliveries execute zero template parsing and zero JMESPath
//! expression compilation.

#[cfg(ng_measurement)]
use super::mapping_observer::MappingObservation;
use super::{
    encode_mapped_output, ControlledWriter, RenderContext, UplinkEventKind, UplinkPayloadConfig,
};
use crate::{
    codec::{encode_uplink, EncodeError, NorthwardUplinkFormat},
    mapping::{control::MappingControl, CompiledMappedJson, MappingError},
    template::{compiled::CompiledRoutingTemplate, RoutingError},
};
use ng_gateway_sdk::{
    admission::{ByteBudget, ByteLease},
    delivery::output::Format,
    delivery_view::DeliveryView,
    error::{NorthwardError, NorthwardResult},
    northward::runtime_api::NorthwardRuntimeApi,
};
use std::{borrow::Cow, io::Write, sync::Arc};

/// Pre-compiled uplink payload encoder for one event class.
#[derive(Debug, Clone)]
pub enum CompiledUplinkPayload {
    /// Stable wire envelope JSON.
    EnvelopeJson,
    /// Key-value map with complete canonical point samples.
    Kv {
        /// Whether to enrich each sample with configured `data_type`.
        include_meta: bool,
    },
    /// Timeseries row array with complete canonical point samples.
    TimeseriesRows {
        /// Whether to enrich each row with configured `data_type`.
        include_meta: bool,
    },
    /// Activation-compiled JMESPath mapping with static AST dependency summary.
    MappedJson {
        /// Immutable pre-compiled mapping reused across all deliveries in this generation.
        compiled: Arc<CompiledMappedJson>,
    },
}

impl CompiledUplinkPayload {
    /// Compile one [`UplinkPayloadConfig`] once at activation time.
    pub fn compile(
        config: &UplinkPayloadConfig,
        control: &MappingControl,
    ) -> Result<Self, MappingError> {
        match config {
            UplinkPayloadConfig::EnvelopeJson => Ok(Self::EnvelopeJson),
            UplinkPayloadConfig::Kv { include_meta } => Ok(Self::Kv {
                include_meta: *include_meta,
            }),
            UplinkPayloadConfig::TimeseriesRows { include_meta } => Ok(Self::TimeseriesRows {
                include_meta: *include_meta,
            }),
            UplinkPayloadConfig::MappedJson { config, limits } => {
                let compile = || {
                    limits.validate_config(config)?;
                    CompiledMappedJson::compile_config(config, limits, control)
                };
                #[cfg(ng_measurement)]
                let compiled = {
                    let (mut compiled, trace) = MappingObservation::compile(compile)?;
                    compiled.activation_trace = trace;
                    compiled
                };
                #[cfg(not(ng_measurement))]
                let compiled = compile()?;
                Ok(Self::MappedJson {
                    compiled: Arc::new(compiled),
                })
            }
        }
    }

    /// Report the actual encoding contract for a registered private delivery observer.
    pub fn format(&self) -> Format {
        match self {
            Self::EnvelopeJson => Format::Envelope,
            Self::Kv { .. } => Format::KeyValue,
            Self::TimeseriesRows { .. } => Format::Rows,
            Self::MappedJson { .. } => Format::Mapped,
        }
    }

    /// Returns `true` when this payload mode executes a compiled JMESPath mapping.
    pub fn is_mapped(&self) -> bool {
        matches!(self, Self::MappedJson { .. })
    }

    /// Encode a borrowed [`DeliveryView`] using this pre-compiled payload plan (0 compilations).
    pub fn encode(
        &self,
        ctx: &RenderContext<'_>,
        view: DeliveryView<'_>,
        runtime: &dyn NorthwardRuntimeApi,
        output: &mut impl Write,
    ) -> Result<(), EncodeError> {
        ctx.control.check()?;
        let mut controlled = ControlledWriter {
            output,
            control: &ctx.control,
        };
        let output = &mut controlled;
        match self {
            Self::EnvelopeJson => encode_uplink(
                NorthwardUplinkFormat::EnvelopeJson,
                ctx.plugin_type.as_ref(),
                ctx.app_id,
                ctx.app_name.as_ref(),
                view,
                runtime,
                output,
            ),
            Self::Kv { include_meta } => encode_uplink(
                NorthwardUplinkFormat::Kv {
                    include_meta: *include_meta,
                },
                ctx.plugin_type.as_ref(),
                ctx.app_id,
                ctx.app_name.as_ref(),
                view,
                runtime,
                output,
            ),
            Self::TimeseriesRows { include_meta } => encode_uplink(
                NorthwardUplinkFormat::TimeseriesRows {
                    include_meta: *include_meta,
                },
                ctx.plugin_type.as_ref(),
                ctx.app_id,
                ctx.app_name.as_ref(),
                view,
                runtime,
                output,
            ),
            Self::MappedJson { compiled } => {
                #[cfg(ng_measurement)]
                let observation =
                    MappingObservation::begin(|| (ctx.app_id, view, compiled.activation_trace));
                let mapped = compiled
                    .apply_delivery_view(
                        ctx.plugin_type.as_ref(),
                        ctx.app_id,
                        ctx.app_name.as_ref(),
                        view,
                        &ctx.control,
                    )
                    .map_err(EncodeError::Mapping);
                #[cfg(ng_measurement)]
                if let Some(observer) = observation {
                    return observer.encode(output, |writer| {
                        mapped.and_then(|value| encode_mapped_output(value, view, writer))
                    });
                }
                mapped.and_then(|value| encode_mapped_output(value, view, output))
            }
        }
    }
}

/// Specification for compiling one uplink event route (topic, key, payload).
pub struct UplinkRouteSpec<'a> {
    /// Whether this event kind is enabled.
    pub enabled: bool,
    /// Stable event kind.
    pub event_kind: UplinkEventKind,
    /// Raw topic template string.
    pub topic: &'a str,
    /// Raw key template string.
    pub key: &'a str,
    /// Uplink payload encoding configuration.
    pub payload: &'a UplinkPayloadConfig,
}

/// Activation-compiled uplink route for a single event kind (constant-folded templates + compiled payload).
#[derive(Debug)]
pub struct CompiledUplinkRoute {
    /// Whether this route is enabled.
    pub enabled: bool,
    /// Event kind served by this route.
    pub event_kind: UplinkEventKind,
    /// Constant-folded compiled topic template.
    pub topic: CompiledRoutingTemplate,
    /// Constant-folded compiled key template.
    pub key: CompiledRoutingTemplate,
    /// Pre-compiled payload plan.
    pub payload: CompiledUplinkPayload,
    /// Exact number of JMESPath compilations executed for this route (`1` for mapped, `0` otherwise).
    compile_count: u64,
    /// Retained memory lease covering compiled templates and JMESPath rules.
    _lease: Option<ByteLease>,
}

impl CompiledUplinkRoute {
    /// Compile one uplink route once at activation time under `budget`.
    pub fn compile(
        app_id: i32,
        app_name: &str,
        plugin_type: &str,
        spec: UplinkRouteSpec<'_>,
        budget: &ByteBudget,
    ) -> NorthwardResult<Self> {
        let topic = CompiledRoutingTemplate::compile(spec.topic, spec.event_kind)
            .map_err(NorthwardError::from)?
            .fold_app_constants(app_id, app_name, plugin_type, spec.event_kind)?;
        let key = CompiledRoutingTemplate::compile(spec.key, spec.event_kind)
            .map_err(NorthwardError::from)?
            .fold_app_constants(app_id, app_name, plugin_type, spec.event_kind)?;

        let estimated_bytes = topic
            .retained_bytes()
            .saturating_add(key.retained_bytes())
            .saturating_add(match spec.payload {
                UplinkPayloadConfig::MappedJson { config, .. } => {
                    CompiledMappedJson::configuration_bytes(config)
                        .ok_or_else(NorthwardError::out_of_memory)?
                }
                _ => 0,
            });
        let lease = if estimated_bytes > 0 {
            Some(
                budget
                    .reserve(estimated_bytes)
                    .ok_or_else(NorthwardError::out_of_memory)?,
            )
        } else {
            None
        };

        let payload = if spec.enabled {
            CompiledUplinkPayload::compile(spec.payload, &MappingControl::default())
                .map_err(NorthwardError::from)?
        } else {
            // Disabled routes still validate static syntax if MappedJson, without retaining heavy plans.
            if let UplinkPayloadConfig::MappedJson { config, limits } = spec.payload {
                limits
                    .validate_config(config)
                    .map_err(NorthwardError::from)?;
            }
            CompiledUplinkPayload::EnvelopeJson
        };
        let compile_count = u64::from(spec.enabled && payload.is_mapped());
        Ok(Self {
            enabled: spec.enabled,
            event_kind: spec.event_kind,
            topic,
            key,
            payload,
            compile_count,
            _lease: lease,
        })
    }

    /// Exact compile count recorded during activation for this route.
    pub const fn compile_count(&self) -> u64 {
        self.compile_count
    }

    /// Render the pre-compiled topic template under `limit`.
    pub fn render_topic<'a>(
        &'a self,
        ctx: &RenderContext<'_>,
        limit: usize,
    ) -> Result<Cow<'a, str>, RoutingError> {
        self.topic.render_bounded(ctx, limit)
    }

    /// Render the pre-compiled key template under `limit`.
    pub fn render_key<'a>(
        &'a self,
        ctx: &RenderContext<'_>,
        limit: usize,
    ) -> Result<Cow<'a, str>, RoutingError> {
        self.key.render_bounded(ctx, limit)
    }
}

/// Complete set of raw uplink route specifications for one stream plugin.
pub struct UplinkRoutesSpec<'a> {
    /// Master uplink enable switch.
    pub enabled: bool,
    /// `DeviceConnected` route specification.
    pub device_connected: UplinkRouteSpec<'a>,
    /// `DeviceDisconnected` route specification.
    pub device_disconnected: UplinkRouteSpec<'a>,
    /// `Telemetry` route specification.
    pub telemetry: UplinkRouteSpec<'a>,
    /// `Attributes` route specification.
    pub attributes: UplinkRouteSpec<'a>,
}

/// Complete activation-compiled uplink plan for all four event classes of a stream plugin.
#[derive(Debug)]
pub struct CompiledUplinkPlan {
    /// Master uplink enable switch.
    pub enabled: bool,
    /// Pre-compiled route for `DeviceConnected`.
    pub device_connected: CompiledUplinkRoute,
    /// Pre-compiled route for `DeviceDisconnected`.
    pub device_disconnected: CompiledUplinkRoute,
    /// Pre-compiled route for `Telemetry`.
    pub telemetry: CompiledUplinkRoute,
    /// Pre-compiled route for `Attributes`.
    pub attributes: CompiledUplinkRoute,
}

impl CompiledUplinkPlan {
    /// Compile all four uplink routes once during plugin activation (`Connector::from_init`).
    pub fn compile(
        app_id: i32,
        app_name: &str,
        plugin_type: &str,
        routes: UplinkRoutesSpec<'_>,
        budget: &ByteBudget,
    ) -> NorthwardResult<Arc<Self>> {
        let enabled = routes.enabled;
        let compile_route = |mut spec: UplinkRouteSpec<'_>| {
            if !enabled {
                spec.enabled = false;
            }
            CompiledUplinkRoute::compile(app_id, app_name, plugin_type, spec, budget)
        };
        Ok(Arc::new(Self {
            enabled,
            device_connected: compile_route(routes.device_connected)?,
            device_disconnected: compile_route(routes.device_disconnected)?,
            telemetry: compile_route(routes.telemetry)?,
            attributes: compile_route(routes.attributes)?,
        }))
    }

    /// Select the active pre-compiled route for `view`, or `None` if disabled / not applicable.
    pub fn select(&self, view: DeliveryView<'_>) -> Option<&CompiledUplinkRoute> {
        if !self.enabled {
            return None;
        }
        let route = match view {
            DeliveryView::DeviceConnected(_) => &self.device_connected,
            DeliveryView::DeviceDisconnected(_) => &self.device_disconnected,
            DeliveryView::Telemetry(_) => &self.telemetry,
            DeliveryView::Attributes(_) => &self.attributes,
            DeliveryView::Alarm(_)
            | DeliveryView::RpcResponse(_)
            | DeliveryView::WritePointResponse(_) => return None,
        };
        route.enabled.then_some(route)
    }

    /// Total activation-time JMESPath compilation count across all four event kinds.
    pub const fn total_compile_count(&self) -> u64 {
        self.device_connected.compile_count()
            + self.device_disconnected.compile_count()
            + self.telemetry.compile_count()
            + self.attributes.compile_count()
    }
}
