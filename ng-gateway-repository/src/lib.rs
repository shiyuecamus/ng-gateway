#[cfg(test)]
use self::{
    control_operation::{ControlError, RegistrationOutcome},
    installation::SqliteRepository,
};

mod app;
mod app_sub;
mod artifact_journal;
mod branding;
mod menu;
mod native_text;
mod persistence;
/// Durable startup evidence and confirmed local forwarding watermarks.
pub mod process_run;
mod writer;

pub mod auth_identity;

pub mod action;
pub mod app_ext;
mod channel;
pub mod channel_configuration;
mod commissioning;
pub mod configuration_change;
mod configuration_conflicts;
mod control_authority;
pub mod control_operation;
mod device;
pub mod driver;
pub mod engineering_publication;
pub mod installation;
pub mod plugin;
mod point;
pub mod resource_alarm;
pub mod revocation;
mod role;
mod topology;
mod user;

#[cfg(test)]
#[path = "../tests/unit/bulk_insert.rs"]
mod bulk_insert_tests;

#[cfg(test)]
#[path = "../tests/unit/control_model_receiving.rs"]
mod control_model_receiving_tests;

#[cfg(test)]
#[path = "../tests/unit/channel_configuration.rs"]
mod channel_configuration_tests;

#[cfg(test)]
#[path = "../tests/unit/driver_artifact.rs"]
mod driver_artifact_tests;

#[cfg(test)]
#[path = "../tests/control_operation/registration_database.rs"]
mod registration_database;
