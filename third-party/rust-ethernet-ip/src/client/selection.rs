//! Native tag selection uses the official path parser and exact observed integer width.
use crate::{
    PlcValue, TagPath,
    error::{EtherNetIpError, Result},
};
use std::borrow::Cow;

/// Explicit interpretation of an indexed Boolean target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddressKind {
    /// Atomic value, ordinary array element, or terminal integer bit.
    Atomic,
    /// One logical element in DWORD-packed Logix Boolean storage.
    PackedBoolean,
}

/// Immutable physical coordinates and a native logical projection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagSelection {
    path: Vec<u8>,
    name: String,
    bit: Option<u8>,
    packed: bool,
    array: bool,
}

impl TryFrom<(&TagPath, AddressKind)> for TagSelection {
    type Error = EtherNetIpError;
    fn try_from((logical, kind): (&TagPath, AddressKind)) -> Result<Self> {
        Self::validate_path(logical)?;
        let array = matches!(logical, TagPath::Array { .. } | TagPath::StringData { .. });
        let (physical, bit, packed) = match kind {
            AddressKind::Atomic => match logical {
                TagPath::Bit {
                    base_path,
                    bit_index,
                } if *bit_index < 64 => {
                    (Cow::Borrowed(base_path.as_ref()), Some(*bit_index), false)
                }
                TagPath::Bit { .. } => {
                    return Err(EtherNetIpError::Protocol(
                        "Bit selector exceeds supported native integer width".into(),
                    ));
                }
                TagPath::Member {
                    base_path,
                    member_name,
                } if member_name.bytes().all(|byte| byte.is_ascii_digit()) => {
                    let bit = member_name
                        .parse::<u8>()
                        .ok()
                        .filter(|bit| *bit < 64)
                        .ok_or_else(|| {
                            EtherNetIpError::Protocol(
                                "Bit selector exceeds supported native integer width".into(),
                            )
                        })?;
                    (Cow::Borrowed(base_path.as_ref()), Some(bit), false)
                }
                _ => (Cow::Borrowed(logical), None, false),
            },
            AddressKind::PackedBoolean => {
                let (physical, index) = match logical {
                    TagPath::Array { base_path, indices } if indices.len() == 1 => (
                        TagPath::Array {
                            base_path: base_path.clone(),
                            indices: vec![indices[0] / 32],
                        },
                        indices[0],
                    ),
                    // The official parser gives DATA[index] a dedicated variant;
                    // explicit DWORD storage still makes it an ordinary indexed member.
                    TagPath::StringData { base_path, index } => (
                        TagPath::StringData {
                            base_path: base_path.clone(),
                            index: index / 32,
                        },
                        *index,
                    ),
                    TagPath::Array { .. } => {
                        return Err(EtherNetIpError::Protocol(
                            "Packed Boolean selection requires one-dimensional storage".into(),
                        ));
                    }
                    _ => {
                        return Err(EtherNetIpError::Protocol(
                            "Packed Boolean requires a terminal array element".into(),
                        ));
                    }
                };
                (Cow::Owned(physical), Some((index % 32) as u8), true)
            }
        };
        let path = physical.to_cip_path()?;
        if path.is_empty() || path.len() > usize::from(u8::MAX) * 2 {
            return Err(EtherNetIpError::Protocol(
                "Native selection path exceeds CIP word count".into(),
            ));
        }
        Ok(Self {
            name: physical.as_string(),
            path,
            bit,
            packed,
            array,
        })
    }
}

impl TagSelection {
    /// Validate the original symbolic shape iteratively before recursive native encoding.
    fn validate_path(mut path: &TagPath) -> Result<()> {
        let invalid =
            || EtherNetIpError::Protocol("Invalid or oversized native symbolic selection".into());
        let identifier = |name: &str, limit: usize| {
            name.len() <= limit
                && name
                    .as_bytes()
                    .first()
                    .is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_')
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        };
        let mut terminal = true;
        for _ in 0..128 {
            path = match path {
                TagPath::Controller { tag_name } => {
                    return if identifier(tag_name, 255) {
                        Ok(())
                    } else {
                        Err(invalid())
                    };
                }
                TagPath::Program {
                    program_name,
                    tag_name,
                } => {
                    return if identifier(program_name, 247) && identifier(tag_name, 255) {
                        Ok(())
                    } else {
                        Err(invalid())
                    };
                }
                TagPath::Array { base_path, indices } => {
                    if indices.is_empty() || indices.len() > 3 {
                        return Err(invalid());
                    }
                    base_path
                }
                TagPath::Bit {
                    base_path,
                    bit_index,
                } => {
                    if !terminal || *bit_index >= 64 {
                        return Err(invalid());
                    }
                    base_path
                }
                TagPath::Member {
                    base_path,
                    member_name,
                } => {
                    let numeric = member_name.bytes().all(|byte| byte.is_ascii_digit());
                    if numeric {
                        if !terminal || member_name.parse::<u8>().ok().is_none_or(|bit| bit >= 64) {
                            return Err(invalid());
                        }
                    } else if !identifier(member_name, 255) {
                        return Err(invalid());
                    }
                    base_path
                }
                TagPath::StringLength { base_path } | TagPath::StringData { base_path, .. } => {
                    base_path
                }
                _ => return Err(invalid()),
            };
            terminal = false;
        }
        Err(invalid())
    }
}

impl TagSelection {
    /// Exact physical CIP coordinates, excluding logical bit projection.
    pub fn path(&self) -> &[u8] {
        &self.path
    }
    /// Canonical original physical symbolic target.
    pub fn name(&self) -> &str {
        &self.name
    }
    /// Requested logical bit, if this reads a native integer owner.
    pub fn bit(&self) -> Option<u8> {
        self.bit
    }
    /// Whether the original logical address was a terminal array element.
    pub fn is_array_element(&self) -> bool {
        self.array
    }
    /// Whether DWORD type identity is required by the engineered layout.
    pub fn is_packed_boolean(&self) -> bool {
        self.packed
    }
    /// Keep the original complete service capacity before publishing a point.
    pub fn validate_read_capacity(&self) -> Result<()> {
        if self.path.len().checked_add(4).is_none_or(|size| size > 504) {
            return Err(EtherNetIpError::Protocol(
                "Native read selection exceeds original unconnected service capacity".into(),
            ));
        }
        Ok(())
    }
    /// Reject impossible native writes before preparation or any grant.
    pub fn validate_write(&self, value: &PlcValue) -> Result<()> {
        if self.bit.is_some() && !matches!(value, PlcValue::Bool(_)) {
            return Err(EtherNetIpError::Protocol(
                "Native integer-bit selection requires Boolean data".into(),
            ));
        }
        Ok(())
    }
    /// Project through actual native storage width; DWORD-packed layout is never inferred.
    pub fn project<'a>(
        &self,
        value: &'a PlcValue,
        wire_type: Option<u16>,
    ) -> Result<Cow<'a, PlcValue>> {
        if self.packed && wire_type != Some(0xD3) {
            return Err(EtherNetIpError::Protocol(
                "Packed Boolean storage requires the actual DWORD wire kind".into(),
            ));
        }
        let Some(bit) = self.bit else {
            return Ok(Cow::Borrowed(value));
        };
        let (bits, width) = match value {
            PlcValue::Sint(v) => (u64::from(*v as u8), 8),
            PlcValue::Int(v) => (u64::from(*v as u16), 16),
            PlcValue::Dint(v) => (u64::from(*v as u32), 32),
            PlcValue::Lint(v) => (*v as u64, 64),
            PlcValue::Usint(v) => (u64::from(*v), 8),
            PlcValue::Uint(v) => (u64::from(*v), 16),
            PlcValue::Udint(v) => (u64::from(*v), 32),
            PlcValue::Ulint(v) => (*v, 64),
            _ => {
                return Err(EtherNetIpError::Protocol(
                    "Native bit selection requires an observed integer".into(),
                ));
            }
        };
        if usize::from(bit) >= width {
            return Err(EtherNetIpError::Protocol(
                "Native bit exceeds observed integer width".into(),
            ));
        }
        Ok(Cow::Owned(PlcValue::Bool(bits & (1u64 << bit) != 0)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_bit_selection_preserves_actual_width_and_unsigned_high_bit() -> Result<()> {
        let parsed = TagPath::parse("Word.63")?;
        let selection = TagSelection::try_from((&parsed, AddressKind::Atomic))?;
        assert_eq!(selection.name(), "Word");
        assert_eq!(selection.bit(), Some(63));
        assert!(matches!(
            selection.project(&PlcValue::Ulint(1u64 << 63), Some(0xC9))?,
            Cow::Owned(PlcValue::Bool(true))
        ));
        assert!(
            selection
                .project(&PlcValue::Udint(u32::MAX), Some(0xC8))
                .is_err()
        );
        assert!(selection.project(&PlcValue::Real(1.0), Some(0xCA)).is_err());
        assert!(selection.validate_write(&PlcValue::Dint(1)).is_err());
        Ok(())
    }
    #[test]
    fn packed_boolean_keeps_dword_identity_and_one_physical_array_word() -> Result<()> {
        let parsed = TagPath::parse("Flags[32]")?;
        let selection = TagSelection::try_from((&parsed, AddressKind::PackedBoolean))?;
        assert_eq!(selection.name(), "Flags[1]");
        assert_eq!(selection.bit(), Some(0));
        assert!(selection.project(&PlcValue::Udint(1), Some(0xC8)).is_err());
        assert!(matches!(
            selection.project(&PlcValue::Udint(1), Some(0xD3))?,
            Cow::Owned(PlcValue::Bool(true))
        ));
        for text in ["Word", "Word.2", "Flags[1,2]"] {
            let path = TagPath::parse(text)?;
            assert!(TagSelection::try_from((&path, AddressKind::PackedBoolean)).is_err());
        }
        Ok(())
    }

    #[test]
    fn no_numeric_nonterminal_or_oversized_symbol_can_reach_native_encoding() -> Result<()> {
        for text in [
            "Word.1.Member".to_string(),
            "Word.63.Member".to_string(),
            "Word.64".to_string(),
            "A".repeat(256),
            format!("Program:{}.Value", "P".repeat(248)),
        ] {
            let path = TagPath::parse(&text)?;
            assert!(TagSelection::try_from((&path, AddressKind::Atomic)).is_err());
        }
        Ok(())
    }

    #[test]
    fn equivalent_physical_tags_share_native_path_and_service_limit_is_checked() -> Result<()> {
        let first = TagPath::parse("Program:Main.Rows[2].Word.1")?;
        let second = TagPath::parse("Program:Main.Rows[2].Word.3")?;
        let first = TagSelection::try_from((&first, AddressKind::Atomic))?;
        let second = TagSelection::try_from((&second, AddressKind::Atomic))?;
        assert_eq!(first.path(), second.path());
        assert_ne!(first.bit(), second.bit());
        let path = TagPath::parse(&format!("{}.{}", "A".repeat(254), "B".repeat(243)))?;
        assert!(
            TagSelection::try_from((&path, AddressKind::Atomic))?
                .validate_read_capacity()
                .is_err()
        );
        Ok(())
    }
}
