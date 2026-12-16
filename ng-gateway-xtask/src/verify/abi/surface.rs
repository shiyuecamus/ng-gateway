//! In-process replay of the closed v3 header vocabulary. The producer verifies
//! C semantics with Clang and C11. Replay matches the original declarators and
//! status literals without running a compiler or accepting caller-defined macros.
use super::contract::{compare_type, Contract, Structure};
use anyhow::{ensure, Context, Result as AnyhowResult};
use proc_macro2::{Delimiter, TokenStream, TokenTree};
use std::collections::BTreeSet;
use syn::LitInt;

// v3 uses balanced C declarations composed solely of identifiers, punctuation
// and integer literals. Ignore documentation emitted by the token lexer.
fn tokens(source: TokenStream) -> Vec<TokenTree> {
    let mut input = source.into_iter().peekable();
    let mut out = Vec::new();
    while let Some(token) = input.next() {
        if matches!(&token,TokenTree::Punct(p) if p.as_char()=='#')
            && matches!(input.peek(), Some(TokenTree::Group(g)) if g.delimiter()==Delimiter::Bracket
                && matches!(g.stream().into_iter().next(),Some(TokenTree::Ident(name)) if name=="doc"))
        {
            input.next();
            continue;
        }
        out.push(token);
    }
    out
}

fn statements(body: &[TokenTree]) -> impl Iterator<Item = &[TokenTree]> {
    body.split(|token| matches!(token,TokenTree::Punct(p) if p.as_char()==';'))
        .filter(|s| !s.is_empty())
}

fn spelling(body: &[TokenTree]) -> String {
    body.iter()
        .cloned()
        .collect::<TokenStream>()
        .to_string()
        .split_ascii_whitespace()
        .collect()
}

fn members(record: &Structure, body: TokenStream) -> AnyhowResult<()> {
    let body = tokens(body);
    let mut declarations = statements(&body);
    for field in &record.fields {
        let path = format!("{}.{}", record.name, field.name);
        let declaration = spelling(
            declarations
                .next()
                .with_context(|| format!("Missing {path}"))?,
        );
        let observed = if field.kind.contains("(*)") {
            let named = format!("(*{})", field.name);
            ensure!(
                declaration.contains(&named),
                "Expected {path}, found {declaration}"
            );
            declaration.replacen(&named, "(*)", 1)
        } else {
            let end = declaration.find('[').unwrap_or(declaration.len());
            let name = &declaration[..end];
            let prefix = name.strip_suffix(&field.name).with_context(|| {
                format!(
                    "Expected {path} at offset {}, found {declaration}",
                    field.offset
                )
            })?;
            format!("{prefix}{}", &declaration[end..])
        };
        compare_type(&path, &observed, &field.kind)?;
    }
    ensure!(
        declarations.next().is_none(),
        "Additional field in {}",
        record.name
    );
    Ok(())
}

fn entry(body: TokenStream, contract: &Contract) -> AnyhowResult<()> {
    let mut items = tokens(body);
    let index = items
        .iter()
        .position(
            |token| matches!(token,TokenTree::Ident(name) if *name==contract.entry.name.as_str()),
        )
        .context("No plugin entry prototype")?;
    let args = match items.get(index + 1) {
        Some(TokenTree::Group(args)) if args.delimiter() == Delimiter::Parenthesis => {
            tokens(args.stream())
        }
        _ => anyhow::bail!("Invalid plugin entry parameters"),
    };
    let mut types = Vec::new();
    for param in args.split(|t| matches!(t,TokenTree::Punct(p) if p.as_char()==',')) {
        // The public entry takes two named integral parameters.
        ensure!(
            matches!(
                param,
                [TokenTree::Ident(_), TokenTree::Ident(_)] | [TokenTree::Ident(_)]
            ),
            "Invalid entry parameter"
        );
        types.push(param[0].to_string());
    }
    ensure!(
        matches!(items.get(index+2),Some(TokenTree::Punct(p)) if p.as_char()==';'),
        "Unterminated entry"
    );
    items.truncate(index);
    let start = items
        .iter()
        .rposition(|t| matches!(t,TokenTree::Ident(id) if id=="endif"))
        .context("Missing C entry guard")?;
    let actual = format!("{}({})", spelling(&items[start + 1..]), types.join(","));
    compare_type(&contract.entry.name, &actual, &contract.entry.prototype)
}

/// The recognized preprocessor directives, declarations and entry point belong
/// specifically to the published header. No general C preprocessing occurs here.
pub(super) fn check(header: &str, contract: &Contract) -> AnyhowResult<()> {
    let body = tokens(
        header
            .parse()
            .map_err(|e| anyhow::anyhow!("Invalid ABI declaration: {e}"))?,
    );
    let mut found = BTreeSet::new();
    let mut statuses = BTreeSet::new();
    let mut entry_seen = false;
    let mut generation = false;
    for (i, token) in body.iter().enumerate() {
        let tail = &body[i + 1..];
        if matches!(token,TokenTree::Punct(p) if p.as_char()=='#') {
            if let [TokenTree::Ident(command), TokenTree::Ident(name), rest @ ..] = tail {
                if command == "define" {
                    let label = name.to_string();
                    ensure!(
                        label.starts_with("NG_") || label == "NgSdkContract_CURRENT",
                        "Unexpected ABI macro {label}"
                    );
                    if label.starts_with("NG_STATUS_") || label == "NG_ABI_MAJOR" {
                        let literal = rest.first().context("Missing C status value")?;
                        let value = syn::parse_str::<LitInt>(&literal.to_string())?
                            .base10_parse::<u32>()?;
                        ensure!(
                            rest.get(1)
                                .is_none_or(|t| t.span().start().line > literal.span().end().line),
                            "Nonliteral C status {label}"
                        );
                        if label == "NG_ABI_MAJOR" {
                            ensure!(
                                !generation && value == u32::from(contract.abi_major),
                                "Wrong C ABI generation"
                            );
                            generation = true;
                        } else {
                            let expected = contract
                                .status
                                .get(&label)
                                .with_context(|| format!("Unknown C status {label}"))?;
                            ensure!(
                                statuses.insert(label.clone()) && *expected == value,
                                "{label}: expected {expected}, found {value}"
                            );
                        }
                    }
                }
            }
            continue;
        }
        let TokenTree::Ident(word) = token else {
            continue;
        };
        if word == "typedef" {
            let declaration = statements(tail).next().context("Incomplete C typedef")?;
            if let [TokenTree::Ident(tag), TokenTree::Group(definition), TokenTree::Ident(alias)] =
                declaration
            {
                ensure!(
                    tag == "struct" && definition.delimiter() == Delimiter::Brace,
                    "Unexpected ABI aggregate"
                );
                let name = alias.to_string();
                let record = contract
                    .structures
                    .iter()
                    .find(|r| r.name == name)
                    .with_context(|| format!("Unknown C type {name}"))?;
                ensure!(found.insert(name), "Repeated ABI declaration {alias}");
                members(record, definition.stream())?;
            } else {
                let decl = spelling(declaration);
                let alias = format!("(*{})", contract.entry.alias);
                if decl.contains(&alias) {
                    ensure!(
                        found.insert(contract.entry.alias.clone()),
                        "Repeated C entry type"
                    );
                    compare_type(
                        &contract.entry.alias,
                        &decl.replacen(&alias, "(*)", 1),
                        &contract.entry.pointer,
                    )?;
                } else {
                    let Some(TokenTree::Ident(name)) = declaration.last() else {
                        anyhow::bail!("Unknown ABI alias")
                    };
                    let name = name.to_string();
                    let ty = contract
                        .aliases
                        .get(&name)
                        .with_context(|| format!("Unknown C alias {name}"))?;
                    compare_type(&name, &spelling(&declaration[..declaration.len() - 1]), ty)?;
                    ensure!(found.insert(name), "Repeated ABI alias");
                }
            }
        } else if word == "extern" {
            let [TokenTree::Literal(linkage), TokenTree::Group(group), ..] = tail else {
                anyhow::bail!("Unsupported ABI linkage")
            };
            ensure!(
                !entry_seen
                    && linkage.to_string() == "\"C\""
                    && group.delimiter() == Delimiter::Brace,
                "Wrong C entry linkage"
            );
            entry(group.stream(), contract)?;
            entry_seen = true;
        }
    }
    ensure!(
        generation
            && entry_seen
            && statuses.len() == contract.status.len()
            && found.len() == contract.structures.len() + contract.aliases.len() + 1,
        "Missing approved C declaration or status"
    );
    Ok(())
}
