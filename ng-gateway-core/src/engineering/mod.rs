//! Host-owned offline engineering, immutable assets and bounded validation jobs.

mod assets;
mod browse;
mod capture;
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
pub(crate) mod publication;
mod quota_meter;
pub mod service;
mod validator;
mod value_type;
mod view;

#[cfg(test)]
#[path = "../../tests/unit/engineering/mod.rs"]
mod tests;
