//! Narrow capabilities shared by host services.

/// Complete Action reads from the installed repository.
pub mod action;

/// Alarm transaction intent and original-event recovery.
pub mod alarm_commit;

/// Durable application deletion.
pub mod app;

/// Borrowed application reads from the installed catalogue.
pub mod app_read;

/// Subscription writes and activation reads.
pub mod app_sub;

/// Complete persisted plugin reads from the installed catalogue.
pub mod plugin_read;

/// Registration writes to the installed plugin catalogue.
pub mod plugin_registration;

/// Durable authentication and identity storage.
pub mod authentication;

/// Branding mutations backed by the installed repository.
pub mod branding;

/// Commit the installed platform's discovery and protected artifact changes.
pub mod builtin_artifacts;

/// Host authority for native and local observations.
pub mod capability;

/// Durable applied and desired channel activation state.
pub mod channel_activation;

/// Staged channel reads from installed storage.
pub mod channel_read;

/// Startup preparation for the installed channel configuration.
pub mod channel_restoration;

/// Local commissioning drafts, candidate pages and immutable submissions.
pub mod commissioning;

/// Read conflict checks from the installed configuration.
pub mod configuration_conflicts;

/// Durable writes for ordinary topology changes.
pub mod configuration_write;

/// Existing engineering control authority and route bindings.
pub mod control_binding;

/// Retained operation discovery from the installed storage owner.
pub mod control_history;

/// Original operation and physical authority commands.
pub mod control_operations;

/// Durable control state recovery during host startup.
pub mod control_recovery;

/// Driver catalogue projections and configured channel references.
pub mod driver_read;
/// Registration writes to the installed driver catalogue.
pub mod driver_registration;
/// Complete stored schemas for driver template reads.
pub mod driver_template;

/// Host engineering work and its admitted output.
pub mod engineering;

/// Host publication authority and the installed engineering catalog.
pub mod engineering_publication;

/// Baseline level and output control on the installed host logger.
pub mod logging;

/// Menu projections borrowed from the installed repository.
pub mod menu;

/// Runtime statistics read by management streams.
pub mod metrics;

/// Immutable latest-state and delta observation port from the installed Southward owner.
pub mod observation;

/// Installed native network management and startup input.
pub mod network;

/// Retained quota alarm rules, audit events and archived scope discovery.
pub mod quota_alarm;

/// Durable quota edits and their installed journal port.
pub mod quota_journal;

/// Role projections borrowed from the installed repository.
pub mod role;

/// Runtime resource observations and policy publication.
pub mod runtime_quotas;

/// Stored configuration projections for management requests.
pub mod topology;

pub mod artifact_publication;
/// Current profile reads and role-dialog subject existence.
pub mod user_profile;
