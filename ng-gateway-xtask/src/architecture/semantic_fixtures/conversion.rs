//! Distinguish actual Error conversions and Serde data flow from superficially similar syntax.
use super::{function, one, rows, text, Fixture};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use syn::{spanned::Spanned, Item};

const FILE: &str = "src/lib.rs";

fn conversion(source: &str, header: &str) -> AnyhowResult<Value> {
    let mut candidates = syn::parse_file(source)?
        .items
        .into_iter()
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

pub(super) fn errors(f: &Fixture<'_>) -> AnyhowResult<()> {
    f.behavior("tests::actual_cause_retention")?;
    let source = f.source(FILE)?;
    let expected: Vec<Value> = serde_json::from_value(f.expected()?)?;
    let requests = expected
        .iter()
        .map(|row| {
            conversion(
                &source,
                row["implementation"].as_str().context("No conversion")?,
            )
        })
        .collect::<AnyhowResult<Vec<_>>>()?;
    for (row, case) in f.results(FILE, requests)?.iter().zip(expected) {
        let ty = row["source_type"]
            .as_str()
            .context("Missing source type")?
            .split('<')
            .next();
        ensure!(
            row["implementation_crate_root"] == json!(f.workspace.join(FILE))
                && ty == case["source"].as_str()
                && row["source_is_error"] == case["error"]
                && row["source_owns_boxed_error"] == case["boxed_error"].as_bool().unwrap_or(false)
                && row["destination_is_unit"] == case["unit"]
                && row["display_only"] == case["display_only"].as_bool().unwrap_or(false)
                && row["conversion_trait"]["definition"] == "convert::From"
                && row["conversion_trait"]["crate_root"]
                    .as_str()
                    .is_some_and(|root| root.ends_with("/core/src/lib.rs")),
            "Incorrect error retention for {}",
            case["implementation"]
        );
    }
    f.query(json!({"files":[{"file":FILE,"queries":[conversion(&source,"impl Error for JournalFault")?]}]}),
        Some("Expected the selected standard-library From trait"))?;
    Ok(())
}

pub(super) fn flows(f: &Fixture<'_>) -> AnyhowResult<()> {
    f.behavior("tests::flows_have_distinct_results")?;
    let source = f.source(FILE)?;
    let expected: Vec<Value> = serde_json::from_value(f.expected()?)?;
    let metadata = f.metadata()?;
    let codec = crate_root(&metadata, "serde_json", Some("1.0.154"), "lib")?;
    let derive = crate_root(&metadata, "serde_derive", Some("1.0.229"), "proc-macro")?;
    let requests = expected
        .iter()
        .map(|case| {
            let mut site = function(
                &source,
                case["function"].as_str().context("Missing Serde case")?,
                false,
            )?;
            site["kind"] = json!("inspect_serde_flow");
            Ok(site)
        })
        .collect::<AnyhowResult<Vec<_>>>()?;
    let path = json!(f.workspace.join(FILE));
    for (row, case) in f.results(FILE, requests)?.iter().zip(expected) {
        ensure!(
            row["definition"] == case["function"] && row["crate_root"] == path,
            "Unrelated Serde flow"
        );
        if case["flow"].is_null() {
            ensure!(
                rows(row, "flows")?.is_empty(),
                "Unrelated Serde value recognized"
            );
            continue;
        }
        let flow = one(row, "flows")?;
        ensure!(
            json!([flow["representation"], flow["data_flow"]]) == case["flow"]
                && flow["source_type"] == case["source"]
                && flow["output_type"] == case["output"]
                && flow["same_type"] == (case["source"] == case["output"])
                && flow["other_uses"] == case["other_uses"].as_u64().unwrap_or(0)
                && flow["opaque_macros"] == case["opaque_macros"].as_bool().unwrap_or(false),
            "Wrong Serde data path"
        );
        for (index, field) in ["source_record", "output_record"].into_iter().enumerate() {
            let record = &flow[field];
            let fields = case
                .get("scalar_fields")
                .map(|pairs| pairs[index].clone())
                .unwrap_or_else(|| json!({}));
            ensure!(
                record["scalar_fields"] == fields
                    && record["type_has_serde_attributes"]
                        == case["type_has_serde_attributes"].as_bool().unwrap_or(false)
                    && rows(record, "derives")?
                        .iter()
                        .all(|entry| entry["crate_root"] == derive),
                "Wrong Serde fields or derive source"
            );
            super::definitions(record, "derives", &["Serialize", "Deserialize"])?;
        }
        for (index, field) in ["encoder", "decoder"].into_iter().enumerate() {
            let helpers = case["helpers"][index]
                .as_array()
                .into_iter()
                .flatten()
                .map(|name| json!({"definition":name,"crate_root":path}))
                .collect::<Vec<_>>();
            let starts = if helpers.is_empty() {
                "wire::"
            } else {
                "codec::"
            };
            ensure!(
                flow[field]["crate_root"] == codec
                    && flow[format!("{field}_helpers")] == json!(helpers)
                    && text(&source, &flow[format!("{field}_span")])?.starts_with(starts),
                "Wrong {field} identity"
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
        targets.next().is_none() && packages.next().is_none() && target["src_path"].is_string(),
        "Ambiguous {name} owner"
    );
    Ok(target["src_path"].clone())
}
