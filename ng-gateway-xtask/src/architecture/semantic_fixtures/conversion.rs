//! Distinguish actual Error conversions and Serde data flow from superficially similar syntax.
use super::{rows, Fixture, Functions, Query};
use crate::architecture::{
    dependency_graph::CRATES_IO_SOURCE,
    error_policy,
    serde_flow_policy::{self, DataFlow, Representation},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::PathBuf,
};
use syn::{spanned::Spanned, Item};
use toml_edit::{DocumentMut, Item as TomlItem};

const FILE: &str = "src/lib.rs";

fn conversion(syntax: &syn::File, source: &str, header: &str) -> AnyhowResult<Value> {
    let mut candidates = syntax
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Impl(block) => Some(block.span().byte_range()),
            _ => None,
        })
        .filter(|range| {
            source
                .get(range.clone())
                .is_some_and(|decl| decl.starts_with(header))
        });
    let selected = candidates
        .next()
        .context("Missing conversion implementation")?;
    ensure!(
        candidates.next().is_none(),
        "Ambiguous conversion implementation"
    );
    Ok(
        json!({"kind":"inspect_error_conversion","span":{"start":selected.start,"end":selected.end}}),
    )
}

#[derive(Deserialize)]
struct ErrorCase {
    implementation: String,
    source: String,
    unit: bool,
    error: bool,
    #[serde(default)]
    boxed_error: bool,
    #[serde(default)]
    display_only: bool,
}

pub(super) fn errors(f: &Fixture<'_>) -> AnyhowResult<()> {
    f.behavior("tests::actual_cause_retention")?;
    let source = f.source(FILE)?;
    let syntax = syn::parse_file(&source)?;
    let expected: Vec<ErrorCase> = serde_json::from_value(f.expected()?)?;
    let requests = expected
        .iter()
        .map(|case| conversion(&syntax, &source, &case.implementation))
        .collect::<AnyhowResult<Vec<_>>>()?;
    let core = PathBuf::from(f.command("rustc", &["--print", "sysroot"], 30)?.trim())
        .canonicalize()?
        .join("lib/rustlib/src/rust/library/core/src/lib.rs");
    for (row, case) in f.results(FILE, requests)?.iter().zip(expected) {
        let error_policy::Query::ErrorConversion {
            implementation_crate_root,
            conversion_trait,
            source_type,
            source_is_error,
            source_owns_boxed_error,
            destination_is_unit,
            display_only,
            ..
        } = error_policy::Query::deserialize(row)?;
        ensure!(
            implementation_crate_root == f.workspace.join(FILE)
                && source_type.split('<').next() == Some(case.source.as_str())
                && source_is_error == case.error
                && source_owns_boxed_error == case.boxed_error
                && destination_is_unit == case.unit
                && display_only == case.display_only
                && conversion_trait.definition == "convert::From"
                && conversion_trait.crate_root == core,
            "Incorrect error retention for {}",
            case.implementation
        );
    }
    f.query(json!({"files":[{"file":FILE,"queries":[conversion(&syntax,&source,"impl Error for JournalFault")?]}]}),
        Some("Expected the selected standard-library From trait"))?;
    Ok(())
}

#[derive(Deserialize)]
struct FlowCase {
    function: String,
    #[serde(deserialize_with = "Option::deserialize")]
    flow: Option<(Representation, DataFlow)>,
    source: Option<String>,
    output: Option<String>,
    #[serde(default)]
    other_uses: usize,
    #[serde(default)]
    opaque_macros: bool,
    #[serde(default)]
    scalar_fields: [BTreeMap<String, String>; 2],
    #[serde(default)]
    type_has_serde_attributes: bool,
    #[serde(default)]
    helpers: [Vec<String>; 2],
}

pub(super) fn flows(f: &Fixture<'_>) -> AnyhowResult<()> {
    f.behavior("tests::flows_have_distinct_results")?;
    let source = f.source(FILE)?;
    let syntax = Functions::read(&source)?;
    let expected: Vec<FlowCase> = serde_json::from_value(f.expected()?)?;
    let metadata = f.metadata()?;
    let manifest = fs::read_to_string(f.template.join("Cargo.toml"))?.parse::<DocumentMut>()?;
    let deps = manifest
        .get("dependencies")
        .context("Missing CT004 declarations")?;
    let pin = |key: &str| {
        deps.get(key)
            .and_then(|d| d.get("version"))
            .and_then(TomlItem::as_str)
            .and_then(|version| version.strip_prefix('='))
            .with_context(|| format!("CT004 needs an exact {key} version"))
    };
    ensure!(
        deps.get("wire")
            .and_then(|dep| dep.get("package"))
            .and_then(TomlItem::as_str)
            == Some("serde_json"),
        "Wrong CT004 encoder alias"
    );
    let codec = crate_root(&metadata, "serde_json", Some(pin("wire")?), "lib")?;
    let derive = crate_root(&metadata, "serde_derive", Some(pin("serde")?), "proc-macro")?;
    let requests = expected
        .iter()
        .map(|case| syntax.query(&case.function, false, Query::InspectSerdeFlow))
        .collect::<AnyhowResult<Vec<_>>>()?;
    let path = f.workspace.join(FILE);
    let codec = PathBuf::deserialize(&codec)?;
    let derive = PathBuf::deserialize(&derive)?;
    for (row, case) in f.results(FILE, requests)?.iter().zip(expected) {
        let serde_flow_policy::Query::SerdeFlow {
            crate_root,
            definition,
            flows,
            ..
        } = serde_flow_policy::Query::deserialize(row)?;
        ensure!(
            definition == case.function && crate_root == path,
            "Unrelated Serde flow"
        );
        let Some((representation, data_flow)) = case.flow else {
            ensure!(
                flows.is_empty() && case.source.is_none() && case.output.is_none(),
                "Unrelated Serde value recognized"
            );
            continue;
        };
        let [flow] = flows.as_slice() else {
            anyhow::bail!("Ambiguous Serde flow")
        };
        ensure!(
            flow.representation == representation
                && flow.data_flow == data_flow
                && Some(&flow.source_type) == case.source.as_ref()
                && Some(&flow.output_type) == case.output.as_ref()
                && flow.same_type == (case.source == case.output)
                && flow.other_uses == case.other_uses
                && flow.opaque_macros == case.opaque_macros,
            "Wrong Serde data path"
        );
        for (record, fields) in [&flow.source_record, &flow.output_record]
            .into_iter()
            .zip(case.scalar_fields)
        {
            ensure!(
                record.scalar_fields == fields
                    && record.type_has_serde_attributes == case.type_has_serde_attributes
                    && record.derives.len() == 2
                    && record.derives.iter().all(|item| item.crate_root == derive)
                    && record
                        .derives
                        .iter()
                        .map(|item| item.definition.as_str())
                        .collect::<BTreeSet<_>>()
                        == BTreeSet::from(["Serialize", "Deserialize"]),
                "Wrong Serde fields or derive source"
            );
        }
        for ((callee, helpers, span), required) in [
            (&flow.encoder, &flow.encoder_helpers, flow.encoder_span),
            (&flow.decoder, &flow.decoder_helpers, flow.decoder_span),
        ]
        .into_iter()
        .zip(case.helpers)
        {
            let starts = if required.is_empty() {
                "wire::"
            } else {
                "codec::"
            };
            ensure!(
                callee.crate_root == codec
                    && helpers.len() == required.len()
                    && helpers
                        .iter()
                        .zip(required)
                        .all(|(item, name)| item.crate_root == path && item.definition == name)
                    && source
                        .get(span.start..span.end)
                        .is_some_and(|fragment| fragment.starts_with(starts)),
                "Wrong codec identity"
            );
        }
    }
    Ok(())
}

pub(super) fn crate_root(
    metadata: &Value,
    name: &str,
    version: Option<&str>,
    kind: &str,
) -> AnyhowResult<Value> {
    let mut packages = rows(metadata, "packages")?
        .iter()
        .filter(|p| p["name"] == name && version.is_none_or(|v| p["version"] == v));
    let package = packages
        .next()
        .with_context(|| format!("No {name} package"))?;
    let mut targets = rows(package, "targets")?
        .iter()
        .filter(|t| t["kind"] == json!([kind]));
    let target = targets.next().context("Missing required Cargo target")?;
    ensure!(
        targets.next().is_none()
            && packages.next().is_none()
            && target["src_path"].is_string()
            && package["source"] == CRATES_IO_SOURCE,
        "Ambiguous {name} owner"
    );
    Ok(target["src_path"].clone())
}
