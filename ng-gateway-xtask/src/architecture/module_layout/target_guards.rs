//! Prove exclusions from the legal target configurations reported by rustc.

use super::{super::dependency_graph::PLATFORMS, Finding};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
};
use syn::{punctuated::Punctuated, spanned::Spanned, Attribute, Expr, Item, Lit, Meta, Token};

#[derive(Serialize)]
pub(super) struct InactiveMacro {
    pub(super) source: PathBuf,
    pub(super) line: usize,
    target_os: BTreeMap<&'static str, String>,
}

pub(super) fn prove(root: &Path, deferred: &[Finding]) -> AnyhowResult<Vec<InactiveMacro>> {
    let candidates: BTreeSet<_> = deferred
        .iter()
        .filter(|row| row.kind == "macro_items_require_expansion")
        .map(|row| (row.source.as_path(), row.line))
        .collect();
    let sources: BTreeSet<_> = candidates.iter().map(|(source, _)| *source).collect();
    let mut guarded = Vec::new();
    for source in sources {
        let text = fs::read_to_string(root.join(source))?;
        if !text.contains("compile_error!") {
            continue;
        }
        for item in syn::parse_file(&text)?.items {
            let Item::Macro(item) = item else { continue };
            if !item.mac.path.is_ident("compile_error") {
                continue;
            }
            let line = item.span().start().line;
            if candidates.contains(&(source, line)) {
                if let Some(guard) = item.attrs.iter().find_map(supported_os) {
                    guarded.push((source, line, guard));
                }
            }
        }
    }
    if guarded.is_empty() {
        return Ok(Vec::new());
    }
    let targets = target_os(root)?;
    Ok(guarded
        .into_iter()
        .filter(|(_, _, supported)| targets.values().all(|name| supported.contains(name)))
        .map(|(source, line, _)| InactiveMacro {
            source: source.into(),
            line,
            target_os: targets.clone(),
        })
        .collect())
}

fn target_os(root: &Path) -> AnyhowResult<BTreeMap<&'static str, String>> {
    PLATFORMS
        .into_iter()
        .map(|target| {
            let output = Command::new("rustc")
                .args(["--print", "cfg", "--target", target])
                .current_dir(root)
                .output()
                .with_context(|| format!("Read compiler cfg for {target}"))?;
            ensure!(output.status.success(), "Compiler cfg failed for {target}");
            let stdout = String::from_utf8(output.stdout)?;
            let names: Vec<_> = stdout
                .lines()
                .filter_map(|line| {
                    line.strip_prefix("target_os=\"")
                        .and_then(|value| value.strip_suffix('"'))
                })
                .collect();
            let [os] = names.as_slice() else {
                anyhow::bail!("Ambiguous compiler target_os for {target}");
            };
            ensure!(!os.is_empty(), "Missing compiler target_os for {target}");
            Ok((target, (*os).to_owned()))
        })
        .collect()
}

fn supported_os(attribute: &Attribute) -> Option<BTreeSet<String>> {
    if !attribute.path().is_ident("cfg") {
        return None;
    }
    let Meta::List(not) = attribute.parse_args::<Meta>().ok()? else {
        return None;
    };
    if !not.path.is_ident("not") {
        return None;
    }
    let Meta::List(any) = not.parse_args::<Meta>().ok()? else {
        return None;
    };
    if !any.path.is_ident("any") {
        return None;
    }
    let configurations = any
        .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
        .ok()?;
    configurations
        .into_iter()
        .map(|condition| {
            let Meta::NameValue(value) = condition else {
                return None;
            };
            if !value.path.is_ident("target_os") {
                return None;
            }
            let Expr::Lit(value) = value.value else {
                return None;
            };
            let Lit::Str(name) = value.lit else {
                return None;
            };
            Some(name.value())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::supported_os;
    use std::collections::BTreeSet;
    use syn::{parse_quote, Attribute};

    #[test]
    fn exact_os_predicate() {
        let supported: Attribute = parse_quote!(
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        );
        assert_eq!(
            supported_os(&supported),
            Some(BTreeSet::from(["linux".into(), "macos".into()]))
        );
        let other: Attribute = parse_quote!(
            #[cfg(not(any(target_os = "linux", feature = "portable")))]
        );
        assert_eq!(supported_os(&other), None);
    }
}
