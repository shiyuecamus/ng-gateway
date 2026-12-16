//! Compile the stable source responsibilities next to the commands that exercise them.
use super::{evidence::valid_hash, iec_assets};
use crate::architecture::resource_policy;
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

#[derive(Serialize)]
struct Site {
    path: &'static str,
    fragment: &'static str,
}

struct Obligation {
    id: &'static str,
    owner: &'static str,
    definition: Site,
    caller: Site,
    migrated: bool,
    retired: &'static [&'static str],
    gates: &'static [(&'static str, &'static [&'static str])],
}

const OBLIGATIONS: [Obligation; 20] = [
    Obligation {
        id: "T03",
        owner: "persistence",
        definition: Site {
            path: "ng-gateway-models/src/value/mod.rs",
            fragment: "pub enum NGValue {",
        },
        caller: Site {
            path: "ng-gateway-sdk/src/southward/codec.rs",
            fragment:
                "value::{binary::BinaryValue, data_type::DataType, NGValue, NGValueCastError}",
        },
        migrated: true,
        retired: &[
            "ng-gateway-sdk/src/value.rs",
            "ng-gateway-sdk/src/sample.rs",
            "ng-gateway-models/src/capability.rs",
            "ng-gateway-models/src/engineering.rs",
            "ng-gateway-models/src/engineering/declaration.rs",
            "ng-gateway-error/src/web.rs",
            "ng-gateway-utils/src/net.rs",
        ],
        gates: &[(
            "contracts",
            &["typed-sample-wide-integers", "wide-integer-driver-codec"],
        )],
    },
    Obligation {
        id: "T04",
        owner: "control",
        definition: Site {
            path: "ng-gateway-models/src/control/runtime.rs",
            fragment: "impl<P> Drop for ActiveControl<P>",
        },
        caller: Site {
            path: "ng-gateway-core/src/control_runtime/mod.rs",
            fragment: "pub(crate) async fn submit(",
        },
        migrated: false,
        retired: &[],
        gates: &[(
            "system",
            &[
                "control-cancellation-race",
                "control-late-completion",
                "control-stale-guard",
                "control-registry-preserves-occupancy",
                "control-registry-closes-admission",
                "control-generation-and-poison",
            ],
        )],
    },
    Obligation {
        id: "T05",
        owner: "contracts",
        definition: Site {
            path: "ng-gateway-contracts/src/management/control/mod.rs",
            fragment: "pub struct ControlDetailView",
        },
        caller: Site {
            path: "ng-gateway-web/src/api/boot/control/mod.rs",
            fragment: "pub(super) fn submit_response(",
        },
        migrated: false,
        retired: &[],
        gates: &[(
            "contracts",
            &[
                "control-null-and-optional-fields",
                "control-operation-response",
                "control-detail-directional-roots",
                "control-cancel-directional-roots",
                "control-reconcile-directional-roots",
            ],
        )],
    },
    Obligation {
        id: "T06",
        owner: "persistence",
        definition: Site {
            path: "ng-gateway-repository/src/persistence/installation/mod.rs",
            fragment: "pub(crate) async fn initialize(",
        },
        caller: Site {
            path: "ng-gateway-repository/src/installation.rs",
            fragment: "initialize(connection, access)",
        },
        migrated: true,
        retired: &[
            "ng-gateway-storage/src/boot/mod.rs",
            "ng-gateway-domain/src/initializer.rs",
            "ng-gateway-domain/src/idens/mod.rs",
            "ng-gateway-domain/src/entities/mod.rs",
            "ng-gateway-domain/src/entities/action.rs",
            "ng-gateway-domain/src/entities/channel.rs",
            "ng-gateway-domain/src/entities/channel_configuration.rs",
            "ng-gateway-domain/src/entities/device.rs",
            "ng-gateway-domain/src/entities/driver.rs",
            "ng-gateway-domain/src/entities/plugin.rs",
            "ng-gateway-domain/src/entities/point.rs",
            "ng-gateway-domain/src/enums/relation.rs",
        ],
        gates: &[
            (
                "schema",
                &["file-integrity-and-reopen", "unresolved-fixed-query-plan"],
            ),
            (
                "contracts",
                &[
                    "app-delete-rollback-cause",
                    "app-delete-rollback-wire",
                    "app-delete-actual-gateway",
                ],
            ),
            ("system", &["physical-claim-transaction"]),
        ],
    },
    Obligation {
        id: "T07",
        owner: "application",
        definition: Site {
            path: "ng-gateway-web/src/lib.rs",
            fragment: "pub struct NGWebServer",
        },
        caller: Site {
            path: "ng-gateway-app/src/build.rs",
            fragment: "let server = NGWebServer::new(",
        },
        migrated: false,
        retired: &[],
        gates: &[("contracts", &["control-operation-response"])],
    },
    Obligation {
        id: "T08",
        owner: "contracts",
        definition: Site {
            path: "ng-gateway-models/src/query.rs",
            fragment: "pub struct PageWindow {",
        },
        caller: Site {
            path: "ng-gateway-web/src/extractors/query/mod.rs",
            fragment: "impl Parameters for RolePageRequest",
        },
        migrated: false,
        retired: &[],
        gates: &[
            ("schema", &["history-cursor-and-owner-scope"]),
            (
                "contracts",
                &[
                    "point-sort-order",
                    "action-sort-order",
                    "sqlite-http-error-categories",
                    "role-page-defaults",
                    "role-page-bounds",
                    "role-page-sqlite-projection",
                    "role-page-directional-roots",
                    "role-page-actual-gateway",
                    "user-page-directional-roots",
                    "user-page-actual-gateway",
                    "app-sub-page-directional-roots",
                    "app-sub-page-sqlite-projection",
                    "app-sub-page-actual-gateway",
                    "point-page-directional-roots",
                    "point-page-sqlite-filters",
                    "point-page-actual-gateway",
                    "device-page-directional-roots",
                    "device-page-sqlite-filters",
                    "device-page-actual-gateway",
                    "driver-page-directional-roots",
                    "plugin-page-directional-roots",
                    "driver-page-sqlite-filters",
                    "plugin-page-sqlite-filters",
                    "artifact-pages-actual-gateway",
                    "action-page-directional-roots",
                    "action-page-actual-gateway",
                    "channel-page-directional-roots",
                    "app-page-directional-roots",
                    "channel-page-sqlite-filters",
                    "app-page-sqlite-filters",
                    "channel-app-pages-actual-gateway",
                    "app-delete-directional-roots",
                    "app-delete-actual-gateway",
                ],
            ),
        ],
    },
    Obligation {
        id: "T09",
        owner: "architecture",
        definition: Site {
            path: "ng-gateway-xtask/src/architecture/authored/mod.rs",
            fragment: "pub(crate) fn check(",
        },
        caller: Site {
            path: "ng-gateway-xtask/src/verify/mod.rs",
            fragment: "authored::check(",
        },
        migrated: false,
        retired: &[],
        gates: &[("architecture", &[])],
    },
    Obligation {
        id: "T10",
        owner: "application",
        definition: Site {
            path: "ng-gateway-app/src/application/mod.rs",
            fragment: "pub async fn start(",
        },
        caller: Site {
            path: "ng-gateway-bin/src/main.rs",
            fragment: "let application = Application::start(",
        },
        migrated: true,
        retired: &[],
        gates: &[
            ("config", &["deployed_templates_use_the_startup_loader"]),
            (
                "system",
                &[
                    "startup-constructor-retirement",
                    "startup-partial-activation-rollback",
                    "startup-original-deadline",
                ],
            ),
        ],
    },
    Obligation {
        id: "T11",
        owner: "application",
        definition: Site {
            path: "ng-gateway-app/src/build.rs",
            fragment: "pub(super) async fn initialize(",
        },
        caller: Site {
            path: "ng-gateway-app/src/application/process/mod.rs",
            fragment: "context.initialize(self, host_build)",
        },
        migrated: true,
        retired: &[],
        gates: &[(
            "system",
            &[
                "startup-constructor-retirement",
                "startup-partial-activation-rollback",
            ],
        )],
    },
    Obligation {
        id: "T14",
        owner: "application",
        definition: Site {
            path: "ng-gateway-app/src/application/process/mod.rs",
            fragment: "pub(crate) struct AppProcess",
        },
        caller: Site {
            path: "ng-gateway-app/src/application/process/mod.rs",
            fragment: "supervisor.supervise(signals, host_build)",
        },
        migrated: true,
        retired: &[],
        gates: &[(
            "system",
            &[
                "native-thread-retirement",
                "startup-constructor-retirement",
                "startup-original-deadline",
                "shutdown-repeated-causes",
            ],
        )],
    },
    Obligation {
        id: "T16",
        owner: "application",
        definition: Site {
            path: "ng-gateway-runtime/src/admission/mod.rs",
            fragment: "pub struct ByteBudget {",
        },
        caller: Site {
            path: "ng-gateway-bin/src/main.rs",
            fragment: "let memory = ProcessMemory::with_limits(",
        },
        migrated: false,
        retired: &[],
        gates: &[
            (
                "config",
                &["environment_overrides_use_the_same_value_limits"],
            ),
            (
                "system",
                &[
                    "native-sql-argument-retirement",
                    "shutdown-original-deadline",
                ],
            ),
        ],
    },
    Obligation {
        id: "T19",
        owner: "persistence",
        definition: Site {
            path: "ng-gateway-domain/src/lifecycle/host_build.rs",
            fragment: "pub struct HostBuildFingerprint",
        },
        caller: Site {
            path: "ng-gateway-bin/src/main.rs",
            fragment: ".parse::<HostBuildFingerprint>()",
        },
        migrated: true,
        retired: &[],
        gates: &[
            (
                "schema",
                &["compatible-build-reopen", "catalog-drift-rejected"],
            ),
            (
                "system",
                &["retired-delivery-ack", "late-configuration-completion"],
            ),
        ],
    },
    Obligation {
        id: "T32",
        owner: "contracts",
        definition: Site {
            path: "ng-gateway-web/src/lib.rs",
            fragment: "pub struct ManagementServices",
        },
        caller: Site {
            path: "ng-gateway-web/src/api/boot/control/mod.rs",
            fragment: "async fn details(",
        },
        migrated: false,
        retired: &[],
        gates: &[
            ("contracts", &["control-retained-decimal-response"]),
            ("system", &["batch-snapshot-atomicity"]),
        ],
    },
    Obligation {
        id: "T50",
        owner: "control",
        definition: Site {
            path: "ng-gateway-repository/src/control_operation/recovery.rs",
            fragment: "impl ControlRecoveryStore for SqliteControlRecovery {",
        },
        caller: Site {
            path: "ng-gateway-core/src/control/mod.rs",
            fragment: ".recover_after_restart(Utc::now(), receiving)",
        },
        migrated: true,
        retired: &[],
        gates: &[
            ("schema", &["history-cursor-and-owner-scope"]),
            (
                "system",
                &[
                    "physical-claim-transaction",
                    "control-cancellation-race",
                    "control-late-completion",
                    "control-recovery-occupancy",
                    "control-recovery-completion-budget",
                    "control-reconciled-late-completion",
                    "control-recovery-failure-fences-execution",
                ],
            ),
        ],
    },
    Obligation {
        id: "T54",
        owner: "contracts",
        definition: Site {
            path: "ng-gateway-contracts/src/management/control/mod.rs",
            fragment: "pub struct ControlDetailView",
        },
        caller: Site {
            path: "ng-gateway-xtask/src/verify/contract_codegen/mod.rs",
            fragment: "pub(super) fn qualify(",
        },
        migrated: false,
        retired: &[],
        gates: &[(
            "contracts",
            &[
                "control-retained-decimal-response",
                "control-detail-directional-roots",
            ],
        )],
    },
    Obligation {
        id: "T57",
        owner: "verification",
        definition: Site {
            path: "ng-gateway-xtask/src/verify/qualification/mod.rs",
            fragment: "pub(super) fn run(scope: Scope, recheck: bool)",
        },
        caller: Site {
            path: "ng-gateway-xtask/src/verify/mod.rs",
            fragment:
                "Self::Foundation { recheck } => qualification::run(Scope::Foundation, recheck)",
        },
        migrated: false,
        retired: &[],
        gates: &[
            (
                "config",
                &["rejects_missing_malformed_and_unknown_configuration"],
            ),
            ("schema", &["fresh-installation"]),
            ("contracts", &["http-error-wire"]),
            ("system", &["batch-rejection"]),
            ("architecture", &[]),
            ("performance", &[]),
        ],
    },
    Obligation {
        id: "T58",
        owner: "architecture",
        definition: Site {
            path: "ng-gateway-xtask/semantic/src/main.rs",
            fragment: "enum Query {",
        },
        caller: Site {
            path: "ng-gateway-xtask/src/architecture/semantic_capture/mod.rs",
            fragment: "fn capture(",
        },
        migrated: false,
        retired: &[],
        gates: &[("architecture", &[])],
    },
    Obligation {
        id: "T59",
        owner: "release",
        definition: Site {
            path: "ng-gateway-xtask/src/verify/profiles.rs",
            fragment: "const SELECTIONS:",
        },
        caller: Site {
            path: ".github/workflows/check-build.yml",
            fragment: "target/qualification-tool/ng-gateway-xtask verify job engineering",
        },
        migrated: false,
        retired: &[],
        gates: &[
            (
                "config",
                &["homebrew_checks_the_formula_rendered_configuration"],
            ),
            ("system", &["repeated-observation-time"]),
            ("performance", &[]),
            ("release", &[]),
        ],
    },
    Obligation {
        id: "T60",
        owner: "release",
        definition: Site {
            path: "ng-gateway-xtask/src/verify/foundation.rs",
            fragment: "pub(super) fn measure(",
        },
        caller: Site {
            path: "ng-gateway-xtask/src/verify/cases/mod.rs",
            fragment: "foundation_gate::measure(",
        },
        migrated: false,
        retired: &[],
        gates: &[
            ("schema", &["durability-physical-pool"]),
            (
                "system",
                &[
                    "queued-and-started-sql-retirement",
                    "alarm-transaction-retry",
                    "native-closed-worker-slot-replacement",
                    "native-cancelled-supervisor-keeps-join",
                ],
            ),
            ("release", &[]),
        ],
    },
    Obligation {
        id: "T65",
        owner: "wire",
        definition: Site {
            path: "ng-gateway-models/src/lib.rs",
            fragment: "pub mod value;",
        },
        caller: Site {
            path: "ng-gateway-core/src/control_runtime/mod.rs",
            fragment: "JsonScalar::new(meta.logical_data_type(), value)",
        },
        migrated: true,
        retired: &[
            "ng-gateway-sdk/src/value.rs",
            "ng-gateway-sdk/src/sample.rs",
        ],
        gates: &[
            (
                "contracts",
                &[
                    "delivery-policy-rejects-retired-input",
                    "original-scalar-budget",
                ],
            ),
            ("architecture", &[]),
        ],
    },
];

/// The display order is independent of the obligations assigned to each scope.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub(super) enum Gate {
    Architecture,
    Audit,
    Contracts,
    Config,
    Schema,
    System,
    Performance,
}

impl Gate {
    pub(super) const ALL: [Self; 7] = [
        Self::Architecture,
        Self::Audit,
        Self::Contracts,
        Self::Config,
        Self::Schema,
        Self::System,
        Self::Performance,
    ];

    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Architecture => "architecture",
            Self::Audit => "audit",
            Self::Contracts => "contracts",
            Self::Config => "config",
            Self::Schema => "schema",
            Self::System => "system",
            Self::Performance => "performance",
        }
    }

    pub(super) const fn command(self) -> &'static str {
        match self {
            Self::Architecture => "cargo xtask verify architecture --format json",
            Self::Audit => "cargo xtask verify architecture --format json --require-reviewed",
            Self::Contracts => "cargo xtask verify contracts",
            Self::Config => "cargo xtask verify config",
            Self::Schema => "cargo xtask verify schema",
            Self::System => "cargo xtask verify system --suite foundation",
            Self::Performance => {
                "cargo xtask verify performance --suite gateway --comparison foundation"
            }
        }
    }

    pub(super) const fn scope(self) -> &'static str {
        match self {
            Self::Architecture => "first_party_architecture",
            Self::Audit => "function_review_audit",
            Self::Contracts => "current_wire_contracts",
            Self::Config => "deployed_configuration",
            Self::Schema => "current_boot_schema",
            Self::System => "current_registered_baseline_cases",
            Self::Performance => "paired_dynamic_host",
        }
    }

    pub(super) fn owner(self) -> &'static str {
        if self == Self::Audit {
            Self::Architecture.name()
        } else {
            self.name()
        }
    }
}

impl TryFrom<&str> for Gate {
    type Error = AnyhowError;
    fn try_from(command: &str) -> AnyhowResult<Self> {
        Self::ALL
            .into_iter()
            .find(|g| g.command() == command)
            .context("Unknown public gate command")
    }
}

pub(super) fn rules() -> BTreeSet<String> {
    [("AR", 1..=9), ("CT", 1..=8), ("FD", 2..=7), ("RS", 1..=8)]
        .into_iter()
        .flat_map(|(family, range)| range.map(move |index| format!("{family}{index:03}")))
        .collect()
}

pub(super) fn invariants() -> BTreeSet<String> {
    (1..=15).map(|i| format!("INV{i:02}")).collect()
}

pub(super) fn source_ids() -> BTreeSet<&'static str> {
    OBLIGATIONS.iter().map(|row| row.id).collect()
}

pub(super) fn claims(name: &str) -> BTreeMap<&'static str, &'static [&'static str]> {
    OBLIGATIONS
        .iter()
        .filter_map(|o| {
            o.gates
                .iter()
                .find(|(gate, _)| *gate == name)
                .map(|(_, items)| (o.id, *items))
        })
        .collect()
}

pub(super) fn inventory() -> Value {
    let commands = Gate::ALL.map(|gate| (gate.name(), gate.command()));
    let groups = Gate::ALL
        .into_iter()
        .map(Gate::name)
        .chain(["release"])
        .map(|k| (k, claims(k)))
        .collect::<BTreeMap<_, _>>();
    let scopes = [Gate::Config, Gate::Schema, Gate::Contracts, Gate::System]
        .into_iter()
        .map(|gate| (gate.name(), gate.scope()))
        .collect::<BTreeMap<_, _>>();
    json!({"commands":commands,"rules":rules(),"invariants":invariants(),"sources":groups,"source_ids":source_ids(),"scopes":scopes})
}

impl Site {
    fn verify(&self, root: &Path, id: &str) -> AnyhowResult<()> {
        let path = root.join(self.path);
        ensure!(
            path.starts_with(root)
                && path.is_file()
                && path.canonicalize()? == path
                && fs::read_to_string(&path)?.matches(self.fragment).count() == 1,
            "Missing, redirected or ambiguous {id} binding {}",
            self.path
        );
        Ok(())
    }
}

fn members(root: &Path) -> AnyhowResult<BTreeMap<&'static str, Value>> {
    let mut by_id = BTreeMap::new();
    for item in &OBLIGATIONS {
        item.definition.verify(root, item.id)?;
        item.caller.verify(root, item.id)?;
        for prior in item.retired {
            let path = root.join(prior);
            ensure!(
                !path.try_exists()? && !path.is_symlink(),
                "Retired source remains: {prior}"
            );
        }
        let mut callers = Vec::new();
        if item.migrated {
            callers.push(&item.caller);
        }
        let gates: BTreeMap<_, _> = item.gates.iter().copied().collect();
        ensure!(
            gates.len() == item.gates.len() && !gates.is_empty(),
            "Invalid verification ownership {}",
            item.id
        );
        ensure!(by_id.insert(item.id,json!({"owner":item.owner,"definition":item.definition,
            "caller":item.caller,"gates":gates,"retired_paths":item.retired,"migrated_callers":callers})).is_none(),"Repeated source obligation {}",item.id);
    }
    Ok(by_id)
}

pub(crate) fn verify(root: &Path) -> AnyhowResult<Value> {
    let items = members(root)?;
    let assets = iec_assets::verify(root)?.len();
    resource_policy::verify_inputs(root)?;
    let hash = hex::encode(Sha256::digest(serde_json::to_vec(&items)?));
    Ok(json!({"items":items,"sha256":hash,"iec_assets":assets}))
}

pub(super) fn observations(root: &Path, request: &Value) -> AnyhowResult<Value> {
    let gate = request["gate"].as_str().context("Missing source gate")?;
    let observed = request["observed"]
        .as_object()
        .context("Missing observations")?;
    let mut items = members(root)?;
    let mut rows = Vec::new();
    let mut missing = Vec::new();
    for (id, required) in claims(gate) {
        let mut row = items.remove(id).context("Missing source entry")?;
        let fields = row.as_object_mut().context("Missing source fields")?;
        fields.remove("gates");
        let mut cases = Vec::new();
        for name in required {
            let mut run = observed
                .get(*name)
                .cloned()
                .unwrap_or_else(|| json!({"state":"MISSING"}));
            if run["state"] != "PASSED" || !valid_hash(&run["artifact_sha256"]) {
                missing.push(format!("{id}/{name}"));
            }
            ensure!(run.is_object(), "Missing scenario record");
            run["scenario"] = json!(name);
            cases.push(run);
        }
        row["id"] = json!(id);
        row["scenarios"] = json!(cases);
        rows.push(row);
    }
    ensure!(!rows.is_empty(), "No source items assigned to {gate}");
    Ok(json!([rows, missing]))
}

#[cfg(test)]
mod tests {
    use super::{claims, invariants, rules, source_ids};
    use std::collections::BTreeSet;
    #[test]
    fn delivery_claims_cover_the_registered_inventory() {
        let all: BTreeSet<_> = [
            "architecture",
            "contracts",
            "config",
            "schema",
            "system",
            "performance",
        ]
        .into_iter()
        .flat_map(|k| claims(k).into_keys())
        .collect();
        assert_eq!(source_ids(), all);
        assert_eq!(
            (source_ids().len(), rules().len(), invariants().len()),
            (20, 31, 15)
        );
    }
}
