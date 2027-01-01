//! Locate queries on syntax nodes instead of storing source fragments or byte offsets.
use anyhow::{ensure, Context, Result as AnyhowResult};
use proc_macro2::Span;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, mem,
    path::{Path, PathBuf},
};
use syn::{
    spanned::Spanned,
    visit::{self, Visit},
    Expr, ExprCall, ExprMethodCall, ImplItemFn, ItemFn, ItemImpl, Macro, Member, Path as RustPath,
    Signature, TraitItemFn, Type, TypeReference,
};
use toml_edit::de;

#[derive(Serialize)]
struct Site {
    kind: &'static str,
    name: String,
    owner: String,
    implementation: Option<String>,
    receiver: Option<String>,
    line: usize,
    start: usize,
    end: usize,
}

#[derive(Default)]
struct Scanner {
    owner: String,
    sites: Vec<Site>,
    prefix: usize,
    implementation: Option<String>,
}

impl Scanner {
    fn record(&mut self, kind: &'static str, name: String, span: Span) {
        let bytes = span.byte_range();
        self.sites.push(Site {
            kind,
            name,
            owner: self.owner.clone(),
            implementation: self.implementation.clone(),
            receiver: None,
            line: span.start().line,
            start: self.prefix + bytes.start,
            end: self.prefix + bytes.end,
        });
    }

    fn function(&mut self, sig: &Signature, span: Span) -> String {
        let old = mem::replace(&mut self.owner, sig.ident.to_string());
        self.record("body", self.owner.clone(), span);
        self.record("signature", self.owner.clone(), sig.span());
        old
    }
}

impl<'ast> Visit<'ast> for Scanner {
    fn visit_item_fn(&mut self, item: &'ast ItemFn) {
        let old = self.function(&item.sig, item.span());
        visit::visit_item_fn(self, item);
        self.owner = old;
    }

    fn visit_impl_item_fn(&mut self, item: &'ast ImplItemFn) {
        let old = self.function(&item.sig, item.span());
        visit::visit_impl_item_fn(self, item);
        self.owner = old;
    }

    fn visit_trait_item_fn(&mut self, item: &'ast TraitItemFn) {
        let old = self.function(&item.sig, item.span());
        visit::visit_trait_item_fn(self, item);
        self.owner = old;
    }

    fn visit_expr_call(&mut self, call: &'ast ExprCall) {
        if let Expr::Path(function) = call.func.as_ref() {
            let name = function
                .path
                .segments
                .iter()
                .map(|s| s.ident.to_string())
                .collect::<Vec<_>>()
                .join("::");
            self.record("call", name, call.span());
            if let Some(site) = self.sites.last_mut() {
                site.receiver = call.args.first().and_then(expression);
            }
        }
        visit::visit_expr_call(self, call);
    }

    fn visit_expr_method_call(&mut self, call: &'ast ExprMethodCall) {
        self.record("method", call.method.to_string(), call.span());
        if let Some(site) = self.sites.last_mut() {
            site.receiver = expression(&call.receiver);
        }
        visit::visit_expr_method_call(self, call);
    }

    fn visit_macro(&mut self, invocation: &'ast Macro) {
        if let Some(name) = invocation.path.segments.last() {
            self.record("macro", name.ident.to_string(), name.ident.span());
            if invocation.path.segments.len() > 1 {
                let path = invocation
                    .path
                    .segments
                    .iter()
                    .map(|segment| segment.ident.to_string())
                    .collect::<Vec<_>>()
                    .join("::");
                self.record("macro", path, invocation.path.span());
            }
        }
        visit::visit_macro(self, invocation);
    }

    fn visit_item_impl(&mut self, item: &'ast ItemImpl) {
        if let Some((path, _)) = &item.trait_ {
            if let Some(segment) = path.segments.last() {
                self.record("impl", segment.ident.to_string(), item.span());
            }
        }
        let name = if let Type::Path(path) = item.self_ty.as_ref() {
            path.path.segments.last().map(|s| s.ident.to_string())
        } else {
            None
        };
        let prior = mem::replace(&mut self.implementation, name);
        visit::visit_item_impl(self, item);
        self.implementation = prior;
    }

    fn visit_type_reference(&mut self, reference: &'ast TypeReference) {
        if let Type::Path(ty) = reference.elem.as_ref() {
            if let Some(seg) = ty.path.segments.last() {
                self.record("type", seg.ident.to_string(), reference.span());
            }
        }
        visit::visit_type_reference(self, reference);
    }

    fn visit_path(&mut self, path: &'ast RustPath) {
        if let Some(name) = path.segments.last() {
            self.record("path", name.ident.to_string(), path.span());
        }
        visit::visit_path(self, path);
    }
}

fn expression(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Path(path) => path.path.segments.last().map(|s| s.ident.to_string()),
        Expr::Field(field) => {
            if let Member::Named(name) = &field.member {
                Some(format!("{}.{name}", expression(&field.base)?))
            } else {
                None
            }
        }
        Expr::Reference(reference) => expression(&reference.expr),
        Expr::Struct(instance) => instance.path.segments.last().map(|s| s.ident.to_string()),
        Expr::Paren(item) => expression(&item.expr),
        _ => None,
    }
}

fn scan(root: &Path, file: &Path) -> AnyhowResult<Vec<Site>> {
    let path = root.join(file);
    ensure!(
        file.is_relative() && path.canonicalize()? == path && path.starts_with(root),
        "Invalid Rust path {}",
        file.display()
    );
    let source = fs::read_to_string(&path)?;
    let syntax = syn::parse_file(&source).with_context(|| format!("Parse {}", path.display()))?;
    let mut scanner = Scanner {
        prefix: usize::from(source.starts_with('\u{feff}')) * 3
            + syntax.shebang.as_ref().map_or(0, String::len),
        ..Scanner::default()
    };
    scanner.visit_file(&syntax);
    scanner.sites.sort_by_key(|s| (s.start, s.end));
    Ok(scanner.sites)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scope {
    sources: Vec<String>,
    targets: Vec<Selection>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    file: PathBuf,
    checks: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Filter {
    symbol: String,
    owner: Option<String>,
    implementation: Option<String>,
    receiver: Option<String>,
    #[serde(default)]
    each: bool,
}

fn site_kind(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "expand_macro" => "macro",
        "resolve_call" => "call",
        "resolve_method" => "method",
        "resolve_type" => "type",
        "resolve_path" => "path",
        "inspect_function_body" | "inspect_serde_flow" => "body",
        "inspect_error_conversion" => "impl",
        _ => return None,
    })
}

impl Selection {
    fn bind(self, sites: &[Site]) -> AnyhowResult<Value> {
        let mut queries = Vec::new();
        let mut selected = BTreeSet::new();
        for mut check in self.checks {
            let kind = check["kind"]
                .as_str()
                .context("Missing semantic rule")?
                .to_owned();
            let props = check.as_object_mut().context("Invalid semantic check")?;
            ensure!(
                !["span", "site", "indices", "count"]
                    .iter()
                    .any(|&k| props.contains_key(k)),
                "Positional selector in {}",
                self.file.display()
            );
            let Some(node) = site_kind(&kind) else {
                ensure!(
                    !props.contains_key("symbol"),
                    "Unknown semantic selector {kind}"
                );
                queries.push(check);
                continue;
            };
            let filter: Filter = serde_json::from_value(Value::Object(
                ["owner", "symbol", "implementation", "receiver", "each"]
                    .into_iter()
                    .filter_map(|key| props.remove(key).map(|value| (key.to_owned(), value)))
                    .collect(),
            ))?;
            let mut candidates = Vec::new();
            let mut found = 0;
            for site in sites
                .iter()
                .filter(|s| s.kind == node && s.name == filter.symbol)
            {
                candidates.push(site.line);
                if filter
                    .owner
                    .as_ref()
                    .is_some_and(|name| *name != site.owner)
                    || filter
                        .implementation
                        .as_ref()
                        .is_some_and(|name| Some(name) != site.implementation.as_ref())
                    || filter
                        .receiver
                        .as_ref()
                        .is_some_and(|name| Some(name) != site.receiver.as_ref())
                {
                    continue;
                }
                found += 1;
                ensure!(
                    selected.insert((kind.clone(), site.start, site.end)),
                    "Overlapping semantic checks {}:{} for {}",
                    self.file.display(),
                    site.line,
                    site.name
                );
                let mut query = check.clone();
                query["span"] = json!({"start":site.start,"end":site.end});
                queries.push(query);
            }
            ensure!(found==1||filter.each&&found>0,"Missing or ambiguous semantic selector {}:{candidates:?} {:?}::{}::{} ({found} matches)",self.file.display(),filter.implementation,filter.owner.as_deref().unwrap_or(""),filter.symbol);
        }
        ensure!(
            !queries.is_empty(),
            "Missing compiler queries for {}",
            self.file.display()
        );
        Ok(json!({"file":self.file,"queries":queries}))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Registry {
    scopes: BTreeMap<String, Scope>,
}

/// Resolve the checked-in selectors directly against the active Rust syntax tree.
pub(crate) fn registered(root: &Path, path: &Path) -> AnyhowResult<Value> {
    ensure!(
        path.canonicalize()? == path
            && path.is_file()
            && path.starts_with(root)
            && path.metadata()?.len() <= 64 * 1024 * 1024,
        "Invalid semantic query registry"
    );
    let registry: Registry = de::from_str(&fs::read_to_string(path)?)?;
    ensure!(
        !registry.scopes.is_empty(),
        "No semantic scopes were registered"
    );
    select(root, registry.scopes)
}

/// Only actual macro path nodes create test obligations. Strings and comments cannot add one.
pub(crate) fn test_macros(root: &Path, file: &Path) -> AnyhowResult<Vec<(usize, usize)>> {
    let source = fs::read_to_string(root.join(file))?;
    if !["thread_local", "task_local", "decode_json_object"]
        .iter()
        .any(|name| source.contains(name))
    {
        return Ok(Vec::new());
    }
    // The scanner indexes both the final identifier and its qualified path.
    // HIR expects one complete path per invocation, including imported task_local!.
    let mut starts = BTreeMap::new();
    for site in scan(root, file)? {
        if site.kind == "macro"
            && matches!(
                site.name.as_str(),
                "thread_local" | "task_local" | "tokio::task_local" | "decode_json_object"
            )
        {
            starts
                .entry(site.end)
                .and_modify(|start: &mut usize| *start = (*start).min(site.start))
                .or_insert(site.start);
        }
    }
    Ok(starts
        .into_iter()
        .map(|(end, start)| (start, end))
        .collect())
}

fn select(root: &Path, inventory: BTreeMap<String, Scope>) -> AnyhowResult<Value> {
    let mut cache = BTreeMap::new();
    let mut scopes = BTreeMap::new();
    for (name, scope) in inventory {
        let mut files = Vec::new();
        for target in scope.targets {
            let sites = if target.checks.iter().any(|q| q.get("symbol").is_some()) {
                if !cache.contains_key(&target.file) {
                    cache.insert(target.file.clone(), scan(root, &target.file)?);
                }
                cache[&target.file].as_slice()
            } else {
                &[]
            };
            files.push(
                target
                    .bind(sites)
                    .with_context(|| format!("Semantic scope {name}"))?,
            );
        }
        scopes.insert(name, json!({"sources":scope.sources,"files":files}));
    }
    Ok(json!({"scopes":scopes}))
}

#[cfg(test)]
mod tests {
    use super::{test_macros, Scanner, Selection};
    use anyhow::Result as AnyhowResult;
    use serde_json::{json, Value};
    use std::{fs, path::Path};
    use syn::visit::Visit;

    #[test]
    fn imported_and_qualified_task_locals_each_have_one_complete_call_path() -> AnyhowResult<()> {
        let directory = tempfile::tempdir()?;
        let source = r#"
            use tokio::task_local;
            // task_local! { static COMMENT: bool; }
            const EXAMPLE: &str = "task_local!()";
            task_local! { static FIRST: bool; }
            tokio::task_local! { static SECOND: usize; }
            task_local! { static THIRD: u8; }
        "#;
        let file = Path::new("lib.rs");
        let root = directory.path().canonicalize()?;
        fs::write(root.join(file), source)?;
        let calls = test_macros(&root, file)?
            .into_iter()
            .map(|(start, end)| &source[start..end])
            .collect::<Vec<_>>();
        assert_eq!(calls, ["task_local", "tokio::task_local", "task_local"]);
        directory.close()?;
        Ok(())
    }

    fn selected(body: &str, fields: Value) -> AnyhowResult<Vec<String>> {
        let tree = syn::parse_file(body)?;
        let mut scanner = Scanner::default();
        scanner.visit_file(&tree);
        let selection = Selection {
            file: "lib.rs".into(),
            checks: vec![fields],
        };
        let response = selection.bind(&scanner.sites)?;
        Ok(response["queries"]
            .as_array()
            .expect("selected queries")
            .iter()
            .map(|q| {
                let span = &q["span"];
                body[span["start"].as_u64().expect("start") as usize
                    ..span["end"].as_u64().expect("end") as usize]
                    .to_owned()
            })
            .collect())
    }

    #[test]
    fn owners_and_receivers_survive_insertions_and_reordering() -> AnyhowResult<()> {
        let other = "impl Other {fn write(&self){self.db.begin();}} // self.db.begin()\n";
        let writer =
            "impl Writer {fn write(&self){self.actor.begin();self.db.begin();self.db.begin();}}";
        let check = json!({"kind":"resolve_method","symbol":"begin","owner":"write","implementation":"Writer","receiver":"self.db","each":true});
        for source in [format!("{other}{writer}"), format!("{writer}{other}")] {
            assert_eq!(
                selected(&source, check.clone())?,
                ["self.db.begin()", "self.db.begin()"]
            );
        }
        assert!(selected(other, check.clone()).is_err());
        assert!(selected(&writer.replace("self.db", "self.fake"), check.clone()).is_err());
        let mut ambiguous = check;
        ambiguous["each"] = json!(false);
        assert!(selected(writer, ambiguous.clone()).is_err());
        ambiguous["indices"] = json!([1]);
        assert!(selected(writer, ambiguous).is_err());
        Ok(())
    }
}
