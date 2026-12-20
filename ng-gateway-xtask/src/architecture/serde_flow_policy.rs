//! Enforce CT004 using compiled codec identity and the actual intermediate value.

use super::{
    semantic_receipt::{Assembly, Receipt, Span},
    workspace::Workspace,
    Severity,
};
use crate::architecture::dependency_graph::Report as DependencyGraphReport;
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
};

pub(super) const RULE: &str = "CT004";
const REPORT_FILE: &str = "serde-flows.json";

#[derive(Deserialize, Serialize)]
pub(super) struct Definition {
    pub(super) crate_root: PathBuf,
    pub(super) definition: String,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Query {
    SerdeFlow {
        span: Span,
        crate_root: PathBuf,
        definition: String,
        flows: Vec<Flow>,
    },
}

#[derive(Deserialize, Serialize)]
pub(super) struct Flow {
    pub(super) representation: Representation,
    pub(super) data_flow: DataFlow,
    pub(super) encoder: Definition,
    pub(super) decoder: Definition,
    pub(super) encoder_span: Span,
    pub(super) decoder_span: Span,
    pub(super) source_type: String,
    pub(super) output_type: String,
    pub(super) same_type: bool,
    pub(super) other_uses: usize,
    pub(super) opaque_macros: bool,
    pub(super) encoder_helpers: Vec<Definition>,
    pub(super) decoder_helpers: Vec<Definition>,
    pub(super) source_record: Record,
    pub(super) output_record: Record,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Representation {
    Value,
    Bytes,
    Text,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum DataFlow {
    Direct,
    Binding,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Record {
    pub(super) type_has_serde_attributes: bool,
    pub(super) scalar_fields: BTreeMap<String, String>,
    pub(super) derives: Vec<Definition>,
}

#[derive(Serialize)]
pub(super) struct Report {
    scope: &'static str,
    receipt_sha256: String,
    functions_checked: usize,
    findings: Vec<Finding>,
}

#[derive(Serialize)]
struct Finding {
    rule_id: &'static str,
    severity: Severity,
    reason: &'static str,
    package: String,
    file: PathBuf,
    function: String,
    flow: Flow,
}

impl Report {
    /// Only active diagnostics contribute to the independent family inventory.
    pub(super) fn diagnostics(&self) -> impl Iterator<Item = (&'static str, Severity)> + '_ {
        self.findings.iter().map(|row| (row.rule_id, row.severity))
    }

    /// Load the same default Cargo inference run as the other compiled rules.
    pub(super) fn read(
        root: &Path,
        workspace: &Workspace,
        graph: &DependencyGraphReport,
        assembly: &mut Assembly,
    ) -> AnyhowResult<Option<Self>> {
        let Some(receipt) = Receipt::<Query>::read(root, REPORT_FILE, assembly)? else {
            return Ok(None);
        };
        receipt.require_source(Path::new("ng-gateway-xtask/semantic/src/serde_flow.rs"))?;
        ensure!(
            !graph.serde_codec_roots.is_empty(),
            "Default Cargo graph has no official JSON codec"
        );
        let mut report = Self {
            scope: "selected_default_json_data_flow",
            receipt_sha256: receipt.sha256,
            functions_checked: 0,
            findings: Vec::new(),
        };
        for file in receipt.files {
            let absolute = root.join(&file.file);
            let package = workspace
                .source_owner(&absolute)
                .context("Serde flow scope has no first-party Cargo owner")?;
            let source = fs::read_to_string(absolute)?;
            let mut checked = BTreeSet::new();
            for Query::SerdeFlow {
                span,
                crate_root,
                definition,
                flows,
            } in file.results
            {
                ensure!(
                    package
                        .targets
                        .iter()
                        .any(|target| target.src_path == crate_root)
                        && !definition.is_empty()
                        && span.start < span.end
                        && source.get(span.start..span.end).is_some()
                        && checked.insert(span),
                    "Invalid compiled Serde flow item in {}",
                    file.file.display()
                );
                report.functions_checked += 1;
                let mut decoders = BTreeSet::new();
                for flow in flows {
                    ensure!(
                        decoders.insert(flow.decoder_span)
                            && flow.valid(span, &source, &crate_root, &graph.serde_codec_roots),
                        "Invalid compiled Serde flow in {} at {}",
                        file.file.display(),
                        definition
                    );
                    let (severity, reason) = flow.disposition(&graph.serde_derive_roots);
                    report.findings.push(Finding {
                        rule_id: RULE,
                        severity,
                        reason,
                        package: package.name.clone(),
                        file: file.file.clone(),
                        function: definition.clone(),
                        flow,
                    });
                }
            }
        }
        report.findings.sort_unstable_by(|a, b| {
            (&a.file, a.flow.decoder_span).cmp(&(&b.file, b.flow.decoder_span))
        });
        Ok(Some(report))
    }

    pub(super) fn write_text(&self, mut output: impl Write) -> AnyhowResult<()> {
        for finding in &self.findings {
            writeln!(
                output,
                "{} {} {} bytes {}..{} {} to {}: {}",
                finding.rule_id,
                finding.severity,
                finding.file.display(),
                finding.flow.decoder_span.start,
                finding.flow.decoder_span.end,
                finding.flow.source_type,
                finding.flow.output_type,
                finding.reason,
            )?;
        }
        Ok(())
    }
}

impl Flow {
    fn valid(
        &self,
        enclosing: Span,
        source: &str,
        root: &Path,
        codecs: &BTreeSet<PathBuf>,
    ) -> bool {
        let (encoder, decoder) = match self.representation {
            Representation::Value => ("value::to_value", "value::from_value"),
            Representation::Bytes => ("ser::to_vec", "de::from_slice"),
            Representation::Text => ("ser::to_string", "de::from_str"),
        };
        self.encoder.definition == encoder
            && self.decoder.definition == decoder
            && self.encoder.crate_root == self.decoder.crate_root
            && codecs.contains(&self.encoder.crate_root)
            && !self.source_type.is_empty()
            && !self.output_type.is_empty()
            && [self.encoder_span, self.decoder_span]
                .into_iter()
                .all(|span| {
                    enclosing.start <= span.start
                        && span.start < span.end
                        && span.end <= enclosing.end
                        && source.get(span.start..span.end).is_some()
                })
            && match self.data_flow {
                DataFlow::Direct => {
                    self.decoder_span.start < self.encoder_span.start
                        && self.encoder_span.end < self.decoder_span.end
                        && self.other_uses == 0
                        && !self.opaque_macros
                }
                DataFlow::Binding => self.encoder_span.end < self.decoder_span.start,
            }
            && self
                .encoder_helpers
                .iter()
                .chain(&self.decoder_helpers)
                .all(|helper| helper.crate_root == root && !helper.definition.is_empty())
    }

    fn disposition(&self, derives: &BTreeSet<PathBuf>) -> (Severity, &'static str) {
        if self.opaque_macros {
            return (
                Severity::Review,
                "macro expansion may consume the encoded value",
            );
        }
        if self.other_uses != 0 {
            return (
                Severity::Review,
                "encoded value also reaches another consumer",
            );
        }
        if self.source_record.type_has_serde_attributes
            || self.output_record.type_has_serde_attributes
        {
            return (Severity::Review, "Serde attributes can change the contract");
        }
        if !self.source_record.scalar_fields.is_empty()
            && self.source_record.scalar_fields == self.output_record.scalar_fields
            && self.source_record.has_derive("Serialize", derives)
            && self.output_record.has_derive("Deserialize", derives)
        {
            return (
                Severity::Hard,
                "internal JSON round trip between equivalent scalar records",
            );
        }
        (
            Severity::Review,
            "record equivalence or the wire boundary needs verification",
        )
    }
}

impl Record {
    fn has_derive(&self, name: &str, roots: &BTreeSet<PathBuf>) -> bool {
        self.derives
            .iter()
            .any(|derive| derive.definition == name && roots.contains(&derive.crate_root))
    }
}

#[cfg(test)]
mod tests {
    use super::{Flow, Severity};
    use crate::architecture::semantic_receipt::Span;
    use anyhow::{Context, Result as AnyhowResult};
    use serde::Deserialize;
    use serde_json::{json, Value};
    use std::{
        collections::BTreeSet,
        path::{Path, PathBuf},
    };

    #[test]
    fn disposition_matches_independently_qualified_serde_shapes() -> AnyhowResult<()> {
        let expected: Vec<Value> = serde_json::from_str(include_str!(
            "../../tests/fixtures/policy/CT004/serde_flow/expected.json"
        ))?;
        let codecs = BTreeSet::from([PathBuf::from("/wire/lib.rs")]);
        let derives = BTreeSet::from([PathBuf::from("/serde_derive/lib.rs")]);
        for row in expected.iter().filter(|row| row["flow"].is_array()) {
            let (encoder, decoder) = match row["flow"][0].as_str() {
                Some("value") => ("value::to_value", "value::from_value"),
                Some("bytes") => ("ser::to_vec", "de::from_slice"),
                Some("text") => ("ser::to_string", "de::from_str"),
                _ => anyhow::bail!("Fixture has an unknown representation"),
            };
            let fields = row["scalar_fields"]
                .as_array()
                .cloned()
                .unwrap_or_else(|| vec![json!({}); 2]);
            let record = |index: usize, derive: &str| {
                json!({
                    "type_has_serde_attributes": row["type_has_serde_attributes"].as_bool().unwrap_or_default(),
                    "scalar_fields": fields[index],
                    "derives": [{"crate_root": "/serde_derive/lib.rs", "definition": derive}],
                })
            };
            let direct = row["flow"][1] == "direct";
            let flow: Flow = serde_json::from_value(json!({
                "representation": row["flow"][0],
                "data_flow": row["flow"][1],
                "encoder": {"crate_root": "/wire/lib.rs", "definition": encoder},
                "decoder": {"crate_root": "/wire/lib.rs", "definition": decoder},
                "encoder_span": {"start": 4, "end": 5},
                "decoder_span": {"start": if direct { 3 } else { 6 }, "end": 7},
                "source_type": row["source"],
                "output_type": row["output"],
                "same_type": row["source"] == row["output"],
                "other_uses": row["other_uses"].as_u64().unwrap_or_default(),
                "opaque_macros": row["opaque_macros"].as_bool().unwrap_or_default(),
                "encoder_helpers": [],
                "decoder_helpers": [],
                "source_record": record(0, "Serialize"),
                "output_record": record(1, "Deserialize"),
            }))?;
            assert!(flow.valid(
                Span { start: 0, end: 8 },
                "fn test()",
                Path::new("/src/lib.rs"),
                &codecs
            ));
            assert!(!flow.valid(
                Span { start: 0, end: 8 },
                "fn test()",
                Path::new("/src/lib.rs"),
                &BTreeSet::new()
            ));
            let expected = Severity::deserialize(&row["severity"])
                .context("Fixture lacks expected severity")?;
            assert_eq!(
                flow.disposition(&derives).0,
                expected,
                "{}",
                row["function"]
            );
            assert_eq!(flow.disposition(&BTreeSet::new()).0, Severity::Review);
        }
        Ok(())
    }
}
