//! Inspect the selected C declarations with the compiler, including members in padding.
use super::contract::{compare_type, Contract};
use crate::{
    package::native::Target,
    verify::{
        evidence::read_json,
        execution::{CommandSpec, RunContext},
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    fs,
    path::Path,
    time::Duration,
};

// These are projections of Clang's open AST format. The named ABI members and
// their types are closed by the approved header, independently of the AST.
#[derive(Deserialize)]
struct Type {
    #[serde(rename = "qualType")]
    spelling: String,
}

#[derive(Deserialize)]
struct Reference {
    id: String,
}

#[derive(Deserialize)]
struct Node {
    kind: String,
    id: Option<String>,
    name: Option<String>,
    #[serde(rename = "type")]
    ty: Option<Type>,
    #[serde(rename = "ownedTagDecl")]
    tag: Option<Reference>,
    #[serde(rename = "isBitfield")]
    bitfield: Option<bool>,
    #[serde(default)]
    inner: Vec<Node>,
}

impl Node {
    fn record(&self) -> Option<&str> {
        self.tag
            .as_ref()
            .map(|tag| tag.id.as_str())
            .or_else(|| self.inner.iter().find_map(Self::record))
    }
    fn spelling(&self) -> AnyhowResult<&str> {
        self.ty
            .as_ref()
            .map(|ty| ty.spelling.as_str())
            .context("Missing compiler type")
    }
}

fn declarations(ast: &Node, approved: &Contract) -> AnyhowResult<()> {
    let mut definitions = BTreeMap::new();
    let mut aliases = BTreeMap::new();
    let mut entry = None;
    for node in &ast.inner {
        match (node.kind.as_str(), node.name.as_deref()) {
            ("RecordDecl", _) if node.inner.iter().any(|s| s.kind == "FieldDecl") => {
                let id = node.id.as_deref().context("Missing C record identity")?;
                ensure!(
                    definitions.insert(id, node).is_none(),
                    "Repeated C compiler identity"
                );
            }
            ("TypedefDecl", Some(name)) if name.starts_with("Ng") => {
                ensure!(
                    aliases.insert(name, node).is_none(),
                    "Repeated C typedef {name}"
                );
            }
            ("FunctionDecl", Some(name)) if name.starts_with("ng_gateway_") => {
                ensure!(
                    name == approved.entry.name && entry.replace(node).is_none(),
                    "Unexpected C entry {name}"
                );
            }
            _ => {}
        }
    }
    compare_type(
        &approved.entry.name,
        entry.context("Missing native entry")?.spelling()?,
        &approved.entry.prototype,
    )?;
    for (alias, kind) in approved
        .aliases
        .iter()
        .chain([(&approved.entry.alias, &approved.entry.pointer)])
    {
        let observed = aliases
            .remove(alias.as_str())
            .with_context(|| format!("Missing C alias {alias}"))?;
        compare_type(alias, observed.spelling()?, kind)?;
    }
    for structure in &approved.structures {
        let name = &structure.name;
        let decl = aliases
            .remove(name.as_str())
            .and_then(Node::record)
            .and_then(|id| definitions.get(id))
            .with_context(|| format!("No C record for {name}"))?;
        let mut members = decl.inner.iter().filter(|n| n.kind == "FieldDecl");
        for expected in &structure.fields {
            let field = members
                .next()
                .with_context(|| format!("Missing C member {name}.{}", expected.name))?;
            let current = field.name.as_deref().context("Unnamed C field")?;
            ensure!(
                current == expected.name && field.bitfield != Some(true),
                "{name} at offset {}: expected {}, found {current}",
                expected.offset,
                expected.name
            );
            compare_type(
                &format!("{name}.{current}"),
                field.spelling()?,
                &expected.kind,
            )?;
        }
        if let Some(member) = members.next() {
            anyhow::bail!("Unapproved C member {name}.{:?}", member.name);
        }
    }
    ensure!(
        aliases.is_empty(),
        "Unexpected C ABI names: {:?}",
        aliases.keys()
    );
    Ok(())
}

pub(super) fn verify(
    source: &str,
    approved: &Contract,
    target: Target,
    work: &Path,
    run: &RunContext,
) -> AnyhowResult<()> {
    let mut input = source.to_owned();
    let mut names = BTreeSet::new();
    for line in source.lines() {
        let Some(definition) = line.trim_start().strip_prefix('#') else {
            continue;
        };
        let mut fields = definition.split_ascii_whitespace();
        if fields.next() != Some("define") {
            continue;
        }
        if let Some(name) = fields.next().filter(|name| name.starts_with("NG_STATUS_")) {
            ensure!(
                names.insert(name) && approved.status.contains_key(name),
                "Unexpected or repeated C status {name}"
            );
        }
    }
    writeln!(
        input,
        "\n_Static_assert(NG_ABI_MAJOR == {}, \"Wrong C ABI generation\");",
        approved.abi_major
    )?;
    for (name, value) in &approved.status {
        ensure!(names.contains(name.as_str()), "Missing C status {name}");
        writeln!(
            input,
            "_Static_assert({name} == {value}, \"{name}: expected {value}\");"
        )?;
    }
    fs::write(work.join("approved-header.c"), input)?;
    let mut clang = CommandSpec::tool("clang", work, Duration::from_secs(30))?;
    clang.inherit(&["SDKROOT"]);
    clang.command().args([
        "-std=c11",
        "-ffreestanding",
        "-Werror",
        "-target",
        target.triple(),
        "-Xclang",
        "-ast-dump=json",
        "-fsyntax-only",
        "approved-header.c",
    ]);
    let result = clang.run(run, &work.join("declarations"), &[])?;
    result
        .require_success()
        .context("Compile C header against approved status values")?;
    let (stdout, _) = result.original_logs(&work.join("declarations"))?;
    let ast = read_json(&stdout.path)?;
    declarations(&ast, approved)
}
