//! Select named, active Rust items and the exact authored spans for their HIR queries.
use super::{Anchor, Fact, Kind, Request, Span};
use anyhow::{ensure, Context, Result as AnyhowResult};
use proc_macro2::{Ident, Span as TokenSpan};
use std::{collections::BTreeMap, path::PathBuf};
use syn::{
    punctuated::Punctuated,
    spanned::Spanned,
    visit::{self, Visit},
    Arm, Attribute, Block, Expr, ExprCall, ExprMethodCall, File, FnArg, ImplItem, Item, ItemImpl,
    Local, Member, Meta, Pat, Path, Signature, Stmt, Token, Type, UseTree, Visibility,
};

const TOOL: &str = "ng-gateway-xtask/src/main.rs";

/// The role is always a top-level function or an inherent method. A nested item cannot stand in.
struct Routine<'a> {
    signature: &'a Signature,
    body: &'a Block,
}

#[derive(Default)]
struct Uses<'a> {
    calls: Vec<&'a ExprCall>,
    methods: Vec<&'a ExprMethodCall>,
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

/// Ignore expression grouping only when it cannot hide a statement or alter control flow.
fn plain(mut value: &Expr) -> &Expr {
    loop {
        value = match value {
            Expr::Paren(p) if unconditional(&p.attrs) => &p.expr,
            Expr::Group(g) if unconditional(&g.attrs) => &g.expr,
            Expr::Block(b) if b.label.is_none() && unconditional(&b.attrs) => {
                let [Stmt::Expr(tail, None)] = b.block.stmts.as_slice() else {
                    return value;
                };
                tail
            }
            _ => return value,
        };
    }
}

fn path(value: &Expr) -> AnyhowResult<&Path> {
    match plain(value) {
        Expr::Path(p) if p.qself.is_none() && unconditional(&p.attrs) => Ok(&p.path),
        _ => anyhow::bail!("Expected an unconditional path"),
    }
}

/// Only the actual result of the selected arm may furnish a compiler query.
/// A sole immutable binding can forward that result, never an arbitrary expression.
fn outcome(value: &Expr) -> AnyhowResult<(Option<&Local>, &Expr)> {
    let value = plain(value);
    let Expr::Block(b) = value else {
        return Ok((None, value));
    };
    ensure!(
        b.label.is_none() && unconditional(&b.attrs),
        "Conditional or labelled branch"
    );
    let (stmt, prefix) = b.block.stmts.split_last().context("Empty branch")?;
    let local = match prefix {
        [] => None,
        [Stmt::Local(local)] if unconditional(&local.attrs) => Some(local),
        _ => anyhow::bail!("Ambiguous branch result"),
    };
    match stmt {
        Stmt::Expr(tail, None) | Stmt::Expr(tail @ Expr::Return(_), Some(_)) => {
            Ok((local, plain(tail)))
        }
        _ => anyhow::bail!("Discarded branch result"),
    }
}

fn forwarded<'a>(local: Option<&'a Local>, value: &'a Expr) -> AnyhowResult<&'a Expr> {
    let Some(local) = local else {
        return Ok(plain(value));
    };
    let Pat::Ident(name) = &local.pat else {
        anyhow::bail!("Unbound branch result")
    };
    let init = local.init.as_ref().context("Uninitialized result")?;
    ensure!(
        name.mutability.is_none()
            && name.by_ref.is_none()
            && name.subpat.is_none()
            && init.diverge.is_none()
            && path(value)?.is_ident(&name.ident),
        "Branch must preserve its original result"
    );
    Ok(plain(&init.expr))
}

/// Match the routine's actual output, including an explicit return.
fn returned(block: &Block) -> AnyhowResult<&Expr> {
    match block.stmts.as_slice() {
        [Stmt::Expr(Expr::Return(r), _)] if unconditional(&r.attrs) => {
            r.expr.as_deref().context("Empty return")
        }
        [Stmt::Expr(value, None)] => Ok(value),
        _ => anyhow::bail!("Unverified control flow before dispatch"),
    }
}

fn parameter(input: &FnArg) -> AnyhowResult<&Ident> {
    if let FnArg::Typed(arg) = input {
        if let Pat::Ident(name) = arg.pat.as_ref() {
            return Ok(&name.ident);
        }
    }
    anyhow::bail!("Unbound gate input")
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

/// Only a named module import can make a bare arm a variant candidate.
/// Its actual definition is independently resolved by the compiler.
fn imports<'a>(tree: &'a UseTree, ident: &Ident, found: &mut Vec<&'a Ident>) {
    match tree {
        UseTree::Path(p) => imports(&p.tree, ident, found),
        UseTree::Group(g) => {
            for item in &g.items {
                imports(item, ident, found);
            }
        }
        UseTree::Name(n) if n.ident == *ident => found.push(&n.ident),
        UseTree::Rename(r) if r.rename == *ident => found.push(&r.ident),
        _ => {}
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

    /// Inspect only the outer dispatch. Nested closures and dead branches are not candidates.
    fn arm(&mut self, expression: &'a Expr, input: &str, variant: &str) -> AnyhowResult<&'a Arm> {
        let Expr::Match(m) = plain(expression) else {
            anyhow::bail!("Missing {variant} dispatch")
        };
        ensure!(
            unconditional(&m.attrs) && path(&m.expr)?.is_ident(input),
            "Wrong {variant} selector"
        );
        let mut selected = None;
        for arm in &m.arms {
            let owner = match &arm.pat {
                Pat::Path(p) => leaf(&p.path),
                Pat::Struct(p) => leaf(&p.path),
                Pat::TupleStruct(p) => leaf(&p.path),
                Pat::Ident(p)
                    if variant == "System"
                        && p.by_ref.is_none()
                        && p.mutability.is_none()
                        && p.subpat.is_none()
                        && (selected.is_none() || self.named(&p.ident, variant)) =>
                {
                    let mut names = Vec::new();
                    for item in &self.syntax.items {
                        if let Item::Use(u) = item {
                            if unconditional(&u.attrs) {
                                imports(&u.tree, &p.ident, &mut names);
                            }
                        }
                    }
                    let original = unique(names.into_iter(), "Gate variant import")?;
                    if original != variant {
                        // A preceding bare name could otherwise bind every input, or
                        // name a constant equal to System. Require its own HIR proof.
                        ensure!(
                            p.ident != variant && unconditional(&arm.attrs),
                            "Ambiguous Gate variant {original}"
                        );
                        self.at(
                            Kind::Path,
                            p.ident.span(),
                            TOOL,
                            &format!("verify::bindings::Gate::{original}"),
                        );
                        continue;
                    }
                    Some(original)
                }
                _ if selected.is_some() => continue,
                _ => anyhow::bail!("Potentially shadowed {variant} dispatch"),
            };
            if owner.is_some_and(|s| self.named(s, variant)) {
                ensure!(
                    unconditional(&arm.attrs) && selected.replace(arm).is_none(),
                    "Conditional or repeated {variant} dispatch"
                );
            }
        }
        selected.with_context(|| format!("Missing {variant} arm"))
    }

    fn selected_call(&self, value: &'a Expr, symbol: &str) -> AnyhowResult<&'a ExprCall> {
        let Expr::Call(call) = plain(value) else {
            anyhow::bail!("Missing {symbol} call")
        };
        ensure!(
            unconditional(&call.attrs)
                && leaf(path(&call.func)?).is_some_and(|id| self.named(id, symbol)),
            "Wrong or inactive {symbol} call"
        );
        Ok(call)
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
            binding: None,
        });
    }

    fn range(&self, token: TokenSpan) -> Span {
        let range = token.byte_range();
        Span {
            start: self.prefix + range.start,
            end: self.prefix + range.end,
        }
    }

    fn at(&mut self, kind: Kind, token: TokenSpan, root: &str, symbol: &str) {
        self.facts.push(Fact {
            kind,
            root: PathBuf::from(root),
            symbol: symbol.to_owned(),
            span: Some(self.range(token)),
            binding: None,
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

    fn select(&mut self, anchor: Anchor<'static>) -> AnyhowResult<()> {
        const WEB: &str = "ng-gateway-web/src/lib.rs";
        const DOMAIN: &str = "ng-gateway-domain/src/lib.rs";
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
                let gate = self.routine("gate")?;
                let completion = self.selected_call(returned(gate.body)?, "complete_cases")?;
                let selection = unique(completion.args.iter(), "case selection")?;
                let mut inputs = gate.signature.inputs.iter();
                let key = parameter(inputs.next().context("No gate argument")?)?;
                let arm = self.arm(selection, &key.to_string(), "System")?;
                let (local, value) = outcome(&arm.body)?;
                let (local, value) = if matches!(value, Expr::Path(_)) {
                    (None, forwarded(local, value)?)
                } else {
                    (local, value)
                };
                let Expr::Tuple(pair) = value else {
                    anyhow::bail!("Expected a suite and report")
                };
                ensure!(unconditional(&pair.attrs), "Conditional System result");
                let mut fields = pair.elems.iter();
                let (Some(suite), Some(result), None) =
                    (fields.next(), fields.next(), fields.next())
                else {
                    anyhow::bail!("Incomplete System result")
                };
                let suite = path(suite)?;
                let measured = match plain(result) {
                    Expr::Try(checked) if unconditional(&checked.attrs) => {
                        forwarded(local, &checked.expr)?
                    }
                    other => {
                        let Expr::Try(checked) = forwarded(local, other)? else {
                            anyhow::bail!("Unpropagated measurement failure")
                        };
                        ensure!(unconditional(&checked.attrs), "Conditional measurement");
                        &checked.expr
                    }
                };
                let call = self.selected_call(measured, "measure")?;
                ensure!(
                    leaf(suite).is_some_and(|s| self.named(s, "Foundation"))
                        && inputs.len() == 4
                        && call.args.len() == inputs.len(),
                    "Wrong System suite or measurement arguments"
                );
                for (input, actual) in inputs.zip(&call.args) {
                    let expected = parameter(input)?;
                    ensure!(
                        path(actual)?.is_ident(expected),
                        "Replaced System argument {expected}"
                    );
                }
                self.at(
                    Kind::Path,
                    suite.span(),
                    TOOL,
                    "verify::cases::Suite::Foundation",
                );
                self.at(Kind::Call, call.span(), TOOL, "verify::foundation::measure");
                self.at(
                    Kind::Call,
                    completion.span(),
                    TOOL,
                    "verify::system::complete_cases",
                );
                self.at(
                    Kind::Path,
                    arm.pat.span(),
                    TOOL,
                    "verify::bindings::Gate::System",
                );
            }
            Anchor::FoundationDispatch => {
                let routine = self.routine("Check::run")?;
                let arm = self.arm(returned(routine.body)?, "self", "Foundation")?;
                let Pat::Struct(branch) = &arm.pat else {
                    anyhow::bail!("Missing Foundation pattern")
                };
                let field = branch.fields.first().context("Missing recheck binding")?;
                let Pat::Ident(binding) = field.pat.as_ref() else {
                    anyhow::bail!("Unbound recheck argument")
                };
                ensure!(!items.iter().any(|item|matches!(item,Item::Const(value) if value.ident == binding.ident && unconditional(&value.attrs))),
                    "Foundation pattern names a constant, not the caller's recheck value");
                let (local, result) = outcome(&arm.body)?;
                let value = match result {
                    Expr::Return(r) if unconditional(&r.attrs) => {
                        r.expr.as_deref().context("Missing returned value")?
                    }
                    _ => result,
                };
                let call = self.selected_call(forwarded(local, value)?, "run")?;
                let scope = path(call.args.first().context("Missing Foundation scope")?)?;
                ensure!(
                    branch.fields.len() == 1
                        && binding.subpat.is_none()
                        && matches!(&field.member,Member::Named(id) if id=="recheck")
                        && leaf(scope).is_some_and(|id| self.named(id, "Foundation"))
                        && call.args.len() == 2
                        && path(&call.args[1])?.is_ident(&binding.ident),
                    "Foundation must forward its selected scope and recheck argument"
                );
                self.at(Kind::Call, call.span(), TOOL, "verify::qualification::run");
                self.at(
                    Kind::Path,
                    scope.span(),
                    TOOL,
                    "verify::qualification::Scope::Foundation",
                );
                self.facts.push(Fact {
                    kind: Kind::Local,
                    root: PathBuf::from(TOOL),
                    symbol: binding.ident.to_string(),
                    span: Some(self.range(path(&call.args[1])?.span())),
                    binding: Some(self.range(binding.ident.span())),
                });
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
                    "ResolveLocal",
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
    anchors: &[(&'static str, Anchor<'static>)],
) -> AnyhowResult<Vec<Request>> {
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
            binding: None,
        }],
    };
    let mut requests = Vec::with_capacity(1 + anchors.len());
    for &(id, anchor) in anchors {
        parsed
            .select(anchor)
            .with_context(|| format!("Unverified {id}"))?;
        for fact in parsed.facts.drain(1..) {
            fact.register(id, &mut requests)?;
        }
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
    let module = parsed.facts.pop().context("Missing source module")?;
    requests.insert(
        0,
        Request {
            expected: module,
            roles: anchors.iter().map(|(id, _)| *id).collect(),
        },
    );
    Ok(requests)
}
