//! Compare normalized Cargo metadata, staged dependencies and the public lock graph.
use crate::{
    build_artifacts::is_sha256,
    sdk::contract::{Dependency, Package, PACKAGES},
};
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use semver::VersionReq;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use toml_edit::{DocumentMut, Item, TableLike};

const REGISTRY: &str = "registry+https://github.com/rust-lang/crates.io-index";

/// Include the real package name and the declaration key for renamed dependencies.
#[derive(Debug, Clone, Ord, PartialOrd, Eq, PartialEq, Deserialize)]
pub(in crate::sdk) struct Edge {
    pub(in crate::sdk) name: String,
    pub(in crate::sdk) package: Option<String>,
    pub(in crate::sdk) req: String,
    pub(in crate::sdk) kind: String,
    pub(in crate::sdk) features: BTreeSet<String>,
    pub(in crate::sdk) optional: bool,
    pub(in crate::sdk) default_features: bool,
    pub(in crate::sdk) target: Option<String>,
}

impl TryFrom<&Dependency> for Edge {
    type Error = AnyhowError;

    fn try_from(edge: &Dependency) -> AnyhowResult<Self> {
        ensure!(
            edge.path.is_none() || PACKAGES.contains(&edge.name.as_str()),
            "Private dependency cannot be published: {}",
            edge.name
        );
        Ok(Self {
            name: edge.rename.as_ref().unwrap_or(&edge.name).clone(),
            package: edge.rename.as_ref().map(|_| edge.name.clone()),
            req: edge.req.clone(),
            kind: edge.kind.clone().unwrap_or_else(|| "normal".into()),
            features: edge
                .features
                .as_ref()
                .context("Missing Cargo feature set")?
                .iter()
                .cloned()
                .collect(),
            optional: edge.optional.context("Missing Cargo dependency type")?,
            default_features: edge
                .uses_default_features
                .context("Missing Cargo default features")?,
            target: edge.target.clone(),
        })
    }
}

fn required<'a>(table: &'a dyn TableLike, name: &str) -> AnyhowResult<&'a str> {
    table
        .get(name)
        .and_then(Item::as_str)
        .with_context(|| format!("Expected manifest field {name}"))
}

fn boolean(table: &dyn TableLike, name: &str, default: bool) -> AnyhowResult<bool> {
    table
        .get(name)
        .map(|value| value.as_bool().context("Invalid Cargo boolean"))
        .transpose()
        .map(|v| v.unwrap_or(default))
}

/// Cargo drops versionless path-only dev dependencies during packaging.
pub(super) fn normalized(
    text: &str,
    package: &Package,
    version: &str,
) -> AnyhowResult<BTreeSet<Edge>> {
    let document = text.parse::<DocumentMut>()?;
    let info = document
        .get("package")
        .and_then(Item::as_table_like)
        .context("Missing package")?;
    let lib = document
        .get("lib")
        .and_then(Item::as_table_like)
        .context("Missing library")?;
    ensure!(
        required(info, "name")? == package.name
            && required(info, "version")? == version
            && required(info, "edition")? == "2021"
            && required(info, "rust-version")? == env!("CARGO_PKG_RUST_VERSION")
            && boolean(info, "publish", false)?
            && required(lib, "path")? == "src/lib.rs"
            && required(lib, "name")? == package.name.replace('-', "_"),
        "Wrong normalized identity for {}",
        package.name
    );
    let build = info
        .get("build")
        .context("Missing explicit build script selection")?;
    ensure!(
        if package.name == "ng-gateway-sdk" {
            build.as_str() == Some("build.rs")
        } else {
            build.as_bool() == Some(false)
        },
        "Invalid package build script selection"
    );
    ensure!(
        !["patch", "replace", "workspace", "target", "bin", "features"]
            .iter()
            .any(|field| document.contains_key(field)),
        "Unexpected override or target in the normalized public manifest"
    );
    let mut actual = BTreeSet::new();
    for (section, kind) in [
        ("dependencies", "normal"),
        ("dev-dependencies", "dev"),
        ("build-dependencies", "build"),
    ] {
        let Some(table) = document.get(section) else {
            continue;
        };
        for (name, entry) in table
            .as_table_like()
            .context("Invalid dependency section")?
            .iter()
        {
            let row = entry
                .as_table_like()
                .context("Invalid normalized dependency")?;
            ensure!(
                row.iter().all(|(key, _)| matches!(
                    key,
                    "package" | "version" | "features" | "optional" | "default-features"
                )),
                "Unexpected dependency source or option: {name}"
            );
            let features = match row.get("features") {
                Some(list) => list
                    .as_array()
                    .context("Invalid feature list")?
                    .iter()
                    .map(|f| {
                        f.as_str()
                            .map(str::to_owned)
                            .context("Invalid dependency feature")
                    })
                    .collect::<AnyhowResult<BTreeSet<_>>>()?,
                None => BTreeSet::new(),
            };
            let edge = Edge {
                name: name.into(),
                package: row
                    .get("package")
                    .map(|_| required(row, "package").map(str::to_owned))
                    .transpose()?,
                kind: kind.into(),
                target: None,
                req: required(row, "version")?.parse::<VersionReq>()?.to_string(),
                features,
                optional: boolean(row, "optional", false)?,
                default_features: boolean(row, "default-features", true)?,
            };
            ensure!(actual.insert(edge), "Repeated dependency: {name}");
        }
    }
    let expected = package
        .dependencies
        .iter()
        .filter(|dep| !(dep.kind.as_deref() == Some("dev") && dep.path.is_some() && dep.req == "*"))
        .map(Edge::try_from)
        .collect::<AnyhowResult<BTreeSet<_>>>()?;
    ensure!(
        actual == expected,
        "Normalized dependencies differ from Cargo metadata for {}: {:?}",
        package.name,
        actual
            .symmetric_difference(&expected)
            .take(4)
            .collect::<Vec<_>>()
    );
    Ok(actual)
}

/// The packaged crate is the only local source. Other public crates must
/// resolve to the exact archive checksums from this same ordered package build.
pub(super) fn lock(
    text: &str,
    owner: &str,
    version: &str,
    checksums: &BTreeMap<String, String>,
) -> AnyhowResult<()> {
    let document = text.parse::<DocumentMut>()?;
    ensure!(
        document.get("version").and_then(Item::as_integer) == Some(4),
        "Unexpected public lock format"
    );
    let entries = document
        .get("package")
        .and_then(Item::as_array_of_tables)
        .context("Missing public lock packages")?;
    let mut public = BTreeSet::new();
    let mut all = BTreeSet::new();
    for row in entries.iter() {
        let name = required(row, "name")?;
        let resolved = required(row, "version")?;
        ensure!(
            all.insert((name, resolved)),
            "Duplicate package in public lock: {name}"
        );
        if name == owner {
            ensure!(
                !row.contains_key("source") && !row.contains_key("checksum"),
                "Archive root must be local"
            );
        } else {
            ensure!(
                required(row, "source")? == REGISTRY && is_sha256(required(row, "checksum")?),
                "Foreign source or missing checksum in {owner} lock: {name}"
            );
        }
        if PACKAGES.contains(&name) {
            ensure!(
                resolved == version && public.insert(name),
                "Repeated or wrong public package in {owner}: {name}"
            );
            if name != owner {
                ensure!(
                    checksums.get(name).map(String::as_str) == Some(required(row, "checksum")?),
                    "Public lock checksum mismatch in {owner}: {name}"
                );
            }
        }
    }
    let expected = match owner {
        "ng-gateway-sdk" => BTreeSet::from(PACKAGES),
        "ng-gateway-models" => BTreeSet::from([owner, "ng-gateway-error"]),
        _ => BTreeSet::from([owner]),
    };
    ensure!(
        expected == public,
        "Missing or extra SDK crates in {owner} lock"
    );
    Ok(())
}
