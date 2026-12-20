//! Diagnose constructor ownership and exact forwarding from compiled Rust.

use super::{
    semantic_receipt::{standard_library_source, Assembly, Callee, Receipt, Span},
    workspace::Workspace,
    Severity,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Deserializer, Serialize};
use std::{
    collections::BTreeSet,
    fs,
    io::Write,
    path::{Path, PathBuf},
};

const RULE: &str = "FD005";
const FACTORY_RULE: &str = "FD002";
const UNARY_RULE: &str = "FD003";
const MULTIPLE_RULE: &str = "FD004";
const CONVERSION_RULE: &str = "FD006";
const REPORT_FILE: &str = "function-bodies.json";

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Query {
    FunctionBody {
        span: Span,
        crate_root: PathBuf,
        body_crate_root: Option<PathBuf>,
        definition: String,
        association: Association,
        required_trait_member: bool,
        is_async: bool,
        is_unsafe: bool,
        explicit_abi: bool,
        factory: Option<Factory>,
        unary: Option<Unary>,
        multiple_inputs: Option<MultipleInputs>,
        body: Body,
    },
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Body {
    Declaration,
    Other {
        statements: usize,
    },
    SingleTailCall {
        callee: Callee,
        awaited: bool,
        positional_parameters: bool,
        arguments_with_adjustments: usize,
        same_shared_reference_reborrows: usize,
        return_adjusted: bool,
        #[serde(default, deserialize_with = "Receiver::recorded")]
        receiver: Option<Receiver>,
    },
}

#[derive(Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Receiver {
    pub(super) binding: Binding,
    pub(super) adjusted: bool,
}

impl Receiver {
    // A missing receiver denotes a plain function call. Null is not emitted.
    fn recorded<'de, D: Deserializer<'de>>(input: D) -> Result<Option<Self>, D::Error> {
        Self::deserialize(input).map(Some)
    }
}

#[derive(Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Binding {
    SelfParameter,
    FirstParameter,
    Other,
}

#[derive(Deserialize)]
pub(super) struct Factory {
    #[serde(deserialize_with = "Option::deserialize")]
    pub(super) returns: Option<Nominal>,
    pub(super) construction: Construction,
}

#[derive(Deserialize)]
pub(super) struct Unary {
    pub(super) operand: Nominal,
    pub(super) usage: UnaryUse,
}

#[derive(Deserialize)]
pub(super) struct MultipleInputs {
    pub(super) parameter_count: usize,
    pub(super) mutations: Vec<Mutation>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(super) constructed: Option<Nominal>,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Mutation {
    pub(super) index: usize,
    pub(super) operand: Nominal,
    pub(super) assignments: Vec<Span>,
    pub(super) exclusive_calls: Vec<Span>,
    pub(super) exclusive_arguments: Vec<Span>,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum UnaryUse {
    DirectField,
    IndirectField,
    MatchedOperand,
    Other,
    Unused,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Association {
    Free,
    Inherent,
    Trait,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Nominal {
    pub(super) crate_root: PathBuf,
    pub(super) definition: String,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Construction {
    Record,
    TupleStruct,
    TupleVariant,
    UnitVariant,
    Default,
    Other,
}

#[derive(Serialize)]
pub(super) struct Report {
    scope: &'static str,
    receipt_sha256: String,
    functions_checked: usize,
    factories_checked: usize,
    factory_findings: Vec<FactoryFinding>,
    unary_checked: usize,
    unary_findings: Vec<UnaryFinding>,
    multiple_inputs_checked: usize,
    multiple_input_reviews: Vec<MultipleInputReview>,
    conversion_findings: Vec<ConversionFinding>,
    reviews: Vec<Review>,
}

#[derive(Serialize)]
struct ConversionFinding {
    rule_id: &'static str,
    severity: Severity,
    package: String,
    file: PathBuf,
    span: Span,
    function: String,
    callee_crate_root: PathBuf,
    callee_definition: String,
    return_adjusted: bool,
    reason: &'static str,
}

#[derive(Serialize)]
struct MultipleInputReview {
    rule_id: &'static str,
    severity: Severity,
    package: String,
    file: PathBuf,
    span: Span,
    function: String,
    parameter_count: usize,
    mutations: Vec<Mutation>,
    constructed: Option<Nominal>,
}

#[derive(Serialize)]
struct UnaryFinding {
    rule_id: &'static str,
    severity: Severity,
    package: String,
    file: PathBuf,
    span: Span,
    function: String,
    operand_owner: String,
    usage: UnaryUse,
    reason: &'static str,
}

#[derive(Serialize)]
struct FactoryFinding {
    rule_id: &'static str,
    severity: Severity,
    package: String,
    file: PathBuf,
    span: Span,
    function: String,
    return_owner: String,
    construction: Construction,
    reason: &'static str,
}

#[derive(Serialize)]
struct Review {
    rule_id: &'static str,
    severity: Severity,
    package: String,
    file: PathBuf,
    span: Span,
    definition: String,
    callee_crate_root: PathBuf,
    callee_definition: String,
    is_async: bool,
    is_unsafe: bool,
    explicit_abi: bool,
    awaited: bool,
    arguments_with_adjustments: usize,
    same_shared_reference_reborrows: usize,
    reason: &'static str,
}

impl Report {
    /// Only active diagnostics contribute to the independent family inventory.
    pub(super) fn diagnostics(&self) -> impl Iterator<Item = (&'static str, Severity)> + '_ {
        self.factory_findings
            .iter()
            .map(|row| (row.rule_id, row.severity))
            .chain(
                self.unary_findings
                    .iter()
                    .map(|row| (row.rule_id, row.severity)),
            )
            .chain(
                self.multiple_input_reviews
                    .iter()
                    .map(|row| (row.rule_id, row.severity)),
            )
            .chain(
                self.conversion_findings
                    .iter()
                    .map(|row| (row.rule_id, row.severity)),
            )
            .chain(self.reviews.iter().map(|row| (row.rule_id, row.severity)))
    }

    /// Inspect selected compiled functions without assuming their public contracts.
    pub(super) fn read(
        root: &Path,
        workspace: &Workspace,
        assembly: &mut Assembly,
    ) -> AnyhowResult<Option<Self>> {
        let Some(semantic) = Receipt::<Query>::read(root, REPORT_FILE, assembly)? else {
            return Ok(None);
        };
        for path in [
            "ng-gateway-xtask/semantic/src/function_body/mod.rs",
            "ng-gateway-xtask/semantic/src/function_body/multiple_inputs.rs",
        ] {
            semantic.require_source(Path::new(path))?;
        }
        let library = standard_library_source(root)?;
        let core = library.join("core/src/lib.rs");
        let alloc = library.join("alloc/src/lib.rs");
        let mut result = Self {
            scope: "selected_default_function_bodies",
            receipt_sha256: semantic.sha256,
            functions_checked: 0,
            factories_checked: 0,
            factory_findings: Vec::new(),
            unary_checked: 0,
            unary_findings: Vec::new(),
            multiple_inputs_checked: 0,
            multiple_input_reviews: Vec::new(),
            conversion_findings: Vec::new(),
            reviews: Vec::new(),
        };
        for file in semantic.files {
            let absolute = root.join(&file.file);
            let owner = workspace
                .source_owner(&absolute)
                .context("Compiled function has no first-party Cargo owner")?;
            let source = fs::read_to_string(&absolute)?;
            let mut seen = BTreeSet::new();
            for Query::FunctionBody {
                span,
                crate_root,
                body_crate_root,
                definition,
                association,
                required_trait_member,
                is_async,
                is_unsafe,
                explicit_abi,
                factory,
                unary,
                multiple_inputs,
                body,
            } in file.results
            {
                if let Some(body_root) = &body_crate_root {
                    ensure!(
                        matches!(association, Association::Trait) && body_root != &crate_root,
                        "Invalid trait body crate in {}",
                        file.file.display()
                    );
                }
                let source_crate = body_crate_root.as_ref().unwrap_or(&crate_root);
                ensure!(
                    owner
                        .targets
                        .iter()
                        .any(|target| &target.src_path == source_crate)
                        && span.start < span.end
                        && source.get(span.start..span.end).is_some()
                        && seen.insert(span),
                    "Invalid compiled function identity in {}",
                    file.file.display()
                );
                result.functions_checked += 1;
                let requires_context = is_async || is_unsafe || explicit_abi;
                if factory.is_some() {
                    result.factories_checked += 1;
                }
                if let (
                    Association::Free,
                    Some(Factory {
                        returns: Some(returns),
                        construction,
                    }),
                ) = (association, factory)
                {
                    if returns.crate_root == crate_root {
                        let (severity, reason) = construction.disposition(requires_context);
                        result.factory_findings.push(FactoryFinding {
                            rule_id: FACTORY_RULE,
                            severity,
                            package: owner.name.clone(),
                            file: file.file.clone(),
                            span,
                            function: definition.clone(),
                            return_owner: returns.definition,
                            construction,
                            reason,
                        });
                    }
                }
                if let Some(Unary { operand, usage }) = unary {
                    result.unary_checked += 1;
                    if matches!(association, Association::Free)
                        && operand.crate_root == crate_root
                        && !matches!(usage, UnaryUse::Unused)
                    {
                        let (severity, reason) = usage.disposition(requires_context);
                        result.unary_findings.push(UnaryFinding {
                            rule_id: UNARY_RULE,
                            severity,
                            package: owner.name.clone(),
                            file: file.file.clone(),
                            span,
                            function: definition.clone(),
                            operand_owner: operand.definition,
                            usage,
                            reason,
                        });
                    }
                }
                if let Some(inputs) = multiple_inputs {
                    inputs.verify(span, &source)?;
                    result.multiple_inputs_checked += 1;
                    if matches!(association, Association::Free)
                        && (!inputs.mutations.is_empty() || inputs.constructed.is_some())
                    {
                        result.multiple_input_reviews.push(MultipleInputReview {
                            rule_id: MULTIPLE_RULE,
                            severity: Severity::Review,
                            package: owner.name.clone(),
                            file: file.file.clone(),
                            span,
                            function: definition.clone(),
                            parameter_count: inputs.parameter_count,
                            mutations: inputs.mutations,
                            constructed: inputs.constructed,
                        });
                    }
                }
                let Body::SingleTailCall {
                    callee:
                        Callee::Function {
                            crate_root,
                            definition: callee,
                        },
                    awaited,
                    positional_parameters,
                    arguments_with_adjustments,
                    same_shared_reference_reborrows,
                    return_adjusted,
                    receiver,
                } = body
                else {
                    continue;
                };
                ensure!(
                    same_shared_reference_reborrows <= arguments_with_adjustments
                        && (same_shared_reference_reborrows == 0
                            || positional_parameters && receiver.is_none()),
                    "Invalid shared-reference facts in {}",
                    file.file.display()
                );
                let receiver_adjusted = receiver.as_ref().is_some_and(|receiver| receiver.adjusted);
                // Contextual conversion rules continue to observe every original adjustment.
                let adjusted =
                    arguments_with_adjustments != 0 || return_adjusted || receiver_adjusted;
                let context = adjusted
                    || awaited
                    || requires_context
                    || matches!(association, Association::Trait);
                if let Some((severity, reason)) = conversion_disposition(
                    is_standard_conversion(&crate_root, &callee, &core, &alloc),
                    positional_parameters,
                    required_trait_member,
                    context,
                ) {
                    result.conversion_findings.push(ConversionFinding {
                        rule_id: CONVERSION_RULE,
                        severity,
                        package: owner.name.clone(),
                        file: file.file.clone(),
                        span,
                        function: definition,
                        callee_crate_root: crate_root,
                        callee_definition: callee,
                        return_adjusted,
                        reason,
                    });
                    continue;
                }
                let only_shared_reborrows = arguments_with_adjustments != 0
                    && arguments_with_adjustments == same_shared_reference_reborrows
                    && !return_adjusted
                    && receiver.is_none()
                    && !requires_context
                    && !awaited
                    && matches!(association, Association::Free);
                if !positional_parameters
                    || required_trait_member
                    || adjusted && !only_shared_reborrows
                {
                    continue;
                }
                result.reviews.push(Review {
                    rule_id: RULE,
                    severity: Severity::Review,
                    package: owner.name.clone(),
                    file: file.file.clone(),
                    span,
                    definition,
                    callee_crate_root: crate_root,
                    callee_definition: callee,
                    is_async,
                    is_unsafe,
                    explicit_abi,
                    awaited,
                    arguments_with_adjustments,
                    same_shared_reference_reborrows,
                    reason: "Verify the forwarding function's contract, ownership and cancellation semantics",
                });
            }
        }
        result
            .reviews
            .sort_unstable_by(|a, b| (&a.file, a.span).cmp(&(&b.file, b.span)));
        result
            .factory_findings
            .sort_unstable_by(|a, b| (&a.file, a.span).cmp(&(&b.file, b.span)));
        result
            .unary_findings
            .sort_unstable_by(|a, b| (&a.file, a.span).cmp(&(&b.file, b.span)));
        result
            .multiple_input_reviews
            .sort_unstable_by(|a, b| (&a.file, a.span).cmp(&(&b.file, b.span)));
        result
            .conversion_findings
            .sort_unstable_by(|a, b| (&a.file, a.span).cmp(&(&b.file, b.span)));
        Ok(Some(result))
    }

    pub(super) fn rules_inspected(&self) -> impl Iterator<Item = &'static str> {
        [
            (RULE, self.functions_checked > 0),
            (FACTORY_RULE, self.factories_checked > 0),
            (UNARY_RULE, self.unary_checked > 0),
            (MULTIPLE_RULE, self.multiple_inputs_checked > 0),
            (CONVERSION_RULE, self.functions_checked > 0),
        ]
        .into_iter()
        .filter_map(|(rule, inspected)| inspected.then_some(rule))
    }

    pub(super) fn write_text(&self, mut output: impl Write) -> AnyhowResult<()> {
        for row in &self.factory_findings {
            writeln!(
                output,
                "{} {} {} {} -> {}: {}",
                row.rule_id,
                row.severity,
                row.file.display(),
                row.function,
                row.return_owner,
                row.reason
            )?;
        }
        for row in &self.unary_findings {
            writeln!(
                output,
                "{} {} {} {} on {}: {}",
                row.rule_id,
                row.severity,
                row.file.display(),
                row.function,
                row.operand_owner,
                row.reason
            )?;
        }
        for row in &self.multiple_input_reviews {
            writeln!(
                output,
                "{} {} {} {} has {} observed mutation roles",
                row.rule_id,
                row.severity,
                row.file.display(),
                row.function,
                row.mutations.len()
            )?;
        }
        for row in &self.conversion_findings {
            writeln!(
                output,
                "{} {} {} {} delegates to {}: {}",
                row.rule_id,
                row.severity,
                row.file.display(),
                row.function,
                row.callee_definition,
                row.reason
            )?;
        }
        for row in &self.reviews {
            writeln!(
                output,
                "{} {} {} {} delegates to {}",
                row.rule_id,
                row.severity,
                row.file.display(),
                row.definition,
                row.callee_definition
            )?;
        }
        Ok(())
    }
}

fn is_standard_conversion(crate_root: &Path, definition: &str, core: &Path, alloc: &Path) -> bool {
    (crate_root == core
        && matches!(
            definition,
            "convert::From::from"
                | "convert::Into::into"
                | "convert::TryFrom::try_from"
                | "convert::TryInto::try_into"
                | "str::traits::FromStr::from_str"
        ))
        || (crate_root == alloc && definition == "string::ToString::to_string")
}

fn conversion_disposition(
    standard: bool,
    positional: bool,
    required_trait_member: bool,
    contextual: bool,
) -> Option<(Severity, &'static str)> {
    if !standard || !positional || required_trait_member {
        return None;
    }
    Some(if contextual {
        (
            Severity::Review,
            "Verify the conversion's type adjustment or execution contract",
        )
    } else {
        (
            Severity::Hard,
            "Use the existing standard conversion at its callers",
        )
    })
}

impl MultipleInputs {
    pub(super) fn verify(&self, span: Span, source: &str) -> AnyhowResult<()> {
        ensure!(
            self.parameter_count > 1,
            "Invalid multiple-input parameter count"
        );
        ensure!(
            self.mutations
                .windows(2)
                .all(|pair| pair[0].index < pair[1].index),
            "Repeated or out-of-order mutation role"
        );
        for mutation in &self.mutations {
            ensure!(
                mutation.index < self.parameter_count
                    && (!mutation.assignments.is_empty()
                        || !mutation.exclusive_calls.is_empty()
                        || !mutation.exclusive_arguments.is_empty()),
                "Invalid multiple-input mutation role"
            );
            for site in mutation
                .assignments
                .iter()
                .chain(&mutation.exclusive_calls)
                .chain(&mutation.exclusive_arguments)
            {
                ensure!(
                    span.start <= site.start
                        && site.start < site.end
                        && site.end <= span.end
                        && source.get(site.start..site.end).is_some(),
                    "Mutation site is outside its authored function"
                );
            }
        }
        Ok(())
    }
}

impl UnaryUse {
    fn disposition(&self, requires_context: bool) -> (Severity, &'static str) {
        if matches!(self, Self::DirectField) && !requires_context {
            (
                Severity::Hard,
                "Move the direct state read to the defining type",
            )
        } else {
            (
                Severity::Review,
                "Verify the operand's effects and semantic owner",
            )
        }
    }
}

impl Construction {
    fn disposition(&self, requires_context: bool) -> (Severity, &'static str) {
        if requires_context || matches!(self, Self::Other) {
            return (
                Severity::Review,
                "Verify the construction context and owner",
            );
        }
        match self {
            Self::Default => (
                Severity::Hard,
                "Use the defining type's existing Default implementation",
            ),
            _ => (
                Severity::Hard,
                "Move context-free construction to the defining type",
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{conversion_disposition, is_standard_conversion, Association, Severity};
    use anyhow::Result as AnyhowResult;
    use serde::Deserialize;
    use std::path::Path;

    #[derive(Deserialize)]
    struct ConversionCase {
        function: String,
        association: Association,
        #[serde(default)]
        required_trait_member: bool,
        callee: String,
        builtin: bool,
        positional: bool,
        adjusted_return: bool,
        severity: Option<Severity>,
    }

    #[test]
    fn conversion_cases_preserve_contracts() -> AnyhowResult<()> {
        let cases: Vec<ConversionCase> = serde_json::from_str(include_str!(
            "../../tests/fixtures/policy/FD006/conversion_traits/expected.json"
        ))?;
        assert_eq!(cases.len(), 8);
        let core = Path::new("toolchain/core/src/lib.rs");
        let alloc = Path::new("toolchain/alloc/src/lib.rs");
        let user_crate = Path::new("project/core/src/lib.rs");
        for case in cases {
            let origin = if case.builtin { core } else { user_crate };
            let result = conversion_disposition(
                is_standard_conversion(origin, &case.callee, core, alloc),
                case.positional,
                case.required_trait_member,
                case.adjusted_return || matches!(case.association, Association::Trait),
            )
            .map(|(severity, _)| severity);
            assert_eq!(result, case.severity, "{}", case.function);
        }
        assert!(!is_standard_conversion(
            user_crate,
            "convert::From::from",
            core,
            alloc
        ));
        assert!(is_standard_conversion(
            alloc,
            "string::ToString::to_string",
            core,
            alloc
        ));
        Ok(())
    }
}
