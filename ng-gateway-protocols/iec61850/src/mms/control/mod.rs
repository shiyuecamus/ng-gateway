//! IEC 61850-8-1 control InformationReport shapes over MMS.
//!
//! Classification is not authorization or command completion. A live control
//! owner must also verify its association, engineered object, origin, ctlNum,
//! service phase and online Oper type before recording termination.

pub mod layout;
pub mod operation;

use super::{
    codec::{InformationReport, ObjectName, VariableAccess},
    data::{AccessResult, BinaryTime, Data},
};
use crate::{asn1::BitStringValue, error::ProtocolError};
use std::borrow::Cow;

/// Stable MMS scope of one observed control service object.
#[derive(Debug, PartialEq, Eq)]
pub struct ControlReference<'a> {
    /// MMS domain that owns the control service object.
    pub domain: Cow<'a, str>,
    /// Dollar-separated MMS item ending in a control service name.
    pub item: Cow<'a, str>,
}

/// Diagnostic identity carried by an unconfirmed LastApplError.
#[derive(Debug, PartialEq, Eq)]
pub struct Origin<'a> {
    /// IEC origin category code, preserved as an exact protocol value.
    pub category: u8,
    /// Origin identifier bytes without a text or encoding assumption.
    pub identifier: Cow<'a, [u8]>,
}

/// Raw IEC application diagnosis. Error/addCause numbers remain exact.
#[derive(Debug, PartialEq, Eq)]
pub struct LastApplicationError<'a> {
    /// Full domain/item reference supplied by the remote peer.
    pub object_reference: Cow<'a, str>,
    /// Exact IEC application error number.
    pub error: i32,
    /// Origin supplied with the rejected operation.
    pub origin: Origin<'a>,
    /// Control number supplied with the rejected operation.
    pub control_number: u8,
    /// Exact IEC additional-cause number.
    pub additional_cause: i32,
}

/// Exact observed timestamp format; the selected Edition is verified elsewhere.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlTimestamp {
    Utc([u8; 8]),
    Binary([u8; 6]),
}

/// Typed Oper payload, still requiring a verified online ctlVal specification.
#[derive(Debug, PartialEq, Eq)]
pub struct Operate<'a> {
    /// Remote control value, pending verification against the online type.
    pub control_value: Data<'a>,
    /// Optional time-activation field with its exact observed wire format.
    pub operate_time: Option<ControlTimestamp>,
    /// Origin carried by the observed Oper structure.
    pub origin: Origin<'a>,
    /// Optional control number carried by the observed Oper structure.
    pub control_number: Option<u8>,
    /// Timestamp format and exact bytes carried by the remote peer.
    pub timestamp: ControlTimestamp,
    /// IEC test flag carried by the observed operation.
    pub test: bool,
    /// Two-bit IEC check field retained in MMS form.
    pub check: BitStringValue<'a>,
}

/// Wire form only. A positive Oper report still needs in-flight correlation.
#[derive(Debug, PartialEq, Eq)]
pub enum ControlReport<'a> {
    /// Optional or required diagnosis preceding a negative Write response.
    ApplicationError(LastApplicationError<'a>),
    /// One Oper value is positive; LastApplError followed by Oper is negative.
    CommandTermination {
        /// MMS object whose operation terminated.
        object: ControlReference<'a>,
        /// Observed Oper service fields for later owner correlation.
        operate: Operate<'a>,
        /// Error diagnosis present only in the negative wire form.
        error: Option<LastApplicationError<'a>>,
    },
}

fn valid_reference(domain: &str, item: &str) -> bool {
    let mut parts = item.split('$');
    !domain.is_empty()
        && !domain.contains('/')
        && parts.next().is_some_and(|part| !part.is_empty())
        && parts.next() == Some("CO")
        && parts.all(|part| !part.is_empty())
        && item.split('$').count() >= 4
        && matches!(item.rsplit_once('$'), Some((prefix, service)) if !prefix.is_empty() && matches!(service, "Oper" | "SBOw" | "Cancel"))
}

fn reference<'a>(
    domain: Cow<'a, str>,
    item: Cow<'a, str>,
) -> Result<ControlReference<'a>, ProtocolError> {
    if !valid_reference(&domain, &item) {
        return Err(ProtocolError::InvalidMms(
            "invalid IEC control MMS reference",
        ));
    }
    Ok(ControlReference { domain, item })
}

fn successful<'a>(result: AccessResult<'a>) -> Result<Data<'a>, ProtocolError> {
    match result {
        AccessResult::Success(value) => Ok(value),
        AccessResult::Failure(_) => Err(ProtocolError::InvalidMms(
            "control InformationReport contains an access failure",
        )),
    }
}

fn integer(value: Data<'_>, field: &'static str) -> Result<i32, ProtocolError> {
    let Data::Integer(value) = value else {
        return Err(ProtocolError::InvalidMms(field));
    };
    i32::try_from(value).map_err(|_| ProtocolError::InvalidMms(field))
}

fn parse_timestamp(value: Data<'_>) -> Result<ControlTimestamp, ProtocolError> {
    match value {
        Data::UtcTime(time) => Ok(ControlTimestamp::Utc(time)),
        Data::BinaryTime(BinaryTime::TimeAndDate(time)) => Ok(ControlTimestamp::Binary(time)),
        _ => Err(ProtocolError::InvalidMms(
            "control time is not UTC or six-octet BinaryTime",
        )),
    }
}

fn origin<'a>(value: Data<'a>) -> Result<Origin<'a>, ProtocolError> {
    let Data::Structure(fields) = value else {
        return Err(ProtocolError::InvalidMms(
            "control origin is not a structure",
        ));
    };
    let [category, identifier] = <[Data<'a>; 2]>::try_from(fields)
        .map_err(|_| ProtocolError::InvalidMms("control origin must have two fields"))?;
    let category = integer(category, "control origin category is invalid")?;
    let category = u8::try_from(category)
        .ok()
        .filter(|category| *category <= 8)
        .ok_or(ProtocolError::InvalidMms(
            "control origin category is outside IEC range",
        ))?;
    let Data::OctetString(identifier) = identifier else {
        return Err(ProtocolError::InvalidMms(
            "control origin identifier is not OctetString",
        ));
    };
    if identifier.len() > 64 {
        return Err(ProtocolError::InvalidMms(
            "control origin identifier exceeds 64 octets",
        ));
    }
    Ok(Origin {
        category,
        identifier,
    })
}

fn application_error<'a>(
    result: AccessResult<'a>,
) -> Result<LastApplicationError<'a>, ProtocolError> {
    let Data::Structure(fields) = successful(result)? else {
        return Err(ProtocolError::InvalidMms(
            "LastApplError is not a five-field structure",
        ));
    };
    let [object, error, origin_value, control_number, additional_cause] =
        <[Data<'a>; 5]>::try_from(fields).map_err(|_| {
            ProtocolError::InvalidMms("LastApplError field count differs from IEC mapping")
        })?;
    let Data::VisibleString(object_reference) = object else {
        return Err(ProtocolError::InvalidMms(
            "LastApplError object reference is not VisibleString",
        ));
    };
    let (domain, item) = object_reference
        .split_once('/')
        .ok_or(ProtocolError::InvalidMms(
            "LastApplError object lacks MMS domain",
        ))?;
    if !valid_reference(domain, item) {
        return Err(ProtocolError::InvalidMms(
            "LastApplError object is not a control service",
        ));
    }
    let Data::Unsigned(control_number) = control_number else {
        return Err(ProtocolError::InvalidMms(
            "LastApplError ctlNum is not Unsigned",
        ));
    };
    Ok(LastApplicationError {
        object_reference,
        error: integer(error, "LastApplError Error is not Integer32")?,
        origin: origin(origin_value)?,
        control_number: u8::try_from(control_number)
            .map_err(|_| ProtocolError::InvalidMms("LastApplError ctlNum exceeds UINT8"))?,
        additional_cause: integer(additional_cause, "LastApplError AddCause is not Integer32")?,
    })
}

fn operate<'a>(result: AccessResult<'a>) -> Result<Operate<'a>, ProtocolError> {
    let Data::Structure(fields) = successful(result)? else {
        return Err(ProtocolError::InvalidMms(
            "CommandTermination Oper lacks its control structure",
        ));
    };
    if !(5..=7).contains(&fields.len()) {
        return Err(ProtocolError::InvalidMms(
            "CommandTermination Oper has an invalid field count",
        ));
    }
    let mut fields = fields.into_iter();
    let control_value = fields
        .next()
        .ok_or(ProtocolError::InvalidMms("Oper lacks ctlVal"))?;
    let second = fields
        .next()
        .ok_or(ProtocolError::InvalidMms("Oper lacks origin or operTm"))?;
    let (operate_time, origin_value) = match second {
        Data::UtcTime(_) | Data::BinaryTime(_) => (
            Some(parse_timestamp(second)?),
            fields
                .next()
                .ok_or(ProtocolError::InvalidMms("Oper lacks origin"))?,
        ),
        value => (None, value),
    };
    let origin = origin(origin_value)?;
    let next = fields
        .next()
        .ok_or(ProtocolError::InvalidMms("Oper lacks ctlNum or T"))?;
    let (control_number, time_value) = match next {
        Data::Unsigned(number) => (
            Some(
                u8::try_from(number)
                    .map_err(|_| ProtocolError::InvalidMms("Oper ctlNum exceeds UINT8"))?,
            ),
            fields
                .next()
                .ok_or(ProtocolError::InvalidMms("Oper lacks T"))?,
        ),
        value => (None, value),
    };
    let timestamp = parse_timestamp(time_value)?;
    let Data::Boolean(test) = fields
        .next()
        .ok_or(ProtocolError::InvalidMms("Oper lacks Test"))?
    else {
        return Err(ProtocolError::InvalidMms("Oper Test is not Boolean"));
    };
    let Data::BitString(check) = fields
        .next()
        .ok_or(ProtocolError::InvalidMms("Oper lacks Check"))?
    else {
        return Err(ProtocolError::InvalidMms("Oper Check is not BitString"));
    };
    if check.as_bits()?.len() != 2 || fields.next().is_some() {
        return Err(ProtocolError::InvalidMms(
            "Oper Check or field count is invalid",
        ));
    }
    Ok(Operate {
        control_value,
        operate_time,
        origin,
        control_number,
        timestamp,
        test,
        check,
    })
}

/// Distinguish RCB reports from the three control report wire forms.
/// Unknown InformationReports are rejected instead of being silently dropped.
pub fn classify<'a>(
    information: InformationReport<'a>,
) -> Result<Option<ControlReport<'a>>, ProtocolError> {
    let VariableAccess::Explicit(names) = information.access else {
        return match information.access {
            VariableAccess::Named(ObjectName::Vmd(name)) if name == "RPT" => Ok(None),
            _ => Err(ProtocolError::InvalidMms(
                "unknown unconfirmed MMS report binding",
            )),
        };
    };
    if names.len() != information.results.len() || !(1..=2).contains(&names.len()) {
        return Err(ProtocolError::InvalidMms(
            "control InformationReport access/results count mismatch",
        ));
    }
    if names
        .iter()
        .any(|variable| variable.alternate_access.is_some())
    {
        return Err(ProtocolError::InvalidMms(
            "control InformationReport cannot select alternate variable access",
        ));
    }
    let mut pairs = names
        .into_iter()
        .map(|variable| variable.name)
        .zip(information.results);
    let (first_name, first_result) = pairs
        .next()
        .ok_or(ProtocolError::InvalidMms("missing control report value"))?;
    match (first_name, pairs.next()) {
        (ObjectName::Vmd(name), None) if name == "LastApplError" => application_error(first_result)
            .map(ControlReport::ApplicationError)
            .map(Some),
        (ObjectName::Domain { domain, item }, None) => {
            let object = reference(domain, item)?;
            if !object.item.ends_with("$Oper") {
                return Err(ProtocolError::InvalidMms(
                    "CommandTermination targets another control service",
                ));
            }
            let operate = operate(first_result)?;
            Ok(Some(ControlReport::CommandTermination {
                object,
                operate,
                error: None,
            }))
        }
        (ObjectName::Vmd(name), Some((ObjectName::Domain { domain, item }, second_result)))
            if name == "LastApplError" =>
        {
            let error = application_error(first_result)?;
            let object = reference(domain, item)?;
            let operate = operate(second_result)?;
            if !object.item.ends_with("$Oper")
                || error.object_reference.split_once('/')
                    != Some((object.domain.as_ref(), object.item.as_ref()))
                || error.origin != operate.origin
                || operate
                    .control_number
                    .is_some_and(|number| number != error.control_number)
            {
                return Err(ProtocolError::InvalidMms(
                    "negative CommandTermination object identity differs",
                ));
            }
            Ok(Some(ControlReport::CommandTermination {
                object,
                operate,
                error: Some(error),
            }))
        }
        _ => Err(ProtocolError::InvalidMms(
            "unsupported control InformationReport shape",
        )),
    }
}
