//! Text-payload bound for the pinned signed device-list JSON decoder.
//!
//! Native typed Serde diagnostics are preserved. This bounds slice-parser scratch
//! and message String/boxed-str growth, not third-party private control layouts
//! or allocator usable sizes. The actual ID Vec is charged separately by Scope.

/// Pinned u8 growth plus old backing; also covers String-to-boxed-str shrink.
fn text_peak(length: usize) -> Option<usize> {
    length.checked_add(length.checked_mul(2)?.max(8))
}

/// Admit parser and diagnostic text before the first typed JSON decode attempt.
pub(super) fn working_bytes(input_bytes: usize) -> Option<usize> {
    // SliceRead's scratch contains at most the input's decoded UTF-8 bytes.
    // Unicode escape reserve(4) is bounded by its at-least-six source bytes.
    let scratch = text_peak(input_bytes)?;
    // Rust str::Debug adds two quotes and at most six bytes per input byte.
    // DEL is valid unescaped JSON, but Debug emits \u{7f}; it reaches this bound.
    let debug = input_bytes.checked_mul(6)?.checked_add(2)?;
    let string = "string ".len().checked_add(debug)?;
    // serde_json 1.0.154 JsonUnexpected uses zmij 1.0.23's 24-byte Buffer.
    // Integer/boolean/null/map/sequence errors use the fixed native spellings.
    let floating = "floating point `"
        .len()
        .checked_add(24)?
        .checked_add("`".len())?;
    let scalar = [
        "integer `-9223372036854775808`".len(),
        "integer `18446744073709551615`".len(),
        "boolean `false`".len(),
        "null".len(),
        "map".len(),
        "sequence".len(),
        floating,
    ]
    .into_iter()
    .max()?;
    // These are the only Expected values for the list and its i32 elements.
    let message = "invalid value: "
        .len()
        .checked_add(string.max(scalar))?
        .checked_add(", expected ".len())?
        .checked_add("a sequence".len().max("i32".len()))?;
    // Scope errors are static, but their native serde Error still formats text.
    let custom = [
        "original JSON allocation admission refused",
        "JSON vector capacity overflow",
        "JSON vector layout overflow",
        "admitted JSON vector allocation failed",
        "JSON vector backing differs from admission",
        "JSON receipt invariant",
    ]
    .into_iter()
    .map(str::len)
    .max()?;
    // Syntax/trailing-data errors use static ErrorCode variants. Native positions
    // are integers inside ErrorImpl; response formatting goes to OutputBuffer.
    // Summing the two independent text peaks is conservative even when they
    // cannot both grow at once. On error this receipt moves to the original Input.
    scratch.checked_add(text_peak(message.max(custom))?)
}
