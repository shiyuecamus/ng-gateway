//! Compile the stable source responsibilities next to the commands that exercise them.
use super::{
    cases::{registered, Case, CaseState},
    config, coordinates,
    evidence::Fingerprint,
    iec_assets,
};
use crate::{
    architecture::{
        resource_policy,
        source_bindings::{Anchor, Selection, Site},
    },
    build_artifacts::is_sha256,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    path::Path,
};

/// Release-only responsibilities do not create an extra executable qualification gate.
#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
enum Assignment {
    Gate(Gate),
    Release,
}

#[derive(Serialize)]
struct Obligation {
    id: &'static str,
    owner: &'static str,
    definition: Site,
    caller: Site,
    migrated: bool,
    retired: &'static [&'static str],
    gates: &'static [(Assignment, &'static [&'static str])],
}

const OBLIGATIONS: &[Obligation] = &[
    Obligation {
        id: "T03",
        owner: "persistence",
        definition: Site {
            path: "ng-gateway-models/src/value/mod.rs",
            anchor: Anchor::PublicEnum("NGValue"),
        },
        caller: Site {
            path: "ng-gateway-sdk/src/southward/codec.rs",
            anchor: Anchor::ValueCodec,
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
            Assignment::Gate(Gate::Contracts),
            &["typed-sample-wide-integers", "wide-integer-driver-codec"],
        )],
    },
    Obligation {
        id: "T04",
        owner: "control",
        definition: Site {
            path: "ng-gateway-models/src/control/runtime.rs",
            anchor: Anchor::ControlDrop,
        },
        caller: Site {
            path: "ng-gateway-core/src/control_runtime/mod.rs",
            anchor: Anchor::Method {
                within: "ControlRuntime::submit",
                root: "ng-gateway-core/src/lib.rs",
                symbol: "control_runtime::ControlRuntime::submit_resolved",
            },
        },
        migrated: false,
        retired: &[],
        gates: &[(
            Assignment::Gate(Gate::System),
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
            anchor: Anchor::PublicStruct("ControlDetailView"),
        },
        caller: Site {
            path: "ng-gateway-web/src/api/boot/control/mod.rs",
            anchor: Anchor::SubmitResponse,
        },
        migrated: false,
        retired: &[],
        gates: &[(
            Assignment::Gate(Gate::Contracts),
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
            anchor: Anchor::AsyncFunction("initialize"),
        },
        caller: Site {
            path: "ng-gateway-repository/src/installation.rs",
            anchor: Anchor::Call {
                within: "SqliteRepository::install",
                root: "ng-gateway-repository/src/lib.rs",
                symbol: "persistence::installation::initialize",
            },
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
                Assignment::Gate(Gate::Schema),
                &["file-integrity-and-reopen", "unresolved-fixed-query-plan"],
            ),
            (
                Assignment::Gate(Gate::Contracts),
                &[
                    "app-delete-rollback-cause",
                    "app-delete-rollback-wire",
                    "app-delete-actual-gateway",
                ],
            ),
            (
                Assignment::Gate(Gate::System),
                &["physical-claim-transaction"],
            ),
        ],
    },
    Obligation {
        id: "T07",
        owner: "application",
        definition: Site {
            path: "ng-gateway-web/src/lib.rs",
            anchor: Anchor::PublicStruct("NGWebServer"),
        },
        caller: Site {
            path: "ng-gateway-app/src/build.rs",
            anchor: Anchor::Call {
                within: "ServiceState::initialize",
                root: "ng-gateway-web/src/lib.rs",
                symbol: "NGWebServer::new",
            },
        },
        migrated: false,
        retired: &[],
        gates: &[(
            Assignment::Gate(Gate::Contracts),
            &["control-operation-response"],
        )],
    },
    Obligation {
        id: "T08",
        owner: "contracts",
        definition: Site {
            path: "ng-gateway-models/src/query.rs",
            anchor: Anchor::PublicStruct("PageWindow"),
        },
        caller: Site {
            path: "ng-gateway-web/src/extractors/query/mod.rs",
            anchor: Anchor::RolePage,
        },
        migrated: false,
        retired: &[],
        gates: &[
            (
                Assignment::Gate(Gate::Schema),
                &["history-cursor-and-owner-scope"],
            ),
            (
                Assignment::Gate(Gate::Contracts),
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
            anchor: Anchor::Function("check"),
        },
        caller: Site {
            path: "ng-gateway-xtask/src/verify/mod.rs",
            anchor: Anchor::Call {
                within: "Check::run",
                root: "ng-gateway-xtask/src/main.rs",
                symbol: "architecture::authored::check",
            },
        },
        migrated: false,
        retired: &[],
        gates: &[(Assignment::Gate(Gate::Architecture), &[])],
    },
    Obligation {
        id: "T10",
        owner: "application",
        definition: Site {
            path: "ng-gateway-app/src/application/mod.rs",
            anchor: Anchor::AsyncFunction("Application::start"),
        },
        caller: Site {
            path: "ng-gateway-bin/src/main.rs",
            anchor: Anchor::Call {
                within: "serve",
                root: "ng-gateway-app/src/lib.rs",
                symbol: "application::Application::start",
            },
        },
        migrated: true,
        retired: &[],
        gates: &[
            (
                Assignment::Gate(Gate::Config),
                &["deployed_templates_use_the_startup_loader"],
            ),
            (
                Assignment::Gate(Gate::System),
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
            anchor: Anchor::AsyncFunction("ServiceState::initialize"),
        },
        caller: Site {
            path: "ng-gateway-app/src/application/process/mod.rs",
            anchor: Anchor::Method {
                within: "AppProcess::supervise",
                root: "ng-gateway-app/src/lib.rs",
                symbol: "build::ServiceState::initialize",
            },
        },
        migrated: true,
        retired: &[],
        gates: &[(
            Assignment::Gate(Gate::System),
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
            anchor: Anchor::CrateStruct("AppProcess"),
        },
        caller: Site {
            path: "ng-gateway-app/src/application/process/mod.rs",
            anchor: Anchor::Method {
                within: "AppProcess::activate",
                root: "ng-gateway-app/src/lib.rs",
                symbol: "application::process::AppProcess::supervise",
            },
        },
        migrated: true,
        retired: &[],
        gates: &[(
            Assignment::Gate(Gate::System),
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
            anchor: Anchor::PublicStruct("ByteBudget"),
        },
        caller: Site {
            path: "ng-gateway-bin/src/main.rs",
            anchor: Anchor::Call {
                within: "build_runtime",
                root: "ng-gateway-runtime/src/lib.rs",
                symbol: "execution::ProcessMemory::with_limits",
            },
        },
        migrated: false,
        retired: &[],
        gates: &[
            (
                Assignment::Gate(Gate::Config),
                &["environment_overrides_use_the_same_value_limits"],
            ),
            (
                Assignment::Gate(Gate::System),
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
            anchor: Anchor::PublicStruct("HostBuildFingerprint"),
        },
        caller: Site {
            path: "ng-gateway-bin/src/main.rs",
            anchor: Anchor::HostBuild,
        },
        migrated: true,
        retired: &[],
        gates: &[
            (
                Assignment::Gate(Gate::Schema),
                &["compatible-build-reopen", "catalog-drift-rejected"],
            ),
            (
                Assignment::Gate(Gate::System),
                &["retired-delivery-ack", "late-configuration-completion"],
            ),
        ],
    },
    Obligation {
        id: "T32",
        owner: "contracts",
        definition: Site {
            path: "ng-gateway-web/src/lib.rs",
            anchor: Anchor::PublicStruct("ManagementServices"),
        },
        caller: Site {
            path: "ng-gateway-web/src/api/boot/control/mod.rs",
            anchor: Anchor::Details,
        },
        migrated: false,
        retired: &[],
        gates: &[
            (
                Assignment::Gate(Gate::Contracts),
                &["control-retained-decimal-response"],
            ),
            (
                Assignment::Gate(Gate::System),
                &["batch-snapshot-atomicity"],
            ),
        ],
    },
    Obligation {
        id: "T50",
        owner: "control",
        definition: Site {
            path: "ng-gateway-repository/src/control_operation/recovery.rs",
            anchor: Anchor::RecoveryStore,
        },
        caller: Site {
            path: "ng-gateway-core/src/control/mod.rs",
            anchor: Anchor::Method {
                within: "ControlCoordinator::recover",
                root: "ng-gateway-domain/src/lib.rs",
                symbol: "ports::control_recovery::ControlRecoveryStore::recover_after_restart",
            },
        },
        migrated: true,
        retired: &[],
        gates: &[
            (
                Assignment::Gate(Gate::Schema),
                &["history-cursor-and-owner-scope"],
            ),
            (
                Assignment::Gate(Gate::System),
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
            anchor: Anchor::PublicStruct("ControlDetailView"),
        },
        caller: Site {
            path: "ng-gateway-xtask/src/verify/contract_codegen/mod.rs",
            anchor: Anchor::Method {
                within: "qualify",
                root: "ng-gateway-xtask/src/main.rs",
                symbol: "verify::contract_codegen::Generator::generate",
            },
        },
        migrated: false,
        retired: &[],
        gates: &[(
            Assignment::Gate(Gate::Contracts),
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
            anchor: Anchor::Function("run"),
        },
        caller: Site {
            path: "ng-gateway-xtask/src/verify/mod.rs",
            anchor: Anchor::FoundationDispatch,
        },
        migrated: false,
        retired: &[],
        gates: &[
            (
                Assignment::Gate(Gate::Config),
                &["rejects_missing_malformed_and_unknown_configuration"],
            ),
            (Assignment::Gate(Gate::Schema), &["fresh-installation"]),
            (Assignment::Gate(Gate::Contracts), &["http-error-wire"]),
            (Assignment::Gate(Gate::System), &["batch-rejection"]),
            (Assignment::Gate(Gate::Architecture), &[]),
            (Assignment::Gate(Gate::Performance), &[]),
        ],
    },
    Obligation {
        id: "T58",
        owner: "architecture",
        definition: Site {
            path: "ng-gateway-xtask/semantic/src/main.rs",
            anchor: Anchor::AnalyzerQuery,
        },
        caller: Site {
            path: "ng-gateway-xtask/src/architecture/semantic_capture/mod.rs",
            anchor: Anchor::Call {
                within: "Analyzer::capture",
                root: "ng-gateway-xtask/src/main.rs",
                symbol: "architecture::semantic_queries::Queries::select",
            },
        },
        migrated: false,
        retired: &[],
        gates: &[(Assignment::Gate(Gate::Architecture), &[])],
    },
    Obligation {
        id: "T59",
        owner: "release",
        definition: Site {
            path: "ng-gateway-xtask/src/verify/profiles.rs",
            anchor: Anchor::Profiles,
        },
        caller: Site {
            path: ".github/workflows/check-build.yml",
            anchor: Anchor::Workflow,
        },
        migrated: false,
        retired: &[],
        gates: &[
            (
                Assignment::Gate(Gate::Config),
                &["homebrew_checks_the_formula_rendered_configuration"],
            ),
            (
                Assignment::Gate(Gate::System),
                &["repeated-observation-time"],
            ),
            (Assignment::Gate(Gate::Performance), &[]),
            (Assignment::Release, &[]),
        ],
    },
    Obligation {
        id: "T60",
        owner: "release",
        definition: Site {
            path: "ng-gateway-xtask/src/verify/foundation.rs",
            anchor: Anchor::Function("measure"),
        },
        caller: Site {
            path: "ng-gateway-xtask/src/verify/cases/mod.rs",
            anchor: Anchor::SystemDispatch,
        },
        migrated: false,
        retired: &[],
        gates: &[
            (
                Assignment::Gate(Gate::Schema),
                &["durability-physical-pool"],
            ),
            (
                Assignment::Gate(Gate::System),
                &[
                    "queued-and-started-sql-retirement",
                    "alarm-transaction-retry",
                    "native-closed-worker-slot-replacement",
                    "native-cancelled-supervisor-keeps-join",
                ],
            ),
            (Assignment::Release, &[]),
        ],
    },
    Obligation {
        id: "T65",
        owner: "wire",
        definition: Site {
            path: "ng-gateway-models/src/lib.rs",
            anchor: Anchor::Module("value"),
        },
        caller: Site {
            path: "ng-gateway-core/src/control_runtime/mod.rs",
            anchor: Anchor::Call {
                within: "ControlRuntime::resolve_point_invocation",
                root: "ng-gateway-sdk/src/lib.rs",
                symbol: "ingress::scalar::JsonScalar::new",
            },
        },
        migrated: true,
        retired: &[
            "ng-gateway-sdk/src/value.rs",
            "ng-gateway-sdk/src/sample.rs",
        ],
        gates: &[
            (
                Assignment::Gate(Gate::Contracts),
                &[
                    "delivery-policy-rejects-retired-input",
                    "original-scalar-budget",
                ],
            ),
            (Assignment::Gate(Gate::Architecture), &[]),
        ],
    },
];

/// The display order is independent of the obligations assigned to each scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(variant_identifier, rename_all = "lowercase")]
pub(super) enum Gate {
    Architecture,
    Audit,
    Contracts,
    Config,
    Schema,
    System,
    Performance,
}

impl Serialize for Gate {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.name())
    }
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

    pub(super) fn owner(self) -> Self {
        if self == Self::Audit {
            Self::Architecture
        } else {
            self
        }
    }
}

/// Ordered rule identities authorized for fixture qualification. The authored
/// audit independently determines which of them it actually inspected.
pub(super) const RULES: &[&str] = &[
    "AR001", "AR002", "AR003", "AR004", "AR005", "AR006", "AR007", "AR008", "AR009", "CT001",
    "CT002", "CT003", "CT004", "CT005", "CT006", "CT007", "CT008", "FD002", "FD003", "FD004",
    "FD005", "FD006", "FD007", "RS001", "RS002", "RS003", "RS004", "RS005", "RS006", "RS007",
    "RS008",
];

pub(super) fn invariants() -> BTreeSet<String> {
    (1..=15).map(|i| format!("INV{i:02}")).collect()
}

pub(super) fn source_ids() -> BTreeSet<&'static str> {
    OBLIGATIONS.iter().map(|row| row.id).collect()
}

fn assigned(gate: Gate) -> impl Iterator<Item = (&'static Obligation, &'static [&'static str])> {
    OBLIGATIONS.iter().filter_map(move |item| {
        item.gates
            .iter()
            .find(|(owner, _)| *owner == Assignment::Gate(gate))
            .map(|(_, scenarios)| (item, *scenarios))
    })
}

pub(super) fn claims(gate: Gate) -> BTreeMap<&'static str, &'static [&'static str]> {
    assigned(gate.owner())
        .map(|(item, cases)| (item.id, cases))
        .collect()
}

/// Registration is deliberately distinct from the compiler observations and scenario results.
#[derive(Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Registration {
    schema_version: u8,
    scope: String,
    pub(crate) source_bindings_sha256: String,
    sources: BTreeSet<String>,
    rules: BTreeSet<String>,
    invariants: BTreeSet<String>,
    iec_assets: usize,
}

impl Registration {
    pub(super) fn write(&self, mut writer: impl Write) -> AnyhowResult<()> {
        serde_json::to_writer(&mut writer, self)?;
        writer.write_all(b"\n")?;
        Ok(())
    }
}

/// Derive the HIR request independently of any compiler output.
pub(crate) fn selection(root: &Path) -> AnyhowResult<Selection> {
    Selection::read(
        root,
        OBLIGATIONS
            .iter()
            .flat_map(|row| [(row.id, row.definition), (row.id, row.caller)]),
    )
}

/// The standalone gate can check registration and syntax before a Release exists.
pub(crate) fn verify(root: &Path) -> AnyhowResult<Registration> {
    let sources = source_ids();
    ensure!(
        sources.len() == OBLIGATIONS.len(),
        "Duplicate source responsibility"
    );
    for item in OBLIGATIONS {
        let mut gates = BTreeSet::new();
        ensure!(
            !item.id.is_empty()
                && !item.owner.is_empty()
                && !item.gates.is_empty()
                && item.gates.iter().all(|(gate, cases)| gates.insert(gate)
                    && cases.iter().all(|id| !id.is_empty())
                    && cases.iter().collect::<BTreeSet<_>>().len() == cases.len()),
            "Duplicate source, gate or scenario in {}",
            item.id
        );
        for prior in item.retired {
            let path = root.join(prior);
            ensure!(
                !path.try_exists()? && !path.is_symlink(),
                "Retired source remains: {prior}"
            );
        }
    }
    selection(root)?;
    let iec_assets = iec_assets::verify(root)?.len();
    resource_policy::verify_inputs(root)?;
    let source_bindings_sha256 = hex::encode(Sha256::digest(serde_json::to_vec(OBLIGATIONS)?));
    Ok(Registration {
        schema_version: 1,
        scope: "source_registration_only".to_owned(),
        source_bindings_sha256,
        sources: sources.into_iter().map(str::to_owned).collect(),
        rules: RULES.iter().copied().map(str::to_owned).collect(),
        invariants: invariants(),
        iec_assets,
    })
}

/// Borrow the exact test's executable and outcome until the report boundary.
pub(super) struct Observation<'a> {
    pub(super) state: CaseState,
    pub(super) artifact: &'a Path,
    pub(super) sha256: &'a str,
    pub(super) case: Option<&'a Case>,
}

#[derive(Default)]
pub(super) struct Observations {
    pub(super) items: Vec<Value>,
    pub(super) missing: Vec<String>,
}

pub(super) fn observations<'a>(
    gate: Gate,
    observed: impl Fn(&str) -> Option<Observation<'a>>,
) -> AnyhowResult<Observations> {
    let mut result = Observations::default();
    for (item, required) in assigned(gate) {
        let mut scenarios = Vec::with_capacity(required.len());
        for &name in required {
            let run = observed(name);
            if !run
                .as_ref()
                .is_some_and(|v| v.state == CaseState::Passed && is_sha256(v.sha256))
            {
                result.missing.push(format!("{}/{name}", item.id));
            }
            scenarios.push(match run {
                Some(Observation{state,artifact,sha256,case:Some(case)})=>{
                    ensure!(case.id==name, "Different selected source scenario {name}");
                    json!({"scenario":name,"state":state,"artifact":artifact,"artifact_sha256":sha256,
                    "package":case.package,"target":case.target,"name":case.name})
                }
                Some(Observation{state,artifact,sha256,case:None})=>{
                    ensure!(gate==Gate::Config,"Missing exact executable declaration for {name}");
                    json!({"scenario":name,"state":state,"artifact":artifact,"artifact_sha256":sha256})
                }
                None=>json!({"scenario":name,"state":CaseState::Missing}),
            });
        }
        let migrated = item.migrated.then_some(item.caller);
        result.items.push(json!({"id":item.id,"owner":item.owner,"definition":item.definition,
            "caller":item.caller,"retired_paths":item.retired,"migrated_callers":migrated.as_slice(),
            "scenarios":scenarios}));
    }
    ensure!(
        !result.items.is_empty(),
        "No source items assigned to {}",
        gate.name()
    );
    Ok(result)
}

/// The closed scenario projection must retain the identity of the measured unit.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scenario<'a> {
    scenario: &'a str,
    state: CaseState,
    artifact: &'a str,
    #[serde(borrow)]
    artifact_sha256: Fingerprint<'a>,
    package: Option<&'a str>,
    target: Option<&'a str>,
    name: Option<&'a str>,
}

/// Reconcile the source rows against actual cases before shortening a local report.
pub(super) fn confirm(gate: Gate, report: &Value) -> AnyhowResult<Vec<&'static str>> {
    if matches!(gate, Gate::Architecture | Gate::Audit) {
        // The semantic receipts for these two gates are verified against Selection.
        let mut ids = assigned(gate.owner())
            .map(|(item, _)| item.id)
            .collect::<Vec<_>>();
        ids.sort_unstable();
        return Ok(ids);
    }
    let mut programs = BTreeMap::new();
    if let Some(suite) = coordinates::suite(gate) {
        let cases = registered(suite);
        let rows = report["cases"]
            .as_array()
            .context("No measured source cases")?;
        ensure!(
            cases.len() == rows.len(),
            "Wrong number of measured source cases"
        );
        for (case, row) in cases.into_iter().zip(rows) {
            ensure!(
                row["id"] == case.id
                    && row["package"] == case.package
                    && row["target"] == case.target
                    && row["name"] == case.name
                    && CaseState::deserialize(&row["state"])? == CaseState::Passed,
                "Unverified selected test {}",
                case.id
            );
            let unit = (case.package, case.target, case.name);
            ensure!(
                programs.insert(case.id, (unit, row)).is_none(),
                "Repeated source case"
            );
        }
    }
    let rows = report["source_items"]
        .as_array()
        .context("Missing source responsibilities")?;
    let mut expected = assigned(gate)
        .map(|(item, required)| (item.id, (item, required)))
        .collect::<BTreeMap<_, _>>();
    let mut verified = Vec::with_capacity(expected.len());
    for row in rows {
        let id = row["id"].as_str().context("Missing source ID")?;
        let (item, required) = expected
            .remove(id)
            .context("Repeated or foreign source ID")?;
        let scenarios = row["scenarios"]
            .as_array()
            .context("Missing source observations")?;
        ensure!(
            row["owner"] == item.owner
                && row["definition"] == json!(item.definition)
                && row["caller"] == json!(item.caller)
                && row["retired_paths"] == json!(item.retired)
                && row["migrated_callers"]
                    == json!(item.migrated.then_some(item.caller).as_slice())
                && scenarios.len() == required.len(),
            "Substituted source responsibility {id}"
        );
        for (raw, &test) in scenarios.iter().zip(required) {
            let observed = Scenario::deserialize(raw)?;
            ensure!(
                observed.state == CaseState::Passed && observed.scenario == test,
                "Missing or failed {id} scenario {test}"
            );
            let owner = (observed.package, observed.target, observed.name);
            if gate == Gate::Config {
                ensure!(
                    owner == (None, None, None)
                        && config::TESTS.contains(&test)
                        && report["test_executable"] == observed.artifact
                        && report["tests"]
                            .as_array()
                            .is_some_and(|tests| tests.iter().any(|t| t == test))
                        && Fingerprint::try_from(&report["executables_sha256"][observed.artifact])?
                            == observed.artifact_sha256,
                    "Wrong configuration test for {id}/{test}"
                );
            } else {
                let &((package, target, name), result) =
                    programs.get(test).context("No selected test")?;
                ensure!(
                    owner == (Some(package), Some(target), Some(name))
                        && result["artifact"] == observed.artifact
                        && Fingerprint::try_from(&result["artifact_sha256"])?
                            == observed.artifact_sha256,
                    "Different executable or libtest for {id}/{test}"
                );
            }
        }
        verified.push(item.id);
    }
    ensure!(
        expected.is_empty() && !verified.is_empty(),
        "Unobserved source responsibilities"
    );
    verified.sort_unstable();
    Ok(verified)
}

#[cfg(test)]
mod tests {
    use super::{claims, source_ids, Gate};
    use std::collections::BTreeSet;

    #[test]
    fn delivery_claims_cover_the_registered_inventory() {
        let all = Gate::ALL
            .into_iter()
            .flat_map(|gate| claims(gate).into_keys())
            .collect::<BTreeSet<_>>();
        assert_eq!(source_ids(), all);
    }
}
