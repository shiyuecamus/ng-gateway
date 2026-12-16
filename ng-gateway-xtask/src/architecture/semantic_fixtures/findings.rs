//! The compiled fixture has a closed answer set. The exchange owner checks each
//! authored span before we interpret definitions, expansions or call targets.
use crate::architecture::{
    function_policy::{Association, Body},
    semantic_receipt::{Callee, Span},
};
use anyhow::{ensure, Result as AnyhowResult};
use serde::{de::IgnoredAny, Deserialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Answer {
    ModuleGraph {
        crate_root: PathBuf,
        modules: Vec<Module>,
    },
    ModuleContexts {
        contexts: Vec<Scope>,
    },
    ModuleBindings {
        name: String,
        contexts: Vec<Scope>,
    },
    ModuleBindingAbsent {
        name: String,
        contexts: Vec<Scope>,
    },
    ResolvedPath {
        #[serde(rename = "span")]
        _span: Span,
        crate_root: PathBuf,
        definition: String,
    },
    ResolvedMethod {
        span: Span,
        expanded_span: Option<Span>,
        name: String,
        owner: Owner,
        crate_root: PathBuf,
        definition: String,
    },
    ResolvedType {
        #[serde(rename = "span")]
        _span: Span,
        nominal_types: Vec<Definition>,
        projection_traits: Vec<Definition>,
        principal_and_opaque_traits: Vec<Definition>,
        explicit_trait_bounds: Vec<Bound>,
    },
    ResolvedCall {
        #[serde(rename = "span")]
        _span: Span,
        callee: Callee,
        parameters: Vec<Types>,
        output: Types,
    },
    ExpandedMacro {
        span: Span,
        expansions: Vec<Expansion>,
    },
    FunctionBody {
        #[serde(rename = "span")]
        _span: Span,
        crate_root: PathBuf,
        definition: String,
        association: Association,
        required_trait_member: bool,
        is_async: bool,
        is_unsafe: bool,
        explicit_abi: bool,
        #[serde(rename = "factory")]
        _factory: IgnoredAny,
        #[serde(rename = "unary")]
        _unary: IgnoredAny,
        #[serde(rename = "multiple_inputs")]
        _multiple: IgnoredAny,
        body: Body,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Definition {
    pub(super) crate_root: PathBuf,
    pub(super) definition: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Bound {
    pub(super) crate_root: PathBuf,
    pub(super) definition: String,
    pub(super) relaxed: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Types {
    nominal_types: Vec<Definition>,
    principal_and_opaque_traits: Vec<Definition>,
    projection_traits: Vec<Definition>,
}

impl Types {
    pub(super) fn plain(&self, expected: &[(&Path, &str)]) -> AnyhowResult<()> {
        ensure!(
            self.projection_traits.is_empty() && self.principal_and_opaque_traits.is_empty(),
            "A plain call gained projection or opaque owners"
        );
        definitions(&self.nominal_types, expected)
    }
}

/// Equal displayed names from distinct crates are not interchangeable.
pub(super) fn definitions(actual: &[Definition], expected: &[(&Path, &str)]) -> AnyhowResult<()> {
    let selected = actual
        .iter()
        .map(|d| (d.crate_root.as_path(), d.definition.as_str()))
        .collect::<BTreeSet<_>>();
    ensure!(
        selected.len() == actual.len()
            && actual.len() == expected.len()
            && expected.iter().all(|key| selected.contains(key)),
        "Wrong or repeated nominal definition: {selected:?}"
    );
    Ok(())
}

#[derive(Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Owner {
    Trait,
    Inherent,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Module {
    pub(super) segments: Vec<String>,
    pub(super) source_file: PathBuf,
    pub(super) range: Span,
    pub(super) from_expansion: bool,
}

#[derive(Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Scope {
    pub(super) crate_root: PathBuf,
    pub(super) edition: String,
    pub(super) segments: Vec<String>,
    pub(super) cfg_flags: Vec<String>,
    pub(super) cfg_values: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub(super) bindings: Vec<Named>,
}

#[derive(Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Named {
    pub(super) namespace: Namespace,
    pub(super) definition: String,
    pub(super) crate_root: PathBuf,
}

#[derive(Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Namespace {
    Type,
    Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Expansion {
    #[serde(deserialize_with = "Option::deserialize")]
    pub(super) parent_expansion: Option<usize>,
    pub(super) invocation: Span,
    pub(super) definition: String,
    pub(super) crate_root: PathBuf,
    pub(super) definition_source: Origin,
    pub(super) output_bytes: usize,
    pub(super) imports: Vec<Import>,
    #[serde(rename = "absolute_roots")]
    _absolute: IgnoredAny,
    #[serde(rename = "module_layout")]
    _layout: IgnoredAny,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Origin {
    pub(super) path: PathBuf,
    pub(super) span: Span,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Import {
    #[serde(deserialize_with = "Option::deserialize")]
    pub(super) visibility: Option<String>,
    pub(super) block_scoped: bool,
    pub(super) span: Span,
    #[serde(rename = "origin")]
    _origin: IgnoredAny,
    #[serde(rename = "globs")]
    _globs: IgnoredAny,
}

#[cfg(test)]
mod tests {
    use super::{definitions, Answer, Definition};
    use crate::architecture::function_policy::Body;
    use anyhow::{Context, Result as AnyhowResult};
    use serde::Deserialize;
    use serde_json::json;
    use std::path::Path;

    #[test]
    fn an_absent_macro_parent_or_visibility_cannot_prove_a_local_block_import() -> AnyhowResult<()>
    {
        let span = json!({"start":0,"end":7});
        let import =
            json!({"visibility":null,"block_scoped":true,"span":span,"origin":null,"globs":[]});
        let event = json!({"parent_expansion":null,"invocation":span,"crate_root":"consumer.rs",
            "definition":"import_size_of","definition_source":{"path":"consumer.rs","span":span},
            "output_bytes":7,"imports":[import],"absolute_roots":[],"module_layout":{}});
        let good = json!({"kind":"expanded_macro","span":span,"expansions":[event]});
        Answer::deserialize(&good)?;
        for (location, field) in [
            ("/expansions/0", "parent_expansion"),
            ("/expansions/0/imports/0", "visibility"),
        ] {
            let mut wrong = good.clone();
            wrong
                .pointer_mut(location)
                .and_then(|item| item.as_object_mut())
                .context("Missing expansion fixture")?
                .remove(field);
            assert!(Answer::deserialize(&wrong).is_err(), "{field}");
        }
        Ok(())
    }

    #[test]
    fn the_semantic_owner_keeps_multiplicity_and_explicit_adjustment_counts() -> AnyhowResult<()> {
        let actual = || Definition {
            crate_root: "foreign.rs".into(),
            definition: "Anchor".into(),
        };
        let expected = [(Path::new("foreign.rs"), "Anchor")];
        definitions(&[actual()], &expected)?;
        assert!(definitions(&[actual(), actual()], &expected).is_err());
        assert!(definitions(&[actual()], &[(Path::new("local.rs"), "Anchor")]).is_err());
        let mut body = json!({"kind":"single_tail_call","callee":{"kind":"function_pointer"},"awaited":false,
            "positional_parameters":true,"arguments_with_adjustments":0,"return_adjusted":false});
        assert!(Body::deserialize(&body).is_err());
        body["same_shared_reference_reborrows"] = json!(0);
        Body::deserialize(&body)?;
        body["receiver"] = json!(null);
        assert!(Body::deserialize(&body).is_err());
        Ok(())
    }
}
