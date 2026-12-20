//! Bind the first selected compiled native macro expansion to its full authored item.

use super::{
    super::semantic_receipt::{standard_library_source, Assembly, Receipt, Span},
    Finding, Position, Severity, SourceFinding, SourceNativeMacroCandidate, NATIVE_SAFETY,
};
use crate::architecture::authored::native_macro_test::{Report as NativeMacroTestReport, Scope};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

const SCOPE: &str = "native-macro-production.json";

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Query {
    ExpandedMacro {
        span: Span,
        attribute_item: Option<Span>,
        expansions: Vec<Expansion>,
    },
}

#[derive(Deserialize)]
pub(super) struct Expansion {
    pub(super) parent_expansion: Option<usize>,
    pub(super) invocation: Span,
    pub(super) crate_root: PathBuf,
    pub(super) definition: String,
    pub(super) definition_source: Option<SourceSpan>,
    pub(super) output_bytes: usize,
    pub(super) native_unsafe_blocks: Vec<UnsafeBlock>,
    pub(super) native_template_output: Option<String>,
}

#[derive(Deserialize, PartialEq)]
pub(super) struct SourceSpan {
    pub(super) path: PathBuf,
    pub(super) span: Span,
}

#[derive(Deserialize, PartialEq)]
pub(super) struct UnsafeBlock {
    pub(super) span: Span,
    pub(super) block: Span,
    pub(super) lowered: bool,
    pub(super) exact_token_origin: Option<SourceSpan>,
    pub(super) generated_template_call: Option<GeneratedTemplateCall>,
}

#[derive(Deserialize, PartialEq)]
pub(super) struct GeneratedTemplateCall {
    pub(super) template_token: SourceSpan,
    pub(super) callee: GeneratedCallee,
    pub(super) mutable_local_argument: String,
}

#[derive(Deserialize, PartialEq)]
pub(super) struct GeneratedCallee {
    pub(super) crate_root: PathBuf,
    pub(super) definition: String,
}

#[derive(Serialize)]
pub(super) struct Report {
    scope: &'static str,
    receipt_sha256: Option<String>,
    confirmed: Vec<Confirmed>,
    #[serde(skip_serializing_if = "Option::is_none")]
    test: Option<NativeMacroTestReport>,
    pending: Vec<Pending>,
}

#[derive(Serialize)]
pub(super) struct Confirmed {
    pub(super) file: PathBuf,
    pub(super) callee: Span,
    pub(super) invocation: Span,
    pub(super) item: Span,
    pub(super) item_sha256: String,
    pub(super) sites: Vec<Span>,
}

#[derive(Serialize)]
struct Pending {
    file: PathBuf,
    callee: Span,
    item: Option<Span>,
    sites: Vec<Span>,
    reason: &'static str,
}

impl From<Position> for Span {
    fn from(position: Position) -> Self {
        Self {
            start: position.byte_start,
            end: position.byte_end,
        }
    }
}

impl Report {
    pub(super) fn bind<'source>(
        root: &Path,
        assembly: &mut Assembly,
        mut test_scope: Option<&mut Scope>,
        candidates: &[SourceNativeMacroCandidate<'source>],
        findings: &mut Vec<SourceFinding<'source>>,
    ) -> AnyhowResult<Self> {
        let receipt = Receipt::<Query>::read_optional(root, SCOPE, assembly)?;
        let mut report = Self {
            scope: "selected_default_production_native_macro",
            receipt_sha256: receipt.as_ref().map(|receipt| receipt.sha256.clone()),
            confirmed: Vec::new(),
            test: None,
            pending: Vec::new(),
        };
        let mut queries = BTreeMap::new();
        let mut sysroot = None;
        if let Some(receipt) = receipt {
            for source in [
                "ng-gateway-xtask/semantic/src/expansions.rs",
                "ng-gateway-xtask/semantic/src/native_macro_blocks.rs",
            ] {
                receipt.require_source(Path::new(source))?;
            }
            sysroot = Some(standard_library_source(root)?);
            for file in receipt.files {
                for query in file.results {
                    let Query::ExpandedMacro { span, .. } = &query;
                    ensure!(
                        queries.insert((file.file.clone(), *span), query).is_none(),
                        "Repeated native macro callee in the selected compiler output"
                    );
                }
            }
        }
        let mut seen = BTreeSet::new();
        let mut sites = findings
            .iter()
            .filter(|row| row.finding.rule_id == NATIVE_SAFETY)
            .map(|row| {
                (
                    row.file.clone(),
                    row.finding.byte_start,
                    row.finding.byte_end,
                )
            })
            .collect::<BTreeSet<_>>();
        for row in candidates {
            let candidate = &row.candidate;
            let key = (row.file.clone(), candidate.callee.into());
            ensure!(seen.insert(key.clone()), "Repeated authored native macro");
            let reason = if let Some(query) = queries.remove(&key) {
                let source = fs::read_to_string(root.join(&row.file))?;
                let sysroot = sysroot
                    .as_deref()
                    .context("Missing macro compiler sysroot")?;
                let Some(confirmed) = reconcile(root, sysroot, &source, row, &query)? else {
                    report.pending.push(Pending::new(
                        row,
                        "selected expansion lacks complete exact lowered evidence",
                    ));
                    continue;
                };
                report.confirmed.push(confirmed);
                "Compiled Rust macro input requires a source-bound boundary audit"
            } else if let Some((reason, behavior)) = test_scope
                .as_deref_mut()
                .map(|scope| scope.claim(root, row))
                .transpose()?
                .flatten()
            {
                if !behavior {
                    report.pending.push(Pending::new(
                        row,
                        "selected test macro lacks actual exact behavioral terminal",
                    ));
                }
                reason
            } else {
                report
                    .pending
                    .push(Pending::new(row, "matching compiler expansion unavailable"));
                continue;
            };
            let item = candidate
                .native_item
                .context("Missing enclosing macro item")?;
            for &position in &candidate.unsafe_keywords {
                ensure!(
                    sites.insert((row.file.clone(), position.byte_start, position.byte_end)),
                    "Exact native macro token was counted more than once"
                );
                findings.push(SourceFinding {
                    package: row.package,
                    file: row.file.clone(),
                    finding: Finding {
                        rule_id: NATIVE_SAFETY,
                        severity: Severity::Hard,
                        line: position.line,
                        column: position.column,
                        byte_start: position.byte_start,
                        byte_end: position.byte_end,
                        module: candidate.module.clone(),
                        reason,
                        related: Some(candidate.invocation),
                        native_item: Some(item),
                    },
                });
            }
        }
        ensure!(
            queries.is_empty(),
            "Compiled native macro callee has no exact authored candidate"
        );
        report.test = test_scope.map(|scope| scope.finish(root, findings));
        Ok(report)
    }

    pub(super) fn pending_items(&self) -> BTreeSet<(&Path, Span)> {
        self.pending
            .iter()
            .filter_map(|entry| Some((entry.file.as_path(), entry.item?)))
            .collect()
    }

    pub(super) fn has_pending_expansions(&self) -> bool {
        !self.pending.is_empty()
            || self
                .test
                .as_ref()
                .is_none_or(NativeMacroTestReport::incomplete)
    }
}

impl Pending {
    fn new(row: &SourceNativeMacroCandidate<'_>, reason: &'static str) -> Self {
        Self {
            file: row.file.clone(),
            callee: row.candidate.callee.into(),
            item: row.candidate.native_item.map(Into::into),
            sites: row
                .candidate
                .unsafe_keywords
                .iter()
                .copied()
                .map(Into::into)
                .collect(),
            reason,
        }
    }
}

fn reconcile(
    root: &Path,
    sysroot: &Path,
    source: &str,
    row: &SourceNativeMacroCandidate<'_>,
    query: &Query,
) -> AnyhowResult<Option<Confirmed>> {
    let candidate = &row.candidate;
    let Query::ExpandedMacro {
        span,
        attribute_item,
        expansions,
    } = query;
    let callee = candidate.callee.into();
    let invocation = candidate.invocation.into();
    let Some(item) = candidate.native_item.map(Into::into) else {
        return Ok(None);
    };
    if !candidate.unparsed_inputs.is_empty() || attribute_item.is_some() || *span != callee {
        return Ok(None);
    }
    let [outer, inner] = expansions.as_slice() else {
        return Ok(None);
    };
    if cut(source, callee) != Some("format")
        || !encloses(item, invocation)
        || !encloses(invocation, callee)
        || !cut(source, invocation).is_some_and(|text| text.starts_with("format!("))
        || outer.parent_expansion.is_some()
        || outer.invocation != invocation
        || inner.parent_expansion != Some(0)
        || !encloses(
            Span {
                start: 0,
                end: outer.output_bytes,
            },
            inner.invocation,
        )
        || !outer.is_standard(sysroot, "alloc", "macros::format", "alloc/src/macros.rs")?
        || !inner.is_standard(
            sysroot,
            "core",
            "macros::builtin::format_args",
            "core/src/macros/mod.rs",
        )?
        || !outer.native_unsafe_blocks.is_empty()
    {
        return Ok(None);
    }
    let expected: BTreeSet<Span> = candidate
        .unsafe_keywords
        .iter()
        .copied()
        .map(Into::into)
        .collect();
    if expected.is_empty() || expected.len() != candidate.unsafe_keywords.len() {
        return Ok(None);
    }
    let absolute = root.join(&row.file);
    let mut actual = BTreeSet::new();
    for block in &inner.native_unsafe_blocks {
        let Some(origin) = &block.exact_token_origin else {
            return Ok(None);
        };
        if !block.lowered
            || !encloses(
                Span {
                    start: 0,
                    end: inner.output_bytes,
                },
                block.block,
            )
            || !encloses(block.block, block.span)
            || block.span.end - block.span.start != "unsafe".len()
            || origin.path != absolute
            || !encloses(invocation, origin.span)
            || cut(source, origin.span) != Some("unsafe")
            || !actual.insert(origin.span)
        {
            return Ok(None);
        }
    }
    if actual != expected {
        return Ok(None);
    }
    let item_text = cut(source, item).context("Native macro item escaped its authored source")?;
    Ok(Some(Confirmed {
        file: row.file.clone(),
        callee,
        invocation,
        item,
        item_sha256: hex::encode(Sha256::digest(item_text.as_bytes())),
        sites: actual.into_iter().collect(),
    }))
}

impl Expansion {
    pub(super) fn same_output(&self, other: &Self) -> bool {
        self.invocation == other.invocation
            && self.crate_root == other.crate_root
            && self.definition == other.definition
            && self.definition_source == other.definition_source
            && self.output_bytes == other.output_bytes
            && self.native_unsafe_blocks == other.native_unsafe_blocks
    }

    pub(super) fn is_standard(
        &self,
        sysroot: &Path,
        crate_name: &str,
        definition: &str,
        source: &str,
    ) -> AnyhowResult<bool> {
        let Some(origin) = &self.definition_source else {
            return Ok(false);
        };
        if self.definition != definition
            || self.crate_root != sysroot.join(crate_name).join("src/lib.rs")
            || origin.path != sysroot.join(source)
        {
            return Ok(false);
        }
        Ok(cut(&fs::read_to_string(&origin.path)?, origin.span).is_some())
    }
}

pub(super) fn encloses(outer: Span, inner: Span) -> bool {
    outer.start <= inner.start && inner.start < inner.end && inner.end <= outer.end
}

pub(super) fn cut(source: &str, span: Span) -> Option<&str> {
    source
        .get(span.start..span.end)
        .filter(|text| !text.is_empty())
}
