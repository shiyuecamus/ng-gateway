//! Resolve complete standard conversion implementations and their actual error bounds.

use crate::{
    function_body::{binds, parameter_binding},
    Definition,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use ast::{AssocItem, Expr, Impl};
use ra_ap_hir::{
    db::HirDatabase, CallableKind, HirDisplay, ItemInNs, ModuleDef, Name, Semantics, Trait, Type,
};
use ra_ap_syntax::ast::{self, HasArgList};
use ra_ap_vfs::Vfs;
use serde::Serialize;

#[derive(Serialize)]
pub(super) struct Facts {
    implementation_crate_root: String,
    conversion_trait: Definition,
    source_type: String,
    source_is_error: bool,
    source_owns_boxed_error: bool,
    destination_is_unit: bool,
    display_only: bool,
}

impl Facts {
    pub(super) fn inspect<DB: HirDatabase>(
        syntax: &Impl,
        semantic: &Semantics<'_, DB>,
        vfs: &Vfs,
    ) -> AnyhowResult<Self> {
        let database = semantic.db;
        let implementation = semantic
            .to_impl_def(syntax)
            .context("Rust implementation has no compiled definition")?;
        let conversion = implementation
            .trait_ref(database)
            .context("Expected a compiled conversion trait reference")?;
        let from = conversion.trait_();
        let core = from.module(database).krate(database);
        let conversion_trait = Definition::resolve(from.into(), database, vfs)?;
        ensure!(
            core.is_builtin(database) && conversion_trait.definition == "convert::From",
            "Expected the selected standard-library From trait"
        );
        // Resolve Error in the same core instance as the actual From implementation.
        let core_root = core.root_module(database);
        let mut definitions = core_root
            .resolve_mod_path(database, [Name::new_root("error"), Name::new_root("Error")])
            .context("The compiled standard-library Error trait is unavailable")?;
        let error = definitions
            .find_map(|item| match item {
                ItemInNs::Types(ModuleDef::Trait(trait_)) => Some(trait_),
                _ => None,
            })
            .context("The compiled standard-library Error name is not a trait")?;
        let source = conversion
            .get_type_argument(1)
            .context("From implementation has no source-type argument")?;
        let destination = implementation.self_ty(database);
        ensure!(
            !source.contains_unknown() && !destination.contains_unknown(),
            "Unresolved source or destination of a standard conversion"
        );
        let krate = implementation.module(database).krate(database);
        let source_is_error = source.impls_trait(database, error, &[]);
        let source_owns_boxed_error = owns_boxed_error(&source, error, database, vfs)?;
        let display_only = (source_is_error || source_owns_boxed_error)
            && destination.impls_trait(database, error, &[])
            && keeps_only_display(syntax, &destination, semantic, vfs)?;
        Ok(Self {
            implementation_crate_root: vfs.file_path(krate.root_file(database)).to_string(),
            conversion_trait,
            source_type: source
                .display(database, krate.to_display_target(database))
                .to_string(),
            source_is_error,
            source_owns_boxed_error,
            destination_is_unit: destination.is_unit(),
            display_only,
        })
    }
}

fn owns_boxed_error<'db>(
    source: &Type<'db>,
    error: Trait,
    database: &'db dyn HirDatabase,
    vfs: &Vfs,
) -> AnyhowResult<bool> {
    let Some((nominal, arguments)) = source.as_adt_with_args() else {
        return Ok(false);
    };
    let Some(Some(inner)) = arguments.first() else {
        return Ok(false);
    };
    if inner.as_dyn_trait().is_none()
        || !nominal
            .module(database)
            .krate(database)
            .is_builtin(database)
    {
        return Ok(false);
    }
    let owner = Definition::resolve(nominal.into(), database, vfs)?;
    Ok(owner.definition == "boxed::Box" && inner.impls_trait(database, error, &[]))
}

fn keeps_only_display<'db, DB: HirDatabase>(
    implementation: &Impl,
    destination: &Type<'db>,
    semantic: &Semantics<'db, DB>,
    vfs: &Vfs,
) -> AnyhowResult<bool> {
    let Some(method) = implementation.assoc_item_list().and_then(|list| {
        list.assoc_items().find_map(|item| match item {
            AssocItem::Fn(method) => Some(method),
            _ => None,
        })
    }) else {
        return Ok(false);
    };
    let Some(parameter) = method
        .param_list()
        .and_then(|list| list.params().next())
        .and_then(|parameter| parameter_binding(parameter, semantic))
    else {
        return Ok(false);
    };
    let Some(tail) = method
        .body()
        .filter(|body| body.statements().next().is_none())
        .and_then(|body| body.tail_expr())
    else {
        return Ok(false);
    };
    let Some(nominal) = destination.as_adt() else {
        return Ok(false);
    };
    if semantic
        .type_of_expr(&tail)
        .and_then(|type_info| type_info.original.as_adt())
        != Some(nominal)
    {
        return Ok(false);
    }
    let Some(Expr::MethodCallExpr(call)) = only_payload(&tail, semantic) else {
        return Ok(false);
    };
    if !call
        .receiver()
        .is_some_and(|receiver| binds(&receiver, Some(parameter), semantic))
        || !call
            .arg_list()
            .is_some_and(|args| args.args().next().is_none())
    {
        return Ok(false);
    }
    let Some(display) = semantic.resolve_method_call(&call) else {
        return Ok(false);
    };
    let database = semantic.db;
    Ok(display
        .module(database)
        .krate(database)
        .is_builtin(database)
        && Definition::resolve(display.into(), database, vfs)?.definition
            == "string::ToString::to_string")
}

fn only_payload<DB: HirDatabase>(constructor: &Expr, semantic: &Semantics<'_, DB>) -> Option<Expr> {
    match constructor {
        Expr::CallExpr(call) => {
            let target = semantic.resolve_expr_as_callable(&call.expr()?)?;
            if !matches!(
                target.kind(),
                CallableKind::TupleStruct(_) | CallableKind::TupleEnumVariant(_)
            ) {
                return None;
            }
            let mut arguments = call.arg_list()?.args();
            let value = arguments.next()?;
            arguments.next().is_none().then_some(value)
        }
        Expr::RecordExpr(record) => {
            let fields = record.record_expr_field_list()?;
            if fields.dotdot_token().is_some() {
                return None;
            }
            let mut entries = fields.fields();
            let value = entries.next()?.expr()?;
            entries.next().is_none().then_some(value)
        }
        _ => None,
    }
}
