//! Source selections must be independent of formatting, editorial text and unrelated functions.
use super::{syntax, Anchor, Kind, Resolution};
use crate::{verify::bindings, workspace_root};
use anyhow::{Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::path::Path;

#[test]
fn registered_sources_select_current_rust_and_the_engineering_workflow() -> AnyhowResult<()> {
    bindings::selection(&workspace_root()?)?;
    Ok(())
}

#[test]
fn value_ingress_needs_its_public_type_and_a_real_use() -> AnyhowResult<()> {
    let declaration = |text: &str| {
        syntax::select(
            "ng-gateway-models/src/value/mod.rs",
            text,
            &[("T03", Anchor::PublicEnum("NGValue"))],
        )
    };
    declaration("pub enum\nNGValue { Int(i128) }")?;
    for bad in [
        "// pub enum NGValue {\npub struct NGValue(i128);",
        "#[cfg(any())]\npub enum NGValue { Int(i128) }",
        "pub const EXAMPLE:&str = \"pub enum NGValue {\";",
        "mod nested {pub enum NGValue { Int(i128) }}",
        "enum NGValue { Int(i128) }",
    ] {
        assert!(declaration(bad).is_err(), "{bad}");
    }
    let codec = |text: &str| {
        syntax::select(
            "ng-gateway-sdk/src/southward/codec.rs",
            text,
            &[("T03", Anchor::ValueCodec)],
        )
    };
    let body="use model::NGValue as Datum; impl ValueCodec {pub fn logical_to_wire_value(value:&Datum) {value.validate_datatype(logical_dt);}}";
    let facts = codec(body)?;
    let input = facts
        .iter()
        .find(|fact| fact.kind == Kind::Path)
        .context("No selected value use")?;
    let span = input.span.context("Missing use span")?;
    assert_eq!(&body[span.start..span.end], "Datum");
    for bad in [
        body.replace("value.validate_datatype(logical_dt);", ""),
        body.replace("ValueCodec", "Other"),
        body.replace("pub fn", "#[cfg(test)] pub fn"),
    ] {
        assert!(codec(&bad).is_err());
    }
    let root = Path::new("/workspace");
    for (owner, position, accepted) in [
        ("ng-gateway-models", span.start, true),
        ("unrelated", span.start, false),
        ("ng-gateway-models", span.start + 1, false),
    ] {
        let raw = json!({"kind":"resolved_path","span":{"start":position,"end":span.end},
            "crate_root":root.join(owner).join("src/lib.rs"),"definition":"value::NGValue"});
        let resolution: Resolution = serde_json::from_value(raw)?;
        assert_eq!(
            resolution.observe(root, Path::new("/rust/core/src/lib.rs"), Kind::Path)? == *input,
            accepted
        );
    }
    Ok(())
}

#[test]
fn foundation_dispatch_preserves_scope_and_original_recheck() -> AnyhowResult<()> {
    let branch = |body: &str| {
        let source=format!("use qualification::run as qualify; impl Check {{fn run(self){{match self {{ Self::Foundation {{ recheck }} => {body} }} }} }}");
        syntax::select(
            "ng-gateway-xtask/src/verify/mod.rs",
            &source,
            &[("T57", Anchor::FoundationDispatch)],
        )
    };
    branch("crate::qualification::run(\nScope::Foundation, recheck\n)")?;
    branch("qualify(Scope::Foundation, recheck)")?;
    branch("{ qualification::run(Scope::Foundation, recheck) }")?;
    for wrong in [
        "recheck /* Self::Foundation { recheck } => qualification::run(Scope::Foundation, recheck) */",
        "qualify(Scope::Architecture, recheck)",
        "qualify(Scope::Foundation, !recheck)",
        "false",
        "unrelated(Scope::Foundation, recheck)"
    ] { assert!(branch(wrong).is_err(),"{wrong}"); }
    Ok(())
}

/// Independent named definitions for the portable CI fixture. Only byte offsets follow the source
/// selectors. No compiler result or gate writer is used to fill in a destination.
pub(crate) fn resolved_sites(root: &Path) -> AnyhowResult<Value> {
    let requests = bindings::selection(root)?.scope();
    let requests = requests["files"]
        .as_array()
        .context("Missing request files")?;
    let mut sites = json!({});
    for (file, owner, module, definitions) in [
        (
            "app/src/application/mod.rs",
            APP,
            "application",
            &[("type", APP, "application::Application")][..],
        ),
        (
            "app/src/application/process/mod.rs",
            APP,
            "application::process",
            &[
                ("method", APP, "build::ServiceState::initialize"),
                ("type", APP, "application::process::AppProcess"),
                ("method", APP, "application::process::AppProcess::supervise"),
            ],
        ),
        (
            "app/src/build.rs",
            APP,
            "build",
            &[
                ("call", WEB, "NGWebServer::new"),
                ("type", APP, "build::ServiceState"),
            ],
        ),
        (
            "bin/src/main.rs",
            "ng-gateway-bin/src/main.rs",
            "",
            &[
                ("call", APP, "application::Application::start"),
                ("call", RUNTIME, "execution::ProcessMemory::with_limits"),
                ("path", SDK, "sdk::SDK_BUILD_ID"),
                (
                    "path",
                    DOMAIN,
                    "lifecycle::host_build::HostBuildFingerprint",
                ),
            ],
        ),
        (
            "contracts/src/management/control/mod.rs",
            CONTRACTS,
            "management::control",
            &[("type", CONTRACTS, "management::control::ControlDetailView")],
        ),
        (
            "core/src/control/mod.rs",
            CORE,
            "control",
            &[(
                "method",
                DOMAIN,
                "ports::control_recovery::ControlRecoveryStore::recover_after_restart",
            )],
        ),
        (
            "core/src/control_runtime/mod.rs",
            CORE,
            "control_runtime",
            &[
                (
                    "method",
                    CORE,
                    "control_runtime::ControlRuntime::submit_resolved",
                ),
                ("call", SDK, "ingress::scalar::JsonScalar::new"),
            ],
        ),
        (
            "domain/src/lifecycle/host_build.rs",
            DOMAIN,
            "lifecycle::host_build",
            &[(
                "type",
                DOMAIN,
                "lifecycle::host_build::HostBuildFingerprint",
            )],
        ),
        (
            "models/src/control/runtime.rs",
            MODELS,
            "control::runtime",
            &[
                ("type", MODELS, "control::runtime::ActiveControl"),
                ("path", "core/src/lib.rs", "ops::drop::Drop"),
            ],
        ),
        (
            "models/src/lib.rs",
            MODELS,
            "",
            &[("type", MODELS, "value")],
        ),
        (
            "models/src/query.rs",
            MODELS,
            "query",
            &[("type", MODELS, "query::PageWindow")],
        ),
        (
            "models/src/value/mod.rs",
            MODELS,
            "value",
            &[("type", MODELS, "value::NGValue")],
        ),
        (
            "repository/src/control_operation/recovery.rs",
            STORE,
            "control_operation::recovery",
            &[
                (
                    "path",
                    DOMAIN,
                    "ports::control_recovery::ControlRecoveryStore",
                ),
                (
                    "type",
                    STORE,
                    "control_operation::recovery::SqliteControlRecovery",
                ),
            ],
        ),
        (
            "repository/src/installation.rs",
            STORE,
            "installation",
            &[("call", STORE, "persistence::installation::initialize")],
        ),
        (
            "repository/src/persistence/installation/mod.rs",
            STORE,
            "persistence::installation",
            &[("value", STORE, "persistence::installation::initialize")],
        ),
        (
            "runtime/src/admission/mod.rs",
            RUNTIME,
            "admission",
            &[("type", RUNTIME, "admission::ByteBudget")],
        ),
        (
            "sdk/src/southward/codec.rs",
            SDK,
            "southward::codec",
            &[
                ("path", MODELS, "value::NGValue"),
                ("method", MODELS, "value::NGValue::validate_datatype"),
            ],
        ),
        (
            "web/src/api/boot/control/mod.rs",
            WEB,
            "api::boot::control",
            &[
                (
                    "path",
                    WEB,
                    "api::boot::control::projection::ControlOperationResponse",
                ),
                (
                    "path",
                    WEB,
                    "api::boot::control::projection::ControlOperationResponse",
                ),
                ("path", WEB, "ManagementServices"),
                (
                    "method",
                    DOMAIN,
                    "ports::control_operations::ControlOperations::control_operation",
                ),
            ],
        ),
        (
            "web/src/extractors/query/mod.rs",
            WEB,
            "extractors::query",
            &[
                ("path", WEB, "extractors::query::Parameters"),
                ("path", CONTRACTS, "management::role::RolePageRequest"),
            ],
        ),
        (
            "web/src/lib.rs",
            WEB,
            "",
            &[
                ("type", WEB, "NGWebServer"),
                ("type", WEB, "ManagementServices"),
            ],
        ),
        (
            "xtask/src/architecture/authored/mod.rs",
            TOOL,
            "architecture::authored",
            &[("value", TOOL, "architecture::authored::check")],
        ),
        (
            "xtask/src/architecture/semantic_capture/mod.rs",
            TOOL,
            "architecture::semantic_capture",
            &[(
                "call",
                TOOL,
                "architecture::semantic_queries::Queries::select",
            )],
        ),
        (
            "xtask/src/verify/cases/mod.rs",
            TOOL,
            "verify::cases",
            &[
                ("path", TOOL, "verify::cases::Suite::Foundation"),
                ("call", TOOL, "verify::foundation::measure"),
            ],
        ),
        (
            "xtask/src/verify/contract_codegen/mod.rs",
            TOOL,
            "verify::contract_codegen",
            &[(
                "method",
                TOOL,
                "verify::contract_codegen::Generator::generate",
            )],
        ),
        (
            "xtask/src/verify/foundation.rs",
            TOOL,
            "verify::foundation",
            &[("value", TOOL, "verify::foundation::measure")],
        ),
        (
            "xtask/src/verify/mod.rs",
            TOOL,
            "verify",
            &[
                ("call", TOOL, "architecture::authored::check"),
                ("call", TOOL, "verify::qualification::run"),
                ("path", TOOL, "verify::qualification::Scope::Foundation"),
            ],
        ),
        (
            "xtask/src/verify/profiles.rs",
            TOOL,
            "verify::profiles",
            &[("value", TOOL, "verify::profiles::SELECTIONS")],
        ),
        (
            "xtask/src/verify/qualification/mod.rs",
            TOOL,
            "verify::qualification",
            &[("value", TOOL, "verify::qualification::run")],
        ),
    ] {
        let name = format!("ng-gateway-{file}");
        let request = requests
            .iter()
            .find(|row| row["file"] == name)
            .context("Unselected source")?;
        let mut items = vec![json!({"kind":"module","root":owner,"symbol":module,"span":null})];
        for (position, (kind, origin, symbol)) in definitions.iter().enumerate() {
            let span = &request["queries"][position + 1]["span"];
            items.push(json!({"kind":kind,"root":origin,"symbol":symbol,"span":span}));
        }
        sites[name] = Value::Array(items);
    }
    Ok(sites)
}

const APP: &str = "ng-gateway-app/src/lib.rs";
const WEB: &str = "ng-gateway-web/src/lib.rs";
const STORE: &str = "ng-gateway-repository/src/lib.rs";
const TOOL: &str = "ng-gateway-xtask/src/main.rs";
const DOMAIN: &str = "ng-gateway-domain/src/lib.rs";
const RUNTIME: &str = "ng-gateway-runtime/src/lib.rs";
const SDK: &str = "ng-gateway-sdk/src/lib.rs";
const MODELS: &str = "ng-gateway-models/src/lib.rs";
const CONTRACTS: &str = "ng-gateway-contracts/src/lib.rs";
const CORE: &str = "ng-gateway-core/src/lib.rs";
