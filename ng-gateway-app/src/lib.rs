#![forbid(unsafe_code)]
//! The composition root and lifetime of one Gateway process.

pub mod application;
mod banner;
mod build;
mod bundles;
pub mod context;
pub mod installation;
#[cfg(ng_measurement)]
pub mod observations;
mod run;
