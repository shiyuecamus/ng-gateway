//! Retain an upstream re-export only while its binding and resolution inputs agree.
//!
//! A public spelling is not sufficient. A changed private alias, module path, generated
//! definition or owner can redirect it without touching the public declaration.

use super::{hash, source::reference, BEFORE};
use crate::verify::checkout::git;
use anyhow::{ensure, Context, Result as AnyhowResult};
use proc_macro2::{TokenStream, TokenTree};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    str::{self, FromStr},
};
use syn::{spanned::Spanned, Attribute, Item, UseTree, Visibility};

// The previously reviewed Call removal is recorded in this immutable registry.
// This supplies evidence for a specific deletion, never a moving HEAD baseline.
const CALL_REVIEW: &str = "7f6fbf07baf7d178a6e5c6b302a084dc9c67d3f5";
const REGISTRY: &str = "ng-gateway-xtask/verification/architecture/vendor-provenance.json";

// Structural imports are checked below. A lexical import outside the parsed
// module declarations (for example inside macro_rules!) cannot inherit them.
fn forwards(stream: TokenStream) -> usize {
    let mut public = false;
    let mut count = 0;
    for token in stream {
        match token {
            TokenTree::Group(group) => count += forwards(group.stream()),
            TokenTree::Ident(word) => {
                count += usize::from(public && word == "use");
                public = word == "pub";
            }
            _ => public = false,
        }
    }
    count
}

pub(super) fn reject(stream: TokenStream) -> AnyhowResult<()> {
    ensure!(
        forwards(stream) == 0,
        "Public import or macro-generated forwarding"
    );
    Ok(())
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
struct Export {
    scope: String,
    policy: String,
    path: Vec<String>,
    alias: Option<String>,
}

#[derive(Default)]
struct Bindings {
    exports: Vec<Export>,
    namespace: Vec<String>,
    owners: BTreeMap<String, Vec<String>>,
    statements: usize,
}

fn spelling(node: &impl Spanned) -> AnyhowResult<String> {
    let source = node
        .span()
        .source_text()
        .context("Missing binding source")?;
    TokenStream::from_str(&source)
        .map(|tokens| tokens.to_string())
        .map_err(|_| anyhow::anyhow!("Ambiguous binding tokens"))
}

fn attributes(items: &[Attribute]) -> AnyhowResult<String> {
    let mut text = String::new();
    for attr in items.iter().filter(|attr| !attr.path().is_ident("doc")) {
        text.push_str(&spelling(attr)?);
    }
    Ok(text)
}

fn policy(attrs: &[Attribute], visibility: &Visibility) -> AnyhowResult<String> {
    let mut text = attributes(attrs)?;
    if !matches!(visibility, Visibility::Inherited) {
        text.push_str(&spelling(visibility)?);
    }
    Ok(text)
}

impl Bindings {
    fn read(text: &str) -> AnyhowResult<Self> {
        let mut result = Self::default();
        let file = syn::parse_file(text)?;
        result.namespace.push(attributes(&file.attrs)?);
        result.module("crate", &file.items)?;
        let raw =
            TokenStream::from_str(text).map_err(|_| anyhow::anyhow!("Invalid upstream tokens"))?;
        ensure!(
            forwards(raw) == result.statements,
            "Non-module or macro-generated upstream forwarding"
        );
        result.exports.sort();
        result.namespace.sort();
        Ok(result)
    }

    fn import(
        &mut self,
        scope: &str,
        access: &str,
        public: bool,
        path: &mut Vec<String>,
        tree: &UseTree,
    ) -> AnyhowResult<()> {
        match tree {
            UseTree::Group(group) => {
                for entry in &group.items {
                    self.import(scope, access, public, path, entry)?;
                }
            }
            UseTree::Path(branch) => {
                path.push(branch.ident.to_string());
                self.import(scope, access, public, path, &branch.tree)?;
                path.pop();
            }
            UseTree::Glob(_) => {
                ensure!(!public, "Unresolved upstream wildcard export");
                self.namespace.push(format!("{scope}:{access}:{path:?}::*"));
            }
            leaf => {
                let (name, alias) = match leaf {
                    UseTree::Name(name) => (name.ident.to_string(), None),
                    UseTree::Rename(pair) => {
                        (pair.ident.to_string(), Some(pair.rename.to_string()))
                    }
                    _ => anyhow::bail!("Unresolved upstream export"),
                };
                if !public {
                    // Compare individual private names, not the surrounding group.
                    // A new dependency does not redirect its already bound siblings.
                    let leaf = if name == "self" {
                        path.last().context("Unqualified self import")?
                    } else {
                        &name
                    };
                    let binding = alias.as_ref().unwrap_or(leaf);
                    let origin = format!("{scope}:{access}:{path:?}::{name}");
                    if alias.is_some() {
                        self.namespace.push(format!("{origin} as {binding}"));
                    } else {
                        self.owners.entry(binding.clone()).or_default().push(origin);
                    }
                    return Ok(());
                }
                let mut full = path.clone();
                full.push(name);
                self.exports.push(Export {
                    scope: scope.into(),
                    policy: access.into(),
                    path: full,
                    alias,
                });
            }
        }
        Ok(())
    }

    fn module(&mut self, scope: &str, items: &[Item]) -> AnyhowResult<()> {
        for item in items {
            match item {
                Item::Use(import) => {
                    let public = !matches!(import.vis, Visibility::Inherited);
                    self.statements += usize::from(public);
                    let mut path = Vec::new();
                    if import.leading_colon.is_some() {
                        path.push(String::new());
                    }
                    self.import(
                        scope,
                        &policy(&import.attrs, &import.vis)?,
                        public,
                        &mut path,
                        &import.tree,
                    )?;
                }
                Item::Mod(child) => {
                    let qualified = format!("{scope}::{}", child.ident);
                    self.namespace.push(format!(
                        "module {qualified} {} {}",
                        policy(&child.attrs, &child.vis)?,
                        child.content.is_some()
                    ));
                    if let Some((_, items)) = &child.content {
                        self.module(&qualified, items)?;
                    }
                }
                Item::ExternCrate(_) | Item::Macro(_) | Item::ForeignMod(_) => {
                    self.namespace.push(format!("{scope} {}", spelling(item)?));
                }
                Item::Verbatim(_) => anyhow::bail!("Unresolved upstream item"),
                _ => {
                    // An implementation is allowed to change. Retain the identity of
                    // every definition that a public path could still designate.
                    let (name, kind, attrs, vis) = match item {
                        Item::Enum(v) => (&v.ident, "enum", &v.attrs, &v.vis),
                        Item::Struct(v) => (&v.ident, "struct", &v.attrs, &v.vis),
                        Item::Union(v) => (&v.ident, "union", &v.attrs, &v.vis),
                        Item::Trait(v) => (&v.ident, "trait", &v.attrs, &v.vis),
                        Item::Fn(v) => (&v.sig.ident, "fn", &v.attrs, &v.vis),
                        Item::Static(v) => (&v.ident, "static", &v.attrs, &v.vis),
                        Item::Const(v) => (&v.ident, "const", &v.attrs, &v.vis),
                        Item::Type(v) => (&v.ident, "type", &v.attrs, &v.vis),
                        Item::TraitAlias(v) => (&v.ident, "trait alias", &v.attrs, &v.vis),
                        _ => continue,
                    };
                    let shape = if matches!(item, Item::Type(_) | Item::TraitAlias(_)) {
                        spelling(item)?
                    } else {
                        policy(attrs, vis)?
                    };
                    self.owners
                        .entry(name.to_string())
                        .or_default()
                        .push(format!("{scope}:{kind}:{shape}"));
                }
            }
        }
        Ok(())
    }
}

/// Root-level aliases and module routes are closed over the reviewed inputs.
/// A changed declaration with the same short name must keep its original owner.
#[derive(Default)]
pub(super) struct Package {
    targets: BTreeSet<String>,
    moved: BTreeSet<(String, String)>,
}

impl Package {
    fn observe(&mut self, bindings: &Bindings) {
        for edge in &bindings.exports {
            self.targets.extend(edge.path.iter().cloned());
        }
    }

    pub(super) fn compare(
        &mut self,
        file: &str,
        prior: &str,
        next: &str,
        approved: bool,
    ) -> AnyhowResult<usize> {
        let mut old = Bindings::read(prior)?;
        let source = Bindings::read(next)?;
        if approved && old.exports != source.exports {
            // The recorded OPC UA change retired only the former Call builder at both
            // forwarding sites. The new PreparedCall is an owned type, not a relay.
            let retired = match file {
                "third-party/async-opcua-client/src/lib.rs" => {
                    Some(("crate::services", ["super", "session", "Call"]))
                }
                "third-party/async-opcua-client/src/session/mod.rs" => {
                    Some(("crate", ["services", "method", "Call"]))
                }
                _ => None,
            };
            if let Some((scope, path)) = retired {
                let count = old.exports.len();
                old.exports.retain(|edge| {
                    !(edge.scope == scope
                        && edge.path == path
                        && edge.policy == "pub"
                        && edge.alias.is_none())
                });
                ensure!(
                    old.exports.len() + 1 == count,
                    "Unmatched Call retirement in {file}"
                );
            }
        }
        ensure!(
            old.exports == source.exports && old.statements == source.statements,
            "Changed upstream forwarding in {file}"
        );
        self.observe(&source);
        if !approved {
            ensure!(
                old.namespace == source.namespace,
                "Changed upstream resolution in {file}"
            );
            for name in old.owners.keys().chain(source.owners.keys()) {
                if old.owners.get(name) != source.owners.get(name) {
                    self.moved.insert((file.to_owned(), name.clone()));
                }
            }
        }
        Ok(source.exports.len())
    }

    pub(super) fn finish(&self) -> AnyhowResult<()> {
        for (file, name) in &self.moved {
            ensure!(
                !self.targets.contains(name),
                "Changed owner of re-exported {name} in {file}"
            );
        }
        Ok(())
    }
}

/// Only immutable per-path decisions from the existing OPC UA review can
/// establish the two documented removals and the accompanying owner changes.
fn reviewed_sources(root: &Path) -> AnyhowResult<BTreeMap<String, String>> {
    let doc: Value = serde_json::from_str(&git(
        root,
        &["cat-file", "blob", &format!("{CALL_REVIEW}:{REGISTRY}")],
    )?)?;
    let package = doc["packages"]
        .as_array()
        .context("Missing original registry")?
        .iter()
        .find(|p| p["root"] == "async-opcua-client")
        .context("Missing reviewed client")?;
    let approved = &package["reviewed_update"];
    let mut records = BTreeMap::new();
    for (file, entry) in approved["replacements"]
        .as_object()
        .context("Missing reviewed replacements")?
    {
        records.insert(
            format!("third-party/async-opcua-client/{file}"),
            entry["sha256"]
                .as_str()
                .context("Missing reviewed source")?
                .to_owned(),
        );
    }
    for (file, digest) in approved["additions"]
        .as_object()
        .context("Missing reviewed additions")?
    {
        records.insert(
            format!("third-party/async-opcua-client/{file}"),
            digest
                .as_str()
                .context("Missing addition identity")?
                .to_owned(),
        );
    }
    records.insert(
        "third-party/async-opcua-client/Cargo.toml".into(),
        approved["manifest_sha256"]
            .as_str()
            .context("Missing reviewed manifest")?
            .to_owned(),
    );
    Ok(records)
}

#[derive(Default)]
pub(super) struct Review {
    files: BTreeMap<String, String>,
    pub(super) edges: BTreeMap<String, usize>,
}

impl Review {
    pub(super) fn capture(root: &Path, changed: &BTreeSet<&str>) -> AnyhowResult<Self> {
        let mut review = Self::default();
        if changed.is_empty() {
            return Ok(review);
        }
        let approved = reviewed_sources(root)?;
        let records = git(
            root,
            &[
                "ls-tree",
                "-rz",
                "--full-tree",
                BEFORE,
                "--",
                "third-party/",
            ],
        )?;
        let mut original = BTreeMap::new();
        for row in records.split_terminator('\0') {
            let (info, name) = row
                .split_once('\t')
                .context("Invalid upstream tree entry")?;
            original.insert(name, info);
        }
        let mut packages = BTreeMap::<&str, Package>::new();
        for &name in changed {
            let path = Path::new(name);
            let extension = path.extension().and_then(|s| s.to_str());
            if extension != Some("rs")
                && extension != Some("proto")
                && !name.ends_with("/Cargo.toml")
            {
                continue;
            }
            let package = name.split('/').nth(1).context("Missing upstream root")?;
            let actual = reference(&root.join(name))?;
            let digest = hash(&actual);
            let pinned = approved.get(name) == Some(&digest);
            if extension != Some("rs") || name.ends_with("/build.rs") {
                ensure!(
                    pinned,
                    "Changed upstream generator or manifest requires review: {name}"
                );
                continue;
            }
            let prior = if let Some(info) = original.get(name) {
                let id = info
                    .strip_prefix("100644 blob ")
                    .or_else(|| info.strip_prefix("100755 blob "))
                    .context("Not a managed upstream Rust file")?;
                git(root, &["cat-file", "blob", id])?
            } else {
                ensure!(pinned, "Unregistered upstream Rust source {name}");
                String::new()
            };
            let group = packages.entry(package).or_default();
            let count = group.compare(name, &prior, str::from_utf8(&actual)?, pinned)?;
            if count != 0 {
                review.edges.insert(name.into(), count);
            }
            review.files.insert(name.into(), digest);
        }
        // An unchanged facade may still designate a declaration in a changed file.
        for name in original
            .keys()
            .copied()
            .filter(|name| name.ends_with(".rs") && !changed.contains(name))
        {
            let Some(package) = name.split('/').nth(1).and_then(|p| packages.get_mut(p)) else {
                continue;
            };
            if !name.contains("/src/") {
                continue;
            }
            let data = reference(&root.join(name))?;
            let text = str::from_utf8(&data)?;
            if text.contains("use") && text.contains("pub") {
                package.observe(&Bindings::read(text)?);
            }
        }
        for package in packages.values() {
            package.finish()?;
        }
        Ok(review)
    }

    pub(super) fn admits(&self, name: &str, data: &[u8]) -> bool {
        self.files
            .get(name)
            .is_some_and(|known| *known == hash(data))
    }
}
