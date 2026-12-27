//! Management transport types.

mod sample;

/// Action management wire contracts.
pub mod action;
/// Northward application management wire contracts.
pub mod app;
/// Scoped app queue changes and receipts.
pub mod app_queue;
/// Northward subscription management wire contracts.
pub mod app_sub;
/// Shared native artifact filters.
pub mod artifact;
/// Public certificate preview contracts.
pub mod certificate;
/// Channel management wire contracts.
pub mod channel;
/// Scoped device onboarding and publication.
pub mod commissioning;
/// Shared connection health and retry policy projections.
pub mod connection;
/// Control details and explicit operator mutation contracts.
pub mod control;
/// Control operation history discovery wire contracts.
pub mod control_history;
/// Device management wire contracts.
pub mod device;
/// Cursor-paged subscription device selection.
pub mod device_directory;
/// Driver management wire contracts.
pub mod driver;
/// Engineering sources and command bodies.
pub mod engineering;

/// Sign-in, password change and one-time WebSocket ticket contracts.
pub mod identity;
pub mod lifecycle;
/// Authorized gateway metrics stream messages.
pub mod metrics;
/// Authorized device monitoring stream messages.
pub mod monitor;
/// Network management request and response contracts.
pub mod network;
/// Plugin management wire contracts.
pub mod plugin;
/// Point management wire contracts.
pub mod point;
/// Numbered management query errors.
pub mod query;
/// Role management wire contracts.
pub mod role;
#[cfg(test)]
mod schema;
/// System log directory and cleanup wire contracts.
pub mod system_logs;
/// Shared topology deletion request contracts.
pub mod topology;
/// User management wire contracts.
pub mod user;
