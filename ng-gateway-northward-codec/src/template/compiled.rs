//! Activation-time compiled stream routing templates with constant folding.
//!
//! Parses and validates the stable identity-only routing grammar **once** at activation/config
//! time, folds app-invariant variables (`app_id`, `app_name`, `plugin_type`, `event_kind`) into
//! merged literals, and renders per-device dynamic segments in a single exact-sized pass with
//! zero template string rescanning or global caches.

use super::RoutingError;
use crate::payload::{RenderContext, UplinkEventKind};
use std::{
    borrow::Cow,
    fmt::{self, Result as FmtResult, Write as FmtWrite},
};

/// Stable identity variables permitted by the stream routing grammar.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RoutingVar {
    /// Application database identifier (`{{app_id}}`).
    AppId,
    /// Application display name (`{{app_name}}`).
    AppName,
    /// Plugin type identifier (`{{plugin_type}}`).
    PluginType,
    /// Uplink event kind string (`{{event_kind}}`).
    EventKind,
    /// Device database identifier (`{{device_id}}`).
    DeviceId,
    /// Device name (`{{device_name}}`).
    DeviceName,
    /// Device type (`{{device_type}}`).
    DeviceType,
    /// Owning channel name (`{{channel_name}}`).
    ChannelName,
}

impl RoutingVar {
    fn parse(token: &str) -> Option<Self> {
        match token.trim() {
            "app_id" => Some(Self::AppId),
            "app_name" => Some(Self::AppName),
            "plugin_type" => Some(Self::PluginType),
            "event_kind" => Some(Self::EventKind),
            "device_id" => Some(Self::DeviceId),
            "device_name" => Some(Self::DeviceName),
            "device_type" => Some(Self::DeviceType),
            "channel_name" => Some(Self::ChannelName),
            _ => None,
        }
    }
}

/// One pre-parsed segment of a compiled stream routing template.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TemplateSegment {
    /// Static literal UTF-8 text (possibly merged from adjacent folded constants).
    Literal(Box<str>),
    /// Dynamic identity variable substituted per delivery.
    Var(RoutingVar),
}

/// Immutable, activation-compiled stream routing template.
///
/// When all variables have been constant-folded away (`is_static() == true`), rendering returns
/// a borrowed `&str` directly with **zero heap allocation**.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledRoutingTemplate {
    segments: Box<[TemplateSegment]>,
}

const INVALID_TEMPLATE_MSG: &str = "Stream topic/key must be nonempty and use only stable identity substitutions: app_id, app_name, plugin_type, event_kind, device_id, device_name, device_type, channel_name";

impl CompiledRoutingTemplate {
    /// Validate and compile a stream routing template string once.
    pub fn compile(template: &str, event: UplinkEventKind) -> Result<Self, RoutingError> {
        if template.trim().is_empty() {
            return Err(RoutingError::InvalidTemplate(
                INVALID_TEMPLATE_MSG.to_string(),
            ));
        }
        let mut segments: Vec<TemplateSegment> = Vec::new();
        let mut remaining = template;
        while let Some(start) = remaining.find("{{") {
            let literal = &remaining[..start];
            if literal.contains(['{', '}']) {
                return Err(RoutingError::InvalidTemplate(
                    INVALID_TEMPLATE_MSG.to_string(),
                ));
            }
            if !literal.is_empty() {
                push_literal(&mut segments, literal);
            }
            let Some((field, tail)) = remaining[start + 2..].split_once("}}") else {
                return Err(RoutingError::InvalidTemplate(
                    INVALID_TEMPLATE_MSG.to_string(),
                ));
            };
            let var = RoutingVar::parse(field)
                .ok_or_else(|| RoutingError::InvalidTemplate(INVALID_TEMPLATE_MSG.to_string()))?;
            if var == RoutingVar::ChannelName
                && matches!(
                    event,
                    UplinkEventKind::DeviceConnected | UplinkEventKind::DeviceDisconnected
                )
            {
                return Err(RoutingError::InvalidTemplate(
                    "channel_name is unavailable on device lifecycle events".into(),
                ));
            }
            segments.push(TemplateSegment::Var(var));
            remaining = tail;
        }
        if remaining.contains(['{', '}']) {
            return Err(RoutingError::InvalidTemplate(
                INVALID_TEMPLATE_MSG.to_string(),
            ));
        }
        if !remaining.is_empty() {
            push_literal(&mut segments, remaining);
        }
        Ok(Self {
            segments: segments.into_boxed_slice(),
        })
    }

    /// Fold app-invariant and event-kind constants at activation time, merging adjacent literals.
    pub fn fold_app_constants(
        &self,
        app_id: i32,
        app_name: &str,
        plugin_type: &str,
        event_kind: UplinkEventKind,
    ) -> Result<Self, RoutingError> {
        let mut folded: Vec<TemplateSegment> = Vec::with_capacity(self.segments.len());
        let app_id_text = app_id.to_string();
        for segment in self.segments.iter() {
            match segment {
                TemplateSegment::Literal(lit) => push_literal(&mut folded, lit),
                TemplateSegment::Var(RoutingVar::AppId) => push_literal(&mut folded, &app_id_text),
                TemplateSegment::Var(RoutingVar::AppName) => {
                    push_literal(&mut folded, required("app_name", Some(app_name))?)
                }
                TemplateSegment::Var(RoutingVar::PluginType) => {
                    push_literal(&mut folded, required("plugin_type", Some(plugin_type))?)
                }
                TemplateSegment::Var(RoutingVar::EventKind) => {
                    push_literal(&mut folded, event_kind.as_str())
                }
                TemplateSegment::Var(dynamic) => folded.push(TemplateSegment::Var(*dynamic)),
            }
        }
        Ok(Self {
            segments: folded.into_boxed_slice(),
        })
    }

    /// Returns `true` when no per-device dynamic variables remain (zero-allocation render path).
    pub fn is_static(&self) -> bool {
        matches!(self.segments.as_ref(), [] | [TemplateSegment::Literal(_)])
    }

    /// Approximate heap footprint of this compiled template for admission accounting.
    pub fn retained_bytes(&self) -> usize {
        self.segments
            .len()
            .saturating_mul(size_of::<TemplateSegment>())
            .saturating_add(
                self.segments
                    .iter()
                    .map(|seg| match seg {
                        TemplateSegment::Literal(lit) => lit.len(),
                        TemplateSegment::Var(_) => 0,
                    })
                    .sum::<usize>(),
            )
    }

    /// Render this compiled template against `ctx` under a hard UTF-8 byte `limit`.
    ///
    /// Static templates borrow their pre-folded literal directly with **zero heap allocation**.
    pub fn render_bounded<'a>(
        &'a self,
        ctx: &RenderContext<'_>,
        limit: usize,
    ) -> Result<Cow<'a, str>, RoutingError> {
        if let [TemplateSegment::Literal(lit)] = self.segments.as_ref() {
            if lit.len() > limit {
                return Err(RoutingError::Limit { limit });
            }
            return Ok(Cow::Borrowed(lit.as_ref()));
        }
        if self.segments.is_empty() {
            return Err(RoutingError::Empty("route"));
        }

        // Pass 1: measure exact UTF-8 byte length with zero heap allocation.
        let mut total = 0usize;
        for segment in self.segments.iter() {
            let piece_len = match segment {
                TemplateSegment::Literal(lit) => lit.len(),
                TemplateSegment::Var(RoutingVar::AppId) => decimal_i32_len(ctx.app_id),
                TemplateSegment::Var(RoutingVar::DeviceId) => decimal_i32_len(ctx.device_id),
                TemplateSegment::Var(RoutingVar::AppName) => ctx.app_name.len(),
                TemplateSegment::Var(RoutingVar::PluginType) => ctx.plugin_type.len(),
                TemplateSegment::Var(RoutingVar::EventKind) => ctx.event_kind.as_str().len(),
                TemplateSegment::Var(RoutingVar::DeviceName) => {
                    required("device_name", Some(ctx.device_name))?.len()
                }
                TemplateSegment::Var(RoutingVar::DeviceType) => {
                    required("device_type", ctx.device_type)?.len()
                }
                TemplateSegment::Var(RoutingVar::ChannelName) => {
                    required("channel_name", ctx.channel_name)?.len()
                }
            };
            total = total
                .checked_add(piece_len)
                .filter(|len| *len <= limit)
                .ok_or(RoutingError::Limit { limit })?;
        }

        // Pass 2: exact fallible single allocation, non-growing write.
        let mut out = String::new();
        out.try_reserve_exact(total)
            .map_err(|_| RoutingError::Allocation)?;
        let mut bounded = ExactString {
            value: out,
            limit: total,
        };
        for segment in self.segments.iter() {
            let res = match segment {
                TemplateSegment::Literal(lit) => bounded.write_str(lit),
                TemplateSegment::Var(RoutingVar::AppId) => write!(bounded, "{}", ctx.app_id),
                TemplateSegment::Var(RoutingVar::DeviceId) => write!(bounded, "{}", ctx.device_id),
                TemplateSegment::Var(RoutingVar::AppName) => bounded.write_str(&ctx.app_name),
                TemplateSegment::Var(RoutingVar::PluginType) => bounded.write_str(&ctx.plugin_type),
                TemplateSegment::Var(RoutingVar::EventKind) => {
                    bounded.write_str(ctx.event_kind.as_str())
                }
                TemplateSegment::Var(RoutingVar::DeviceName) => bounded.write_str(ctx.device_name),
                TemplateSegment::Var(RoutingVar::DeviceType) => bounded.write_str(
                    ctx.device_type
                        .ok_or(RoutingError::Missing("device_type"))?,
                ),
                TemplateSegment::Var(RoutingVar::ChannelName) => bounded.write_str(
                    ctx.channel_name
                        .ok_or(RoutingError::Missing("channel_name"))?,
                ),
            };
            res.map_err(|_| RoutingError::Limit { limit })?;
        }
        Ok(Cow::Owned(bounded.value))
    }
}

fn required<'a>(name: &'static str, value: Option<&'a str>) -> Result<&'a str, RoutingError> {
    let text = value.ok_or(RoutingError::Missing(name))?;
    if text.trim().is_empty() {
        return Err(RoutingError::Empty(name));
    }
    Ok(text)
}

fn push_literal(segments: &mut Vec<TemplateSegment>, text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some(TemplateSegment::Literal(existing)) = segments.last_mut() {
        let mut merged = String::with_capacity(existing.len() + text.len());
        merged.push_str(existing);
        merged.push_str(text);
        *existing = merged.into_boxed_str();
    } else {
        segments.push(TemplateSegment::Literal(text.to_owned().into_boxed_str()));
    }
}

fn decimal_i32_len(value: i32) -> usize {
    let digits = if value == 0 {
        1
    } else {
        value.unsigned_abs().ilog10() as usize + 1
    };
    digits + usize::from(value < 0)
}

struct ExactString {
    value: String,
    limit: usize,
}

impl FmtWrite for ExactString {
    fn write_str(&mut self, value: &str) -> FmtResult {
        if self
            .value
            .len()
            .checked_add(value.len())
            .is_none_or(|len| len > self.limit)
        {
            return Err(fmt::Error);
        }
        self.value.push_str(value);
        Ok(())
    }
}
