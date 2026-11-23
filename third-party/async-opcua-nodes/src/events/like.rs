//! Case-sensitive Part4 Like matching uses bounded native metadata and Unicode scalar positions.

use opcua_types::{admission::buffer::StagedVec, Context, EncodingResult, Error, StatusCode};

#[derive(Clone, Copy)]
enum Token {
    Literal(char),
    One,
    Many,
    Class {
        start: usize,
        end: usize,
        negative: bool,
    },
}

/// Match one admitted input/pattern pair without invoking an opaque regex compiler.
pub(super) fn matches(text: &str, pattern: &str, ctx: &Context<'_>) -> EncodingResult<bool> {
    if text.len() > ctx.options().max_string_length
        || pattern.len() > ctx.options().max_string_length
    {
        return Err(Error::new(
            StatusCode::BadEncodingLimitsExceeded,
            "Like input exceeds the original string limit",
        ));
    }
    if pattern.is_empty() {
        return Ok(text.is_empty());
    }
    if !pattern
        .bytes()
        .any(|byte| matches!(byte, b'%' | b'_' | b'\\' | b'['))
    {
        return Ok(text == pattern);
    }
    if pattern.bytes().all(|byte| byte == b'%') {
        return Ok(true);
    }
    let scope = ctx.allocation_scope()?;
    let mut tokens = StagedVec::new(&scope, pattern.len())?;
    let mut input = pattern.char_indices().peekable();
    while let Some((_, character)) = input.next() {
        let token = match character {
            '%' => {
                if matches!(tokens.as_slice().last(), Some(Token::Many)) {
                    continue;
                }
                Token::Many
            }
            '_' => Token::One,
            '\\' => match input.next() {
                Some((_, character)) => Token::Literal(character),
                None => return Ok(false),
            },
            '[' => {
                let negative = input.peek().is_some_and(|(_, character)| *character == '^');
                if negative {
                    let _ = input.next();
                }
                let start = input
                    .peek()
                    .map_or(pattern.len(), |(position, _)| *position);
                let mut closing = None;
                while let Some((position, character)) = input.next() {
                    match character {
                        '\\' => {
                            if input.next().is_none() {
                                return Ok(false);
                            }
                        }
                        ']' => {
                            closing = Some(position);
                            break;
                        }
                        _ => {}
                    }
                }
                let Some(end) = closing else {
                    return Ok(false);
                };
                let Some(class) = pattern.get(start..end) else {
                    return Err(Error::new(
                        StatusCode::BadInternalError,
                        "Like class is outside its original pattern",
                    ));
                };
                if class.is_empty() || class_ranges(class, |_, _| {}).is_none() {
                    return Ok(false);
                }
                Token::Class {
                    start,
                    end,
                    negative,
                }
            }
            character => Token::Literal(character),
        };
        tokens.push_with(|| Ok(token))?;
    }
    let tokens = tokens.as_slice();
    let width = tokens.len().checked_add(1).ok_or_else(|| {
        Error::new(
            StatusCode::BadEncodingLimitsExceeded,
            "Like state width overflow",
        )
    })?;
    // Scratch values are fixed-size; both vectors retire before this exact original scope.
    let scratch = ctx.allocation_scope()?;
    scratch.reserve_array::<bool>(width)?;
    scratch.reserve_array::<bool>(width)?;
    let mut current = Vec::new();
    current.try_reserve_exact(width).map_err(|_| {
        Error::new(
            StatusCode::BadOutOfMemory,
            "Cannot allocate admitted Like states",
        )
    })?;
    current.resize(width, false);
    let mut next = Vec::new();
    next.try_reserve_exact(width).map_err(|_| {
        Error::new(
            StatusCode::BadOutOfMemory,
            "Cannot allocate admitted Like states",
        )
    })?;
    next.resize(width, false);
    if current.capacity() != width || next.capacity() != width {
        return Err(Error::new(
            StatusCode::BadInternalError,
            "Like state backing differs from admission",
        ));
    }
    current[0] = true;
    epsilon(tokens, &mut current);
    for character in text.chars() {
        next.fill(false);
        for (index, token) in tokens.iter().enumerate() {
            if !current[index] {
                continue;
            }
            match token {
                Token::Many => next[index] = true,
                Token::One => next[index + 1] = true,
                Token::Literal(expected) if *expected == character => next[index + 1] = true,
                Token::Class {
                    start,
                    end,
                    negative,
                } => {
                    let class = pattern.get(*start..*end).ok_or_else(|| {
                        Error::new(
                            StatusCode::BadInternalError,
                            "Validated Like class disappeared",
                        )
                    })?;
                    let mut accepted = false;
                    if class_ranges(class, |first, last| {
                        accepted |= first <= character && character <= last
                    })
                    .is_none()
                    {
                        return Err(Error::new(
                            StatusCode::BadInternalError,
                            "Validated Like class changed syntax",
                        ));
                    }
                    if accepted != *negative {
                        next[index + 1] = true;
                    }
                }
                _ => {}
            }
        }
        epsilon(tokens, &mut next);
        std::mem::swap(&mut current, &mut next);
        if !current.iter().any(|value| *value) {
            return Ok(false);
        }
    }
    Ok(current[tokens.len()])
}

fn epsilon(tokens: &[Token], states: &mut [bool]) {
    for (index, token) in tokens.iter().enumerate() {
        if matches!(token, Token::Many) && states[index] {
            states[index + 1] = true;
        }
    }
}

/// Parse escaped literals and inclusive ranges without copying a character vector.
fn class_ranges(value: &str, mut visit: impl FnMut(char, char)) -> Option<()> {
    let mut values = value.chars().peekable();
    while let Some(first) = literal(&mut values)? {
        if values.peek() == Some(&'-') {
            let mut probe = values.clone();
            let _ = probe.next();
            if let Some(last) = literal(&mut probe)? {
                if first > last {
                    return None;
                }
                visit(first, last);
                values = probe;
                continue;
            }
        }
        visit(first, first);
    }
    Some(())
}

fn literal(values: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<Option<char>> {
    match values.next() {
        Some('\\') => values.next().map(Some),
        value => Some(value),
    }
}
