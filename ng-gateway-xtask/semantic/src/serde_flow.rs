//! Trace actual JSON values without treating unrelated Serde calls as a round trip.

use crate::{Definition, Span};
use anyhow::{Context, Result};
use ra_ap_hir::{
    db::HirDatabase, Adt, AsAssocItem, Crate, Function, HirDisplay, Local, PathResolution,
    Semantics, Type,
};
use ra_ap_syntax::{
    ast::{self, HasArgList, HasAttrs},
    AstNode,
};
use ra_ap_vfs::Vfs;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};

const MAXIMUM_CODEC_HELPERS: usize = 8;

#[derive(Serialize)]
pub(super) struct Facts {
    #[serde(flatten)]
    function: Definition,
    flows: Vec<Flow>,
}

#[derive(Serialize)]
struct Flow {
    representation: Representation,
    data_flow: &'static str,
    encoder: Definition,
    decoder: Definition,
    encoder_span: Span,
    decoder_span: Span,
    source_type: String,
    output_type: String,
    same_type: bool,
    other_uses: usize,
    opaque_macros: bool,
    encoder_helpers: Vec<Definition>,
    decoder_helpers: Vec<Definition>,
    source_record: RecordProof,
    output_record: RecordProof,
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Representation {
    Value,
    Bytes,
    Text,
}

enum Operation {
    Encode(Representation),
    Decode(Representation),
}

struct Codec {
    operation: Operation,
    definition: Definition,
    helpers: Vec<Definition>,
}

struct Trace<'db> {
    call: ast::CallExpr,
    uses: HashMap<Local<'db>, Span>,
}

#[derive(Default, Serialize)]
struct RecordProof {
    type_has_serde_attributes: bool,
    scalar_fields: BTreeMap<String, String>,
    derives: Vec<Definition>,
}

impl Facts {
    pub(super) fn inspect<'db, DB: HirDatabase>(
        function: &ast::Fn,
        semantic: &Semantics<'db, DB>,
        vfs: &Vfs,
    ) -> Result<Self> {
        let database = semantic.db;
        let definition = semantic
            .to_fn_def(function)
            .context("Serde flow requires a compiled function")?;
        let mut report = Self {
            function: Definition::resolve(definition.into(), database, vfs)?,
            flows: Vec::new(),
        };
        let Some(body) = function.body() else {
            return Ok(report);
        };
        let krate = definition.module(database).krate(database);
        let display_target = krate.to_display_target(database);
        let bindings: HashMap<_, _> = body
            .syntax()
            .descendants()
            .filter_map(ast::LetStmt::cast)
            .filter_map(|statement| immutable_binding(statement, semantic))
            .collect();
        let opaque_macros = body
            .syntax()
            .descendants()
            .any(|node| ast::MacroCall::can_cast(node.kind()));
        for call in body.syntax().descendants().filter_map(ast::CallExpr::cast) {
            let Some(Codec {
                operation: Operation::Decode(representation),
                definition: decoder,
                helpers: decoder_helpers,
            }) = codec(call.clone(), krate, semantic, vfs)?
            else {
                continue;
            };
            let Some(input) = call.arg_list().and_then(|args| args.args().next()) else {
                continue;
            };
            let Some(Trace {
                call: origin,
                uses: used,
            }) = trace(input, &bindings, semantic)
            else {
                continue;
            };
            let Some(Codec {
                operation: Operation::Encode(encoded),
                definition: encoder,
                helpers: encoder_helpers,
            }) = codec(origin.clone(), krate, semantic, vfs)?
            else {
                continue;
            };
            if encoded != representation || encoder.crate_root != decoder.crate_root {
                continue;
            }
            let input = origin
                .arg_list()
                .and_then(|args| args.args().next())
                .and_then(|expr| semantic.type_of_expr(&expr))
                .context("Serde encoder input type is unresolved")?
                .adjusted()
                .strip_references();
            let decoder_span = call.syntax().text_range().into();
            let result = semantic
                .type_of_expr(&ast::Expr::CallExpr(call))
                .context("Serde decoder result type is unresolved")?;
            let (result_type, args) = result
                .original
                .as_adt_with_args()
                .context("Serde decoder lacks its Result type")?;
            ensure_result(result_type.into(), database, vfs)?;
            let output = args
                .into_iter()
                .next()
                .flatten()
                .context("Serde decoder lacks its inferred payload type")?;
            let same_type = input == output;
            let other_uses = if used.is_empty() {
                0
            } else {
                body.syntax()
                    .descendants()
                    .filter_map(ast::PathExpr::cast)
                    .filter(|path| {
                        path_local(path, semantic)
                            .and_then(|local| used.get(&local))
                            .is_some_and(|span| *span != path.syntax().text_range().into())
                    })
                    .count()
            };
            report.flows.push(Flow {
                representation,
                data_flow: if used.is_empty() { "direct" } else { "binding" },
                encoder,
                decoder,
                encoder_span: origin.syntax().text_range().into(),
                decoder_span,
                source_type: input.display(database, display_target).to_string(),
                output_type: output.display(database, display_target).to_string(),
                same_type,
                other_uses,
                opaque_macros: opaque_macros && !used.is_empty(),
                encoder_helpers,
                decoder_helpers,
                source_record: RecordProof::inspect(&input, semantic, vfs)?,
                output_record: RecordProof::inspect(&output, semantic, vfs)?,
            });
        }
        Ok(report)
    }
}

fn ensure_result(
    definition: ra_ap_hir::ModuleDef,
    database: &dyn HirDatabase,
    vfs: &Vfs,
) -> Result<()> {
    let origin = definition
        .module(database)
        .map(|module| module.krate(database).origin(database));
    anyhow::ensure!(
        origin.is_some_and(|origin| origin.is_lang())
            && Definition::resolve(definition, database, vfs)?.definition == "result::Result",
        "Serde decoder did not return the standard Result"
    );
    Ok(())
}

fn codec<DB: HirDatabase>(
    mut call: ast::CallExpr,
    owner: Crate,
    semantic: &Semantics<'_, DB>,
    vfs: &Vfs,
) -> Result<Option<Codec>> {
    let database = semantic.db;
    let mut helpers = Vec::new();
    loop {
        let Some(callee @ ast::Expr::PathExpr(_)) = call.expr() else {
            return Ok(None);
        };
        let Some(function) = semantic
            .resolve_expr_as_callable(&callee)
            .and_then(|callee| callee.as_function())
        else {
            return Ok(None);
        };
        let krate = function.module(database).krate(database);
        if krate == owner {
            let Some(next) = forwarded_input(function, semantic) else {
                return Ok(None);
            };
            let identity = Definition::resolve(function.into(), database, vfs)?;
            if helpers.len() == MAXIMUM_CODEC_HELPERS || helpers.contains(&identity) {
                return Ok(None);
            }
            helpers.push(identity);
            call = next;
            continue;
        }
        if !krate.origin(database).is_lib()
            || !krate
                .display_name(database)
                .is_some_and(|name| name.canonical_name().as_str() == "serde_json")
        {
            return Ok(None);
        }
        let definition = Definition::resolve(function.into(), database, vfs)?;
        let operation = match definition.definition.as_str() {
            "value::to_value" => Operation::Encode(Representation::Value),
            "value::from_value" => Operation::Decode(Representation::Value),
            "ser::to_vec" => Operation::Encode(Representation::Bytes),
            "de::from_slice" => Operation::Decode(Representation::Bytes),
            "ser::to_string" => Operation::Encode(Representation::Text),
            "de::from_str" => Operation::Decode(Representation::Text),
            _ => return Ok(None),
        };
        return Ok(Some(Codec {
            operation,
            definition,
            helpers,
        }));
    }
}

fn forwarded_input<DB: HirDatabase>(
    definition: Function,
    semantic: &Semantics<'_, DB>,
) -> Option<ast::CallExpr> {
    if definition.as_assoc_item(semantic.db).is_some() {
        return None;
    }
    let source = semantic.source(definition)?;
    if source.file_id.is_macro()
        || source.value.async_token().is_some()
        || source.value.unsafe_token().is_some()
        || source.value.attrs().next().is_some()
    {
        return None;
    }
    let parameters = source.value.param_list()?;
    let mut parameters = parameters.params();
    let ast::Pat::IdentPat(parameter) = parameters.next()?.pat()? else {
        return None;
    };
    if parameters.next().is_some()
        || parameter.mut_token().is_some()
        || parameter.ref_token().is_some()
        || parameter.at_token().is_some()
    {
        return None;
    }
    let body = source.value.body()?;
    if body.statements().next().is_some() {
        return None;
    }
    let ast::Expr::CallExpr(call) = body.tail_expr()? else {
        return None;
    };
    let arguments = call.arg_list()?;
    let mut arguments = arguments.args();
    let ast::Expr::PathExpr(input) = arguments.next()? else {
        return None;
    };
    (arguments.next().is_none()
        && semantic.to_def(&parameter)? == path_local(&input, semantic)?
        && !semantic
            .type_of_expr(&ast::Expr::PathExpr(input))?
            .has_adjustment())
    .then_some(call)
}

fn immutable_binding<'db, DB: HirDatabase>(
    statement: ast::LetStmt,
    semantic: &Semantics<'db, DB>,
) -> Option<(Local<'db>, ast::Expr)> {
    let ast::Pat::IdentPat(binding) = statement.pat()? else {
        return None;
    };
    if binding.mut_token().is_some()
        || binding.ref_token().is_some()
        || binding.at_token().is_some()
        || statement.let_else().is_some()
    {
        return None;
    }
    Some((semantic.to_def(&binding)?, statement.initializer()?))
}

fn path_local<'db, DB: HirDatabase>(
    path: &ast::PathExpr,
    semantic: &Semantics<'db, DB>,
) -> Option<Local<'db>> {
    match semantic.resolve_path(&path.path()?) {
        Some(PathResolution::Local(local)) => Some(local),
        _ => None,
    }
}

fn trace<'db, DB: HirDatabase>(
    mut expr: ast::Expr,
    bindings: &HashMap<Local<'db>, ast::Expr>,
    semantic: &Semantics<'db, DB>,
) -> Option<Trace<'db>> {
    let mut uses = HashMap::new();
    loop {
        expr = match expr {
            ast::Expr::CallExpr(call) => return Some(Trace { call, uses }),
            ast::Expr::TryExpr(result) => result.expr()?,
            ast::Expr::ParenExpr(parenthesized) => parenthesized.expr()?,
            ast::Expr::RefExpr(reference) if reference.mut_token().is_none() => reference.expr()?,
            ast::Expr::PathExpr(path) => {
                let local = path_local(&path, semantic)?;
                if uses
                    .insert(local, path.syntax().text_range().into())
                    .is_some()
                {
                    return None;
                }
                bindings.get(&local)?.clone()
            }
            _ => return None,
        };
    }
}

impl RecordProof {
    fn inspect<'db, DB: HirDatabase>(
        payload: &Type<'db>,
        semantic: &Semantics<'db, DB>,
        vfs: &Vfs,
    ) -> Result<Self> {
        let database = semantic.db;
        let Some((Adt::Struct(structure), arguments)) = payload.as_adt_with_args() else {
            return Ok(Self::default());
        };
        let Some(source) = semantic.source(structure) else {
            return Ok(Self::default());
        };
        let mut proof = Self::default();
        let mut other_attributes = false;
        for attribute in source
            .value
            .syntax()
            .descendants()
            .filter_map(ast::Attr::cast)
        {
            let Some(meta) = attribute.meta() else {
                other_attributes = true;
                continue;
            };
            let Some(path) = meta.path() else {
                other_attributes = true;
                continue;
            };
            match path.syntax().text().to_string().as_str() {
                "serde" => proof.type_has_serde_attributes = true,
                "doc" => {}
                "derive" => {
                    for definition in semantic
                        .resolve_derive_macro(&meta)
                        .into_iter()
                        .flatten()
                        .flatten()
                    {
                        let definition = Definition::resolve(definition.into(), database, vfs)?;
                        if matches!(definition.definition.as_str(), "Serialize" | "Deserialize") {
                            proof.derives.push(definition);
                        }
                    }
                }
                _ => other_attributes = true,
            }
        }
        let edition = structure.module(database).krate(database).edition(database);
        if !source.file_id.is_macro()
            && structure
                .module(database)
                .krate(database)
                .origin(database)
                .is_local()
            && arguments.is_empty()
            && matches!(
                source.value.field_list(),
                Some(ast::FieldList::RecordFieldList(_))
            )
            && !proof.type_has_serde_attributes
            && !other_attributes
        {
            let fields = structure.fields(database);
            proof.scalar_fields = fields
                .into_iter()
                .map(|field| {
                    let scalar = field
                        .ty(database)
                        .as_builtin()?
                        .name()
                        .display(database, edition)
                        .to_string();
                    matches!(
                        scalar.as_str(),
                        "bool" | "i8" | "i16" | "i32" | "i64" | "u8" | "u16" | "u32" | "u64"
                    )
                    .then(|| {
                        (
                            field.name(database).display(database, edition).to_string(),
                            scalar,
                        )
                    })
                })
                .collect::<Option<_>>()
                .unwrap_or_default();
        }
        proof.derives.sort_unstable();
        proof.derives.dedup();
        Ok(proof)
    }
}
