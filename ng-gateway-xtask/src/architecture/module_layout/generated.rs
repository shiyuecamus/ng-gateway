//! Verify the generated SDK include against the Rust files used by Cargo.

use super::Finding;
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    env, fs,
    path::{Path, PathBuf},
    process::Command,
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

pub(super) fn sdk_layout(root: &Path, deferred: &[Finding]) -> AnyhowResult<Option<SdkLayout>> {
    let Some(candidate) = deferred.iter().find(|row| {
        row.kind == "include_requires_expansion" && row.source == Path::new(SDK_SOURCE)
    }) else {
        return Ok(None);
    };
    if env::var_os("NG_GATEWAY_P01_BUILD_RECEIPT").is_none() {
        return Ok(None);
    }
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
    let output = Command::new("python3.13")
        .args([
            "-B",
            "ng-gateway-xtask/verification/architecture/non_module_sources.py",
            "--sdk-generated",
        ])
        .current_dir(root)
        .output()
        .context("Read generated SDK Rust file identities")?;
    ensure!(
        output.status.success(),
        "Generated SDK layout proof failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let artifacts: Vec<Artifact> = serde_json::from_slice(&output.stdout)?;
    let target = env::var_os("CARGO_TARGET_DIR")
        .map_or_else(|| root.join("target"), PathBuf::from)
        .canonicalize()?;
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
