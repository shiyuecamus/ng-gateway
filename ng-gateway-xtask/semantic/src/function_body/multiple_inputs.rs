//! Attribute direct mutation and construction to the actual bound inputs.

use super::{independent_value, parameter_binding};
use crate::{Definition, Span};
use anyhow::{ensure, Context, Result};
use ra_ap_hir::{db::HirDatabase, Access, Function, Local, Param, PathResolution, Semantics};
use ra_ap_syntax::{
    ast::{self, HasArgList},
    AstNode,
};
use ra_ap_vfs::Vfs;
use serde::Serialize;
use std::collections::HashMap;

#[derive(Serialize)]
pub(super) struct MultipleInputs {
    parameter_count: usize,
    mutations: Vec<Mutation>,
    constructed: Option<Definition>,
}

#[derive(Serialize)]
struct Mutation {
    index: usize,
    operand: Definition,
    assignments: Vec<Span>,
    exclusive_calls: Vec<Span>,
    exclusive_arguments: Vec<Span>,
}

type ArgumentSite<'db> = (usize, Local<'db>, Span);

impl MultipleInputs {
    pub(super) fn inspect<DB: HirDatabase>(
        function: Function,
        syntax: &ast::Fn,
        body: &ast::BlockExpr,
        semantic: &Semantics<'_, DB>,
        vfs: &Vfs,
    ) -> Result<Self> {
        let database = semantic.db;
        let signature = syntax
            .param_list()
            .context("Function lacks its parameter list")?;
        let parameters = function.assoc_fn_params(database);
        let bindings: Vec<_> = signature
            .self_param()
            .map(|receiver| semantic.to_def(&receiver))
            .into_iter()
            .chain(
                signature
                    .params()
                    .map(|parameter| parameter_binding(parameter, semantic)),
            )
            .collect();
        ensure!(
            parameters.len() == bindings.len(),
            "Compiled parameter list differs from the authored function"
        );
        let mut mutable = HashMap::new();
        for (index, (parameter, binding)) in parameters.iter().zip(&bindings).enumerate() {
            let Some(binding) = binding.filter(|_| parameter.ty().is_mutable_reference()) else {
                continue;
            };
            let Some(adt) = parameter.ty().strip_references().as_adt() else {
                continue;
            };
            mutable.insert(
                binding,
                Mutation {
                    index,
                    operand: Definition::resolve(adt.into(), database, vfs)?,
                    assignments: Vec::new(),
                    exclusive_calls: Vec::new(),
                    exclusive_arguments: Vec::new(),
                },
            );
        }
        Self::collect_mutations(body, &mut mutable, semantic);
        let mut mutations: Vec<_> = mutable
            .into_values()
            .filter(|item| {
                !item.assignments.is_empty()
                    || !item.exclusive_calls.is_empty()
                    || !item.exclusive_arguments.is_empty()
            })
            .collect();
        mutations.sort_unstable_by_key(|item| item.index);
        Ok(Self {
            parameter_count: parameters.len(),
            mutations,
            constructed: Self::construction(function, body, &bindings, semantic, vfs)?,
        })
    }

    fn collect_mutations<'db, DB: HirDatabase>(
        body: &ast::BlockExpr,
        mutable: &mut HashMap<Local<'db>, Mutation>,
        semantic: &Semantics<'db, DB>,
    ) {
        if mutable.is_empty() {
            return;
        }
        for node in body.syntax().descendants() {
            let span = node.text_range().into();
            if let Some(assignment) = ast::BinExpr::cast(node.clone()).filter(|expression| {
                matches!(expression.op_kind(), Some(ast::BinaryOp::Assignment { .. }))
            }) {
                if let Some(mutation) = assignment
                    .lhs()
                    .and_then(|target| binding_root(target, semantic))
                    .and_then(|binding| mutable.get_mut(&binding))
                {
                    mutation.assignments.push(span);
                }
            } else if let Some(call) = ast::MethodCallExpr::cast(node.clone()) {
                let receiver = call
                    .receiver()
                    .and_then(|target| binding_root(target, semantic))
                    .filter(|binding| mutable.contains_key(binding));
                let arguments = argument_sites(call.arg_list(), mutable, semantic);
                if receiver.is_none() && arguments.is_empty() {
                    continue;
                }
                let Some(method) = semantic.resolve_method_call(&call) else {
                    continue;
                };
                if let Some(mutation) = receiver
                    .and_then(|binding| mutable.get_mut(&binding))
                    .filter(|_| {
                        method.self_param(semantic.db).is_some_and(|receiver| {
                            receiver.access(semantic.db) == Access::Exclusive
                        })
                    })
                {
                    mutation.exclusive_calls.push(span);
                }
                if !arguments.is_empty() {
                    record_exclusive_arguments(
                        &arguments,
                        &method.params_without_self(semantic.db),
                        mutable,
                    );
                }
            } else if let Some(call) = ast::CallExpr::cast(node) {
                let arguments = argument_sites(call.arg_list(), mutable, semantic);
                if arguments.is_empty() {
                    continue;
                }
                if let Some(callee) = call
                    .expr()
                    .and_then(|item| semantic.resolve_expr_as_callable(&item))
                {
                    record_exclusive_arguments(&arguments, &callee.params(), mutable);
                }
            }
        }
    }

    fn construction<'db, DB: HirDatabase>(
        function: Function,
        body: &ast::BlockExpr,
        bindings: &[Option<Local<'db>>],
        semantic: &Semantics<'db, DB>,
        vfs: &Vfs,
    ) -> Result<Option<Definition>> {
        let Some(expression) = body
            .tail_expr()
            .filter(|_| body.statements().next().is_none())
        else {
            return Ok(None);
        };
        let ast::Expr::RecordExpr(record) = &expression else {
            return Ok(None);
        };
        let Some(fields) = record
            .record_expr_field_list()
            .filter(|fields| fields.dotdot_token().is_none())
        else {
            return Ok(None);
        };
        let mut uses_input = false;
        for field in fields.fields() {
            let binding = match field.expr() {
                Some(value) if independent_value(&value, semantic) => continue,
                Some(ast::Expr::PathExpr(path)) => {
                    binding_root(ast::Expr::PathExpr(path), semantic)
                }
                None => semantic
                    .resolve_record_field(&field)
                    .and_then(|(_, binding, _)| binding),
                Some(_) => return Ok(None),
            };
            if !binding.is_some_and(|binding| bindings.contains(&Some(binding))) {
                return Ok(None);
            }
            uses_input = true;
        }
        let returned = function
            .async_ret_type(semantic.db)
            .unwrap_or_else(|| function.ret_type(semantic.db));
        let owner = returned.as_adt().filter(|owner| {
            uses_input
                && semantic
                    .type_of_expr(&expression)
                    .and_then(|ty| ty.original.as_adt())
                    == Some(*owner)
        });
        owner
            .map(|owner| Definition::resolve(owner.into(), semantic.db, vfs))
            .transpose()
    }
}

fn argument_sites<'db, DB: HirDatabase>(
    args: Option<ast::ArgList>,
    mutable: &HashMap<Local<'db>, Mutation>,
    semantic: &Semantics<'db, DB>,
) -> Vec<ArgumentSite<'db>> {
    args.into_iter()
        .flat_map(|args| args.args())
        .enumerate()
        .filter_map(|(index, argument)| {
            let span = argument.syntax().text_range().into();
            let binding = binding_root(argument, semantic)?;
            mutable
                .contains_key(&binding)
                .then_some((index, binding, span))
        })
        .collect()
}

fn record_exclusive_arguments<'db>(
    arguments: &[ArgumentSite<'db>],
    parameters: &[Param<'db>],
    mutable: &mut HashMap<Local<'db>, Mutation>,
) {
    for &(index, binding, span) in arguments {
        if parameters
            .get(index)
            .is_some_and(|parameter| parameter.ty().is_mutable_reference())
        {
            if let Some(mutation) = mutable.get_mut(&binding) {
                mutation.exclusive_arguments.push(span);
            }
        }
    }
}

fn binding_root<'db, DB: HirDatabase>(
    mut expression: ast::Expr,
    semantic: &Semantics<'db, DB>,
) -> Option<Local<'db>> {
    loop {
        expression = match expression {
            ast::Expr::PathExpr(path) => {
                return match semantic.resolve_path(&path.path()?) {
                    Some(PathResolution::Local(binding)) => Some(binding),
                    _ => None,
                };
            }
            ast::Expr::FieldExpr(field) => field.expr()?,
            ast::Expr::ParenExpr(parenthesized) => parenthesized.expr()?,
            ast::Expr::RefExpr(reference) if reference.mut_token().is_some() => reference.expr()?,
            ast::Expr::PrefixExpr(prefix) if prefix.op_kind() == Some(ast::UnaryOp::Deref) => {
                let operand = prefix.expr()?;
                if !semantic.type_of_expr(&operand)?.original.is_reference() {
                    return None;
                }
                operand
            }
            _ => return None,
        };
    }
}
