//! Decode numbered query values and encode wide record counts at the wire boundary.

use ng_gateway_models::query::{PageWindow, PageWindowError};
use serde::{Deserialize, Serializer};
use std::num::IntErrorKind;
use thiserror::Error;

/// Sort direction carried by a management query.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum SortDirection {
    /// Ascending value order.
    Asc,
    /// Descending value order.
    Desc,
}

/// Invalid native query syntax or a request outside the paging contract.
#[derive(Debug, PartialEq, Eq, Error)]
pub enum PageQueryError {
    /// The request does not contain an integer spelling.
    #[error("{}", Self::SYNTAX_MESSAGE)]
    Syntax,
    /// The requested integers are representable only outside the allowed bounds.
    #[error(transparent)]
    Range(#[from] PageWindowError),
}

impl PageQueryError {
    /// Fixed diagnostic for an invalid decimal spelling.
    pub const SYNTAX_MESSAGE: &str = "page and page_size must be decimal integers";
}

/// Apply shared numbered-page semantics to the spellings from a decoded query.
pub(super) fn window(page: Option<&str>, size: Option<&str>) -> Result<PageWindow, PageQueryError> {
    if ![page, size].into_iter().flatten().all(is_decimal) {
        return Err(PageQueryError::Syntax);
    }
    let defaults = PageWindow::default();
    let page = number(page, defaults.page(), PageWindowError::Page)?;
    let size = number(size, defaults.page_size(), PageWindowError::Size)?;
    Ok(PageWindow::new(page, size)?)
}

fn is_decimal(value: &str) -> bool {
    let digits = value.strip_prefix(['+', '-']).unwrap_or(value);
    !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
}

fn number(
    value: Option<&str>,
    default: u32,
    range: PageWindowError,
) -> Result<i128, PageQueryError> {
    let Some(value) = value else {
        return Ok(i128::from(default));
    };
    value.parse::<i128>().map_err(|error| match error.kind() {
        IntErrorKind::PosOverflow | IntErrorKind::NegOverflow => range.into(),
        _ => PageQueryError::Syntax,
    })
}

/// Serialize the full unsigned count without a JSON number conversion.
pub(super) fn serialize_count<S: Serializer>(
    value: &u64,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_str(value)
}
