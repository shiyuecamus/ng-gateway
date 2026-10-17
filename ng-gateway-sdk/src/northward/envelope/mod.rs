//! Northward envelope protocol definitions.
//!
//! This module is intentionally split into two layers:
//! - **wire**: the boot JSON shape used between gateway and plugins.
//! - **northward**: strongly-typed payloads with automatic kind derivation and validation.
//!
//! # Design goals
//! - Keep the **wire format stable** (no enum tags inside `payload.data`).
//! - Use an explicit discriminator (`event.kind`) for routing and mixed-topic scenarios.
//! - Reject non-boot contracts and unknown kinds.

pub mod northward;
pub mod wire;
