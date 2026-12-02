//! Parse the Rust expression inputs of selected macro spellings for semantic follow-up.

use super::{Position, Rules};
use proc_macro2::Span;
use serde::Serialize;
use syn::{
    parse::{Parse, ParseStream, Parser},
    punctuated::Punctuated,
    spanned::Spanned,
    visit::{self, Visit},
    Expr, ExprUnsafe, Macro, Pat, Token,
};

#[derive(Serialize)]
pub(super) struct Candidate {
    pub(super) callee: Position,
    pub(super) invocation: Position,
    pub(super) native_item: Option<Position>,
    pub(super) unsafe_keywords: Vec<Position>,
    pub(super) unparsed_inputs: Vec<Position>,
    #[serde(skip)]
    pub(super) module: Vec<String>,
    #[serde(skip)]
    pub(super) module_function: bool,
}

enum Form {
    Expressions(usize),
    Match,
}

impl Form {
    fn for_path(call: &Macro) -> Option<Self> {
        let mut segments = call.path.segments.iter().rev();
        let name = segments.next()?;
        if let Some(root) = segments.next() {
            if !matches!(root.ident.to_string().as_str(), "std" | "core" | "alloc") {
                return None;
            }
        }
        if segments.next().is_some() {
            return None;
        }
        match name.ident.to_string().as_str() {
            "assert" | "debug_assert" | "format" | "format_args" => Some(Self::Expressions(1)),
            "assert_eq" | "assert_ne" | "debug_assert_eq" | "debug_assert_ne" => {
                Some(Self::Expressions(2))
            }
            "matches" => Some(Self::Match),
            _ => None,
        }
    }
}

struct MatchInputs {
    subject: Expr,
    pattern: Pat,
    guard: Option<Expr>,
}

impl Parse for MatchInputs {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let subject = input.parse()?;
        input.parse::<Token![,]>()?;
        let pattern = Pat::parse_multi_with_leading_vert(input)?;
        let guard = if input.peek(Token![if]) {
            input.parse::<Token![if]>()?;
            Some(input.parse()?)
        } else {
            None
        };
        if input.peek(Token![,]) {
            input.parse::<Token![,]>()?;
        }
        Ok(Self {
            subject,
            pattern,
            guard,
        })
    }
}

#[derive(Default)]
struct Inputs {
    unsafe_keywords: Vec<Span>,
    unparsed_inputs: Vec<Span>,
}

impl Inputs {
    fn visit_inputs(&mut self, call: &Macro, form: Form) -> syn::Result<()> {
        match form {
            Form::Expressions(minimum) => {
                let expressions =
                    Punctuated::<Expr, Token![,]>::parse_terminated.parse2(call.tokens.clone())?;
                if expressions.len() < minimum {
                    return Err(syn::Error::new(
                        call.path.span(),
                        "Missing macro expression",
                    ));
                }
                for expression in &expressions {
                    self.visit_expr(expression);
                }
            }
            Form::Match => {
                let inputs: MatchInputs = syn::parse2(call.tokens.clone())?;
                self.visit_expr(&inputs.subject);
                self.visit_pat(&inputs.pattern);
                if let Some(guard) = &inputs.guard {
                    self.visit_expr(guard);
                }
            }
        }
        Ok(())
    }
}

impl<'ast> Visit<'ast> for Inputs {
    fn visit_macro(&mut self, call: &'ast Macro) {
        let Some(form) = Form::for_path(call) else {
            return;
        };
        if self.visit_inputs(call, form).is_err() {
            self.unparsed_inputs.push(call.path.span());
        }
    }

    fn visit_expr_unsafe(&mut self, expression: &'ast ExprUnsafe) {
        self.unsafe_keywords.push(expression.unsafe_token.span);
        visit::visit_expr_unsafe(self, expression);
    }
}

impl Candidate {
    /// Authored candidates retain the outer invocation, even for nested macro inputs.
    pub(super) fn inspect(rules: &Rules<'_>, call: &Macro) -> Option<Self> {
        let form = Form::for_path(call)?;
        let mut inputs = Inputs::default();
        if inputs.visit_inputs(call, form).is_err() {
            inputs.unparsed_inputs.push(call.path.span());
        }
        if inputs.unsafe_keywords.is_empty() && inputs.unparsed_inputs.is_empty() {
            return None;
        }
        Some(Self {
            module: rules.modules.clone(),
            module_function: rules.enclosing_module_function,
            callee: rules.position(call.path.span()),
            invocation: rules.position(call.span()),
            native_item: rules.enclosing_item,
            unsafe_keywords: inputs
                .unsafe_keywords
                .into_iter()
                .map(|site| rules.position(site))
                .collect(),
            unparsed_inputs: inputs
                .unparsed_inputs
                .into_iter()
                .map(|span| rules.position(span))
                .collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::Rules;
    use anyhow::{ensure, Context, Result};
    use syn::visit::Visit;

    #[test]
    fn locates_nested_expression_keywords() -> Result<()> {
        let source = r#"fn example() {
    assert!(matches!(unsafe { first() }, Ok(value) if unsafe { second(value) }));
    ::std::assert_eq!(unsafe { read::<u32, u64>() }, 7);
    let _ = format!("{number}", number = unsafe { last() });
}"#;
        let parsed = syn::parse_file(source)?;
        let mut rules = Rules::default();
        rules.visit_file(&parsed);
        let candidates = rules.native_macro_candidates;
        ensure!(
            candidates.len() == 3,
            "Expected one row per outer invocation"
        );
        let offsets: Vec<_> = candidates
            .iter()
            .flat_map(|candidate| &candidate.unsafe_keywords)
            .map(|site| site.byte_start)
            .collect();
        ensure!(
            offsets
                == source
                    .match_indices("unsafe")
                    .map(|(start, _)| start)
                    .collect::<Vec<_>>(),
            "Expected exact authored keyword coordinates"
        );
        ensure!(
            candidates
                .iter()
                .all(|candidate| candidate.native_item.is_some()
                    && candidate.unparsed_inputs.is_empty()),
            "Expected the enclosing item and fully parsed known grammar"
        );
        Ok(())
    }

    #[test]
    fn distinguishes_spelling_from_resolution() -> Result<()> {
        let source = r#"fn example() {
    let _ = format!("unsafe {{ fake() }}",);
    custom::assert!(unsafe { dropped() });
    macro_rules! assert { ($expression:expr) => { 0 }; }
    assert!(unsafe { shadowed() });
    assert!(slot => unsafe { opaque() });
}"#;
        let parsed = syn::parse_file(source)?;
        let mut rules = Rules::default();
        rules.visit_file(&parsed);
        let candidates = rules.native_macro_candidates;
        ensure!(
            candidates.len() == 2,
            "Only the selected spellings should appear"
        );
        let shadowed = source
            .find("unsafe { shadowed")
            .context("Expected shadow fixture")?;
        ensure!(
            candidates[0].unsafe_keywords.len() == 1
                && candidates[0].unsafe_keywords[0].byte_start == shadowed,
            "Shadowing remains a semantic question"
        );
        ensure!(
            candidates[1].unsafe_keywords.is_empty() && candidates[1].unparsed_inputs.len() == 1,
            "Unsupported syntax must remain visible"
        );
        Ok(())
    }
}
