//! Select named, active Rust items and the exact authored spans for their HIR queries.
use super::{Anchor, Fact, Kind, Span};
use anyhow::{ensure, Context, Result as AnyhowResult};
use proc_macro2::{Ident, Span as TokenSpan};
use std::{collections::BTreeMap, path::PathBuf};
use syn::{
    punctuated::Punctuated,
    spanned::Spanned,
    visit::{self, Visit},
    Attribute, Block, Expr, ExprCall, ExprMatch, ExprMethodCall, File, FnArg, ImplItem, Item,
    ItemImpl, Member, Meta, Pat, Path, Signature, Stmt, Token, Type, UseTree, Visibility,
};

/// The role is always a top-level function or an inherent method. A nested item cannot stand in.
struct Routine<'a> {
    signature: &'a Signature,
    body: &'a Block,
}

#[derive(Default)]
struct Uses<'a> {
    calls: Vec<&'a ExprCall>,
    methods: Vec<&'a ExprMethodCall>,
    matches: Vec<&'a ExprMatch>,
    paths: Vec<&'a Path>,
}

impl<'a> Visit<'a> for Uses<'a> {
    fn visit_item(&mut self, _: &'a Item) {}

    fn visit_expr_call(&mut self, call: &'a ExprCall) {
        if unconditional(&call.attrs) {
            self.calls.push(call);
            visit::visit_expr_call(self, call);
        }
    }

    fn visit_expr_method_call(&mut self, call: &'a ExprMethodCall) {
        if unconditional(&call.attrs) {
            self.methods.push(call);
            visit::visit_expr_method_call(self, call);
        }
    }

    fn visit_expr_match(&mut self, expression: &'a ExprMatch) {
        if unconditional(&expression.attrs) {
            self.matches.push(expression);
            visit::visit_expr_match(self, expression);
        }
    }

    fn visit_path(&mut self, path: &'a Path) {
        self.paths.push(path);
        visit::visit_path(self, path);
    }
}

/// Test-only derives on a production type do not make the type itself conditional.
fn conditional(meta: &Meta) -> bool {
    if !meta.path().is_ident("cfg_attr") {
        return meta.path().is_ident("cfg") || meta.path().is_ident("path");
    }
    let Meta::List(list) = meta else { return true };
    match list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated) {
        Ok(items) => items.iter().skip(1).any(conditional),
        Err(_) => true,
    }
}

fn unconditional(attributes: &[Attribute]) -> bool {
    !attributes.iter().any(|attr| conditional(&attr.meta))
}

fn unique<T>(mut items: impl Iterator<Item = T>, name: &str) -> AnyhowResult<T> {
    let selected = items
        .next()
        .with_context(|| format!("Missing active {name}"))?;
    ensure!(items.next().is_none(), "Ambiguous {name}");
    Ok(selected)
}

fn leaf(path: &Path) -> Option<&Ident> {
    path.segments.last().map(|part| &part.ident)
}

fn self_type(item: &ItemImpl) -> Option<&Ident> {
    let Type::Path(ty) = item.self_ty.as_ref() else {
        return None;
    };
    leaf(&ty.path)
}

fn aliases(tree: &UseTree, names: &mut BTreeMap<String, String>) {
    match tree {
        UseTree::Path(path) => aliases(&path.tree, names),
        UseTree::Rename(rename) => {
            names.insert(rename.rename.to_string(), rename.ident.to_string());
        }
        UseTree::Group(group) => {
            for item in &group.items {
                aliases(item, names);
            }
        }
        UseTree::Name(_) | UseTree::Glob(_) => {}
    }
}

struct Source<'a> {
    syntax: &'a File,
    prefix: usize,
    aliases: BTreeMap<String, String>,
    facts: Vec<Fact>,
}

impl<'a> Source<'a> {
    fn named(&self, ident: &Ident, name: &str) -> bool {
        ident == name
            || self
                .aliases
                .get(&ident.to_string())
                .is_some_and(|original| original == name)
    }

    fn routine(&self, name: &str) -> AnyhowResult<Routine<'a>> {
        if let Some((ty, method)) = name.rsplit_once("::") {
            unique(
                self.syntax
                    .items
                    .iter()
                    .filter_map(|item| {
                        let Item::Impl(block) = item else { return None };
                        (unconditional(&block.attrs)
                            && block.trait_.is_none()
                            && self_type(block).is_some_and(|owner| owner == ty))
                        .then_some(&block.items)
                    })
                    .flatten()
                    .filter_map(|member| {
                        let ImplItem::Fn(f) = member else { return None };
                        (f.sig.ident == method && unconditional(&f.attrs)).then_some(Routine {
                            signature: &f.sig,
                            body: &f.block,
                        })
                    }),
                name,
            )
        } else {
            unique(
                self.syntax.items.iter().filter_map(|item| {
                    let Item::Fn(f) = item else { return None };
                    (f.sig.ident == name && unconditional(&f.attrs)).then_some(Routine {
                        signature: &f.sig,
                        body: &f.block,
                    })
                }),
                name,
            )
        }
    }

    fn uses(&self, name: &str) -> AnyhowResult<Uses<'a>> {
        let routine = self.routine(name)?;
        let mut uses = Uses::default();
        uses.visit_block(routine.body);
        Ok(uses)
    }

    fn declaration(&mut self, kind: Kind, name: &str) {
        let module = &self.facts[0];
        let symbol = if module.symbol.is_empty() {
            name.to_owned()
        } else {
            format!("{}::{name}", module.symbol)
        };
        self.facts.push(Fact {
            kind,
            root: module.root.clone(),
            symbol,
            span: None,
        });
    }

    fn at(&mut self, kind: Kind, token: TokenSpan, root: &str, symbol: &str) {
        let range = token.byte_range();
        self.facts.push(Fact {
            kind,
            root: PathBuf::from(root),
            symbol: symbol.to_owned(),
            span: Some(Span {
                start: self.prefix + range.start,
                end: self.prefix + range.end,
            }),
        });
    }

    fn direct(&self, within: &str, symbol: &str) -> AnyhowResult<&'a ExprCall> {
        let uses = self.uses(within)?;
        let (owner, member) = symbol
            .rsplit_once("::")
            .map_or((None, symbol), |(owner, member)| {
                (owner.rsplit("::").next(), member)
            });
        unique(
            uses.calls.into_iter().filter(|call| {
                let Expr::Path(path) = call.func.as_ref() else {
                    return false;
                };
                let mut names = path.path.segments.iter().rev();
                names.next().is_some_and(|p| self.named(&p.ident, member))
                    && names
                        .next()
                        .is_none_or(|p| owner.is_none_or(|expected| self.named(&p.ident, expected)))
            }),
            symbol,
        )
    }

    fn implementation(
        &self,
        contract: &str,
        ty: &str,
        methods: &[&str],
    ) -> AnyhowResult<(&'a Path, &'a Path)> {
        unique(self.syntax.items.iter().filter_map(|item|{
            let Item::Impl(block)=item else{return None};
            let (path,_)=block.trait_.as_ref()?;
            let Type::Path(ty_path)=block.self_ty.as_ref() else{return None};
            (unconditional(&block.attrs)
                && leaf(path).is_some_and(|name|self.named(name,contract))
                && leaf(&ty_path.path).is_some_and(|name|self.named(name,ty))
                && methods.iter().all(|&method|block.items.iter().any(|it|matches!(it,
                    ImplItem::Fn(f) if f.sig.ident==method && unconditional(&f.attrs)&& !f.block.stmts.is_empty()))))
                .then_some((path,&ty_path.path))
        }),contract)
    }

    fn path_in(&self, uses: Uses<'a>, symbol: &str) -> AnyhowResult<&'a Path> {
        unique(
            uses.paths
                .into_iter()
                .filter(|path| leaf(path).is_some_and(|id| self.named(id, symbol))),
            symbol,
        )
    }

    fn select(&mut self, anchor: Anchor) -> AnyhowResult<()> {
        const WEB: &str = "ng-gateway-web/src/lib.rs";
        const DOMAIN: &str = "ng-gateway-domain/src/lib.rs";
        const TOOL: &str = "ng-gateway-xtask/src/main.rs";
        let items = &self.syntax.items;
        match anchor {
            Anchor::PublicEnum(name) => {
                unique(items.iter().filter(|item|matches!(item,Item::Enum(e)
                    if e.ident==name && unconditional(&e.attrs)&&matches!(e.vis,Visibility::Public(_)))),name)?;
                self.declaration(Kind::Type, name);
            }
            Anchor::PublicStruct(name) | Anchor::CrateStruct(name) => {
                unique(items.iter().filter(|item|matches!(item,Item::Struct(s)
                    if s.ident==name && unconditional(&s.attrs) && match (&s.vis,anchor){
                        (Visibility::Public(_),Anchor::PublicStruct(_))=>true,
                        (Visibility::Restricted(v),Anchor::CrateStruct(_))=>v.path.is_ident("crate"),
                        _=>false
                    })),name)?;
                self.declaration(Kind::Type, name);
            }
            Anchor::Module(name) => {
                unique(items.iter().filter(|item|matches!(item,Item::Mod(m)
                    if m.ident==name && m.content.is_none()&& unconditional(&m.attrs)&&matches!(m.vis,Visibility::Public(_)))),name)?;
                self.declaration(Kind::Type, name);
            }
            Anchor::Function(name) | Anchor::AsyncFunction(name) => {
                let routine = self.routine(name)?;
                ensure!(
                    routine.signature.asyncness.is_some()
                        == matches!(anchor, Anchor::AsyncFunction(_))
                        && !routine.body.stmts.is_empty(),
                    "Wrong function signature or body for {name}"
                );
                if let Some((owner, _)) = name.split_once("::") {
                    self.declaration(Kind::Type, owner);
                } else {
                    self.declaration(Kind::Value, name);
                }
            }
            Anchor::ControlDrop => {
                let (contract, _) = self.implementation("Drop", "ActiveControl", &["drop"])?;
                self.declaration(Kind::Type, "ActiveControl");
                self.at(
                    Kind::Path,
                    contract.span(),
                    "core/src/lib.rs",
                    "ops::drop::Drop",
                );
            }
            Anchor::RolePage => {
                let (contract, ty) = self.implementation(
                    "Parameters",
                    "RolePageRequest",
                    &["text_peak", "retained_bytes"],
                )?;
                self.at(
                    Kind::Path,
                    contract.span(),
                    WEB,
                    "extractors::query::Parameters",
                );
                self.at(
                    Kind::Path,
                    ty.span(),
                    "ng-gateway-contracts/src/lib.rs",
                    "management::role::RolePageRequest",
                );
            }
            Anchor::RecoveryStore => {
                let (contract, _) = self.implementation(
                    "ControlRecoveryStore",
                    "SqliteControlRecovery",
                    &["recover_after_restart"],
                )?;
                self.at(
                    Kind::Path,
                    contract.span(),
                    DOMAIN,
                    "ports::control_recovery::ControlRecoveryStore",
                );
                self.declaration(Kind::Type, "SqliteControlRecovery");
            }
            Anchor::Call {
                within,
                root,
                symbol,
            } => {
                let call = self.direct(within, symbol)?;
                self.at(Kind::Call, call.span(), root, symbol);
            }
            Anchor::Method {
                within,
                root,
                symbol,
            } => {
                let (_, name) = symbol.rsplit_once("::").context("Unscoped method")?;
                let call = unique(
                    self.uses(within)?
                        .methods
                        .into_iter()
                        .filter(|c| c.method == name),
                    symbol,
                )?;
                self.at(Kind::Method, call.span(), root, symbol);
            }
            Anchor::ValueCodec => {
                let function = self.routine("ValueCodec::logical_to_wire_value")?;
                let Some(FnArg::Typed(input)) = function.signature.inputs.first() else {
                    anyhow::bail!("Missing codec input")
                };
                let Type::Reference(reference) = input.ty.as_ref() else {
                    anyhow::bail!("Missing borrowed value")
                };
                let Type::Path(value) = reference.elem.as_ref() else {
                    anyhow::bail!("Missing codec value type")
                };
                let mut uses = Uses::default();
                uses.visit_block(function.body);
                let validation = unique(
                    uses.methods
                        .into_iter()
                        .filter(|c| c.method == "validate_datatype"),
                    "value validation",
                )?;
                self.at(
                    Kind::Path,
                    value.path.span(),
                    "ng-gateway-models/src/lib.rs",
                    "value::NGValue",
                );
                self.at(
                    Kind::Method,
                    validation.span(),
                    "ng-gateway-models/src/lib.rs",
                    "value::NGValue::validate_datatype",
                );
            }
            Anchor::SubmitResponse => {
                let function = self.routine("submit_response")?;
                let mut uses = Uses::default();
                uses.visit_return_type(&function.signature.output);
                let response = self.path_in(uses, "ControlOperationResponse")?;
                let call = self.direct("submit_response", "ControlOperationResponse")?;
                let symbol = "api::boot::control::projection::ControlOperationResponse";
                self.at(Kind::Path, response.span(), WEB, symbol);
                self.at(Kind::Path, call.func.span(), WEB, symbol);
            }
            Anchor::Details => {
                let mut arguments = Uses::default();
                arguments.visit_signature(self.routine("details")?.signature);
                let state = self.path_in(arguments, "ManagementServices")?;
                self.at(Kind::Path, state.span(), WEB, "ManagementServices");
                let call = unique(
                    self.uses("details")?
                        .methods
                        .into_iter()
                        .filter(|c| c.method == "control_operation"),
                    "control details query",
                )?;
                self.at(
                    Kind::Method,
                    call.span(),
                    DOMAIN,
                    "ports::control_operations::ControlOperations::control_operation",
                );
            }
            Anchor::HostBuild => {
                let call=unique(self.uses("main")?.methods.into_iter().filter(|c| c.method=="parse"
                    && matches!(c.receiver.as_ref(),Expr::Path(p) if leaf(&p.path).is_some_and(|n|self.named(n,"SDK_BUILD_ID")))),"host build input")?;
                let mut types = Uses::default();
                types.visit_angle_bracketed_generic_arguments(
                    call.turbofish
                        .as_ref()
                        .context("Missing host fingerprint type")?,
                );
                let fingerprint = self.path_in(types, "HostBuildFingerprint")?;
                self.at(
                    Kind::Path,
                    call.receiver.span(),
                    "ng-gateway-sdk/src/lib.rs",
                    "sdk::SDK_BUILD_ID",
                );
                self.at(
                    Kind::Path,
                    fingerprint.span(),
                    DOMAIN,
                    "lifecycle::host_build::HostBuildFingerprint",
                );
            }
            Anchor::SystemDispatch => {
                let arm = unique(
                    self.uses("gate")?
                        .matches
                        .into_iter()
                        .filter(
                            |m| matches!(m.expr.as_ref(),Expr::Path(p) if p.path.is_ident("gate")),
                        )
                        .flat_map(|m| &m.arms)
                        .filter(|arm| {
                            unconditional(&arm.attrs)
                                && matches!(&arm.pat,
                            Pat::Path(p) if leaf(&p.path).is_some_and(|s|s=="System"))
                        }),
                    "System gate dispatch",
                )?;
                let Expr::Tuple(pair) = arm.body.as_ref() else {
                    anyhow::bail!("Missing system gate suite and measurement")
                };
                let mut fields = pair.elems.iter();
                let (Some(Expr::Path(suite)), Some(Expr::Try(result)), None) =
                    (fields.next(), fields.next(), fields.next())
                else {
                    anyhow::bail!("Expected a fallible foundation measurement")
                };
                let Expr::Call(call) = result.expr.as_ref() else {
                    anyhow::bail!("Missing foundation measurement call")
                };
                ensure!(
                    leaf(&suite.path).is_some_and(|s| self.named(s, "Foundation"))
                        && matches!(call.func.as_ref(),Expr::Path(p) if leaf(&p.path).is_some_and(|s|self.named(s,"measure"))),
                    "Wrong system gate dispatch"
                );
                self.at(
                    Kind::Path,
                    suite.path.span(),
                    TOOL,
                    "verify::cases::Suite::Foundation",
                );
                self.at(Kind::Call, call.span(), TOOL, "verify::foundation::measure");
            }
            Anchor::FoundationDispatch => {
                let arm = unique(
                    self.uses("Check::run")?
                        .matches
                        .into_iter()
                        .filter(
                            |m| matches!(m.expr.as_ref(),Expr::Path(p) if p.path.is_ident("self")),
                        )
                        .flat_map(|m| &m.arms)
                        .filter(|arm| {
                            unconditional(&arm.attrs)
                                && matches!(&arm.pat,
                        Pat::Struct(p) if leaf(&p.path).is_some_and(|s|s=="Foundation"))
                        }),
                    "Foundation dispatch",
                )?;
                let Pat::Struct(branch) = &arm.pat else {
                    anyhow::bail!("Missing Foundation pattern")
                };
                let Some(field) = branch.fields.first() else {
                    anyhow::bail!("Missing recheck binding")
                };
                let Pat::Ident(binding) = field.pat.as_ref() else {
                    anyhow::bail!("Unbound recheck argument")
                };
                let mut body = arm.body.as_ref();
                if let Expr::Block(block) = body {
                    let [Stmt::Expr(value, None)] = block.block.stmts.as_slice() else {
                        anyhow::bail!("Expected Foundation result")
                    };
                    body = value;
                }
                let Expr::Call(call) = body else {
                    anyhow::bail!("Missing Foundation invocation")
                };
                ensure!(
                    matches!(&field.member,Member::Named(id) if id=="recheck")
                        && call.args.len() == 2
                        && matches!(call.func.as_ref(),Expr::Path(p) if leaf(&p.path).is_some_and(|i|self.named(i,"run")))
                        && matches!(call.args.first(),Some(Expr::Path(p)) if leaf(&p.path).is_some_and(|i|self.named(i,"Foundation")))
                        && matches!(call.args.last(),Some(Expr::Path(p)) if p.path.is_ident(&binding.ident)),
                    "Foundation must forward its selected scope and recheck argument"
                );
                self.at(Kind::Call, call.span(), TOOL, "verify::qualification::run");
                self.at(
                    Kind::Path,
                    call.args
                        .first()
                        .context("Missing Foundation scope")?
                        .span(),
                    TOOL,
                    "verify::qualification::Scope::Foundation",
                );
            }
            Anchor::AnalyzerQuery => {
                let definition = unique(
                    items.iter().filter_map(|item| match item {
                        Item::Enum(e) if e.ident == "Query" && unconditional(&e.attrs) => Some(e),
                        _ => None,
                    }),
                    "analyzer Query",
                )?;
                for name in [
                    "ResolveModuleBinding",
                    "ModuleContexts",
                    "ResolvePath",
                    "ResolveMethod",
                    "ResolveCall",
                    "InspectFunctionBody",
                ] {
                    ensure!(
                        definition
                            .variants
                            .iter()
                            .any(|variant| variant.ident == name && unconditional(&variant.attrs)),
                        "Missing analyzer query {name}"
                    );
                }
            }
            Anchor::Profiles => {
                let raw = unique(
                    items.iter().filter_map(|item| match item {
                        Item::Const(c) if c.ident == "SELECTIONS" && unconditional(&c.attrs) => {
                            Some(c)
                        }
                        _ => None,
                    }),
                    "profile selection",
                )?;
                let Expr::Array(array) = raw.expr.as_ref() else {
                    anyhow::bail!("Missing explicit profiles")
                };
                let expected = ["Workspace", "AllFeatures", "BenchModbus", "BenchOpcua"];
                ensure!(array.elems.len()==expected.len() && array.elems.iter().zip(expected).all(|(e,name)|
                    matches!(e,Expr::Path(p) if leaf(&p.path).is_some_and(|s|self.named(s,name)))),"Wrong registered Clippy profile");
                self.declaration(Kind::Value, "SELECTIONS");
            }
            Anchor::Workflow => anyhow::bail!("Expected a workflow, not Rust"),
        }
        Ok(())
    }
}

pub(super) fn select(
    file: &str,
    text: &str,
    anchors: &[(&str, Anchor)],
) -> AnyhowResult<Vec<Fact>> {
    let syntax = syn::parse_file(text)?;
    let mut names = BTreeMap::new();
    for item in &syntax.items {
        if let Item::Use(import) = item {
            if unconditional(&import.attrs) {
                aliases(&import.tree, &mut names);
            }
        }
    }
    let (package, relative) = file.split_once("/src/").context("No Cargo source root")?;
    let root = match package {
        "ng-gateway-bin" | "ng-gateway-xtask" | "ng-gateway-xtask/semantic" => "main.rs",
        _ => "lib.rs",
    };
    let module = if relative == root {
        String::new()
    } else {
        relative
            .strip_suffix("/mod.rs")
            .or_else(|| relative.strip_suffix(".rs"))
            .context("Unknown Rust module path")?
            .replace('/', "::")
    };
    let mut parsed = Source {
        syntax: &syntax,
        prefix: usize::from(text.starts_with('\u{feff}')) * 3
            + syntax.shebang.as_ref().map_or(0, String::len),
        aliases: names,
        facts: vec![Fact {
            kind: Kind::Module,
            root: PathBuf::from(package).join("src").join(root),
            symbol: module,
            span: None,
        }],
    };
    for &(id, anchor) in anchors {
        parsed
            .select(anchor)
            .with_context(|| format!("Unverified {id}"))?;
    }
    // The additional analyzer workspace only admits crate-use-site requests. Its real
    // executable must also answer every selected query from the product workspace.
    if package == "ng-gateway-xtask/semantic" {
        ensure!(
            matches!(anchors, [(_, Anchor::AnalyzerQuery)]),
            "Unexpected nested analysis target"
        );
        return Ok(Vec::new());
    }
    Ok(parsed.facts)
}
