//! Apply storage and runtime ownership rules to compiled public surfaces.

use super::{
    semantic_receipt::{Assembly, Receipt},
    workspace::Workspace,
    Severity,
};
use crate::architecture::dependency_graph::Report as DependencyGraphReport;
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    io::Write,
    path::{Path, PathBuf},
};

const REPORT_FILE: &str = "public-surface.json";
const ERROR: &str = "ng-gateway-error";
const MODELS: &str = "ng-gateway-models";
const DOMAIN: &str = "ng-gateway-domain";
const CONTRACTS: &str = "ng-gateway-contracts";
const PLUGIN_WIRE: &str = "ng-gateway-plugin-wire";
const SDK: &str = "ng-gateway-sdk";
const REPOSITORY: &str = "ng-gateway-repository";

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum QueryResult {
    PublicSurface { surface: Surface },
}

#[derive(Deserialize)]
struct Surface {
    module_prefix: Vec<String>,
    required_additional_coverage: Vec<String>,
    entries: Vec<Slot>,
}

#[derive(Deserialize)]
struct Slot {
    crate_root: PathBuf,
    definition: String,
    slot: String,
    shape: Shape,
}

#[derive(Deserialize)]
struct Shape {
    nominal_types: Vec<Definition>,
    principal_and_opaque_traits: Vec<Definition>,
    projection_traits: Vec<Definition>,
}

#[derive(Deserialize, Ord, PartialOrd, Eq, PartialEq)]
struct Definition {
    crate_root: PathBuf,
    definition: String,
}

#[derive(Serialize)]
pub(super) struct Report {
    scope: &'static str,
    receipt_sha256: String,
    evaluated_modules: BTreeSet<EvaluatedModule>,
    missing_pure_library_roots: BTreeSet<&'static str>,
    missing_sdk_library_root: bool,
    required_additional_coverage: BTreeSet<String>,
    findings: Vec<Finding>,
}

#[derive(Eq, Ord, PartialEq, PartialOrd, Serialize)]
struct EvaluatedModule {
    package: &'static str,
    prefix: Vec<String>,
}

#[derive(Clone, Copy)]
enum Role {
    Error,
    Models,
    Domain,
    Contracts,
    PluginWire,
    Sdk,
    Repository,
}

#[derive(Serialize)]
struct Finding {
    rule_id: &'static str,
    severity: Severity,
    package: &'static str,
    item: String,
    slot: String,
    forbidden_package: String,
    forbidden_definition: String,
    forbidden_crate_root: PathBuf,
}

impl Report {
    /// Only active diagnostics contribute to the independent family inventory.
    pub(super) fn diagnostics(&self) -> impl Iterator<Item = (&'static str, Severity)> + '_ {
        self.findings.iter().map(|row| (row.rule_id, row.severity))
    }

    /// Bind prepared semantic inputs to the live source and Cargo role before use.
    pub(super) fn read(
        root: &Path,
        workspace: &Workspace,
        graph: &DependencyGraphReport,
        assembly: &mut Assembly,
    ) -> AnyhowResult<Option<Self>> {
        let Some(semantic) = Receipt::<QueryResult>::read(root, REPORT_FILE, assembly)? else {
            return Ok(None);
        };
        semantic.require_source(Path::new("ng-gateway-xtask/semantic/src/public_surface.rs"))?;
        let mut receipt = Self {
            scope: "selected_default_public_libraries",
            receipt_sha256: semantic.sha256,
            evaluated_modules: BTreeSet::new(),
            missing_pure_library_roots: BTreeSet::from([
                ERROR,
                MODELS,
                DOMAIN,
                CONTRACTS,
                PLUGIN_WIRE,
            ]),
            missing_sdk_library_root: true,
            required_additional_coverage: BTreeSet::new(),
            findings: Vec::new(),
        };
        for file in semantic.files {
            let entry = root.join(&file.file);
            let member = workspace
                .source_owner(&entry)
                .context("Public surface has no first-party Cargo owner")?;
            let role = Role::of(&member.name)?;
            ensure!(
                member
                    .targets
                    .iter()
                    .any(|target| target.kind == ["lib"] && target.src_path == entry),
                "Public surface is from the wrong Cargo target: {}",
                file.file.display()
            );
            for QueryResult::PublicSurface { surface } in file.results {
                receipt.add_surface(role, &entry, surface, graph)?;
            }
        }
        Ok(Some(receipt))
    }

    fn add_surface(
        &mut self,
        role: Role,
        entry: &Path,
        surface: Surface,
        graph: &DependencyGraphReport,
    ) -> AnyhowResult<()> {
        ensure!(
            self.evaluated_modules.insert(EvaluatedModule {
                package: role.package(),
                prefix: surface.module_prefix.clone(),
            }),
            "Repeated public module scope in {}",
            role.package()
        );
        ensure!(
            !surface.entries.is_empty() && !surface.required_additional_coverage.is_empty(),
            "Public surface report lacks type or coverage evidence"
        );
        self.required_additional_coverage
            .extend(surface.required_additional_coverage);
        if surface.module_prefix.is_empty() {
            self.missing_pure_library_roots.remove(role.package());
            if matches!(role, Role::Sdk) {
                self.missing_sdk_library_root = false;
            }
        }
        let mut public_persistence = BTreeSet::new();
        for slot in surface.entries {
            ensure!(
                slot.crate_root == entry,
                "Public slot has an unexpected crate identity"
            );
            if role.storage_free()
                && persistence_definition(&slot.definition)
                && public_persistence.insert(slot.definition.clone())
            {
                self.findings.push(Finding {
                    rule_id: "AR002",
                    severity: Severity::Hard,
                    package: role.package(),
                    item: slot.definition.clone(),
                    slot: "public_item".to_owned(),
                    forbidden_package: role.package().to_owned(),
                    forbidden_definition: slot.definition.clone(),
                    forbidden_crate_root: entry.into(),
                });
            }
            let definitions: BTreeSet<_> = slot
                .shape
                .nominal_types
                .into_iter()
                .chain(slot.shape.principal_and_opaque_traits)
                .chain(slot.shape.projection_traits)
                .collect();
            for definition in definitions {
                let Some((rule, package)) =
                    role.restriction(&slot.definition, &definition, entry, graph)
                else {
                    continue;
                };
                self.findings.push(Finding {
                    rule_id: rule,
                    severity: Severity::Hard,
                    package: role.package(),
                    item: slot.definition.clone(),
                    slot: slot.slot.clone(),
                    forbidden_package: package.to_owned(),
                    forbidden_definition: definition.definition,
                    forbidden_crate_root: definition.crate_root,
                });
            }
        }
        Ok(())
    }

    pub(super) fn rules_inspected(&self) -> impl Iterator<Item = &'static str> {
        let has_role = |package| {
            self.evaluated_modules
                .iter()
                .any(|entry| entry.package == package)
        };
        let pure = self.missing_pure_library_roots.is_empty();
        [
            ("AR002", pure),
            ("AR004", pure),
            ("FD007", has_role(REPOSITORY)),
        ]
        .into_iter()
        .filter_map(|(rule, inspected)| inspected.then_some(rule))
    }

    pub(super) fn write_text(&self, mut output: impl Write) -> AnyhowResult<()> {
        for row in &self.findings {
            writeln!(
                output,
                "{} {} {} {} {} exposes {}::{}",
                row.rule_id,
                row.severity,
                row.package,
                row.item,
                row.slot,
                row.forbidden_package,
                row.forbidden_definition
            )?;
        }
        Ok(())
    }
}

impl Role {
    fn of(package: &str) -> AnyhowResult<Self> {
        match package {
            ERROR => Ok(Self::Error),
            MODELS => Ok(Self::Models),
            DOMAIN => Ok(Self::Domain),
            CONTRACTS => Ok(Self::Contracts),
            PLUGIN_WIRE => Ok(Self::PluginWire),
            SDK => Ok(Self::Sdk),
            REPOSITORY => Ok(Self::Repository),
            _ => anyhow::bail!("No compiled public-surface role for {package}"),
        }
    }

    fn package(self) -> &'static str {
        match self {
            Self::Error => ERROR,
            Self::Models => MODELS,
            Self::Domain => DOMAIN,
            Self::Contracts => CONTRACTS,
            Self::PluginWire => PLUGIN_WIRE,
            Self::Sdk => SDK,
            Self::Repository => REPOSITORY,
        }
    }

    fn storage_free(self) -> bool {
        matches!(
            self,
            Self::Error | Self::Models | Self::Domain | Self::Contracts | Self::PluginWire
        )
    }

    fn restriction<'graph>(
        self,
        slot: &str,
        definition: &Definition,
        entry: &Path,
        graph: &'graph DependencyGraphReport,
    ) -> Option<(&'static str, &'graph str)> {
        let storage = graph.storage_owner(&definition.crate_root);
        match self {
            Self::Repository => storage
                .filter(|package| is_io_handle(package, &definition.definition))
                .map(|package| ("FD007", package)),
            Self::Sdk => storage.map(|owner| ("AR002", owner)).or_else(|| {
                graph
                    .private_local_owner(&definition.crate_root)
                    .map(|owner| ("AR001", owner))
            }),
            Self::Error | Self::Models | Self::Domain | Self::Contracts | Self::PluginWire => {
                let local = definition.crate_root == entry
                    && persistence_definition(&definition.definition);
                storage
                    .or(local.then_some(self.package()))
                    .map(|package| ("AR002", package))
                    .or_else(|| {
                        if !self.checks_runtime(slot) {
                            return None;
                        }
                        graph
                            .runtime_owner(&definition.crate_root)
                            .map(|owner| ("AR004", owner))
                    })
            }
        }
    }

    /// Private host namespaces can expose their exact execution and ownership types.
    fn checks_runtime(self, definition: &str) -> bool {
        !matches!(self, Self::Domain)
            || !definition.split_once("::").is_some_and(|(module, _)| {
                matches!(
                    module,
                    "authentication"
                        | "core"
                        | "error"
                        | "json_copy"
                        | "lifecycle"
                        | "ports"
                        | "settings"
                        | "web"
                )
            })
    }
}

/// Recognize declared persistence modules in the compiled crate's own namespace.
fn persistence_definition(definition: &str) -> bool {
    definition
        .split("::")
        .next()
        .is_some_and(|module| matches!(module, "entities" | "idens" | "initializer"))
}

fn is_io_handle(package: &str, definition: &str) -> bool {
    matches!(
        (package, definition),
        (
            "sea-orm",
            "database::connection::ConnectionTrait"
                | "database::connection::TransactionTrait"
                | "database::db_connection::DatabaseConnection"
                | "database::transaction::DatabaseTransaction"
                | "query::select::Select"
                | "query::select::SelectTwo"
                | "query::select::SelectThree"
                | "query::select::SelectTwoMany"
        ) | ("sea-query", "query::select::SelectStatement")
            | (
                "sqlx-core",
                "connection::Connection"
                    | "executor::Executor"
                    | "pool::Pool"
                    | "pool::connection::PoolConnection"
                    | "transaction::Transaction"
            )
            | ("sqlx-sqlite", "connection::SqliteConnection")
    )
}

#[cfg(test)]
mod tests {
    use super::Role;

    #[test]
    fn runtime_roles() {
        let port = "ports::capability::ObservationPublication::host_budget";
        assert!(!Role::Domain.checks_runtime(port));
        assert!(!Role::Domain.checks_runtime("lifecycle::StartupContext::execution"));
        for model in ["domain::capability::CapabilityInventory", "Other::runtime"] {
            assert!(Role::Domain.checks_runtime(model));
        }
        for role in [Role::Error, Role::Models, Role::Contracts, Role::PluginWire] {
            assert!(role.checks_runtime(port));
        }
    }
}
