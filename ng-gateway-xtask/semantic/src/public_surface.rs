//! Inspect the visible declared type surface of a compiled Rust crate.

use crate::{Definition, TypeOwners};
use anyhow::{ensure, Context, Result as AnyhowResult};
use ra_ap_hir::{
    db::HirDatabase, Adt, AssocItem, Field, Function, GenericDef, GenericParam, HasVisibility,
    Impl, Module, ModuleDef, Type, Visibility,
};
use ra_ap_vfs::Vfs;
use serde::Serialize;
use std::collections::HashSet;

#[derive(Serialize)]
pub(super) struct Surface {
    module_prefix: Vec<String>,
    covered_members: [&'static str; 6],
    required_additional_coverage: [&'static str; 3],
    entries: Vec<Entry>,
}

#[derive(Serialize)]
struct Entry {
    #[serde(flatten)]
    item: Definition,
    slot: String,
    shape: TypeOwners,
}

impl Surface {
    /// Resolve signatures and fields through the compiled crate namespace and visibility.
    pub(super) fn inspect(
        root: Module,
        database: &dyn HirDatabase,
        vfs: &Vfs,
        module_prefix: Vec<String>,
    ) -> AnyhowResult<Self> {
        let krate = root.krate(database);
        ensure!(
            root == krate.root_module(database),
            "Public surface inspection requires the Cargo crate entrypoint"
        );
        let edition = krate.edition(database);
        let mut entries = Vec::new();
        let mut visible_types = HashSet::new();
        let mut selected_modules = 0;
        for module in krate.modules(database) {
            let path: Vec<_> = module
                .path_segments(database)
                .map(|name| name.display(database, edition).to_string())
                .collect();
            if !path.starts_with(&module_prefix) || !public_module(module, database) {
                continue;
            }
            selected_modules += 1;
            for item in module.declarations(database) {
                if item.visibility(database) != Visibility::Public {
                    continue;
                }
                match item {
                    ModuleDef::Function(function) => {
                        record_function(function, &mut entries, database, vfs)?
                    }
                    ModuleDef::TypeAlias(alias) => record(
                        item,
                        "alias".into(),
                        alias.ty(database),
                        &mut entries,
                        database,
                        vfs,
                    )?,
                    ModuleDef::Const(value) => record(
                        item,
                        "constant".into(),
                        value.ty(database),
                        &mut entries,
                        database,
                        vfs,
                    )?,
                    ModuleDef::Static(value) => record(
                        item,
                        "static".into(),
                        value.ty(database),
                        &mut entries,
                        database,
                        vfs,
                    )?,
                    ModuleDef::Trait(trait_) => {
                        for child in trait_.items(database) {
                            if let AssocItem::Function(method) = child {
                                record_function(method, &mut entries, database, vfs)?;
                            }
                        }
                    }
                    ModuleDef::Adt(adt) => {
                        visible_types.insert(adt);
                        match adt {
                            Adt::Struct(structure) => {
                                for field in
                                    structure.fields(database).into_iter().filter(|field| {
                                        field.visibility(database) == Visibility::Public
                                    })
                                {
                                    record_field(item, field, &mut entries, database, vfs)?;
                                }
                            }
                            Adt::Union(union) => {
                                for field in union.fields(database).into_iter().filter(|field| {
                                    field.visibility(database) == Visibility::Public
                                }) {
                                    record_field(item, field, &mut entries, database, vfs)?;
                                }
                            }
                            Adt::Enum(enumeration) => {
                                for variant in enumeration.variants(database) {
                                    for field in variant.fields(database) {
                                        record_field(
                                            variant.into(),
                                            field,
                                            &mut entries,
                                            database,
                                            vfs,
                                        )?;
                                    }
                                }
                            }
                        }
                    }
                    ModuleDef::Module(_)
                    | ModuleDef::EnumVariant(_)
                    | ModuleDef::BuiltinType(_)
                    | ModuleDef::Macro(_) => {}
                }
            }
        }
        ensure!(
            selected_modules > 0,
            "No public compiled module matches the selected prefix"
        );
        for implementation in Impl::all_in_crate(database, krate) {
            if implementation.trait_(database).is_some()
                || !implementation
                    .self_ty(database)
                    .as_adt()
                    .is_some_and(|adt| visible_types.contains(&adt))
            {
                continue;
            }
            for item in implementation.items(database) {
                match item {
                    AssocItem::Function(method)
                        if method.visibility(database) == Visibility::Public =>
                    {
                        record_function(method, &mut entries, database, vfs)?;
                    }
                    AssocItem::Const(value) if value.visibility(database) == Visibility::Public => {
                        record(
                            value.into(),
                            "constant".into(),
                            value.ty(database),
                            &mut entries,
                            database,
                            vfs,
                        )?;
                    }
                    _ => {}
                }
            }
        }
        entries.sort_unstable_by(|a, b| (&a.item, &a.slot).cmp(&(&b.item, &b.slot)));
        ensure!(
            entries
                .windows(2)
                .all(|pair| pair[0].item != pair[1].item || pair[0].slot != pair[1].slot),
            "Compiled public members have ambiguous source identities"
        );
        Ok(Self {
            module_prefix,
            covered_members: [
                "fields",
                "ordered_parameters",
                "returns",
                "declared_function_type_bounds",
                "aliases",
                "constants_and_statics",
            ],
            required_additional_coverage: [
                "Inherited, substituted and associated-type bounds, generic type declarations and concrete trait implementations",
                "Effective visibility through namespace forwarding and external consumers",
                "Every legal compiler profile, feature and target context",
            ],
            entries,
        })
    }
}

fn public_module(mut module: Module, database: &dyn HirDatabase) -> bool {
    while let Some(parent) = module.parent(database) {
        if module.visibility(database) != Visibility::Public {
            return false;
        }
        module = parent;
    }
    true
}

fn record_field(
    item: ModuleDef,
    field: Field,
    entries: &mut Vec<Entry>,
    database: &dyn HirDatabase,
    vfs: &Vfs,
) -> AnyhowResult<()> {
    let edition = item
        .module(database)
        .context("Public field lacks a module")?
        .krate(database)
        .edition(database);
    let name = field.name(database).display(database, edition).to_string();
    record(
        item,
        format!("field:{name}"),
        field.ty(database),
        entries,
        database,
        vfs,
    )
}

fn record_function(
    function: Function,
    entries: &mut Vec<Entry>,
    database: &dyn HirDatabase,
    vfs: &Vfs,
) -> AnyhowResult<()> {
    let item = ModuleDef::Function(function);
    for (index, argument) in function.params_without_self(database).iter().enumerate() {
        record(
            item,
            format!("parameter:{index}"),
            argument.ty().clone(),
            entries,
            database,
            vfs,
        )?;
    }
    let returned = function
        .async_ret_type(database)
        .unwrap_or_else(|| function.ret_type(database));
    record(item, "return".into(), returned, entries, database, vfs)?;
    record_function_bounds(function, entries, database, vfs)
}

fn record_function_bounds(
    function: Function,
    entries: &mut Vec<Entry>,
    database: &dyn HirDatabase,
    vfs: &Vfs,
) -> AnyhowResult<()> {
    let item = ModuleDef::Function(function);
    let edition = function.module(database).krate(database).edition(database);
    for parameter in GenericDef::from(function).params(database) {
        let GenericParam::TypeParam(parameter) = parameter else {
            continue;
        };
        // Argument-position impl Trait is already reported by the lowered parameter.
        if parameter.is_implicit(database) {
            continue;
        }
        let mut bounds = parameter
            .trait_bounds(database)
            .into_iter()
            .map(|bound| Definition::resolve(bound.into(), database, vfs))
            .collect::<AnyhowResult<Vec<_>>>()?;
        if bounds.is_empty() {
            continue;
        }
        bounds.sort_unstable();
        bounds.dedup();
        let name = parameter
            .name(database)
            .display(database, edition)
            .to_string();
        entries.push(Entry {
            item: Definition::resolve(item, database, vfs)?,
            slot: format!("type_bound:{name}"),
            shape: TypeOwners {
                nominal_types: Vec::new(),
                principal_and_opaque_traits: bounds,
                projection_traits: Vec::new(),
            },
        });
    }
    Ok(())
}

fn record(
    item: ModuleDef,
    slot: String,
    ty: Type<'_>,
    entries: &mut Vec<Entry>,
    database: &dyn HirDatabase,
    vfs: &Vfs,
) -> AnyhowResult<()> {
    let item = Definition::resolve(item, database, vfs)?;
    let shape = TypeOwners::resolve(&ty, database, vfs)
        .with_context(|| format!("Resolve {} {slot}", item.definition))?;
    entries.push(Entry { item, slot, shape });
    Ok(())
}
