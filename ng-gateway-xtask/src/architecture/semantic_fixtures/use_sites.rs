//! Verify compiled use sites in both library contexts and an independent consumer crate.
use super::{cases, one, rows, text, Fixture};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{collections::BTreeSet, path::Path};

const OWNER: &str = "owner/src/lib.rs";
const CONSUMER: &str = "consumer/src/lib.rs";
const POSITIVE: &str = "consumer/src/positive.rs";
const NEGATIVE: &str = "consumer/src/negative.rs";

const BEHAVIORS: [&str; 12] = [
    "positive::tests::exported_macro_retains_its_defining_crate",
    "positive::tests::projections_keep_their_owning_trait_and_impl_bindings",
    "positive::tests::attributed_projections_use_compiled_generic_bindings",
    "positive::generated_tests::separate_module_is_allowed",
    "negative::tests::conditional_source_still_compiles",
    "negative::tests::attributed_and_derived_bodies_switch_in_the_test_target",
    "negative::tests::a_nested_macro_keeps_the_original_type_binding",
    "positive::tests::nested_record_uses_alias",
    "negative::tests::nested_record_uses_enum",
    "positive::tests::attributed_macro_uses_short_variant",
    "negative::tests::attributed_macro_uses_qualified_variant",
    "an_external_test_uses_the_default_library_body_and_exported_macro",
];

fn negative(f: &Fixture<'_>, findings: &[Value], test: bool) -> AnyhowResult<()> {
    let source = f.source(NEGATIVE)?;
    let mut actual = Vec::new();
    let mut advised = false;
    let mut nominal = false;
    for row in findings {
        let selected = text(&source, &row["span"])?;
        actual.push((
            row["rule"].as_str().context("No rule")?,
            selected,
            row["expected_name"].as_str(),
        ));
        advised |= row["import"]["path"] == "tokio::time";
        if selected == "path_owner::backend::Packet::Receipt" {
            ensure!(
                row["definition"]
                    == json!({"crate_root":f.workspace.join(OWNER),"definition":"backend::Packet::Receipt"}),
                "Wrong original variant definition"
            );
            nominal = true;
        }
    }
    ensure!(advised && nominal, "Missing import advice or enum variant");
    for (kind, token, count) in [
        ("qualified_type", "Projection::Item", Some(3)),
        ("qualified_type", "path_owner::backend::Builder", Some(4)),
        (
            "qualified_type",
            "anyhow::Result<path_owner::backend::Builder>",
            None,
        ),
        (
            "qualified_call_or_value",
            "path_owner::backend::Builder::begin",
            None,
        ),
        (
            "qualified_call_or_value",
            "path_owner::backend::Packet::Receipt",
            None,
        ),
        ("qualified_call_or_value", "tokio::time::sleep", None),
        ("expanded_test_configuration", "selects_test!()", None),
        (
            "expanded_test_configuration",
            "#[test_body]\npub struct Attribute;",
            None,
        ),
        ("expanded_test_configuration", "#[derive(TestBody)]", None),
    ] {
        let observed = actual
            .iter()
            .filter(|row| **row == (kind, token, None))
            .count();
        ensure!(
            observed > 0 && count.is_none_or(|expected| observed == expected),
            "Wrong multiplicity at {token}"
        );
    }
    for (name, expected) in [
        ("Result as IoResult", "StdResult"),
        ("ErrorKind as StdIoErrorKind", "StdErrorKind"),
        ("anyhow::Result as ContextResult", "AnyhowResult"),
        ("IoResult<()>", "StdResult"),
        ("StdIoErrorKind", "StdErrorKind"),
        ("ContextResult<Option<StdIoErrorKind>>", "AnyhowResult"),
    ] {
        ensure!(
            actual.contains(&("standard_error_alias", name, Some(expected))),
            "Missing alias finding for {name}"
        );
    }
    for path in ["std::io::ErrorKind::Other", "std::io::ErrorKind::TimedOut"] {
        ensure!(
            actual.contains(&("qualified_call_or_value", path, None)) == test,
            "Incorrect cfg(test) for {path}"
        );
    }
    Ok(())
}

pub(super) fn verify(f: &Fixture<'_>) -> AnyhowResult<()> {
    f.compile("check", &["--workspace", "--all-targets"])?;
    for name in BEHAVIORS {
        let mut args = vec!["-p", "path_consumer"];
        if name == "an_external_test_uses_the_default_library_body_and_exported_macro" {
            args.extend(["--test", "default_library"]);
        } else {
            args.push("--lib");
        }
        args.extend([name, "--", "--exact"]);
        ensure!(
            cases::passed(&f.compile("test", &args)?, name),
            "Unverified use-site behavior {name}"
        );
    }
    for test in [false, true] {
        let report = f.query(
            json!({"all_targets":test,"test_cfg":test,"files":[
                {"file":OWNER,"queries":[{"kind":"crate_rust_use_sites"}]},
                {"file":CONSUMER,"queries":[{"kind":"crate_rust_use_sites"}]},
                {"file":POSITIVE,"queries":[{"kind":"resolve_module_binding","name":"Builder"},
                    {"kind":"resolve_module_binding","name":"TokioRuntimeBuilder"}]}
            ]}),
            None,
        )?;
        ensure!(
            report["test_cfg"] == test && report["all_targets"] == test,
            "Wrong use-site context"
        );
        let files = rows(&report, "files")?;
        let mut pending = BTreeSet::from([OWNER, CONSUMER, POSITIVE, NEGATIVE]);
        for (response, file) in files[..2].iter().zip([OWNER, CONSUMER]) {
            let found = one(response, "results")?;
            let krate = one(found, "crates")?;
            ensure!(
                found["kind"] == "crate_rust_use_sites"
                    && krate["crate_root"] == json!(f.workspace.join(file))
                    && rows(krate, "cfg_flags")?.contains(&json!("test")) == test,
                "Incorrect library context"
            );
            for module in rows(krate, "modules")? {
                let path = Path::new(module["file"].as_str().context("No module")?)
                    .strip_prefix(&f.workspace)?
                    .to_str()
                    .context("Invalid module")?;
                ensure!(
                    pending.remove(path),
                    "Repeated or unexpected module: {path}"
                );
                let findings = rows(module, "findings")?;
                if path == NEGATIVE {
                    negative(f, findings, test)?;
                } else {
                    ensure!(findings.is_empty(), "False use-site finding in {path}");
                }
            }
        }
        ensure!(pending.is_empty(), "Missing use-site modules");
        let mut names = BTreeSet::new();
        for row in rows(&files[2], "results")? {
            let name = row["name"].as_str().context("Missing builder name")?;
            let mut types = rows(one(row, "contexts")?, "bindings")?
                .iter()
                .filter(|entry| entry["namespace"] == "type");
            let item = types.next().context("Missing type binding")?;
            ensure!(
                types.next().is_none() && names.insert(name),
                "Ambiguous builder owner"
            );
            let root = Path::new(
                item["crate_root"]
                    .as_str()
                    .context("Missing builder root")?,
            );
            let definition = item["definition"]
                .as_str()
                .context("Missing builder definition")?;
            match name {
                "Builder" => ensure!(
                    root == f.workspace.join(OWNER) && definition == "backend::Builder",
                    "Wrong local builder identity"
                ),
                "TokioRuntimeBuilder" => ensure!(
                    root.iter().any(|part| part == "tokio-1.53.3")
                        && definition.ends_with("::Builder"),
                    "Wrong external builder identity"
                ),
                _ => anyhow::bail!("Unregistered builder {name}"),
            }
        }
    }
    Ok(())
}
