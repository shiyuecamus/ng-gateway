//! Select concrete Rust declarations and uses for the existing two HIR runs.
use super::semantic_receipt::{standard_library_source, Assembly, Callee, Receipt, Span};
use crate::{build_artifacts::is_sha256, verify::evidence::bounded_bytes};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    str,
};

mod syntax;
mod workflow;

/// A registered source must own an item or a concrete operation in a named routine.
#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Site<'a> {
    pub(crate) path: &'a str,
    #[serde(borrow)]
    pub(crate) anchor: Anchor<'a>,
}

/// Names select syntax. The compiled resolution, not the spelling, establishes the destination.
#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Anchor<'a> {
    PublicEnum(&'a str),
    PublicStruct(&'a str),
    CrateStruct(&'a str),
    Module(&'a str),
    Function(&'a str),
    AsyncFunction(&'a str),
    Call {
        within: &'a str,
        root: &'a str,
        symbol: &'a str,
    },
    Method {
        within: &'a str,
        root: &'a str,
        symbol: &'a str,
    },
    ValueCodec,
    ControlDrop,
    SubmitResponse,
    RolePage,
    HostBuild,
    Details,
    RecoveryStore,
    FoundationDispatch,
    SystemDispatch,
    AnalyzerQuery,
    Profiles,
    Workflow,
}

/// Only a successful compiler resolution can produce these portable observations.
#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Module,
    Type,
    Value,
    Path,
    Local,
    Call,
    Method,
}

#[derive(Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Fact {
    kind: Kind,
    root: PathBuf,
    symbol: String,
    #[serde(deserialize_with = "Option::deserialize")]
    span: Option<Span>,
    #[serde(skip_serializing_if = "Option::is_none")]
    binding: Option<Span>,
}

/// A physical HIR query and the independent obligations that require its answer.
/// Only the query is sent to the analyzer, never the approved destination.
struct Request {
    expected: Fact,
    roles: Vec<&'static str>,
}

impl Fact {
    /// A source file and compilation mode already delimit this small, ordered batch.
    fn register(self, role: &'static str, requests: &mut Vec<Request>) -> AnyhowResult<()> {
        let existing = requests.iter_mut().find(|request| {
            let other = &request.expected;
            self.kind == other.kind
                && match self.kind {
                    Kind::Module => true,
                    Kind::Type | Kind::Value => {
                        self.symbol.rsplit("::").next() == other.symbol.rsplit("::").next()
                    }
                    Kind::Path | Kind::Local | Kind::Call | Kind::Method => self.span == other.span,
                }
        });
        if let Some(request) = existing {
            ensure!(
                request.expected == self,
                "Conflicting targets for {role} and {:?}: {} vs {}",
                request.roles,
                self.symbol,
                request.expected.symbol
            );
            if !request.roles.contains(&role) {
                request.roles.push(role);
            }
        } else {
            requests.push(Request {
                expected: self,
                roles: vec![role],
            });
        }
        Ok(())
    }

    fn request(&self) -> Value {
        match self.kind {
            Kind::Module => json!({"kind":"module_contexts"}),
            Kind::Type | Kind::Value => json!({"kind":"resolve_module_binding",
                "name": self.symbol.rsplit("::").next()}),
            Kind::Local => json!({"kind":"resolve_local","span":self.span,"binding":self.binding}),
            Kind::Path => json!({"kind":"resolve_path","span":self.span}),
            Kind::Call => json!({"kind":"resolve_call","span":self.span}),
            Kind::Method => json!({"kind":"resolve_method","span":self.span}),
        }
    }
}

/// The approved roles and current source positions are fixed before observing any response.
#[derive(Default)]
pub(crate) struct Selection {
    files: BTreeMap<&'static str, Vec<Request>>,
}

impl Selection {
    pub(crate) fn read(
        root: &Path,
        sites: impl Iterator<Item = (&'static str, Site<'static>)>,
    ) -> AnyhowResult<Self> {
        let mut files = BTreeMap::<_, Vec<_>>::new();
        for (id, site) in sites {
            files.entry(site.path).or_default().push((id, site.anchor));
        }
        let mut plan = Self::default();
        for (file, anchors) in files {
            let path = root.join(file);
            ensure!(
                path.starts_with(root) && path.canonicalize()? == path,
                "Redirected source responsibility {file}"
            );
            let bytes = bounded_bytes(&path, 64 * 1024 * 1024)?;
            if matches!(anchors.as_slice(), [(_, Anchor::Workflow)]) {
                workflow::verify(root, &bytes)
                    .with_context(|| format!("Verify engineering job in {file}"))?;
                continue;
            }
            let source = str::from_utf8(&bytes)?;
            let facts = syntax::select(file, source, &anchors)
                .with_context(|| format!("Select source responsibilities in {file}"))?;
            if !facts.is_empty() {
                plan.files.insert(file, facts);
            }
        }
        ensure!(
            !plan.files.is_empty(),
            "Empty source responsibility selection"
        );
        Ok(plan)
    }

    /// Add this batch to the existing inference transaction, without sending expected symbols.
    pub(super) fn scope(&self) -> Value {
        let files = self
            .files
            .iter()
            .map(|(file, checks)| {
                let queries = checks
                    .iter()
                    .map(|query| query.expected.request())
                    .collect::<Vec<_>>();
                json!({"file":file,"queries":queries})
            })
            .collect::<Vec<_>>();
        json!({"sources":["ng-gateway-xtask/src/verify/bindings.rs"],"files":files})
    }

    pub(super) fn review(
        &self,
        root: &Path,
        assembly: &mut Assembly,
    ) -> AnyhowResult<Option<Proof>> {
        let Some(receipt) = Receipt::<Resolution>::read(root, "source-bindings.json", assembly)?
        else {
            return Ok(None);
        };
        receipt.require_source(Path::new("ng-gateway-xtask/src/verify/bindings.rs"))?;
        let core = standard_library_source(root)?.join("core/src/lib.rs");
        let mut resolved = BTreeMap::new();
        ensure!(
            receipt.files.len() == self.files.len(),
            "Missing or extra compiled source responsibilities"
        );
        for ((&name, expected), file) in self.files.iter().zip(receipt.files) {
            ensure!(
                file.file == Path::new(name) && expected.len() == file.results.len(),
                "Misplaced file or wrong number of source queries for {name}"
            );
            let mut observations = Vec::with_capacity(expected.len());
            for (result, query) in file.results.into_iter().zip(expected) {
                let wanted = &query.expected;
                let found = result.observe(root, &core, wanted.kind).with_context(|| {
                    format!("Resolve {} in {name} for {:?}", wanted.symbol, query.roles)
                })?;
                ensure!(
                    &found == wanted,
                    "Wrong definition, owner or span for {} in {name} for {:?}",
                    wanted.symbol,
                    query.roles
                );
                observations.push(found);
            }
            resolved.insert(name.to_owned(), observations);
        }
        let identity = assembly.identity().context("Unbound source inference")?;
        Ok(Some(Proof {
            receipt_sha256: receipt.sha256,
            inference_sha256: identity.compiler_run_sha256,
            resolved,
        }))
    }

    /// The portable record must still name every selected source, operation and authored range.
    pub(crate) fn confirm(&self, report: &Value, inference: &str) -> AnyhowResult<()> {
        let proof =
            Proof::deserialize(report).context("Missing compiled source responsibilities")?;
        ensure!(
            is_sha256(&proof.receipt_sha256)
                && proof.inference_sha256 == inference
                && is_sha256(inference)
                && proof.resolved.len() == self.files.len(),
            "Wrong inference or source inventory"
        );
        for (file, expected) in &self.files {
            let answers = proof
                .resolved
                .get(*file)
                .with_context(|| format!("Missing compiled source {file}"))?;
            ensure!(
                answers.len() == expected.len(),
                "Wrong compiled query count for {file}"
            );
            for (answer, request) in answers.iter().zip(expected) {
                ensure!(
                    *answer == request.expected,
                    "Incorrect compiled source responsibility for {file} {:?}",
                    request.roles
                );
            }
        }
        Ok(())
    }
}

/// Facts read from the current authenticated inference output, not a registration digest.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Proof {
    receipt_sha256: String,
    inference_sha256: String,
    resolved: BTreeMap<String, Vec<Fact>>,
}

#[derive(Deserialize)]
struct ContextOwner {
    crate_root: PathBuf,
    segments: Vec<String>,
}

#[derive(Deserialize)]
struct Module {
    crate_root: PathBuf,
    segments: Vec<String>,
    bindings: Vec<Binding>,
}

#[derive(Deserialize)]
struct Binding {
    namespace: String,
    crate_root: PathBuf,
    definition: String,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Resolution {
    ModuleContexts {
        contexts: [ContextOwner; 1],
    },
    ModuleBindings {
        name: String,
        contexts: [Module; 1],
    },
    ResolvedLocal {
        span: Span,
        binding: Span,
        crate_root: PathBuf,
        name: String,
    },
    ResolvedPath {
        span: Span,
        crate_root: PathBuf,
        definition: String,
    },
    ResolvedCall {
        span: Span,
        callee: Callee,
    },
    ResolvedMethod {
        span: Span,
        crate_root: PathBuf,
        definition: String,
        name: String,
    },
}

impl Resolution {
    fn observe(self, root: &Path, core: &Path, expected: Kind) -> AnyhowResult<Fact> {
        let mut binding = None;
        let (kind, owner, symbol, span) = match self {
            Self::ResolvedLocal {
                span,
                binding: origin,
                crate_root,
                name,
            } => {
                binding = Some(origin);
                (Kind::Local, crate_root, name, Some(span))
            }
            Self::ModuleContexts {
                contexts: [context],
            } => (
                Kind::Module,
                context.crate_root,
                context.segments.join("::"),
                None,
            ),
            Self::ModuleBindings {
                name,
                contexts: [context],
            } => {
                let namespace = match expected {
                    Kind::Type => "type",
                    Kind::Value => "value",
                    _ => anyhow::bail!("Unexpected module binding"),
                };
                let mut choices = context
                    .bindings
                    .into_iter()
                    .filter(|b| b.namespace == namespace);
                let binding = choices.next().context("Missing namespace")?;
                let mut path = context.segments;
                path.push(name);
                ensure!(
                    choices.next().is_none()
                        && binding.crate_root == context.crate_root
                        && binding.definition == path.join("::"),
                    "Ambiguous or imported declaration"
                );
                (expected, binding.crate_root, binding.definition, None)
            }
            Self::ResolvedPath {
                span,
                crate_root,
                definition,
            } => (Kind::Path, crate_root, definition, Some(span)),
            Self::ResolvedCall {
                span,
                callee:
                    Callee::Function {
                        crate_root,
                        definition,
                    },
            } => (Kind::Call, crate_root, definition, Some(span)),
            Self::ResolvedCall { .. } => anyhow::bail!("Indirect or substituted call"),
            Self::ResolvedMethod {
                span,
                crate_root,
                definition,
                name,
            } => (
                Kind::Method,
                crate_root,
                format!("{definition}::{name}"),
                Some(span),
            ),
        };
        let relative = if owner == core {
            Path::new("core/src/lib.rs")
        } else {
            owner.strip_prefix(root)?
        };
        Ok(Fact {
            kind,
            root: relative.to_owned(),
            symbol,
            span,
            binding,
        })
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/source_responsibilities.rs"]
pub(crate) mod tests;
