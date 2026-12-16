//! Verify definitions, expansion ancestry and coercions against independent Cargo fixtures.
use super::{
    cases,
    findings::{definitions, Answer, Module, Namespace, Owner, Scope},
    function, rows, token, Fixture, Query,
};
use crate::architecture::{
    function_policy::{Association, Binding, Body, Receiver},
    semantic_receipt::{Callee, CrateReport, Span},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, mem,
    path::{Path, PathBuf},
    slice,
};

const LIB: &str = "consumer/src/lib.rs";
const SHARED: &str = "consumer/src/shared.rs";
const BINDING: &str = "consumer/src/context_binding.rs";
const NOMINAL: &str = "nominal/src/lib.rs";
const SHAPES: &str = "shapes/src/lib.rs";
/// A result remains attached to the source expression that requested it. Wire
/// order is validated by the analyzer boundary before these names are assigned.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
enum Subject {
    ForeignAnchor,
    LocalAnchor,
    Include,
    Export,
    QualifiedItem,
    Modules,
    TraitStatus,
    InherentStatus,
    NestedType,
    Projection,
    BoundedOpaque,
    Opaque,
    TraitObject,
    SendObject,
    NestedExport,
    BlockImport,
    Attribute,
    Derives,
    ForeignCode,
    LocalCode,
    PrimaryReady,
    SecondaryReady,
    SelectOutput,
    AttributedMacro,
    GenericCall,
    PointerCall,
    Constructor,
    Direct,
    Reordered,
    Await,
    Adjusted,
    Owner,
    ExpandedMethod,
    ViaSelf,
    ViaParameter,
    Shared,
    Overloaded,
    Unsized,
}

const REBORROWS: [(Subject, &str, &str, usize, usize); 3] = [
    (
        Subject::Shared,
        "same_shared_forward",
        "bounded_bytes",
        3,
        3,
    ),
    (
        Subject::Overloaded,
        "overloaded_forward",
        "text_bytes",
        1,
        0,
    ),
    (Subject::Unsized, "unsized_forward", "bounded_bytes", 3, 2),
];

struct Findings<'a>(BTreeMap<Subject, &'a Answer>);
impl<'a> Findings<'a> {
    fn bind(subjects: &[Subject], answers: &'a [Answer]) -> AnyhowResult<Self> {
        let entries = subjects
            .iter()
            .copied()
            .zip(answers)
            .collect::<BTreeMap<_, _>>();
        ensure!(
            entries.len() == subjects.len() && entries.len() == answers.len(),
            "Missing or duplicate semantic subject"
        );
        Ok(Self(entries))
    }
    fn answer(&self, subject: Subject) -> AnyhowResult<&'a Answer> {
        self.0
            .get(&subject)
            .copied()
            .with_context(|| format!("No semantic result for {subject:?}"))
    }
}

/// Resolve the approved query selection against the fixture in this checkout.
pub(crate) fn expected_queries(root: &Path) -> AnyhowResult<usize> {
    let (_, plan) = request(&fs::read_to_string(root.join(super::BASE).join(LIB))?)?;
    rows(&plan, "files")?
        .iter()
        .try_fold(0usize, |n, file| Ok(n + rows(file, "queries")?.len()))
}

fn request(source: &str) -> AnyhowResult<(Vec<Subject>, Value)> {
    let mut plan = vec![
        (
            Subject::ForeignAnchor,
            token(source, "renamed::definition::Anchor", Query::ResolvePath)?,
        ),
        (
            Subject::LocalAnchor,
            token(source, "crate::shadow::Anchor", Query::ResolvePath)?,
        ),
        (
            Subject::Include,
            token(source, "include", Query::ExpandMacro)?,
        ),
        (
            Subject::Export,
            token(source, "generated_export", Query::ExpandMacro)?,
        ),
        (
            Subject::QualifiedItem,
            token(source, "emit_qualified_item", Query::ExpandMacro)?,
        ),
        (Subject::Modules, json!({"kind":Query::CrateModules})),
        (
            Subject::TraitStatus,
            token(
                source,
                "renamed::definition::Anchor.status()",
                Query::ResolveMethod,
            )?,
        ),
        (
            Subject::InherentStatus,
            token(source, "shadow::Anchor.status()", Query::ResolveMethod)?,
        ),
        (
            Subject::NestedType,
            token(
                source,
                "Option<(&'static Foreign, [crate::shadow::Anchor; 2])>",
                Query::ResolveType,
            )?,
        ),
        (
            Subject::Projection,
            token(
                source,
                "Option<<T as renamed::definition::Select>::Output>",
                Query::ResolveType,
            )?,
        ),
        (
            Subject::BoundedOpaque,
            token(
                source,
                "impl renamed::definition::Status + Copy",
                Query::ResolveType,
            )?,
        ),
        (
            Subject::Opaque,
            token(
                source,
                "impl renamed::definition::Status",
                Query::ResolveType,
            )?,
        ),
        (
            Subject::TraitObject,
            token(
                source,
                "&'a (dyn renamed::definition::Status + Send)",
                Query::ResolveType,
            )?,
        ),
        (
            Subject::SendObject,
            token(source, "&'static dyn Send", Query::ResolveType)?,
        ),
        (
            Subject::NestedExport,
            token(source, "nested_generated_export", Query::ExpandMacro)?,
        ),
        (
            Subject::BlockImport,
            token(source, "import_size_of", Query::ExpandMacro)?,
        ),
        (
            Subject::Attribute,
            token(
                source,
                "#[shapes::expose_attribute]\npub const ATTRIBUTE_MARKER: u32 = 3;",
                Query::ExpandAttribute,
            )?,
        ),
        (
            Subject::Derives,
            token(
                source,
                "#[derive(shapes::ExposeImport, shapes::NoAdditionalItems)]",
                Query::ExpandDerive,
            )?,
        ),
        (
            Subject::ForeignCode,
            token(
                source,
                "renamed::definition::Anchor::CODE",
                Query::ResolvePath,
            )?,
        ),
        (
            Subject::LocalCode,
            token(source, "shadow::Anchor::CODE", Query::ResolvePath)?,
        ),
        (
            Subject::PrimaryReady,
            token(source, "Primary::Ready", Query::ResolvePath)?,
        ),
        (
            Subject::SecondaryReady,
            token(source, "Secondary::Ready", Query::ResolvePath)?,
        ),
        (
            Subject::SelectOutput,
            token(
                source,
                "<Foreign as renamed::definition::Select>::Output",
                Query::ResolvePath,
            )?,
        ),
        (
            Subject::AttributedMacro,
            token(source, "attributed_macro", Query::ExpandMacro)?,
        ),
        (
            Subject::GenericCall,
            token(
                source,
                "generic_adapter(crate::shadow::Anchor)",
                Query::ResolveCall,
            )?,
        ),
        (
            Subject::PointerCall,
            token(source, "pointer(crate::shadow::Anchor)", Query::ResolveCall)?,
        ),
        (
            Subject::Constructor,
            token(source, "Marker(crate::shadow::Anchor)", Query::ResolveCall)?,
        ),
        (Subject::Direct, function(source, "direct_forward", false)?),
        (
            Subject::Reordered,
            function(source, "reordered_forward", false)?,
        ),
        (Subject::Await, function(source, "tail_await", false)?),
        (
            Subject::Adjusted,
            function(source, "adjusted_forward", false)?,
        ),
        (Subject::Owner, function(source, "with_owner", false)?),
        (
            Subject::ExpandedMethod,
            token(source, "value.unwrap_or(17)", Query::ResolveMethod)?,
        ),
        (Subject::ViaSelf, function(source, "via_self", true)?),
        (
            Subject::ViaParameter,
            function(source, "via_parameter", false)?,
        ),
    ];
    for (subject, name, _, _, _) in REBORROWS {
        plan.push((subject, function(source, name, false)?));
    }
    let (subjects, probes): (Vec<_>, Vec<_>) = plan.into_iter().unzip();
    Ok((
        subjects,
        json!({"files":[{"file":LIB,"queries":probes},
        {"file":NOMINAL,"queries":[{"kind":Query::CrateModules}]},
        {"file":SHARED,"queries":[{"kind":Query::ModuleContexts}]},
        {"file":BINDING,"queries":[
            {"kind":Query::ResolveModuleBinding,"name":"Selected"},
            {"kind":Query::ModuleContexts},
            {"kind":Query::ResolveModuleBinding,"name":"DoesNotExist","expect":"absent"},
            {"kind":Query::ResolveModuleBinding,"name":"feature_only_binding","expect":"absent"}
        ]}]}),
    ))
}

fn modules<'a>(file: &'a CrateReport<Answer>, owner: &Path) -> AnyhowResult<&'a [Module]> {
    let [Answer::ModuleGraph {
        crate_root,
        modules,
    }] = file.results.as_slice()
    else {
        anyhow::bail!("Missing module ownership for {}", file.file.display())
    };
    let mut scopes = BTreeSet::new();
    ensure!(
        crate_root == owner
            && !modules.is_empty()
            && modules
                .iter()
                .all(|m| m.range.start <= m.range.end && scopes.insert(&m.segments)),
        "Duplicate or unowned module definitions for {}",
        file.file.display()
    );
    Ok(modules)
}

fn contexts(file: &CrateReport<Answer>) -> AnyhowResult<&[Scope]> {
    let [Answer::ModuleContexts { contexts }] = file.results.as_slice() else {
        anyhow::bail!("Missing module contexts for {}", file.file.display())
    };
    ensure!(
        contexts.iter().all(|c| c.bindings.is_empty()),
        "Unrequested module bindings"
    );
    Ok(contexts)
}

fn roots<'a>(workspace: &Path, files: &'a mut [CrateReport<Answer>]) -> AnyhowResult<&'a [Answer]> {
    let [consumer, nominal, shared_file, bindings_file] = files else {
        anyhow::bail!("Missing primary semantic source")
    };
    modules(nominal, &workspace.join(NOMINAL))?;
    let lib = workspace.join(LIB);
    let shared = contexts(shared_file)?;
    ensure!(shared.len() == 2, "Wrong number of shared modules");
    for (scope, name) in shared.iter().zip(["first_view", "second_view"]) {
        ensure!(
            scope.crate_root == lib
                && scope.segments == [name]
                && scope.edition == "2021"
                && scope.cfg_flags.iter().any(|f| f == "foundation_generated"),
            "Wrong shared source context"
        );
    }
    let [Answer::ModuleBindings {
        name,
        contexts: bindings,
    }, Answer::ModuleContexts { contexts: mapped }, missing, feature_only] =
        bindings_file.results.as_mut_slice()
    else {
        anyhow::bail!("Missing context bindings")
    };
    ensure!(
        name == "Selected" && bindings.len() == 2,
        "No mapped bindings"
    );
    for (context, owner) in bindings.iter_mut().zip(["left", "right"]) {
        ensure!(
            context.segments == [owner, "body"] && context.crate_root == lib,
            "Wrong binding scope"
        );
        let bound = mem::take(&mut context.bindings);
        let [ty, value] = bound.as_slice() else {
            anyhow::bail!("Missing dual namespace binding")
        };
        ensure!(
            ty.namespace == Namespace::Type
                && value.namespace == Namespace::Value
                && ty.definition == format!("{owner}::LocalType")
                && value.definition == ty.definition
                && ty.crate_root == lib
                && value.crate_root == lib,
            "Type and value bindings disagree"
        );
    }
    ensure!(mapped == bindings, "Binding context changed");
    for (item, identifier) in [
        (missing, "DoesNotExist"),
        (feature_only, "feature_only_binding"),
    ] {
        ensure!(
            matches!(item, Answer::ModuleBindingAbsent{name,contexts} if name==identifier && contexts==mapped),
            "Invalid absence proof for {identifier}"
        );
    }
    Ok(&consumer.results)
}

/// Check authored, expanded and nested definitions without treating a display name as identity.
fn inspect_symbols(
    work: &Path,
    core: &Path,
    source: &str,
    answers: &Findings<'_>,
) -> AnyhowResult<()> {
    let lib = work.join(LIB);
    let nominal = work.join(NOMINAL);
    let shapes = work.join(SHAPES);
    for (subject, symbol, root) in [
        (Subject::ForeignAnchor, "definition::Anchor", &nominal),
        (Subject::LocalAnchor, "shadow::Anchor", &lib),
        (Subject::ForeignCode, "definition::Anchor::CODE", &nominal),
        (Subject::LocalCode, "shadow::Anchor::CODE", &lib),
        (Subject::PrimaryReady, "Primary::Ready", &lib),
        (Subject::SecondaryReady, "Secondary::Ready", &lib),
        (
            Subject::SelectOutput,
            "definition::Select::Output",
            &nominal,
        ),
    ] {
        ensure!(
            matches!(answers.answer(subject)?, Answer::ResolvedPath{definition,crate_root,..}
            if definition==symbol && crate_root==root),
            "Wrong definition or owner for {subject:?}"
        );
    }
    let Answer::ModuleGraph {
        crate_root,
        modules,
    } = answers.answer(Subject::Modules)?
    else {
        anyhow::bail!("No consumer module graph")
    };
    ensure!(crate_root == &lib, "Wrong consumer crate");
    for view in ["first_view", "second_view"] {
        let mut matches = modules.iter().filter(|module| module.segments == [view]);
        let module = matches
            .next()
            .with_context(|| format!("Missing shared module {view}"))?;
        ensure!(
            matches.next().is_none()
                && module.source_file == work.join(SHARED)
                && !module.from_expansion
                && module.range.start < module.range.end,
            "Repeated or foreign shared module {view}"
        );
    }
    ensure!(
        !modules.iter().any(|m| m.segments == ["only_with_feature"]),
        "Inactive module admitted"
    );
    for (subject, kind, method, symbol, root) in [
        (
            Subject::TraitStatus,
            Owner::Trait,
            "status",
            "definition::Status",
            nominal.as_path(),
        ),
        (
            Subject::InherentStatus,
            Owner::Inherent,
            "status",
            "shadow::Anchor",
            lib.as_path(),
        ),
        (
            Subject::ExpandedMethod,
            Owner::Inherent,
            "unwrap_or",
            "option::Option",
            core,
        ),
    ] {
        let Answer::ResolvedMethod {
            span,
            expanded_span,
            name,
            owner,
            definition,
            crate_root,
        } = answers.answer(subject)?
        else {
            anyhow::bail!("No resolved method for {subject:?}")
        };
        ensure!(
            *owner == kind && name == method && definition == symbol && crate_root == root,
            "Method owner mismatch for {subject:?}"
        );
        if subject == Subject::ExpandedMethod {
            // expose_attribute preserves the original item, then appends its import.
            // This expression and its preceding tokens contain no literals with whitespace.
            let original = source
                .get(..span.start)
                .context("Invalid attributed item span")?;
            let start = original
                .rfind("pub fn read_default(")
                .context("Missing attributed method caller")?;
            let compact = original[start..]
                .bytes()
                .filter(|b| !b.is_ascii_whitespace())
                .count();
            let call = source
                .get(span.start..span.end)
                .context("Invalid expanded method query")?;
            ensure!(
                call == "value.unwrap_or(17)"
                    && *expanded_span
                        == Some(Span {
                            start: compact,
                            end: compact + call.len()
                        }),
                "Expansion lacks the original method position"
            );
        } else {
            ensure!(
                expanded_span.is_none(),
                "Authored method replaced with an expansion"
            );
        }
    }
    let status = (nominal.as_path(), "definition::Status");
    let copy = (core, "marker::Copy");
    let sized = (core, "marker::Sized");
    let send = (core, "marker::Send");
    let optional = (core, "option::Option");
    for subject in [
        Subject::NestedType,
        Subject::Projection,
        Subject::BoundedOpaque,
        Subject::Opaque,
        Subject::TraitObject,
        Subject::SendObject,
    ] {
        let Answer::ResolvedType {
            nominal_types,
            projection_traits,
            principal_and_opaque_traits,
            explicit_trait_bounds,
            ..
        } = answers.answer(subject)?
        else {
            anyhow::bail!("Missing lowered type for {subject:?}")
        };
        let named: &[(&Path, &str)] = match subject {
            Subject::NestedType => &[
                optional,
                (&lib, "shadow::Anchor"),
                (&nominal, "definition::Anchor"),
            ],
            Subject::Projection => &[optional],
            _ => &[],
        };
        definitions(nominal_types, named)?;
        let projected = &[(nominal.as_path(), "definition::Select")];
        definitions(
            projection_traits,
            if subject == Subject::Projection {
                projected
            } else {
                &[]
            },
        )?;
        let principal: &[(&Path, &str)] = match subject {
            Subject::BoundedOpaque => &[copy, sized, status],
            Subject::Opaque => &[sized, status],
            Subject::TraitObject => &[status],
            _ => &[],
        };
        definitions(principal_and_opaque_traits, principal)?;
        let bounds: &[(&Path, &str)] = match subject {
            Subject::BoundedOpaque => &[copy, status],
            Subject::Opaque => &[status],
            Subject::TraitObject => &[send, status],
            Subject::SendObject => &[send],
            _ => &[],
        };
        ensure!(
            bounds.len() == explicit_trait_bounds.len()
                && bounds
                    .iter()
                    .all(|&(root, trait_name)| explicit_trait_bounds
                        .iter()
                        .any(|b| !b.relaxed && b.crate_root == root && b.definition == trait_name)),
            "Missing, repeated or relaxed trait bound for {subject:?}"
        );
    }
    let shape_source = fs::read_to_string(&shapes)?;
    for subject in [
        Subject::Include,
        Subject::Export,
        Subject::QualifiedItem,
        Subject::NestedExport,
        Subject::BlockImport,
        Subject::Attribute,
        Subject::Derives,
        Subject::AttributedMacro,
    ] {
        let Answer::ExpandedMacro { span, expansions } = answers.answer(subject)? else {
            anyhow::bail!("No expansion for {subject:?}")
        };
        let identities: &[(&str, &Path, Option<usize>, Option<ImportSite>)] = match subject {
            Subject::Include => &[("macros::builtin::include", core, None, None)],
            Subject::Export => &[("generated_export", &lib, None, Some(ImportSite::Public))],
            Subject::QualifiedItem => &[("emit_qualified_item", &shapes, None, None)],
            Subject::NestedExport => &[
                ("nested_generated_export", &lib, None, None),
                ("generated_export", &lib, Some(0), Some(ImportSite::Public)),
            ],
            Subject::BlockImport => &[("import_size_of", &lib, None, Some(ImportSite::Block))],
            Subject::Attribute => &[("expose_attribute", &shapes, None, Some(ImportSite::Public))],
            Subject::Derives => &[
                ("ExposeImport", &shapes, None, Some(ImportSite::Crate)),
                ("NoAdditionalItems", &shapes, None, None),
            ],
            Subject::AttributedMacro => &[
                ("attributed_macro", &lib, None, None),
                (
                    "replace_fixture",
                    &shapes,
                    Some(0),
                    Some(ImportSite::Public),
                ),
            ],
            _ => anyhow::bail!("Expected an expansion query"),
        };
        ensure!(
            expansions.len() == identities.len(),
            "Wrong expansion count for {subject:?}"
        );
        for (item, &(name, owner, parent, site)) in expansions.iter().zip(identities) {
            let range = item.invocation;
            ensure!(
                item.parent_expansion == parent
                    && item.definition == name
                    && item.crate_root == owner
                    && range.start < range.end
                    && (item.output_bytes > 0) == (name != "NoAdditionalItems"),
                "Wrong expansion ownership for {name}"
            );
            if let Some(p) = parent {
                ensure!(
                    range.end <= expansions[p].output_bytes,
                    "Macro escaped its original expansion"
                );
            } else {
                ensure!(
                    range.start < span.end && span.start < range.end && range.end <= source.len(),
                    "Unrelated expansion for {name}"
                );
            }
            let origin = &item.definition_source;
            let bounds = origin.span.start..origin.span.end;
            if owner == lib {
                ensure!(
                    origin.path == lib
                        && source
                            .get(bounds)
                            .is_some_and(|body| body.starts_with(&format!("macro_rules! {name}"))),
                    "Wrong macro definition site for {name}"
                );
            } else if owner == shapes {
                ensure!(
                    origin.path == shapes
                        && shape_source
                            .get(bounds)
                            .is_some_and(|body| body.contains(name)),
                    "Wrong procedural definition site for {name}"
                );
            } else {
                ensure!(
                    origin
                        .path
                        .starts_with(core.parent().context("No core source root")?)
                        && !bounds.is_empty(),
                    "Unexpected builtin origin"
                );
            }
            match (site, item.imports.as_slice()) {
                (None, []) => {}
                (Some(required), [actual]) => ensure!(
                    actual.span.start < actual.span.end
                        && actual.span.end <= item.output_bytes
                        && (actual.visibility.as_deref(), actual.block_scoped)
                            == required.evidence(),
                    "Wrong import for {name}"
                ),
                _ => anyhow::bail!("Replaced or duplicate import for {name}"),
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum ImportSite {
    Public,
    Crate,
    Block,
}
impl ImportSite {
    fn evidence(self) -> (Option<&'static str>, bool) {
        match self {
            Self::Public => (Some("pub"), false),
            Self::Crate => (Some("pub(crate)"), false),
            Self::Block => (None, true),
        }
    }
}
fn inspect_bodies(work: &Path, core: &Path, answers: &Findings<'_>) -> AnyhowResult<()> {
    let nominal = work.join(NOMINAL);
    let lib = work.join(LIB);
    let anchor = (lib.as_path(), "shadow::Anchor");
    for subject in [
        Subject::GenericCall,
        Subject::PointerCall,
        Subject::Constructor,
    ] {
        let Answer::ResolvedCall {
            callee,
            parameters,
            output,
            ..
        } = answers.answer(subject)?
        else {
            anyhow::bail!("Missing resolved call for {subject:?}")
        };
        match (subject, callee) {
            (
                Subject::GenericCall,
                Callee::Function {
                    crate_root,
                    definition,
                },
            ) if *crate_root == nominal && definition == "definition::wrapped" => {}
            (Subject::PointerCall, Callee::FunctionPointer) => {}
            (
                Subject::Constructor,
                Callee::TupleConstructor {
                    crate_root,
                    definition,
                },
            ) if *crate_root == lib && definition == "Marker" => {}
            _ => anyhow::bail!("Wrong callee identity for {subject:?}"),
        }
        let [parameter] = parameters.as_slice() else {
            anyhow::bail!("Wrong call arity for {subject:?}")
        };
        parameter.plain(&[anchor])?;
        if subject == Subject::Constructor {
            output.plain(&[(&lib, "Marker")])?;
        } else {
            output.plain(&[anchor, (core, "option::Option")])?;
        }
    }
    let ordinary = [
        (
            Subject::Direct,
            "direct_forward",
            "definition::wrapped",
            0,
            0,
        ),
        (Subject::Reordered, "reordered_forward", "choose", 0, 0),
        (Subject::Await, "tail_await", "async_identity", 0, 0),
        (Subject::Adjusted, "adjusted_forward", "text_bytes", 1, 0),
        (Subject::ViaSelf, "Counter::via_self", "Counter::add", 0, 0),
        (Subject::ViaParameter, "via_parameter", "Counter::add", 0, 0),
    ];
    for (subject, name, target, adjustments, same) in ordinary.into_iter().chain(REBORROWS) {
        let Answer::FunctionBody {
            definition,
            association,
            crate_root,
            is_async,
            is_unsafe,
            explicit_abi,
            required_trait_member,
            body,
            ..
        } = answers.answer(subject)?
        else {
            anyhow::bail!("Missing function body for {subject:?}")
        };
        let expected = if subject == Subject::ViaSelf {
            Association::Inherent
        } else {
            Association::Free
        };
        ensure!(
            definition == name
                && *association == expected
                && *crate_root == lib
                && !is_unsafe
                && !explicit_abi
                && !required_trait_member
                && *is_async == (subject == Subject::Await),
            "Wrong function identity for {name}"
        );
        let Body::SingleTailCall {
            callee:
                Callee::Function {
                    definition: callee,
                    crate_root: owner,
                },
            awaited,
            positional_parameters,
            arguments_with_adjustments,
            same_shared_reference_reborrows,
            return_adjusted,
            receiver,
        } = body
        else {
            anyhow::bail!("No direct tail call in {name}")
        };
        let expected_owner = if subject == Subject::Direct {
            &nominal
        } else {
            &lib
        };
        let binding = match subject {
            Subject::ViaSelf => Some(Binding::SelfParameter),
            Subject::ViaParameter => Some(Binding::FirstParameter),
            _ => None,
        };
        ensure!(
            owner == expected_owner
                && callee == target
                && !return_adjusted
                && *awaited == *is_async
                && *positional_parameters == (subject != Subject::Reordered)
                && *arguments_with_adjustments == adjustments
                && *same_shared_reference_reborrows == same
                && *receiver
                    == binding.map(|binding| Receiver {
                        binding,
                        adjusted: true
                    }),
            "Changed call target, receiver or forwarding adjustments for {name}"
        );
    }
    ensure!(
        matches!(answers.answer(Subject::Owner)?,Answer::FunctionBody{
        definition,crate_root,association:Association::Free,required_trait_member:false,is_async:false,
        is_unsafe:false,explicit_abi:false,body:Body::Other{statements:2},..
    } if definition=="with_owner" && *crate_root==lib),
        "Ownership statements disappeared"
    );
    Ok(())
}

fn cross(fixture: &Fixture<'_>, target: &str) -> AnyhowResult<()> {
    fixture.command(
        "cargo",
        &[
            "check",
            "--locked",
            "--offline",
            "--workspace",
            "--all-targets",
            "--target",
            target,
        ],
        150,
    )?;
    let config = fixture.command("rustc", &["--print", "cfg", "--target", target], 30)?;
    let cfg = |key: &str| -> AnyhowResult<String> {
        let mut values = config
            .lines()
            .filter_map(|line| line.strip_prefix(&format!("{key}=")));
        let value = serde_json::from_str(values.next().context("Missing target cfg")?)?;
        ensure!(values.next().is_none(), "Repeated target cfg");
        Ok(value)
    };
    let os = cfg("target_os")?;
    let arch = cfg("target_arch")?;
    let result = fixture.query(
        json!({"target":target,"all_targets":true,"files":[
            {"file":LIB,"queries":[{"kind":Query::CrateModules}]},
            {"file":"consumer/src/compile_unit.rs","queries":[{"kind":Query::ModuleContexts}]}
        ]}),
        None,
    )?;
    let files = Vec::<CrateReport<Answer>>::deserialize(&result["files"])?;
    let [consumer, cross_unit] = files.as_slice() else {
        anyhow::bail!("Incomplete cross target result")
    };
    ensure!(
        modules(consumer, &fixture.workspace.join(LIB))?
            .iter()
            .any(|m| m.segments == ["linux_target_only"])
            == (os == "linux"),
        "Cross-target cfg differs from rustc"
    );
    let active = contexts(cross_unit)?;
    ensure!(active.len() == 2, "Wrong cross-target context count");
    for (file, segment) in [
        (LIB, "compile_unit"),
        ("consumer/tests/reuse_source.rs", "inside_integration"),
    ] {
        let context = active
            .iter()
            .find(|c| c.crate_root == fixture.workspace.join(file))
            .context("Missing cross-target owner")?;
        ensure!(
            context.segments == [segment]
                && context.cfg_values.get("target_arch").map(Vec::as_slice)
                    == Some(slice::from_ref(&arch))
                && context.cfg_values.get("target_os").map(Vec::as_slice)
                    == Some(slice::from_ref(&os)),
            "Mismatched cross-target source {file}"
        );
    }
    Ok(())
}

fn inspect(
    work: &Path,
    core: &Path,
    source: &str,
    subjects: &[Subject],
    result: &Value,
) -> AnyhowResult<usize> {
    let mut files = Vec::<CrateReport<Answer>>::deserialize(&result["files"])
        .context("Malformed semantic fixture response")?;
    ensure!(
        files
            .iter()
            .map(|f| f.file.as_path())
            .eq([LIB, NOMINAL, SHARED, BINDING].map(Path::new)),
        "Changed semantic fixture order"
    );
    let results = roots(work, &mut files)?;
    let answers = Findings::bind(subjects, results)?;
    inspect_symbols(work, core, source, &answers)?;
    inspect_bodies(work, core, &answers)?;
    Ok(files.iter().map(|file| file.results.len()).sum())
}

pub(super) fn verify(fixture: &Fixture<'_>, target: Option<&str>) -> AnyhowResult<()> {
    fixture.command("cargo", &["generate-lockfile", "--offline"], 45)?;
    fixture.command(
        "cargo",
        &["check", "--locked", "--offline", "--workspace"],
        85,
    )?;
    let test = "tests::forwarding_adjustments_are_observable";
    let log = fixture.command(
        "cargo",
        &[
            "test",
            "--locked",
            "--offline",
            "-p",
            "foundation_semantic_consumer",
            "--lib",
            test,
            "--",
            "--exact",
        ],
        85,
    )?;
    ensure!(cases::passed(&log, test), "No independent forwarding test");
    let source = fixture.source(LIB)?;
    let (subjects, primary) = request(&source)?;
    let result = fixture.query(primary.clone(), None)?;
    let core = PathBuf::from(
        fixture
            .command("rustc", &["--print", "sysroot"], 30)?
            .trim(),
    )
    .canonicalize()?
    .join("lib/rustlib/src/rust/library/core/src/lib.rs");
    let total = inspect(&fixture.workspace, &core, &source, &subjects, &result)?;
    eprintln!("FD005: verified exact libtest, receiver binding, shared reborrows, overloaded deref and unsizing");
    fixture.command(
        "cargo",
        &[
            "check",
            "--locked",
            "--offline",
            "--workspace",
            "--features",
            "extra-module",
        ],
        85,
    )?;
    let features = json!({"features":["extra-module"],"files":[{"file":LIB,"queries":[{"kind":Query::CrateModules}]},
        {"file":SHARED,"queries":[{"kind":Query::ModuleContexts}]},{"file":BINDING,"queries":[{"kind":Query::ModuleContexts}]}]});
    let feature = fixture.query(features, None)?;
    let files = Vec::<CrateReport<Answer>>::deserialize(&feature["files"])?;
    let [consumer, shared, bindings] = files.as_slice() else {
        anyhow::bail!("Incomplete feature context result")
    };
    ensure!(
        modules(consumer, &fixture.workspace.join(LIB))?
            .iter()
            .any(|m| m.segments == ["only_with_feature"]),
        "Selected feature did not activate its module"
    );
    for (file, expected) in [
        (
            shared,
            vec![&["first_view"][..], &["second_view"], &["third_view"]],
        ),
        (bindings, vec![&["left", "body"][..], &["right", "body"]]),
    ] {
        let active = contexts(file)?;
        ensure!(
            active.len() == expected.len()
                && active
                    .iter()
                    .zip(expected)
                    .all(|(c, segments)| c.segments == segments
                        && c.crate_root == fixture.workspace.join(LIB)
                        && c.cfg_values
                            .get("feature")
                            .is_some_and(|f| f.iter().any(|value| value == "extra-module"))),
            "Wrong contexts after feature transition"
        );
    }
    let mut refusals = 0usize;
    for (file, queries, diagnostic) in [
        (LIB, json!([]), "at least one query"),
        (
            LIB,
            json!([{"kind":"expand_macro","span":{"start":0,"end":1}}]),
            "macro invocation at the requested byte offsets",
        ),
        (
            SHARED,
            json!([token(
                &fixture.source(SHARED)?,
                "crate::shadow::Anchor",
                Query::ResolvePath
            )?]),
            "multiple Rust module contexts",
        ),
        (
            BINDING,
            json!([{"kind":Query::ResolveModuleBinding,"name":"DoesNotExist"}]),
            "no resolved binding",
        ),
    ] {
        fixture.query(
            json!({"files":[{"file":file,"queries":queries}]}),
            Some(diagnostic),
        )?;
        refusals += 1;
    }
    for (selected, name, message) in [
        (false, "Selected", "unexpectedly has a resolved binding"),
        (
            true,
            "feature_only_binding",
            "Module right::body unexpectedly has a resolved binding",
        ),
        (
            false,
            "Selected::Invalid",
            "Expected one Rust binding identifier",
        ),
    ] {
        let enabled: &[&str] = if selected { &["extra-module"] } else { &[] };
        let query = json!({"features":enabled,"files":[{"file":BINDING,"queries":[{"kind":Query::ResolveModuleBinding,"name":name,"expect":"absent"}]}]});
        fixture.query(query, Some(message))?;
        refusals += 1;
    }
    if let Some(value) = target {
        cross(fixture, value)?;
    }
    fs::write(
        fixture.workspace.join("consumer/build.rs"),
        "fn main() { std::process::exit(72); }\n",
    )?;
    fixture.query(primary, Some("build scripts did not finish successfully"))?;
    refusals += 1;
    ensure!(refusals == 8, "Missing approved compiler refusal");
    ensure!(total == 44, "Changed approved primary query selection");
    println!("Verified {total} semantic results, two shared source contexts, one feature activation and eight refusals");
    Ok(())
}
