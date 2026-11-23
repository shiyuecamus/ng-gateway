//! Bounded rendering of the existing stable stream-routing grammar.
use super::payload::RenderContext;
use crate::error::NorthwardError;
use std::fmt::{self, Write};
use thiserror::Error;

/// Stream routing accepts literals and stable identity substitutions only.
/// Time-dependent helpers/fields would move successive states to different logs.
pub fn validate_stream_routing_template(template: &str) -> Result<(), String> {
    let invalid = || {
        "Stream topic/key must be nonempty and use only stable identity substitutions: app_id, app_name, plugin_type, event_kind, device_id, device_name, device_type, channel_name".to_string()
    };
    if template.trim().is_empty() {
        return Err(invalid());
    }
    let mut remaining = template;
    while let Some(start) = remaining.find("{{") {
        if remaining[..start].contains(['{', '}']) {
            return Err(invalid());
        }
        let Some((field, tail)) = remaining[start + 2..].split_once("}}") else {
            return Err(invalid());
        };
        if !matches!(
            field.trim(),
            "app_id"
                | "app_name"
                | "plugin_type"
                | "event_kind"
                | "device_id"
                | "device_name"
                | "device_type"
                | "channel_name"
        ) {
            return Err(invalid());
        }
        remaining = tail;
    }
    if remaining.contains(['{', '}']) {
        return Err(invalid());
    }
    Ok(())
}

/// Failure before or during exact bounded routing output allocation.
#[derive(Debug, Error)]
pub enum RoutingError {
    /// Configuration does not use the stable identity-only grammar.
    #[error("{0}")]
    InvalidTemplate(String),
    /// UTF-8 output exceeds the caller's message or protocol ceiling.
    #[error("rendered stream route exceeds {limit} bytes")]
    Limit { limit: usize },
    /// The controlled String backing could not be allocated.
    #[error("stream routing allocation failed")]
    Allocation,
}

impl From<RoutingError> for NorthwardError {
    /// Preserve configuration, hard-bound and allocation-refusal classifications.
    fn from(error: RoutingError) -> Self {
        match error {
            RoutingError::InvalidTemplate(message) => Self::ConfigurationError { message },
            RoutingError::Allocation => Self::MemoryAdmission {
                kind: std::io::ErrorKind::OutOfMemory,
            },
            error => Self::SerializationError {
                reason: error.to_string(),
            },
        }
    }
}

/// Borrowed immutable formatter; rendering never creates a JSON context or cache entry.
struct StreamRouting<'a, 'data> {
    /// Already validated literal and identity substitutions.
    template: &'a str,
    /// Original context views; no sample data is cloned into a template engine.
    context: &'a RenderContext<'data>,
}

impl fmt::Display for StreamRouting<'_, '_> {
    /// Render the exact non-escaping, non-strict identity substitution contract.
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut remaining = self.template;
        while let Some((literal, rest)) = remaining.split_once("{{") {
            out.write_str(literal)?;
            let (field, tail) = rest.split_once("}}").ok_or(fmt::Error)?;
            match field.trim() {
                "app_id" => write!(out, "{}", self.context.app_id)?,
                "device_id" => write!(out, "{}", self.context.device_id)?,
                "app_name" => out.write_str(&self.context.app_name)?,
                "plugin_type" => out.write_str(&self.context.plugin_type)?,
                "event_kind" => out.write_str(self.context.event_kind.as_str())?,
                "device_name" => out.write_str(self.context.device_name)?,
                "device_type" => out.write_str(self.context.device_type.unwrap_or_default())?,
                "channel_name" => {
                    out.write_str(self.context.channel_name.as_deref().unwrap_or_default())?
                }
                _ => return Err(fmt::Error),
            }
            remaining = tail;
        }
        out.write_str(remaining)
    }
}

/// Count bytes before allocation; UTF-8 characters are not mistaken for wire bytes.
struct Length {
    used: usize,
    limit: usize,
}
impl fmt::Write for Length {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        self.used = self
            .used
            .checked_add(value.len())
            .filter(|size| *size <= self.limit)
            .ok_or(fmt::Error)?;
        Ok(())
    }
}

/// A second pass cannot grow the exact backing admitted by the first pass.
struct ExactText {
    value: String,
    limit: usize,
}
impl fmt::Write for ExactText {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        if self
            .value
            .len()
            .checked_add(value.len())
            .is_none_or(|length| length > self.limit)
        {
            return Err(fmt::Error);
        }
        self.value.push_str(value);
        Ok(())
    }
}

impl RenderContext<'_> {
    /// Measure stable routing before fallible allocation, then write without growing it.
    /// Original-domain native lifetime admission is independent from this hard byte ceiling.
    pub fn render_stream_routing(
        &self,
        template: &str,
        limit: usize,
    ) -> Result<String, RoutingError> {
        validate_stream_routing_template(template).map_err(RoutingError::InvalidTemplate)?;
        let route = StreamRouting {
            template,
            context: self,
        };
        let mut length = Length { used: 0, limit };
        write!(length, "{route}").map_err(|_| RoutingError::Limit { limit })?;
        let mut value = String::new();
        value
            .try_reserve_exact(length.used)
            .map_err(|_| RoutingError::Allocation)?;
        let mut text = ExactText {
            value,
            limit: length.used,
        };
        write!(text, "{route}").map_err(|_| RoutingError::Limit { limit })?;
        Ok(text.value)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/northward/template/mod.rs"]
mod tests;
