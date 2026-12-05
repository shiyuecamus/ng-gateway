//! Reconcile selected native macro inputs in a separately verified Cargo test context.

use crate::architecture::{
    authored::native_macro_test::upstream_pin::{Confirmation, Proof},
    semantic_receipt,
    workspace::Member,
};
use syn::ItemFn;
mod cargo;
mod upstream_pin;

use self::cargo::{host, units, Build, CargoUnit, Terminal};
use super::{
    super::{
        semantic_receipt::{checked_path, standard_library_source, Identity, SourceManifest, Span},
        workspace::Workspace,
    },
    native_macro_inputs::Candidate,
    native_macro_policy::{cut, encloses, Confirmed, Expansion},
    native_review::{current_compiler, Artifact, TestWitness},
    SourceFinding, SourceNativeMacroCandidate, NATIVE_SAFETY,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fs::{self, File},
    io::Read,
    mem,
    path::{Path, PathBuf},
};

const EVIDENCE: &str = "NG_GATEWAY_NATIVE_TEST_MACRO_EVIDENCE";
const CAPTURE: &str = "ng-gateway-xtask/verification/architecture/capture_native_test_macros.py";
const MAXIMUM: u64 = 64 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    schema_version: u8,
    build: Artifact,
    cargo_events: Artifact,
    cargo_terminal: Artifact,
    workspace_tests: Artifact,
    semantic_tool: Artifact,
    semantic_terminal: Artifact,
    request: Artifact,
    raw: Artifact,
    source_manifest: Artifact,
    behavior: Vec<TestWitness>,
}

#[derive(Deserialize, PartialEq)]
struct Mode {
    target: Option<String>,
    features: Vec<String>,
    no_default_features: bool,
    all_targets: bool,
    test_cfg: bool,
}

#[derive(Deserialize)]
struct Request {
    workspace: PathBuf,
    #[serde(flatten)]
    mode: Mode,
    files: Vec<RequestFile>,
}

#[derive(Deserialize)]
struct RequestFile {
    file: PathBuf,
    queries: Vec<Query>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Query {
    ModuleContexts,
    ExpandMacro { span: Span, native_blocks: bool },
    ExpandAttribute { span: Span, native_blocks: bool },
}

#[derive(Deserialize)]
struct Analysis {
    #[serde(flatten)]
    mode: Mode,
    files: Vec<AnalysisFile>,
}

#[derive(Deserialize)]
struct AnalysisFile {
    file: PathBuf,
    results: Vec<ResultFact>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ResultFact {
    ModuleContexts {
        contexts: Vec<Module>,
    },
    ExpandedMacro {
        span: Span,
        attribute_item: Option<Span>,
        expansions: Vec<Expansion>,
    },
}

#[derive(Deserialize, Serialize)]
struct Module {
    crate_root: PathBuf,
    edition: String,
    segments: Vec<String>,
    cfg_flags: BTreeSet<String>,
    cfg_values: BTreeMap<String, Vec<String>>,
}

struct BoundFile {
    module: Module,
    unit: Unit,
    calls: BTreeMap<Span, ResultFact>,
    attributes: BTreeMap<Span, ResultFact>,
}

#[derive(Clone, Serialize)]
struct Unit {
    package_id: String,
    manifest: PathBuf,
    cargo_target: String,
    target_source: PathBuf,
    features: Vec<String>,
    executable: PathBuf,
    executable_sha256: String,
}

#[derive(Serialize)]
pub(super) struct Report {
    scope: &'static str,
    evidence_sha256: String,
    cargo_source_sha256: String,
    capture_features: Vec<String>,
    behavior_bound_items: usize,
    confirmed: Vec<TestFact>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    upstream_verified: Vec<Confirmation>,
    unresolved: Vec<Unresolved>,
}

#[derive(Serialize)]
struct TestFact {
    #[serde(flatten)]
    macro_fact: Confirmed,
    unit: Unit,
    test_selector: String,
    exact_behavior_terminal_sha256: Option<String>,
}

#[derive(Serialize)]
struct Unresolved {
    file: PathBuf,
    query: Span,
    definition: Option<String>,
    definition_source: Option<PathBuf>,
    expanded_site: Option<Span>,
    exact_source: Option<(PathBuf, Span)>,
    reason: &'static str,
}

pub(super) struct Scope {
    input: Envelope,
    path: PathBuf,
    manifest: SourceManifest,
    sysroot: PathBuf,
    files: BTreeMap<PathBuf, BoundFile>,
    behavior: BTreeMap<(PathBuf, String), String>,
    compiler: String,
    tokio_macros: BTreeSet<PathBuf>,
    upstream_pin: Option<Proof>,
    report: Report,
}

impl Scope {
    pub(super) fn discover(root: &Path, workspace: &Workspace) -> AnyhowResult<Option<Self>> {
        let Some(relative) = env::var_os(EVIDENCE) else {
            return Ok(None);
        };
        let path = checked_path(root, Path::new(&relative))?;
        let bytes = bounded(&path)?;
        let input: Envelope = serde_json::from_slice(&bytes)?;
        ensure!(
            input.schema_version == 1,
            "Unknown native test macro evidence schema"
        );
        let manifest: SourceManifest = decode(root, &input.source_manifest)?;
        manifest.verify(root)?;
        let build: Build = decode(root, &input.build)?;
        let compiler = current_compiler(root)?;
        ensure!(
            build.schema_version == 1
                && build.phase == "P01"
                && build.root == root
                && build.profile == "release"
                && build.feature_selection == "all-features"
                && build.toolchain == compiler
                && build.inputs_sha256 == manifest.inputs_sha256,
            "Native test macro build uses another source, toolchain or profile"
        );
        let units = units(root, &input, &build)?;
        let upstream_pin = Proof::discover(root, &build, &units.upstream_pin)?;
        let tool = input.semantic_tool.verified_path(root)?;
        let request_path = input.request.verified_path(root)?;
        let raw_path = input.raw.verified_path(root)?;
        let runner = checked_path(root, Path::new(CAPTURE))?;
        ensure!(
            manifest
                .inputs_sha256
                .get(Path::new(CAPTURE))
                .and_then(Option::as_ref)
                .is_some(),
            "Native test macro capture driver missing from the shared source"
        );
        for producer in [
            "ng-gateway-xtask/semantic/src/main.rs",
            "ng-gateway-xtask/semantic/src/expansions.rs",
            "ng-gateway-xtask/semantic/src/native_macro_blocks.rs",
        ] {
            ensure!(
                manifest
                    .inputs_sha256
                    .get(Path::new(producer))
                    .and_then(Option::as_ref)
                    .is_some(),
                "Native test macro source scope omits its producer"
            );
        }
        let terminal: Terminal = decode(root, &input.semantic_terminal)?;
        let tail: Vec<_> = terminal.argv.iter().skip(1).map(String::as_str).collect();
        ensure!(
            terminal.cwd == root
                && terminal.argv.first().is_some_and(|exe| Path::new(exe)
                    .file_name()
                    .is_some_and(|name| name == "python3.13"))
                && terminal.state == "PASSED"
                && terminal.exit_code == 0
                && terminal
                    .unretired_group_members_after_leader_exit
                    .is_empty()
                && terminal.log.path == raw_path
                && terminal.log.sha256 == input.raw.sha256
                && tail
                    == [
                        "-B",
                        runner.to_str().context("Capture path is not UTF-8")?,
                        "--worker",
                        tool.to_str().context("Semantic tool path is not UTF-8")?,
                        request_path
                            .to_str()
                            .context("Macro request path is not UTF-8")?,
                    ],
            "Raw test macro data lacks its actual capture terminal"
        );
        let request: Request = serde_json::from_slice(&bounded(&request_path)?)?;
        let analysis: Analysis = serde_json::from_slice(&bounded(&raw_path)?)?;
        ensure!(
            request.workspace == root
                && request.mode == analysis.mode
                && analysis.mode.target.is_none()
                && analysis.mode.all_targets
                && analysis.mode.test_cfg
                && !analysis.mode.no_default_features,
            "Expected the selected host test HIR context"
        );
        ensure!(
            !request.files.is_empty() && request.files.len() == analysis.files.len(),
            "Actual test macro capture omitted source files"
        );
        let (arch, os) = host(&compiler)?;
        let mut files = BTreeMap::new();
        let mut required_features =
            BTreeSet::from([String::from("serde_json/arbitrary_precision")]);
        let mut report = Report {
            scope: "selected_test_cfg_native_macro_coordinates",
            evidence_sha256: hex::encode(Sha256::digest(&bytes)),
            cargo_source_sha256: build.source_sha256.clone(),
            capture_features: analysis.mode.features.clone(),
            behavior_bound_items: 0,
            confirmed: Vec::new(),
            upstream_verified: Vec::new(),
            unresolved: Vec::new(),
        };
        for (expected, actual) in request.files.into_iter().zip(analysis.files) {
            ensure!(
                expected.file == actual.file,
                "Test macro source order changed"
            );
            let file = expected.file;
            let raw = checked_path(root, &file)?;
            ensure!(
                manifest
                    .inputs_sha256
                    .get(&file)
                    .and_then(Option::as_ref)
                    .is_some(),
                "Test Rust source is outside the bound compile input set"
            );
            let owner = workspace
                .source_owner(&raw)
                .context("Test Rust file has no declared package")?;
            let (bound, unresolved) = bind_file(
                root,
                owner,
                &file,
                expected.queries,
                actual.results.into_iter(),
                CargoContext {
                    units: &units.tests,
                    build: &build,
                    arch,
                    os,
                },
            )?;
            required_features.extend(
                bound
                    .unit
                    .features
                    .iter()
                    .map(|feature| format!("{}/{feature}", owner.name)),
            );
            ensure!(
                files.insert(file, bound).is_none(),
                "A test macro source is repeated"
            );
            report.unresolved.extend(unresolved);
        }
        ensure!(
            analysis.mode.features == required_features.into_iter().collect::<Vec<_>>(),
            "Test macro HIR request does not match its actual Cargo unit features"
        );
        let mut behavior = BTreeMap::new();
        for witness in &input.behavior {
            ensure!(
                witness.build.path == input.build.path
                    && witness.build.sha256 == input.build.sha256,
                "Test macro behavior is from a different Release"
            );
            let artifact = witness.executable.verified_path(root)?;
            ensure!(
                files.values().any(|f| f.unit.executable == artifact),
                "Test macro behavior names an unrelated libtest"
            );
            witness.verify(root, &compiler, &BTreeMap::new())?;
            ensure!(
                behavior
                    .insert(
                        (artifact, witness.case.clone()),
                        witness.terminal.sha256.clone()
                    )
                    .is_none(),
                "Test macro behavior case is repeated"
            );
        }
        Ok(Some(Self {
            input,
            path,
            manifest,
            sysroot: standard_library_source(root)?,
            files,
            behavior,
            compiler,
            tokio_macros: units.tokio_macros,
            upstream_pin,
            report,
        }))
    }

    pub(super) fn claim(
        &mut self,
        root: &Path,
        row: &SourceNativeMacroCandidate<'_>,
    ) -> AnyhowResult<Option<(&'static str, bool)>> {
        let Some(file) = self.files.get_mut(&row.file) else {
            return Ok(None);
        };
        let candidate = &row.candidate;
        let callee: Span = candidate.callee.into();
        let Some(raw) = file.calls.remove(&callee) else {
            return Ok(None);
        };
        let source = fs::read_to_string(checked_path(root, &row.file)?)?;
        let Some((macro_fact, case)) = reconcile(
            root,
            &self.sysroot,
            &source,
            row,
            file,
            raw,
            &self.tokio_macros,
        )?
        else {
            self.report.unresolved.push(Unresolved {
                file: row.file.clone(),
                query: callee,
                definition: None,
                definition_source: None,
                expanded_site: None,
                exact_source: None,
                reason: "test_expansion_has_no_complete_exact_authored_origin",
            });
            return Ok(None);
        };
        let terminal = self
            .behavior
            .get(&(file.unit.executable.clone(), case.clone()))
            .cloned();
        let ready = terminal.is_some();
        self.report.confirmed.push(TestFact {
            macro_fact,
            unit: file.unit.clone(),
            test_selector: case,
            exact_behavior_terminal_sha256: terminal,
        });
        Ok(Some((
            "Compiled test Rust macro input requires a source-bound boundary audit",
            ready,
        )))
    }

    pub(super) fn finish(&mut self, root: &Path, findings: &[SourceFinding<'_>]) -> Report {
        let authored = findings
            .iter()
            .filter(|row| row.finding.rule_id == NATIVE_SAFETY)
            .map(|row| {
                (
                    root.join(&row.file),
                    Span {
                        start: row.finding.byte_start,
                        end: row.finding.byte_end,
                    },
                )
            })
            .collect::<BTreeSet<_>>();
        let mut upstream_verified = Vec::new();
        self.report.unresolved.retain(|pending| {
            if pending
                .exact_source
                .as_ref()
                .is_some_and(|origin| authored.contains(origin))
            {
                return false;
            }
            let proof = self.upstream_pin.as_ref().and_then(|proof| {
                proof.confirm(
                    root,
                    &self.sysroot,
                    pending,
                    self.files.get(&pending.file)?,
                    &self.behavior,
                )
            });
            if let Some(proof) = proof {
                upstream_verified.push(proof);
                return false;
            }
            true
        });

        for (file, facts) in &self.files {
            for query in facts.calls.keys() {
                self.report.unresolved.push(Unresolved {
                    file: file.clone(),
                    query: *query,
                    definition: None,
                    definition_source: None,
                    expanded_site: None,
                    exact_source: None,
                    reason: "test_reply_without_matching_authored_callee",
                });
            }
        }
        self.report.behavior_bound_items = self
            .report
            .confirmed
            .iter()
            .filter(|f| f.exact_behavior_terminal_sha256.is_some())
            .map(|f| (&f.macro_fact.file, f.macro_fact.item))
            .collect::<BTreeSet<_>>()
            .len();
        Report {
            scope: self.report.scope,
            evidence_sha256: self.report.evidence_sha256.clone(),
            cargo_source_sha256: self.report.cargo_source_sha256.clone(),
            capture_features: self.report.capture_features.clone(),
            behavior_bound_items: self.report.behavior_bound_items,
            confirmed: mem::take(&mut self.report.confirmed),
            upstream_verified,
            unresolved: mem::take(&mut self.report.unresolved),
        }
    }

    pub(super) fn verify_current(
        &self,
        root: &Path,
        production: Option<&Identity>,
    ) -> AnyhowResult<()> {
        ensure!(
            production
                .is_none_or(|scope| scope.executable_sha256() == self.input.semantic_tool.sha256),
            "Selected production and test macro captures use different semantic binaries"
        );
        ensure!(
            self.report.evidence_sha256 == hex::encode(Sha256::digest(bounded(&self.path)?)),
            "Test macro evidence index changed during inspection"
        );
        for artifact in [
            &self.input.build,
            &self.input.cargo_events,
            &self.input.cargo_terminal,
            &self.input.workspace_tests,
            &self.input.semantic_tool,
            &self.input.semantic_terminal,
            &self.input.request,
            &self.input.raw,
            &self.input.source_manifest,
        ] {
            artifact.verified_path(root)?;
        }
        for test in &self.input.behavior {
            test.verify(root, &self.compiler, &BTreeMap::new())?;
        }
        if let Some(proof) = &self.upstream_pin {
            proof.verify_current(root)?;
        }
        self.manifest.verify(root)
    }
}

fn bounded(path: &Path) -> AnyhowResult<Vec<u8>> {
    let file = File::open(path)?;
    let mut bytes = Vec::new();
    file.take(MAXIMUM + 1).read_to_end(&mut bytes)?;
    ensure!(
        u64::try_from(bytes.len())? <= MAXIMUM,
        "Native test macro evidence exceeds read limit"
    );
    Ok(bytes)
}

fn decode<T: DeserializeOwned>(root: &Path, artifact: &Artifact) -> AnyhowResult<T> {
    Ok(serde_json::from_slice(&bounded(
        &artifact.verified_path(root)?,
    )?)?)
}

struct CargoContext<'a> {
    units: &'a [CargoUnit],
    build: &'a Build,
    arch: &'a str,
    os: &'a str,
}

fn bind_file(
    root: &Path,
    owner: &Member,
    file: &Path,
    queries: Vec<Query>,
    mut facts: impl Iterator<Item = ResultFact>,
    cargo: CargoContext<'_>,
) -> AnyhowResult<(BoundFile, Vec<Unresolved>)> {
    let mut queries = queries.into_iter();
    let (Some(Query::ModuleContexts), Some(ResultFact::ModuleContexts { contexts })) =
        (queries.next(), facts.next())
    else {
        anyhow::bail!("Test macro file requires its actual compiled module context");
    };
    let [module]: [Module; 1] = contexts
        .try_into()
        .ok()
        .context("Ambiguous test module context")?;
    let mut declared = owner
        .targets
        .iter()
        .filter(|t| t.src_path == module.crate_root);
    let target = declared
        .next()
        .context("No declared Cargo test crate root")?;
    ensure!(
        declared.next().is_none(),
        "Ambiguous declared Cargo test crate root"
    );
    let mut matches = cargo.units.iter().filter(|unit| {
        unit.package_id == owner.id
            && unit.manifest_path == owner.manifest_path
            && unit.target.name == target.name
            && unit.target.src_path == target.src_path
            && unit.target.kind == target.kind
            && unit.target.edition == target.edition
            && (target.kind == ["lib"] || target.kind == ["test"])
            && unit.profile.test
            && unit.profile.opt_level == "s"
    });
    let found = matches
        .next()
        .context("No matching real Release Cargo libtest artifact")?;
    ensure!(
        matches.next().is_none(),
        "Ambiguous Release Cargo libtest artifact"
    );
    let binary = found
        .executable
        .as_ref()
        .context("Cargo test unit has no executable")?;
    let relative = binary
        .strip_prefix(root)
        .context("Cargo test artifact escaped project")?;
    let path = checked_path(root, relative)?;
    let executable_sha256 = semantic_receipt::digest(&path)?;
    let features = module
        .cfg_values
        .get("feature")
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    ensure!(
        path.starts_with(cargo.build.target.join("release"))
            && cargo.build.executables_sha256.get(binary) == Some(&executable_sha256)
            && module.edition == target.edition
            && module.cfg_flags.contains("test")
            && module.cfg_flags.contains("debug_assertions") == found.profile.debug_assertions
            && features.iter().collect::<BTreeSet<_>>()
                == found.features.iter().collect::<BTreeSet<_>>()
            && module
                .cfg_values
                .get("target_arch")
                .is_some_and(|v| v == &[cargo.arch])
            && module
                .cfg_values
                .get("target_os")
                .is_some_and(|v| v == &[cargo.os]),
        "Test macro HIR cfg or executable differs from the real Cargo unit"
    );
    let unit = Unit {
        package_id: owner.id.clone(),
        manifest: owner.manifest_path.clone(),
        cargo_target: target.name.clone(),
        target_source: target.src_path.clone(),
        features: found.features.clone(),
        executable: path,
        executable_sha256,
    };
    let mut bound = BoundFile {
        module,
        unit,
        calls: BTreeMap::new(),
        attributes: BTreeMap::new(),
    };
    let mut unresolved = Vec::new();
    for query in queries {
        let fact = facts
            .next()
            .context("Test macro capture omitted a requested result")?;
        let ResultFact::ExpandedMacro {
            span, expansions, ..
        } = &fact
        else {
            anyhow::bail!("Unexpected test macro query result");
        };
        let is_attribute = matches!(query, Query::ExpandAttribute { .. });
        for (idx, expansion) in expansions.iter().enumerate() {
            match expansion.parent_expansion {
                Some(parent) => ensure!(
                    parent < idx
                        && encloses(
                            Span {
                                start: 0,
                                end: expansions[parent].output_bytes
                            },
                            expansion.invocation
                        ),
                    "Invalid nested test macro expansion ancestry"
                ),
                None => ensure!(idx == 0, "Test macro returned multiple outer expansions"),
            }
            for block in &expansion.native_unsafe_blocks {
                ensure!(
                    encloses(
                        Span {
                            start: 0,
                            end: expansion.output_bytes
                        },
                        block.block
                    ) && encloses(block.block, block.span),
                    "Invalid test macro block span"
                );
                if block.exact_token_origin.is_none() || !block.lowered || is_attribute {
                    unresolved.push(Unresolved {
                        file: file.to_owned(),
                        query: *span,
                        definition: Some(expansion.definition.clone()),
                        definition_source: expansion
                            .definition_source
                            .as_ref()
                            .map(|p| p.path.clone()),
                        expanded_site: Some(block.span),
                        exact_source: if is_attribute && block.lowered {
                            block
                                .exact_token_origin
                                .as_ref()
                                .map(|origin| (origin.path.clone(), origin.span))
                        } else {
                            None
                        },
                        reason: if is_attribute
                            && block.lowered
                            && block.exact_token_origin.is_some()
                        {
                            "attribute_token_not_in_the_selected_authored_boundary"
                        } else {
                            "generated_vendor_or_unlowered_test_boundary"
                        },
                    });
                }
            }
        }
        let call_span = *span;
        let destination = match query {
            Query::ExpandMacro {
                span: asked,
                native_blocks: true,
            } if asked == *span => &mut bound.calls,
            Query::ExpandAttribute {
                span: asked,
                native_blocks: true,
            } if asked == *span => &mut bound.attributes,
            _ => anyhow::bail!("Request did not ask for this exact test macro fact"),
        };
        ensure!(
            destination.insert(call_span, fact).is_none(),
            "Duplicate test macro query result"
        );
    }
    ensure!(
        facts.next().is_none(),
        "Test macro capture added an unexpected result"
    );
    Ok((bound, unresolved))
}

fn reconcile(
    root: &Path,
    sysroot: &Path,
    source: &str,
    row: &SourceNativeMacroCandidate<'_>,
    file: &BoundFile,
    fact: ResultFact,
    tokio_macros: &BTreeSet<PathBuf>,
) -> AnyhowResult<Option<(Confirmed, String)>> {
    let ResultFact::ExpandedMacro {
        span,
        attribute_item,
        expansions,
    } = fact
    else {
        return Ok(None);
    };
    let candidate = &row.candidate;
    let invocation: Span = candidate.invocation.into();
    let Some(item) = candidate.native_item.map(Span::from) else {
        return Ok(None);
    };
    let Some(text) = cut(source, item) else {
        return Ok(None);
    };
    let fn_item: ItemFn = match syn::parse_str(text) {
        Ok(item) => item,
        Err(_) => return Ok(None),
    };
    let Some(case) = test_selector(&file.module, candidate, &fn_item) else {
        return Ok(None);
    };
    let Some(outer) = expansions.first() else {
        return Ok(None);
    };
    if !fn_item.attrs.iter().any(|attr| {
        attr.path().is_ident("test")
            || attr
                .path()
                .segments
                .iter()
                .map(|p| p.ident.to_string())
                .eq(["tokio".to_owned(), "test".to_owned()])
    }) || span != candidate.callee.into()
        || !candidate.unparsed_inputs.is_empty()
        || !encloses(item, invocation)
        || !encloses(invocation, span)
    {
        return Ok(None);
    }
    if let Some(attribute) = attribute_item {
        let Some(ResultFact::ExpandedMacro {
            expansions: attr,
            attribute_item: None,
            ..
        }) = file.attributes.get(&attribute)
        else {
            return Ok(None);
        };
        if attribute != item
            || attr.first().is_none_or(|first| {
                first.invocation != item
                    || first.definition != "test"
                    || !tokio_macros.contains(&first.crate_root)
                    || first.parent_expansion.is_some()
            })
            || attr
                .iter()
                .filter(|child| child.parent_expansion == Some(0) && child.same_output(outer))
                .count()
                != 1
        {
            return Ok(None);
        }
    } else if outer.invocation != invocation {
        return Ok(None);
    }
    let (name, crate_name, definition, definition_source) = match cut(source, span) {
        Some("assert_eq") => (
            "assert_eq",
            "core",
            "macros::assert_eq",
            "core/src/macros/mod.rs",
        ),
        Some("assert") => (
            "assert",
            "core",
            "macros::builtin::assert",
            "core/src/macros/mod.rs",
        ),
        Some("format") => ("format", "alloc", "macros::format", "alloc/src/macros.rs"),
        _ => return Ok(None),
    };
    if !cut(source, invocation).is_some_and(|v| v.starts_with(&format!("{name}!(")))
        || !outer.is_standard(sysroot, crate_name, definition, definition_source)?
    {
        return Ok(None);
    }
    if !complete_chain(sysroot, name, &expansions)? {
        return Ok(None);
    }
    let mut seen = BTreeSet::new();
    for expansion in &expansions {
        if !expansion.crate_root.starts_with(sysroot) {
            return Ok(None);
        }
        for block in &expansion.native_unsafe_blocks {
            let Some(origin) = &block.exact_token_origin else {
                return Ok(None);
            };
            if !block.lowered
                || origin.path != root.join(&row.file)
                || !encloses(invocation, origin.span)
                || cut(source, origin.span) != Some("unsafe")
                || block.span.end - block.span.start != "unsafe".len()
                || !seen.insert(origin.span)
            {
                return Ok(None);
            }
        }
    }
    let expected: BTreeSet<_> = candidate
        .unsafe_keywords
        .iter()
        .copied()
        .map(Span::from)
        .collect();
    if seen.is_empty() || seen != expected || seen.len() != candidate.unsafe_keywords.len() {
        return Ok(None);
    }
    Ok(Some((
        Confirmed {
            file: row.file.clone(),
            callee: span,
            invocation,
            item,
            item_sha256: hex::encode(Sha256::digest(text.as_bytes())),
            sites: seen.into_iter().collect(),
        },
        case,
    )))
}

/// Qualify the case with both the file-backed and the inline authored modules.
fn test_selector(module: &Module, candidate: &Candidate, item: &ItemFn) -> Option<String> {
    if !candidate.module_function {
        return None;
    }
    let leaf = item.sig.ident.to_string();
    Some(
        module
            .segments
            .iter()
            .chain(&candidate.module)
            .map(String::as_str)
            .chain([leaf.as_str()])
            .collect::<Vec<_>>()
            .join("::"),
    )
}

fn complete_chain(sysroot: &Path, name: &str, expansions: &[Expansion]) -> AnyhowResult<bool> {
    match (name, expansions) {
        ("assert_eq", [_]) => Ok(true),
        ("assert", [_, matches, panic]) => Ok(matches.parent_expansion == Some(0)
            && panic.parent_expansion == Some(0)
            && matches.is_standard(
                sysroot,
                "core",
                "macros::matches",
                "core/src/macros/mod.rs",
            )?
            && panic.is_standard(sysroot, "core", "panic::panic_2021", "core/src/panic.rs")?),
        ("format", [_, arguments]) => Ok(arguments.parent_expansion == Some(0)
            && arguments.is_standard(
                sysroot,
                "core",
                "macros::builtin::format_args",
                "core/src/macros/mod.rs",
            )?),
        _ => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::{cut, test_selector, Module, Span};
    use crate::architecture::authored;
    use anyhow::{Context, Result as AnyhowResult};
    use std::{
        collections::{BTreeMap, BTreeSet},
        path::PathBuf,
    };

    #[test]
    fn distinguishes_test_item_owners() -> AnyhowResult<()> {
        let source = r#"
#[test]
fn case() { assert_eq!(unsafe { *std::ptr::addr_of!(0) }, 0); }

mod nested {
    #[test]
    fn case() { assert_eq!(unsafe { *std::ptr::addr_of!(1) }, 1); }
}

fn helper() {
    #[test]
    fn case() { assert_eq!(unsafe { *std::ptr::addr_of!(2) }, 2); }

    mod local {
        #[test]
        fn case() { assert_eq!(unsafe { *std::ptr::addr_of!(3) }, 3); }
    }
}
"#;
        let module = Module {
            crate_root: PathBuf::from("fixture.rs"),
            edition: "2021".into(),
            segments: vec!["module".into()],
            cfg_flags: BTreeSet::new(),
            cfg_values: BTreeMap::new(),
        };
        let inspected = authored::inspect(source, None, false, None)?;
        let selectors = inspected
            .native_macro_candidates
            .iter()
            .map(|candidate| {
                let item = candidate
                    .native_item
                    .map(Span::from)
                    .context("Missing test item")?;
                let source = cut(source, item).context("Invalid test item span")?;
                let item = syn::parse_str(source)?;
                Ok(test_selector(&module, candidate, &item))
            })
            .collect::<AnyhowResult<Vec<_>>>()?;
        assert_eq!(
            selectors,
            [
                Some("module::case".into()),
                Some("module::nested::case".into()),
                None,
                None,
            ]
        );
        Ok(())
    }
}
