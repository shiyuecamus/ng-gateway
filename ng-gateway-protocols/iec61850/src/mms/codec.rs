//! Confirmed discovery, Read and Write, plus unconfirmed InformationReport.
//! Public MMS ASN.1 field tags are checked
//! before interpretation. Alternate access is preserved; address-based access, modifiers and
//! companion-standard details are recognized as unsupported, never silently lost.

use super::{
    alternate::AlternateAccess,
    data::{self, AccessError, AccessResult, Data},
    initiate::{self, Service},
};
use crate::{
    asn1::{children, context, explicit, ordered, universal, DecodeBudget},
    ber::{Class, Element, EncodeLimits, LengthForm, Tag, Writer},
    error::ProtocolError,
    mms::{
        data::Limits as DataLimits,
        initiate::{Initiate, Limits as InitiateLimits},
    },
};
use bytes::Bytes;
use std::borrow::Cow;

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub data: DataLimits,
    pub initiate: InitiateLimits,
    pub max_identifier_bytes: usize,
    pub max_variables: usize,
    pub max_named_list_members: usize,
    /// Per-level AlternateAccess alternatives; shared schema budget also bounds the tree.
    pub max_alternate_selections: usize,
    pub max_report_results: usize,
    pub max_names: usize,
    pub max_type_components: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            data: DataLimits::default(),
            initiate: InitiateLimits::default(),
            max_identifier_bytes: 255,
            max_variables: 1024,
            max_named_list_members: 4096,
            max_alternate_selections: 64,
            max_report_results: 4096,
            max_names: 4096,
            max_type_components: 4096,
        }
    }
}
/// MMS names preserve their scope; neither a domain nor an association name can
/// be flattened into an ambiguous delimiter-joined identifier.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ObjectName<'a> {
    Vmd(Cow<'a, str>),
    Domain {
        domain: Cow<'a, str>,
        item: Cow<'a, str>,
    },
    Association(Cow<'a, str>),
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ObjectScope<'a> {
    Vmd,
    Domain(Cow<'a, str>),
    Association,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectClass {
    NamedVariable,
    ScatteredAccess,
    NamedVariableList,
    NamedType,
    Semaphore,
    EventCondition,
    EventAction,
    EventEnrollment,
    Journal,
    Domain,
    ProgramInvocation,
    OperatorStation,
    DataExchange,
    AccessControlList,
}
impl ObjectClass {
    pub const fn code(self) -> u8 {
        match self {
            Self::NamedVariable => 0,
            Self::ScatteredAccess => 1,
            Self::NamedVariableList => 2,
            Self::NamedType => 3,
            Self::Semaphore => 4,
            Self::EventCondition => 5,
            Self::EventAction => 6,
            Self::EventEnrollment => 7,
            Self::Journal => 8,
            Self::Domain => 9,
            Self::ProgramInvocation => 10,
            Self::OperatorStation => 11,
            Self::DataExchange => 12,
            Self::AccessControlList => 13,
        }
    }
    fn from_code(code: i128) -> Result<Self, ProtocolError> {
        Ok(match code {
            0 => Self::NamedVariable,
            1 => Self::ScatteredAccess,
            2 => Self::NamedVariableList,
            3 => Self::NamedType,
            4 => Self::Semaphore,
            5 => Self::EventCondition,
            6 => Self::EventAction,
            7 => Self::EventEnrollment,
            8 => Self::Journal,
            9 => Self::Domain,
            10 => Self::ProgramInvocation,
            11 => Self::OperatorStation,
            12 => Self::DataExchange,
            13 => Self::AccessControlList,
            _ => return Err(ProtocolError::InvalidMms("unsupported basic object class")),
        })
    }
}
/// One variable's name and access selection, retained at its exact list position.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VariableDefinition<'a> {
    /// VariableSpecification.name, with its original MMS name scope.
    pub name: ObjectName<'a>,
    /// Absence means the complete variable; array element zero remains explicit.
    pub alternate_access: Option<AlternateAccess<'a>>,
}

impl<'a> From<ObjectName<'a>> for VariableDefinition<'a> {
    fn from(name: ObjectName<'a>) -> Self {
        Self {
            name,
            alternate_access: None,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum VariableAccess<'a> {
    Explicit(Vec<VariableDefinition<'a>>),
    Named(ObjectName<'a>),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Request<'a> {
    GetNameList {
        class: ObjectClass,
        scope: ObjectScope<'a>,
        continue_after: Option<Cow<'a, str>>,
    },
    Read {
        specification_with_result: bool,
        access: VariableAccess<'a>,
    },
    Write {
        access: VariableAccess<'a>,
        values: Vec<Data<'a>>,
    },
    GetVariableAccessAttributes(ObjectName<'a>),
    GetNamedVariableListAttributes(ObjectName<'a>),
    /// Read the definition of an explicitly scoped named type; never a variable Read.
    GetNamedTypeAttributes(ObjectName<'a>),
}
impl Request<'_> {
    pub const fn service(&self) -> Service {
        match self {
            Self::GetNameList { .. } => Service::GetNameList,
            Self::Read { .. } => Service::Read,
            Self::Write { .. } => Service::Write,
            Self::GetVariableAccessAttributes(_) => Service::GetVariableAccessAttributes,
            Self::GetNamedVariableListAttributes(_) => Service::GetNamedVariableListAttributes,
            Self::GetNamedTypeAttributes(_) => Service::GetNamedTypeAttributes,
        }
    }
}
/// TypeSpecification's signed length constraints are retained exactly; a negative
/// constraint is not coerced into a fixed positive length by this wire layer.
#[derive(Debug, PartialEq, Eq)]
pub enum TypeSpecification<'a> {
    Named(ObjectName<'a>),
    Array {
        packed: bool,
        elements: u32,
        element: Box<TypeSpecification<'a>>,
    },
    Structure {
        packed: bool,
        components: Vec<TypeComponent<'a>>,
    },
    Boolean,
    BitString(i32),
    Integer(u8),
    Unsigned(u8),
    FloatingPoint {
        format_width: u8,
        exponent_width: u8,
    },
    OctetString(i32),
    VisibleString(i32),
    GeneralizedTime,
    BinaryTime(bool),
    Bcd(u8),
    ObjectIdentifier,
    MmsString(i32),
    UtcTime,
}
#[derive(Debug, PartialEq, Eq)]
pub struct TypeComponent<'a> {
    pub name: Option<Cow<'a, str>>,
    pub specification: TypeSpecification<'a>,
}
#[derive(Debug, PartialEq, Eq)]
pub enum WriteResult {
    Success,
    Failure(AccessError),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Response<'a> {
    GetNameList {
        names: Vec<Cow<'a, str>>,
        more_follows: bool,
    },
    Read {
        access: Option<VariableAccess<'a>>,
        results: Vec<AccessResult<'a>>,
    },
    Write {
        results: Vec<WriteResult>,
    },
    GetVariableAccessAttributes {
        deletable: bool,
        specification: TypeSpecification<'a>,
    },
    GetNamedVariableListAttributes {
        deletable: bool,
        variables: Vec<VariableDefinition<'a>>,
    },
    /// Actual named-type attributes; nested references retain their original scope.
    GetNamedTypeAttributes {
        deletable: bool,
        specification: TypeSpecification<'a>,
    },
}
impl Response<'_> {
    pub const fn service(&self) -> Service {
        match self {
            Self::GetNameList { .. } => Service::GetNameList,
            Self::Read { .. } => Service::Read,
            Self::Write { .. } => Service::Write,
            Self::GetVariableAccessAttributes { .. } => Service::GetVariableAccessAttributes,
            Self::GetNamedVariableListAttributes { .. } => Service::GetNamedVariableListAttributes,
            Self::GetNamedTypeAttributes { .. } => Service::GetNamedTypeAttributes,
        }
    }
}
/// A failed service is separate from per-variable Read failures. Numeric error
/// class/code are preserved without assigning meaning to unknown codes.
#[derive(Debug, PartialEq, Eq)]
pub struct ServiceError<'a> {
    pub class: u32,
    pub code: i128,
    pub additional_code: Option<i128>,
    pub description: Option<Cow<'a, str>>,
}
#[derive(Debug, PartialEq, Eq)]
pub struct Reject {
    pub invoke_id: Option<u32>,
    pub reason_class: u32,
    pub reason: i128,
}
#[derive(Debug, PartialEq, Eq)]
pub struct InformationReport<'a> {
    pub access: VariableAccess<'a>,
    pub results: Vec<AccessResult<'a>>,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Pdu<'a> {
    Initiate(Initiate<'a>),
    InitiateError(ServiceError<'a>),
    Request {
        invoke_id: u32,
        service: Request<'a>,
    },
    Response {
        invoke_id: u32,
        service: Response<'a>,
    },
    ConfirmedError {
        invoke_id: u32,
        modifier_position: Option<u32>,
        error: ServiceError<'a>,
    },
    Reject(Reject),
    Unconfirmed(InformationReport<'a>),
}
fn limit(count: usize, max: usize, resource: &'static str) -> Result<(), ProtocolError> {
    if count > max {
        Err(ProtocolError::LimitExceeded {
            resource,
            limit: max,
        })
    } else {
        Ok(())
    }
}
fn integer_u32(el: &Element<'_>) -> Result<u32, ProtocolError> {
    u32::try_from(el.unsigned_u64()?)
        .map_err(|_| ProtocolError::InvalidMms("integer exceeds Unsigned32"))
}
fn integer_u8(el: &Element<'_>) -> Result<u8, ProtocolError> {
    u8::try_from(el.unsigned_u64()?)
        .map_err(|_| ProtocolError::InvalidMms("integer exceeds Unsigned8"))
}
pub(super) fn identifier<'a>(
    el: &Element<'a>,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<Cow<'a, str>, ProtocolError> {
    let name = data::text(el, false, limits.max_identifier_bytes, budget)?;
    if name.is_empty() {
        return Err(ProtocolError::InvalidMms("empty MMS identifier"));
    }
    Ok(name)
}
fn null(el: &Element<'_>) -> Result<(), ProtocolError> {
    if el.tag.constructed || !el.primitive()?.is_empty() {
        Err(ProtocolError::InvalidMms(
            "NULL must have empty primitive contents",
        ))
    } else {
        Ok(())
    }
}
fn object_name<'a>(
    el: Element<'a>,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<ObjectName<'a>, ProtocolError> {
    budget.work(1)?;
    if el.tag.class != Class::Context {
        return Err(ProtocolError::InvalidMms("ObjectName tag class"));
    }
    match el.tag.number {
        0 => Ok(ObjectName::Vmd(identifier(&el, limits, budget)?)),
        2 => Ok(ObjectName::Association(identifier(&el, limits, budget)?)),
        1 => {
            let fields = children(el, context(1, true))?;
            let mut fields = fields.into_iter();
            let domain = fields
                .next()
                .ok_or(ProtocolError::InvalidMms("missing domain identifier"))?;
            let item = fields
                .next()
                .ok_or(ProtocolError::InvalidMms("missing item identifier"))?;
            if domain.tag.class != Class::Universal
                || domain.tag.number != 26
                || item.tag.class != Class::Universal
                || item.tag.number != 26
                || fields.next().is_some()
            {
                return Err(ProtocolError::InvalidMms(
                    "domain-specific ObjectName fields",
                ));
            }
            Ok(ObjectName::Domain {
                domain: identifier(&domain, limits, budget)?,
                item: identifier(&item, limits, budget)?,
            })
        }
        tag => Err(ProtocolError::unsupported_mms("ObjectName", tag)),
    }
}
fn variable_list<'a>(
    el: Element<'a>,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<Vec<VariableDefinition<'a>>, ProtocolError> {
    if el.tag != context(0, true) {
        return Err(ProtocolError::unsupported_mms(
            "VariableAccessSpecification",
            el.tag.number,
        ));
    }
    let variables = children(el, context(0, true))?;
    limit(variables.len(), limits.max_variables, "MMS variable list")?;
    if variables.is_empty() {
        return Err(ProtocolError::InvalidMms("empty named-variable list"));
    }
    let mut result = budget.vector(variables.len())?;
    for variable in variables {
        result.push(variable_definition(variable, limits, budget)?);
    }
    Ok(result)
}
fn variable_definition<'a>(
    element: Element<'a>,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<VariableDefinition<'a>, ProtocolError> {
    let parts = children(element, universal(16, true))?;
    budget.work(parts.len())?;
    let mut parts = parts.into_iter();
    let name = parts
        .next()
        .ok_or(ProtocolError::InvalidMms("empty VariableDef"))?;
    if name.tag != context(0, true) {
        return Err(ProtocolError::unsupported_mms(
            "VariableSpecification",
            name.tag.number,
        ));
    }
    let alternate_access = if let Some(extra) = parts.next() {
        Some(AlternateAccess::decode(
            extra,
            context(5, true),
            limits,
            budget,
            1,
        )?)
    } else {
        None
    };
    if parts.next().is_some() {
        return Err(ProtocolError::InvalidMms("extra VariableDef fields"));
    }
    Ok(VariableDefinition {
        name: object_name(explicit(name)?, limits, budget)?,
        alternate_access,
    })
}
fn variable_access<'a>(
    element: Element<'a>,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<VariableAccess<'a>, ProtocolError> {
    match element.tag {
        tag if tag == context(0, true) => {
            variable_list(element, limits, budget).map(VariableAccess::Explicit)
        }
        tag if tag == context(1, true) => {
            object_name(explicit(element)?, limits, budget).map(VariableAccess::Named)
        }
        tag => Err(ProtocolError::unsupported_mms(
            "VariableAccessSpecification",
            tag.number,
        )),
    }
}
fn access_results<'a>(
    element: Element<'a>,
    tag: Tag,
    limits: Limits,
    max_results: usize,
    budget: &mut DecodeBudget,
) -> Result<Vec<AccessResult<'a>>, ProtocolError> {
    let elements = children(element, tag)?;
    limit(elements.len(), max_results, "MMS access results")?;
    let mut results = budget.vector(elements.len())?;
    for element in elements {
        results.push(data::decode_access_result(element, limits.data, budget)?);
    }
    Ok(results)
}
/// Decode one whole MMS PDU. Unsupported service families are typed failures.
pub fn decode<'a>(
    bytes: &'a [u8],
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<Pdu<'a>, ProtocolError> {
    let root = budget.parse(bytes)?;
    decode_element(root, limits, budget)
}
pub fn decode_element<'a>(
    root: Element<'a>,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<Pdu<'a>, ProtocolError> {
    if root.tag.class != Class::Context || !root.tag.constructed {
        return Err(ProtocolError::InvalidMms(
            "MMS PDU must be context-specific constructed",
        ));
    }
    let number = root.tag.number;
    if matches!(number, 8 | 9) {
        return initiate::decode_element(root, limits.initiate, budget).map(Pdu::Initiate);
    }
    if number == 10 {
        return service_error(root, context(10, true), limits, budget).map(Pdu::InitiateError);
    }
    if number == 2 {
        return confirmed_error(root, limits, budget);
    }
    if number == 4 {
        return reject(root, budget).map(Pdu::Reject);
    }
    if number == 3 {
        return unconfirmed(root, limits, budget).map(Pdu::Unconfirmed);
    }
    if !matches!(number, 0 | 1) {
        return Err(ProtocolError::unsupported_mms("PDU", number));
    }
    let fields = children(root, context(number, true))?;
    budget.work(fields.len())?;
    let mut fields = fields.into_iter();
    let invoke = fields
        .next()
        .ok_or(ProtocolError::InvalidMms("missing invoke identifier"))?;
    if invoke.tag != universal(2, false) {
        return Err(ProtocolError::InvalidMms(
            "invoke identifier must be universal INTEGER",
        ));
    }
    let invoke_id = integer_u32(&invoke)?;
    let service = fields
        .next()
        .ok_or(ProtocolError::InvalidMms("missing confirmed service"))?;
    if let Some(extra) = fields.next() {
        return Err(ProtocolError::unsupported_mms(
            "confirmed modifier or companion detail",
            extra.tag.number,
        ));
    }
    if service.tag.class != Class::Context {
        return Err(ProtocolError::unsupported_mms(
            "confirmed modifier or service",
            service.tag.number,
        ));
    }
    if number == 0 {
        Ok(Pdu::Request {
            invoke_id,
            service: decode_request(service, limits, budget)?,
        })
    } else {
        Ok(Pdu::Response {
            invoke_id,
            service: decode_response(service, limits, budget)?,
        })
    }
}
fn decode_request<'a>(
    service: Element<'a>,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<Request<'a>, ProtocolError> {
    let number = service.tag.number;
    match number {
        1 => {
            let fields = children(service, context(1, true))?;
            budget.work(fields.len())?;
            let mut previous = None;
            let mut class = None;
            let mut scope = None;
            let mut continue_after = None;
            for field in fields {
                if field.tag.class != Class::Context {
                    return Err(ProtocolError::InvalidMms("GetNameList field class"));
                }
                ordered(&mut previous, field.tag.number)?;
                match field.tag.number {
                    0 => {
                        let basic = explicit(field)?;
                        if basic.tag != context(0, false) {
                            return Err(ProtocolError::unsupported_mms(
                                "extended object class",
                                basic.tag.number,
                            ));
                        }
                        class = Some(ObjectClass::from_code(basic.integer_i128()?)?);
                    }
                    1 => {
                        let choice = explicit(field)?;
                        scope = Some(match choice.tag {
                            tag if tag == context(0, false) => {
                                null(&choice)?;
                                ObjectScope::Vmd
                            }
                            tag if tag == context(2, false) => {
                                null(&choice)?;
                                ObjectScope::Association
                            }
                            tag if tag.class == Class::Context && tag.number == 1 => {
                                ObjectScope::Domain(identifier(&choice, limits, budget)?)
                            }
                            _ => return Err(ProtocolError::InvalidMms("GetNameList scope")),
                        });
                    }
                    2 => continue_after = Some(identifier(&field, limits, budget)?),
                    tag => return Err(ProtocolError::unsupported_mms("GetNameList field", tag)),
                }
            }
            Ok(Request::GetNameList {
                class: class.ok_or(ProtocolError::InvalidMms("missing object class"))?,
                scope: scope.ok_or(ProtocolError::InvalidMms("missing object scope"))?,
                continue_after,
            })
        }
        4 => {
            let fields = children(service, context(4, true))?;
            budget.work(fields.len())?;
            let mut previous = None;
            let mut specification_with_result = false;
            let mut access = None;
            for field in fields {
                if field.tag.class != Class::Context {
                    return Err(ProtocolError::InvalidMms("Read field class"));
                }
                ordered(&mut previous, field.tag.number)?;
                match field.tag.number {
                    0 => specification_with_result = field.boolean()?,
                    1 => access = Some(variable_access(explicit(field)?, limits, budget)?),
                    tag => return Err(ProtocolError::unsupported_mms("Read field", tag)),
                }
            }
            Ok(Request::Read {
                specification_with_result,
                access: access.ok_or(ProtocolError::InvalidMms(
                    "missing Read variable specification",
                ))?,
            })
        }
        5 => {
            let fields = children(service, context(5, true))?;
            budget.work(fields.len())?;
            let mut fields = fields.into_iter();
            let access = variable_access(
                fields
                    .next()
                    .ok_or(ProtocolError::InvalidMms("missing Write variable access"))?,
                limits,
                budget,
            )?;
            let values = fields
                .next()
                .ok_or(ProtocolError::InvalidMms("missing Write data list"))?;
            if fields.next().is_some() {
                return Err(ProtocolError::InvalidMms("extra Write request field"));
            }
            let elements = children(values, context(0, true))?;
            limit(elements.len(), limits.max_variables, "MMS Write values")?;
            if elements.is_empty() {
                return Err(ProtocolError::InvalidMms("empty Write data list"));
            }
            let mut values = budget.vector(elements.len())?;
            for element in elements {
                values.push(data::decode_element(element, limits.data, budget)?);
            }
            if let VariableAccess::Explicit(variables) = &access {
                if variables.len() != values.len() {
                    return Err(ProtocolError::InvalidMms(
                        "Write variable/data count mismatch",
                    ));
                }
            }
            Ok(Request::Write { access, values })
        }
        6 => {
            let choice = explicit(service)?;
            if choice.tag != context(0, true) {
                return Err(ProtocolError::unsupported_mms(
                    "GetVariableAccessAttributes choice",
                    choice.tag.number,
                ));
            }
            Ok(Request::GetVariableAccessAttributes(object_name(
                explicit(choice)?,
                limits,
                budget,
            )?))
        }
        12 => Ok(Request::GetNamedVariableListAttributes(object_name(
            explicit(service)?,
            limits,
            budget,
        )?)),
        15 => Ok(Request::GetNamedTypeAttributes(object_name(
            explicit(service)?,
            limits,
            budget,
        )?)),
        tag => Err(ProtocolError::unsupported_mms(
            "confirmed request service",
            tag,
        )),
    }
}
fn decode_response<'a>(
    service: Element<'a>,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<Response<'a>, ProtocolError> {
    let number = service.tag.number;
    if !matches!(number, 1 | 4 | 5 | 6 | 12 | 15) {
        return Err(ProtocolError::unsupported_mms(
            "confirmed response service",
            number,
        ));
    }
    let fields = children(service, context(number, true))?;
    budget.work(fields.len())?;
    let mut previous = None;
    match number {
        1 => {
            let mut names = None;
            let mut more_follows = true;
            for field in fields {
                if field.tag.class != Class::Context {
                    return Err(ProtocolError::InvalidMms(
                        "GetNameList response field class",
                    ));
                }
                ordered(&mut previous, field.tag.number)?;
                match field.tag.number {
                    0 => {
                        let elements = children(field, context(0, true))?;
                        limit(elements.len(), limits.max_names, "MMS returned identifiers")?;
                        let mut parsed = budget.vector(elements.len())?;
                        for name in elements {
                            if name.tag.class != Class::Universal || name.tag.number != 26 {
                                return Err(ProtocolError::InvalidMms("returned Identifier tag"));
                            }
                            parsed.push(identifier(&name, limits, budget)?);
                        }
                        names = Some(parsed);
                    }
                    1 => more_follows = field.boolean()?,
                    tag => {
                        return Err(ProtocolError::unsupported_mms(
                            "GetNameList response field",
                            tag,
                        ))
                    }
                }
            }
            Ok(Response::GetNameList {
                names: names.ok_or(ProtocolError::InvalidMms(
                    "missing returned identifier list",
                ))?,
                more_follows,
            })
        }
        4 => {
            let mut access = None;
            let mut results = None;
            for field in fields {
                if field.tag.class != Class::Context {
                    return Err(ProtocolError::InvalidMms("Read response field class"));
                }
                ordered(&mut previous, field.tag.number)?;
                match field.tag.number {
                    0 => access = Some(variable_access(explicit(field)?, limits, budget)?),
                    1 => {
                        results = Some(access_results(
                            field,
                            context(1, true),
                            limits,
                            limits.max_variables,
                            budget,
                        )?)
                    }
                    tag => return Err(ProtocolError::unsupported_mms("Read response field", tag)),
                }
            }
            Ok(Response::Read {
                access,
                results: results
                    .ok_or(ProtocolError::InvalidMms("missing Read access result list"))?,
            })
        }
        5 => {
            limit(fields.len(), limits.max_variables, "MMS Write results")?;
            if fields.is_empty() {
                return Err(ProtocolError::InvalidMms("empty Write result list"));
            }
            let mut results = budget.vector(fields.len())?;
            for field in fields {
                results.push(match field.tag {
                    tag if tag == context(0, false) => {
                        WriteResult::Failure(field.integer_i128()?.into())
                    }
                    tag if tag == context(1, false) => {
                        null(&field)?;
                        WriteResult::Success
                    }
                    tag => return Err(ProtocolError::unsupported_mms("Write result", tag.number)),
                });
            }
            Ok(Response::Write { results })
        }
        6 => {
            let mut deletable = None;
            let mut specification = None;
            for field in fields {
                if field.tag.class != Class::Context {
                    return Err(ProtocolError::InvalidMms(
                        "GetVariableAccessAttributes response field class",
                    ));
                }
                ordered(&mut previous, field.tag.number)?;
                match field.tag.number {
                    0 => deletable = Some(field.boolean()?),
                    1 => {
                        return Err(ProtocolError::unsupported_mms(
                            "variable attributes address",
                            1,
                        ))
                    }
                    2 => {
                        specification =
                            Some(type_specification(explicit(field)?, limits, budget, 1)?)
                    }
                    tag => {
                        return Err(ProtocolError::unsupported_mms(
                            "variable attributes field",
                            tag,
                        ))
                    }
                }
            }
            Ok(Response::GetVariableAccessAttributes {
                deletable: deletable.ok_or(ProtocolError::InvalidMms("missing mmsDeletable"))?,
                specification: specification.ok_or(ProtocolError::InvalidMms(
                    "missing variable type specification",
                ))?,
            })
        }
        15 => {
            // TypeSpecification is an unwrapped CHOICE. Its named alternative also
            // has tag 0, so field ordering must follow the ASN.1 sequence position.
            let mut fields = fields.into_iter();
            let deletable = fields
                .next()
                .ok_or(ProtocolError::InvalidMms("missing named-type mmsDeletable"))?;
            if deletable.tag != context(0, false) {
                return Err(ProtocolError::InvalidMms("named-type mmsDeletable field"));
            }
            let specification = fields.next().ok_or(ProtocolError::InvalidMms(
                "missing named type specification",
            ))?;
            if fields.next().is_some() {
                return Err(ProtocolError::InvalidMms(
                    "unsupported named-type attribute extension",
                ));
            }
            Ok(Response::GetNamedTypeAttributes {
                deletable: deletable.boolean()?,
                specification: type_specification(specification, limits, budget, 1)?,
            })
        }
        12 => {
            let mut deletable = None;
            let mut variables = None;
            for field in fields {
                if field.tag.class != Class::Context {
                    return Err(ProtocolError::InvalidMms(
                        "named-list attributes field class",
                    ));
                }
                ordered(&mut previous, field.tag.number)?;
                match field.tag.number {
                    0 => deletable = Some(field.boolean()?),
                    1 => {
                        let elements = children(field, context(1, true))?;
                        limit(
                            elements.len(),
                            limits.max_named_list_members,
                            "MMS named-list members",
                        )?;
                        let mut parsed = budget.vector(elements.len())?;
                        for element in elements {
                            parsed.push(variable_definition(element, limits, budget)?);
                        }
                        variables = Some(parsed);
                    }
                    tag => {
                        return Err(ProtocolError::unsupported_mms(
                            "named-list attributes field",
                            tag,
                        ))
                    }
                }
            }
            Ok(Response::GetNamedVariableListAttributes {
                deletable: deletable.ok_or(ProtocolError::InvalidMms(
                    "missing named-list deletable flag",
                ))?,
                variables: variables
                    .ok_or(ProtocolError::InvalidMms("missing named-list members"))?,
            })
        }
        tag => Err(ProtocolError::unsupported_mms(
            "confirmed response service",
            tag,
        )),
    }
}
fn unconfirmed<'a>(
    root: Element<'a>,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<InformationReport<'a>, ProtocolError> {
    let fields = children(root, context(3, true))?;
    budget.work(fields.len())?;
    let mut fields = fields.into_iter();
    let service = fields
        .next()
        .ok_or(ProtocolError::InvalidMms("missing unconfirmed service"))?;
    if fields.next().is_some() || service.tag != context(0, true) {
        return Err(ProtocolError::unsupported_mms(
            "unconfirmed service",
            service.tag.number,
        ));
    }
    let fields = children(service, context(0, true))?;
    budget.work(fields.len())?;
    let mut fields = fields.into_iter();
    let access = variable_access(
        fields.next().ok_or(ProtocolError::InvalidMms(
            "missing InformationReport variable access",
        ))?,
        limits,
        budget,
    )?;
    let results = access_results(
        fields.next().ok_or(ProtocolError::InvalidMms(
            "missing InformationReport results",
        ))?,
        context(0, true),
        limits,
        limits.max_report_results,
        budget,
    )?;
    if results.is_empty() {
        return Err(ProtocolError::InvalidMms(
            "empty InformationReport result list",
        ));
    }
    if fields.next().is_some() {
        return Err(ProtocolError::InvalidMms("extra InformationReport field"));
    }
    Ok(InformationReport { access, results })
}
fn type_specification<'a>(
    element: Element<'a>,
    limits: Limits,
    budget: &mut DecodeBudget,
    depth: usize,
) -> Result<TypeSpecification<'a>, ProtocolError> {
    limit(depth, limits.data.max_depth.min(64), "MMS type depth")?;
    budget.work(1)?;
    if element.tag.class != Class::Context {
        return Err(ProtocolError::InvalidMms("TypeSpecification tag class"));
    }
    let signed = |e: &Element<'_>| {
        i32::try_from(e.integer_i128()?)
            .map_err(|_| ProtocolError::InvalidMms("type length exceeds Integer32"))
    };
    match element.tag.number {
        0 => Ok(TypeSpecification::Named(object_name(
            explicit(element)?,
            limits,
            budget,
        )?)),
        1 => {
            let fields = children(element, context(1, true))?;
            budget.work(fields.len())?;
            let mut previous = None;
            let mut packed = false;
            let mut elements = None;
            let mut inner = None;
            for field in fields {
                if field.tag.class != Class::Context {
                    return Err(ProtocolError::InvalidMms("array type field class"));
                }
                ordered(&mut previous, field.tag.number)?;
                match field.tag.number {
                    0 => packed = field.boolean()?,
                    1 => elements = Some(integer_u32(&field)?),
                    2 => {
                        inner = Some(type_specification(
                            explicit(field)?,
                            limits,
                            budget,
                            depth + 1,
                        )?)
                    }
                    tag => return Err(ProtocolError::unsupported_mms("array type field", tag)),
                }
            }
            Ok(TypeSpecification::Array {
                packed,
                elements: elements
                    .ok_or(ProtocolError::InvalidMms("missing array element count"))?,
                element: budget
                    .boxed(inner.ok_or(ProtocolError::InvalidMms("missing array element type"))?)?,
            })
        }
        2 => {
            let fields = children(element, context(2, true))?;
            budget.work(fields.len())?;
            let mut previous = None;
            let mut packed = false;
            let mut components = None;
            for field in fields {
                if field.tag.class != Class::Context {
                    return Err(ProtocolError::InvalidMms("structure type field class"));
                }
                ordered(&mut previous, field.tag.number)?;
                match field.tag.number {
                    0 => packed = field.boolean()?,
                    1 => {
                        let members = children(field, context(1, true))?;
                        limit(
                            members.len(),
                            limits.max_type_components,
                            "MMS type components",
                        )?;
                        let mut parsed = budget.vector(members.len())?;
                        for member in members {
                            let fields = children(member, universal(16, true))?;
                            budget.work(fields.len())?;
                            let mut previous = None;
                            let mut name = None;
                            let mut specification = None;
                            for field in fields {
                                if field.tag.class != Class::Context {
                                    return Err(ProtocolError::InvalidMms(
                                        "type component field class",
                                    ));
                                }
                                ordered(&mut previous, field.tag.number)?;
                                match field.tag.number {
                                    0 => name = Some(identifier(&field, limits, budget)?),
                                    1 => {
                                        specification = Some(type_specification(
                                            explicit(field)?,
                                            limits,
                                            budget,
                                            depth + 1,
                                        )?)
                                    }
                                    tag => {
                                        return Err(ProtocolError::unsupported_mms(
                                            "type component field",
                                            tag,
                                        ))
                                    }
                                }
                            }
                            parsed.push(TypeComponent {
                                name,
                                specification: specification
                                    .ok_or(ProtocolError::InvalidMms("missing component type"))?,
                            });
                        }
                        components = Some(parsed);
                    }
                    tag => return Err(ProtocolError::unsupported_mms("structure type field", tag)),
                }
            }
            Ok(TypeSpecification::Structure {
                packed,
                components: components
                    .ok_or(ProtocolError::InvalidMms("missing structure components"))?,
            })
        }
        3 => {
            null(&element)?;
            Ok(TypeSpecification::Boolean)
        }
        4 => Ok(TypeSpecification::BitString(signed(&element)?)),
        5 => Ok(TypeSpecification::Integer(integer_u8(&element)?)),
        6 => Ok(TypeSpecification::Unsigned(integer_u8(&element)?)),
        7 => {
            let fields = children(element, context(7, true))?;
            let mut fields = fields.into_iter();
            let width = fields
                .next()
                .ok_or(ProtocolError::InvalidMms("missing float format width"))?;
            let exponent = fields
                .next()
                .ok_or(ProtocolError::InvalidMms("missing exponent width"))?;
            if width.tag != universal(2, false)
                || exponent.tag != universal(2, false)
                || fields.next().is_some()
            {
                return Err(ProtocolError::InvalidMms("floating type fields"));
            }
            Ok(TypeSpecification::FloatingPoint {
                format_width: integer_u8(&width)?,
                exponent_width: integer_u8(&exponent)?,
            })
        }
        9 => Ok(TypeSpecification::OctetString(signed(&element)?)),
        10 => Ok(TypeSpecification::VisibleString(signed(&element)?)),
        11 => {
            null(&element)?;
            Ok(TypeSpecification::GeneralizedTime)
        }
        12 => Ok(TypeSpecification::BinaryTime(element.boolean()?)),
        13 => Ok(TypeSpecification::Bcd(integer_u8(&element)?)),
        15 => {
            null(&element)?;
            Ok(TypeSpecification::ObjectIdentifier)
        }
        16 => Ok(TypeSpecification::MmsString(signed(&element)?)),
        17 => {
            null(&element)?;
            Ok(TypeSpecification::UtcTime)
        }
        tag => Err(ProtocolError::unsupported_mms("TypeSpecification", tag)),
    }
}
fn service_error<'a>(
    root: Element<'a>,
    tag: Tag,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<ServiceError<'a>, ProtocolError> {
    let fields = children(root, tag)?;
    budget.work(fields.len())?;
    let mut previous = None;
    let mut error = None;
    let mut additional_code = None;
    let mut description = None;
    for field in fields {
        if field.tag.class != Class::Context {
            return Err(ProtocolError::InvalidMms("ServiceError field class"));
        }
        ordered(&mut previous, field.tag.number)?;
        match field.tag.number {
            0 => {
                let value = explicit(field)?;
                if value.tag.class != Class::Context || value.tag.constructed {
                    return Err(ProtocolError::InvalidMms("error class tag"));
                }
                if value.tag.number > 12 {
                    return Err(ProtocolError::unsupported_mms(
                        "ServiceError class",
                        value.tag.number,
                    ));
                }
                error = Some((value.tag.number, value.integer_i128()?));
            }
            1 => additional_code = Some(field.integer_i128()?),
            2 => {
                description = Some(data::text(
                    &field,
                    false,
                    limits.data.max_string_bytes,
                    budget,
                )?)
            }
            tag => {
                return Err(ProtocolError::unsupported_mms(
                    "ServiceError specific information",
                    tag,
                ))
            }
        }
    }
    let (class, code) = error.ok_or(ProtocolError::InvalidMms("missing service error class"))?;
    Ok(ServiceError {
        class,
        code,
        additional_code,
        description,
    })
}
fn confirmed_error<'a>(
    root: Element<'a>,
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<Pdu<'a>, ProtocolError> {
    let fields = children(root, context(2, true))?;
    budget.work(fields.len())?;
    let mut previous = None;
    let mut invoke_id = None;
    let mut modifier_position = None;
    let mut error = None;
    for field in fields {
        if field.tag.class != Class::Context {
            return Err(ProtocolError::InvalidMms("ConfirmedError field class"));
        }
        ordered(&mut previous, field.tag.number)?;
        match field.tag.number {
            0 => invoke_id = Some(integer_u32(&field)?),
            1 => modifier_position = Some(integer_u32(&field)?),
            2 => error = Some(service_error(field, context(2, true), limits, budget)?),
            tag => return Err(ProtocolError::unsupported_mms("ConfirmedError field", tag)),
        }
    }
    Ok(Pdu::ConfirmedError {
        invoke_id: invoke_id.ok_or(ProtocolError::InvalidMms("missing error invoke identifier"))?,
        modifier_position,
        error: error.ok_or(ProtocolError::InvalidMms("missing ServiceError"))?,
    })
}
fn reject(root: Element<'_>, budget: &mut DecodeBudget) -> Result<Reject, ProtocolError> {
    let fields = children(root, context(4, true))?;
    budget.work(fields.len())?;
    let mut previous = None;
    let mut invoke_id = None;
    let mut reason = None;
    for field in fields {
        if field.tag.class != Class::Context || field.tag.constructed {
            return Err(ProtocolError::InvalidMms("Reject field tag"));
        }
        ordered(&mut previous, field.tag.number)?;
        match field.tag.number {
            0 => invoke_id = Some(integer_u32(&field)?),
            1..=11 => {
                if reason
                    .replace((field.tag.number, field.integer_i128()?))
                    .is_some()
                {
                    return Err(ProtocolError::InvalidMms("multiple Reject reasons"));
                }
            }
            tag => return Err(ProtocolError::unsupported_mms("Reject reason class", tag)),
        }
    }
    let (reason_class, reason) =
        reason.ok_or(ProtocolError::InvalidMms("missing Reject reason"))?;
    Ok(Reject {
        invoke_id,
        reason_class,
        reason,
    })
}
fn write_identifier(writer: &mut Writer, tag: Tag, name: &str) -> Result<(), ProtocolError> {
    writer.primitive(tag, name.as_bytes())
}
fn write_name(writer: &mut Writer, name: &ObjectName<'_>) -> Result<(), ProtocolError> {
    match name {
        ObjectName::Vmd(name) => write_identifier(writer, context(0, false), name),
        ObjectName::Association(name) => write_identifier(writer, context(2, false), name),
        ObjectName::Domain { domain, item } => {
            writer.constructed(context(1, true), LengthForm::Definite, |w| {
                write_identifier(w, universal(26, false), domain)?;
                write_identifier(w, universal(26, false), item)
            })
        }
    }
}
fn write_variables(
    writer: &mut Writer,
    variables: &[VariableDefinition<'_>],
    limits: Limits,
) -> Result<(), ProtocolError> {
    writer.constructed(context(0, true), LengthForm::Definite, |w| {
        for variable in variables {
            w.constructed(universal(16, true), LengthForm::Definite, |w| {
                w.constructed(context(0, true), LengthForm::Definite, |w| {
                    write_name(w, &variable.name)
                })?;
                if let Some(alternate) = &variable.alternate_access {
                    alternate.encode(w, context(5, true), limits, 1)?;
                }
                Ok(())
            })?;
        }
        Ok(())
    })
}
fn write_access(
    writer: &mut Writer,
    access: &VariableAccess<'_>,
    limits: Limits,
) -> Result<(), ProtocolError> {
    match access {
        VariableAccess::Explicit(variables) => write_variables(writer, variables, limits),
        VariableAccess::Named(name) => {
            writer.constructed(context(1, true), LengthForm::Definite, |writer| {
                write_name(writer, name)
            })
        }
    }
}
/// Encode a complete confirmed request, preserving the exact invoke ID assigned
/// by its association owner. No send or remote acceptance is implied.
pub fn encode_request(
    invoke_id: u32,
    request: &Request<'_>,
    limits: Limits,
    encoding: EncodeLimits,
    validation: &mut DecodeBudget,
) -> Result<Bytes, ProtocolError> {
    let mut writer = Writer::new(encoding)?;
    writer.constructed(context(0, true), LengthForm::Definite, |w| {
        w.unsigned_u64(universal(2, false), u64::from(invoke_id))?;
        match request {
            Request::GetNameList {
                class,
                scope,
                continue_after,
            } => w.constructed(context(1, true), LengthForm::Definite, |w| {
                w.constructed(context(0, true), LengthForm::Definite, |w| {
                    w.unsigned_u64(context(0, false), u64::from(class.code()))
                })?;
                w.constructed(context(1, true), LengthForm::Definite, |w| match scope {
                    ObjectScope::Vmd => w.primitive(context(0, false), &[]),
                    ObjectScope::Association => w.primitive(context(2, false), &[]),
                    ObjectScope::Domain(name) => write_identifier(w, context(1, false), name),
                })?;
                if let Some(name) = continue_after {
                    write_identifier(w, context(2, false), name)?;
                }
                Ok(())
            }),
            Request::Read {
                specification_with_result,
                access,
            } => w.constructed(context(4, true), LengthForm::Definite, |w| {
                if *specification_with_result {
                    w.boolean(context(0, false), true)?;
                }
                w.constructed(context(1, true), LengthForm::Definite, |w| {
                    write_access(w, access, limits)
                })
            }),
            Request::Write { access, values } => {
                w.constructed(context(5, true), LengthForm::Definite, |w| {
                    write_access(w, access, limits)?;
                    w.constructed(context(0, true), LengthForm::Definite, |w| {
                        for value in values {
                            data::write(w, value)?;
                        }
                        Ok(())
                    })
                })
            }
            Request::GetVariableAccessAttributes(name) => {
                w.constructed(context(6, true), LengthForm::Definite, |w| {
                    w.constructed(context(0, true), LengthForm::Definite, |w| {
                        write_name(w, name)
                    })
                })
            }
            Request::GetNamedVariableListAttributes(name) => {
                w.constructed(context(12, true), LengthForm::Definite, |w| {
                    write_name(w, name)
                })
            }
            Request::GetNamedTypeAttributes(name) => {
                w.constructed(context(15, true), LengthForm::Definite, |w| {
                    write_name(w, name)
                })
            }
        }
    })?;
    let bytes = writer.finish()?;
    decode(&bytes, limits, validation)?;
    Ok(bytes)
}
