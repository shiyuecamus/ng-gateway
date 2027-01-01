//! Independent LP64 declarations with the original public parent and reviewed v5 changes.
use super::Layout;
use crate::{
    build_artifacts::{is_git_commit, is_sha256},
    package::native::Target,
    verify::evidence::decode,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use semver::Version;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
};

const APPROVED: &[u8] =
    include_bytes!("../../../verification/architecture/native-abi-v5-lp64.json");
const PUBLIC_BASIS: &[u8] =
    include_bytes!("../../../verification/architecture/native-abi-v4-lp64.json");

/// Immutable release provenance is separate from the target-specific layout review.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Revision {
    sdk: String,
    basis_sha256: String,
    basis: Origin,
    delta: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Origin {
    #[serde(rename = "crate")]
    package: String,
    version: String,
    registry: String,
    archive_sha256: String,
    commit: String,
    header_sha256: String,
    rust_sha256: String,
    extraction: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Entry {
    pub(super) name: String,
    calling_convention: String,
    pub(super) alias: String,
    pub(super) pointer: String,
    pub(super) prototype: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Field {
    pub(super) name: String,
    pub(super) offset: usize,
    #[serde(rename = "type")]
    pub(super) kind: String,
}

impl Field {
    /// Take the address of a member so the C11 generic selection preserves
    /// array lengths and qualifiers instead of applying array decay.
    pub(super) fn address_type(&self) -> String {
        if self.kind.contains("(*)") {
            self.kind.replacen("(*)", "(**)", 1)
        } else if let Some((element, extent)) = self.kind.split_once('[') {
            format!("{element} (*)[{extent}")
        } else {
            format!("{} *", self.kind)
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Structure {
    pub(super) name: String,
    pub(super) size: usize,
    pub(super) alignment: usize,
    pub(super) fields: Vec<Field>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Contract {
    format: u8,
    pub(super) abi_major: u16,
    model: String,
    targets: Vec<String>,
    origin: Revision,
    pub(super) entry: Entry,
    pub(super) aliases: BTreeMap<String, String>,
    pub(super) structures: Vec<Structure>,
    pub(super) status: BTreeMap<String, u32>,
}

/// C identifiers include one C++ keyword escape in the public v5 header.
pub(super) fn c_name<'a>(owner: &str, field: &'a str) -> &'a str {
    match (owner, field) {
        ("NgNsdOriginalIdentity", "namespace") => "namespace_",
        _ => field,
    }
}

/// Compare the complete type, retaining the position of a changed callback
/// parameter for diagnostics. C formatting does not contribute to type identity.
pub(super) fn compare_type(member: &str, actual: &str, expected: &str) -> AnyhowResult<()> {
    let compact = |s: &str| s.split_ascii_whitespace().collect::<String>();
    let a = compact(actual);
    let b = compact(expected);
    if a == b {
        return Ok(());
    }
    if let (Some((ar, args)), Some((br, params))) = (a.split_once("(*)("), b.split_once("(*)(")) {
        ensure!(ar == br, "{member} result: expected {br}, found {ar}");
        let args = args.trim_end_matches(')').split(',').collect::<Vec<_>>();
        let params = params.trim_end_matches(')').split(',').collect::<Vec<_>>();
        ensure!(
            args.len() == params.len(),
            "{member}: expected {} parameters, found {}",
            params.len(),
            args.len()
        );
        for (ordinal, (found, required)) in args.iter().zip(params).enumerate() {
            ensure!(
                *found == required,
                "{member} argument {}: expected {required}, found {found}",
                ordinal + 1
            );
        }
    }
    anyhow::bail!("{member}: expected {expected}, found {actual}")
}

impl Contract {
    pub(super) fn approved(target: Target) -> AnyhowResult<Self> {
        let data: Self = decode(APPROVED)?;
        let source = &data.origin.basis;
        let base: Value = decode(PUBLIC_BASIS)?;
        ensure!(
            data.format == 2
                && data.model == "LP64"
                && data.abi_major == 5
                && Version::parse(&data.origin.sdk).is_ok()
                && data.origin.basis_sha256 == hex::encode(Sha256::digest(PUBLIC_BASIS))
                && base["abi_major"] == 4
                && base["origin"]["sdk"] == source.version
                && source.version == "0.6.0"
                && source.archive_sha256
                    == "51e3d28f35453525a804df59283f83392613065520c706d7b4f2f92aebd0124a"
                && source.commit == "7f6fbf07baf7d178a6e5c6b302a084dc9c67d3f5"
                && source.header_sha256
                    == "8716be70f382a9a08ce3fac9c3a5b6a253b644f2635428e0d56e2a310f07019e"
                && source.rust_sha256
                    == "98adb7cb04d110258548a4579605d02a51c0b57cde3f9c2c7b2e7900f5a29eed"
                && !data.origin.delta.is_empty()
                && data
                    .origin
                    .delta
                    .iter()
                    .all(|change| !change.trim().is_empty())
                && data
                    .targets
                    .iter()
                    .filter(|t| t.as_str() == target.triple())
                    .count()
                    == 1
                && data.entry.calling_convention == "C"
                && data.entry.name == format!("ng_gateway_plugin_v{}", data.abi_major)
                && data.entry.alias == format!("NgPluginEntryV{}", data.abi_major)
                && source.package == "ng-gateway-sdk"
                && Version::parse(&source.version).is_ok()
                && source.registry == "https://index.crates.io/ng/-g/ng-gateway-sdk"
                && is_git_commit(&source.commit)
                && !source.extraction.is_empty()
                && [
                    &source.archive_sha256,
                    &source.header_sha256,
                    &source.rust_sha256
                ]
                .into_iter()
                .all(|s| is_sha256(s)),
            "No approved native ABI reference for {}",
            target.triple()
        );
        ensure!(
            !data.structures.is_empty()
                && !data.status.is_empty()
                && data
                    .structures
                    .windows(2)
                    .all(|pair| pair[0].name < pair[1].name),
            "Ambiguous or unordered ABI structure list"
        );
        for record in &data.structures {
            let mut names = BTreeSet::new();
            ensure!(
                record.alignment.is_power_of_two()
                    && record.size.is_multiple_of(record.alignment)
                    && !record.fields.is_empty()
                    && record
                        .fields
                        .iter()
                        .all(|f| f.offset < record.size && names.insert(&f.name))
                    && record.fields.windows(2).all(|p| p[0].offset < p[1].offset),
                "Invalid approved member order for {}",
                record.name
            );
        }
        Ok(data)
    }

    /// The source, target and extraction record belong to the reference
    /// identity. The measured rows below contain only ABI observations.
    pub(super) fn reference_sha256(&self) -> String {
        hex::encode(Sha256::digest(APPROVED))
    }

    pub(super) fn measured_rows(&self) -> AnyhowResult<String> {
        let mut text = String::new();
        for structure in &self.structures {
            write!(
                text,
                "{} {} {}",
                structure.name, structure.size, structure.alignment
            )?;
            for field in &structure.fields {
                write!(text, " {}={}", field.name, field.offset)?;
            }
            text.push('\n');
        }
        for (name, value) in &self.status {
            writeln!(text, "{name} {value}")?;
        }
        Ok(text)
    }

    pub(super) fn check_rust(&self, layout: &Layout) -> AnyhowResult<()> {
        let entry = layout.entry.as_ref().context("Missing Rust ABI entry")?;
        compare_type(&self.entry.alias, &entry.c, &self.entry.pointer)?;
        for (name, kind) in &self.aliases {
            let observed = layout
                .aliases
                .get(name)
                .with_context(|| format!("Missing Rust handle {name}"))?;
            compare_type(name, &observed.0, kind)?;
        }
        ensure!(
            layout.aliases.len() == self.aliases.len(),
            "Unapproved Rust handle"
        );
        for structure in &self.structures {
            let name = &structure.name;
            let fields = layout
                .fields
                .get(name)
                .with_context(|| format!("Missing Rust structure {name}"))?;
            for (id, expected) in structure.fields.iter().enumerate() {
                let field = fields
                    .get(id)
                    .with_context(|| format!("Missing {name}.{}", expected.name))?;
                ensure!(
                    c_name(name, field) == expected.name,
                    "{name} field {id}: expected {} at offset {}, found {field}",
                    expected.name,
                    expected.offset
                );
                let key = (name.clone(), field.clone());
                let actual = layout
                    .callbacks
                    .get(&key)
                    .map(|s| &s.c)
                    .or_else(|| layout.members.get(&key).map(|pair| &pair.0))
                    .with_context(|| format!("No type for {name}.{field}"))?;
                compare_type(&format!("{name}.{field}"), actual, &expected.kind)?;
            }
            ensure!(
                fields.len() == structure.fields.len(),
                "Extra field in {name}"
            );
        }
        ensure!(
            layout.fields.len() == self.structures.len(),
            "Unapproved Rust ABI structure"
        );
        for (name, expected) in &self.status {
            let actual = layout
                .codes
                .get(name)
                .with_context(|| format!("Missing Rust status {name}"))?;
            ensure!(
                actual == expected,
                "{name}: expected {expected}, found {actual}"
            );
        }
        ensure!(
            self.status.len() == layout.codes.len(),
            "Unapproved Rust status"
        );
        Ok(())
    }
}
