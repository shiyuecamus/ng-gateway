//! Exact MMS BRCB/URCB type and value descriptions discovered online.
//!
//! Optional attributes are identified by their named TypeSpecification, never
//! by an assumed edition or fixed structure offset. Owner is diagnostic data;
//! only a completed reservation/enable operation can prove this client's use.

use super::ReportedOptions;
use crate::{
    asn1::BitStringValue,
    error::ProtocolError,
    mms::{
        codec::TypeSpecification,
        data::{BinaryTime, Data},
    },
};

const FIELD_COUNT: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Buffered,
    Unbuffered,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Field {
    RptId,
    RptEna,
    Resv,
    DatSet,
    ConfRev,
    OptFlds,
    BufTm,
    SqNum,
    TrgOps,
    IntgPd,
    Gi,
    PurgeBuf,
    EntryId,
    TimeOfEntry,
    ResvTms,
    Owner,
}

impl Field {
    fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "RptID" => Self::RptId,
            "RptEna" => Self::RptEna,
            "Resv" => Self::Resv,
            "DatSet" => Self::DatSet,
            "ConfRev" => Self::ConfRev,
            "OptFlds" => Self::OptFlds,
            "BufTm" => Self::BufTm,
            "SqNum" => Self::SqNum,
            "TrgOps" => Self::TrgOps,
            "IntgPd" => Self::IntgPd,
            "GI" => Self::Gi,
            "PurgeBuf" => Self::PurgeBuf,
            "EntryID" => Self::EntryId,
            "TimeofEntry" => Self::TimeOfEntry,
            "ResvTms" => Self::ResvTms,
            "Owner" => Self::Owner,
            _ => return None,
        })
    }

    const fn index(self) -> usize {
        self as usize
    }

    const fn allowed(self, kind: Kind) -> bool {
        !matches!(
            (kind, self),
            (Kind::Buffered, Self::Resv)
                | (
                    Kind::Unbuffered,
                    Self::PurgeBuf | Self::EntryId | Self::TimeOfEntry | Self::ResvTms
                )
        )
    }

    const fn required(kind: Kind) -> &'static [Self] {
        match kind {
            Kind::Buffered => &[
                Self::RptId,
                Self::RptEna,
                Self::DatSet,
                Self::ConfRev,
                Self::OptFlds,
                Self::BufTm,
                Self::SqNum,
                Self::TrgOps,
                Self::IntgPd,
                Self::Gi,
                Self::PurgeBuf,
                Self::EntryId,
                Self::TimeOfEntry,
            ],
            Kind::Unbuffered => &[
                Self::RptId,
                Self::RptEna,
                Self::Resv,
                Self::DatSet,
                Self::ConfRev,
                Self::OptFlds,
                Self::BufTm,
                Self::SqNum,
                Self::TrgOps,
                Self::IntgPd,
                Self::Gi,
            ],
        }
    }

    fn type_matches(self, kind: Kind, specification: &TypeSpecification<'_>) -> bool {
        match (self, specification) {
            (Self::RptId | Self::DatSet, TypeSpecification::VisibleString(_)) => true,
            (Self::RptEna | Self::Resv | Self::Gi | Self::PurgeBuf, TypeSpecification::Boolean) => {
                true
            }
            (Self::ConfRev | Self::BufTm | Self::IntgPd, TypeSpecification::Unsigned(32)) => true,
            (Self::SqNum, TypeSpecification::Unsigned(bits)) => {
                *bits == if kind == Kind::Buffered { 16 } else { 8 }
            }
            (Self::OptFlds, TypeSpecification::BitString(size)) => size.unsigned_abs() == 10,
            (Self::TrgOps, TypeSpecification::BitString(size)) => size.unsigned_abs() == 6,
            (Self::EntryId, TypeSpecification::OctetString(size)) => size.unsigned_abs() == 8,
            (Self::TimeOfEntry, TypeSpecification::BinaryTime(true)) => true,
            // TISSUE 1155 corrects the Ed2 mapping's unsigned typo. -1 means
            // preconfigured reservation and must survive decoding exactly.
            (Self::ResvTms, TypeSpecification::Integer(16)) => true,
            (Self::Owner, TypeSpecification::OctetString(size)) => {
                (1..=64).contains(&size.unsigned_abs())
            }
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Triggers {
    pub data_change: bool,
    pub quality_change: bool,
    pub data_update: bool,
    pub integrity: bool,
    pub general_interrogation: bool,
}

impl Triggers {
    fn from_bits(value: &BitStringValue<'_>) -> Result<Self, ProtocolError> {
        let bits = value.as_bits()?;
        if bits.len() != 6 || bits.bit(0) != Some(false) {
            return Err(ProtocolError::InvalidMms(
                "RCB TrgOps must have six bits and a clear reserved bit",
            ));
        }
        Ok(Self {
            data_change: bits.bit(1) == Some(true),
            quality_change: bits.bit(2) == Some(true),
            data_update: bits.bit(3) == Some(true),
            integrity: bits.bit(4) == Some(true),
            general_interrogation: bits.bit(5) == Some(true),
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Layout {
    kind: Kind,
    fields: [Option<usize>; FIELD_COUNT],
    value_count: usize,
}

impl Layout {
    pub fn from_type(
        kind: Kind,
        specification: &TypeSpecification<'_>,
    ) -> Result<Self, ProtocolError> {
        let TypeSpecification::Structure {
            packed: false,
            components,
        } = specification
        else {
            return Err(ProtocolError::InvalidMms(
                "RCB must have an unpacked MMS structure",
            ));
        };
        if components.len() > FIELD_COUNT {
            return Err(ProtocolError::LimitExceeded {
                resource: "RCB structure fields",
                limit: FIELD_COUNT,
            });
        }
        let mut fields = [None; FIELD_COUNT];
        for (position, component) in components.iter().enumerate() {
            let field = component.name.as_deref().and_then(Field::from_name).ok_or(
                ProtocolError::InvalidMms("unnamed or unsupported RCB field"),
            )?;
            if !field.allowed(kind) || !field.type_matches(kind, &component.specification) {
                return Err(ProtocolError::InvalidMms(
                    "RCB field has an unsupported type or kind",
                ));
            }
            if fields[field.index()].replace(position).is_some() {
                return Err(ProtocolError::InvalidMms("duplicate RCB field"));
            }
        }
        if Field::required(kind)
            .iter()
            .any(|field| fields[field.index()].is_none())
        {
            return Err(ProtocolError::InvalidMms(
                "RCB is missing a mandatory field",
            ));
        }
        Ok(Self {
            kind,
            fields,
            value_count: components.len(),
        })
    }

    pub const fn kind(&self) -> Kind {
        self.kind
    }

    pub fn has_reservation_time(&self) -> bool {
        self.fields[Field::ResvTms.index()].is_some()
    }

    pub fn has_owner(&self) -> bool {
        self.fields[Field::Owner.index()].is_some()
    }

    fn value<'a, 'wire>(
        &self,
        values: &'a [Data<'wire>],
        field: Field,
    ) -> Result<Option<&'a Data<'wire>>, ProtocolError> {
        self.fields[field.index()]
            .map(|index| {
                values
                    .get(index)
                    .ok_or(ProtocolError::InvalidMms("RCB field/value count mismatch"))
            })
            .transpose()
    }

    fn required<'a, 'wire>(
        &self,
        values: &'a [Data<'wire>],
        field: Field,
    ) -> Result<&'a Data<'wire>, ProtocolError> {
        self.value(values, field)?
            .ok_or(ProtocolError::InvalidMms("required RCB field is absent"))
    }

    pub fn read<'a>(&self, data: &'a Data<'_>) -> Result<State<'a>, ProtocolError> {
        let Data::Structure(values) = data else {
            return Err(ProtocolError::InvalidMms(
                "RCB Read result must be a structure",
            ));
        };
        if values.len() != self.value_count {
            return Err(ProtocolError::InvalidMms("RCB field/value count mismatch"));
        }
        let report_id = visible(self.required(values, Field::RptId)?)?;
        let enabled = boolean(self.required(values, Field::RptEna)?)?;
        let reservation = self.value(values, Field::Resv)?.map(boolean).transpose()?;
        let data_set = visible(self.required(values, Field::DatSet)?)?;
        let conf_rev = unsigned32(self.required(values, Field::ConfRev)?)?;
        let mut options = match self.required(values, Field::OptFlds)? {
            Data::BitString(bits) => ReportedOptions::try_from(bits.clone())?,
            _ => return Err(ProtocolError::InvalidMms("RCB OptFlds is not a BIT STRING")),
        };
        // A peer can retain the last report's segmentation bit in RCB readback.
        // Segmentation is interpreted independently in each InformationReport.
        options.segmentation = false;
        let buffer_time_ms = unsigned32(self.required(values, Field::BufTm)?)?;
        let sequence_number = match self.required(values, Field::SqNum)? {
            Data::Unsigned(value) => {
                let number = u16::try_from(*value)
                    .map_err(|_| ProtocolError::InvalidMms("RCB SqNum exceeds Unsigned16"))?;
                if self.kind == Kind::Unbuffered && number > u16::from(u8::MAX) {
                    return Err(ProtocolError::InvalidMms("URCB SqNum exceeds Unsigned8"));
                }
                number
            }
            _ => return Err(ProtocolError::InvalidMms("RCB SqNum is not Unsigned")),
        };
        let triggers = match self.required(values, Field::TrgOps)? {
            Data::BitString(bits) => Triggers::from_bits(bits)?,
            _ => return Err(ProtocolError::InvalidMms("RCB TrgOps is not a BIT STRING")),
        };
        let integrity_period_ms = unsigned32(self.required(values, Field::IntgPd)?)?;
        let general_interrogation = boolean(self.required(values, Field::Gi)?)?;
        let purge_buffer = self
            .value(values, Field::PurgeBuf)?
            .map(boolean)
            .transpose()?;
        let entry_id = self
            .value(values, Field::EntryId)?
            .map(octets)
            .transpose()?;
        if entry_id.is_some_and(|entry| entry.len() != 8) {
            return Err(ProtocolError::InvalidMms(
                "RCB EntryID must contain eight octets",
            ));
        }
        let time_of_entry = self
            .value(values, Field::TimeOfEntry)?
            .map(|value| match value {
                Data::BinaryTime(BinaryTime::TimeAndDate(bytes)) => Ok(*bytes),
                _ => Err(ProtocolError::InvalidMms(
                    "RCB TimeofEntry must be BinaryTime",
                )),
            })
            .transpose()?;
        let reservation_time_seconds = self
            .value(values, Field::ResvTms)?
            .map(|value| match value {
                Data::Integer(seconds) => i16::try_from(*seconds)
                    .ok()
                    .filter(|seconds| *seconds >= -1)
                    .ok_or(ProtocolError::InvalidMms(
                        "RCB ResvTms is outside INT16/-1 range",
                    )),
                _ => Err(ProtocolError::InvalidMms(
                    "RCB ResvTms must be signed Integer",
                )),
            })
            .transpose()?;
        let owner = self.value(values, Field::Owner)?.map(octets).transpose()?;
        Ok(State {
            kind: self.kind,
            report_id,
            enabled,
            reservation,
            data_set,
            conf_rev,
            options,
            buffer_time_ms,
            sequence_number,
            triggers,
            integrity_period_ms,
            general_interrogation,
            purge_buffer,
            entry_id,
            time_of_entry,
            reservation_time_seconds,
            owner,
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct State<'a> {
    pub kind: Kind,
    pub report_id: &'a str,
    pub enabled: bool,
    pub reservation: Option<bool>,
    pub data_set: &'a str,
    pub conf_rev: u32,
    /// Configured options observed in the RCB, excluding the report-only segmentation bit.
    pub options: ReportedOptions,
    pub buffer_time_ms: u32,
    pub sequence_number: u16,
    pub triggers: Triggers,
    pub integrity_period_ms: u32,
    pub general_interrogation: bool,
    pub purge_buffer: Option<bool>,
    pub entry_id: Option<&'a [u8]>,
    pub time_of_entry: Option<[u8; 6]>,
    pub reservation_time_seconds: Option<i16>,
    /// Diagnostic only; never proof that this client owns or may steal an RCB.
    pub owner: Option<&'a [u8]>,
}

impl State<'_> {
    /// Compare configuration witnesses while allowing report and reservation state to advance.
    /// This detects changes across a capture interval; it does not imply an atomic IED snapshot.
    pub fn configuration_matches(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.report_id == other.report_id
            && self.data_set == other.data_set
            && self.conf_rev == other.conf_rev
            && self.options == other.options
            && self.buffer_time_ms == other.buffer_time_ms
            && self.triggers == other.triggers
            && self.integrity_period_ms == other.integrity_period_ms
    }

    pub fn validate_reporting_options(&self) -> Result<(), ProtocolError> {
        if self.report_id.is_empty()
            || self.data_set.is_empty()
            || self.conf_rev == 0
            || !self.options.sequence_number
            || !self.options.data_set_name
            || !self.options.reason_for_inclusion
            || !self.options.conf_rev
        {
            return Err(ProtocolError::InvalidMms(
                "RCB lacks the identity or options required for latest-state reporting",
            ));
        }
        match self.kind {
            Kind::Buffered if !self.options.buffer_overflow || !self.options.entry_id => {
                Err(ProtocolError::InvalidMms(
                    "BRCB must expose overflow and EntryID to this report source",
                ))
            }
            Kind::Unbuffered if self.options.buffer_overflow || self.options.entry_id => Err(
                ProtocolError::InvalidMms("URCB must not advertise buffered-only report options"),
            ),
            _ => Ok(()),
        }
    }
}

fn visible<'a>(value: &'a Data<'_>) -> Result<&'a str, ProtocolError> {
    match value {
        Data::VisibleString(value) => Ok(value),
        _ => Err(ProtocolError::InvalidMms("RCB field must be VisibleString")),
    }
}

fn boolean(value: &Data<'_>) -> Result<bool, ProtocolError> {
    match value {
        Data::Boolean(value) => Ok(*value),
        _ => Err(ProtocolError::InvalidMms("RCB field must be Boolean")),
    }
}

fn unsigned32(value: &Data<'_>) -> Result<u32, ProtocolError> {
    match value {
        Data::Unsigned(value) => u32::try_from(*value)
            .map_err(|_| ProtocolError::InvalidMms("RCB Unsigned field exceeds 32 bits")),
        _ => Err(ProtocolError::InvalidMms("RCB field must be Unsigned")),
    }
}

fn octets<'a>(value: &'a Data<'_>) -> Result<&'a [u8], ProtocolError> {
    match value {
        Data::OctetString(value) => Ok(value),
        _ => Err(ProtocolError::InvalidMms("RCB field must be OctetString")),
    }
}
