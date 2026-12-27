//! Online MMS control-object structure, verified separately for each IED.
//!
//! `ctlModel` selects a service sequence, while the actual TypeSpecification
//! decides field presence and wire types. The returned value specification is
//! borrowed only during engineering verification; the runtime owner must keep
//! its own validated value shape before sending any control request.

use crate::{
    asn1::BitStringValue,
    ber::BitString,
    error::ProtocolError,
    mms::{
        codec::{ObjectName, Request, TypeComponent, TypeSpecification, VariableAccess},
        data::{BinaryTime, Data},
    },
};
use std::borrow::Cow;

use super::{ControlTimestamp, Origin};

/// The four immediate IEC control models that can issue an Oper service.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Model {
    DirectNormal,
    SelectNormal,
    DirectEnhanced,
    SelectEnhanced,
}

impl TryFrom<u8> for Model {
    type Error = ProtocolError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::DirectNormal),
            2 => Ok(Self::SelectNormal),
            3 => Ok(Self::DirectEnhanced),
            4 => Ok(Self::SelectEnhanced),
            _ => Err(ProtocolError::InvalidMms(
                "ctlModel is not an immediate control model",
            )),
        }
    }
}

/// Exact MMS timestamp type seen in one online control service structure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TimestampKind {
    Utc,
    Binary,
}

/// Field presence and time encoding of an online Oper, SBOw or Cancel value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ServiceLayout {
    operate_time: Option<TimestampKind>,
    origin_identifier_size: i32,
    control_number: bool,
    timestamp: TimestampKind,
}

impl ServiceLayout {
    /// Present operTm must be written, with zero for an immediate operation.
    pub const fn operate_time(self) -> Option<TimestampKind> {
        self.operate_time
    }

    /// ctlNum may be absent in an older online control-object shape.
    pub const fn has_control_number(self) -> bool {
        self.control_number
    }

    /// Exact positive length or negative maximum octet count from the online origin type.
    pub const fn origin_identifier_size(self) -> i32 {
        self.origin_identifier_size
    }

    /// Validate the origin identifier against the online MMS OctetString size.
    pub fn accepts_origin_identifier(self, length: usize) -> bool {
        let size = self.origin_identifier_size;
        if size > 0 {
            usize::try_from(size).ok() == Some(length)
        } else {
            u32::try_from(length).is_ok_and(|actual| actual <= size.unsigned_abs())
        }
    }

    /// T is resolved from its actual MMS type, independently of a version label.
    pub const fn timestamp(self) -> TimestampKind {
        self.timestamp
    }
}

/// Complete observed shape required to choose control service requests.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Layout {
    object: ControlObject,
    model: Model,
    operate: ServiceLayout,
    select_with_value: Option<ServiceLayout>,
    cancel: Option<ServiceLayout>,
}

/// An engineered MMS control object without its terminal service component.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ControlObject {
    domain: String,
    item: String,
}

impl ControlObject {
    /// Validate an MMS domain and CO object path before adding a service name.
    pub fn new(domain: &str, item: &str) -> Result<Self, ProtocolError> {
        let mut parts = item.split('$');
        if !identifier(domain)
            || item.len() > 255
            || parts.next().is_none_or(|part| !identifier(part))
            || parts.next() != Some("CO")
            || parts.next().is_none_or(|part| !identifier(part))
            || !parts.all(identifier)
            || matches!(
                item.rsplit('$').next(),
                Some("SBO" | "SBOw" | "Oper" | "Cancel")
            )
        {
            return Err(ProtocolError::InvalidMms(
                "invalid IEC control MMS object reference",
            ));
        }
        Ok(Self {
            domain: domain.to_owned(),
            item: item.to_owned(),
        })
    }

    /// Heap capacity retained by the two validated MMS identifiers.
    pub fn retained_backing_bytes(&self) -> Option<usize> {
        self.domain.capacity().checked_add(self.item.capacity())
    }

    /// MMS domain bound to this verified control object.
    pub fn domain(&self) -> &str {
        &self.domain
    }

    /// CO item without its terminal service name.
    pub fn item(&self) -> &str {
        &self.item
    }

    fn service_name(&self, service: &str) -> Result<ObjectName<'_>, ProtocolError> {
        if self
            .item
            .len()
            .checked_add(service.len() + 1)
            .is_none_or(|length| length > 255)
        {
            return Err(ProtocolError::InvalidMms(
                "control MMS service item exceeds 255 octets",
            ));
        }
        Ok(ObjectName::Domain {
            domain: Cow::Borrowed(&self.domain),
            item: Cow::Owned(format!("{}${service}", self.item)),
        })
    }
}

/// Values shared by Oper, SBOw and Cancel for one immediate operation.
pub struct ControlFields<'a> {
    /// Value already checked against the online ctlVal TypeSpecification.
    pub value: Data<'a>,
    /// Operator origin to carry unchanged through each control phase.
    pub origin: Origin<'a>,
    /// Required exactly when the online service has ctlNum.
    pub control_number: Option<u8>,
    /// T with its exact verified online MMS encoding.
    pub timestamp: ControlTimestamp,
    /// IEC test flag selected for this operation.
    pub test: bool,
}

/// SelectWithValue and Operate carry the two IEC Check bits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Checks {
    /// First bit: synchronism check.
    pub synchronism: bool,
    /// Second bit: interlocking check.
    pub interlocking: bool,
}

impl Checks {
    fn as_mms<'a>(self) -> Result<BitStringValue<'a>, ProtocolError> {
        let bytes: &'static [u8] = match (self.synchronism, self.interlocking) {
            (false, false) => &[0x00],
            (false, true) => &[0x40],
            (true, false) => &[0x80],
            (true, true) => &[0xc0],
        };
        Ok(BitString::new(6, bytes)?.into())
    }
}

/// The two immediate control services that carry a Check field.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CheckedPhase {
    SelectWithValue,
    Operate,
}

fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 255
        && value.bytes().all(|byte| {
            (0x21..=0x7e).contains(&byte) && !matches!(byte, b'$' | b'/' | b'.' | b'[' | b']')
        })
}

fn structure<'spec, 'wire>(
    specification: &'spec TypeSpecification<'wire>,
) -> Result<&'spec [TypeComponent<'wire>], ProtocolError> {
    let TypeSpecification::Structure {
        packed: false,
        components,
    } = specification
    else {
        return Err(ProtocolError::InvalidMms(
            "control service requires an unpacked MMS structure",
        ));
    };
    Ok(components)
}

fn named<'spec, 'wire>(
    component: Option<&'spec TypeComponent<'wire>>,
    name: &'static str,
) -> Result<&'spec TypeSpecification<'wire>, ProtocolError> {
    let component = component.ok_or(ProtocolError::InvalidMms(
        "control service field is missing",
    ))?;
    if component.name.as_deref() != Some(name) {
        return Err(ProtocolError::InvalidMms(
            "control service field order or name differs",
        ));
    }
    Ok(&component.specification)
}

fn timestamp(specification: &TypeSpecification<'_>) -> Result<TimestampKind, ProtocolError> {
    match specification {
        TypeSpecification::UtcTime => Ok(TimestampKind::Utc),
        TypeSpecification::BinaryTime(true) => Ok(TimestampKind::Binary),
        _ => Err(ProtocolError::InvalidMms(
            "control timestamp is not UTC or six-octet BinaryTime",
        )),
    }
}

fn origin(specification: &TypeSpecification<'_>) -> Result<i32, ProtocolError> {
    let components = structure(specification)?;
    if components.len() != 2
        || !matches!(
            named(components.first(), "orCat")?,
            TypeSpecification::Integer(8)
        )
    {
        return Err(ProtocolError::InvalidMms(
            "control origin structure or field types differ",
        ));
    }
    match named(components.get(1), "orIdent")? {
        TypeSpecification::OctetString(size) if (1..=64).contains(&size.unsigned_abs()) => {
            Ok(*size)
        }
        _ => Err(ProtocolError::InvalidMms(
            "control origin identifier is not a bounded OctetString",
        )),
    }
}

fn service<'s, 'wire>(
    specification: &'s TypeSpecification<'wire>,
    has_check: bool,
) -> Result<(ServiceLayout, &'s TypeSpecification<'wire>, &'s str), ProtocolError> {
    let components = structure(specification)?;
    let allowed = if has_check { 5..=7 } else { 4..=6 };
    if !allowed.contains(&components.len()) {
        return Err(ProtocolError::InvalidMms(
            "control service structure has an invalid field count",
        ));
    }
    let mut fields = components.iter();
    let value = fields
        .next()
        .ok_or(ProtocolError::InvalidMms("control value field is missing"))?;
    let value_name = value
        .name
        .as_deref()
        .filter(|name| matches!(*name, "ctlVal" | "setMag"))
        .ok_or(ProtocolError::InvalidMms(
            "control value is not ctlVal or setMag",
        ))?;
    let next = fields
        .next()
        .ok_or(ProtocolError::InvalidMms("control origin is missing"))?;
    let (operate_time, origin_field) = if next.name.as_deref() == Some("operTm") {
        (
            Some(timestamp(&next.specification)?),
            fields
                .next()
                .ok_or(ProtocolError::InvalidMms("control origin is missing"))?,
        )
    } else {
        (None, next)
    };
    let origin_identifier_size = origin(named(Some(origin_field), "origin")?)?;
    let next = fields
        .next()
        .ok_or(ProtocolError::InvalidMms("control timestamp is missing"))?;
    let (control_number, time_field) = if next.name.as_deref() == Some("ctlNum") {
        if !matches!(next.specification, TypeSpecification::Unsigned(8)) {
            return Err(ProtocolError::InvalidMms("control ctlNum is not UINT8"));
        }
        (
            true,
            fields
                .next()
                .ok_or(ProtocolError::InvalidMms("control timestamp is missing"))?,
        )
    } else {
        (false, next)
    };
    let time = timestamp(named(Some(time_field), "T")?)?;
    if !matches!(named(fields.next(), "Test")?, TypeSpecification::Boolean) {
        return Err(ProtocolError::InvalidMms("control Test is not Boolean"));
    }
    if has_check
        && !matches!(named(fields.next(), "Check")?, TypeSpecification::BitString(size) if size.unsigned_abs() == 2)
    {
        return Err(ProtocolError::InvalidMms(
            "control Check is not a two-bit BitString",
        ));
    }
    if fields.next().is_some() {
        return Err(ProtocolError::InvalidMms(
            "control service has unsupported trailing fields",
        ));
    }
    Ok((
        ServiceLayout {
            operate_time,
            origin_identifier_size,
            control_number,
            timestamp: time,
        },
        &value.specification,
        value_name,
    ))
}

impl Layout {
    /// The exact MMS object for which this layout was verified.
    pub fn object(&self) -> &ControlObject {
        &self.object
    }

    /// The ctlModel value that was verified with this online structure.
    pub const fn model(&self) -> Model {
        self.model
    }

    /// Verified Oper wire shape.
    pub const fn operate(&self) -> ServiceLayout {
        self.operate
    }

    /// Verified SBOw wire shape when this model supports select-with-value.
    pub const fn select_with_value(&self) -> Option<ServiceLayout> {
        self.select_with_value
    }

    /// Verified Cancel wire shape when the object declares it.
    pub const fn cancel_layout(&self) -> Option<ServiceLayout> {
        self.cancel
    }

    /// Verify the actual CO type for an observed ctlModel and return its ctlVal
    /// specification so the driver can compile one owned value shape.
    pub fn from_type<'s, 'wire>(
        object: ControlObject,
        model: Model,
        specification: &'s TypeSpecification<'wire>,
    ) -> Result<(Self, &'s TypeSpecification<'wire>), ProtocolError> {
        let components = structure(specification)?;
        if components.is_empty() || components.len() > 4 {
            return Err(ProtocolError::InvalidMms(
                "control object has an invalid service count",
            ));
        }
        let mut select = None;
        let mut select_with_value = None;
        let mut operate = None;
        let mut cancel = None;
        for component in components {
            match component.name.as_deref() {
                Some("SBO") if select.is_none() => {
                    if !matches!(component.specification, TypeSpecification::VisibleString(size) if (1..=1024).contains(&size.unsigned_abs()))
                    {
                        return Err(ProtocolError::InvalidMms(
                            "SBO is not a bounded VisibleString",
                        ));
                    }
                    select = Some(());
                }
                Some("SBOw") if select_with_value.is_none() => {
                    select_with_value = Some(service(&component.specification, true)?);
                }
                Some("Oper") if operate.is_none() => {
                    operate = Some(service(&component.specification, true)?);
                }
                Some("Cancel") if cancel.is_none() => {
                    cancel = Some(service(&component.specification, false)?);
                }
                _ => {
                    return Err(ProtocolError::InvalidMms(
                        "control object has an unknown or duplicate service",
                    ))
                }
            }
        }
        let (operate_layout, value_specification, value_name) =
            operate.ok_or(ProtocolError::InvalidMms("control object lacks Oper"))?;
        let expects_select = matches!(model, Model::SelectNormal | Model::SelectEnhanced);
        if select.is_some() != matches!(model, Model::SelectNormal)
            || select_with_value.is_some() != matches!(model, Model::SelectEnhanced)
            || (expects_select && cancel.is_none())
        {
            return Err(ProtocolError::InvalidMms(
                "control service set differs from ctlModel",
            ));
        }
        for (layout, value, name) in [select_with_value, cancel].into_iter().flatten() {
            if layout.operate_time != operate_layout.operate_time
                || layout.origin_identifier_size != operate_layout.origin_identifier_size
                || layout.control_number != operate_layout.control_number
                || layout.timestamp != operate_layout.timestamp
                || value != value_specification
                || name != value_name
            {
                return Err(ProtocolError::InvalidMms(
                    "control service structures disagree",
                ));
            }
        }
        Ok((
            Self {
                object,
                model,
                operate: operate_layout,
                select_with_value: select_with_value.map(|entry| entry.0),
                cancel: cancel.map(|entry| entry.0),
            },
            value_specification,
        ))
    }

    /// Construct Select as an MMS Read of SBO for a normal-security SBO model.
    pub fn select(&self) -> Result<Request<'_>, ProtocolError> {
        if self.model != Model::SelectNormal {
            return Err(ProtocolError::InvalidMms(
                "ctlModel does not permit SBO Select",
            ));
        }
        Ok(Request::Read {
            specification_with_result: false,
            access: VariableAccess::Explicit(
                vec![self.object.service_name("SBO")?]
                    .into_iter()
                    .map(Into::into)
                    .collect(),
            ),
        })
    }

    /// Construct an immediate SBOw or Oper Write from the verified online shape.
    pub fn checked_write<'a>(
        &'a self,
        phase: CheckedPhase,
        fields: ControlFields<'a>,
        checks: Checks,
    ) -> Result<Request<'a>, ProtocolError> {
        let (service, layout) = match phase {
            CheckedPhase::SelectWithValue => (
                "SBOw",
                self.select_with_value.ok_or(ProtocolError::InvalidMms(
                    "ctlModel does not permit SelectWithValue",
                ))?,
            ),
            CheckedPhase::Operate => ("Oper", self.operate),
        };
        let mut values = common_fields(layout, fields)?;
        values.push(Data::BitString(checks.as_mms()?));
        write(&self.object, service, values)
    }

    /// Construct Cancel only when the online control object actually declares it.
    pub fn cancel<'a>(&'a self, fields: ControlFields<'a>) -> Result<Request<'a>, ProtocolError> {
        let layout = self.cancel.ok_or(ProtocolError::InvalidMms(
            "control object does not declare Cancel",
        ))?;
        write(&self.object, "Cancel", common_fields(layout, fields)?)
    }
}

fn common_fields<'a>(
    layout: ServiceLayout,
    fields: ControlFields<'a>,
) -> Result<Vec<Data<'a>>, ProtocolError> {
    if fields.origin.category > 8
        || !layout.accepts_origin_identifier(fields.origin.identifier.len())
    {
        return Err(ProtocolError::InvalidMms(
            "control origin is outside IEC bounds",
        ));
    }
    if layout.control_number != fields.control_number.is_some() {
        return Err(ProtocolError::InvalidMms(
            "control number presence differs from online structure",
        ));
    }
    let timestamp = match (layout.timestamp, fields.timestamp) {
        (TimestampKind::Utc, ControlTimestamp::Utc(bytes)) => Data::UtcTime(bytes),
        (TimestampKind::Binary, ControlTimestamp::Binary(bytes)) => {
            Data::BinaryTime(BinaryTime::TimeAndDate(bytes))
        }
        _ => {
            return Err(ProtocolError::InvalidMms(
                "control T format differs from online structure",
            ))
        }
    };
    let mut result = Vec::with_capacity(5 + usize::from(layout.operate_time.is_some()));
    result.push(fields.value);
    if let Some(kind) = layout.operate_time {
        result.push(match kind {
            TimestampKind::Utc => Data::UtcTime([0; 8]),
            TimestampKind::Binary => Data::BinaryTime(BinaryTime::TimeAndDate([0; 6])),
        });
    }
    result.push(Data::Structure(vec![
        Data::Integer(i128::from(fields.origin.category)),
        Data::OctetString(fields.origin.identifier),
    ]));
    if let Some(number) = fields.control_number {
        result.push(Data::Unsigned(u128::from(number)));
    }
    result.push(timestamp);
    result.push(Data::Boolean(fields.test));
    Ok(result)
}

fn write<'a>(
    object: &'a ControlObject,
    service: &str,
    values: Vec<Data<'a>>,
) -> Result<Request<'a>, ProtocolError> {
    Ok(Request::Write {
        access: VariableAccess::Explicit(
            vec![object.service_name(service)?]
                .into_iter()
                .map(Into::into)
                .collect(),
        ),
        values: vec![Data::Structure(values)],
    })
}
