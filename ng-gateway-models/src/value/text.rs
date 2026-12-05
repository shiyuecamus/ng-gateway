//! Heap-free preparation of bounded protocol text before output byte admission.

use std::{
    fmt::{self, Arguments, Error, Result as FmtResult, Write},
    str::{self, Utf8Error},
};

/// Fixed-capacity UTF-8 formatting storage; the selected Display implementation
/// must itself be allocation-free when this is used before admission.
pub struct BoundedText<const N: usize> {
    /// Initialized complete UTF-8 fragments.
    bytes: [u8; N],
    /// Number of written bytes.
    length: usize,
}

impl<const N: usize> Default for BoundedText<N> {
    fn default() -> Self {
        Self {
            bytes: [0; N],
            length: 0,
        }
    }
}

impl<const N: usize> BoundedText<N> {
    /// Reuse the same stack storage for the next independent projection.
    pub fn clear(&mut self) {
        self.length = 0;
    }

    /// Render checked protocol fields without constructing a temporary String.
    pub fn format(arguments: Arguments<'_>) -> Result<Self, Error> {
        let mut text = Self::default();
        fmt::write(&mut text, arguments)?;
        Ok(text)
    }

    /// Render only the first Unicode scalar values without allocating the complete diagnostic.
    /// Capacity must hold the worst-case UTF-8 width of the requested prefix.
    pub fn prefix(arguments: Arguments<'_>, characters: usize) -> Result<Self, Error> {
        if characters.checked_mul(4).is_none_or(|bytes| bytes > N) {
            return Err(fmt::Error);
        }
        struct Prefix<'a, const N: usize> {
            text: &'a mut BoundedText<N>,
            remaining: usize,
            truncated: bool,
        }
        impl<const N: usize> Write for Prefix<'_, N> {
            fn write_str(&mut self, value: &str) -> FmtResult {
                let end = value
                    .char_indices()
                    .nth(self.remaining)
                    .map_or(value.len(), |(index, _)| index);
                let prefix = &value[..end];
                Write::write_str(self.text, prefix)?;
                self.remaining -= prefix.chars().count();
                if end < value.len() {
                    self.truncated = true;
                    Err(fmt::Error)
                } else {
                    Ok(())
                }
            }
        }
        let mut text = Self::default();
        let mut prefix = Prefix {
            text: &mut text,
            remaining: characters,
            truncated: false,
        };
        let result = fmt::write(&mut prefix, arguments);
        let truncated = prefix.truncated;
        if result.is_err() && !truncated {
            return Err(fmt::Error);
        }
        Ok(text)
    }

    /// Exact UTF-8 length used by the receiving allocation owner.
    pub const fn len(&self) -> usize {
        self.length
    }

    /// Whether formatting produced no bytes.
    pub const fn is_empty(&self) -> bool {
        self.length == 0
    }
}

impl<const N: usize> Write for BoundedText<N> {
    fn write_str(&mut self, value: &str) -> FmtResult {
        let end = self
            .length
            .checked_add(value.len())
            .filter(|end| *end <= N)
            .ok_or(fmt::Error)?;
        self.bytes[self.length..end].copy_from_slice(value.as_bytes());
        self.length = end;
        Ok(())
    }
}

impl<'a, const N: usize> TryFrom<&'a BoundedText<N>> for &'a str {
    type Error = Utf8Error;

    fn try_from(value: &'a BoundedText<N>) -> Result<Self, Self::Error> {
        str::from_utf8(&value.bytes[..value.length])
    }
}

#[cfg(test)]
mod tests {
    use super::BoundedText;
    use std::{error::Error, fmt::Write};

    #[test]
    fn whole_utf8_fragments_reject_overflow_without_partial_text_and_reuse_the_buffer(
    ) -> Result<(), Box<dyn Error>> {
        let mut text = BoundedText::<6>::format(format_args!("设备"))?;
        assert_eq!(<&str>::try_from(&text)?, "设备");
        assert!(text.write_str("x").is_err());
        assert_eq!(<&str>::try_from(&text)?, "设备");
        text.clear();
        write!(&mut text, "{}", -123)?;
        assert_eq!(<&str>::try_from(&text)?, "-123");
        Ok(())
    }
    /// Fragment boundaries and multibyte scalars preserve the previous chars().take() contract.
    #[test]
    fn streamed_prefix_matches_owned_formatting_without_a_full_intermediate(
    ) -> Result<(), Box<dyn Error>> {
        let message = "界🙂x\u{7f}".repeat(1024);
        for count in [0usize, 1, 3, 16, 256, 1024] {
            let prefix =
                BoundedText::<4096>::prefix(format_args!("prefix: {message}:suffix"), count)?;
            let expected = format!("prefix: {message}:suffix")
                .chars()
                .take(count)
                .collect::<String>();
            assert_eq!(<&str>::try_from(&prefix)?, expected);
        }
        assert!(BoundedText::<3>::prefix(format_args!("x"), 1).is_err());
        Ok(())
    }
}
