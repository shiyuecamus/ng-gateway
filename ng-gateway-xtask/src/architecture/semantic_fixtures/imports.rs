//! Compile both sides of alias removal and validate exact import origins in every context.
use super::{one, rows, token, Fixture, Query};
use crate::{architecture::semantic_receipt::Span, verify::evidence::decode};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

fn relative<'a>(fixture: &Fixture<'_>, value: &'a Value) -> AnyhowResult<&'a str> {
    Path::new(value.as_str().context("Missing crate path")?)
        .strip_prefix(&fixture.workspace)?
        .to_str()
        .context("Invalid crate path")
}

#[derive(Deserialize)]
struct ContextOptions<'a> {
    #[serde(borrow)]
    cfg_flags: Vec<&'a str>,
    #[serde(borrow)]
    cfg_values: BTreeMap<&'a str, Vec<&'a str>>,
}

pub(super) fn origins(fixture: &Fixture<'_>) -> AnyhowResult<()> {
    let expected = fixture.expected()?;
    let metadata: Value = decode(
        fixture
            .compile("metadata", &["--no-deps", "--format-version=1"])?
            .as_bytes(),
    )?;
    let mut targets = BTreeMap::new();
    for package in rows(&metadata, "packages")? {
        for target in rows(package, "targets")? {
            let name = relative(fixture, &target["src_path"])?;
            ensure!(
                targets.insert(name, &target["kind"]).is_none(),
                "Duplicate fixture target {name}"
            );
        }
    }
    ensure!(
        json!(targets) == expected["cargo_targets"],
        "Wrong import context targets"
    );
    for (mode, test, features) in [
        ("normal", false, json!([])),
        ("harness", true, json!([])),
        ("alternate_harness", true, json!(["alternate"])),
    ] {
        if test {
            let mut args = vec!["--all-targets"];
            if mode == "alternate_harness" {
                args.extend(["--features", "alternate"]);
            }
            fixture.compile("test", &args)?;
        } else {
            fixture.compile("check", &["--lib"])?;
        }
        let files: Vec<_> = expected[mode]
            .as_object()
            .context("No expected origins")?
            .keys()
            .map(|file| json!({"file":file,"queries":[{"kind":"authored_import_globs"}]}))
            .collect();
        let report = fixture.query(
            json!({"all_targets":test,"test_cfg":test,"features":features,"files":files}),
            None,
        )?;
        ensure!(
            report["test_cfg"] == test && report["features"] == features,
            "Wrong Cargo cfg for {mode}"
        );
        let selected = Vec::<&str>::deserialize(&features)?;
        let mut observed = json!({});
        for response in rows(&report, "files")? {
            let name = response["file"].as_str().context("No glob source")?;
            let source = fixture.source(name)?;
            let result = one(response, "results")?;
            ensure!(
                result["kind"] == "authored_import_globs",
                "Unexpected glob observation"
            );
            let mut contexts = BTreeMap::new();
            for context in rows(result, "contexts")? {
                let owner = relative(fixture, &context["crate_root"])?;
                let kind = targets.get(owner).context("Unknown compiler context")?;
                if !test && **kind == json!(["test"]) {
                    continue;
                }
                let options = ContextOptions::deserialize(context)?;
                let configured = options
                    .cfg_values
                    .get("feature")
                    .map_or(&[][..], Vec::as_slice);
                ensure!(
                    options.cfg_flags.contains(&"test") == test && configured == selected,
                    "Wrong feature or test mode for import {owner}"
                );
                for glob in rows(context, "globs")? {
                    let span = Span::deserialize(&glob["span"])?;
                    ensure!(
                        source.get(span.start..span.end) == Some("*"),
                        "Wrong star position in {name}"
                    );
                }
                ensure!(
                    contexts.insert(owner, &context["globs"]).is_none(),
                    "Duplicate import scope"
                );
            }
            observed[name] = json!(contexts);
        }
        ensure!(
            observed == expected[mode],
            "Unexpected import origin set for {mode}"
        );
    }
    fixture.query(json!({"files":[{"file":"src/test_helpers.rs","queries":[{"kind":"authored_import_globs"}]}]}),
        Some("no module in the selected Cargo graph"))?;
    let result = fixture.results(
        "src/lib.rs",
        vec![token(
            &fixture.source("src/lib.rs")?,
            "use_numbers",
            Query::ExpandMacro,
        )?],
    )?;
    let expansion = one(&result[0], "expansions")?;
    let import = one(expansion, "imports")?;
    let glob = one(import, "globs")?;
    let first = glob["span"]["start"].as_u64().context("No expanded star")?;
    let last = glob["span"]["end"]
        .as_u64()
        .context("No expanded star end")?;
    ensure!(
        expansion["definition"] == "generated_imports::use_numbers"
            && relative(fixture, &expansion["definition_source"]["path"])? == "src/lib.rs"
            && import["visibility"].is_null()
            && import["block_scoped"] == false
            && first.checked_add(1) == Some(last)
            && import["span"]["start"].as_u64().is_some_and(|n| n <= first)
            && import["span"]["end"].as_u64().is_some_and(|n| n >= last),
        "Wrong macro-generated import"
    );
    Ok(())
}

pub(super) fn aliases(fixture: &Fixture<'_>) -> AnyhowResult<()> {
    ensure!(
        fixture.compile("test", &["--lib"])?.contains("1 passed"),
        "Missing alias control"
    );
    let expected = fixture.expected()?;
    let path = "src/lib.rs";
    let original = fixture.source(path)?;
    let mut probes = expected["bindings"]
        .as_object()
        .context("Missing expected aliases")?
        .keys()
        .map(|name| json!({"kind":"resolve_module_binding","name":name}))
        .collect::<Vec<_>>();
    probes.push(token(
        &original,
        "value.normalized()",
        Query::ResolveMethod,
    )?);
    let mut observations = fixture.results(path, probes)?;
    let method = observations.pop().context("Missing extension method")?;
    let mut actual = BTreeMap::new();
    for row in &observations {
        let name = row["name"].as_str().context("Missing alias")?;
        let mut matches = rows(one(row, "contexts")?, "bindings")?
            .iter()
            .filter(|b| b["namespace"] == "type");
        let item = matches.next().context("Missing type namespace")?;
        ensure!(
            matches.next().is_none() && actual.insert(name, &item["definition"]).is_none(),
            "Ambiguous type alias"
        );
    }
    ensure!(
        json!(actual) == expected["bindings"]
            && method["owner"] == "trait"
            && method["definition"] == expected["method"],
        "Binding or trait method identity changed"
    );
    for (edited, diagnostic, text) in [
        (
            original.replace("    extension::Normalize as _,\n", ""),
            "needs_underscore",
            "value.normalized()",
        ),
        (
            original
                .replace(" as BlockingHandle", "")
                .replace("BlockingHandle", "Handle"),
            "has_namespace_collision",
            "Handle",
        ),
        (
            original.replace("value.normalized()", "value.min(10)"),
            "unused_underscore",
            "extension::Normalize as _",
        ),
    ] {
        ensure!(edited != original, "Ineffective alias edit");
        fs::write(fixture.workspace.join(path), edited)?;
        fixture.rejected(
            &[
                "rustc",
                "--locked",
                "--offline",
                "--lib",
                "--message-format=json",
                "--",
                "-D",
                "unused-imports",
            ],
            path,
            expected[diagnostic]
                .as_str()
                .context("Missing compiler error")?,
            text,
        )?;
    }
    let edited = original
        .replace(" as I,", ",")
        .replace("-> I {", "-> Item {")
        .replace("\n    I\n", "\n    Item\n");
    ensure!(edited != original, "Missing mechanical alias edit");
    fs::write(fixture.workspace.join(path), edited)?;
    ensure!(
        fixture.compile("test", &["--lib"])?.contains("1 passed"),
        "Mechanical alias removal changed behavior"
    );
    Ok(())
}

pub(super) fn fallible(fixture: &Fixture<'_>) -> AnyhowResult<()> {
    ensure!(
        fixture.compile("test", &["--lib"])?.contains("1 passed"),
        "Missing fallible method control"
    );
    let expected: Vec<[String; 4]> = serde_json::from_value(fixture.expected()?)?;
    let source = fixture.source("src/lib.rs")?;
    let inputs = expected
        .iter()
        .map(|item| token(&source, &item[0], Query::ResolveMethod))
        .collect::<AnyhowResult<_>>()?;
    let actual = fixture.results("src/lib.rs", inputs)?;
    let core = PathBuf::from(
        fixture
            .command("rustc", &["--print", "sysroot"], 30)?
            .trim(),
    )
    .canonicalize()?
    .join("lib/rustlib/src/rust/library/core");
    for (row, [_, owner, method, origin]) in actual.iter().zip(expected) {
        let file = Path::new(row["crate_root"].as_str().context("No method owner")?);
        ensure!(
            row["owner"] == "inherent"
                && row["definition"] == owner
                && row["name"] == method
                && match origin.as_str() {
                    "fixture" => file == fixture.workspace.join("src/lib.rs"),
                    "core" => file.starts_with(&core),
                    _ => false,
                },
            "Unexpected fallible method owner for {owner}::{method}"
        );
    }
    Ok(())
}
