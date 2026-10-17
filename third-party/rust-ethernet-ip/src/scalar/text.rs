//! Explicit octet interpretation and bounded counted-string conversion.
use crate::error::{EtherNetIpError, Result};

/// Character interpretation selected by the application; never auto-detected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextEncoding {
    /// One octet for each ISO-8859-1 code point.
    Latin1,
    /// UTF-8 for an explicitly engineered PLC string profile.
    Utf8,
    /// Strict seven-bit ASCII.
    Ascii,
}

/// Bounds and character interpretation of native scalar strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScalarProfile {
    encoding: TextEncoding,
    max_string_bytes: usize,
}
impl Default for ScalarProfile {
    fn default() -> Self {
        Self {
            encoding: TextEncoding::Latin1,
            max_string_bytes: 255,
        }
    }
}
impl ScalarProfile {
    /// Admit a local encoded-octet limit independently of remote storage capacity.
    pub fn new(encoding: TextEncoding, max_string_bytes: usize) -> Result<Self> {
        if !(1..=usize::from(u16::MAX)).contains(&max_string_bytes) {
            return Err(EtherNetIpError::Protocol(
                "Invalid scalar string byte capacity".into(),
            ));
        }
        Ok(Self {
            encoding,
            max_string_bytes,
        })
    }
    /// Maximum accepted counted-text octets, independently of a remote structure stride.
    pub(crate) fn max_encoded_bytes(self) -> usize {
        self.max_string_bytes
    }

    /// Bound the owned UTF-8 representation returned to the application.
    pub fn max_decoded_bytes(self) -> usize {
        match self.encoding {
            TextEncoding::Latin1 => self.max_string_bytes * 2,
            _ => self.max_string_bytes,
        }
    }
    /// Check representability and encoded size before an operation is granted.
    pub fn encoded_len(self, text: &str) -> Result<usize> {
        let count = match self.encoding {
            TextEncoding::Utf8 => text.len(),
            TextEncoding::Latin1 => {
                if text.chars().any(|ch| u32::from(ch) > 255) {
                    return Err(EtherNetIpError::InvalidString {
                        reason: "character cannot be represented in ISO-8859-1".into(),
                    });
                }
                text.chars().count()
            }
            TextEncoding::Ascii => {
                if !text.is_ascii() {
                    return Err(EtherNetIpError::InvalidString {
                        reason: "character cannot be represented in ASCII".into(),
                    });
                }
                text.len()
            }
        };
        self.check_len(count)?;
        Ok(count)
    }
    fn check_len(self, count: usize) -> Result<()> {
        if count > self.max_string_bytes {
            return Err(EtherNetIpError::StringTooLong {
                max_length: self.max_string_bytes,
                actual_length: count,
            });
        }
        Ok(())
    }
    pub(super) fn decode(self, bytes: &[u8]) -> Result<String> {
        self.check_len(bytes.len())?;
        match self.encoding {
            TextEncoding::Latin1 => Ok(bytes.iter().copied().map(char::from).collect()),
            TextEncoding::Utf8 => std::str::from_utf8(bytes)
                .map(str::to_owned)
                .map_err(|error| EtherNetIpError::InvalidString {
                    reason: error.to_string(),
                }),
            TextEncoding::Ascii if bytes.is_ascii() => {
                Ok(bytes.iter().copied().map(char::from).collect())
            }
            TextEncoding::Ascii => Err(EtherNetIpError::InvalidString {
                reason: "native text contains non-ASCII octets".into(),
            }),
        }
    }
    pub(super) fn encode_into(self, text: &str, output: &mut Vec<u8>) -> Result<()> {
        self.encoded_len(text)?;
        match self.encoding {
            TextEncoding::Utf8 | TextEncoding::Ascii => output.extend_from_slice(text.as_bytes()),
            TextEncoding::Latin1 => output.extend(text.chars().map(|ch| u32::from(ch) as u8)),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn encoding_is_explicit_lossless_and_bounded_before_allocation() -> Result<()> {
        let latin = ScalarProfile::new(TextEncoding::Latin1, 2)?;
        assert_eq!(latin.decode(&[0xFF, 0])?, "\u{ff}\0");
        assert_eq!(latin.encoded_len("\u{e9}\u{ff}")?, 2);
        assert!(latin.encoded_len("\u{6d4b}").is_err());
        assert!(latin.decode(&[1, 2, 3]).is_err());
        let utf8 = ScalarProfile::new(TextEncoding::Utf8, 4)?;
        assert_eq!(utf8.decode(&[0xC3, 0xA9])?, "\u{e9}");
        assert!(utf8.decode(&[0xE9]).is_err());
        let ascii = ScalarProfile::new(TextEncoding::Ascii, 2)?;
        assert!(ascii.decode(&[0xFF]).is_err());
        assert!(ascii.encoded_len("\u{e9}").is_err());
        Ok(())
    }
}
