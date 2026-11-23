//! Pure complete-field register layout. Modbus wire registers remain big-endian u16 words.

/// An explicit application field byte/word order, independent of the ADU codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    /// Preserve canonical most-significant bytes/words first.
    Big,
    /// Reverse bytes within each register or words within the complete field.
    Little,
}

/// Complete-field byte and word ordering; never apply word reversal per transport batch.
#[derive(Debug, Clone, Copy)]
pub struct Layout {
    /// Byte order within each original register.
    pub byte_order: Order,
    /// Word order within the complete original logical field.
    pub word_order: Order,
}

/// Original layout admission failure, without gateway error/value dependencies.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// A scalar must consume the entire configured field.
    #[error("register field does not have the exact scalar width")]
    Width,
    /// An encoded variable field must fit without discarding bytes.
    #[error("register field is empty or would truncate the original value")]
    Capacity,
}

impl Layout {
    fn word(self, words: &[u16], index: usize) -> [u8; 2] {
        let index = match self.word_order {
            Order::Big => index,
            Order::Little => words.len() - 1 - index,
        };
        match self.byte_order {
            Order::Big => words[index].to_be_bytes(),
            Order::Little => words[index].to_le_bytes(),
        }
    }

    /// Decode an exact scalar into a stack buffer; no allocation or prefix truncation.
    pub fn scalar<const N: usize>(self, words: &[u16]) -> Result<[u8; N], Error> {
        if N == 0 || !N.is_multiple_of(2) || words.len() != N / 2 {
            return Err(Error::Width);
        }
        let mut output = [0; N];
        for (index, bytes) in output.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            bytes.copy_from_slice(&self.word(words, index));
        }
        Ok(output)
    }

    /// Decode every word of an admitted variable field into its canonical bytes.
    pub fn bytes(self, words: &[u16]) -> Vec<u8> {
        let mut output = Vec::with_capacity(words.len() * 2);
        for index in 0..words.len() {
            output.extend_from_slice(&self.word(words, index));
        }
        output
    }

    /// Encode a complete fixed field. Zero padding precedes complete-field word reversal.
    pub fn encode(self, bytes: &[u8], quantity: u16) -> Result<Vec<u16>, Error> {
        let count = usize::from(quantity);
        if count == 0 || bytes.len() > count * 2 {
            return Err(Error::Capacity);
        }
        let mut words = Vec::with_capacity(count);
        for index in 0..count {
            let pair = [
                bytes.get(index * 2).copied().unwrap_or(0),
                bytes.get(index * 2 + 1).copied().unwrap_or(0),
            ];
            words.push(match self.byte_order {
                Order::Big => u16::from_be_bytes(pair),
                Order::Little => u16::from_le_bytes(pair),
            });
        }
        if self.word_order == Order::Little {
            words.reverse();
        }
        Ok(words)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn independent_order_vectors_and_padded_complete_fields() -> Result<(), Error> {
        for (byte_order, word_order, golden) in [
            (Order::Big, Order::Big, [0x1234, 0x5678]),
            (Order::Little, Order::Big, [0x3412, 0x7856]),
            (Order::Big, Order::Little, [0x5678, 0x1234]),
            (Order::Little, Order::Little, [0x7856, 0x3412]),
        ] {
            let layout = Layout {
                byte_order,
                word_order,
            };
            assert_eq!(layout.scalar::<4>(&golden)?, [0x12, 0x34, 0x56, 0x78]);
            assert_eq!(layout.encode(&[0x12, 0x34, 0x56, 0x78], 2)?, golden);
            let padded = layout.encode(b"abc", 4)?;
            assert_eq!(layout.bytes(&padded), b"abc\0\0\0\0\0");
            assert_eq!(layout.scalar::<4>(&padded), Err(Error::Width));
            assert_eq!(layout.encode(b"abcde", 2), Err(Error::Capacity));
        }
        Ok(())
    }
}
