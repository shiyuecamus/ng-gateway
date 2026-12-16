//! Require Cargo and HIR to agree on externally observable paths and storage types.
use super::{one, rows, token, Fixture, Query};
use crate::verify::evidence::decode;
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{collections::BTreeSet, fs};

pub(super) fn public(fixture: &Fixture<'_>) -> AnyhowResult<()> {
    fixture.compile("check", &["--workspace"])?;
    let library = "models/src/lib.rs";
    let result = fixture.results(
        library,
        vec![json!({"kind":"public_surface","module_prefix":[]})],
    )?;
    let storage = json!(fixture.workspace.join("store/src/lib.rs"));
    let mut measured = Vec::new();
    for row in rows(&result[0]["surface"], "entries")? {
        let mut exposed = Vec::new();
        for group in row["shape"]
            .as_object()
            .context("Missing public shape")?
            .values()
        {
            for item in group.as_array().context("Missing shape components")? {
                if item["crate_root"] == storage {
                    exposed.push(item["definition"].as_str().context("No storage type")?);
                }
            }
        }
        exposed.sort();
        measured.push(json!([row["definition"], row["slot"], exposed]));
    }
    ensure!(
        measured.len() == 9 && Value::Array(measured) == fixture.expected()?,
        "Wrong public type boundaries"
    );
    fixture.query(json!({"files":[{"file":library,"queries":[{"kind":"public_surface","module_prefix":["hidden"]}]}]}),
        Some("No public compiled module matches"))?;
    Ok(())
}

pub(super) fn runtime(fixture: &Fixture<'_>) -> AnyhowResult<()> {
    fixture.compile("check", &["--workspace", "--all-targets"])?;
    let file = "wire/src/lib.rs";
    let results = fixture.results(
        file,
        vec![json!({"kind":"public_surface","module_prefix":[]})],
    )?;
    let mut found = BTreeSet::new();
    for entry in rows(&results[0]["surface"], "entries")? {
        let Some(name @ ("Local" | "Foreign")) = entry["definition"].as_str() else {
            continue;
        };
        if entry["slot"] != "field:handle" {
            continue;
        }
        let owner = if name == "Local" {
            file
        } else {
            "runtime/src/lib.rs"
        };
        let names = rows(&entry["shape"], "nominal_types")?
            .iter()
            .filter(|s| s["definition"] == "Handle")
            .map(|s| {
                s["crate_root"]
                    .as_str()
                    .context("Missing nested field owner")
            })
            .collect::<AnyhowResult<BTreeSet<_>>>()?;
        ensure!(
            found.insert(name)
                && names.len() == 1
                && names.first().copied() == fixture.workspace.join(owner).to_str(),
            "Incorrect field ownership for {name}"
        );
    }
    ensure!(
        found == BTreeSet::from(["Local", "Foreign"]),
        "Incomplete runtime field coverage"
    );
    Ok(())
}

pub(super) fn consumers(fixture: &Fixture<'_>) -> AnyhowResult<()> {
    fixture.compile("check", &["--workspace"])?;
    let path = "api/src/lib.rs";
    let source = fixture.source(path)?;
    let results = fixture.results(path, vec![token(&source, "forward", Query::ExpandMacro)?])?;
    let expansion = one(&results[0], "expansions")?;
    let import = one(expansion, "imports")?;
    ensure!(
        expansion["definition"] == "forward"
            && expansion["definition_source"]["path"] == json!(fixture.workspace.join(path))
            && import["visibility"] == "pub"
            && import["block_scoped"] == false
            && import["span"]["start"]
                .as_u64()
                .zip(import["span"]["end"].as_u64())
                .is_some_and(|(start, end)| start < end),
        "Missing macro forwarding path"
    );
    let (cutover, _) = source
        .split_once("\nmacro_rules! forward")
        .context("Missing forwarding macro")?;
    ensure!(
        cutover.contains("pub struct Token"),
        "Canonical definition removed"
    );
    fs::write(fixture.workspace.join(path), cutover)?;
    fixture.compile("check", &["-p", "fixture-canonical"])?;
    fixture.rejected(
        &[
            "check",
            "--locked",
            "--offline",
            "-p",
            "fixture-obsolete",
            "--message-format=json",
        ],
        "obsolete/src/lib.rs",
        "E0432",
        "api::legacy::Old",
    )
}

pub(super) fn ambient(fixture: &Fixture<'_>) -> AnyhowResult<()> {
    fixture.compile("check", &["--workspace", "--all-targets"])?;
    let client = "client/src/lib.rs";
    let source = fixture.source(client)?;
    let inputs = [
        "renamed::get_db_connection()",
        "isolated::get_db_connection()",
    ]
    .into_iter()
    .map(|call| token(&source, call, Query::ResolveCall))
    .collect::<AnyhowResult<Vec<_>>>()?;
    let results = fixture.results(client, inputs)?;
    for (result, (path, definition)) in results.iter().zip([
        ("repository/src/lib.rs", "get_db_connection"),
        (client, "isolated::get_db_connection"),
    ]) {
        ensure!(
            result["callee"]["crate_root"] == json!(fixture.workspace.join(path))
                && result["callee"]["definition"] == definition,
            "Wrong ambient accessor ownership"
        );
    }
    Ok(())
}

pub(super) fn macros(fixture: &Fixture<'_>) -> AnyhowResult<()> {
    let args = ["-p", "fixture-consumer"];
    fixture.compile("check", &args)?;
    let file = "consumer/src/lib.rs";
    let source = fixture.source(file)?;
    let results = fixture.results(
        file,
        vec![
            token(&source, "::renamed::define_payload", Query::ExpandMacro)?,
            token(&source, "::renamed::define_token", Query::ExpandMacro)?,
        ],
    )?;
    let factory = "factory/src/lib.rs";
    for (result, name) in results.iter().zip(["define_payload", "define_token"]) {
        let expanded = one(result, "expansions")?;
        ensure!(
            expanded["definition"] == name
                && expanded["definition_source"]["path"] == json!(fixture.workspace.join(factory)),
            "Wrong macro origin {name}"
        );
        let roots: Vec<_> = rows(expanded, "absolute_roots")?
            .iter()
            .filter(|row| row["dependency_name"] == "support")
            .collect();
        let expected = if name == "define_payload" { 2 } else { 0 };
        ensure!(
            roots.len() == expected
                && roots
                    .iter()
                    .all(|item| item["owner"]["definition"] == "crate"
                        && item["owner"]["crate_root"]
                            == json!(fixture.workspace.join("support/src/lib.rs"))),
            "Incorrect consumer dependency in {name}"
        );
    }
    let manifest = fixture.source("consumer/Cargo.toml")?;
    let (edited, _) = manifest
        .split_once("\nsupport =")
        .context("No direct support declaration")?;
    fs::write(
        fixture.workspace.join("consumer/Cargo.toml"),
        format!("{edited}\n"),
    )?;
    fixture.lock()?;
    let graph: Value = decode(
        fixture
            .compile("metadata", &["--format-version", "1"])?
            .as_bytes(),
    )?;
    let key = |name: &str| -> AnyhowResult<&Value> {
        let mut candidates = rows(&graph, "packages")?
            .iter()
            .filter(|row| row["name"] == name);
        let package = candidates.next().context("Missing package")?;
        ensure!(
            candidates.next().is_none() && package["id"].is_string(),
            "Ambiguous fixture dependency"
        );
        Ok(&package["id"])
    };
    let support = key("fixture-support")?;
    for (name, present) in [("fixture-factory", true), ("fixture-consumer", false)] {
        let id = key(name)?;
        let node = rows(&graph["resolve"], "nodes")?
            .iter()
            .find(|node| node["id"] == *id)
            .context("Unresolved fixture")?;
        ensure!(
            rows(node, "deps")?.iter().any(|dep| dep["pkg"] == *support) == present,
            "Changed graph for {name}"
        );
    }
    fixture.rejected(
        &[
            "check",
            "--locked",
            "--offline",
            "-p",
            "fixture-consumer",
            "--message-format=json",
        ],
        factory,
        "E0433",
        "support",
    )?;
    let hygienic = source.replace("::renamed::define_payload!();\n", "");
    ensure!(hygienic != source, "Missing direct macro use");
    fs::write(fixture.workspace.join(file), hygienic)?;
    fixture.compile("check", &args)?;
    Ok(())
}
