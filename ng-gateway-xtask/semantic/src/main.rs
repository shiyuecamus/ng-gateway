//! Inspect concrete Rust definitions and macro outputs from one Cargo feature vector.

use crate::{
    error_conversions::Facts as ErrorConversionsFacts, expansions::Input, function_body::Facts,
    import_origins::ModuleGlobs, public_surface::Surface, rust_use_sites::CrateUseSites,
    serde_flow::Facts as SerdeFlowFacts,
};
use ast::{
    Attr, CallExpr, Expr, Fn, IdentPat, Item, MacroCall, MethodCallExpr, NameRef, Path as AstPath,
    PathType, RetType, Type as AstType, TypeBound,
};
mod body_test_macros;
mod error_conversions;
mod expansions;
mod function_body;
mod import_origins;
mod native_macro_blocks;
mod public_surface;
mod rust_use_sites;
mod serde_flow;
#[cfg(test)]
#[path = "../tests/unit/source_contexts.rs"]
mod source_contexts;

use anyhow::{bail, ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use expansions::MacroExpansion;
use ra_ap_hir::{
    db::HirDatabase, AsAssocItem, AssocItem, AssocItemContainer, Callable, CallableKind, CfgAtom,
    Function, HirDisplay, InFile, ItemInNs, Module, ModuleDef, Name, PathResolution, Semantics,
    Type,
};
use ra_ap_hir_ty::attach_db;
use ra_ap_load_cargo::{load_workspace, LoadCargoConfig, ProcMacroServerChoice};
use ra_ap_project_model::{
    CargoConfig, CargoFeatures, ProjectManifest, ProjectWorkspace, RustLibSource,
};
use ra_ap_syntax::{ast, utils, AstNode, TextRange};
use ra_ap_vfs::{AbsPathBuf, FileExcluded, Vfs, VfsPath};
use serde::{Deserialize, Serialize};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashMap, HashSet},
    io::{self, Read},
    mem,
    path::{Path, PathBuf},
};

/// A request for an exact set of syntax nodes within one Cargo invocation.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    workspace: PathBuf,
    #[serde(default)]
    additional_workspaces: Vec<PathBuf>,
    target: Option<String>,
    #[serde(default)]
    features: Vec<String>,
    #[serde(default)]
    no_default_features: bool,
    #[serde(default)]
    all_targets: bool,
    #[serde(default)]
    test_cfg: bool,
    files: Vec<FileRequest>,
}

/// Queries anchored to one physical source file in the selected build graph.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileRequest {
    file: PathBuf,
    queries: Vec<Query>,
}

struct ProjectFiles {
    workspace: PathBuf,
    entries: Vec<(usize, PathBuf, FileRequest)>,
}

/// Byte offsets within the UTF-8 source or an identified macro expansion.
#[derive(Clone, Copy, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Span {
    start: u32,
    end: u32,
}

impl From<TextRange> for Span {
    fn from(range: TextRange) -> Self {
        Self {
            start: range.start().into(),
            end: range.end().into(),
        }
    }
}

/// Select the expected syntax class, preventing ambiguous textual matches.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Query {
    /// List the active module definitions of the selected crate context.
    CrateModules,
    /// Report file-module edges for every active crate rooted at the requested file.
    CrateModuleLayouts,
    /// Resolve first-party type and value use sites across one real Cargo target.
    CrateRustUseSites,
    /// Inspect declared public API types from this Cargo crate entrypoint.
    PublicSurface {
        #[serde(default)]
        module_prefix: Vec<String>,
    },
    /// List every compiled module context that uses this physical file.
    ModuleContexts,
    /// List authored glob tokens under the lexical cfgs of each active module.
    AuthoredImportGlobs,
    /// Resolve a module-level name under every context, preserving namespaces.
    ResolveModuleBinding {
        name: String,
        #[serde(default)]
        expect: ModuleBindingExpectation,
    },
    /// Resolve the byte range of a path in one Rust namespace.
    ResolvePath { span: Span },
    /// Compare one authored pattern with the local actually read by the selected expression.
    ResolveLocal { span: Span, binding: Span },
    /// Inspect the lowered type at the complete type annotation's byte range.
    ResolveType { span: Span },
    /// Resolve the method selected for the complete call expression at this range.
    ResolveMethod { span: Span },
    /// Resolve the destination and inferred types of an ordinary call expression.
    ResolveCall { span: Span },
    /// Report the actual body and binding facts of an authored function.
    InspectFunctionBody { span: Span },
    /// Trace standard Serde encoder results to an actual decoder input.
    InspectSerdeFlow { span: Span },
    /// Inspect the typed source and destination of a standard error conversion.
    InspectErrorConversion { span: Span },
    /// Expand the invocation whose callee path occupies this byte range.
    ExpandMacro {
        span: Span,
        #[serde(default)]
        nested_derives: bool,
        #[serde(default)]
        native_blocks: bool,
    },
    /// Expand the active outer attribute on the complete item at this range.
    ExpandAttribute {
        span: Span,
        #[serde(default)]
        native_blocks: bool,
    },
    /// Expand the custom derives on the complete derive attribute at this range.
    ExpandDerive { span: Span },
}

/// The expected outcome of a module-level name lookup.
#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ModuleBindingExpectation {
    #[default]
    Present,
    Absent,
}

/// The compiler-resolved report deliberately omits literal input and expansion text.
#[derive(Serialize)]
struct Report {
    target: Option<String>,
    features: Vec<String>,
    no_default_features: bool,
    all_targets: bool,
    test_cfg: bool,
    files: Vec<FileReport>,
}

/// Ordered semantic results for a requested source file.
#[derive(Serialize)]
struct FileReport {
    file: PathBuf,
    results: Vec<Finding>,
}

/// One complete result for the requested span in the source.
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Finding {
    ModuleGraph {
        crate_root: String,
        modules: Vec<ModuleDefinition>,
    },
    CrateModuleLayouts {
        crates: Vec<CrateModuleLayout>,
    },
    CrateRustUseSites {
        crates: Vec<CrateUseSites>,
    },
    PublicSurface {
        surface: Surface,
    },
    ModuleContexts {
        contexts: Vec<ModuleContext>,
    },
    AuthoredImportGlobs {
        contexts: Vec<ModuleGlobs>,
    },
    ModuleBindings {
        name: String,
        contexts: Vec<ContextBindings>,
    },
    ModuleBindingAbsent {
        name: String,
        contexts: Vec<ModuleContext>,
    },
    ResolvedPath {
        span: Span,
        #[serde(flatten)]
        definition: Definition,
    },
    ResolvedLocal {
        span: Span,
        binding: Span,
        crate_root: String,
        name: String,
    },
    ResolvedType {
        span: Span,
        #[serde(flatten)]
        resolved: TypeOwners,
        explicit_trait_bounds: Vec<TraitBound>,
    },
    ResolvedMethod {
        span: Span,
        #[serde(skip_serializing_if = "Option::is_none")]
        expanded_span: Option<Span>,
        name: String,
        owner: MethodOwner,
        #[serde(flatten)]
        definition: Definition,
    },
    ResolvedCall {
        span: Span,
        #[serde(skip_serializing_if = "Option::is_none")]
        expanded_span: Option<Span>,
        callee: CallTarget,
        parameters: Vec<TypeOwners>,
        output: TypeOwners,
    },
    FunctionBody {
        span: Span,
        #[serde(flatten)]
        facts: Facts,
    },
    SerdeFlow {
        span: Span,
        #[serde(flatten)]
        facts: SerdeFlowFacts,
    },
    ErrorConversion {
        span: Span,
        #[serde(flatten)]
        facts: ErrorConversionsFacts,
    },
    ExpandedMacro {
        span: Span,
        #[serde(skip_serializing_if = "Option::is_none")]
        attribute_item: Option<Span>,
        expansions: Vec<MacroExpansion>,
    },
}

/// Names carried by a lowered type and its concrete generic arguments.
#[derive(Serialize)]
struct TypeOwners {
    nominal_types: Vec<Definition>,
    principal_and_opaque_traits: Vec<Definition>,
    projection_traits: Vec<Definition>,
}

/// A statically named callable or one of Rust's indirect call forms.
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum CallTarget {
    Function {
        #[serde(flatten)]
        definition: Definition,
    },
    TupleConstructor {
        #[serde(flatten)]
        definition: Definition,
    },
    TupleEnumVariant {
        #[serde(flatten)]
        definition: Definition,
    },
    FunctionPointer,
    Closure,
    CallableTrait,
}

impl CallTarget {
    fn resolve(
        kind: CallableKind<'_>,
        database: &dyn HirDatabase,
        vfs: &Vfs,
    ) -> AnyhowResult<Self> {
        Ok(match kind {
            CallableKind::Function(function) => Self::Function {
                definition: Definition::resolve(function.into(), database, vfs)?,
            },
            CallableKind::TupleStruct(structure) => Self::TupleConstructor {
                definition: Definition::resolve(structure.into(), database, vfs)?,
            },
            CallableKind::TupleEnumVariant(variant) => Self::TupleEnumVariant {
                definition: Definition::resolve(variant.into(), database, vfs)?,
            },
            CallableKind::FnPtr => Self::FunctionPointer,
            CallableKind::Closure(_) => Self::Closure,
            CallableKind::FnImpl(_) => Self::CallableTrait,
        })
    }
}

/// A nominal definition's canonical path and originating crate entrypoint.
#[derive(Eq, Ord, PartialEq, PartialOrd, Serialize)]
struct Definition {
    crate_root: String,
    definition: String,
}

/// A trait named directly within the selected annotation, including auto traits.
#[derive(Eq, Ord, PartialEq, PartialOrd, Serialize)]
struct TraitBound {
    #[serde(flatten)]
    definition: Definition,
    relaxed: bool,
}

/// Whether a method's semantic owner is a trait or an inherent nominal type.
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum MethodOwner {
    Trait,
    Inherent,
}

/// One active module and the location of its actual defining syntax.
#[derive(Serialize)]
struct ModuleDefinition {
    segments: Vec<String>,
    source_file: String,
    range: Span,
    from_expansion: bool,
}

/// A single active crate's module graph and exact Cargo-provided configuration.
#[derive(Serialize)]
struct CrateModuleLayout {
    #[serde(flatten)]
    context: ModuleContext,
    crate_name: Option<String>,
    modules: Vec<ModuleLayout>,
}

#[derive(Serialize)]
struct ModuleLayout {
    segments: Vec<String>,
    crate_root: bool,
    inline: bool,
    physical_file: Option<String>,
    definition: ModuleLocation,
    declaration: Option<ModuleLocation>,
    external_children: Vec<FileModule>,
}

#[derive(Serialize)]
struct FileModule {
    segments: Vec<String>,
    physical_file: String,
}

/// Keep original file coordinates separate from the generated token coordinates.
#[derive(Serialize)]
struct ModuleLocation {
    origin: SourceSpan,
    expansion_range: Option<Span>,
}

/// The crate and active configuration that give a physical module file its meaning.
#[derive(Eq, Ord, PartialEq, PartialOrd, Serialize)]
struct ModuleContext {
    crate_root: String,
    edition: String,
    segments: Vec<String>,
    cfg_flags: Vec<String>,
    cfg_values: BTreeMap<String, Vec<String>>,
}

#[derive(Serialize)]
struct ContextBindings {
    #[serde(flatten)]
    context: ModuleContext,
    bindings: Vec<Binding>,
}

#[derive(Eq, Ord, PartialEq, PartialOrd, Serialize)]
struct Binding {
    namespace: &'static str,
    #[serde(flatten)]
    definition: Definition,
}

/// Physical origin when the semantic engine can map an expanded item back to source.
#[derive(Serialize)]
struct SourceSpan {
    path: String,
    span: Span,
}

fn main() -> AnyhowResult<()> {
    let mut input = Vec::new();
    const LIMIT: u64 = 1024 * 1024;
    io::stdin().lock().take(LIMIT + 1).read_to_end(&mut input)?;
    ensure!(
        input.len() as u64 <= LIMIT,
        "Semantic request exceeds input limit"
    );
    let request: Request = serde_json::from_slice(&input).context("Decode semantic request")?;
    let report = request.inspect()?;
    serde_json::to_writer(io::stdout().lock(), &report).context("Write semantic report")
}

impl Request {
    /// Require real Cargo build scripts, a compatible macro server, and all requested results.
    fn inspect(mut self) -> AnyhowResult<Report> {
        let workspace = self
            .workspace
            .canonicalize()
            .context("Resolve Cargo workspace")?;
        ensure!(
            !self.files.is_empty(),
            "A semantic request requires at least one source file"
        );
        let mut projects = Vec::new();
        for nested in &self.additional_workspaces {
            ensure!(
                nested.is_relative(),
                "Additional Cargo workspaces must use relative paths"
            );
            let absolute = workspace.join(nested);
            ensure!(
                absolute.starts_with(&workspace)
                    && absolute != workspace
                    && absolute.canonicalize()? == absolute
                    && projects
                        .iter()
                        .all(|project: &ProjectFiles| project.workspace != absolute),
                "Additional Cargo workspace is repeated or outside the requested source"
            );
            projects.push(ProjectFiles {
                workspace: absolute,
                entries: Vec::new(),
            });
        }
        projects.sort_unstable_by_key(|project| Reverse(project.workspace.components().count()));
        projects.push(ProjectFiles {
            workspace: workspace.clone(),
            entries: Vec::new(),
        });
        let mut declared = HashSet::new();
        for (index, entry) in mem::take(&mut self.files).into_iter().enumerate() {
            ensure!(
                !entry.queries.is_empty(),
                "A source file requires at least one query"
            );
            ensure!(
                entry.file.is_relative(),
                "Semantic file must be workspace-relative"
            );
            let file = workspace
                .join(&entry.file)
                .canonicalize()
                .context("Resolve source file")?;
            ensure!(
                declared.insert(file.clone()),
                "Source file requested more than once: {}",
                entry.file.display()
            );
            let project = projects
                .iter_mut()
                .find(|project| file.starts_with(&project.workspace))
                .context("Source file is outside the workspace")?;
            let relative = file.strip_prefix(&workspace)?.to_path_buf();
            project.entries.push((
                index,
                file,
                FileRequest {
                    file: relative,
                    queries: entry.queries,
                },
            ));
        }
        let mut compiled = Vec::new();
        for project in projects {
            if project.workspace != workspace {
                ensure!(
                    !project.entries.is_empty()
                        && project.entries.iter().all(|(_, _, file)| file
                            .queries
                            .iter()
                            .all(|query| matches!(query, Query::CrateRustUseSites))),
                    "Additional Cargo workspaces require at least one use-site query"
                );
            } else if project.entries.is_empty() {
                continue;
            }
            compiled.extend(self.inspect_project(&workspace, project)?);
        }
        compiled.sort_unstable_by_key(|(index, _)| *index);
        Ok(Report {
            target: self.target,
            features: self.features,
            no_default_features: self.no_default_features,
            all_targets: self.all_targets,
            test_cfg: self.test_cfg,
            files: compiled.into_iter().map(|(_, file)| file).collect(),
        })
    }

    fn inspect_project(
        &self,
        primary: &Path,
        selected: ProjectFiles,
    ) -> AnyhowResult<Vec<(usize, FileReport)>> {
        let ProjectFiles { workspace, entries } = selected;
        let main_project = workspace == primary;
        let config = CargoConfig {
            all_targets: self.all_targets,
            set_test: self.test_cfg,
            target: self.target.clone(),
            features: CargoFeatures::Selected {
                features: if main_project {
                    self.features.clone()
                } else {
                    Vec::new()
                },
                no_default_features: main_project && self.no_default_features,
            },
            sysroot: Some(RustLibSource::Discover),
            extra_args: vec!["--locked".into(), "--offline".into()],
            ..CargoConfig::default()
        };
        let manifest = ProjectManifest::discover_single(&absolute_path(&workspace)?)?;
        ensure!(
            manifest.manifest_path().to_string() == workspace.join("Cargo.toml").to_string_lossy(),
            "Expected Cargo.toml at the requested workspace root"
        );
        let progress = |event| eprintln!("{event}");
        let mut project = ProjectWorkspace::load(manifest, &config, &progress)?;
        let build_outputs = project.run_build_scripts(&config, &progress)?;
        if let Some(error) = build_outputs.error() {
            bail!("Cargo build scripts did not finish successfully: {error}");
        }
        project.set_build_scripts(build_outputs);
        let load = LoadCargoConfig {
            load_out_dirs_from_check: false,
            with_proc_macro_server: ProcMacroServerChoice::Sysroot,
            prefill_caches: false,
            num_worker_threads: 2,
            proc_macro_processes: 1,
        };
        let (database, vfs, macro_server) = load_workspace(project, &config.extra_env, &load)?;
        let _macro_server = macro_server.context("Rust toolchain proc-macro server unavailable")?;
        attach_db(&database, || {
            let semantic = Semantics::new(&database);
            entries
                .into_iter()
                .map(|(index, absolute, FileRequest { file, queries })| {
                    if queries
                        .iter()
                        .any(|query| matches!(query, Query::CrateRustUseSites))
                    {
                        eprintln!("Resolve Rust use sites for {}", file.display());
                    }
                    inspect_file(&database, &semantic, &vfs, &absolute, queries)
                        .map(|results| (index, FileReport { file, results }))
                        .with_context(|| format!("Inspect {}", absolute.display()))
                })
                .collect::<AnyhowResult<Vec<_>>>()
        })
    }
}

/// Index one source file once and resolve its complete request in the shared database.
fn inspect_file<DB: HirDatabase>(
    database: &DB,
    semantic: &Semantics<'_, DB>,
    vfs: &Vfs,
    file: &Path,
    queries: Vec<Query>,
) -> AnyhowResult<Vec<Finding>> {
    let (identity, excluded) = vfs
        .file_id(&VfsPath::from(absolute_path(file)?))
        .context("Requested source file is absent from the Cargo graph")?;
    ensure!(
        excluded == FileExcluded::No,
        "Requested source file was excluded from the Cargo graph"
    );

    let modules: Vec<_> = semantic.file_to_module_defs(identity).collect();
    let module = modules
        .first()
        .context("Source file has no module in the selected Cargo graph")?;
    ensure!(
        modules.len() == 1
            || queries.iter().all(|query| matches!(
                query,
                Query::ModuleContexts
                    | Query::CrateModuleLayouts
                    | Query::CrateRustUseSites
                    | Query::AuthoredImportGlobs
                    | Query::ResolveModuleBinding { .. }
            )),
        "Source file belongs to multiple Rust module contexts"
    );
    let mut wanted_paths = HashSet::new();
    let mut wanted_types = HashSet::new();
    let mut wanted_methods = HashSet::new();
    let mut wanted_calls = HashSet::new();
    let mut wanted_functions = HashSet::new();
    let mut wanted_macros = HashSet::new();
    let mut wanted_items = HashSet::new();
    let mut wanted_derives = HashSet::new();
    for query in &queries {
        match query {
            Query::CrateModules
            | Query::CrateModuleLayouts
            | Query::CrateRustUseSites
            | Query::PublicSurface { .. }
            | Query::ModuleContexts
            | Query::AuthoredImportGlobs
            | Query::ResolveModuleBinding { .. } => {}
            Query::ResolvePath { span } => {
                wanted_paths.insert(*span);
            }
            Query::ResolveLocal { span, binding } => {
                wanted_paths.extend([*span, *binding]);
            }
            Query::ResolveType { span } => {
                wanted_types.insert(*span);
            }
            Query::ResolveMethod { span } => {
                wanted_methods.insert(*span);
            }
            Query::ResolveCall { span } => {
                wanted_calls.insert(*span);
            }
            Query::InspectFunctionBody { span } | Query::InspectSerdeFlow { span } => {
                wanted_functions.insert(*span);
            }
            Query::ExpandMacro { span, .. } => {
                wanted_macros.insert(*span);
            }
            Query::ExpandAttribute { span, .. } | Query::InspectErrorConversion { span } => {
                wanted_items.insert(*span);
            }
            Query::ExpandDerive { span } => {
                wanted_derives.insert(*span);
            }
        }
    }
    let mut paths = HashMap::with_capacity(wanted_paths.len());
    let mut patterns = HashMap::new();
    let mut types = HashMap::with_capacity(wanted_types.len());
    let mut methods = HashMap::with_capacity(wanted_methods.len());
    let mut calls = HashMap::with_capacity(wanted_calls.len());
    let mut functions = HashMap::with_capacity(wanted_functions.len());
    let mut macros = HashMap::with_capacity(wanted_macros.len());
    let mut items = HashMap::with_capacity(wanted_items.len());
    let mut derives = HashMap::with_capacity(wanted_derives.len());
    let needs_syntax = queries.iter().any(|query| {
        !matches!(
            query,
            Query::CrateModules
                | Query::CrateModuleLayouts
                | Query::CrateRustUseSites
                | Query::PublicSurface { .. }
                | Query::ModuleContexts
                | Query::AuthoredImportGlobs
                | Query::ResolveModuleBinding { .. }
        )
    });
    let syntax = needs_syntax.then(|| semantic.parse_guess_edition(identity));
    for node in syntax.iter().flat_map(|file| file.syntax().descendants()) {
        if let Some(call) = MacroCall::cast(node.clone()) {
            if let Some(callee) = call.path() {
                let span = callee.syntax().text_range().into();
                if wanted_macros.contains(&span) {
                    macros.insert(span, call);
                }
            }
        }
        let span = node.text_range().into();
        if wanted_items.contains(&span) {
            if let Some(item) = Item::cast(node.clone()) {
                items.insert(span, item);
            }
        }
        if wanted_derives.contains(&span) {
            if let Some(meta) = Attr::cast(node.clone()).and_then(|attr| attr.meta()) {
                derives.insert(span, meta);
            }
        }
        if wanted_types.contains(&span) {
            if let Some(annotation) = AstType::cast(node.clone()) {
                types.insert(span, annotation);
            }
        }
        if wanted_methods.contains(&span) {
            if let Some(call) = MethodCallExpr::cast(node.clone()) {
                methods.insert(span, call);
            }
        }
        if wanted_calls.contains(&span) {
            if let Some(call) = CallExpr::cast(node.clone()) {
                calls.insert(span, call);
            }
        }
        if wanted_functions.contains(&span) {
            if let Some(function) = Fn::cast(node.clone()) {
                functions.insert(span, function);
            }
        }
        if wanted_paths.contains(&span) {
            if let Some(path) = AstPath::cast(node.clone()) {
                paths.insert(span, path);
            } else if let Some(pattern) = IdentPat::cast(node) {
                patterns.insert(span, pattern);
            }
        }
    }
    let mut results = Vec::with_capacity(queries.len());
    for query in queries {
        let result = match query {
            Query::CrateModules => {
                let krate = module.krate(database);
                let crate_root = vfs.file_path(krate.root_file(database)).to_string();
                let edition = krate.edition(database);
                let mut modules: Vec<_> = krate
                    .modules(database)
                    .into_iter()
                    .map(|definition| {
                        let source = definition.definition_source_range(database);
                        let file = source.file_id.original_file_respecting_includes(database);
                        ModuleDefinition {
                            segments: definition
                                .path_segments(database)
                                .map(|name| name.display(database, edition).to_string())
                                .collect(),
                            source_file: vfs.file_path(file.file_id(database)).to_string(),
                            range: source.value.into(),
                            from_expansion: source.file_id.is_macro(),
                        }
                    })
                    .collect();
                modules.sort_by(|left, right| left.segments.cmp(&right.segments));
                Finding::ModuleGraph {
                    crate_root,
                    modules,
                }
            }
            Query::CrateModuleLayouts => Finding::CrateModuleLayouts {
                crates: CrateModuleLayout::inspect(&modules, database, vfs)?,
            },
            Query::CrateRustUseSites => Finding::CrateRustUseSites {
                crates: rust_use_sites::inspect(&modules, semantic, vfs)?,
            },
            Query::PublicSurface { module_prefix } => Finding::PublicSurface {
                surface: Surface::inspect(*module, database, vfs, module_prefix)?,
            },
            Query::ModuleContexts => {
                let contexts = modules
                    .iter()
                    .map(|module| ModuleContext::from_module(*module, database, vfs))
                    .collect();
                Finding::ModuleContexts {
                    contexts: ModuleContext::ordered(contexts)?,
                }
            }
            Query::AuthoredImportGlobs => Finding::AuthoredImportGlobs {
                contexts: import_origins::authored_globs(semantic, vfs, identity, &modules)?,
            },
            Query::ResolveModuleBinding {
                name,
                expect: ModuleBindingExpectation::Present,
            } => {
                let mut contexts = modules
                    .iter()
                    .map(|module| ContextBindings::resolve(*module, &name, database, vfs))
                    .collect::<AnyhowResult<Vec<_>>>()?;
                contexts.sort_unstable_by(|left, right| left.context.cmp(&right.context));
                ensure!(
                    contexts
                        .windows(2)
                        .all(|pair| pair[0].context != pair[1].context),
                    "Semantic output cannot distinguish two Cargo contexts"
                );
                Finding::ModuleBindings { name, contexts }
            }
            Query::ResolveModuleBinding {
                name,
                expect: ModuleBindingExpectation::Absent,
            } => {
                let contexts = modules
                    .iter()
                    .map(|module| ModuleContext::require_absent(*module, &name, database, vfs))
                    .collect::<AnyhowResult<Vec<_>>>()?;
                Finding::ModuleBindingAbsent {
                    name,
                    contexts: ModuleContext::ordered(contexts)?,
                }
            }
            Query::ResolvePath { span } => {
                let definition = if let Some(path) = paths.get(&span) {
                    match semantic.resolve_path(path) {
                        Some(PathResolution::Def(item)) => Some(item),
                        _ => None,
                    }
                } else {
                    // A bare unit variant is an IdentPat in the parsed tree.
                    patterns
                        .get(&span)
                        .and_then(|pat| semantic.resolve_bind_pat_to_const(pat))
                }
                .with_context(|| {
                    format!("No item definition at bytes {}..{}", span.start, span.end)
                })?;
                Finding::ResolvedPath {
                    span,
                    definition: Definition::resolve(definition, database, vfs)?,
                }
            }
            Query::ResolveLocal { span, binding } => {
                let path = paths.get(&span).context("Missing authored local use")?;
                let pattern = patterns.get(&binding).context("Missing authored binding")?;
                let local = semantic
                    .to_def(pattern)
                    .context("Pattern does not introduce a local")?;
                ensure!(
                    matches!(semantic.resolve_path(path), Some(PathResolution::Local(actual)) if actual == local),
                    "Argument does not read the selected local binding"
                );
                let krate = module.krate(database);
                Finding::ResolvedLocal {
                    span: path.syntax().text_range().into(),
                    binding: pattern.syntax().text_range().into(),
                    crate_root: vfs.file_path(krate.root_file(database)).to_string(),
                    name: path.syntax().text().to_string(),
                }
            }
            Query::ResolveType { span } => {
                let annotation = types
                    .get(&span)
                    .context("Expected a Rust type annotation at the requested byte offsets")?;
                Finding::resolve_type(span, annotation, semantic, vfs)?
            }
            Query::ResolveMethod { span } => {
                let call = methods
                    .get(&span)
                    .context("Expected a method call at the requested byte offsets")?;
                let (method, expanded_span) = resolve_method(call, semantic)?;
                let item = method
                    .as_assoc_item(database)
                    .context("Method lacks an associated owner")?;
                let (owner, definition) = MethodOwner::resolve(item, database, vfs)?;
                let edition = method.module(database).krate(database).edition(database);
                Finding::ResolvedMethod {
                    span,
                    expanded_span,
                    name: method.name(database).display(database, edition).to_string(),
                    owner,
                    definition,
                }
            }
            Query::ResolveCall { span } => {
                let call = calls
                    .get(&span)
                    .context("Expected a Rust call expression at the requested byte offsets")?;
                let (callable, expanded_span) = resolve_call(call, semantic)
                    .with_context(|| format!("Resolve call bytes {}..{}", span.start, span.end))?;
                let callee = CallTarget::resolve(callable.kind(), database, vfs)?;
                let parameters = callable
                    .params()
                    .into_iter()
                    .map(|parameter| TypeOwners::resolve(parameter.ty(), database, vfs))
                    .collect::<AnyhowResult<_>>()?;
                Finding::ResolvedCall {
                    span,
                    expanded_span,
                    callee,
                    parameters,
                    output: TypeOwners::resolve(&callable.return_type(), database, vfs)?,
                }
            }
            Query::InspectFunctionBody { span } => {
                let function = functions
                    .get(&span)
                    .context("Expected a complete Rust function at the requested byte offsets")?;
                Finding::FunctionBody {
                    span,
                    facts: Facts::inspect(function, semantic, vfs).with_context(|| {
                        format!("Inspect function bytes {}..{}", span.start, span.end)
                    })?,
                }
            }
            Query::InspectSerdeFlow { span } => {
                let function = functions
                    .get(&span)
                    .context("Expected a complete Rust function at the requested byte offsets")?;
                Finding::SerdeFlow {
                    span,
                    facts: SerdeFlowFacts::inspect(function, semantic, vfs).with_context(|| {
                        format!("Inspect Serde flow bytes {}..{}", span.start, span.end)
                    })?,
                }
            }
            Query::InspectErrorConversion { span } => {
                let Some(Item::Impl(implementation)) = items.get(&span) else {
                    bail!("Expected a complete Rust implementation at the requested byte offsets");
                };
                Finding::ErrorConversion {
                    span,
                    facts: ErrorConversionsFacts::inspect(implementation, semantic, vfs)?,
                }
            }
            Query::ExpandMacro {
                span,
                nested_derives,
                native_blocks,
            } => {
                let call = macros
                    .get(&span)
                    .context("Expected a macro invocation at the requested byte offsets")?;
                let (call, attribute_item) = if native_blocks {
                    native_macro_blocks::follow_attribute(call, semantic)?
                } else {
                    (call.clone(), None)
                };
                Finding::ExpandedMacro {
                    span,
                    attribute_item,
                    expansions: MacroExpansion::inspect(
                        Input::Bang(call),
                        semantic,
                        vfs,
                        nested_derives,
                        native_blocks,
                    )?,
                }
            }
            Query::ExpandAttribute {
                span,
                native_blocks,
            } => {
                let item = items
                    .get(&span)
                    .context("Expected a complete Rust item for attribute expansion")?;
                Finding::ExpandedMacro {
                    span,
                    attribute_item: None,
                    expansions: MacroExpansion::inspect(
                        Input::Attribute(item.clone()),
                        semantic,
                        vfs,
                        false,
                        native_blocks,
                    )?,
                }
            }
            Query::ExpandDerive { span } => {
                let meta = derives
                    .get(&span)
                    .context("Expected a complete Rust derive attribute")?;
                Finding::ExpandedMacro {
                    span,
                    attribute_item: None,
                    expansions: MacroExpansion::inspect(
                        Input::Derive(meta.clone()),
                        semantic,
                        vfs,
                        false,
                        false,
                    )?,
                }
            }
        };
        results.push(result);
    }
    Ok(results)
}

/// Resolve an authored call or its unique source-preserving attribute expansion.
fn resolve_call<'db, DB: HirDatabase>(
    authored: &CallExpr,
    semantic: &Semantics<'db, DB>,
) -> AnyhowResult<(Callable<'db>, Option<Span>)> {
    let expression = authored.expr().context("Call lacks a callee expression")?;
    if let Some(callable) = semantic.resolve_expr_as_callable(&expression) {
        return Ok((callable, None));
    }
    let origin = semantic
        .original_range_opt(authored.syntax())
        .context("Authored call lacks an original source range")?;
    let candidates = semantic.descend_node_into_attributes(authored.clone());
    let mut expanded = candidates.into_iter().filter(|candidate| {
        candidate != authored
            && semantic
                .original_range_opt(candidate.syntax())
                .is_some_and(|mapped| {
                    mapped.file_id == origin.file_id && mapped.range == origin.range
                })
    });
    let exact_call = expanded.next();
    ensure!(
        expanded.next().is_none(),
        "Authored call has multiple expanded source mappings"
    );
    let call = match exact_call {
        Some(call) => call,
        None => resolve_call_name(&expression, semantic)?,
    };
    let expression = call
        .expr()
        .context("Expanded call lacks a callee expression")?;
    let callable = semantic
        .resolve_expr_as_callable(&expression)
        .context("No callable Rust target in the attributed call")?;
    Ok((callable, Some(call.syntax().text_range().into())))
}

/// Find the rewritten call through its actual callee token when the whole range changed.
fn resolve_call_name<DB: HirDatabase>(
    authored_callee: &Expr,
    semantic: &Semantics<'_, DB>,
) -> AnyhowResult<CallExpr> {
    let name = path_callee_name(authored_callee)
        .context("No callable Rust target or attributable path callee")?;
    let token = name
        .syntax()
        .first_token()
        .context("Authored call has no callee token")?;
    let origin = semantic
        .original_range_opt(name.syntax())
        .context("Authored callee lacks a source range")?;
    let mut calls = semantic
        .descend_into_macros_exact_with_file(token)
        .into_iter()
        .filter(|value| value.file_id.is_macro())
        .filter_map(|value| {
            let name = NameRef::cast(value.value.parent()?)?;
            let call = name.syntax().ancestors().find_map(CallExpr::cast)?;
            if path_callee_name(&call.expr()?).as_ref() != Some(&name) {
                return None;
            }
            let mapped = semantic.original_range_opt(name.syntax())?;
            (mapped.file_id == origin.file_id && mapped.range == origin.range).then_some(call)
        });
    let call = calls
        .next()
        .context("No attributable path callee in the expansion")?;
    ensure!(
        calls.next().is_none(),
        "Authored callee maps to multiple expanded calls"
    );
    Ok(call)
}

fn path_callee_name(callee: &Expr) -> Option<NameRef> {
    let Expr::PathExpr(path) = callee else {
        return None;
    };
    path.path()?.segment()?.name_ref()
}

fn resolve_method<DB: HirDatabase>(
    authored: &MethodCallExpr,
    semantic: &Semantics<'_, DB>,
) -> AnyhowResult<(Function, Option<Span>)> {
    if let Some(method) = semantic.resolve_method_call(authored) {
        return Ok((method, None));
    }
    let name = authored
        .name_ref()
        .context("Authored method name is missing")?;
    let token = name
        .syntax()
        .first_token()
        .context("Authored method token is missing")?;
    let origin = semantic
        .original_range_opt(name.syntax())
        .context("Authored method name lacks an original source range")?;
    let mut mapped = semantic
        .descend_into_macros_exact_with_file(token)
        .into_iter()
        .filter(|token| token.file_id.is_macro())
        .filter_map(|token| {
            let name = NameRef::cast(token.value.parent()?)?;
            let call = MethodCallExpr::cast(name.syntax().parent()?)?;
            (call.name_ref().as_ref() == Some(&name)).then_some((name, call))
        });
    let (expanded_name, expanded) = mapped
        .next()
        .context("No resolved method call or attributed name token")?;
    ensure!(
        mapped.next().is_none(),
        "Authored method call has multiple expanded source mappings"
    );
    ensure!(
        semantic
            .original_range_opt(expanded_name.syntax())
            .is_some_and(|mapped| {
                mapped.file_id == origin.file_id && mapped.range == origin.range
            }),
        "Expanded method name could not be attributed to its authored token"
    );
    let method = semantic
        .resolve_method_call(&expanded)
        .context("No resolved method call within its attributed expansion")?;
    Ok((method, Some(expanded.syntax().text_range().into())))
}

impl ContextBindings {
    fn resolve(
        module: Module,
        name: &str,
        database: &dyn HirDatabase,
        vfs: &Vfs,
    ) -> AnyhowResult<Self> {
        let context = ModuleContext::from_module(module, database, vfs);
        let definitions = module
            .resolve_mod_path(database, [Name::new_root(name)])
            .context("Module binding resolution unavailable")?;
        let mut bindings = definitions
            .map(|item| {
                let (namespace, definition) = match item {
                    ItemInNs::Types(definition) => ("type", definition),
                    ItemInNs::Values(definition) => ("value", definition),
                    ItemInNs::Macros(definition) => ("macro", ModuleDef::Macro(definition)),
                };
                Ok(Binding {
                    namespace,
                    definition: Definition::resolve(definition, database, vfs)?,
                })
            })
            .collect::<AnyhowResult<Vec<_>>>()?;
        ensure!(
            !bindings.is_empty(),
            "Module {} has no resolved binding for {name:?}",
            context.segments.join("::")
        );
        bindings.sort_unstable();
        bindings.dedup();
        Ok(Self { context, bindings })
    }
}

impl CrateModuleLayout {
    /// Select the crate-root role even when another crate uses this file as a named module.
    fn inspect(
        modules: &[Module],
        database: &dyn HirDatabase,
        vfs: &Vfs,
    ) -> AnyhowResult<Vec<Self>> {
        let mut layouts: Vec<_> = modules
            .iter()
            .copied()
            .filter(|module| module.is_crate_root(database))
            .map(|root| {
                let krate = root.krate(database);
                let edition = krate.edition(database);
                let segments = |module: Module| -> Vec<String> {
                    module
                        .path_segments(database)
                        .map(|name| name.display(database, edition).to_string())
                        .collect()
                };
                let physical_file = |module: Module| {
                    module
                        .as_source_file_id(database)
                        .map(|file| vfs.file_path(file.file_id(database)).to_string())
                };
                let mut modules: Vec<_> = krate
                    .modules(database)
                    .into_iter()
                    .map(|module| {
                        let mut external_children: Vec<_> = module
                            .children(database)
                            .filter_map(|child| {
                                Some(FileModule {
                                    segments: segments(child),
                                    physical_file: physical_file(child)?,
                                })
                            })
                            .collect();
                        external_children.sort_unstable_by(|a, b| a.segments.cmp(&b.segments));
                        ModuleLayout {
                            segments: segments(module),
                            crate_root: module.is_crate_root(database),
                            inline: module.is_inline(database),
                            physical_file: physical_file(module),
                            definition: ModuleLocation::resolve(
                                module.definition_source_range(database),
                                database,
                                vfs,
                            ),
                            declaration: module
                                .declaration_source_range(database)
                                .map(|source| ModuleLocation::resolve(source, database, vfs)),
                            external_children,
                        }
                    })
                    .collect();
                modules.sort_unstable_by(|a, b| a.segments.cmp(&b.segments));
                Self {
                    context: ModuleContext::from_module(root, database, vfs),
                    crate_name: krate.display_name(database).map(|name| name.to_string()),
                    modules,
                }
            })
            .collect();
        ensure!(
            !layouts.is_empty(),
            "Requested module layout is not a Cargo crate root"
        );
        layouts
            .sort_unstable_by(|a, b| (&a.context, &a.crate_name).cmp(&(&b.context, &b.crate_name)));
        ensure!(
            layouts.windows(2).all(|pair| {
                (&pair[0].context, &pair[0].crate_name) != (&pair[1].context, &pair[1].crate_name)
            }),
            "Semantic output cannot distinguish two crate layouts"
        );
        Ok(layouts)
    }
}

impl ModuleLocation {
    fn resolve(source: InFile<TextRange>, database: &dyn HirDatabase, vfs: &Vfs) -> Self {
        let expansion_range = source.file_id.is_macro().then(|| source.value.into());
        let original = source.original_node_file_range_rooted(database);
        Self {
            origin: SourceSpan {
                path: vfs
                    .file_path(original.file_id.file_id(database))
                    .to_string(),
                span: original.range.into(),
            },
            expansion_range,
        }
    }
}

impl ModuleContext {
    fn ordered(mut contexts: Vec<Self>) -> AnyhowResult<Vec<Self>> {
        contexts.sort_unstable();
        ensure!(
            contexts.windows(2).all(|pair| pair[0] != pair[1]),
            "Semantic output cannot distinguish two Cargo contexts"
        );
        Ok(contexts)
    }

    /// Obtain negative evidence only from this module's active HIR namespace.
    fn require_absent(
        module: Module,
        name: &str,
        database: &dyn HirDatabase,
        vfs: &Vfs,
    ) -> AnyhowResult<Self> {
        let edition = module.krate(database).edition(database);
        let valid = match name.strip_prefix("r#") {
            Some(raw) => {
                raw != "_"
                    && (utils::is_identifier(raw, edition)
                        || utils::is_raw_identifier(raw, edition))
            }
            None => name != "_" && utils::is_identifier(name, edition),
        };
        ensure!(valid, "Expected one Rust binding identifier, got {name:?}");
        let context = Self::from_module(module, database, vfs);
        let binding = Name::new_root(name);
        let mut definitions = module
            .resolve_mod_path(database, [binding.clone()])
            .context("Module binding resolution unavailable")?;
        ensure!(
            definitions.next().is_none(),
            "Module {} unexpectedly has a resolved binding for {name:?}",
            context.segments.join("::")
        );
        // An unresolved same-name entry cannot establish absence.
        ensure!(
            !module
                .scope(database, None)
                .iter()
                .any(|(candidate, _)| candidate == &binding),
            "Module {} has an unresolved entry for binding {name:?}",
            context.segments.join("::")
        );
        Ok(context)
    }

    fn from_module(module: Module, database: &dyn HirDatabase, vfs: &Vfs) -> Self {
        let krate = module.krate(database);
        let edition = krate.edition(database);
        let cfg = krate.cfg(database);
        let keys: BTreeMap<_, _> = cfg.get_cfg_keys().map(|key| (key.as_str(), key)).collect();
        let mut cfg_flags = Vec::new();
        let mut cfg_values = BTreeMap::new();
        for (name, key) in keys {
            if cfg.check_atom(&CfgAtom::Flag(key.clone())) {
                cfg_flags.push(key.to_string());
            }
            let mut values: Vec<_> = cfg.get_cfg_values(name).map(ToString::to_string).collect();
            if !values.is_empty() {
                values.sort_unstable();
                cfg_values.insert(name.to_owned(), values);
            }
        }
        Self {
            crate_root: vfs.file_path(krate.root_file(database)).to_string(),
            edition: edition.to_string(),
            segments: module
                .path_segments(database)
                .map(|name| name.display(database, edition).to_string())
                .collect(),
            cfg_flags,
            cfg_values,
        }
    }
}

/// Lower a complete return annotation through the owning declaration, preserving opaque bounds.
fn lower_type<'db, DB: HirDatabase>(
    semantic: &Semantics<'db, DB>,
    annotation: &AstType,
) -> AnyhowResult<Type<'db>> {
    let owner = annotation
        .syntax()
        .parent()
        .and_then(RetType::cast)
        .and_then(|return_type| return_type.syntax().parent())
        .and_then(Fn::cast);
    if let Some(owner) = owner {
        let function = semantic.to_fn_def(&owner).context("No return type owner")?;
        return if function.is_async(semantic.db) {
            function
                .async_ret_type(semantic.db)
                .context("No declared output for async function")
        } else {
            Ok(function.ret_type(semantic.db))
        };
    }
    semantic
        .resolve_type(annotation)
        .context("No lowered Rust type")
}

impl Finding {
    fn resolve_type<DB: HirDatabase>(
        span: Span,
        annotation: &AstType,
        semantic: &Semantics<'_, DB>,
        vfs: &Vfs,
    ) -> AnyhowResult<Self> {
        let lowered = lower_type(semantic, annotation)?;
        Ok(Self::ResolvedType {
            span,
            resolved: TypeOwners::resolve(&lowered, semantic.db, vfs).with_context(|| {
                format!("Resolve Rust type at bytes {}..{}", span.start, span.end)
            })?,
            explicit_trait_bounds: TraitBound::resolve_in(annotation, semantic, vfs)?,
        })
    }
}

impl TypeOwners {
    fn resolve<'db>(
        lowered: &Type<'db>,
        database: &'db dyn HirDatabase,
        vfs: &Vfs,
    ) -> AnyhowResult<Self> {
        ensure!(
            !lowered.contains_unknown(),
            "Rust type contains unresolved components"
        );
        let mut nominal = HashSet::new();
        let mut interfaces = HashSet::new();
        let mut projections = HashSet::new();
        lowered.walk(database, |component| {
            nominal.extend(component.as_adt().map(ModuleDef::Adt));
            interfaces.extend(component.as_dyn_trait().map(ModuleDef::Trait));
            if let Some(bounds) = component.as_impl_traits(database) {
                interfaces.extend(bounds.map(ModuleDef::Trait));
            }
            // A projection can depend on a caller's substitutions. Preserve its owner
            // even when no concrete result can be named in the declaration context.
            projections.extend(
                component
                    .as_associated_type_parent_trait(database)
                    .map(ModuleDef::Trait),
            );
        });
        let definitions = |items: HashSet<_>| {
            let mut definitions = items
                .into_iter()
                .map(|item| Definition::resolve(item, database, vfs))
                .collect::<AnyhowResult<Vec<_>>>()?;
            definitions.sort_unstable();
            Ok::<_, AnyhowError>(definitions)
        };
        Ok(Self {
            nominal_types: definitions(nominal)?,
            principal_and_opaque_traits: definitions(interfaces)?,
            projection_traits: definitions(projections)?,
        })
    }
}

impl TraitBound {
    fn resolve_in<DB: HirDatabase>(
        annotation: &AstType,
        semantic: &Semantics<'_, DB>,
        vfs: &Vfs,
    ) -> AnyhowResult<Vec<Self>> {
        let mut explicit = Vec::new();
        for bound in annotation
            .syntax()
            .descendants()
            .filter_map(TypeBound::cast)
        {
            if bound.lifetime().is_some() || bound.use_token().is_some() {
                continue;
            }
            let path = bound
                .ty()
                .and_then(|ty| PathType::cast(ty.syntax().clone()))
                .and_then(|ty| ty.path())
                .context("Unsupported explicit trait bound syntax")?;
            let trait_ = semantic
                .resolve_trait(&path)
                .context("Unresolved explicit trait bound")?;
            explicit.push(Self {
                definition: Definition::resolve(ModuleDef::Trait(trait_), semantic.db, vfs)?,
                relaxed: bound.question_mark_token().is_some(),
            });
        }
        explicit.sort_unstable();
        explicit.dedup();
        Ok(explicit)
    }
}

impl Definition {
    /// Preserve the defining crate even when the Cargo dependency is renamed by its consumer.
    fn resolve(definition: ModuleDef, database: &dyn HirDatabase, vfs: &Vfs) -> AnyhowResult<Self> {
        if let Some(associated) = definition.as_assoc_item(database) {
            let (_, owner) = MethodOwner::resolve(associated, database, vfs)?;
            return owner.member(definition, database);
        }
        if let ModuleDef::EnumVariant(variant) = definition {
            return Self::resolve(variant.parent_enum(database).into(), database, vfs)?
                .member(definition, database);
        }
        if let ModuleDef::Module(module) = definition {
            if module.parent(database).is_none() {
                let krate = module.krate(database);
                return Ok(Self {
                    crate_root: vfs.file_path(krate.root_file(database)).to_string(),
                    definition: "crate".into(),
                });
            }
        }
        let module = definition
            .module(database)
            .context("Definition has no named module")?;
        let krate = module.krate(database);
        Ok(Self {
            crate_root: vfs.file_path(krate.root_file(database)).to_string(),
            definition: definition
                .canonical_path(database, krate.edition(database))
                .context("Definition has no canonical module path")?,
        })
    }

    fn member(mut self, member: ModuleDef, database: &dyn HirDatabase) -> AnyhowResult<Self> {
        let edition = member
            .module(database)
            .context("Associated item has no implementation module")?
            .krate(database)
            .edition(database);
        let name = member
            .name(database)
            .context("Associated item has no name")?;
        self.definition = format!("{}::{}", self.definition, name.display(database, edition));
        Ok(self)
    }
}

impl MethodOwner {
    /// Resolve the declaring trait or the type of an inherent implementation.
    fn resolve(
        item: AssocItem,
        database: &dyn HirDatabase,
        vfs: &Vfs,
    ) -> AnyhowResult<(Self, Definition)> {
        match item.container(database) {
            AssocItemContainer::Trait(trait_) => Ok((
                Self::Trait,
                Definition::resolve(trait_.into(), database, vfs)?,
            )),
            AssocItemContainer::Impl(implementation) => {
                if let Some(trait_) = implementation.trait_(database) {
                    return Ok((
                        Self::Trait,
                        Definition::resolve(trait_.into(), database, vfs)?,
                    ));
                }
                let owner = implementation.self_ty(database);
                if let Some(nominal) = owner.as_adt() {
                    return Ok((
                        Self::Inherent,
                        Definition::resolve(nominal.into(), database, vfs)?,
                    ));
                }
                let krate = implementation.module(database).krate(database);
                ensure!(
                    krate.is_builtin(database) && !owner.contains_unknown(),
                    "Inherent item lacks a resolved nominal or standard-library owner"
                );
                Ok((
                    Self::Inherent,
                    Definition {
                        crate_root: vfs.file_path(krate.root_file(database)).to_string(),
                        definition: owner
                            .display(database, krate.to_display_target(database))
                            .to_string(),
                    },
                ))
            }
        }
    }
}

/// Report an unsupported path through the process error channel.
fn absolute_path(path: &Path) -> AnyhowResult<AbsPathBuf> {
    let value = path
        .to_str()
        .context("Semantic tools require UTF-8 paths")?;
    AbsPathBuf::try_from(value)
        .map_err(|_| anyhow::anyhow!("Expected an absolute path {}", path.display()))
}
