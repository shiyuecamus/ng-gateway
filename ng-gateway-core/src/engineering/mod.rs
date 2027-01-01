//! Host-owned offline engineering, immutable assets and bounded validation jobs.

mod assets;
mod browse;
pub(crate) mod capture;
mod comparison;
mod goose;
mod goose_mapping;

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[path = "../../tests/unit/engineering/goose_publication.rs"]
mod goose_publication_fixture;
mod input;
mod mapping;
mod namespace;
mod observed;
mod quota_meter;
pub mod service;
mod validator;
mod value_type;
mod view;
#[cfg(target_os = "macos")]
pub mod worker_image;

#[cfg(test)]
#[path = "../../tests/unit/engineering.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/unit/engineering/worker.rs"]
mod worker_fixture;
