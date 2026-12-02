//! Complete edition-qualified original records, decoded before gateway projection.

use crate::{
    error::Error,
    identity::{Di, Family, MeterType, Profile, Version},
    value::{Calendar, Decimal, Dimension, State, Status, Unit},
};
use bytes::Bytes;

/// Complete native field format, including the unit where present.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// Exact decimal with an optional physical dimension.
    Decimal {
        bytes: u8,
        decimals: u8,
        dimension: Option<Dimension>,
    },
    /// Financial decimal; the adapter must preserve exact decimal precision.
    Money { bytes: u8, decimals: u8 },
    /// Original local Gregorian calendar; no timezone is inferred.
    Calendar,
    /// Complete binary ST, including vendor bits and the second octet.
    Status,
    /// Original binary octet, such as a purchase sequence.
    Octet,
    /// A BCD calendar day in 01..31.
    Day,
}
impl Format {
    /// Complete width of one original field.
    pub fn bytes(self) -> usize {
        match self {
            Self::Decimal {
                bytes, dimension, ..
            } => usize::from(bytes) + usize::from(dimension.is_some()),
            Self::Money { bytes, .. } => usize::from(bytes),
            Self::Calendar => 7,
            Self::Status => 2,
            Self::Octet | Self::Day => 1,
        }
    }
}

/// Immutable native field identity and complete native encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Field {
    /// Stable engineering field key.
    pub key: &'static str,
    /// Complete original field format.
    pub format: Format,
}

/// Original fixed physical units for fields without a transmitted unit octet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixedUnit {
    /// Temperature in degrees Celsius.
    Celsius,
    /// Pressure in kilopascals, not megapascals.
    Kilopascal,
    /// Accumulated work time in hours.
    Hour,
    /// Price-table consumption in cubic metres.
    CubicMetre,
}
impl Field {
    const fn quantity(
        key: &'static str,
        bytes: u8,
        decimals: u8,
        dimension: Option<Dimension>,
    ) -> Self {
        Self {
            key,
            format: Format::Decimal {
                bytes,
                decimals,
                dimension,
            },
        }
    }
    const fn money(key: &'static str, bytes: u8) -> Self {
        Self {
            key,
            format: Format::Money { bytes, decimals: 2 },
        }
    }

    /// Fixed physical meaning established by the original field table.
    pub fn fixed_unit(self) -> Option<FixedUnit> {
        match self.key {
            "temperature" | "supply_temp" | "return_temp" => Some(FixedUnit::Celsius),
            "pressure" | "supply_pressure" | "return_pressure" => Some(FixedUnit::Kilopascal),
            "working_hours" => Some(FixedUnit::Hour),
            "volume_1" | "volume_2" => Some(FixedUnit::CubicMetre),
            _ => None,
        }
    }
}

/// One complete original record selected by profile, type and DI.
#[derive(Debug, Clone, Copy)]
pub struct Schema {
    profile: Profile,
    meter_type: MeterType,
    di: Di,
    fields: &'static [Field],
}
impl Schema {
    /// Select one audited complete record; unsupported identifiers never use a fallback schema.
    pub fn select(profile: Profile, meter_type: MeterType, di: Di) -> Result<Self, Error> {
        let family = meter_type.family();
        let fields = match (profile, family, di.0) {
            (Profile::YiduWaterV12, Family::Water, 0x901f) => WATER_901F,
            (Profile::YiduWaterV12, _, _) => {
                return Err(Error::Unsupported {
                    feature: "Yidu V1.2 qualifies water 901F only",
                });
            }
            (_, Family::Water | Family::Gas | Family::Other, 0x901f) => WATER_901F,
            (_, Family::Heat, 0x901f) => HEAT_901F,
            (Profile::Standard2018, Family::Water | Family::Gas | Family::Other, 0x911f) => {
                WATER_911F
            }
            (Profile::Standard2018, Family::Heat, 0x911f) => HEAT_911F,
            (_, Family::Heat, 0xd120..=0xd12b) => HEAT_HISTORY_1,
            (_, _, 0xd120..=0xd12b) => WATER_HISTORY,
            (Profile::Standard2018, Family::Heat, 0xd200..=0xd2ff) => HEAT_HISTORY_2,
            (Profile::Standard2018, _, 0xd200..=0xd2ff) => WATER_HISTORY,
            (Profile::Standard2018, Family::Heat, 0xd300..=0xd4ff) => HEAT_FREEZE,
            // Table 10 L=1AH includes DI(2) and SER(1); the five native fields occupy 23 bytes.
            (
                Profile::Standard2018,
                Family::Water | Family::Gas | Family::Other,
                0xd300..=0xd4ff,
            ) => WATER_FREEZE,
            (_, _, 0x8102) => PRICE,
            (_, _, 0x8103) => SETTLEMENT_DAY,
            (_, _, 0x8104) => READING_DAY,
            (_, _, 0x8105) => PURCHASE,
            _ => {
                return Err(Error::Unsupported {
                    feature: "unqualified profile/type/DI schema",
                });
            }
        };
        Ok(Self {
            profile,
            meter_type,
            di,
            fields,
        })
    }
    /// Borrow the complete original field list.
    pub fn fields(self) -> &'static [Field] {
        self.fields
    }
    /// Exact complete record width, excluding DI and SER.
    pub fn payload_bytes(self) -> usize {
        self.fields.iter().map(|field| field.format.bytes()).sum()
    }
    /// Original identifier retained independently of point projections.
    pub fn di(self) -> Di {
        self.di
    }
    /// Qualified original profile.
    pub fn profile(self) -> Profile {
        self.profile
    }
    /// Native edition fixed for control semantics.
    pub fn version(self) -> Version {
        self.profile.into()
    }
    /// Complete original meter type.
    pub fn meter_type(self) -> MeterType {
        self.meter_type
    }
    /// Validate every field in an owned, bounded original payload; field raw bytes share its storage.
    pub fn decode(self, input: Bytes) -> Result<Record, Error> {
        if input.len() != self.payload_bytes() {
            return Err(Error::Field {
                field: "exact complete record bytes",
                value: input.len() as u64,
            });
        }
        let mut values = Vec::with_capacity(self.fields.len());
        let mut offset = 0;
        for &field in self.fields {
            let raw = input.slice(offset..offset + field.format.bytes());
            offset += raw.len();
            let reserved = self.profile == Profile::YiduWaterV12
                && matches!(field.key, "settlement_flow" | "datetime");
            let state = if reserved {
                let valid = if field.key == "datetime" {
                    raw.as_ref() == [0; 7]
                } else {
                    raw[..4] == [0; 4] && raw[4] == 0x2c
                };
                if !valid {
                    return Err(Error::Unsupported {
                        feature: "Yidu V1.2 reserved field does not match its documented zero/unit pattern",
                    });
                }
                State::Unsupported
            } else if matches!(field.format, Format::Status | Format::Octet) {
                // ST and binary octets are not BCD quantities; FFFF is a valid raw vendor ST.
                State::Present(decode_field(self.profile, field.format, &raw)?)
            } else if let Some(marker) =
                State::<Value>::marker(&raw).filter(|_| self.profile != Profile::Standard2004)
            {
                marker
            } else {
                State::Present(decode_field(self.profile, field.format, &raw)?)
            };
            values.push(Observation { field, state, raw });
        }
        Ok(Record {
            schema: self,
            values,
        })
    }
}

/// Validated original value before host unit, calendar or SDK interpretation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Value {
    /// Exact mantissa, scale and optional original unit.
    Decimal { number: Decimal, unit: Option<Unit> },
    /// Exact financial decimal; never an intermediate float.
    Money(Decimal),
    /// Original source calendar without an invented timezone.
    Calendar(Calendar),
    /// Complete native ST word.
    Status(Status),
    /// Complete original binary octet or validated BCD day.
    Octet(u8),
}
/// Complete field observation, including its actual raw unavailable/error/reserved bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    /// Original field descriptor.
    pub field: Field,
    /// Exact native value or field availability.
    pub state: State<Value>,
    /// Original field octets, sharing the admitted frame storage.
    pub raw: Bytes,
}
/// Admitted complete native record; no projected subset can bypass validation.
#[derive(Debug)]
pub struct Record {
    schema: Schema,
    values: Vec<Observation>,
}
impl Record {
    /// Borrow complete field observations in original order.
    pub fn fields(&self) -> &[Observation] {
        &self.values
    }
    /// Borrow one field only after the complete record has been admitted.
    pub fn field(&self, key: &str) -> Option<&Observation> {
        self.values.iter().find(|value| value.field.key == key)
    }
    /// Original schema owning this complete record.
    pub fn schema(&self) -> Schema {
        self.schema
    }
}
fn decode_field(profile: Profile, format: Format, input: &[u8]) -> Result<Value, Error> {
    match format {
        Format::Decimal {
            bytes,
            decimals,
            dimension,
        } => {
            let number = wire_decimal(profile, &input[..usize::from(bytes)], decimals)?;
            let unit = if let Some(dimension) = dimension {
                let unit = Unit::from_wire(profile, input[usize::from(bytes)])?;
                if unit.dimension() != dimension {
                    return Err(Error::Field {
                        field: "unit dimension",
                        value: u64::from(u8::from(unit)),
                    });
                }
                Some(unit)
            } else {
                None
            };
            Ok(Value::Decimal { number, unit })
        }
        Format::Money { bytes, decimals } => {
            wire_decimal(profile, &input[..usize::from(bytes)], decimals).map(Value::Money)
        }
        Format::Calendar => Calendar::decode(input).map(Value::Calendar),
        Format::Status => Ok(Value::Status(Status(u16::from_le_bytes([
            input[0], input[1],
        ])))),
        Format::Octet => Ok(Value::Octet(input[0])),
        Format::Day => {
            let day = Decimal::decode(input, 0)?.mantissa;
            if !(1..=31).contains(&day) {
                return Err(Error::Field {
                    field: "BCD calendar day",
                    value: u64::from(input[0]),
                });
            }
            Ok(Value::Octet(day as u8))
        }
    }
}

/// Table 12 in the 2004 edition uses BCD digits throughout the numeric field.
fn wire_decimal(profile: Profile, input: &[u8], decimals: u8) -> Result<Decimal, Error> {
    if let Some(&last) = input
        .last()
        .filter(|last| profile == Profile::Standard2004 && **last & 0xf0 == 0xf0)
    {
        return Err(Error::Field {
            field: "CJ/T188-2004 Table 12 BCD high digit",
            value: u64::from(last),
        });
    }
    Decimal::decode(input, decimals)
}
const CALENDAR: Field = Field {
    key: "datetime",
    format: Format::Calendar,
};
const FREEZE_CALENDAR: Field = Field {
    key: "freeze_datetime",
    format: Format::Calendar,
};
const STATUS: Field = Field {
    key: "status",
    format: Format::Status,
};
const WATER_901F: &[Field] = &[
    Field::quantity("current_flow", 4, 2, Some(Dimension::Volume)),
    Field::quantity("settlement_flow", 4, 2, Some(Dimension::Volume)),
    CALENDAR,
    STATUS,
];
const WATER_911F: &[Field] = &[
    Field::quantity("current_flow", 4, 2, Some(Dimension::Volume)),
    Field::quantity("settlement_flow", 4, 2, Some(Dimension::Volume)),
    Field::quantity("flow_rate", 4, 4, Some(Dimension::Flow)),
    Field::quantity("temperature", 3, 2, None),
    Field::quantity("pressure", 3, 2, None),
    Field::quantity("working_hours", 3, 0, None),
    CALENDAR,
    STATUS,
];
const HEAT_901F: &[Field] = &[
    Field::quantity("settlement_heat", 4, 2, Some(Dimension::Energy)),
    Field::quantity("current_heat", 4, 2, Some(Dimension::Energy)),
    Field::quantity("heat_power", 4, 2, Some(Dimension::Power)),
    Field::quantity("flow_rate", 4, 4, Some(Dimension::Flow)),
    Field::quantity("cumulative_flow", 4, 2, Some(Dimension::Volume)),
    Field::quantity("supply_temp", 3, 2, None),
    Field::quantity("return_temp", 3, 2, None),
    Field::quantity("working_hours", 3, 0, None),
    CALENDAR,
    STATUS,
];
const HEAT_911F: &[Field] = &[
    Field::quantity("settlement_heat", 4, 2, Some(Dimension::Energy)),
    Field::quantity("settlement_cooling", 4, 2, Some(Dimension::Energy)),
    Field::quantity("current_heat", 4, 2, Some(Dimension::Energy)),
    Field::quantity("current_cooling", 4, 2, Some(Dimension::Energy)),
    Field::quantity("heat_power", 4, 2, Some(Dimension::Power)),
    Field::quantity("flow_rate", 4, 4, Some(Dimension::Flow)),
    Field::quantity("cumulative_flow", 4, 2, Some(Dimension::Volume)),
    Field::quantity("supply_temp", 3, 2, None),
    Field::quantity("return_temp", 3, 2, None),
    Field::quantity("supply_pressure", 3, 2, None),
    Field::quantity("return_pressure", 3, 2, None),
    Field::quantity("working_hours", 3, 0, None),
    CALENDAR,
    STATUS,
];
const WATER_HISTORY: &[Field] = &[Field::quantity(
    "settlement_flow",
    4,
    2,
    Some(Dimension::Volume),
)];
const HEAT_HISTORY_1: &[Field] = &[Field::quantity(
    "settlement_heat",
    4,
    2,
    Some(Dimension::Energy),
)];
const HEAT_HISTORY_2: &[Field] = &[
    Field::quantity("settlement_heat", 4, 2, Some(Dimension::Energy)),
    Field::quantity("settlement_cooling", 4, 2, Some(Dimension::Energy)),
    Field::quantity("settlement_flow", 4, 2, Some(Dimension::Volume)),
];
const WATER_FREEZE: &[Field] = &[
    FREEZE_CALENDAR,
    Field::quantity("cumulative_flow", 4, 2, Some(Dimension::Volume)),
    Field::quantity("flow_rate", 4, 4, Some(Dimension::Flow)),
    Field::quantity("temperature", 3, 2, None),
    Field::quantity("pressure", 3, 2, None),
];
const HEAT_FREEZE: &[Field] = &[
    FREEZE_CALENDAR,
    Field::quantity("frozen_heat", 4, 2, Some(Dimension::Energy)),
    Field::quantity("frozen_cooling", 4, 2, Some(Dimension::Energy)),
    Field::quantity("heat_power", 4, 2, Some(Dimension::Power)),
    Field::quantity("flow_rate", 4, 4, Some(Dimension::Flow)),
    Field::quantity("cumulative_flow", 4, 2, Some(Dimension::Volume)),
    Field::quantity("supply_temp", 3, 2, None),
    Field::quantity("return_temp", 3, 2, None),
    Field::quantity("supply_pressure", 3, 2, None),
    Field::quantity("return_pressure", 3, 2, None),
];
const PRICE: &[Field] = &[
    Field::money("price_1", 3),
    Field::quantity("volume_1", 3, 0, None),
    Field::money("price_2", 3),
    Field::quantity("volume_2", 3, 0, None),
    Field::money("price_3", 3),
];
const SETTLEMENT_DAY: &[Field] = &[Field {
    key: "settlement_day",
    format: Format::Day,
}];
const READING_DAY: &[Field] = &[Field {
    key: "reading_day",
    format: Format::Day,
}];
const PURCHASE: &[Field] = &[
    Field {
        key: "purchase_seq",
        format: Format::Octet,
    },
    Field::money("this_purchase", 4),
    Field::money("total_purchase", 4),
    Field::money("remaining_amount", 4),
    STATUS,
];
