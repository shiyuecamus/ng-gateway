//! Compile only the user expression under the gateway's jq policy. Library
//! definitions have a separate dependency list and never grant user permissions.
use super::{MappingError, MappingLimits};
use jaq_core::{
    data::JustLut,
    load::{
        lex::{StrPart, Tok, Token},
        parse::{BinaryOp, Def, Term},
        Arena, File, Lexer, Loader, Parser,
    },
    native,
    ops::Math,
    path::{Opt, Part},
    Compiler, Error, Filter, ValR,
};
use jaq_json::{Num, Val};
use std::mem;

#[cfg(test)]
mod tests;

/// User-callable functions. Arity matters because some overloads accept generators.
fn callable(name: &str, arity: usize) -> bool {
    matches!(
        (name, arity),
        (
            "true"
                | "false"
                | "null"
                | "empty"
                | "not"
                | "length"
                | "keys"
                | "min"
                | "max"
                | "add"
                | "tostring"
                | "tonumber"
                | "round"
                | "floor"
                | "ceil",
            0
        ) | ("join" | "select", 1)
            | ("first" | "last" | "any" | "all", 0 | 1)
    )
}

/// Private dependencies of keys, min/max, add and the boolean reductions.
fn linked(name: &str, arity: usize) -> bool {
    callable(name, arity)
        || matches!(
            (name, arity),
            ("sort" | "keys_unsorted", 0)
                | (
                    "min_by" | "max_by" | "min_by_or_empty" | "max_by_or_empty" | "add" | "isempty",
                    1
                )
                | ("any" | "all", 2)
        )
}

/// Round floating-point inputs without sending an exact integer through f64.
/// The integer result has a single zero, including when rounding negative zero.
fn round_number(value: Val, operation: fn(f64) -> f64) -> ValR<Val> {
    let input = match value {
        Val::Num(Num::Int(_) | Num::BigInt(_)) => return Ok(value),
        Val::Num(Num::Dec(text)) => text
            .parse::<f64>()
            .map_err(|_| Error::str("invalid decimal for rounding"))?,
        Val::Num(Num::Float(number)) => number,
        other => return Err(Error::typ(other, "number")),
    };
    let rounded = operation(input);
    if !rounded.is_finite() {
        return Err(Error::str("rounding requires a finite number"));
    }
    // i64::MAX as f64 rounds up to 2^63. An inclusive upper bound would
    // silently saturate 2^63 to i64::MAX on conversion.
    let integer = if (i64::MIN as f64..9_223_372_036_854_775_808.0_f64).contains(&rounded) {
        Num::from_integral(rounded as i64)
    } else {
        Num::from_str_radix(&format!("{rounded:.0}"), 10)
            .ok_or_else(|| Error::str("invalid rounded integer"))?
    };
    Ok(Val::Num(integer))
}

/// Parse once, validate the entire user AST, then compile that exact tree.
/// Only the fixed entry name is parsed by the module loader.
pub(super) fn compile<'s>(
    expr: &'s str,
    limits: &MappingLimits,
) -> Result<Filter<JustLut<Val>>, MappingError> {
    if expr.len() > limits.max_expression_bytes {
        return Err(MappingError::Limit("jq expression bytes"));
    }
    check_nesting(expr, limits.max_depth)?;
    let mut policy = Policy {
        expr,
        limits,
        nodes: 0,
    };
    let tokens = Lexer::new(expr)
        .lex()
        .map_err(|_| policy.invalid("invalid jq token"))?;
    check_recursion(&tokens, limits.max_depth, false)?;
    let mut body = Parser::new(&tokens)
        .parse(|p| p.term())
        .map_err(|_| policy.invalid("invalid jq expression"))?;
    policy.visit(&mut body, 1)?;

    let entry = Def {
        name: "gateway_rule",
        args: Vec::new(),
        body,
    };
    let mut defs: Vec<Def<&'s str>> = jaq_core::defs()
        .chain(jaq_std::defs())
        .chain(jaq_json::defs())
        .filter(|def| linked(def.name, def.args.len()))
        .collect();
    defs.push(entry);
    let arena = Arena::default();
    let modules = Loader::new(defs)
        .load(
            &arena,
            File {
                code: "gateway_rule",
                path: (),
            },
        )
        .map_err(|_| policy.invalid("failed to load jq entry"))?;

    // Val's general multiplication also repeats strings. Numeric scaling must
    // never silently become an allocation controlled by a dynamic operand.
    let multiply =
        native::run::<JustLut<Val>>(("!numeric_product", native::v(2), |(mut ctx, _)| {
            let rhs = ctx.pop_var();
            let lhs = ctx.pop_var();
            native::bome(match (lhs, rhs) {
                (Val::Num(x), Val::Num(y)) => Ok(Val::Num(x * y)),
                _ => Err(Error::str("multiplication requires numbers")),
            })
        }));
    let rounding = [
        native::run::<JustLut<Val>>(("round", native::v(0), |(_, input)| {
            native::bome(round_number(input, f64::round))
        })),
        native::run::<JustLut<Val>>(("floor", native::v(0), |(_, input)| {
            native::bome(round_number(input, f64::floor))
        })),
        native::run::<JustLut<Val>>(("ceil", native::v(0), |(_, input)| {
            native::bome(round_number(input, f64::ceil))
        })),
    ];
    let std_funs =
        jaq_std::base_funs().filter(|(name, _, _)| !matches!(*name, "round" | "floor" | "ceil"));
    let funs = jaq_core::funs()
        .chain(std_funs)
        .chain(jaq_json::funs())
        .filter(|(name, args, _)| linked(name, args.len()))
        .chain([multiply])
        .chain(rounding)
        .map(|(name, args, fun)| (name as &'s str, args, fun));
    Compiler::default()
        .with_funs(funs)
        .compile(modules)
        .map_err(|_| policy.invalid("could not resolve jq filter"))
}

/// The library lexer recurses into blocks and interpolations before it
/// returns tokens. Bound that stack first. All language checks use the AST.
fn check_nesting(expr: &str, max_depth: usize) -> Result<(), MappingError> {
    let mut stack = Vec::new();
    let mut chars = expr.chars();
    while let Some(c) = chars.next() {
        if stack.last() == Some(&'"') {
            match c {
                '"' => {
                    stack.pop();
                }
                '\\' if chars.next() == Some('(') => stack.push(')'),
                _ => {}
            }
        } else {
            match c {
                // jaq continues comments across a newline preceded by an
                // odd number of backslashes, including with CRLF.
                '#' => loop {
                    let Some((line, rest)) = chars.as_str().split_once('\n') else {
                        return Ok(());
                    };
                    chars = rest.chars();
                    let line = line.strip_suffix('\r').unwrap_or(line);
                    if line
                        .bytes()
                        .rev()
                        .take_while(|b| *b == b'\\')
                        .count()
                        .is_multiple_of(2)
                    {
                        break;
                    }
                },
                '"' => stack.push('"'),
                '(' => stack.push(')'),
                '[' => stack.push(']'),
                '{' => stack.push('}'),
                ')' | ']' | '}' if stack.last() == Some(&c) => {
                    stack.pop();
                }
                _ => {}
            }
        }
        if stack.len() > max_depth {
            return Err(MappingError::Limit("jq lexical depth"));
        }
    }
    Ok(())
}

/// Guard unparenthesised recursive parser calls and operator chains before
/// jaq builds an AST whose recursive construction or drop could exhaust the stack.
fn check_recursion(
    tokens: &[Token<&str>],
    budget: usize,
    in_object: bool,
) -> Result<(), MappingError> {
    let mut remaining = budget;
    let mut field_start = in_object;
    let mut conditionals = 0usize;
    for Token(text, kind) in tokens {
        // jaq parses object fields independently. A comma inside an unclosed
        // conditional still belongs to its expression, not to the field list.
        if in_object && *text == "," && conditionals == 0 {
            remaining = budget;
            field_start = true;
            continue;
        }
        let key = mem::take(&mut field_start);
        match kind {
            Tok::Block(inner) => check_recursion(inner, remaining, text.starts_with('{'))?,
            Tok::Str(parts) => {
                for part in parts {
                    if let StrPart::Term(token) = part {
                        check_recursion(std::slice::from_ref(token), remaining, false)?;
                    }
                }
            }
            Tok::Word if key => {}
            Tok::Word if *text == "end" => conditionals = conditionals.saturating_sub(1),
            Tok::Sym
                if text.starts_with('.') || matches!(*text, "]" | ")" | "}" | ":" | ";" | "?") => {}
            Tok::Word
                if !matches!(
                    *text,
                    "if" | "try" | "def" | "label" | "reduce" | "foreach" | "and" | "or"
                ) => {}
            Tok::Word | Tok::Sym => {
                if *text == "if" {
                    conditionals += 1;
                }
                remaining = remaining
                    .checked_sub(1)
                    .ok_or(MappingError::Limit("jq parser depth"))?;
            }
            _ => {}
        }
    }
    Ok(())
}

/// An array can consume a stream without making its iteration safe to repeat.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Shape {
    Single,
    Collected,
    Stream,
}

struct Policy<'a> {
    expr: &'a str,
    limits: &'a MappingLimits,
    nodes: usize,
}

impl Policy<'_> {
    fn invalid(&self, reason: &str) -> MappingError {
        MappingError::Compile {
            expr: self.expr.to_owned(),
            error: reason.to_owned(),
        }
    }

    /// Operands, object fields and interpolation parts must not expand
    /// independently into a Cartesian product.
    fn scalar(&mut self, term: &mut Term<&str>, depth: usize) -> Result<Shape, MappingError> {
        let shape = self.visit(term, depth)?;
        if shape == Shape::Stream {
            return Err(self.invalid("a jq stream is not allowed in a scalar position"));
        }
        Ok(shape)
    }

    fn visit(&mut self, term: &mut Term<&str>, depth: usize) -> Result<Shape, MappingError> {
        if depth > self.limits.max_depth {
            return Err(MappingError::Limit("jq AST depth"));
        }
        self.nodes += 1;
        if self.nodes > self.limits.max_value_nodes {
            return Err(MappingError::Limit("jq AST nodes"));
        }
        let next = depth + 1;
        let mut shape = Shape::Single;
        match term {
            Term::Id | Term::Num(_) => {}
            Term::Str(None, parts) => {
                for part in parts {
                    if let StrPart::Term(inner) = part {
                        shape = shape.max(self.scalar(inner, next)?);
                    }
                }
            }
            Term::Neg(inner) => shape = self.scalar(inner, next)?,
            Term::Arr(Some(inner)) => shape = self.visit(inner, next)?.min(Shape::Collected),
            Term::Arr(None) => {}
            Term::Obj(entries) => {
                for (key, value) in entries {
                    shape = shape.max(self.scalar(key, next)?);
                    if let Some(value) = value {
                        shape = shape.max(self.scalar(value, next)?);
                    }
                }
            }
            Term::Path(head, path) => {
                // A field-only path has an implicit identity root. Count its
                // path node and one node per field, just like DirectPath.
                let fields_only = matches!(head.as_ref(), Term::Id)
                    && path.0.iter().all(|part| {
                        matches!(
                            part,
                            (Part::Index(Term::Str(None, parts)), Opt::Essential)
                                if matches!(parts.as_slice(), [StrPart::Str(_)])
                        )
                    });
                let first_level = if fields_only {
                    depth
                } else {
                    shape = self.visit(head, next)?;
                    next
                };
                for (i, (part, _)) in path.0.iter_mut().enumerate() {
                    let level = first_level + i;
                    if level > self.limits.max_depth {
                        return Err(MappingError::Limit("jq path depth"));
                    }
                    match part {
                        Part::Index(index) => shape = shape.max(self.scalar(index, level)?),
                        Part::Range(None, None) => {
                            if shape != Shape::Single {
                                return Err(self.invalid("nested jq iteration is disabled"));
                            }
                            shape = Shape::Stream;
                        }
                        Part::Range(from, to) => {
                            for bound in from.iter_mut().chain(to.iter_mut()) {
                                shape = shape.max(self.scalar(bound, level)?);
                            }
                        }
                    }
                }
            }
            Term::IfThenElse(branches, fallback) => {
                for (condition, value) in branches {
                    shape = shape
                        .max(self.scalar(condition, next)?)
                        .max(self.visit(value, next)?);
                }
                if let Some(value) = fallback {
                    shape = shape.max(self.visit(value, next)?);
                }
            }
            Term::BinOp(left, BinaryOp::Pipe(None), right) => {
                let input = self.visit(left, next)?;
                let output = self.visit(right, next)?;
                if input != Shape::Single && output != Shape::Single {
                    return Err(self.invalid("nested jq iteration is disabled"));
                }
                shape = input.max(output);
            }
            Term::BinOp(left, BinaryOp::Comma, right) => {
                self.visit(left, next)?;
                self.visit(right, next)?;
                shape = Shape::Stream;
            }
            Term::BinOp(left, op, right)
                if matches!(
                    op,
                    BinaryOp::Alt
                        | BinaryOp::Or
                        | BinaryOp::And
                        | BinaryOp::Cmp(_)
                        | BinaryOp::Math(_)
                ) =>
            {
                shape = self.scalar(left, next)?.max(self.scalar(right, next)?);
                if matches!(op, BinaryOp::Math(Math::Mul)) {
                    *term = Term::Call(
                        "!numeric_product",
                        vec![mem::take(left.as_mut()), mem::take(right.as_mut())],
                    );
                }
            }
            Term::Call(name, args) if callable(name, args.len()) => {
                for arg in args {
                    shape = self.visit(arg, next)?;
                    match *name {
                        "join" => self.separator(arg)?,
                        "first" | "last" | "any" | "all" => shape = shape.min(Shape::Collected),
                        _ if shape == Shape::Stream => {
                            return Err(self.invalid("streaming jq predicate is disabled"))
                        }
                        _ => {}
                    }
                }
            }
            _ => return Err(self.invalid("construct or function is not permitted in jq_v1")),
        }
        Ok(shape)
    }

    /// A delimiter is copied for each gap. Admit only a fixed string whose
    /// repeated bytes fit the profile, retaining one-byte delimiters for small budgets.
    fn separator(&self, arg: &Term<&str>) -> Result<(), MappingError> {
        let Term::Str(None, parts) = arg else {
            return Err(self.invalid("join requires a literal string separator"));
        };
        let mut bytes = 0;
        for part in parts {
            bytes += match part {
                StrPart::Str(s) => s.len(),
                StrPart::Char(c) => c.len_utf8(),
                StrPart::Term(_) => {
                    return Err(self.invalid("join requires a literal string separator"))
                }
            };
        }
        let max = self.limits.max_value_bytes / self.limits.max_value_nodes.max(1);
        if bytes > max.max(1) {
            return Err(MappingError::Limit("jq join separator bytes"));
        }
        Ok(())
    }
}
