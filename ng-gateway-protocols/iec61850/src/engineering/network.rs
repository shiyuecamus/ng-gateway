//! Explicit SCL GOOSE network facts, independent of physical capture and profile defaults.

use super::{work::Work, GooseAddress};
use crate::error::ProtocolError;

/// Compact configured communication facts; absent fields retain their original absence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GooseNetwork {
    /// Declared multicast destination only; this never supplies the publisher source MAC.
    pub destination: Option<[u8; 6]>,
    /// Exact hexadecimal Ethernet APPID, distinct from the GSEControl GoID string.
    pub app_id: Option<u16>,
    /// Declared VID, including explicit zero; no tag presence is inferred.
    pub vlan_id: Option<u16>,
    /// Declared PCP; absent stays absent rather than being filled from an unqualified edition.
    pub vlan_priority: Option<u8>,
}

impl GooseAddress {
    /// Compile canonical SCL lexical forms inside the source's existing work authority.
    /// Unknown parameter kinds remain in the immutable original and are never discarded.
    pub fn network(
        &self,
        maximum_work: usize,
        checkpoint: &mut dyn FnMut() -> Result<(), ProtocolError>,
    ) -> Result<(GooseNetwork, usize), ProtocolError> {
        let mut work = Work::new(maximum_work, checkpoint)?;
        let value = self.network_with_work(&mut work)?;
        work.finish()?;
        Ok((value, work.consumed()))
    }

    /// Shared native/Core source compilation cannot replenish work between member and network stages.
    pub(super) fn network_with_work(
        &self,
        work: &mut Work<'_>,
    ) -> Result<GooseNetwork, ProtocolError> {
        let mut result = GooseNetwork {
            destination: None,
            app_id: None,
            vlan_id: None,
            vlan_priority: None,
        };
        for parameter in &self.parameters {
            work.visit(
                1_usize
                    .saturating_add(parameter.kind.len())
                    .saturating_add(parameter.value.len()),
            )?;
            match parameter.kind.as_ref() {
                "MAC-Address" => {
                    if result.destination.is_some() {
                        return Err(ProtocolError::InvalidConfiguration(
                            "duplicate GOOSE MAC-Address",
                        ));
                    }
                    let value = parameter.value.as_bytes();
                    if value.len() != 17 {
                        return Err(ProtocolError::InvalidConfiguration(
                            "GOOSE MAC-Address lexical form",
                        ));
                    }
                    let mut address = [0_u8; 6];
                    for (index, octet) in address.iter_mut().enumerate() {
                        let offset = index * 3;
                        if index != 5 && value[offset + 2] != b'-' {
                            return Err(ProtocolError::InvalidConfiguration(
                                "GOOSE MAC-Address separator",
                            ));
                        }
                        *octet = ((hex(value[offset])? << 4) | hex(value[offset + 1])?) as u8;
                    }
                    if address[0] & 1 == 0 || address == [0xff; 6] {
                        return Err(ProtocolError::InvalidConfiguration(
                            "GOOSE destination is not a configured multicast address",
                        ));
                    }
                    result.destination = Some(address);
                }
                "APPID" => {
                    if result.app_id.is_some() {
                        return Err(ProtocolError::InvalidConfiguration("duplicate GOOSE APPID"));
                    }
                    result.app_id = Some(hex_value(&parameter.value, 4)?);
                }
                "VLAN-ID" => {
                    if result.vlan_id.is_some() {
                        return Err(ProtocolError::InvalidConfiguration(
                            "duplicate GOOSE VLAN-ID",
                        ));
                    }
                    let value = hex_value(&parameter.value, 3)?;
                    if value == 4095 {
                        return Err(ProtocolError::InvalidConfiguration(
                            "GOOSE reserved VLAN-ID",
                        ));
                    }
                    result.vlan_id = Some(value);
                }
                "VLAN-PRIORITY" => {
                    if result.vlan_priority.is_some() {
                        return Err(ProtocolError::InvalidConfiguration(
                            "duplicate GOOSE VLAN-PRIORITY",
                        ));
                    }
                    let value = parameter.value.as_bytes();
                    if value.len() != 1 || !matches!(value[0], b'0'..=b'7') {
                        return Err(ProtocolError::InvalidConfiguration(
                            "GOOSE VLAN-PRIORITY lexical form",
                        ));
                    }
                    result.vlan_priority = Some(value[0] - b'0');
                }
                _ => {}
            }
        }
        Ok(result)
    }
}

/// Canonical uppercase SCL hexadecimal syntax; no case, prefix or whitespace alias is accepted.
fn hex(byte: u8) -> Result<u16, ProtocolError> {
    match byte {
        b'0'..=b'9' => Ok(u16::from(byte - b'0')),
        b'A'..=b'F' => Ok(u16::from(byte - b'A' + 10)),
        _ => Err(ProtocolError::InvalidConfiguration(
            "GOOSE noncanonical hexadecimal parameter",
        )),
    }
}

fn hex_value(value: &str, digits: usize) -> Result<u16, ProtocolError> {
    if value.len() != digits {
        return Err(ProtocolError::InvalidConfiguration(
            "GOOSE hexadecimal parameter width",
        ));
    }
    value
        .bytes()
        .try_fold(0_u16, |value, byte| Ok((value << 4) | hex(byte)?))
}
