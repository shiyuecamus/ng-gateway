//! Report expression and binding facts for function ownership reviews.

use ast::{AwaitExpr, BlockExpr, Expr, Fn, MacroCall, Param, Pat, PathExpr, UnaryOp};
mod multiple_inputs;

use crate::{CallTarget, Definition};
use anyhow::{Context, Error as AnyhowError, Result as AnyhowResult};
use multiple_inputs::MultipleInputs;
use ra_ap_hir::{
    db::HirDatabase, Adjust, Adjustment, Adt, AsAssocItem, AssocItem, AssocItemContainer,
    AutoBorrow, CallableKind, Function, HasSource, Local, ModuleDef, Mutability, PathResolution,
    Semantics, Type,
};
use ra_ap_syntax::{
    ast::{self, HasArgList},
    AstNode,
};
use ra_ap_vfs::Vfs;
use serde::Serialize;

#[derive(Serialize)]
pub(super) struct Facts {
    #[serde(flatten)]
    function: Definition,
    #[serde(skip_serializing_if = "Option::is_none")]
    body_crate_root: Option<String>,
    association: Association,
    required_trait_member: bool,
    is_async: bool,
    is_unsafe: bool,
    explicit_abi: bool,
    factory: Option<Factory>,
    unary: Option<Unary>,
    multiple_inputs: Option<MultipleInputs>,
    body: Body,
}

#[derive(Serialize)]
struct Factory {
    returns: Option<Definition>,
    construction: Construction,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Association {
    Free,
    Inherent,
    Trait,
}

#[derive(Serialize)]
struct Unary {
    operand: Definition,
    usage: UnaryUse,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum UnaryUse {
    DirectField,
    IndirectField,
    MatchedOperand,
    Other,
    Unused,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Construction {
    Record,
    TupleStruct,
    TupleVariant,
    UnitVariant,
    Default,
    Other,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Body {
    Declaration,
    Other {
        statements: usize,
    },
    SingleTailCall {
        callee: CallTarget,
        awaited: bool,
        positional_parameters: bool,
        arguments_with_adjustments: usize,
        same_shared_reference_reborrows: usize,
        return_adjusted: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        receiver: Option<MethodReceiver>,
    },
}

#[derive(Serialize)]
struct MethodReceiver {
    binding: &'static str,
    adjusted: bool,
}

impl Facts {
    pub(super) fn inspect<DB: HirDatabase>(
        function: &Fn,
        semantic: &Semantics<'_, DB>,
        vfs: &Vfs,
    ) -> AnyhowResult<Self> {
        let definition = semantic
            .to_fn_def(function)
            .context("Rust function definition is absent")?;
        let syntax = function.body();
        let parameters = definition.num_params(semantic.db);
        let (association, required_trait_member) = Association::of(definition, semantic.db);
        let factory = syntax
            .as_ref()
            .filter(|_| parameters == 0)
            .map(|body| Factory::inspect(definition, body, semantic, vfs))
            .transpose()?;
        let unary = syntax
            .as_ref()
            .filter(|_| parameters == 1)
            .map(|body| Unary::inspect(definition, function, body, semantic, vfs))
            .transpose()?
            .flatten();
        let multiple_inputs = syntax
            .as_ref()
            .filter(|_| parameters > 1)
            .map(|body| MultipleInputs::inspect(definition, function, body, semantic, vfs))
            .transpose()?;
        let body = match syntax {
            Some(body) => Body::inspect(body, function, semantic, vfs)?,
            None => Body::Declaration,
        };
        let function_identity = Definition::resolve(definition.into(), semantic.db, vfs)?;
        let body_crate_root = match &association {
            Association::Trait => {
                let krate = definition.module(semantic.db).krate(semantic.db);
                let root = vfs.file_path(krate.root_file(semantic.db)).to_string();
                (root != function_identity.crate_root).then_some(root)
            }
            _ => None,
        };
        Ok(Self {
            function: function_identity,
            body_crate_root,
            association,
            required_trait_member,
            is_async: function.async_token().is_some(),
            is_unsafe: function.unsafe_token().is_some(),
            explicit_abi: function.abi().is_some(),
            factory,
            unary,
            multiple_inputs,
            body,
        })
    }
}

impl Association {
    fn of(function: Function, database: &dyn HirDatabase) -> (Self, bool) {
        match function
            .as_assoc_item(database)
            .map(|item| item.container(database))
        {
            None => (Self::Free, false),
            Some(AssocItemContainer::Trait(_)) => (Self::Trait, !function.has_body(database)),
            Some(AssocItemContainer::Impl(implementation)) => {
                let Some(trait_) = implementation.trait_(database) else {
                    return (Self::Inherent, false);
                };
                let name = function.name(database);
                let required = trait_.items(database).into_iter().any(|member| {
                    matches!(member, AssocItem::Function(declared)
                        if declared.name(database) == name && !declared.has_body(database))
                });
                (Self::Trait, required)
            }
        }
    }
}

impl Factory {
    fn inspect<DB: HirDatabase>(
        function: Function,
        body: &BlockExpr,
        semantic: &Semantics<'_, DB>,
        vfs: &Vfs,
    ) -> AnyhowResult<Self> {
        let database = semantic.db;
        let output = if function.is_async(database) {
            function.async_ret_type(database)
        } else {
            Some(function.ret_type(database))
        };
        let returns = output
            .and_then(|output| output.as_adt())
            .map(|nominal| Definition::resolve(nominal.into(), database, vfs))
            .transpose()?;
        let construction = body
            .tail_expr()
            .filter(|_| body.statements().next().is_none())
            .map(|tail| Construction::inspect(&tail, semantic, vfs))
            .transpose()?
            .unwrap_or(Construction::Other);
        Ok(Self {
            returns,
            construction,
        })
    }
}

impl Unary {
    fn inspect<DB: HirDatabase>(
        function: Function,
        syntax: &Fn,
        body: &BlockExpr,
        semantic: &Semantics<'_, DB>,
        vfs: &Vfs,
    ) -> AnyhowResult<Option<Self>> {
        let database = semantic.db;
        let parameter = function
            .assoc_fn_params(database)
            .into_iter()
            .next()
            .context("Unary function lacks its compiled parameter")?;
        let Some(adt) = parameter.ty().strip_references().as_adt() else {
            return Ok(None);
        };
        let signature = syntax
            .param_list()
            .context("Unary function lacks its signature")?;
        let binding = if let Some(receiver) = signature.self_param() {
            semantic.to_def(&receiver)
        } else {
            signature
                .params()
                .next()
                .and_then(|parameter| parameter_binding(parameter, semantic))
        };
        Ok(Some(Self {
            operand: Definition::resolve(adt.into(), database, vfs)?,
            usage: binding.map_or(UnaryUse::Other, |binding| {
                UnaryUse::inspect(body, binding, adt, semantic)
            }),
        }))
    }
}

impl UnaryUse {
    fn inspect<'db, DB: HirDatabase>(
        body: &BlockExpr,
        binding: Local<'db>,
        adt: Adt,
        semantic: &Semantics<'db, DB>,
    ) -> Self {
        if let Some(tail) = body
            .tail_expr()
            .filter(|_| body.statements().next().is_none())
        {
            match tail {
                Expr::FieldExpr(field)
                    if field
                        .expr()
                        .is_some_and(|base| binds(&base, Some(binding), semantic)) =>
                {
                    return if semantic
                        .resolve_field(&field)
                        .and_then(|field| field.left())
                        .is_some_and(|resolved| {
                            resolved.parent_def(semantic.db).adt(semantic.db) == adt
                        }) {
                        Self::DirectField
                    } else {
                        Self::IndirectField
                    };
                }
                Expr::MatchExpr(pattern)
                    if pattern
                        .expr()
                        .is_some_and(|value| directly_matches(&value, binding, semantic)) =>
                {
                    return Self::MatchedOperand;
                }
                _ => {}
            }
        }
        let used = body.syntax().descendants().any(|node| {
            PathExpr::cast(node.clone())
                .is_some_and(|path| binds(&Expr::PathExpr(path), Some(binding), semantic))
                || MacroCall::can_cast(node.kind())
        });
        if used {
            Self::Other
        } else {
            Self::Unused
        }
    }
}

fn directly_matches<'db, DB: HirDatabase>(
    expression: &Expr,
    binding: Local<'db>,
    semantic: &Semantics<'db, DB>,
) -> bool {
    match expression {
        Expr::PrefixExpr(prefix) if prefix.op_kind() == Some(UnaryOp::Deref) => {
            prefix.expr().is_some_and(|base| {
                binds(&base, Some(binding), semantic)
                    && semantic
                        .type_of_expr(&base)
                        .is_some_and(|ty| ty.original.is_reference())
            })
        }
        expression => binds(expression, Some(binding), semantic),
    }
}

impl Construction {
    fn inspect<DB: HirDatabase>(
        tail: &Expr,
        semantic: &Semantics<'_, DB>,
        vfs: &Vfs,
    ) -> AnyhowResult<Self> {
        let construction = match tail {
            Expr::RecordExpr(record)
                if record.record_expr_field_list().is_some_and(|fields| {
                    fields.dotdot_token().is_none()
                        && fields.fields().all(|field| {
                            field
                                .expr()
                                .is_some_and(|value| independent_value(&value, semantic))
                        })
                }) =>
            {
                Self::Record
            }
            Expr::PathExpr(path)
                if path
                    .path()
                    .and_then(|path| semantic.resolve_path(&path))
                    .is_some_and(|resolution| {
                        matches!(resolution, PathResolution::Def(ModuleDef::EnumVariant(_)))
                    }) =>
            {
                Self::UnitVariant
            }
            Expr::CallExpr(call) => {
                let expression = call.expr().context("Factory call lacks its callee")?;
                let Some(callee) = semantic.resolve_expr_as_callable(&expression) else {
                    return Ok(Self::Other);
                };
                let arguments = call
                    .arg_list()
                    .context("Factory call lacks its arguments")?;
                if !arguments
                    .args()
                    .all(|value| independent_value(&value, semantic))
                {
                    return Ok(Self::Other);
                }
                match callee.kind() {
                    CallableKind::TupleStruct(_) => Self::TupleStruct,
                    CallableKind::TupleEnumVariant(_) => Self::TupleVariant,
                    CallableKind::Function(function)
                        if arguments.args().next().is_none()
                            && function
                                .module(semantic.db)
                                .krate(semantic.db)
                                .is_builtin(semantic.db)
                            && Definition::resolve(function.into(), semantic.db, vfs)?
                                .definition
                                == "default::Default::default" =>
                    {
                        Self::Default
                    }
                    _ => Self::Other,
                }
            }
            _ => Self::Other,
        };
        Ok(construction)
    }
}

fn independent_value<DB: HirDatabase>(value: &Expr, semantic: &Semantics<'_, DB>) -> bool {
    match value {
        Expr::Literal(_) => true,
        Expr::PathExpr(path) => path
            .path()
            .and_then(|path| semantic.resolve_path(&path))
            .is_some_and(|item| {
                matches!(
                    item,
                    PathResolution::Def(ModuleDef::Const(_) | ModuleDef::EnumVariant(_))
                )
            }),
        _ => false,
    }
}

impl Body {
    fn inspect<DB: HirDatabase>(
        body: BlockExpr,
        function: &Fn,
        semantic: &Semantics<'_, DB>,
        vfs: &Vfs,
    ) -> AnyhowResult<Self> {
        let statements = body.statements().count();
        let Some(tail) = body.tail_expr().filter(|_| statements == 0) else {
            return Ok(Self::Other { statements });
        };
        let awaited = AwaitExpr::cast(tail.syntax().clone());
        let leaf = match &awaited {
            Some(awaited) => awaited.expr().context("Await expression lacks its input")?,
            None => tail.clone(),
        };
        let (callee, arguments, receiver, direct_parameters) = match leaf {
            Expr::CallExpr(call) => {
                let expression = call.expr().context("Tail call lacks a callee expression")?;
                let callable = semantic
                    .resolve_expr_as_callable(&expression)
                    .context("Tail call is unresolved")?;
                let direct_parameters = callable
                    .as_function()
                    .filter(|callee| plain_rust_callee(*callee, semantic.db))
                    .map(|_| callable.params());
                (
                    CallTarget::resolve(callable.kind(), semantic.db, vfs)?,
                    call.arg_list(),
                    None,
                    direct_parameters,
                )
            }
            Expr::MethodCallExpr(call) => {
                let method = semantic
                    .resolve_method_call(&call)
                    .context("Tail method call is unresolved")?;
                let receiver = call
                    .receiver()
                    .context("Tail method call lacks a receiver")?;
                (
                    CallTarget::Function {
                        definition: Definition::resolve(method.into(), semantic.db, vfs)?,
                    },
                    call.arg_list(),
                    Some(receiver),
                    None,
                )
            }
            _ => return Ok(Self::Other { statements }),
        };
        let arguments: Vec<_> = arguments
            .context("Tail call lacks arguments")?
            .args()
            .collect();
        let parameters = function.param_list().context("Function lacks parameters")?;
        let mut bindings = parameters
            .params()
            .map(|parameter| parameter_binding(parameter, semantic));
        let self_parameter = parameters.self_param();
        let receiver = receiver
            .map(|expression| {
                let (expected, role) = match &self_parameter {
                    Some(parameter) => (semantic.to_def(parameter), "self_parameter"),
                    None => (bindings.next().flatten(), "first_parameter"),
                };
                Ok::<_, AnyhowError>(MethodReceiver {
                    binding: if binds(&expression, expected, semantic) {
                        role
                    } else {
                        "other"
                    },
                    adjusted: is_adjusted(&expression, semantic)?,
                })
            })
            .transpose()?;
        let bindings: Vec<_> = bindings.collect();
        let receiver_matches = receiver
            .as_ref()
            .map_or(self_parameter.is_none(), |value| value.binding != "other");
        let positional_parameters = receiver_matches
            && arguments.len() == bindings.len()
            && arguments
                .iter()
                .zip(bindings)
                .all(|(expression, expected)| binds(expression, expected, semantic));
        let mut arguments_with_adjustments = 0;
        let mut same_shared_reference_reborrows = 0;
        for (index, argument) in arguments.iter().enumerate() {
            if let Some(adjustments) = adjustments(argument, semantic)? {
                arguments_with_adjustments += usize::from(!adjustments.is_empty());
                let parameter = direct_parameters
                    .as_ref()
                    .filter(|parameters| parameters.len() == arguments.len())
                    .and_then(|parameters| parameters.get(index));
                if positional_parameters
                    && parameter
                        .is_some_and(|parameter| same_shared_reborrow(&adjustments, parameter.ty()))
                {
                    same_shared_reference_reborrows += 1;
                }
            }
        }
        Ok(Self::SingleTailCall {
            callee,
            awaited: awaited.is_some(),
            positional_parameters,
            arguments_with_adjustments,
            same_shared_reference_reborrows,
            return_adjusted: is_adjusted(&tail, semantic)?,
            receiver,
        })
    }
}

pub(super) fn parameter_binding<'db, DB: HirDatabase>(
    parameter: Param,
    semantic: &Semantics<'db, DB>,
) -> Option<Local<'db>> {
    let Pat::IdentPat(pattern) = parameter.pat()? else {
        return None;
    };
    semantic.to_def(&pattern)
}

pub(super) fn binds<'db, DB: HirDatabase>(
    expression: &Expr,
    expected: Option<Local<'db>>,
    semantic: &Semantics<'db, DB>,
) -> bool {
    let (Expr::PathExpr(path), Some(expected)) = (expression, expected) else {
        return false;
    };
    path.path().and_then(|path| semantic.resolve_path(&path))
        == Some(PathResolution::Local(expected))
}

fn is_adjusted<DB: HirDatabase>(
    expression: &Expr,
    semantic: &Semantics<'_, DB>,
) -> AnyhowResult<bool> {
    Ok(adjustments(expression, semantic)?.is_some_and(|adjustments| !adjustments.is_empty()))
}

/// Preserve the original unresolved-expression error and the whole adjustment list.
fn adjustments<'db, DB: HirDatabase>(
    expression: &Expr,
    semantic: &Semantics<'db, DB>,
) -> AnyhowResult<Option<Vec<Adjustment<'db>>>> {
    semantic
        .type_of_expr(expression)
        .context("Tail call input type is unresolved")?;
    Ok(semantic.expr_adjustments(expression))
}

/// A callable whose argument borrow needs no receiver dispatch, foreign ABI or async contract.
fn plain_rust_callee(callee: Function, database: &dyn HirDatabase) -> bool {
    callee.as_assoc_item(database).is_none()
        && !callee.is_unsafe(database)
        && !callee.is_async(database)
        && callee.extern_block(database).is_none()
        && callee
            .source(database)
            .is_some_and(|source| source.value.abi().is_none())
}

/// Accept only a builtin dereference and one immutable reborrow of the same resolved referent.
///
/// The outer region may be reborrowed for the call. Compare actual HIR types for
/// the referent at every step and at the instantiated destination parameter.
fn same_shared_reborrow<'db>(adjustments: &[Adjustment<'db>], parameter: &Type<'db>) -> bool {
    let [dereference, borrow] = adjustments else {
        return false;
    };
    if dereference.kind != Adjust::Deref(None)
        || borrow.kind != Adjust::Borrow(AutoBorrow::Ref(Mutability::Shared))
    {
        return false;
    }
    let (
        Some((original, Mutability::Shared)),
        Some((adjusted, Mutability::Shared)),
        Some((expected, Mutability::Shared)),
    ) = (
        dereference.source.as_reference(),
        borrow.target.as_reference(),
        parameter.as_reference(),
    )
    else {
        return false;
    };
    !original.contains_unknown()
        && original == dereference.target
        && original == borrow.source
        && original == adjusted
        && original == expected
}
