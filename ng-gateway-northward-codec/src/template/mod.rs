//! Bounded rendering and activation-time compilation of the stable stream-routing grammar.

pub mod compiled;

use super::payload::RenderContext;
use compiled::CompiledRoutingTemplate;
use ng_gateway_sdk::error::NorthwardError;
use thiserror::Error;

/// Failure before or during exact bounded routing output allocation.
#[derive(Debug, Error)]
pub enum RoutingError {
    /// Configuration does not use the stable identity-only grammar.
    #[error("{0}")]
    InvalidTemplate(String),
    /// Required fields are never replaced by an empty template expansion.
    #[error("routing field {0} is missing from its frozen source")]
    Missing(&'static str),
    /// An explicitly empty identity cannot form a stream destination.
    #[error("routing field {0} is empty")]
    Empty(&'static str),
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
            error @ (RoutingError::Missing(_) | RoutingError::Empty(_)) => {
                Self::InvalidMessageFormat {
                    reason: error.to_string(),
                }
            }
            RoutingError::Allocation => Self::out_of_memory(),
            error => Self::SerializationError {
                reason: error.to_string(),
            },
        }
    }
}

impl RenderContext<'_> {
    /// Compile and render a one-off routing template under `limit` (tests/config tools).
    /// Hot-path plugins MUST pre-compile [`CompiledRoutingTemplate`] once at activation time.
    pub fn render_stream_routing(
        &self,
        template: &str,
        limit: usize,
    ) -> Result<String, RoutingError> {
        let compiled = CompiledRoutingTemplate::compile(template, self.event_kind)?;
        compiled
            .render_bounded(self, limit)
            .map(|cow| cow.into_owned())
    }
}

#[cfg(test)]
#[path = "../../tests/unit/template.rs"]
mod tests;
