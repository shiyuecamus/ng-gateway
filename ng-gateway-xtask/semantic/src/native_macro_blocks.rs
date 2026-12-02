//! Observe actual unsafe blocks from a selected macro expansion.

use crate::{Definition, SourceSpan, Span};
use anyhow::{ensure, Context, Result};
use ra_ap_hir::{
    db::HirDatabase, CallableKind, EditionedFileId, HirFileId, PathResolution, Semantics,
};
use ra_ap_syntax::{
    ast::{self, HasArgList},
    AstNode, SyntaxNode, SyntaxToken, TextSize,
};
use ra_ap_vfs::Vfs;
use serde::Serialize;

/// Find the unique active expansion of an authored native macro argument.
pub(super) fn follow_attribute<DB: HirDatabase>(
    authored: &ast::MacroCall,
    semantic: &Semantics<'_, DB>,
) -> Result<(ast::MacroCall, Option<Span>)> {
    if semantic.to_def(authored).is_some() {
        return Ok((authored.clone(), None));
    }
    let attribute = authored
        .syntax()
        .ancestors()
        .filter_map(ast::Item::cast)
        .find(|item| semantic.resolve_attr_macro_call(item).is_some());
    let Some(attribute) = attribute else {
        return Ok((authored.clone(), None));
    };

    let path = authored
        .path()
        .context("Attributed macro has no callee path")?;
    let origin = semantic
        .original_range_opt(path.syntax())
        .context("Attributed macro callee has no original range")?;
    let token = path
        .syntax()
        .last_token()
        .context("Attributed macro callee has no token")?;
    let mut candidates = semantic
        .descend_into_macros_exact_with_file(token)
        .into_iter()
        .filter(|mapped| mapped.file_id.is_macro())
        .filter_map(|mapped| {
            let call = mapped
                .value
                .parent_ancestors()
                .find_map(ast::MacroCall::cast)?;
            let path = call.path()?;
            if path.syntax().last_token().as_ref() != Some(&mapped.value) {
                return None;
            }
            let caller = semantic.original_range_opt(path.syntax())?;
            (caller.file_id == origin.file_id && caller.range == origin.range).then_some(call)
        });
    let call = candidates
        .next()
        .context("No exact macro callee survived the active attribute expansion")?;
    ensure!(
        candidates.next().is_none(),
        "Authored macro callee has multiple active attribute expansion mappings"
    );
    ensure!(
        semantic.to_def(&call).is_some(),
        "Unresolved macro invocation in active attribute expansion"
    );
    Ok((call, Some(attribute.syntax().text_range().into())))
}

#[derive(Serialize)]
pub(super) struct UnsafeBlock {
    span: Span,
    block: Span,
    lowered: bool,
    exact_token_origin: Option<SourceSpan>,
    #[serde(skip_serializing_if = "Option::is_none")]
    generated_template_call: Option<GeneratedTemplateCall>,
}

/// Exact macro-definition token, independently of a caller-authored token origin.
#[derive(Serialize)]
struct GeneratedTemplateCall {
    template_token: SourceSpan,
    callee: Definition,
    mutable_local_argument: String,
}

impl UnsafeBlock {
    pub(super) fn inspect<DB: HirDatabase>(
        node: &SyntaxNode,
        definition: Option<&SourceSpan>,
        semantic: &Semantics<'_, DB>,
        vfs: &Vfs,
    ) -> Option<Self> {
        let block = ast::BlockExpr::cast(node.clone())?;
        let keyword = block.unsafe_token()?;
        // A syntax node alone does not establish that this expression reached
        // the body lowered in the selected Cargo context.
        let expression = ast::Expr::BlockExpr(block);
        let lowered = semantic.type_of_expr(&expression).is_some();
        let exact_token_origin = exact_origin(node, &keyword, semantic, vfs);
        let generated_template_call = (lowered && exact_token_origin.is_none())
            .then(|| generated_template_call(node, &keyword, definition?, semantic, vfs))
            .flatten();
        Some(Self {
            span: keyword.text_range().into(),
            block: node.text_range().into(),
            lowered,
            exact_token_origin,
            generated_template_call,
        })
    }

    /// Only expose whole expansion syntax for small branches with an exact template call.
    pub(super) fn has_template_call(&self) -> bool {
        self.generated_template_call.is_some()
    }
}

fn generated_template_call<DB: HirDatabase>(
    node: &SyntaxNode,
    keyword: &SyntaxToken,
    definition: &SourceSpan,
    semantic: &Semantics<'_, DB>,
    vfs: &Vfs,
) -> Option<GeneratedTemplateCall> {
    let block = ast::BlockExpr::cast(node.clone())?;
    if block.statements().next().is_some() {
        return None;
    }
    let ast::Expr::CallExpr(call) = block.tail_expr()? else {
        return None;
    };
    let CallableKind::Function(callee) = semantic.resolve_expr_as_callable(&call.expr()?)?.kind()
    else {
        return None;
    };
    let arguments = call.arg_list()?;
    let mut values = arguments.args();
    let ast::Expr::RefExpr(argument) = values.next()? else {
        return None;
    };
    if values.next().is_some() || argument.mut_token().is_none() || argument.raw_token().is_some() {
        return None;
    }
    let ast::Expr::PathExpr(argument) = argument.expr()? else {
        return None;
    };
    let path = argument.path()?;
    if !matches!(semantic.resolve_path(&path), Some(PathResolution::Local(_))) {
        return None;
    }
    Some(GeneratedTemplateCall {
        template_token: definition_token(node, keyword, definition, semantic, vfs)?,
        callee: Definition::resolve(callee.into(), semantic.db, vfs).ok()?,
        mutable_local_argument: path.syntax().text().to_string(),
    })
}

fn definition_token<DB: HirDatabase>(
    node: &SyntaxNode,
    keyword: &SyntaxToken,
    definition: &SourceSpan,
    semantic: &Semantics<'_, DB>,
    vfs: &Vfs,
) -> Option<SourceSpan> {
    let id = semantic.hir_file_for(node).macro_file()?;
    let map = id.expansion_span_map(semantic.db);
    let range = keyword.text_range();
    let span = map.span_at(range.start());
    // Check each byte so the match cannot span two origins or fall back to the invocation.
    let one_origin = (u32::from(range.start())..u32::from(range.end()))
        .all(|offset| map.span_at(TextSize::new(offset)) == span);
    if !one_origin {
        return None;
    }
    let file = EditionedFileId::new(
        semantic.db,
        span.anchor.file_id.file_id(),
        span.anchor.file_id.edition(),
    );
    let path = vfs.file_path(file.file_id(semantic.db)).to_string();
    if path != definition.path {
        return None;
    }
    let anchor = HirFileId::from(file)
        .ast_id_map(semantic.db)
        .get_erased(span.anchor.ast_id)
        .text_range()
        .start();
    let template_range = span.range + anchor;
    let template: Span = template_range.into();
    if template.start < definition.span.start || template.end > definition.span.end {
        return None;
    }
    let syntax = semantic.parse_guess_edition(file.file_id(semantic.db));
    let token = syntax
        .syntax()
        .token_at_offset(template_range.start())
        .right_biased()?;
    if token.text_range() != template_range || token.text() != keyword.text() {
        return None;
    }
    Some(SourceSpan {
        path,
        span: template,
    })
}

fn exact_origin<DB: HirDatabase>(
    block: &SyntaxNode,
    keyword: &SyntaxToken,
    semantic: &Semantics<'_, DB>,
    vfs: &Vfs,
) -> Option<SourceSpan> {
    let original = semantic.original_range_opt(block)?;
    let file = original.file_id.file_id(semantic.db);
    let authored = semantic.parse_guess_edition(file);
    let token = authored
        .syntax()
        .token_at_offset(original.range.start())
        .right_biased()?;
    let range = token.text_range();
    if range.start() != original.range.start()
        || range.end() > original.range.end()
        || token.text() != keyword.text()
    {
        return None;
    }
    // Require the exact inverse token mapping. An invocation or block span
    // by itself can be a fallback location for a generated token.
    let expansion = semantic.hir_file_for(block);
    let mapped = semantic
        .descend_into_macros_exact_with_file(token)
        .iter()
        .any(|candidate| {
            candidate.file_id == expansion && candidate.value.text_range() == keyword.text_range()
        });
    mapped.then(|| SourceSpan {
        path: vfs.file_path(file).to_string(),
        span: range.into(),
    })
}
