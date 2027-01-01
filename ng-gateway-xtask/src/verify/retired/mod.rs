//! Compile canonical APIs and rejected spellings against every selected Release library.
use super::{
    abi::digest,
    compiler::{self, Probe, Stage},
    execution::RunContext,
    release::capture::ReleaseSet,
};
use crate::build_artifacts::is_sha256;
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

struct Api {
    name: &'static str,
    canonical: &'static str,
    missing: &'static [&'static str],
    private: &'static [&'static str],
    constructors: &'static [&'static str],
}

const DOMAIN: &str = "ng_gateway_domain";
const REPOSITORY: &str = "ng_gateway_repository";
const CORE: &str = "ng_gateway_core";
const SDK: &str = "ng_gateway_sdk";

const SURFACES:[Api;8]=[
    Api{name:"ng_gateway_app",canonical:"application::{Application, ApplicationExit}",missing:&[],private:&["application::ShutdownReport"],constructors:&[]},
    Api{name:"ng_gateway_common",canonical:"permission::NGPermChecker",missing:&["NGAppContext","Application"],private:&[],constructors:&["permission::NGPermChecker"]},
    Api{name:CORE,canonical:"northward::manager::NGNorthwardManager",missing:&["realtime::NGRealtimeMonitorHub"],private:&[],constructors:&["observer::CoreObserverFactory","southward::index::RuntimeIndex"]},
    Api{name:DOMAIN,canonical:concat!("{error::{auth::AuthError, storage::StorageError}, ",
        "ports::{app::AppConfigurationStore, capability::Capabilities, channel_activation::ChannelActivationStore, ",
        "driver_registration::DriverArtifactReader, engineering::Engineering, ",
        "topology::{DeviceRead, PointRead, TopologyReader}}}"),
        missing:&["DbManager","Gateway","entities","RealtimeMonitorHub","entities::NGEntity","entities::user",
            "entities::app","entities::relation","domain::relation","domain::capability::Capabilities",
            "domain::capability::ObservationPublication","domain::engineering::Engineering",
            "domain::engineering_publication::EngineeringPublication","domain::resource_quota::QuotaPublicationGrant",
            "domain::auth::LoginRequest","domain::control_request::ControlIdentityQuery","domain::credentials",
            "entities::credentials","enums::credentials","enums::relation::RelationType"],private:&[],constructors:&[]},
    Api{name:"ng_gateway_models",canonical:"lifecycle::ShutdownReport",missing:&[],private:&[],constructors:&[]},
    Api{name:REPOSITORY,canonical:"installation::SqliteRepository",missing:&["get_db_connection","app_configuration::AppConfigurationRepository"],
        private:&["app::AppRepository","channel_configuration::ChannelConfigurationRepository","control_authority::ControlAuthorityRepository",
            "driver::DriverRepository","persistence::channel::Entity"],constructors:&[]},
    Api{name:SDK,canonical:"{northward::PluginFactory, southward::RuntimeDevice}",missing:&["export"],private:&[],constructors:&["mqtt::router::MessageRouter","supervision::handle::HandleCell::<()>"]},
    Api{name:"ng_gateway_contracts",canonical:"management::{control::{ControlCancelRequest, ControlDetailRequest, ControlReconcileRequest}, identity::{AuthLoginRequest, AuthPasswordView, AuthTicketView}}",missing:&[],private:&[],constructors:&[]},
];

struct External {
    path: String,
    code: String,
    errors: &'static [&'static str],
}

/// Every non-test library actually selected for a public API probe. Unlike an
/// absolute path, the Cargo basename survives transport to the signoff host.
#[derive(Serialize, Deserialize)]
#[serde(transparent)]
pub(super) struct Libraries(BTreeMap<String, BTreeMap<String, String>>);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Consumer {
    path: String,
    library: String,
    library_sha256: String,
    source_sha256: String,
    exit_code: i32,
    diagnostics: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    cargo_events_sha256: String,
    cases: Vec<Consumer>,
}

fn basename(file: &Path) -> AnyhowResult<&str> {
    file.file_name()
        .and_then(|s| s.to_str())
        .context("Missing Cargo library name")
}

impl Libraries {
    /// Select from the original Cargo stream independently of the external consumers.
    pub(super) fn capture(root: &Path, release: &ReleaseSet) -> AnyhowResult<Self> {
        let deps = release.roots.intermediates.join("release/deps");
        let mut selected = BTreeMap::new();
        for api in &SURFACES {
            let libs = compiler::libraries(
                root,
                &release.events,
                &deps,
                &api.name.replace('_', "-"),
                api.name,
                false,
            )?;
            let mut units = BTreeMap::new();
            for (path, sha) in libs {
                ensure!(
                    units.insert(basename(&path)?.to_owned(), sha).is_none(),
                    "Repeated library {}",
                    path.display()
                );
            }
            ensure!(
                selected.insert(api.name.to_owned(), units).is_none(),
                "Repeated consumer role {}",
                api.name
            );
        }
        Ok(Self(selected))
    }

    pub(super) fn sdk_hashes(&self) -> AnyhowResult<Vec<&str>> {
        let units = self.0.get(SDK).context("No SDK library selection")?;
        let mut hashes: Vec<_> = units.values().map(String::as_str).collect();
        hashes.sort_unstable();
        Ok(hashes)
    }

    /// Match the entire product of registered probes and actual compiler
    /// contexts. A successful canonical spelling is required for each variant.
    pub(super) fn check_consumers(&self, events: &str, record: &Value) -> AnyhowResult<()> {
        let receipt = Receipt::deserialize(record)
            .context("Missing or malformed public consumer evidence")?;
        ensure!(
            receipt.cargo_events_sha256 == events && self.0.len() == SURFACES.len(),
            "Unbound external consumer selection"
        );
        let mut cases = BTreeMap::<_, BTreeMap<_, _>>::new();
        for row in &receipt.cases {
            ensure!(
                cases
                    .entry(row.library.as_str())
                    .or_default()
                    .insert(row.path.as_str(), row)
                    .is_none(),
                "Duplicate external consumer {} for {}",
                row.path,
                row.library
            );
        }
        for api in &SURFACES {
            let units = self
                .0
                .get(api.name)
                .filter(|m| !m.is_empty())
                .with_context(|| format!("Missing external library {}", api.name))?;
            let probes = api.probes();
            for (library, hash) in units {
                ensure!(
                    compiler::library_name(library, api.name, "rlib") && is_sha256(hash),
                    "Wrong external Cargo library {library}"
                );
                let mut observed = cases
                    .remove(library.as_str())
                    .with_context(|| format!("Missing external consumers for {library}"))?;
                for probe in &probes {
                    let row = observed.remove(probe.path.as_str()).with_context(|| {
                        format!("Missing external consumer {} for {library}", probe.path)
                    })?;
                    ensure!(
                        row.library_sha256 == *hash
                            && row.source_sha256
                                == hex::encode(Sha256::digest(probe.code.as_bytes()))
                            && row.exit_code == i32::from(!probe.errors.is_empty())
                            && row.diagnostics == probe.errors,
                        "Wrong source, artifact or compiler outcome for {} in {library}",
                        probe.path
                    );
                }
                ensure!(
                    observed.is_empty(),
                    "Unregistered external consumer for {library}"
                );
            }
        }
        ensure!(cases.is_empty(), "Unregistered external consumer");
        Ok(())
    }
}

impl Api {
    fn probes(&self) -> Vec<External> {
        let name = self.name;
        let import = |path: &str, errors| External {
            path: format!("{name}::{path}"),
            code: format!("pub use {name}::{path};\n"),
            errors,
        };
        let access = |path: &str, actual: &str, errors| External {
            path: format!("{name}::{path}"),
            code: format!("pub fn probe() {{ let _ = {name}::{actual}; }}\n"),
            errors,
        };
        let mut cases = vec![import(self.canonical, &[])];
        cases.extend(self.missing.iter().map(|path| import(path, &["E0432"])));
        cases.extend(self.private.iter().map(|path| import(path, &["E0603"])));
        for ctor in self.constructors {
            let path = format!("{ctor}::new");
            cases.push(access(&path, &path, &["E0599"]));
        }
        match name {
            REPOSITORY => {
                // All three modules remain private. The old per-entity repositories
                // have also been removed in favor of the topology ports.
                for path in [
                    "channel::ChannelRepository",
                    "device::DeviceRepository",
                    "point::PointRepository",
                ] {
                    cases.push(import(path, &["E0432", "E0603"]));
                }
                for (label, method) in [("read_by_id", "read_by_id"), ("delete", "delete::<()>")] {
                    cases.push(access(
                        &format!("driver::DriverRepository::{label}"),
                        &format!("driver::DriverRepository::{method}"),
                        &["E0603", "E0624"],
                    ));
                }
                for method in ["get_connection", "init", "connection", "startup_drivers"] {
                    let path = format!("installation::SqliteRepository::{method}");
                    cases.push(access(
                        &path,
                        &path,
                        if method == "connection" {
                            &["E0624"]
                        } else {
                            &["E0599"]
                        },
                    ));
                }
            }
            DOMAIN => {
                for method in [
                    "domain::app::ChangeAppStatus::into_active_model",
                    "domain::configuration::ConfigurationState::iden_values",
                    "enums::common::EntityType::iden_values",
                ] {
                    cases.push(access(method, method, &["E0599"]));
                }
                for (owner, variant) in [
                    ("storage::StorageError", "DBError"),
                    ("auth::AuthError", "Storage"),
                ] {
                    let path = format!("{name}::error::{owner}");
                    cases.push(External{
                        code:format!("use {path} as Storage;\npub fn probe(error: &Storage) {{ if let Storage::{variant}(cause) = error {{ let _ = cause.sql_err(); }} }}\n"),
                        path:format!("{path}::{variant}::sql_err"),errors:&["E0599"]});
                }
            }
            CORE => {
                let method = "northward::manager::NGNorthwardManager::create_and_start_app";
                cases.push(access(method, method, &["E0599"]));
            }
            _ => {}
        }
        cases
    }
}

fn checked_diagnostics(
    source: &Path,
    path: &Path,
    expected: &[&str],
) -> AnyhowResult<BTreeSet<String>> {
    let mut errors = BTreeSet::new();
    for diagnostic in compiler::rejections(source, path)? {
        let code = diagnostic.code.context("Unclassified compiler error")?;
        ensure!(errors.insert(code), "Repeated retired path rejection");
    }
    ensure!(
        errors
            .iter()
            .map(String::as_str)
            .eq(expected.iter().copied()),
        "Unexpected retired path diagnostics {errors:?} instead of {expected:?}"
    );
    Ok(errors)
}

/// Enumerate all selected panic and profile variants, with one positive control per actual library.
pub(super) fn compile(
    root: &Path,
    release: &ReleaseSet,
    run: &RunContext,
    dir: &Path,
) -> AnyhowResult<Value> {
    let deps = release.roots.intermediates.join("release/deps");
    let mut receipts = Vec::new();
    let mut seen = BTreeSet::new();
    for api in &SURFACES {
        let name = api.name;
        let libs = compiler::libraries(
            root,
            &release.events,
            &deps,
            &name.replace('_', "-"),
            name,
            false,
        )?;
        let probes = api.probes();
        for (library, sha) in &libs {
            for probe in &probes {
                run.check_active()?;
                ensure!(
                    seen.insert((library.to_owned(), probe.path.clone())),
                    "Repeated external consumer"
                );
                let stem = dir.join(format!("consumer_{}", receipts.len()));
                let source = stem.with_extension("rs");
                fs::write(&source, &probe.code)?;
                let status = i32::from(!probe.errors.is_empty());
                let request = Probe {
                    root,
                    deps: &deps,
                    source: &source,
                    libraries: BTreeMap::from([(name, library.as_path())]),
                    stem: &stem,
                };
                let observed = request
                    .run(Stage::Compile(run), status, true)
                    .with_context(|| format!("Compile {}", probe.path))?;
                let errors =
                    checked_diagnostics(&source, &stem.with_extension("stderr"), probe.errors)
                        .with_context(|| format!("Verify {}", probe.path))?;
                ensure!(
                    fs::read_to_string(&source)? == probe.code,
                    "Changed external compiler input"
                );
                receipts.push(Consumer {
                    path: probe.path.clone(),
                    library: basename(library)?.to_owned(),
                    library_sha256: sha.clone(),
                    source_sha256: digest(&source)?,
                    exit_code: observed,
                    diagnostics: errors.into_iter().collect(),
                });
            }
        }
        compiler::unchanged(&libs)?;
    }
    release.verify(&BTreeMap::new())?;
    Ok(json!({"cargo_events_sha256":release.identity["cargo_events_sha256"],"cases":receipts}))
}

#[cfg(test)]
#[path = "../../../tests/unit/external_paths.rs"]
pub(super) mod tests;
