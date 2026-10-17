//! Common Packet Format validation for the declared SendRRData profile.
use crate::error::{EtherNetIpError, Result};

/// Fixed CPF body prefix for the declared two-item SendRRData profile.
pub(crate) const UNCONNECTED_HEADER_BYTES: usize = 16;

/// Borrow exactly one unconnected response item after validating the entire CPF.
pub(crate) fn unconnected_data(response: &[u8]) -> Result<&[u8]> {
    if response.len() < 20
        || response[..4] != [0, 0, 0, 0]
        || response[6..8] != [2, 0]
        || response[8..12] != [0, 0, 0, 0]
        || response[12..14] != [0xB2, 0]
    {
        return Err(EtherNetIpError::Protocol(
            "Invalid unconnected CPF header/items".into(),
        ));
    }
    let count = usize::from(u16::from_le_bytes([response[14], response[15]]));
    if count < 4 || 16 + count != response.len() {
        return Err(EtherNetIpError::Protocol(
            "Unconnected CPF payload is truncated or has trailing items/bytes".into(),
        ));
    }
    Ok(&response[16..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complete_cpf_is_required_before_a_payload_can_be_borrowed() -> Result<()> {
        let good = [
            0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0xB2, 0, 4, 0, 0xCD, 0, 0, 0,
        ];
        assert_eq!(unconnected_data(&good)?, [0xCD, 0, 0, 0]);
        for end in 0..good.len() {
            assert!(unconnected_data(&good[..end]).is_err());
        }
        for position in [0, 6, 8, 10, 12, 14] {
            let mut bad = good;
            bad[position] ^= 1;
            assert!(unconnected_data(&bad).is_err(), "offset={position}");
        }
        let mut trailing = good.to_vec();
        trailing.push(0);
        assert!(unconnected_data(&trailing).is_err());
        Ok(())
    }
}
