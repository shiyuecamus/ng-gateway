//! Preserve all independent selector and compiler ownership rejections.
use super::{Queries, REGISTRY};
use crate::{
    architecture::{
        authored::native_review::{self, CargoCase},
        resource_policy,
    },
    verify::{
        cases::{self, Suite},
        discovery,
        release::inputs::REQUIRED,
    },
    workspace_root,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use proc_macro2::TokenStream;
use serde_json::{json, Value};
use std::{collections::BTreeMap, fs, path::Path};

/// R009. A multibyte comment and same-named invocation must leave only the intended owner.
#[test]
fn syntax_selection_survives_utf8_shifts_and_refuses_ambiguous_owners() -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let file = root.join("lib.rs");
    let registry = root.join("scopes.toml");
    fs::write(
        &registry,
        r#"[scopes.macros]
sources=[]
[[scopes.macros.targets]]
file="lib.rs"
checks=[{kind="expand_macro",symbol="impl_downcast",owner="driver"}]
"#,
    )?;
    let prefix =
        "// 位移 impl_downcast!(sync Driver);\nimpl_downcast!(sync Other);\nfn driver() { ";
    let call = "impl_downcast!(sync Driver);";
    fs::write(&file, format!("{prefix}{call}}}"))?;
    let result = discovery::registered(&root, &registry)?;
    assert_eq!(
        result["scopes"]["macros"]["files"][0]["queries"],
        json!([{"kind":"expand_macro",
        "span":{"start":prefix.len(),"end":prefix.len()+13}}])
    );
    for copies in [0, 2] {
        fs::write(&file, format!("{prefix}{}}}", call.repeat(copies)))?;
        let error = discovery::registered(&root, &registry).expect_err("ambiguous syntax");
        assert!(format!("{error:#}").contains("Missing or ambiguous"));
    }
    dir.close()?;
    Ok(())
}

/// R010. Every reviewed branch of the real CJ/T 188 record must retain its compiled owner.
#[test]
fn every_selected_call_checks_the_exact_span_and_crate_root() -> AnyhowResult<()> {
    let root = workspace_root()?;
    let inventory = discovery::registered(&root, &root.join(REGISTRY))?;
    let plan = Queries::select(&root, inventory)?;
    let path = Path::new("ng-gateway-protocols/cjt188/src/record.rs");
    let mut output = BTreeMap::new();
    let mut count = 0;
    let mut last = None;
    for ((name, index), call) in &plan.callees {
        let row = output
            .entry(name.as_path())
            .or_insert_with(|| vec![Value::Null; plan.queries[name].len()]);
        let query = &plan.queries[name][*index];
        let mut actual = json!({"span":query["span"],"kind":"resolved_call",
            "callee":{"kind":"function","crate_root":call.crate_root,"definition":call.definition}});
        if query["kind"] == "resolve_method" {
            let (owner, symbol) = call
                .definition
                .rsplit_once("::")
                .context("Missing method owner")?;
            actual = json!({"span":query["span"],"kind":"resolved_method",
                "crate_root":call.crate_root,"definition":owner,"name":symbol});
        }
        row[*index] = actual;
        if name == path {
            count += 1;
            last = Some(*index);
        }
    }
    ensure!(count > 2, "Lost repeated target cases");
    let last = last.context("No active record calls")?;
    let verify = |rows: &BTreeMap<&Path, Vec<Value>>| {
        plan.verify(
            &root,
            &rows
                .iter()
                .map(|(name, values)| (*name, values.as_slice()))
                .collect(),
        )
    };
    verify(&output)?;
    let gateway = Path::new("ng-gateway-core/src/gateway/mod.rs");
    let preparation = plan
        .callees
        .iter()
        .find_map(|((file, index), call)| {
            (file == gateway
                && call.definition == "engineering::service::EngineeringService::prepare")
                .then_some(*index)
        })
        .context("Missing engineering startup obligation")?;
    for (pointer, wrong) in [
        (
            "/callee/definition",
            json!("engineering::service::EngineeringService::new"),
        ),
        (
            "/callee/definition",
            json!("fixture::EngineeringService::prepare"),
        ),
        (
            "/callee/crate_root",
            json!(root.join("ng-gateway-app/src/lib.rs")),
        ),
    ] {
        let mut changed = output.clone();
        *changed.get_mut(gateway).context("Missing gateway")?[preparation]
            .pointer_mut(pointer)
            .context("Missing engineering fact")? = wrong;
        let error = verify(&changed).expect_err("wrong engineering startup binding");
        assert!(
            format!("{error:#}").contains("gateway/mod.rs:"),
            "{error:#}"
        );
    }
    // The catalog and the publication store both expose usage. A matching
    // method name or a correct reader at another site is insufficient.
    let mut catalog_reads = 0;
    for ((file, index), call) in &plan.callees {
        if !matches!(
            call.definition.as_str(),
            "ports::engineering_publication::EngineeringAssetReader::get"
                | "ports::engineering_publication::EngineeringAssetReader::usage"
        ) {
            continue;
        }
        catalog_reads += 1;
        for (pointer, wrong) in [
            (
                "/definition",
                json!("ports::engineering_publication::EngineeringPublicationReader"),
            ),
            (
                "/crate_root",
                json!(root.join("ng-gateway-repository/src/lib.rs")),
            ),
            ("/span/start", json!(0)),
        ] {
            let mut changed = output.clone();
            *changed
                .get_mut(file.as_path())
                .context("Missing asset obligation")?[*index]
                .pointer_mut(pointer)
                .context("Missing asset method")? = wrong;
            let error = verify(&changed).expect_err("wrong installed reader");
            assert!(
                format!("{error:#}").contains(&format!("{}:", file.display())),
                "{error:#}"
            );
        }
    }
    assert_eq!(catalog_reads, 3);
    for (pointer, value) in [
        ("/callee/crate_root", json!("shadow/src/lib.rs")),
        ("/span/start", json!(0)),
        ("/callee/kind", json!("closure")),
    ] {
        let mut changed = output.clone();
        *changed.get_mut(path).context("Missing target")?[last]
            .pointer_mut(pointer)
            .context("Missing fact")? = value;
        let error = verify(&changed).expect_err("shadowed definition");
        assert!(format!("{error:#}").contains("record.rs:"), "{error:#}");
    }
    Ok(())
}

/// The service and probe must receive the process witness and installed reader.
#[test]
fn engineering_startup_keeps_the_original_context_and_asset_reader() -> AnyhowResult<()> {
    let root = workspace_root()?;
    let plan = Queries::select(&root, discovery::registered(&root, &root.join(REGISTRY))?)?;
    let tokens = |text: &str| {
        text.parse::<TokenStream>()
            .map(|tree| tree.to_string())
            .map_err(|_| anyhow::anyhow!("Invalid engineering startup expression"))
    };
    let gateway = Path::new("ng-gateway-core/src/gateway/mod.rs");
    let service = Path::new("ng-gateway-core/src/engineering/service/mod.rs");
    let ingestion = Path::new("ng-gateway-core/src/engineering/service/ingestion.rs");
    let obligations = [
        (gateway, "engineering::service::EngineeringService::prepare", "EngineeringService::prepare(
            startup, settings.general.engineering.clone(), persistence.engineering_assets,
            persistence.engineering_capture, host_runtime.clone(),
            Arc::clone(&authentication) as Arc<dyn AuthenticationAuthority>, original_runtime.clone(),
        )"),
        (service, "ports::engineering_publication::EngineeringAssetReader::list", "asset_reader.list(EngineeringAssetQuotaLimits::MAX_ASSETS)"),
        (service, "engineering::validator::SchemaValidator::probe", "validator.probe(startup)"),
        (service, "ports::engineering_publication::EngineeringAssetReader::get", "self.asset_reader.get(digest)"),
        (ingestion, "ports::engineering_publication::EngineeringAssetReader::get", "self.asset_reader.get(source.digest)"),
        (ingestion, "ports::engineering_publication::EngineeringAssetReader::usage", "self.asset_reader.usage()"),
    ];
    let mut selected = BTreeMap::new();
    for ((file, index), call) in &plan.callees {
        if !obligations
            .iter()
            .any(|(_, owner, _)| call.definition == *owner)
        {
            continue;
        }
        let source = fs::read_to_string(root.join(file))?;
        let span = &plan.queries[file][*index]["span"];
        let start = usize::try_from(span["start"].as_u64().context("Missing start")?)?;
        let end = usize::try_from(span["end"].as_u64().context("Missing end")?)?;
        let expression = source.get(start..end).context("Invalid engineering span")?;
        let key = (file.as_path(), call.definition.as_str());
        ensure!(
            selected.insert(key, tokens(expression)?).is_none(),
            "Ambiguous engineering call {key:?}"
        );
    }
    for (file, owner, expected) in obligations {
        let actual = selected
            .remove(&(file, owner))
            .context("Missing engineering call")?;
        assert_eq!(
            actual,
            tokens(expected)?,
            "Unexpected binding for {owner} in {}",
            file.display()
        );
    }
    ensure!(selected.is_empty(), "Extra engineering calls {selected:?}");
    Ok(())
}

/// Device, action and point writes share generic methods. Matching a method
/// alone cannot prove that the original transaction receives the action rows.
/// The publication record must also use that transaction and its admission meter.
#[test]
fn staged_action_rows_reach_the_issuing_transaction() -> AnyhowResult<()> {
    let root = workspace_root()?;
    let plan = Queries::select(&root, discovery::registered(&root, &root.join(REGISTRY))?)?;
    let tokens = |text: &str| {
        text.parse::<TokenStream>()
            .map(|tree| tree.to_string())
            .map_err(|_| anyhow::anyhow!("Invalid selected Rust call"))
    };
    let mut selected = Vec::new();
    for ((file, index), call) in &plan.callees {
        if !file.starts_with("ng-gateway-repository/src") {
            continue;
        }
        let source = fs::read_to_string(root.join(file))?;
        let span = &plan.queries[file][*index]["span"];
        let start = usize::try_from(span["start"].as_u64().context("Missing start")?)?;
        let end = usize::try_from(span["end"].as_u64().context("Missing end")?)?;
        let expression = source.get(start..end).context("Invalid selected span")?;
        if call.definition == "engineering_publication::configuration::record" {
            ensure!(
                file == Path::new(
                    "ng-gateway-repository/src/commissioning/publication/commit/mod.rs"
                ) && call.crate_root == root.join("ng-gateway-repository/src/lib.rs"),
                "Wrong publication transaction owner"
            );
        }
        selected.push((call.definition.as_str(), tokens(expression)?));
    }
    for (owner, expression) in [
        ("channel_configuration::write_change::CommitChange::stage", "self.stage(&tx)"),
        ("persistence::topology::Batch::new", "Batch::new(transaction, statement_bytes, statement_work)"),
        ("channel_configuration::projection::Changes::write", "rows.write(&batch)"),
        ("persistence::topology::Members::write", "self.members.write(batch)"),
        ("persistence::topology::Batch::remove", "batch.remove(&self.removed, &self.removed_actions, &self.removed_devices)"),
        ("persistence::topology::Batch::update", r#"batch.update("action", self.edited_actions, Edit::<ActionModel>::active)"#),
        ("persistence::topology::Batch::insert", "batch.insert(self.actions.into_iter().map(IntoActiveModel::into_active_model).collect(),)"),
        ("engineering_publication::configuration::record", "configuration::record(tx, &project, &evidence, &input.publications)"),
        ("writer::WriteCommit::conclude", "commit.conclude(tx, staged)"),
    ] {
        let expected = (owner, tokens(expression)?);
        ensure!(selected.contains(&expected), "Missing action transaction obligation {expression}");
    }
    Ok(())
}

/// R090. Derive every obligation from portable sources, without a planning document.
#[test]
fn deliverable_inputs_cover_the_full_static_and_native_registries() -> AnyhowResult<()> {
    let root = workspace_root()?;
    for &name in REQUIRED {
        let path = root.join(name);
        ensure!(
            path.is_file()
                && path.canonicalize()? == path
                && !name.starts_with(".hermes/")
                && !name.ends_with(".md"),
            "Undeliverable release owner {name}"
        );
    }
    for (suite, expected) in [
        (
            Suite::Foundation,
            55 + resource_policy::mailbox_cases(&root)?.len(),
        ),
        (Suite::Lifecycle, 68),
        (Suite::Collection, 57),
        (Suite::Delivery, 52),
        (Suite::Contracts, cases::REQUIRED_CONTRACTS),
        (Suite::Schema, 9),
    ] {
        assert_eq!(cases::checked(suite)?.len(), expected);
    }
    let plan = Queries::select(&root, discovery::registered(&root, &root.join(REGISTRY))?)?;
    assert_eq!(plan.scopes.len(), 57);
    assert!(!plan
        .queries
        .contains_key(Path::new("ng-gateway-sdk/src/measurement.rs")));
    assert!(plan.queries.values().map(Vec::len).sum::<usize>() >= 617);
    assert!(plan.callees.len() >= 34);
    let name = Path::new("ng-gateway-protocols/cjt188/src/record.rs");
    let contents = fs::read_to_string(root.join(name))?;
    for method in ["quantity", "money"] {
        let mut actual = Vec::new();
        for (i, query) in plan.queries[name].iter().enumerate() {
            if query["kind"] == "resolve_call" {
                let start = usize::try_from(
                    query["span"]["start"]
                        .as_u64()
                        .context("Missing syntax start")?,
                )?;
                if contents[start..].starts_with(&format!("Field::{method}(")) {
                    actual.push(i);
                }
            }
        }
        let matched = plan
            .callees
            .iter()
            .filter_map(|((file, i), target)| {
                (file == name && target.definition == format!("record::Field::{method}"))
                    .then_some(*i)
            })
            .collect::<Vec<_>>();
        assert!(!actual.is_empty());
        assert_eq!(actual, matched);
    }
    // Account for each new behavior by its full Cargo identity before checking
    // the original registry. A library test is rooted at the crate entry point.
    let mut original = native_review::declarations(&root)?;
    for (package, target, source, case) in [
        (
            "ng-gateway-native",
            "worker_heap",
            "tests/worker_heap.rs",
            "process_heap_charges_live_growth_and_releases_only_owned_bytes",
        ),
        (
            "ng-gateway-bin",
            "iec_xsd",
            "tests/iec_xsd.rs",
            "worker_quota_refusal_precedes_any_schema_verdict",
        ),
        (
            "ng-gateway-core",
            "lib",
            "src/lib.rs",
            "southward::ingress::tests::native_driver::projection::native_projection_holds_only_private_updates_until_full_disposition",
        ),
        (
            "ng-gateway-core",
            "lib",
            "src/lib.rs",
            "southward::ingress::tests::native_gap_prevents_old_freshness_and_only_new_samples_restore_one_point",
        ),
        (
            "ng-gateway-native",
            "lib",
            "src/lib.rs",
            "sample_batch::collection_reception::permutation_is_paid_once_and_cannot_hide_a_duplicate",
        ),
        (
            "ng-gateway-native",
            "lib",
            "src/lib.rs",
            "collection::tests::no_offer_duplicate_or_masked_failure_releases_the_original_receipt",
        ),
    ] {
        let witness = CargoCase {
            package: package.to_owned(),
            target: target.to_owned(),
            source: Path::new(package).join(source),
            case: case.to_owned(),
        };
        assert!(
            original.remove(&witness),
            "Missing native behavior {witness:?}"
        );
    }
    assert_eq!(original.len(), 112);
    Ok(())
}
