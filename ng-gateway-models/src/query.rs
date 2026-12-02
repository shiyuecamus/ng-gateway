//! Validated paging values shared by management and persistence.

use thiserror::Error;

/// A semantic paging bound failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[error("{}", self.message())]
pub enum PageWindowError {
    /// The page number has to fit the existing one-based page representation.
    Page,
    /// Each page must hold a positive number of records within the contract limit.
    Size,
    /// The observed number of pages cannot fit the metadata representation.
    PageCount,
}

impl PageWindowError {
    /// Return the fixed diagnostic for this failed bound.
    pub fn message(self) -> &'static str {
        match self {
            Self::Page => "page must be between 1 and 4294967295",
            Self::Size => "page_size must be between 1 and 500",
            Self::PageCount => "the result contains too many pages",
        }
    }
}

/// A one-based page with a validated size and a representable SQLite offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageWindow {
    page: u32,
    page_size: u32,
}

impl Default for PageWindow {
    fn default() -> Self {
        Self {
            page: 1,
            page_size: 50,
        }
    }
}

impl PageWindow {
    /// The largest admitted numbered page size.
    pub const MAX_PAGE_SIZE: u32 = 500;

    /// Validate both numeric inputs before constructing a paging window.
    pub fn new(page: i128, page_size: i128) -> Result<Self, PageWindowError> {
        let page = match u32::try_from(page) {
            Ok(page) if page != 0 => page,
            _ => return Err(PageWindowError::Page),
        };
        let page_size = match u32::try_from(page_size) {
            Ok(size) if (1..=Self::MAX_PAGE_SIZE).contains(&size) => size,
            _ => return Err(PageWindowError::Size),
        };
        Ok(Self { page, page_size })
    }

    /// Return the one-based page number.
    pub fn page(self) -> u32 {
        self.page
    }

    /// Return the maximum number of rows in this window.
    pub fn page_size(self) -> u32 {
        self.page_size
    }

    /// Return the zero-based offset. The validated factors fit in an `i64` product.
    pub fn offset(self) -> i64 {
        i64::from(self.page - 1) * i64::from(self.page_size)
    }

    /// Convert a total count to the representable number of pages.
    pub fn page_count(self, records: u64) -> Result<u32, PageWindowError> {
        u32::try_from(records.div_ceil(u64::from(self.page_size)))
            .map_err(|_| PageWindowError::PageCount)
    }
}

#[cfg(test)]
mod tests {
    use super::{PageWindow, PageWindowError};

    #[test]
    fn defaults_bounds_and_integer_page_counts() -> Result<(), PageWindowError> {
        assert_eq!(PageWindow::default(), PageWindow::new(1, 50)?);
        assert_eq!(PageWindow::new(0, 50), Err(PageWindowError::Page));
        assert_eq!(PageWindow::new(i128::MAX, 50), Err(PageWindowError::Page));
        assert_eq!(PageWindow::new(1, -1), Err(PageWindowError::Size));
        assert_eq!(PageWindow::new(1, 501), Err(PageWindowError::Size));
        assert_eq!(PageWindow::new(2, 500)?.offset(), 500);
        assert_eq!(PageWindow::new(2, 500)?.page_count(501)?, 2);
        assert_eq!(
            PageWindow::new(1, 1)?.page_count(u64::MAX),
            Err(PageWindowError::PageCount)
        );
        Ok(())
    }
}
