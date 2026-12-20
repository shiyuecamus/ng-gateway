//! Independent checks for function ownership, coercions and repository boundaries.
use super::{cases, rows, token, Fixture, Functions, Query};
use crate::architecture::{
    function_policy::{
        Association, Body, Construction, MultipleInputs, Query as FunctionQuery, UnaryUse,
    },
    semantic_receipt::{Callee, Span},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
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

fn owner(work: &Path, core: &Path, label: &str, role: FunctionRule) -> AnyhowResult<PathBuf> {
    match (label, role) {
        ("factory-owner", FunctionRule::Factory) | ("unary-owner", FunctionRule::Unary) => {
            Ok(work.join(FILE))
        }
        ("foreign-owner", _) => Ok(work.join("foreign/src/lib.rs")),
        ("core", _) => Ok(core.to_owned()),
        _ => anyhow::bail!("Unknown fixture crate {label}"),
    }
}

#[derive(Deserialize)]
struct Mutations<'a> {
    #[serde(borrow)]
    mutation: Vec<(usize, &'a str, usize, usize, usize)>,
    #[serde(deserialize_with = "Option::deserialize")]
    constructed: Option<&'a str>,
}

/// Validate the authored span and actual assignment, method or exclusive argument.
fn mutations(
    file: &Path,
    source: &str,
    span: Span,
    facts: &MultipleInputs,
    expected: Mutations<'_>,
) -> AnyhowResult<()> {
    facts.verify(span, source)?;
    ensure!(
        expected.mutation.len() == facts.mutations.len(),
        "Wrong mutation count"
    );
    for (entry, (index, name, assignments, calls, arguments)) in
        facts.mutations.iter().zip(expected.mutation)
    {
        ensure!(
            entry.index == index
                && entry.operand.crate_root == file
                && entry.operand.definition == name,
            "Wrong ordered mutation owners"
        );
        for (spans, count, fragment) in [
            (&entry.assignments, assignments, "committed = next"),
            (&entry.exclusive_calls, calls, ".commit("),
            (&entry.exclusive_arguments, arguments, "journal"),
        ] {
            ensure!(
                spans.len() == count
                    && spans.iter().all(|site| source
                        .get(site.start..site.end)
                        .is_some_and(|text| text.contains(fragment))),
                "Wrong operand mutation site"
            );
        }
    }
    match (&facts.constructed, expected.constructed) {
        (None, None) => Ok(()),
        (Some(item), Some(name)) if item.definition == name && item.crate_root == file => Ok(()),
        _ => anyhow::bail!("Wrong constructed type"),
    }
}

#[derive(Deserialize)]
struct Conversion<'a> {
    builtin: bool,
    #[serde(default)]
    required_trait_member: bool,
    positional: bool,
    adjusted_return: bool,
    callee: &'a str,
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
    let syntax = Functions::read(&source)?;
    let field = if matches!(rule, FunctionRule::Factory) {
        "owner"
    } else {
        "association"
    };
    let mut queries = Vec::with_capacity(expected.len());
    let mut selectors = Vec::with_capacity(expected.len());
    let mut names = BTreeSet::new();
    for case in &expected {
        let name = <&str>::deserialize(&case["function"])?;
        let association = Association::deserialize(&case[field])?;
        ensure!(names.insert(name), "Repeated fixture function {name}");
        queries.push(syntax.query(
            name,
            association != Association::Free,
            Query::InspectFunctionBody,
        )?);
        selectors.push((name, association, case));
    }
    ensure!(!selectors.is_empty(), "Empty ownership fixture");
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
    let file = f.workspace.join(FILE);
    let (answers, constructors) = results
        .split_at_checked(selectors.len())
        .context("Incomplete owner queries")?;
    for (row, (name, kind, case)) in answers.iter().zip(selectors) {
        let FunctionQuery::FunctionBody {
            span,
            crate_root,
            definition,
            association,
            body_crate_root,
            required_trait_member,
            factory,
            unary,
            multiple_inputs,
            body,
            ..
        } = FunctionQuery::deserialize(row)?;
        ensure!(
            definition.rsplit("::").next() == Some(name)
                && association == kind
                && crate_root == file
                && body_crate_root.as_ref().is_none_or(|path| path == &file),
            "Wrong function context for {name}"
        );
        match rule {
            FunctionRule::Factory => {
                let fact = factory.context("Missing factory observation")?;
                ensure!(
                    fact.construction == Construction::deserialize(&case["body"])?,
                    "Factory body differs for {name}"
                );
                let returns = case
                    .get("return")
                    .context("Missing factory return expectation")?;
                let expected_owner = case.get("crate").context("Missing factory owner")?;
                match fact.returns {
                    None => ensure!(
                        returns.is_null() && expected_owner.is_null(),
                        "Unexpected factory return type"
                    ),
                    Some(ty) => ensure!(
                        ty.definition == <&str>::deserialize(returns)?
                            && ty.crate_root
                                == owner(
                                    &f.workspace,
                                    &core,
                                    <&str>::deserialize(expected_owner)?,
                                    rule
                                )?,
                        "Wrong factory return owner: {name}"
                    ),
                }
            }
            FunctionRule::Unary => {
                let fact = unary.context("Missing unary observation")?;
                ensure!(
                    fact.usage == UnaryUse::deserialize(&case["usage"])?
                        && fact.operand.definition == <&str>::deserialize(&case["operand"])?
                        && fact.operand.crate_root
                            == owner(
                                &f.workspace,
                                &core,
                                <&str>::deserialize(&case["crate"])?,
                                rule
                            )?,
                    "Wrong unary operand: {name}"
                );
            }
            FunctionRule::Multiple => {
                mutations(
                    &file,
                    &source,
                    span,
                    &multiple_inputs.context("Missing multiple-input observations")?,
                    Mutations::deserialize(case)?,
                )?;
                if name == "read_state" {
                    ensure!(
                        matches!(body,Body::SingleTailCall{callee:Callee::Function{crate_root,definition},..}
                        if definition=="bool::then_some" && crate_root==core),
                        "Wrong standard conversion method"
                    );
                }
            }
            FunctionRule::Conversion => {
                let contract = Conversion::deserialize(case)?;
                let origin = if contract.builtin { &core } else { &file };
                ensure!(
                    required_trait_member == contract.required_trait_member
                        && matches!(body,Body::SingleTailCall{callee:Callee::Function{crate_root,definition},
                        positional_parameters,return_adjusted,..} if positional_parameters==contract.positional
                            && return_adjusted==contract.adjusted_return && definition==contract.callee && &crate_root==origin),
                    "Wrong conversion or result coercion: {name}"
                );
            }
        }
    }
    if matches!(rule, FunctionRule::Factory) {
        let [variant, tuple] = constructors else {
            anyhow::bail!("Incomplete constructor observations")
        };
        ensure!(
            matches!(Callee::deserialize(&variant["callee"])?,Callee::TupleEnumVariant{_owner,..} if _owner==file)
                && matches!(Callee::deserialize(&tuple["callee"])?,Callee::TupleConstructor{crate_root,..} if crate_root==file),
            "Wrong constructor classification"
        );
    } else {
        ensure!(constructors.is_empty(), "Unselected ownership response");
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
