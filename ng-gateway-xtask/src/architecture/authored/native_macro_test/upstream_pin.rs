//! Accept only the reviewed Tokio test-wrapper pin specialization.

use super::{bounded, checked_path, cut, Artifact, BoundFile, Build, ResultFact, Span, Unresolved};
use crate::verify::{
    abi::digest,
    execution::{CommandSpec, RunContext},
    receipts,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::{Path, PathBuf},
    time::Duration,
};

const PIN_HOST: &str = "host: aarch64-apple-darwin";
const PIN_COMPILER: &str = "commit-hash: 58cf8f9c35b355199727627d07ae34a4e2846d67";
const TOKIO_ROOT: &str = "third-party/tokio/src/lib.rs";
const PIN_FILE: &str = "third-party/tokio/src/macros/pin.rs";
const TEST_FILE: &str = "ng-gateway-core/tests/unit/southward/native_transport_meter.rs";
const TEST_ROOT: &str = "ng-gateway-core/src/lib.rs";
const TEST_CASE: &str =
    "southward::observer::native_transport_meter_tests::native_transport_reports_actual_bytes_to_its_original_channel";
const ITEM_SHA: &str = "aa2b2d382bcb7914eeadce5e303cc540b9f233c2ff9589119aed0c830477b206";
const TOKIO_ARCHIVE: &str = "ce3335fa71841cda333a58d7615b03901380ecf09d59b3296d21f8bbac0dde4e";
const MACROS_ARCHIVE: &str = "78773a2a397f451582ce068015985c33193cf6dea8b74d2a639fe457b2f07b0e";
const CORE_PIN: &str = "pin::Pin::new_unchecked";
const RENDERED: &str =
    "letmutbody=body;#[allow(unused_mut)]letmutbody=unsafe{$crate::macros::support::Pin::new_unchecked(&mutbody)};";
const FEATURES: &[&str] = &[
    "bytes",
    "default",
    "fs",
    "full",
    "io-std",
    "io-util",
    "libc",
    "macros",
    "mio",
    "net",
    "parking_lot",
    "process",
    "rt",
    "rt-multi-thread",
    "signal",
    "signal-hook-registry",
    "socket2",
    "sync",
    "time",
    "tokio-macros",
    "tracing",
];

const TOKIO_FILES: &[(&str, &str)] = &[
    (
        "third-party/tokio/Cargo.toml",
        "6e6a777fce6800a5ed2a0efb672d7751445556ee40d258157938ba4506b78c35",
    ),
    (
        TOKIO_ROOT,
        "a6c5c9ba1440bf38e3735ccbb87f26584b1940bcb478745b3fb4039291867bca",
    ),
    (
        "third-party/tokio/src/macros/mod.rs",
        "b223651ad1aa5e4fa41db463fabae4c8c6f7e1bfb43d6be2100db247fc6ef2b7",
    ),
    (
        PIN_FILE,
        "d8347f8258e8feccf56f132dadbfbe846d20fed3515e2211a4b41543177b2029",
    ),
    (
        "third-party/tokio/src/macros/support.rs",
        "a72af0f9f9d8b3471ad10e5b034b387ac0dc7598e82d364e8fc9a8281f142cfe",
    ),
];

const MACRO_FILES: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        "45090e160854dda1c61bc9d39f62a869be6ede2a9b3554e63917788349193d7c",
    ),
    (
        "src/lib.rs",
        "304421e2b501e4726b98048c75c70b6770b70aca77ead0a62c176d5b47759c1d",
    ),
    (
        "src/entry.rs",
        "ac69e6466141d17e31b69f4eb2e849406da8c0ea9bf83e8e5e9d120274b0b83d",
    ),
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Index {
    schema_version: u8,
    tokio: Artifact,
    tokio_macros: Artifact,
}

/// Cargo units from the real shared event prefix, scoped to pinned complete identity.
#[derive(Default)]
pub(super) struct Units {
    runtime: bool,
    macros: BTreeSet<PathBuf>,
}

impl Units {
    /// Observe pinned package identities without changing the general macro collector.
    pub(super) fn observe(&mut self, root: &Path, event: &Value) {
        if event["reason"] != "compiler-artifact" || event["profile"]["test"] != false {
            return;
        }
        let target = &event["target"];
        if target["name"] == "tokio"
            && target["kind"] == serde_json::json!(["lib"])
            && event["package_id"]
                .as_str()
                .is_some_and(|id| id.starts_with("path+file://") && id.ends_with("#1.53.3"))
            && event["manifest_path"].as_str() == root.join("third-party/tokio/Cargo.toml").to_str()
            && target["src_path"].as_str() == root.join(TOKIO_ROOT).to_str()
            && event["features"] == serde_json::json!(FEATURES)
        {
            self.runtime = true;
        }
        if target["name"] == "tokio_macros"
            && target["kind"] == serde_json::json!(["proc-macro"])
            && event["features"] == serde_json::json!([])
            && event["package_id"]
                == "registry+https://github.com/rust-lang/crates.io-index#tokio-macros@2.7.2"
        {
            if let Some(source) = target["src_path"].as_str() {
                let path = PathBuf::from(source);
                if path.parent().and_then(Path::parent).is_some_and(|package| {
                    event["manifest_path"].as_str() == package.join("Cargo.toml").to_str()
                }) {
                    self.macros.insert(path);
                }
            }
        }
    }
}

pub(super) struct Proof {
    index: Artifact,
    archives: Index,
    macros_root: PathBuf,
    sources: Vec<(PathBuf, &'static str)>,
}

#[derive(Serialize)]
pub(super) struct Confirmation {
    file: PathBuf,
    query: Span,
    definition: &'static str,
    definition_source: PathBuf,
    definition_token: Span,
    expanded_site: Span,
    typed_callee: &'static str,
    complete_output_sha256: String,
    test_selector: &'static str,
    exact_behavior_terminal_sha256: String,
    upstream_index_sha256: String,
}

fn eligible(toolchain: &str) -> bool {
    let mut hosts = toolchain.lines().filter(|line| line.starts_with("host:"));
    let mut compilers = toolchain
        .lines()
        .filter(|line| line.starts_with("commit-hash:"));
    hosts.next() == Some(PIN_HOST)
        && hosts.next().is_none()
        && compilers.next() == Some(PIN_COMPILER)
        && compilers.next().is_none()
}

/// Fetch only a pinned upstream archive if it is missing from the installed Cargo cache.
fn archive(
    run: &RunContext,
    folder: &Path,
    package: &str,
    version: &str,
    expected: &str,
) -> AnyhowResult<PathBuf> {
    const MAX_ARCHIVE: u64 = 16 * 1024 * 1024;
    let name = format!("{package}-{version}.crate");
    let output = folder.join(&name);
    let home = env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|p| Path::new(&p).join(".cargo")))
        .context("Missing Cargo home")?;
    let cached = home.join("registry/cache");
    if cached.is_dir() {
        for entry in cached.read_dir()? {
            let path = entry?.path().join(&name);
            if path.is_file()
                && path.canonicalize()? == path
                && path.metadata()?.len() <= MAX_ARCHIVE
                && digest(&path)? == expected
            {
                fs::copy(path, &output)?;
                break;
            }
        }
    }
    if !output.try_exists()? {
        ensure!(
            !env::var("CARGO_NET_OFFLINE").is_ok_and(|s| s.eq_ignore_ascii_case("true")),
            "Offline Cargo cache lacks reviewed {name}"
        );
        let mut curl = CommandSpec::tool("curl", folder, Duration::from_secs(20))?;
        curl.command()
            .args([
                "--disable",
                "--proto",
                "=https",
                "--fail",
                "--silent",
                "--show-error",
                "--max-filesize",
            ])
            .arg(MAX_ARCHIVE.to_string())
            .arg("--output")
            .arg(&output)
            .arg(format!("https://static.crates.io/crates/{package}/{name}"));
        curl.run(run, &folder.join(format!("download-{package}")), &[])?
            .require_success()?;
    }
    ensure!(
        output.canonicalize()? == output
            && output.metadata()?.len() <= MAX_ARCHIVE
            && digest(&output)? == expected,
        "Unverified Tokio archive {name}"
    );
    Ok(output)
}

pub(super) fn capture(
    root: &Path,
    folder: &Path,
    compiler: &str,
    run: &RunContext,
) -> AnyhowResult<()> {
    if !eligible(compiler) {
        return Ok(());
    }
    let mut index = json!({"schema_version":1});
    for (package, version, expected) in [
        ("tokio", "1.53.3", TOKIO_ARCHIVE),
        ("tokio-macros", "2.7.2", MACROS_ARCHIVE),
    ] {
        let path = archive(run, folder, package, version, expected)?;
        index[package.replace('-', "_")] =
            json!({"path":path.strip_prefix(root)?,"sha256":expected});
    }
    receipts::terminal(&folder.join("tokio-pin.json"), &index)
}

impl Proof {
    /// A different host always requires ordinary, fully resolved expansion evidence.
    pub(super) fn discover(
        root: &Path,
        build: &Build,
        units: &Units,
        folder: &Path,
    ) -> AnyhowResult<Option<Self>> {
        if !eligible(&build.toolchain) {
            return Ok(None);
        }
        let relative = folder.strip_prefix(root)?.join("tokio-pin.json");
        let path = checked_path(root, &relative)?;
        let bytes = bounded(&path)?;
        let archives: Index = serde_json::from_slice(&bytes)?;
        ensure!(
            archives.schema_version == 1
                && archives.tokio.sha256 == TOKIO_ARCHIVE
                && archives.tokio_macros.sha256 == MACROS_ARCHIVE,
            "Tokio pin evidence does not identify the reviewed crates.io archives"
        );
        if !units.runtime || units.macros.len() != 1 {
            return Ok(None);
        }
        let macros_root = units
            .macros
            .first()
            .context("Missing pinned Tokio macro root")?;
        let macro_package = macros_root
            .parent()
            .and_then(Path::parent)
            .context("Pinned Tokio macro package has no real root")?;
        let mut sources = Vec::new();
        for &(name, sha) in TOKIO_FILES {
            if build
                .inputs_sha256
                .get(Path::new(name))
                .and_then(Option::as_deref)
                != Some(sha)
            {
                return Ok(None);
            }
            sources.push((root.join(name), sha));
        }
        sources.extend(
            MACRO_FILES
                .iter()
                .map(|&(name, sha)| (macro_package.join(name), sha)),
        );
        let proof = Self {
            index: Artifact {
                path: relative,
                sha256: hash(&bytes),
                bytes: Some(u64::try_from(bytes.len())?),
            },
            archives,
            macros_root: macros_root.clone(),
            sources,
        };
        proof.verify_current(root)?;
        Ok(Some(proof))
    }

    /// Check the exact approved inputs on both sides of normal verification.
    pub(super) fn verify_current(&self, root: &Path) -> AnyhowResult<()> {
        for artifact in [
            &self.index,
            &self.archives.tokio,
            &self.archives.tokio_macros,
        ] {
            artifact.verified_path(root)?;
        }
        for (path, sha) in &self.sources {
            ensure!(
                path.canonicalize()? == *path && hash(&bounded(path)?) == *sha,
                "Published Tokio pin input changed: {}",
                path.display()
            );
        }
        Ok(())
    }

    /// Consume only this exact authored case, never a general generated or vendor boundary.
    pub(super) fn confirm(
        &self,
        root: &Path,
        sysroot: &Path,
        pending: &Unresolved,
        bound: &BoundFile,
        behavior: &BTreeMap<(PathBuf, String), String>,
    ) -> Option<Confirmation> {
        let pin_file = root.join(PIN_FILE);
        let keyword = Span { start: 47, end: 53 };
        if pending.file != Path::new(TEST_FILE)
            || pending.reason != "generated_vendor_or_unlowered_test_boundary"
            || pending.definition.as_deref() != Some("macros::pin::pin")
            || pending.definition_source.as_ref() != Some(&pin_file)
            || pending.expanded_site != Some(keyword)
            || pending.exact_source.is_some()
            || bound.unit.target_source != root.join(TEST_ROOT)
            || bound.module.segments != ["southward", "observer", "native_transport_meter_tests"]
        {
            return None;
        }
        let terminal = behavior.get(&(bound.unit.executable.clone(), TEST_CASE.into()))?;
        let source = fs::read_to_string(root.join(TEST_FILE)).ok()?;
        if hash(cut(&source, pending.query)?.as_bytes()) != ITEM_SHA {
            return None;
        }
        let ResultFact::ExpandedMacro {
            span,
            attribute_item: None,
            expansions,
        } = bound.attributes.get(&pending.query)?
        else {
            return None;
        };
        let parent = expansions.first()?;
        let parent_source = parent.definition_source.as_ref()?;
        if *span != pending.query
            || parent.parent_expansion.is_some()
            || parent.invocation != pending.query
            || parent.crate_root != self.macros_root
            || parent.definition != "test"
            || parent_source.path != self.macros_root
            || parent_source.span
                != (Span {
                    start: 9896,
                    end: 15540,
                })
        {
            return None;
        }
        let mut selected = expansions
            .iter()
            .enumerate()
            .filter(|(_, hit)| hit.definition == "macros::pin::pin");
        let (index, pin) = selected.next()?;
        let definition = pin.definition_source.as_ref()?;
        let [block] = pin.native_unsafe_blocks.as_slice() else {
            return None;
        };
        let fact = block.generated_template_call.as_ref()?;
        let token = Span {
            start: 3165,
            end: 3171,
        };
        if selected.next().is_some()
            || pin.parent_expansion != Some(0)
            || expansions
                .iter()
                .any(|child| child.parent_expansion == Some(index))
            || pin.crate_root != root.join(TOKIO_ROOT)
            || definition.path != pin_file
            || definition.span
                != (Span {
                    start: 0,
                    end: 3408,
                })
            || pin.output_bytes != RENDERED.len()
            || pin.native_template_output.as_deref() != Some(RENDERED)
            || !block.lowered
            || block.exact_token_origin.is_some()
            || block.span != keyword
            || block.block
                != (Span {
                    start: 47,
                    end: 108,
                })
            || fact.template_token.path != pin_file
            || fact.template_token.span != token
            || fact.callee.crate_root != sysroot.join("core/src/lib.rs")
            || fact.callee.definition != CORE_PIN
            || fact.mutable_local_argument != "body"
        {
            return None;
        }
        Some(Confirmation {
            file: pending.file.clone(),
            query: pending.query,
            definition: "macros::pin::pin",
            definition_source: pin_file,
            definition_token: token,
            expanded_site: keyword,
            typed_callee: CORE_PIN,
            complete_output_sha256: hash(RENDERED.as_bytes()),
            test_selector: TEST_CASE,
            exact_behavior_terminal_sha256: terminal.clone(),
            upstream_index_sha256: self.index.sha256.clone(),
        })
    }
}

fn hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::{eligible, PIN_COMPILER, PIN_HOST};
    #[test]
    fn only_the_exact_reviewed_host_and_compiler_can_use_the_tokio_specialization() {
        assert!(eligible(&format!("{PIN_COMPILER}\n{PIN_HOST}\n")));
        for value in [
            format!("{PIN_COMPILER}\nhost: x86_64-apple-darwin"),
            format!("{PIN_COMPILER}\nhost: aarch64-unknown-linux-gnu"),
            format!("commit-hash: 0123456789\n{PIN_HOST}"),
            format!("{PIN_COMPILER}\n{PIN_HOST}\nhost: another"),
            format!("{PIN_COMPILER}\n{PIN_COMPILER}\n{PIN_HOST}"),
        ] {
            assert!(!eligible(&value), "{value}");
        }
    }
}
