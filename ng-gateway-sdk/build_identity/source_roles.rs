//! Assign original Rust source bytes to the selected image and to verification.
//!
//! The graph is built from parsed Rust modules. A source without a proven
//! verification-only owner is retained. Declared build inputs and assets are
//! separately bound in full, even when a module also names the same file.

use proc_macro2::Span;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    mem,
    ops::Range,
    path::{Component, Path, PathBuf},
    str,
};
use syn::{
    ext::IdentExt,
    punctuated::Punctuated,
    spanned::Spanned,
    visit::{self, Visit},
    Attribute, Expr, ItemMod, Lit, LitStr, Macro, Meta, Token,
};

/// Unknown target or feature predicates cannot justify dropping input.
fn enabled(meta: &Meta, measured: bool) -> Option<bool> {
    match meta {
        Meta::Path(name) if name.is_ident("test") => Some(false),
        Meta::Path(name) if name.is_ident("ng_measurement") => Some(measured),
        Meta::List(list) => {
            let terms = list
                .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                .ok()?;
            if list.path.is_ident("not") && terms.len() == 1 {
                return Some(!enabled(terms.first()?, measured)?);
            }
            let all = list.path.is_ident("all");
            if !all && !list.path.is_ident("any") {
                return None;
            }
            let mut value = Some(all);
            for term in terms {
                match enabled(&term, measured) {
                    Some(result) if result != all => return Some(result),
                    None => value = None,
                    _ => {}
                }
            }
            value
        }
        _ => None,
    }
}

/// A target-dependent path can coexist with the default module and a
/// test-only alias. Keep every possible ordinary edge, without guessing a
/// target feature or following the path on disk.
fn attribute_paths(meta: &Meta, measured: bool, paths: &mut Vec<PathBuf>) {
    match meta {
        Meta::NameValue(pair) if pair.path.is_ident("path") => {
            if let Expr::Lit(value) = &pair.value {
                if let Lit::Str(path) = &value.lit {
                    paths.push(PathBuf::from(path.value()));
                }
            }
        }
        Meta::List(list) if list.path.is_ident("cfg_attr") => {
            if let Ok(terms) = list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            {
                let mut terms = terms.iter();
                if terms.next().and_then(|meta| enabled(meta, measured)) != Some(false) {
                    for conditional in terms {
                        attribute_paths(conditional, measured, paths);
                    }
                }
            }
        }
        _ => {}
    }
}

fn excluded(attrs: &[Attribute], measured: bool) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("test")
            || (attr.path().is_ident("cfg")
                && attr
                    .parse_args::<Meta>()
                    .is_ok_and(|meta| enabled(&meta, measured) == Some(false)))
    })
}

#[derive(Default)]
struct Module {
    // Only outermost inactive syntax nodes contribute ranges.
    inactive: Vec<Range<usize>>,
    children: Vec<(PathBuf, bool)>,
    includes: Vec<PathBuf>,
}

struct Syntax<'a> {
    file: &'a Path,
    directory: PathBuf,
    inline: bool,
    measured: bool,
    active: bool,
    module: Module,
}

fn resolve(parent: &Path, name: &Path) -> PathBuf {
    let mut path = parent.to_path_buf();
    for part in name.components() {
        match part {
            Component::Normal(part) => path.push(part),
            Component::CurDir => {}
            Component::ParentDir if path.pop() => {}
            _ => return parent.join(name),
        }
    }
    path
}

impl Syntax<'_> {
    fn enter(&mut self, attrs: &[Attribute], owner: &impl Spanned) -> bool {
        let active = self.active;
        if active && excluded(attrs, self.measured) {
            let span: Span = owner.span();
            self.module.inactive.push(span.byte_range());
            self.active = false;
        }
        active
    }
}

// Attribute ownership comes from each typed syntax node, never from text
// matching. Unknown forms stay in the image fingerprint.
macro_rules! owners {
    ($($visit:ident: $node:ident),+ $(,)?) => {$(
        fn $visit(&mut self, node: &'ast syn::$node) {
            let parent = self.enter(&node.attrs, node);
            visit::$visit(self, node);
            self.active = parent;
        }
    )+};
}

impl<'ast> Visit<'ast> for Syntax<'_> {
    owners! {
        visit_item_fn: ItemFn, visit_item_impl: ItemImpl, visit_item_use: ItemUse,
        visit_item_struct: ItemStruct, visit_item_static: ItemStatic, visit_item_const: ItemConst,
        visit_item_enum: ItemEnum, visit_item_macro: ItemMacro, visit_item_type: ItemType,
        visit_item_trait: ItemTrait, visit_item_union: ItemUnion, visit_item_foreign_mod: ItemForeignMod,
        visit_item_extern_crate: ItemExternCrate, visit_impl_item_fn: ImplItemFn,
        visit_impl_item_const: ImplItemConst, visit_impl_item_type: ImplItemType,
        visit_trait_item_fn: TraitItemFn, visit_field: Field, visit_field_value: FieldValue,
        visit_variant: Variant, visit_arm: Arm, visit_local: Local, visit_stmt_macro: StmtMacro,
        visit_expr_if: ExprIf, visit_expr_block: ExprBlock, visit_expr_call: ExprCall,
        visit_expr_method_call: ExprMethodCall, visit_expr_assign: ExprAssign, visit_expr_path: ExprPath,
        visit_expr_return: ExprReturn, visit_expr_match: ExprMatch, visit_expr_macro: ExprMacro,
        visit_expr_struct: ExprStruct, visit_pat_type: PatType, visit_receiver: Receiver,
    }

    fn visit_item_mod(&mut self, node: &'ast ItemMod) {
        let parent = self.enter(&node.attrs, node);
        let name = node.ident.unraw().to_string();
        let base = if self.inline {
            &self.directory
        } else {
            self.file.parent().unwrap_or(&self.directory)
        };
        let mut paths = Vec::new();
        for attribute in &node.attrs {
            attribute_paths(&attribute.meta, self.measured, &mut paths);
        }
        let explicit = node.attrs.iter().any(|attr| attr.path().is_ident("path"));
        let mut candidates = paths
            .iter()
            .map(|path| resolve(base, path))
            .collect::<Vec<_>>();
        if let Some((_, items)) = &node.content {
            if !explicit {
                candidates.push(self.directory.join(name));
            }
            let previous = self.directory.clone();
            let inline = mem::replace(&mut self.inline, true);
            for (index, directory) in candidates.into_iter().enumerate() {
                self.directory = directory;
                // The same original inline item has a single syntax range.
                let start = self.module.inactive.len();
                for item in items {
                    self.visit_item(item);
                }
                if index != 0 {
                    self.module.inactive.truncate(start);
                }
            }
            self.inline = inline;
            self.directory = previous;
        } else {
            self.module
                .children
                .extend(candidates.into_iter().map(|path| (path, self.active)));
            if !explicit {
                let stem = self.directory.join(name);
                self.module
                    .children
                    .push((stem.with_extension("rs"), self.active));
                self.module
                    .children
                    .push((stem.join("mod.rs"), self.active));
            }
        }
        self.active = parent;
    }

    fn visit_macro(&mut self, node: &'ast Macro) {
        if self.active
            && (node.path.is_ident("include_bytes")
                || node.path.is_ident("include_str")
                || node.path.is_ident("include"))
        {
            if let (Some(base), Ok(name)) = (self.file.parent(), node.parse_body::<LitStr>()) {
                self.module
                    .includes
                    .push(resolve(base, Path::new(&name.value())));
            }
        }
        visit::visit_macro(self, node);
    }
}

fn inspect(file: &Path, bytes: &[u8], measured: bool) -> Result<Module, String> {
    let parent = file.parent().ok_or("source without parent")?;
    let stem = file.file_stem().ok_or("source without stem")?;
    let directory = if matches!(stem.to_str(), Some("lib" | "main" | "mod")) {
        parent.to_path_buf()
    } else {
        parent.join(stem)
    };
    let text = str::from_utf8(bytes).map_err(|e| e.to_string())?;
    if text.starts_with('\u{feff}') || text.starts_with("#!") && !text.starts_with("#![") {
        return Err(format!(
            "Source has an unsupported span origin: {}",
            file.display()
        ));
    }
    let parsed = syn::parse_file(text).map_err(|e| format!("{}: {e}", file.display()))?;
    let mut syntax = Syntax {
        file,
        directory,
        measured,
        active: !excluded(&parsed.attrs, measured),
        inline: false,
        module: Module::default(),
    };
    if !syntax.active {
        syntax.module.inactive.push(0..bytes.len());
    }
    syntax.visit_file(&parsed);
    Ok(syntax.module)
}

type Hash = [u8; 32];

/// Hash disjoint runs of the original byte stream, retaining length and order.
fn parts(bytes: &[u8], spans: &[Range<usize>]) -> Result<(Option<Hash>, Option<Hash>), String> {
    let mut image = Sha256::new();
    let mut method = Sha256::new();
    let mut cursor = 0;
    let mut retained = false;
    for span in spans {
        let body = bytes
            .get(cursor..span.start)
            .ok_or("overlapping Rust owners")?;
        let check = bytes
            .get(span.clone())
            .filter(|v| !v.is_empty())
            .ok_or("invalid Rust owner")?;
        if !body.is_empty() {
            retained = true;
            image.update((body.len() as u64).to_be_bytes());
            image.update(body);
        }
        method.update((check.len() as u64).to_be_bytes());
        method.update(check);
        cursor = span.end;
    }
    if cursor < bytes.len() || spans.is_empty() {
        retained = true;
        image.update(((bytes.len() - cursor) as u64).to_be_bytes());
        image.update(&bytes[cursor..]);
    }
    Ok((
        retained.then(|| image.finalize().into()),
        (!spans.is_empty()).then(|| method.finalize().into()),
    ))
}

/// Partition a validated set without following source-directed paths on disk.
/// A reachable ordinary edge wins over any inactive module alias.
pub(crate) fn partition(
    files: &BTreeMap<PathBuf, &[u8]>,
    measured: bool,
    mut emit: impl FnMut(&Path, Option<Hash>, Option<Hash>),
) -> Result<(), String> {
    let mut modules = BTreeMap::new();
    let mut children = BTreeSet::new();
    for (file, bytes) in files {
        let module = inspect(file, bytes, measured)?;
        children.extend(module.children.iter().map(|(child, _)| child.clone()));
        modules.insert(file, module);
    }
    // An owner can be shared. Follow verification edges independently so
    // unrooted cycles are never silently treated as verification-only.
    let mut verification_files = BTreeSet::new();
    let mut pending = modules
        .values()
        .flat_map(|node| node.children.iter())
        .filter(|(_, active)| !*active)
        .map(|(path, _)| path.clone())
        .collect::<VecDeque<_>>();
    while let Some(file) = pending.pop_front() {
        let Some(node) = modules.get(&file) else {
            continue;
        };
        if verification_files.insert(file) {
            pending.extend(node.children.iter().map(|(path, _)| path.clone()));
            pending.extend(node.includes.iter().cloned());
        }
    }
    let mut retained = BTreeSet::new();
    let mut literal = BTreeSet::new();
    let mut queue = files
        .keys()
        .filter(|file| {
            !children.contains(*file)
                || matches!(
                    file.file_name().and_then(|s| s.to_str()),
                    Some("lib.rs" | "main.rs")
                )
        })
        .cloned()
        .collect::<VecDeque<_>>();
    while let Some(file) = queue.pop_front() {
        let Some(module) = modules.get(&file) else {
            continue;
        };
        if !retained.insert(file) {
            continue;
        }
        queue.extend(
            module
                .children
                .iter()
                .filter(|(_, active)| *active)
                .map(|(path, _)| path.clone()),
        );
        literal.extend(module.includes.iter().cloned());
        queue.extend(module.includes.iter().cloned());
    }
    for (file, module) in modules {
        let bytes = files[file];
        let verified = verification_files.contains(file);
        let (product, verification) = if verified && !retained.contains(file) {
            (None, None)
        } else if literal.contains(file) {
            (Some(Sha256::digest(bytes).into()), None)
        } else {
            parts(bytes, &module.inactive).map_err(|e| format!("{}: {e}", file.display()))?
        };
        let verification = if verified {
            Some(Sha256::digest(bytes).into())
        } else {
            verification
        };
        emit(file, product, verification);
    }
    Ok(())
}
