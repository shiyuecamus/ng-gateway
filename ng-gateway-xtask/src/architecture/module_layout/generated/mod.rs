//! Verify the generated SDK include against the Rust files used by Cargo.

use super::Finding;
use crate::verify::{abi::digest, profiles, release::capture::ReleaseSet};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    str as std_str,
};
use syn::{
    parse::Parser, punctuated::Punctuated, spanned::Spanned, Expr, ExprMacro, Item, ItemMacro, Lit,
    LitStr, Token, Visibility,
};

const SDK_SOURCE: &str = "ng-gateway-sdk/src/lib.rs";
const SDK_OUTPUT: &str = "sdk_build_identity.rs";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Artifact {
    library: PathBuf,
    output: PathBuf,
    sha256: String,
    dep_info_sha256: String,
}

#[derive(Serialize)]
pub(super) struct SdkLayout {
    pub(super) line: usize,
    artifacts: Vec<Artifact>,
}

fn generated(root: &Path, build: &Path, events: &[Value]) -> AnyhowResult<Vec<Artifact>> {
    let mut result = Vec::new();
    let mut distinct = BTreeSet::new();
    for event in events.iter().filter(|row| {
        row["reason"] == "compiler-artifact"
            && row["profile"]["test"] == false
            && row["manifest_path"] == json!(root.join("ng-gateway-sdk/Cargo.toml"))
            && row["target"]["kind"] == json!(["lib"])
            && row["target"]["name"] == "ng_gateway_sdk"
    }) {
        ensure!(
            event["target"]["src_path"] == json!(root.join(SDK_SOURCE))
                && event["package_id"].is_string(),
            "Mismatched SDK source"
        );
        let library: Vec<PathBuf> = serde_json::from_value(event["filenames"].clone())?;
        let mut linked = library
            .iter()
            .filter(|file| file.extension().is_some_and(|ext| ext == "rlib"));
        let file = linked.next().context("No SDK Rust library")?;
        ensure!(
            linked.next().is_none()
                && distinct.insert(file.clone())
                && file.parent() == Some(build.join("release/deps").as_path()),
            "Duplicate or mismatched SDK library"
        );
        let (dep_info, sources) = profiles::rust_inputs(root, build, event)?;
        let mut candidates = BTreeSet::new();
        for row in events.iter().filter(|row| {
            row["reason"] == "build-script-executed" && row["package_id"] == event["package_id"]
        }) {
            let output =
                Path::new(row["out_dir"].as_str().context("No SDK OUT_DIR")?).join(SDK_OUTPUT);
            ensure!(
                output.starts_with(build.join("release/build"))
                    && output.canonicalize()? == output
                    && output.is_file()
                    && output.metadata()?.len() <= 64 * 1024 * 1024
                    && candidates.insert(output),
                "Ambiguous or redirected SDK build script"
            );
        }
        let mut generated = sources
            .iter()
            .filter(|path| path.file_name().is_some_and(|name| name == SDK_OUTPUT));
        let output = generated
            .next()
            .context("No generated SDK identity in compiler dep-info")?;
        ensure!(
            generated.next().is_none() && candidates.contains(output),
            "Wrong SDK build script or ambiguous generated identity"
        );
        result.push(Artifact {
            library: file.clone(),
            output: output.clone(),
            sha256: digest(output)?,
            dep_info_sha256: digest(&dep_info)?,
        });
    }
    ensure!(!result.is_empty(), "No generated SDK identities");
    Ok(result)
}

pub(super) fn sdk_layout(
    root: &Path,
    deferred: &[Finding],
    current: Option<&ReleaseSet>,
) -> AnyhowResult<Option<SdkLayout>> {
    let Some(candidate) = deferred.iter().find(|row| {
        row.kind == "include_requires_expansion" && row.source == Path::new(SDK_SOURCE)
    }) else {
        return Ok(None);
    };
    let Some(release) = current else {
        return Ok(None);
    };
    let sdk = syn::parse_file(&fs::read_to_string(root.join(SDK_SOURCE))?)?;
    let calls: Vec<_> = sdk
        .items
        .iter()
        .find_map(|item| {
            let Item::Mod(module) = item else { return None };
            if module.ident != "sdk" {
                return None;
            }
            module.content.as_ref().map(|(_, items)| items)
        })
        .into_iter()
        .flatten()
        .filter_map(|item| match item {
            Item::Macro(item) if is_sdk_include(item) => Some(item),
            _ => None,
        })
        .collect();
    let [call] = calls.as_slice() else {
        return Ok(None);
    };
    ensure!(
        call.span().start().line == candidate.line,
        "SDK include does not match the current deferred site"
    );
    release.verify(&Default::default())?;
    let target = &release.roots.intermediates;
    let artifacts = generated(root, target, &release.events)?;
    let mut libraries = BTreeSet::new();
    for artifact in &artifacts {
        let library = &artifact.library;
        ensure!(
            libraries.insert(library)
                && library.parent() == Some(target.join("release/deps").as_path())
                && library.canonicalize()? == *library,
            "Invalid SDK release library identity"
        );
        let stem = library
            .file_stem()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("lib"))
            .context("Invalid SDK library file name")?;
        let dependencies = library.with_file_name(format!("{stem}.d"));
        let generated = &artifact.output;
        ensure!(
            generated.starts_with(target.join("release/build"))
                && generated.canonicalize()? == *generated
                && generated.file_name().is_some_and(|name| name == SDK_OUTPUT),
            "Generated SDK code escaped its Cargo OUT_DIR"
        );
        let input = fs::read(generated)?;
        ensure!(
            hex::encode(Sha256::digest(&input)) == artifact.sha256
                && hex::encode(Sha256::digest(fs::read(dependencies)?)) == artifact.dep_info_sha256,
            "Generated SDK source or compiler dependency information changed"
        );
        let file = syn::parse_file(std_str::from_utf8(&input)?)?;
        let mut constants = BTreeSet::new();
        for item in file.items {
            let Item::Const(value) = item else {
                anyhow::bail!("Unexpected item in the generated SDK include");
            };
            ensure!(
                matches!(value.vis, Visibility::Public(_))
                    && (matches!(&*value.expr, Expr::Lit(literal) if matches!(literal.lit, Lit::Str(_)))
                        || matches!(&*value.expr, Expr::Array(array) if array.elems.iter().all(|value| {
                            matches!(value, Expr::Lit(literal) if matches!(literal.lit, Lit::Int(_)))
                        })))
                    && constants.insert(value.ident.to_string()),
                "Unexpected generated SDK declaration"
            );
        }
        ensure!(
            file.attrs.is_empty()
                && constants.iter().map(String::as_str).eq([
                    "NATIVE_ABI_FINGERPRINT",
                    "SDK_BOOT_CONTRACT",
                    "SDK_BUILD_ID",
                    "SDK_VERSION",
                ]),
            "Generated SDK constant layout changed"
        );
    }
    ensure!(
        !artifacts.is_empty(),
        "The verified Release omitted its generated SDK Rust source"
    );
    Ok(Some(SdkLayout {
        line: candidate.line,
        artifacts,
    }))
}

fn is_sdk_include(item: &ItemMacro) -> bool {
    if !item.mac.path.is_ident("include") {
        return false;
    }
    let Ok(concat) = item.mac.parse_body::<ExprMacro>() else {
        return false;
    };
    if !concat.mac.path.is_ident("concat") {
        return false;
    }
    let Ok(args) = Punctuated::<Expr, Token![,]>::parse_terminated.parse2(concat.mac.tokens) else {
        return false;
    };
    let values: Vec<_> = args.iter().collect();
    let [Expr::Macro(directory), Expr::Lit(name)] = values.as_slice() else {
        return false;
    };
    directory.mac.path.is_ident("env")
        && directory
            .mac
            .parse_body::<LitStr>()
            .is_ok_and(|path| path.value() == "OUT_DIR")
        && matches!(&name.lit, Lit::Str(name) if name.value() == format!("/{SDK_OUTPUT}"))
}

#[cfg(test)]
mod tests {
    use super::is_sdk_include;

    #[test]
    fn sdk_include_is_exact() {
        assert!(is_sdk_include(&syn::parse_quote!(
            include!(concat!(env!("OUT_DIR"), "/sdk_build_identity.rs"));
        )));
        assert!(!is_sdk_include(&syn::parse_quote!(
            include!(concat!(env!("OTHER_DIR"), "/sdk_build_identity.rs"));
        )));
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/generated_sdk.rs"]
mod dependency_proof;
