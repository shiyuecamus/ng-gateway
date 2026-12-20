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
#[derive(Clone, Copy, Serialize)]
pub(crate) struct Site {
    pub(crate) path: &'static str,
    pub(crate) anchor: Anchor,
}

/// Names select syntax. The compiled resolution, not the spelling, establishes the destination.
#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Anchor {
    PublicEnum(&'static str),
    PublicStruct(&'static str),
    CrateStruct(&'static str),
    Module(&'static str),
    Function(&'static str),
    AsyncFunction(&'static str),
    Call {
        within: &'static str,
        root: &'static str,
        symbol: &'static str,
    },
    Method {
        within: &'static str,
        root: &'static str,
        symbol: &'static str,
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
}

impl Fact {
    fn request(&self) -> Value {
        match self.kind {
            Kind::Module => json!({"kind":"module_contexts"}),
            Kind::Type | Kind::Value => json!({"kind":"resolve_module_binding",
                "name": self.symbol.rsplit("::").next()}),
            Kind::Path => json!({"kind":"resolve_path","span":self.span}),
            Kind::Call => json!({"kind":"resolve_call","span":self.span}),
            Kind::Method => json!({"kind":"resolve_method","span":self.span}),
        }
    }
}

/// The approved roles and current source positions are fixed before observing any response.
#[derive(Default)]
pub(crate) struct Selection {
    files: BTreeMap<&'static str, Vec<Fact>>,
}

impl Selection {
    pub(crate) fn read(
        root: &Path,
        sites: impl Iterator<Item = (&'static str, Site)>,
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
            let mut facts = syntax::select(file, source, &anchors)
                .with_context(|| format!("Select source responsibilities in {file}"))?;
            if !facts.is_empty() {
                // T05 and T54 deliberately share a single declaration.
                facts.dedup();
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
                let queries = checks.iter().map(Fact::request).collect::<Vec<_>>();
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
        for file in receipt.files {
            let name = file.file.to_str().context("Invalid source file")?;
            let expected = self
                .files
                .get(name)
                .with_context(|| format!("Unexpected source {name}"))?;
            ensure!(
                expected.len() == file.results.len(),
                "Missing or extra source queries in {name}"
            );
            let mut observations = Vec::with_capacity(expected.len());
            for (result, wanted) in file.results.into_iter().zip(expected) {
                let found = result
                    .observe(root, &core, wanted.kind)
                    .with_context(|| format!("Resolve {} in {name}", wanted.symbol))?;
                ensure!(
                    &found == wanted,
                    "Wrong definition, owner or span for {} in {name}",
                    wanted.symbol
                );
                observations.push(found);
            }
            ensure!(
                resolved.insert(name.to_owned(), observations).is_none(),
                "Duplicate source report"
            );
        }
        ensure!(
            resolved.len() == self.files.len(),
            "Missing compiled source responsibilities"
        );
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
            ensure!(
                proof.resolved.get(*file) == Some(expected),
                "Incorrect compiled source responsibility for {file}"
            );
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
        let (kind, owner, symbol, span) = match self {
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
        })
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/source_responsibilities.rs"]
pub(crate) mod tests;
