//! Source selections must be independent of formatting, editorial text and unrelated functions.
use super::{syntax, Anchor, Fact, Kind, Resolution, Selection, Site};
use crate::{
    verify::{
        bindings,
        execution::{CommandSpec, RunContext},
    },
    workspace_root,
};
use anyhow::{Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{fs, path::Path, time::Duration};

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
        .map(|request| &request.expected)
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

/// Compile both successful and rejected branches together. The independent executable
/// observes actual arguments, call counts and propagation of an injected failure.
#[test]
fn dispatch_uses_the_selected_arguments_and_the_only_live_result() -> AnyhowResult<()> {
    let foundation = [
        ("qualify(Scope::Foundation, recheck)", true),
        ("(qualify((Scope::Foundation), (recheck)))", true),
        ("{ return qualify(Scope::Foundation, recheck); }", true),
        (
            "{ let outcome = qualify(Scope::Foundation, recheck); outcome }",
            true,
        ),
        (
            "{ let outcome = qualify(Scope::Foundation, recheck); return (outcome); }",
            true,
        ),
        ("qualify(Scope::Architecture, recheck)", false),
        ("qualify(Scope::Foundation, !recheck)", false),
        ("qualify(Scope::Foundation, false)", false),
        (
            "{ let recheck = false; qualify(Scope::Foundation, recheck) }",
            false,
        ),
        (
            "{ let _ = qualify(Scope::Foundation, recheck); Ok(19) }",
            false,
        ),
        (
            "{ let mut r = qualify(Scope::Foundation, recheck); r = Ok(19); r }",
            false,
        ),
        (
            "{ if false { qualify(Scope::Foundation, recheck) } else { Ok(19) } }",
            false,
        ),
        (
            "{ let _delayed = || qualify(Scope::Foundation, recheck); Ok(19) }",
            false,
        ),
    ];
    let system = [
        ("(Suite::Foundation, measure(root, dir, release, run)?)", true),
        ("{ ((Suite::Foundation), (measure(root, dir, release, run))?) }", true),
        ("{ let result = measure(root, dir, release, run)?; (Suite::Foundation, result) }", true),
        ("{ let result = measure(root, dir, release, run); (Suite::Foundation, result?) }", true),
        ("{ let pair = (Suite::Foundation, measure(root, dir, release, run)?); pair }", true),
        ("(Suite::Other, measure(root, dir, release, run)?)", false),
        ("{ let result = measure(root, dir, release, run)?; (Suite::Foundation, 41) }", false),
        ("(Suite::Foundation, measure(dir, root, release, run)?)", false),
        ("(Suite::Foundation, measure(root, dir, release, false)?)", false),
        ("(Suite::Foundation, measure(root, dir, release, run).unwrap_or(19))", false),
        ("{ measure(root, dir, release, run)?; (Suite::Foundation, measure(root, dir, release, run)?) }", false),
        ("{ let _old = measure(root, dir, release, run)?; (Suite::Foundation, 19) }", false),
        ("{ #[cfg(test)] let _ = measure(root, dir, release, run)?; (Suite::Foundation, 19) }", false),
        ("(Suite::Foundation, 19)", false),
    ];
    let mut program = String::new();
    let mut main = String::from("fn main() {");
    let mut differences = Vec::new();
    for (i, &(body, accepted)) in foundation.iter().enumerate() {
        let source = format!(
            r#"
            use super::{{Scope, qualify as run}};
            use self::run as qualify;
            pub enum Check {{ Foundation {{recheck:bool}} }}
            impl Check {{
                pub fn run(self) -> Result<u8,u8> {{
                    match self {{ Self::Foundation {{recheck}} => {body} }}
                }}
            }}"#
        );
        let selected = syntax::select(
            "ng-gateway-xtask/src/verify/mod.rs",
            &source,
            &[("T57", Anchor::FoundationDispatch)],
        );
        if selected.is_ok() != accepted {
            differences.push(format!("T57 {body}: {:?}", selected.err()));
        }
        program.push_str(&format!("mod f{i} {{ {source} }}\n"));
        if accepted {
            main.push_str(&format!(
                r#"
                for recheck in [true,false] {{
                    let result = f{i}::Check::Foundation{{recheck}}.run();
                    assert_eq!(result, if recheck {{Err(7)}} else {{Ok(19)}});
                    assert_eq!(CALLS.swap(0, Ordering::SeqCst), 1);
                }}"#
            ));
        }
    }
    for (i, &(body, accepted)) in system.iter().enumerate() {
        let source = format!(
            r#"
            use super::{{Gate, Suite, measure, complete_cases}};
            pub fn gate(gate:Gate, root:u8, dir:u8, release:u8, run:bool) -> Result<(Suite,u8),u8> {{
                complete_cases(match gate {{
                    Gate::Other => (Suite::Other, measure(root,dir,release,run)?),
                    Gate::System => {body},
                }})
            }}"#
        );
        let selected = syntax::select(
            "ng-gateway-xtask/src/verify/cases/mod.rs",
            &source,
            &[("T60", Anchor::SystemDispatch)],
        );
        if selected.is_ok() != accepted {
            differences.push(format!("T60 {body}: {:?}", selected.err()));
        }
        program.push_str(&format!("mod s{i} {{ {source} }}\n"));
        if accepted {
            main.push_str(&format!(
                r#"
                for fail in [true,false] {{
                    let result = s{i}::gate(Gate::System, 2, 3, 5, fail);
                    assert_eq!(result, if fail {{Err(11)}} else {{Ok((Suite::Foundation,23))}});
                    assert_eq!(CALLS.swap(0, Ordering::SeqCst), 1);
                }}"#
            ));
        }
    }
    program.push_str(
        r#"
        use std::sync::atomic::{AtomicUsize, Ordering};
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        enum Scope { Foundation, Architecture }
        enum Gate { System, Other }
        #[derive(Debug, PartialEq)] enum Suite { Foundation, Other }
        fn complete_cases(result:(Suite,u8)) -> Result<(Suite,u8),u8> {
            assert_eq!(CALLS.load(Ordering::SeqCst), 1);
            Ok(result)
        }
        fn qualify(scope:Scope, recheck:bool) -> Result<u8,u8> {
            assert!(matches!(scope, Scope::Foundation));
            CALLS.fetch_add(1, Ordering::SeqCst);
            if recheck {Err(7)} else {Ok(19)}
        }
        fn measure(root:u8,dir:u8,release:u8,fail:bool) -> Result<u8,u8> {
            assert_eq!([root,dir,release], [2,3,5]);
            CALLS.fetch_add(1, Ordering::SeqCst);
            if fail {Err(11)} else {Ok(23)}
        }
    "#,
    );
    program.push_str(&main);
    program.push('}');
    run_dispatch(&program)?;
    assert!(differences.is_empty(), "{differences:#?}");
    Ok(())
}

fn run_dispatch(program: &str) -> AnyhowResult<()> {
    let storage = tempfile::tempdir()?;
    let dir = storage.path().canonicalize()?;
    let run = RunContext::install()?;
    let binary = dir.join("dispatch");
    let mut compiler = CommandSpec::tool("rustc", &dir, Duration::from_secs(60))?;
    compiler.inherit(&["HOME", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN"]);
    compiler
        .command()
        .args(["--edition=2021", "--crate-name", "dispatch", "-", "-o"])
        .arg(&binary);
    compiler
        .run(&run, &dir.join("compile"), program.as_bytes())?
        .require_success()?;
    CommandSpec::new(&binary, &dir, Duration::from_secs(10))?
        .run(&run, &dir.join("execute"), &[])?
        .require_success()?;
    storage.close()?;
    Ok(())
}

/// Rust treats an identifier in a pattern as a constant or a fresh binding
/// depending on resolution, independently of its spelling.
#[test]
fn constants_are_not_recheck_bindings_and_imported_variants_are_routes() -> AnyhowResult<()> {
    let foundation = |pattern: &str| {
        format!(
            r#"
        use super::{{Scope, run}};
        const SKIP:bool=false;
        pub enum Check {{ Foundation {{recheck:bool}} }}
        impl Check {{
            pub fn run(self)->Result<u8,u8> {{
                match self {{
                    Self::Foundation {{recheck:{pattern}}} => run(Scope::Foundation, {pattern}),
                    _ => Ok(96)
                }}
            }}
        }}"#
        )
    };
    let imported = r#"
        use super::{Gate,Suite,measure,complete_cases};
        use Gate::System;
        pub fn gate(gate:Gate, root:u8,dir:u8,release:u8,run:bool)->Result<u8,u8> {
            complete_cases(match gate {
                System => (Suite::Foundation,measure(root,dir,release,run)?),
                Gate::Other => (Suite::Other,0),
            })
        }"#;
    let grouped = r#"
        use super::{Gate,Suite,measure,complete_cases,Gate::{Other,System}};
        pub fn gate(gate:Gate, root:u8,dir:u8,release:u8,run:bool)->Result<u8,u8> {
            complete_cases(match gate {
                Other => (Suite::Other,96),
                System => (Suite::Foundation,measure(root,dir,release,run)?),
            })
        }"#;
    let program = format!(
        r#"
        use std::sync::atomic::{{AtomicUsize, Ordering}};
        static CALLS:AtomicUsize=AtomicUsize::new(0);
        enum Gate {{ System, Other }}
        enum Suite {{ Foundation, Other }}
        enum Scope {{ Foundation }}
        fn run(_:Scope, flag:bool)->Result<u8,u8> {{
            CALLS.fetch_add(1,Ordering::SeqCst);
            if flag {{Err(7)}} else {{Ok(19)}}
        }}
        fn measure(a:u8,b:u8,c:u8,fail:bool)->Result<u8,u8> {{
            CALLS.fetch_add(1,Ordering::SeqCst);
            assert_eq!([a,b,c],[2,3,5]);
            if fail {{Err(11)}} else {{Ok(23)}}
        }}
        fn complete_cases((suite,value):(Suite,u8))->Result<u8,u8> {{
            assert!(matches!((suite,value),(Suite::Foundation,23)|(Suite::Other,96)));
            Ok(value)
        }}
        mod grouped {{ {grouped} }}
        mod wrong {{ {} }}
        mod renamed {{ {} }}
        mod system {{ {imported} }}
        fn main() {{
            for recheck in [true,false] {{
                let result = wrong::Check::Foundation{{recheck}}.run();
                assert_eq!(result, if recheck {{Ok(96)}} else {{Ok(19)}});
                assert_eq!(CALLS.swap(0,Ordering::SeqCst),usize::from(!recheck));
                assert_eq!(renamed::Check::Foundation{{recheck}}.run(),if recheck {{Err(7)}} else {{Ok(19)}});
                assert_eq!(CALLS.swap(0,Ordering::SeqCst),1);
                assert_eq!(grouped::gate(Gate::Other,2,3,5,recheck),Ok(96));
                assert_eq!(CALLS.swap(0,Ordering::SeqCst),0);
                assert_eq!(grouped::gate(Gate::System,2,3,5,recheck),if recheck {{Err(11)}} else {{Ok(23)}});
                assert_eq!(CALLS.swap(0,Ordering::SeqCst),1);
                assert_eq!(system::gate(Gate::System,2,3,5,recheck),if recheck {{Err(11)}} else {{Ok(23)}});
                assert_eq!(CALLS.swap(0,Ordering::SeqCst),1);
            }}
        }}"#,
        foundation("SKIP"),
        foundation("fresh")
    );
    run_dispatch(&program)?;
    let route = |source: &str| {
        syntax::select(
            "ng-gateway-xtask/src/verify/mod.rs",
            source,
            &[("T57", Anchor::FoundationDispatch)],
        )
    };
    route(&foundation("fresh"))?;
    let system = |source: &str| {
        syntax::select(
            "ng-gateway-xtask/src/verify/cases/mod.rs",
            source,
            &[("T60", Anchor::SystemDispatch)],
        )
    };
    let admitted = [
        route(&foundation("SKIP")).is_ok(),
        system(imported).is_ok(),
        system(&imported.replace("use Gate::System;", "")).is_ok(),
    ];
    assert_eq!(admitted, [false, true, false]);
    let resolved = system(grouped)?;
    for variant in ["Other", "System"] {
        let fact = resolved
            .iter()
            .find(|request| request.expected.symbol == format!("verify::bindings::Gate::{variant}"))
            .context("Missing Gate pattern resolution")?;
        let span = fact.expected.span.as_ref().context("Missing pattern")?;
        assert_eq!(grouped.get(span.start..span.end), Some(variant));
    }
    for altered in [
        grouped.replace("Other,System", "System"),
        grouped.replace("Other,System", "Other,Other,System"),
        grouped.replace("Other,System", "System as Other,Other as System"),
        grouped.replace("Other =>", "_ =>"),
        grouped.replace("Other =>", "mut Other =>"),
        grouped.replace("Other =>", "any @ Gate::Other =>"),
        grouped.replace("Gate::{Other,System}", "Gate::*"),
    ] {
        assert!(system(&altered).is_err(), "Unexpected route in {altered}");
    }
    Ok(())
}

#[test]
fn unreachable_dispatch_cannot_supply_the_selected_call() {
    let dead = "impl Check { fn run(self) -> Result<u8,u8> {
        let _dead = || match self { Self::Foundation { recheck } => qualification::run(Scope::Foundation, recheck) };
        Ok(0)
    }}";
    assert!(syntax::select(
        "ng-gateway-xtask/src/verify/mod.rs",
        dead,
        &[("T57", Anchor::FoundationDispatch)]
    )
    .is_err());
    let dead = "fn gate(gate: Gate, root:u8, dir:u8, release:u8, run:bool) -> Result<(Suite,u8),u8> {
        if false { let _ = match gate { Gate::System => (Suite::Foundation, measure(root, dir, release, run)?) }; }
        Ok((Suite::Other,0))
    }";
    assert!(syntax::select(
        "ng-gateway-xtask/src/verify/cases/mod.rs",
        dead,
        &[("T60", Anchor::SystemDispatch)]
    )
    .is_err());
}

#[test]
fn shared_source_queries_are_stable_across_unrelated_obligations() -> AnyhowResult<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    let path = "ng-gateway-contracts/src/management/control/mod.rs";
    fs::create_dir_all(root.join("ng-gateway-contracts/src/management/control"))?;
    fs::write(
        root.join(path),
        "pub struct ControlDetailView; pub struct Another;",
    )?;
    let shared = Site {
        path,
        anchor: Anchor::PublicStruct("ControlDetailView"),
    };
    let other = Site {
        path,
        anchor: Anchor::PublicStruct("Another"),
    };
    for sites in [
        [("T05", shared), ("other", other), ("T54", shared)],
        [("T54", shared), ("T05", shared), ("other", other)],
    ] {
        let selected = Selection::read(&root, sites.into_iter())?;
        let shared = &selected.files[path][1];
        assert_eq!(
            shared.roles,
            sites
                .iter()
                .map(|(id, _)| *id)
                .filter(|id| *id != "other")
                .collect::<Vec<_>>()
        );
        assert_eq!(
            selected.scope()["files"][0]["queries"],
            json!([
                {"kind":"module_contexts"},
                {"kind":"resolve_module_binding","name":"ControlDetailView"},
                {"kind":"resolve_module_binding","name":"Another"}
            ])
        );
    }
    Ok(())
}

#[test]
fn a_shared_position_cannot_authorize_two_different_targets() -> AnyhowResult<()> {
    let mut queries = Vec::new();
    let call = |root: &str, symbol: &str, end: usize| {
        serde_json::from_value::<Fact>(json!({"kind":"call","span":{"start":8,"end":end},
            "root":root,"symbol":symbol}))
    };
    call(TOOL, "verify::foundation::measure", 41)?.register("T60", &mut queries)?;
    call(TOOL, "verify::foundation::measure", 50)?.register("independent", &mut queries)?;
    for (root, name) in [
        (TOOL, "other::measure"),
        (WEB, "verify::foundation::measure"),
    ] {
        assert!(call(root, name, 41)?
            .register("foreign", &mut queries)
            .is_err());
    }
    assert_eq!(queries.len(), 2);
    assert_eq!(queries[0].roles, ["T60"]);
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
                ("call", TOOL, "verify::system::complete_cases"),
                ("path", TOOL, "verify::bindings::Gate::System"),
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
                ("local", TOOL, "recheck"),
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
            let mut fact = json!({"kind":kind,"root":origin,"symbol":symbol,"span":span});
            if *kind == "local" {
                fact["binding"] = request["queries"][position + 1]["binding"].clone();
            }
            items.push(fact);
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
