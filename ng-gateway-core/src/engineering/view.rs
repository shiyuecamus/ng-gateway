//! Shared bounded presentation of immutable native engineering evidence.

use ng_gateway_domain::{
    domain::engineering::{
        ArrayDimension, CountReference, CountResolution, DataDeclaration, NativeAccessEntry,
        NativeAccessSelection, NativeAlternateAccess, NativeObjectName, NativeVariableDefinition,
        PrimitiveOrigin, PrimitiveType, ReportEvidenceView,
    },
    error::engineering::EngineeringError,
};
use ng_proto_iec61850::{
    engineering::{
        ArrayDimension as EngineeringArrayDimension, BasicType,
        CountResolution as EngineeringCountResolution, DataNode, MmsScalar, NodeKind,
        ReportEvidence, ValueType,
    },
    mms::{
        alternate::{AlternateAccess, Selection},
        codec::{ObjectName, VariableDefinition},
    },
};
use std::mem::size_of;

/// Budget includes conservative JSON escaping, DTO storage, keys and target paths.
/// Checked charges happen before cloning strings, paths or allocating the result Vec.
pub(super) struct PageBudget {
    remaining: usize,
}

impl PageBudget {
    pub(super) fn new(maximum: usize) -> Self {
        Self { remaining: maximum }
    }

    /// Remaining shared output/scratch reservation, never a replenished stage allowance.
    pub(super) fn remaining(&self) -> usize {
        self.remaining
    }

    pub(super) fn hex(&mut self, bytes: &[u8]) -> Result<String, EngineeringError> {
        self.charge(
            bytes
                .len()
                .checked_mul(4)
                .ok_or(EngineeringError::Capacity("report diagnostic hex"))?,
        )?;
        let mut value = String::new();
        value
            .try_reserve_exact(bytes.len() * 2)
            .map_err(|_| EngineeringError::Capacity("report diagnostic hex allocation"))?;
        const DIGITS: &[u8; 16] = b"0123456789abcdef";
        for byte in bytes {
            value.push(char::from(DIGITS[(byte >> 4) as usize]));
            value.push(char::from(DIGITS[(byte & 15) as usize]));
        }
        Ok(value)
    }

    pub(super) fn report_evidence(
        &mut self,
        value: &ReportEvidence,
    ) -> Result<ReportEvidenceView, EngineeringError> {
        self.charge(size_of::<ReportEvidenceView>() + 512)?;
        Ok(match value {
            ReportEvidence::Declared {
                template_name,
                instance_number,
                ..
            } => ReportEvidenceView::Declared {
                template_name: self.text(template_name)?,
                instance_number: *instance_number,
            },
            ReportEvidence::Observed(state) => ReportEvidenceView::Observed {
                enabled: state.enabled,
                reservation: state.reservation,
                sequence_number: state.sequence_number,
                general_interrogation: state.general_interrogation,
                purge_buffer: state.purge_buffer,
                entry_id_hex: state
                    .entry_id
                    .as_deref()
                    .map(|bytes| self.hex(bytes))
                    .transpose()?,
                time_of_entry_hex: state
                    .time_of_entry
                    .as_ref()
                    .map(|bytes| self.hex(bytes))
                    .transpose()?,
                reservation_time_seconds: state.reservation_time_seconds,
                owner_hex: state
                    .owner
                    .as_deref()
                    .map(|bytes| self.hex(bytes))
                    .transpose()?,
            },
        })
    }

    pub(super) fn native_variable(
        &mut self,
        variable: &VariableDefinition<'_>,
    ) -> Result<NativeVariableDefinition, EngineeringError> {
        self.charge(size_of::<NativeVariableDefinition>() + 256)?;
        let name = match &variable.name {
            ObjectName::Domain { domain, item } => NativeObjectName::Domain {
                domain: self.text(domain)?,
                item: self.text(item)?,
            },
            ObjectName::Vmd(item) => NativeObjectName::Vmd {
                item: self.text(item)?,
            },
            ObjectName::Association(item) => NativeObjectName::Association {
                item: self.text(item)?,
            },
        };
        let alternate_access = variable
            .alternate_access
            .as_ref()
            .map(|access| self.native_access(access, 1))
            .transpose()?;
        Ok(NativeVariableDefinition {
            name,
            alternate_access,
        })
    }

    fn native_access(
        &mut self,
        access: &AlternateAccess<'_>,
        depth: usize,
    ) -> Result<NativeAlternateAccess, EngineeringError> {
        if depth > 64 || access.entries.is_empty() {
            return Err(EngineeringError::Integrity(
                "invalid native alternate access depth or cardinality",
            ));
        }
        self.charge(
            access
                .entries
                .len()
                .checked_mul(size_of::<NativeAccessEntry>() + 512)
                .ok_or(EngineeringError::Capacity("native browse access entries"))?,
        )?;
        let mut entries = Vec::new();
        entries
            .try_reserve_exact(access.entries.len())
            .map_err(|_| EngineeringError::Capacity("native browse access allocation"))?;
        for entry in &access.entries {
            let selection = match &entry.selection {
                Selection::Component(name) => NativeAccessSelection::Component {
                    name: self.text(name)?,
                },
                Selection::Index(index) => NativeAccessSelection::Index { index: *index },
                Selection::IndexRange { low_index, count } => NativeAccessSelection::IndexRange {
                    low_index: *low_index,
                    count: *count,
                },
                Selection::AllElements => NativeAccessSelection::AllElements,
            };
            let component_name = entry
                .component_name
                .as_deref()
                .map(|name| self.text(name))
                .transpose()?;
            let nested = entry
                .nested
                .as_ref()
                .map(|access| self.native_access(access, depth + 1))
                .transpose()?;
            entries.push(NativeAccessEntry {
                component_name,
                selection,
                nested,
            });
        }
        Ok(NativeAlternateAccess { entries })
    }

    pub(super) fn charge(&mut self, bytes: usize) -> Result<(), EngineeringError> {
        self.remaining = self
            .remaining
            .checked_sub(bytes)
            .ok_or(EngineeringError::Capacity("browse response bytes"))?;
        Ok(())
    }

    pub(super) fn charge_text(&mut self, value: &str) -> Result<(), EngineeringError> {
        let bytes = value
            .len()
            .checked_mul(6)
            .and_then(|bytes| bytes.checked_add(2))
            .ok_or(EngineeringError::Capacity("browse response bytes"))?;
        self.charge(bytes)
    }

    pub(super) fn text(&mut self, value: &str) -> Result<String, EngineeringError> {
        self.charge_text(value)?;
        Ok(value.into())
    }

    pub(super) fn definition(
        &mut self,
        node: &DataNode,
    ) -> Result<DataDeclaration, EngineeringError> {
        Ok(match &node.kind {
            NodeKind::DataObject { cdc, .. } => DataDeclaration::DataObject {
                cdc: cdc.as_deref().map(|cdc| self.text(cdc)).transpose()?,
            },
            NodeKind::Structure => DataDeclaration::Structure,
            NodeKind::Value(ValueType::Declared(kind)) => DataDeclaration::Value {
                data_type: self.data_type(*kind)?,
            },
            NodeKind::Value(ValueType::Observed(kind)) => DataDeclaration::Value {
                data_type: self.observed_type(*kind)?,
            },
            NodeKind::Enumeration { type_id, .. } => DataDeclaration::Enumeration {
                type_id: self.text(type_id)?,
            },
        })
    }

    /// Admit DTO capacity and encoded dimensional evidence before allocating its result.
    pub(super) fn dimensions(
        &mut self,
        axes: &[EngineeringArrayDimension],
    ) -> Result<Vec<ArrayDimension>, EngineeringError> {
        self.charge(
            axes.len()
                .checked_mul(128)
                .ok_or(EngineeringError::Capacity("browse dimensions"))?,
        )?;
        let mut dimensions = Vec::new();
        dimensions
            .try_reserve_exact(axes.len())
            .map_err(|_| EngineeringError::Capacity("browse dimensions allocation"))?;
        for axis in axes {
            let count_reference = axis
                .count_reference
                .as_ref()
                .map(|reference| {
                    self.charge(256)?;
                    Ok::<_, EngineeringError>(CountReference {
                        name: self.text(&reference.name)?,
                        resolution: match reference.resolution {
                            EngineeringCountResolution::TemplateDefault => {
                                CountResolution::TemplateDefault
                            }
                            EngineeringCountResolution::InstanceOverride => {
                                CountResolution::InstanceOverride
                            }
                            EngineeringCountResolution::TemplateAndInstance => {
                                CountResolution::TemplateAndInstance
                            }
                            EngineeringCountResolution::MissingValue => {
                                CountResolution::MissingValue
                            }
                            EngineeringCountResolution::SettingGroupDependent => {
                                CountResolution::SettingGroupDependent
                            }
                            EngineeringCountResolution::NonUniformInstances => {
                                CountResolution::NonUniformInstances
                            }
                        },
                        value_kind: reference
                            .value_kind
                            .map(|kind| self.text(&kind.to_string()))
                            .transpose()?,
                    })
                })
                .transpose()?;
            dimensions.push(ArrayDimension {
                count: axis.count,
                packed: axis.packed,
                count_reference,
            });
        }
        Ok(dimensions)
    }

    pub(super) fn data_type(&mut self, kind: BasicType) -> Result<PrimitiveType, EngineeringError> {
        let (name, width_bits, max_length) = match kind {
            BasicType::Boolean => ("boolean", None, None),
            BasicType::Signed(bits) => ("signed", Some(bits), None),
            BasicType::Unsigned(bits) => ("unsigned", Some(bits), None),
            BasicType::Float(bits) => ("float", Some(bits), None),
            BasicType::DoublePosition => ("doublePosition", None, None),
            BasicType::TapCommand => ("tapCommand", None, None),
            BasicType::Quality => ("quality", None, None),
            BasicType::Timestamp => ("timestamp", None, None),
            BasicType::VisibleString(max) => ("visibleString", None, Some(max)),
            BasicType::Octets(max) => ("octets", None, Some(max)),
            BasicType::UnicodeString(max) => ("unicodeString", None, Some(max)),
            BasicType::EntryTime => ("entryTime", None, None),
            BasicType::Check => ("check", None, None),
            BasicType::ObjectReference => ("objectReference", None, None),
            BasicType::Currency => ("currency", None, None),
            BasicType::PhysicalCommunicationAddress => ("physicalCommunicationAddress", None, None),
            BasicType::TriggerOptions => ("triggerOptions", None, None),
            BasicType::ReportOptions => ("reportOptions", None, None),
            BasicType::SampledValueOptions => ("sampledValueOptions", None, None),
            BasicType::LogOptions => ("logOptions", None, None),
            BasicType::EntryId => ("entryId", None, None),
        };
        Ok(PrimitiveType {
            origin: PrimitiveOrigin::Declared,
            name: self.text(name)?,
            width_bits,
            max_length,
            wire_length: None,
            exponent_width_bits: None,
            binary_time_date: None,
        })
    }
    pub(super) fn observed_type(
        &mut self,
        kind: MmsScalar,
    ) -> Result<PrimitiveType, EngineeringError> {
        let mut descriptor = PrimitiveType {
            origin: PrimitiveOrigin::Observed,
            name: String::new(),
            width_bits: None,
            max_length: None,
            wire_length: None,
            exponent_width_bits: None,
            binary_time_date: None,
        };
        let name = match kind {
            MmsScalar::Boolean => "boolean",
            MmsScalar::Signed(width) => {
                descriptor.width_bits = Some(width);
                "signed"
            }
            MmsScalar::Unsigned(width) => {
                descriptor.width_bits = Some(width);
                "unsigned"
            }
            MmsScalar::FloatingPoint {
                format_width,
                exponent_width,
            } => {
                descriptor.width_bits = Some(format_width);
                descriptor.exponent_width_bits = Some(exponent_width);
                "floatingPoint"
            }
            MmsScalar::BitString(length) => {
                descriptor.wire_length = Some(length);
                "bitString"
            }
            MmsScalar::OctetString(length) => {
                descriptor.wire_length = Some(length);
                "octetString"
            }
            MmsScalar::VisibleString(length) => {
                descriptor.wire_length = Some(length);
                "visibleString"
            }
            MmsScalar::MmsString(length) => {
                descriptor.wire_length = Some(length);
                "mmsString"
            }
            MmsScalar::UtcTime => "utcTime",
            MmsScalar::BinaryTime { date } => {
                descriptor.binary_time_date = Some(date);
                "binaryTime"
            }
            MmsScalar::Bcd(width) => {
                descriptor.width_bits = Some(width);
                "bcd"
            }
            MmsScalar::GeneralizedTime => "generalizedTime",
            MmsScalar::ObjectIdentifier => "objectIdentifier",
        };
        descriptor.name = self.text(name)?;
        Ok(descriptor)
    }
}
#[cfg(test)]
mod native_member_tests {
    use super::PageBudget;
    use ng_gateway_domain::error::engineering::EngineeringError;
    use ng_proto_iec61850::mms::{
        alternate::{AlternateAccess, Entry, Selection},
        codec::{ObjectName, VariableDefinition},
    };
    use serde_json::json;
    use std::{borrow::Cow, error::Error};

    #[test]
    fn browsing_preserves_scope_named_aggregate_nested_range_and_zero_without_projection(
    ) -> Result<(), Box<dyn Error>> {
        let variable = VariableDefinition {
            name: ObjectName::Association(Cow::Borrowed("nativeValue")),
            alternate_access: Some(AlternateAccess {
                entries: vec![
                    Entry {
                        component_name: Some(Cow::Borrowed("output")),
                        selection: Selection::IndexRange {
                            low_index: 0,
                            count: 2,
                        },
                        nested: Some(AlternateAccess {
                            entries: vec![Entry {
                                component_name: None,
                                selection: Selection::Component(Cow::Borrowed("f")),
                                nested: None,
                            }],
                        }),
                    },
                    Entry {
                        component_name: None,
                        selection: Selection::Index(0),
                        nested: None,
                    },
                    Entry {
                        component_name: None,
                        selection: Selection::AllElements,
                        nested: None,
                    },
                ],
            }),
        };
        let view = PageBudget::new(16384).native_variable(&variable)?;
        let value = serde_json::to_value(view)?;
        assert_eq!(
            value["name"],
            json!({"kind":"association","item":"nativeValue"})
        );
        assert!(value["name"].get("domain").is_none());
        let entries = &value["alternate_access"]["entries"];
        assert_eq!(entries[0]["component_name"], "output");
        assert_eq!(
            entries[0]["selection"],
            json!({"kind":"indexRange","low_index":0,"count":2})
        );
        assert_eq!(
            entries[0]["nested"]["entries"][0]["selection"],
            json!({"kind":"component","name":"f"})
        );
        assert_eq!(entries[1]["selection"], json!({"kind":"index","index":0}));
        assert_eq!(entries[2]["selection"], json!({"kind":"allElements"}));
        assert!(matches!(
            PageBudget::new(512).native_variable(&variable),
            Err(EngineeringError::Capacity(_))
        ));
        Ok(())
    }
}
