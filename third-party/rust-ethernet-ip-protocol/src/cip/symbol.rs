//! Borrowed Symbol Object attribute1/2 enumeration pages; there is no item-count prefix.

use crate::{ProtocolError, Result};

/// One complete native Symbol record, borrowed without name decoding or allocation.
#[derive(Clone, Copy, Debug)]
pub struct SymbolRecord<'a> {
    /// Original monotonically increasing Symbol instance identifier.
    pub instance_id: u32,
    /// Opaque original Symbol name octets.
    pub name: &'a [u8],
    /// Complete native Symbol type and dimension flags.
    pub symbol_type: u16,
}

/// A completely validated enumeration page before any caller publishes owned records.
#[derive(Clone, Copy, Debug)]
pub struct SymbolPage<'a> {
    records: &'a [u8],
    count: usize,
    last_instance: Option<u32>,
    partial: bool,
}

impl<'a> SymbolPage<'a> {
    /// Validate D5/status framing, every record and strict instance ordering without allocation.
    pub fn new(reply: &'a [u8]) -> Result<Self> {
        let header = reply
            .get(..4)
            .ok_or_else(|| ProtocolError::new("Truncated Symbol reply header"))?;
        if header[0] != 0xD5 || header[1] != 0 || !matches!(header[2], 0 | 6) {
            return Err(ProtocolError::new("Invalid Symbol reply service or status"));
        }
        let records = reply
            .get(4 + usize::from(header[3]) * 2..)
            .ok_or_else(|| ProtocolError::new("Truncated Symbol additional status"))?;
        let mut rest = records;
        let mut last_instance = None;
        let mut count = 0;
        while !rest.is_empty() {
            let record = SymbolRecord::take(&mut rest)
                .ok_or_else(|| ProtocolError::new("Incomplete Symbol instance/name/type record"))?;
            if record.name.is_empty()
                || last_instance.is_some_and(|previous| record.instance_id <= previous)
            {
                return Err(ProtocolError::new(
                    "Invalid Symbol name or instance ordering",
                ));
            }
            last_instance = Some(record.instance_id);
            count += 1;
        }
        if header[2] == 6 && count == 0 {
            return Err(ProtocolError::new(
                "Empty partial Symbol page cannot advance",
            ));
        }
        Ok(Self {
            records,
            count,
            last_instance,
            partial: header[2] == 6,
        })
    }

    /// Iterate every original record after the complete page has passed validation.
    pub fn records(self) -> impl Iterator<Item = SymbolRecord<'a>> + 'a {
        let mut rest = self.records;
        std::iter::from_fn(move || SymbolRecord::take(&mut rest))
    }

    /// Number of examined records, including caller-filtered system or unsupported symbols.
    pub fn record_count(self) -> usize {
        self.count
    }

    /// Last original instance identifier used to advance the next request cursor.
    pub fn last_instance(self) -> Option<u32> {
        self.last_instance
    }

    /// Whether the controller requires another page beginning after the last instance.
    pub fn is_partial(self) -> bool {
        self.partial
    }
}

impl<'a> SymbolRecord<'a> {
    /// Decode a record only from an immutable page whose complete bounds were already checked.
    fn take(rest: &mut &'a [u8]) -> Option<Self> {
        let header = rest.get(..6)?;
        let instance_id = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
        let end = 6 + usize::from(u16::from_le_bytes([header[4], header[5]]));
        let name = rest.get(6..end)?;
        let kind = rest.get(end..end + 2)?;
        *rest = rest.get(end + 2..)?;
        Some(Self {
            instance_id,
            name,
            symbol_type: u16::from_le_bytes([kind[0], kind[1]]),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real nonzero first instance is a record, not an advertised item count.
    #[test]
    fn raw_records_partial_cursor_and_opaque_names_are_borrowed_exactly() -> Result<()> {
        let reply = [0xD5, 0, 6, 1, 0x34, 0x12, 42, 0, 0, 0, 1, 0, 0xFF, 0xC4, 0];
        let page = SymbolPage::new(&reply)?;
        assert_eq!(page.record_count(), 1);
        assert_eq!(page.last_instance(), Some(42));
        assert!(page.is_partial());
        let record = page
            .records()
            .next()
            .ok_or_else(|| ProtocolError::new("missing record"))?;
        assert_eq!(
            (record.instance_id, record.name, record.symbol_type),
            (42, &reply[12..13], 0xC4)
        );
        assert!(std::ptr::eq(record.name.as_ptr(), reply[12..].as_ptr()));
        Ok(())
    }

    /// Header, additional-status, record and ordering failures never expose a partial page.
    #[test]
    fn incomplete_and_nonmonotonic_pages_are_rejected_before_publication() -> Result<()> {
        let valid = vec![0xD5, 0, 0, 0, 42, 0, 0, 0, 1, 0, b'A', 0xC4, 0];
        assert_eq!(SymbolPage::new(&valid)?.record_count(), 1);
        for size in (0..valid.len()).filter(|size| *size != 4) {
            assert!(SymbolPage::new(&valid[..size]).is_err());
        }
        for (index, byte) in [(0, 0xCC), (1, 1), (2, 8), (3, 8), (8, 0)] {
            let mut invalid = valid.clone();
            invalid[index] = byte;
            assert!(SymbolPage::new(&invalid).is_err());
        }
        let mut duplicate = valid.clone();
        duplicate.extend_from_slice(&valid[4..]);
        assert!(SymbolPage::new(&duplicate).is_err());
        assert!(SymbolPage::new(&[0xD5, 0, 6, 0]).is_err());
        assert_eq!(SymbolPage::new(&[0xD5, 0, 0, 0])?.record_count(), 0);
        Ok(())
    }
}
