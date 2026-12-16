//! Independent checks for function ownership, coercions and repository boundaries.
use super::{cases, function, rows, text, token, Fixture, Query};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

const FILE: &str = "src/lib.rs";

/// The expected declaration kind determines which authored item to inspect.
#[derive(Clone, Copy)]
pub(super) enum FunctionRule {
    Factory,
    Unary,
    Multiple,
    Conversion,
}

fn owner(work: &Path, core: &Path, label: &Value) -> AnyhowResult<PathBuf> {
    match label.as_str() {
        Some("factory-owner" | "unary-owner") => Ok(work.join(FILE)),
        Some("foreign-owner") => Ok(work.join("foreign/src/lib.rs")),
        Some("core") => Ok(core.to_owned()),
        _ => anyhow::bail!("Unknown fixture crate"),
    }
}

/// Cross-check every reported mutation against its original assignment or borrow site.
fn mutations(work: &Path, source: &str, row: &Value, expected: &Value) -> AnyhowResult<()> {
    let fact = &row["multiple_inputs"];
    ensure!(
        fact["parameter_count"].as_u64().is_some_and(|n| n >= 2),
        "Expected multiple operands"
    );
    let mut writes = Vec::new();
    for entry in rows(fact, "mutations")? {
        let operand = &entry["operand"];
        ensure!(
            operand["crate_root"] == json!(work.join(FILE)),
            "Mutated a foreign operand"
        );
        let mut summary = vec![entry["index"].clone(), operand["definition"].clone()];
        for (field, fragment) in [
            ("assignments", "committed = next"),
            ("exclusive_calls", ".commit("),
            ("exclusive_arguments", "journal"),
        ] {
            let spans = rows(entry, field)?;
            for span in spans {
                ensure!(
                    text(source, span)?.contains(fragment),
                    "Wrong {field} operand location"
                );
            }
            summary.push(json!(spans.len()));
        }
        writes.push(summary);
    }
    ensure!(
        json!(writes) == expected["mutation"],
        "Wrong ordered mutation owners"
    );
    let constructed = if expected["constructed"].is_null() {
        Value::Null
    } else {
        json!({"definition":expected["constructed"],"crate_root":work.join(FILE)})
    };
    ensure!(fact["constructed"] == constructed, "Wrong constructed type");
    if expected["function"] == "read_state" {
        let callee = &row["body"]["callee"];
        ensure!(
            callee["definition"] == "bool::then_some"
                && callee["crate_root"]
                    .as_str()
                    .is_some_and(|p| p.ends_with("/core/src/lib.rs")),
            "Wrong standard conversion method"
        );
    }
    Ok(())
}

pub(super) fn functions(f: &Fixture<'_>, rule: FunctionRule) -> AnyhowResult<()> {
    let behavior = match rule {
        FunctionRule::Factory => "tests::semantic_differences_are_observable",
        FunctionRule::Unary => "tests::owner_and_effects_are_observable",
        FunctionRule::Multiple => "tests::only_actual_owner_changes",
        FunctionRule::Conversion => "tests::observable_conversion_contracts",
    };
    f.behavior(behavior)?;
    let expected: Vec<Value> = serde_json::from_value(f.expected()?)?;
    let source = f.source(FILE)?;
    let association = if matches!(rule, FunctionRule::Factory) {
        "owner"
    } else {
        "association"
    };
    let mut queries = expected
        .iter()
        .map(|case| {
            function(
                &source,
                case["function"]
                    .as_str()
                    .context("Missing fixture function")?,
                matches!(case[association].as_str(), Some("trait" | "inherent")),
            )
        })
        .collect::<AnyhowResult<Vec<_>>>()?;
    if matches!(rule, FunctionRule::Factory) {
        let (authored, _) = source
            .split_once("#[cfg(test)]")
            .context("Missing factory behavior")?;
        for call in ["Mode::Retry(3)", "Budget(2)"] {
            queries.push(token(authored, call, Query::ResolveCall)?);
        }
    }
    let results = f.results(FILE, queries)?;
    let core = PathBuf::from(f.command("rustc", &["--print", "sysroot"], 30)?.trim())
        .canonicalize()?
        .join("lib/rustlib/src/rust/library/core/src/lib.rs");
    for (row, case) in results.iter().zip(&expected) {
        let leaf = row["definition"]
            .as_str()
            .and_then(|s| s.rsplit("::").next())
            .context("No function definition")?;
        ensure!(
            case["function"] == leaf && row["association"] == case[association],
            "Wrong function context for {leaf}"
        );
        match rule {
            FunctionRule::Factory => {
                let fact = &row["factory"];
                ensure!(
                    fact["construction"] == case["body"],
                    "Factory body differs for {leaf}"
                );
                if case["return"].is_null() {
                    ensure!(
                        fact.get("returns") == Some(&Value::Null),
                        "Unexpected factory return type"
                    );
                } else {
                    let file = owner(&f.workspace, &core, &case["crate"])?;
                    ensure!(
                        fact["returns"]["definition"] == case["return"]
                            && fact["returns"]["crate_root"] == json!(file),
                        "Wrong factory return owner: {leaf}"
                    );
                }
            }
            FunctionRule::Unary => {
                let fact = &row["unary"];
                let file = owner(&f.workspace, &core, &case["crate"])?;
                ensure!(
                    fact["usage"] == case["usage"]
                        && fact["operand"]["definition"] == case["operand"]
                        && fact["operand"]["crate_root"] == json!(file),
                    "Wrong unary operand: {leaf}"
                );
            }
            FunctionRule::Multiple => mutations(&f.workspace, &source, row, case)?,
            FunctionRule::Conversion => {
                let body = &row["body"];
                let file = if case["builtin"] == true {
                    core.clone()
                } else {
                    f.workspace.join(FILE)
                };
                ensure!(
                    row["required_trait_member"]
                        == case["required_trait_member"].as_bool().unwrap_or(false)
                        && body["kind"] == "single_tail_call"
                        && body["positional_parameters"] == case["positional"]
                        && body["return_adjusted"] == case["adjusted_return"]
                        && body["callee"]["definition"] == case["callee"]
                        && body["callee"]["crate_root"] == json!(file),
                    "Wrong conversion or result coercion: {leaf}"
                );
            }
        }
    }
    if matches!(rule, FunctionRule::Factory) {
        let end = expected.len();
        ensure!(
            results[end]["callee"]["kind"] == "tuple_enum_variant"
                && results[end + 1]["callee"]["kind"] == "tuple_constructor",
            "Wrong constructor classification"
        );
    }
    Ok(())
}

pub(super) fn persistence(f: &Fixture<'_>) -> AnyhowResult<()> {
    let expected = f.expected()?;
    f.compile(
        "clippy",
        &["--workspace", "--all-targets", "--", "-D", "warnings"],
    )?;
    let result = f.compile("test", &["-p", "fixture-consumer", "--test", "surface"])?;
    ensure!(
        cases::passed(&result, "external_caller_sees_boundaries"),
        "No actual storage consumer"
    );
    let file = "repository/src/lib.rs";
    let report = f.results(file, vec![json!({"kind":"public_surface"})])?;
    let surface = &report[0]["surface"];
    ensure!(
        rows(surface, "covered_members")?.contains(&json!("declared_function_type_bounds")),
        "Missing declared storage bounds"
    );
    let mut external = BTreeSet::new();
    let mut local = BTreeSet::new();
    for entry in rows(surface, "entries")? {
        ensure!(
            !rows(&expected, "private_or_inactive")?.contains(&entry["definition"]),
            "Inactive storage member"
        );
        for items in entry["shape"]
            .as_object()
            .context("Missing storage types")?
            .values()
        {
            for item in items.as_array().context("Missing storage owners")? {
                let fact =
                    [&entry["definition"], &entry["slot"], &item["definition"]].map(|value| {
                        value
                            .as_str()
                            .map(str::to_owned)
                            .context("Invalid storage identity")
                    });
                let [a, b, c] = fact;
                let edge = [a?, b?, c?];
                if item["crate_root"] == json!(f.workspace.join("store/src/lib.rs")) {
                    external.insert(edge);
                } else if item["crate_root"] == json!(f.workspace.join(file)) {
                    local.insert(edge);
                }
            }
        }
    }
    let required: BTreeSet<[String; 3]> =
        serde_json::from_value(expected["external_storage_types"].clone())?;
    let bound: [String; 3] = serde_json::from_value(expected["local_controlled_bound"].clone())?;
    ensure!(
        external == required && local.contains(&bound),
        "Wrong storage exposure"
    );
    let caller = "consumer/tests/surface.rs";
    let original = f.source(caller)?;
    let invalid = original.replace(
        "assert_eq!(public_node(&GatewayNode(3)), 3);",
        "assert_eq!(from_parameter(&GatewayNode(3)), 3);",
    );
    ensure!(invalid != original, "No external storage control");
    fs::write(f.workspace.join(caller), invalid)?;
    f.rejected(
        &[
            "check",
            "--locked",
            "--offline",
            "-p",
            "fixture-consumer",
            "--test",
            "surface",
            "--message-format=json",
        ],
        caller,
        "E0277",
        "from_parameter(&GatewayNode(3))",
    )
}
