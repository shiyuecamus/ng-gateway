//! Architecture checks for the Gateway workspace.

use serde::{Deserialize, Serialize};
use std::fmt::{Display, Formatter, Result as FmtResult};

/// Only a current native witness can move an authored site out of active diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Severity {
    Hard,
    Review,
    Verified,
}

impl Display for Severity {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.write_str(match self {
            Self::Hard => "hard",
            Self::Review => "review",
            Self::Verified => "verified",
        })
    }
}

/// Semantic diagnosis of process-global application access.
mod ambient_policy;

/// Structural Rust rules and diagnostics anchored to authored source.
pub(crate) mod authored;

/// Runtime enforcement for actual first-party compiler invocations under Cargo.
pub(crate) mod compiler_audit;

/// Current rule obligations from the normal Contracts command.
mod contract_policy;

/// Runtime dependency paths selected by Cargo.
mod dependency_graph;

/// Compiled error conversions that discard the source.
mod error_policy;

/// Canonical fallible method identities and their pending behavior reviews.
mod fallible_policy;

/// Independent inputs and their separation from compiled workspace source.
pub(crate) mod fixture_inputs;

/// Compiled ownership facts used by the forwarding review.
mod function_policy;

/// Production glob diagnostics from compiled Cargo module contexts.
mod glob_policy;

/// Rust compiler lint controls declared in project Cargo settings.
mod lint_inputs;

/// Direct Cargo dependencies named by compiled macro outputs.
mod macro_policy;

/// Authored module layout resolved from Cargo target roots.
mod module_layout;

/// Storage ownership validation over compiled public type data.
mod public_surface_policy;

/// Ownership contracts for compiled runtime resource construction.
pub(crate) mod resource_policy;

/// Authored Rust use sites and macro branches in actual Cargo contexts.
mod use_site_policy;

/// Source identity of compiled semantic evidence.
pub(crate) mod semantic_capture;
pub(crate) mod semantic_fixtures;
mod semantic_layout;
mod semantic_queries;
mod semantic_receipt;

/// Source responsibilities checked against authored syntax and both compilation contexts.
pub(crate) mod source_bindings;

/// Internal Serde round trips with compiled data-flow evidence.
mod serde_flow_policy;

/// Source roles for upstream crates and their local Rust patches.
mod vendor_provenance;

/// Cargo declarations and source ownership.
pub(crate) mod workspace;
