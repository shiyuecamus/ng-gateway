//! Compile the stable source responsibilities next to the commands that exercise them.
use super::{
    cases::{registered, Case, CaseState},
    config, coordinates,
    evidence::Fingerprint,
    gateway::driver,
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
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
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
    definition: Site<'static>,
    caller: Site<'static>,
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
                &["deployed_configuration_rejects_an_external_schema_program"],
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

#[derive(Default, Serialize)]
pub(super) struct Observations<'a> {
    pub(super) items: Vec<SourceItem<'a>>,
    pub(super) missing: Vec<String>,
}

/// The producer retains the difference between no execution and a failed execution.
/// Omission is distinct from a field explicitly set to null.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SourceItem<'a> {
    id: &'a str,
    owner: &'a str,
    #[serde(borrow)]
    definition: Site<'a>,
    #[serde(borrow)]
    caller: Site<'a>,
    retired_paths: Vec<&'a str>,
    #[serde(borrow)]
    migrated_callers: Vec<Site<'a>>,
    #[serde(borrow)]
    scenarios: Vec<Scenario<'a>>,
}

fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    input: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(input).map(Some)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Scenario<'a> {
    scenario: &'a str,
    state: CaseState,
    #[serde(
        default,
        borrow,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    artifact: Option<&'a str>,
    #[serde(
        default,
        borrow,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    artifact_sha256: Option<&'a str>,
    #[serde(
        default,
        borrow,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    package: Option<&'a str>,
    #[serde(
        default,
        borrow,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    target: Option<&'a str>,
    #[serde(
        default,
        borrow,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    name: Option<&'a str>,
}

pub(super) fn observations<'a>(
    gate: Gate,
    observed: impl Fn(&str) -> Option<Observation<'a>>,
) -> AnyhowResult<Observations<'a>> {
    let mut result = Observations::default();
    for (item, required) in assigned(gate) {
        let mut scenarios = Vec::with_capacity(required.len());
        for &name in required {
            let run = observed(name);
            if !run.as_ref().is_some_and(|v| {
                v.state == CaseState::Passed
                    && is_sha256(v.sha256)
                    && !v.artifact.as_os_str().is_empty()
            }) {
                result.missing.push(format!("{}/{name}", item.id));
            }
            let observed = run.as_ref();
            let case = observed.and_then(|value| value.case);
            if observed.is_some() {
                ensure!(
                    match case {
                        Some(case) => gate != Gate::Config && case.id == name,
                        None => gate == Gate::Config,
                    },
                    "Wrong executable declaration for {name}"
                );
            }
            scenarios.push(Scenario {
                scenario: name,
                state: observed.map_or(CaseState::Missing, |value| value.state),
                artifact: observed
                    .map(|value| {
                        value
                            .artifact
                            .to_str()
                            .context("Non-UTF-8 scenario artifact")
                    })
                    .transpose()?,
                artifact_sha256: observed.map(|value| value.sha256),
                package: case.map(|c| c.package),
                target: case.map(|c| c.target),
                name: case.map(|c| c.name),
            });
        }
        result.items.push(SourceItem {
            id: item.id,
            owner: item.owner,
            definition: item.definition,
            caller: item.caller,
            retired_paths: item.retired.to_vec(),
            migrated_callers: item.migrated.then_some(item.caller).into_iter().collect(),
            scenarios,
        });
    }
    ensure!(
        !result.items.is_empty(),
        "No source items assigned to {}",
        gate.name()
    );
    Ok(result)
}

/// Only the exact libtest declaration and executable are eligible for a source claim.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MeasuredCase<'a> {
    id: &'a str,
    package: &'a str,
    target: &'a str,
    source: &'a str,
    name: &'a str,
    #[serde(
        default,
        borrow,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    invariant: Option<&'a str>,
    #[serde(
        default,
        borrow,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    groups: Option<Vec<&'a str>>,
    state: CaseState,
    artifact: &'a str,
    #[serde(borrow)]
    artifact_sha256: Fingerprint<'a>,
}

#[derive(Deserialize)]
struct Foundation<'a> {
    suite: &'a str,
    scope: &'a str,
    selected_profile: &'a str,
    passed: usize,
    #[serde(borrow)]
    cases: Vec<MeasuredCase<'a>>,
    #[serde(borrow)]
    source_items: Vec<SourceItem<'a>>,
    missing_source_scenarios: Vec<&'a str>,
}

#[derive(Deserialize)]
struct Configuration<'a> {
    suite: &'a str,
    scope: &'a str,
    coverage: &'a str,
    remaining: Vec<&'a str>,
    tests: Vec<&'a str>,
    test_executable: &'a str,
    #[serde(borrow)]
    executables_sha256: BTreeMap<&'a str, Fingerprint<'a>>,
    #[serde(borrow)]
    source_items: Vec<SourceItem<'a>>,
    missing_source_scenarios: Vec<&'a str>,
}

#[derive(Deserialize)]
struct Performance<'a> {
    schema_version: u32,
    suite: &'a str,
    scope: &'a str,
    profile: &'a str,
    domain: &'a str,
    #[serde(borrow)]
    source_items: Vec<SourceItem<'a>>,
}

/// Keep the original JSON grammar at the report boundary. Serde also
/// accepts structs as positional arrays and unit variants as null maps.
/// Only the closed, independently verified columns have a canonical form.
/// The rest of the suite has its own reader and must remain intact.
fn canonical_rows<T: Serialize>(report: &Value, field: &str, rows: &[T]) -> AnyhowResult<()> {
    let originals = report
        .as_object()
        .and_then(|object| object.get(field))
        .and_then(Value::as_array)
        .context("Missing ordered evidence records")?;
    ensure!(
        rows.len() == originals.len(),
        "Mismatched evidence record count"
    );
    for (row, original) in rows.iter().zip(originals) {
        ensure!(
            original.is_object() && serde_json::to_value(row)? == *original,
            "Noncanonical {field} record"
        );
    }
    Ok(())
}

/// Claims are derived once from the selected suite's fully checked observations.
#[derive(Default)]
pub(super) struct Verified<'a> {
    pub(super) sources: Vec<&'static str>,
    pub(super) invariants: BTreeSet<&'a str>,
}

pub(super) fn confirm(gate: Gate, report: &Value) -> AnyhowResult<Verified<'_>> {
    let mut verified = Verified::default();
    if matches!(gate, Gate::Architecture | Gate::Audit) {
        // The independent semantic selection and both HIR receipts own these gates.
        verified.sources = assigned(gate.owner()).map(|(item, _)| item.id).collect();
        verified.sources.sort_unstable();
        return Ok(verified);
    }
    let mut programs = BTreeMap::new();
    let rows = if let Some(suite) = coordinates::suite(gate) {
        let receipt = Foundation::deserialize(report)?;
        let cases = registered(suite);
        ensure!(
            receipt.suite == "foundation"
                && receipt.scope == gate.scope()
                && receipt.selected_profile == "release"
                && receipt.missing_source_scenarios.is_empty()
                && receipt.passed == cases.len()
                && receipt.cases.len() == cases.len(),
            "Incomplete or foreign foundation suite"
        );
        canonical_rows(report, "cases", &receipt.cases)?;
        for (case, row) in cases.into_iter().zip(receipt.cases) {
            ensure!(
                row.id == case.id
                    && row.package == case.package
                    && row.target == case.target
                    && row.name == case.name
                    && row.source == case.source
                    && row.invariant == case.invariant
                    && row.groups.as_deref() == (!case.groups.is_empty()).then_some(case.groups)
                    && row.state == CaseState::Passed
                    && !row.artifact.is_empty(),
                "Unverified selected test {}",
                case.id
            );
            if gate == Gate::System {
                verified.invariants.extend(row.invariant);
            }
            let owner = (Some(row.package), Some(row.target), Some(row.name));
            ensure!(
                programs
                    .insert(row.id, (row.artifact, row.artifact_sha256, owner))
                    .is_none(),
                "Repeated source case"
            );
        }
        receipt.source_items
    } else if gate == Gate::Config {
        let receipt = Configuration::deserialize(report)?;
        ensure!(
            receipt.suite == "foundation"
                && receipt.scope == gate.scope()
                && receipt.coverage == "complete"
                && receipt.remaining.is_empty()
                && receipt.missing_source_scenarios.is_empty()
                && !receipt.test_executable.is_empty()
                && receipt.tests.len() == config::TESTS.len()
                && receipt.tests.iter().copied().collect::<BTreeSet<_>>()
                    == BTreeSet::from(config::TESTS),
            "Incomplete or substituted deployment tests"
        );
        let digest = *receipt
            .executables_sha256
            .get(receipt.test_executable)
            .context("Missing configuration test executable")?;
        for id in receipt.tests {
            programs.insert(id, (receipt.test_executable, digest, (None, None, None)));
        }
        receipt.source_items
    } else {
        let receipt = Performance::deserialize(report)?;
        ensure!(
            gate == Gate::Performance
                && receipt.suite == "gateway"
                && receipt.domain == "foundation"
                && receipt.schema_version == driver::SCHEMA_VERSION
                && receipt.scope == gate.scope()
                && receipt.profile == "release",
            "Unbound performance suite"
        );
        receipt.source_items
    };
    canonical_rows(report, "source_items", &rows)?;
    let mut expected = assigned(gate)
        .map(|(item, required)| (item.id, (item, required)))
        .collect::<BTreeMap<_, _>>();
    for row in rows {
        let id = row.id;
        let (item, required) = expected
            .remove(id)
            .context("Repeated or foreign source ID")?;
        ensure!(
            row.owner == item.owner
                && row.definition == item.definition
                && row.caller == item.caller
                && row.retired_paths == item.retired
                && row.migrated_callers == item.migrated.then_some(item.caller).as_slice()
                && row.scenarios.len() == required.len(),
            "Substituted source responsibility {id}"
        );
        for (observed, &test) in row.scenarios.iter().zip(required) {
            let &(path, sha, owner) = programs.get(test).context("No selected test")?;
            ensure!(
                observed.state == CaseState::Passed
                    && observed.scenario == test
                    && observed.artifact == Some(path)
                    && observed.artifact_sha256 == Some(sha.into())
                    && (observed.package, observed.target, observed.name) == owner,
                "Missing or substituted source scenario {id}/{test}"
            );
        }
        verified.sources.push(item.id);
    }
    ensure!(
        expected.is_empty() && !verified.sources.is_empty(),
        "Unobserved source responsibilities"
    );
    verified.sources.sort_unstable();
    Ok(verified)
}

#[cfg(test)]
mod tests {
    use super::{claims, source_ids, Gate};
    use crate::verify::cases::Suite;
    use std::collections::BTreeSet;

    #[test]
    fn audited_members_keep_their_independent_responsibilities() {
        let gates: &[(Gate, &[&str])] = &[
            (Gate::Architecture, &["T09", "T57", "T58", "T65"]),
            (Gate::Audit, &["T09", "T57", "T58", "T65"]),
            (
                Gate::Contracts,
                &[
                    "T03", "T05", "T06", "T07", "T08", "T32", "T54", "T57", "T65",
                ],
            ),
            (Gate::Config, &["T10", "T16", "T57", "T59"]),
            (Gate::Schema, &["T06", "T08", "T19", "T50", "T57", "T60"]),
            (
                Gate::System,
                &[
                    "T04", "T06", "T10", "T11", "T14", "T16", "T19", "T32", "T50", "T57", "T59",
                    "T60",
                ],
            ),
            (Gate::Performance, &["T57", "T59"]),
        ];
        for &(gate, ids) in gates {
            assert!(claims(gate).into_keys().eq(ids.iter().copied()), "{gate:?}");
        }
        let rules = BTreeSet::from([
            "AR001", "AR002", "AR003", "AR004", "AR005", "AR006", "AR007", "AR008", "AR009",
            "CT001", "CT002", "CT003", "CT004", "CT005", "CT006", "CT007", "CT008", "FD002",
            "FD003", "FD004", "FD005", "FD006", "FD007", "RS001", "RS002", "RS003", "RS004",
            "RS005", "RS006", "RS007", "RS008",
        ]);
        assert_eq!(super::RULES.iter().copied().collect::<BTreeSet<_>>(), rules);
        assert_eq!(super::RULES.len(), rules.len());
        let cases = super::registered(Suite::Foundation);
        let witnesses = [
            ("INV01", "batch-rejection"),
            ("INV02", "retired-delivery-ack"),
            ("INV03", "repeated-observation-time"),
            ("INV04", "native-sql-argument-retirement"),
            ("INV05", "physical-claim-transaction"),
            ("INV06", "alarm-transaction-retry"),
            ("INV07", "topology-clear-parent-scope-and-owner"),
            ("INV08", "mutable-replacement-denies-before-copy"),
            ("INV09", "startup-constructor-retirement"),
            ("INV10", "northward-owned-sender-replacement"),
            ("INV11", "retired-architecture-commands"),
            ("INV12", "web-tls-managed-der-owning-reload"),
            ("INV13", "iec104-kernel-independent-apci-vectors"),
            ("INV14", "app-delete-rollback-cause"),
            ("INV15", "control-registry-closes-admission"),
        ];
        assert_eq!(
            cases
                .iter()
                .filter_map(|case| case.invariant)
                .collect::<BTreeSet<_>>(),
            witnesses.iter().map(|(invariant, _)| *invariant).collect()
        );
        for (invariant, case) in witnesses {
            assert!(
                cases
                    .iter()
                    .any(|entry| entry.id == case && entry.invariant == Some(invariant)),
                "{invariant}/{case}"
            );
        }
    }

    #[test]
    fn delivery_claims_cover_the_registered_inventory() {
        let all = Gate::ALL
            .into_iter()
            .flat_map(|gate| claims(gate).into_keys())
            .collect::<BTreeSet<_>>();
        assert_eq!(source_ids(), all);
    }
}
