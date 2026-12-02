//! The composition root and lifetime of one Gateway process.

pub mod application;
mod banner;
mod build;
mod bundles;
pub mod context;
#[cfg(feature = "phase01-observation")]
pub mod observations;
