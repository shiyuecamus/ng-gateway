//! Variable metadata constrains shape without treating String or ByteString as arrays.

use opcua_types::{StatusCode, Variant};

pub(crate) struct ValueShape<'a> {
    pub(crate) rank: i32,
    pub(crate) dimensions: Option<&'a [u32]>,
    pub(crate) value: Option<&'a Variant>,
}

impl ValueShape<'_> {
    pub(crate) fn validate(&self) -> Result<(), StatusCode> {
        if self.rank < -3 {
            return Err(StatusCode::BadOutOfRange);
        }
        if let Some(dimensions) = self.dimensions {
            if self.rank <= 0 && !dimensions.is_empty()
                || self.rank > 0 && dimensions.len() != self.rank as usize
            {
                return Err(StatusCode::BadNodeAttributesInvalid);
            }
        }
        let Some(value) = self.value else {
            return Ok(());
        };
        if matches!(value, Variant::Empty) {
            return Ok(());
        }
        let actual_rank = match value {
            Variant::Array(array) => array.dimensions().map_or(1, <[u32]>::len),
            _ => 0,
        };
        let valid = match self.rank {
            -3 => actual_rank <= 1,
            -2 => true,
            -1 => actual_rank == 0,
            0 => actual_rank > 0,
            rank => actual_rank == rank as usize,
        };
        if !valid {
            return Err(StatusCode::BadTypeMismatch);
        }
        if let (Some(maximum), Variant::Array(array)) = (self.dimensions, value) {
            if let Some(actual) = array.dimensions() {
                if maximum
                    .iter()
                    .zip(actual)
                    .any(|(maximum, actual)| *maximum != 0 && actual > maximum)
                {
                    return Err(StatusCode::BadOutOfRange);
                }
            } else if maximum
                .first()
                .is_some_and(|maximum| *maximum != 0 && array.len() > *maximum as usize)
            {
                return Err(StatusCode::BadOutOfRange);
            }
        }
        Ok(())
    }
}
