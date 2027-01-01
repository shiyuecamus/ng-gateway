//! Module file edges and entrypoint coverage from the default Cargo and HIR run.

use super::{
    super::{
        semantic_layout::OBSERVER,
        semantic_receipt::{Assembly, Receipt},
        workspace::Workspace,
    },
    Finding,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Result as StdResult, Write},
    path::{Component, Path, PathBuf},
    result::Result as GenericResult,
};

const SCOPE_FILE: &str = "module-layout.json";
const TEST_SCOPE_FILE: &str = "module-layout-tests.json";

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Query {
    CrateModuleLayouts { crates: Vec<CrateLayout> },
}

#[derive(Deserialize)]
struct CrateLayout {
    crate_root: PathBuf,
    crate_name: Option<String>,
    edition: String,
    cfg_flags: Vec<String>,
    cfg_values: BTreeMap<String, Vec<String>>,
    modules: Vec<Module>,
}

#[derive(Deserialize)]
struct Module {
    segments: Vec<String>,
    crate_root: bool,
    inline: bool,
    physical_file: Option<PathBuf>,
    external_children: Vec<FileModule>,
}

#[derive(Deserialize, Serialize)]
struct FileModule {
    segments: Vec<String>,
    physical_file: PathBuf,
}

#[derive(Serialize)]
struct Parent {
    #[serde(flatten)]
    module: FileModule,
    external_children: Vec<FileModule>,
}

#[derive(Serialize)]
struct ContextReport {
    package: String,
    crate_root: PathBuf,
    crate_name: Option<String>,
    edition: String,
    cfg_flags: Vec<String>,
    cfg_values: BTreeMap<String, Vec<String>>,
    parents: Vec<Parent>,
}

#[derive(Serialize)]
pub(super) struct Report {
    scope: &'static str,
    receipt_sha256: String,
    ignored_unbound_edges: usize,
    inline_module_external_edges: usize,
    contexts: Vec<ContextReport>,
    missing_target_roots: Vec<PathBuf>,
}

impl Report {
    pub(super) fn read(
        root: &Path,
        workspace: &Workspace,
        assembly: &mut Assembly,
        test_units: Option<&BTreeMap<PathBuf, Vec<String>>>,
    ) -> AnyhowResult<Option<Self>> {
        let scope_file = test_units.map_or(SCOPE_FILE, |_| TEST_SCOPE_FILE);
        let Some(receipt) = Receipt::<Query>::read_optional(root, scope_file, assembly)? else {
            return Ok(None);
        };
        let mut report = Self {
            scope: test_units.map_or("default_compiled_module_parents", |_| {
                "test_compiled_module_parents"
            }),
            receipt_sha256: receipt.sha256,
            ignored_unbound_edges: 0,
            inline_module_external_edges: 0,
            contexts: Vec::new(),
            missing_target_roots: Vec::new(),
        };
        let mut expected: BTreeSet<_> = match test_units {
            Some(units) => units.keys().map(|path| root.join(path)).collect(),
            None => workspace
                .first_party()
                .flat_map(|member| member.targets.iter().map(|target| target.src_path.clone()))
                .collect(),
        };
        for file in receipt.files {
            let entrypoint = root.join(&file.file);
            ensure!(
                expected.remove(&entrypoint),
                "Compiled module layout contains an undeclared or repeated Cargo root"
            );
            let mut targets = workspace
                .first_party()
                .flat_map(|member| member.targets.iter().map(move |target| (member, target)))
                .filter(|(_, target)| target.src_path == entrypoint);
            let (package, target) = targets
                .next()
                .context("Compiled module layout lacks a first-party Cargo target")?;
            ensure!(
                targets.next().is_none(),
                "Compiled module layout has ambiguous Cargo targets"
            );
            let [Query::CrateModuleLayouts { crates }] = file.results.as_slice() else {
                anyhow::bail!("Compiled module layout requires one graph query per target");
            };
            ensure!(
                !crates.is_empty(),
                "Compiled module layout lacks crate contexts"
            );
            let mut seen = BTreeSet::new();
            for context in crates {
                ensure!(
                    context.crate_root == entrypoint,
                    "Compiled module layout changed its crate root"
                );
                ensure!(
                    seen.insert((
                        &context.crate_name,
                        &context.edition,
                        &context.cfg_flags,
                        &context.cfg_values
                    )),
                    "Repeated compiled module layout crate context"
                );
                ensure!(
                    !context
                        .cfg_flags
                        .iter()
                        .any(|flag| flag == "ng_measurement")
                        && context.modules.iter().all(|module| {
                            module.physical_file.as_ref().is_none_or(|file| {
                                file.strip_prefix(root).ok() != Some(Path::new(OBSERVER))
                            })
                        }),
                    "Ordinary or test layout includes the measurement-only observer"
                );
                let is_test = context.cfg_flags.iter().any(|flag| flag == "test");
                if let Some(units) = test_units {
                    let configured = units
                        .get(&file.file)
                        .context("Unexpected workspace test layout root")?;
                    let actual = context
                        .cfg_values
                        .get("feature")
                        .map_or(&[][..], Vec::as_slice);
                    ensure!(
                        is_test && actual == configured.as_slice(),
                        "Layout test context differs from Cargo for {}",
                        file.file.display()
                    );
                } else {
                    ensure!(
                        !is_test || target.kind.iter().any(|kind| kind == "test"),
                        "Default layout scope contains an unexpected test-mode target"
                    );
                }
                let (parents, ignored) =
                    context.parents(root, |source| assembly.contains_source(source))?;
                report.ignored_unbound_edges += ignored;
                // Inline declarations may contribute to an authored file's layout. The
                // direct compiled projection keeps those edges visible without reclassifying it.
                report.inline_module_external_edges += context
                    .modules
                    .iter()
                    .filter(|module| module.inline)
                    .map(|module| module.external_children.len())
                    .sum::<usize>();
                report.contexts.push(ContextReport {
                    package: package.name.clone(),
                    crate_root: file.file.clone(),
                    crate_name: context.crate_name.clone(),
                    edition: context.edition.clone(),
                    cfg_flags: context.cfg_flags.clone(),
                    cfg_values: context.cfg_values.clone(),
                    parents,
                });
            }
        }
        report.missing_target_roots = expected
            .into_iter()
            .map(|path| path.strip_prefix(root).map(Path::to_path_buf))
            .collect::<GenericResult<_, _>>()?;
        Ok(Some(report))
    }

    pub(super) fn covers_target_roots(&self) -> bool {
        !self.contexts.is_empty()
            && self.missing_target_roots.is_empty()
            && self.ignored_unbound_edges == 0
    }

    pub(super) fn findings(&self) -> impl Iterator<Item = Finding> + '_ {
        self.contexts.iter().flat_map(|context| {
            context.parents.iter().filter_map(|parent| {
                Finding::parent(&parent.module.physical_file, &context.package)
            })
        })
    }

    pub(super) fn write_text(&self, mut output: impl Write) -> StdResult<()> {
        let parents: usize = self
            .contexts
            .iter()
            .map(|context| context.parents.len())
            .sum();
        writeln!(output, "Module layout compiled evidence ({}): {} crate contexts, {parents} confirmed direct parents, {} unbound edges, {} edges in inline modules, {} declared roots without HIR", self.scope, self.contexts.len(), self.ignored_unbound_edges, self.inline_module_external_edges, self.missing_target_roots.len())
    }
}

impl CrateLayout {
    fn parents(
        &self,
        workspace: &Path,
        is_bound: impl Fn(&Path) -> bool,
    ) -> AnyhowResult<(Vec<Parent>, usize)> {
        let mut modules = BTreeMap::new();
        for module in &self.modules {
            ensure!(
                modules.insert(module.segments.as_slice(), module).is_none(),
                "Repeated logical module in compiled layout"
            );
        }
        let root_segments: &[String] = &[];
        let root = modules
            .get(&root_segments)
            .context("Missing compiled crate root module")?;
        ensure!(
            root.crate_root
                && !root.inline
                && root.physical_file.as_ref() == Some(&self.crate_root),
            "Invalid compiled crate root module"
        );
        let relative = |file: &Path| {
            let source = file.strip_prefix(workspace).ok()?;
            (!source.as_os_str().is_empty()
                && source
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)))
                && is_bound(source))
            .then(|| source.to_path_buf())
        };
        let mut parents = Vec::new();
        let mut ignored = 0;
        for module in modules.values() {
            let Some(file) = module.physical_file.as_deref() else {
                continue;
            };
            if module.crate_root
                || module.inline
                || module.segments.is_empty()
                || module.external_children.is_empty()
            {
                continue;
            }
            let mut children = Vec::new();
            let mut seen = BTreeSet::new();
            for edge in &module.external_children {
                let child = modules
                    .get(&edge.segments.as_slice())
                    .context("Compiled child has no module definition in this crate")?;
                ensure!(
                    edge.segments
                        .split_last()
                        .is_some_and(|(_, parent)| parent == module.segments.as_slice())
                        && seen.insert(edge.segments.as_slice())
                        && !child.crate_root
                        && !child.inline
                        && child.physical_file.as_ref() == Some(&edge.physical_file),
                    "Compiled layout edge does not identify a unique direct file-backed child"
                );
                if let Some(file) = relative(&edge.physical_file) {
                    children.push(FileModule {
                        segments: edge.segments.clone(),
                        physical_file: file,
                    });
                } else {
                    ignored += 1;
                }
            }
            let Some(file) = relative(file) else {
                ignored += children.len();
                continue;
            };
            if !children.is_empty() {
                parents.push(Parent {
                    module: FileModule {
                        segments: module.segments.clone(),
                        physical_file: file,
                    },
                    external_children: children,
                });
            }
        }
        Ok((parents, ignored))
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use anyhow::Result as AnyhowResult;
    use serde_json::json;

    fn fixture() -> AnyhowResult<CrateLayout> {
        Ok(serde_json::from_value(json!({
            "crate_root": "/project/src/lib.rs", "crate_name": "fixture", "edition": "2021",
            "cfg_flags": [], "cfg_values": {}, "modules": [
              {"segments": [], "crate_root": true, "inline": false, "physical_file": "/project/src/lib.rs", "external_children": [
                {"segments": ["flat"], "physical_file": "/project/src/flat.rs"}]},
              {"segments": ["flat"], "crate_root": false, "inline": false, "physical_file": "/project/src/flat.rs", "external_children": [
                {"segments": ["flat", "child"], "physical_file": "/project/src/flat/child.rs"}]},
              {"segments": ["flat", "child"], "crate_root": false, "inline": false, "physical_file": "/project/src/flat/child.rs", "external_children": []},
              {"segments": ["inline"], "crate_root": false, "inline": true, "physical_file": null, "external_children": [
                {"segments": ["inline", "directory"], "physical_file": "/project/src/inline/directory/mod.rs"}]},
              {"segments": ["inline", "directory"], "crate_root": false, "inline": false, "physical_file": "/project/src/inline/directory/mod.rs", "external_children": [
                {"segments": ["inline", "directory", "leaf"], "physical_file": "/project/src/inline/directory/leaf.rs"}]},
              {"segments": ["inline", "directory", "leaf"], "crate_root": false, "inline": false, "physical_file": "/project/src/inline/directory/leaf.rs", "external_children": []},
              {"segments": ["possible_leaf"], "crate_root": false, "inline": false, "physical_file": "/project/src/possible_leaf/mod.rs", "external_children": []}
            ]
        }))?)
    }

    #[test]
    fn compiled_named_parent_edges() -> AnyhowResult<()> {
        let (parents, ignored) = fixture()?.parents(Path::new("/project"), |_| true)?;
        assert_eq!(ignored, 0);
        assert_eq!(parents.len(), 2);
        assert_eq!(parents[0].module.physical_file, Path::new("src/flat.rs"));
        assert_eq!(
            parents[0].external_children[0].physical_file,
            Path::new("src/flat/child.rs")
        );
        let finding =
            Finding::parent(&parents[0].module.physical_file, "fixture").context("flat parent")?;
        assert_eq!(
            finding.expected.as_deref(),
            Some(Path::new("src/flat/mod.rs"))
        );
        assert!(Finding::parent(&parents[1].module.physical_file, "fixture").is_none());
        Ok(())
    }

    #[test]
    fn rejects_unbound_forged_edges() -> AnyhowResult<()> {
        let mut graph = fixture()?;
        let (parents, ignored) = graph.parents(Path::new("/project"), |source| {
            source != Path::new("src/flat/child.rs")
        })?;
        assert_eq!(parents.len(), 1);
        assert_eq!(ignored, 1);
        graph.modules[1].external_children[0].physical_file = "/project/src/other.rs".into();
        assert!(graph.parents(Path::new("/project"), |_| true).is_err());
        Ok(())
    }
}
