//! Closed native snapshot producers and their actual receiving/handoff owners.
use ng_gateway_domain::{
    domain::control::target::{MethodArgument, MethodValue, Scalar},
    error::{NGError, NGResult},
};
use ng_gateway_error::control::WritePointErrorKind;
use ng_gateway_models::{
    control::method::{MethodBinding, MethodInput},
    value::{data_type::DataType, NGValue},
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{BackingOwner, Shared},
};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    ffi::wire,
    ingress::scalar::JsonScalar,
    southward::validation::ActionInputStorage,
};
use serde_json::{
    value::{self, RawValue},
    Value,
};
use std::{
    alloc::Layout,
    fmt::Arguments,
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    sync::Arc,
};

/// Order by the immutable native signature. Unknown names, missing required
/// fields and omissions before a supplied optional field are configuration errors.
pub(super) fn method_arguments(
    binding: &MethodBinding,
    params: Option<&Value>,
    limit: usize,
    receiving: &DataLease,
) -> NGResult<(Vec<MethodInput>, Vec<MethodArgument>)> {
    let fields = match params {
        None => None,
        Some(Value::Object(values)) => Some(values),
        _ => {
            return Err(NGError::ConfigurationError(
                "Method arguments must be a named object".into(),
            ))
        }
    };
    let supplied = fields.map_or(0, |map| map.len());
    let declared = &binding.signature.inputs;
    if supplied > declared.len() || declared[supplied..].iter().any(|arg| !arg.optional) {
        return Err(NGError::ConfigurationError(
            "Method requires the declared arguments and permits only trailing omissions".into(),
        ));
    }
    let bytes = Layout::array::<(MethodInput, MethodArgument)>(supplied)
        .map_err(|_| NGError::DataAdmission)?
        .size();
    receiving.grow(bytes)?;
    let mut arguments = Vec::new();
    arguments
        .try_reserve_exact(supplied)
        .map_err(|_| NGError::DataAdmission)?;
    let mut evidence = Vec::new();
    evidence
        .try_reserve_exact(supplied)
        .map_err(|_| NGError::DataAdmission)?;
    let mut available = limit;
    for (position, arg) in declared[..supplied].iter().enumerate() {
        let value = fields
            .and_then(|values| values.get(&arg.name))
            .ok_or_else(|| {
                NGError::ConfigurationError(format!("missing ordered method argument {}", arg.name))
            })?;
        let length = wire::encoded_len(available, value).map_err(|_| NGError::DataAdmission)?;
        available = available
            .checked_sub(length)
            .ok_or(NGError::DataAdmission)?;
        let mut work = receiving
            .budget()
            .reserve(length.saturating_mul(4).saturating_add(128))
            .ok_or(NGError::DataAdmission)?;
        let token: Arc<RawValue> = value::to_raw_value(value)?.into();
        // The protocol owns DateTime (100 ns RFC 3339), null strings and
        // byte strings, records and arrays. A rejected scalar cannot switch
        // representation and bypass validation via a protocol token.
        let protocol_shape = match arg.value_rank {
            -1 => false,
            -2 | -3 => value.is_array() || (arg.value_rank == -2 && value.is_object()),
            _ => true,
        };
        let (snapshot, retained) = match arg.data_type {
            None | Some(DataType::Timestamp) => (MethodValue::Protocol(Arc::clone(&token)), 0),
            Some(DataType::String | DataType::Binary) if value.is_null() => {
                (MethodValue::Protocol(Arc::clone(&token)), 0)
            }
            Some(_) if protocol_shape => (MethodValue::Protocol(Arc::clone(&token)), 0),
            Some(kind) => {
                let logical = NGValue::try_from_json_scalar(kind, value).ok_or_else(|| {
                    NGError::ConfigurationError(format!(
                        "invalid Method argument {} for {kind:?}",
                        arg.name
                    ))
                })?;
                let bytes = logical
                    .retained_heap_bytes()
                    .ok_or(NGError::DataAdmission)?;
                (MethodValue::Scalar(Scalar::try_from(logical)?), bytes)
            }
        };
        if !work.shrink_to(
            length
                .saturating_add(2 * size_of::<usize>())
                .saturating_add(retained),
        ) {
            return Err(NGError::DataAdmission);
        }
        receiving.merge(&mut work)?;
        receiving.grow(
            arg.name
                .len()
                .checked_mul(2)
                .ok_or(NGError::DataAdmission)?,
        )?;
        evidence.push(MethodArgument {
            position: position.try_into()?,
            key: arg.name.clone(),
            value: snapshot,
        });
        arguments.push(MethodInput {
            key: arg.name.clone(),
            value: token,
        });
    }
    Ok((arguments, evidence))
}

/// Resolve input directly under the host receipt that will retain device work.
pub(super) struct ActionStorage<'a>(pub(super) &'a DataLease);

impl ActionInputStorage for ActionStorage<'_> {
    type Credit = ByteLease;
    type StagedText = BackingOwner<String, ByteLease>;

    fn reserve(&self, bytes: usize) -> Option<Self::Credit> {
        self.0.budget().reserve(bytes)
    }

    fn receive_scalar(
        &self,
        decoder: JsonScalar<'_>,
        output: &mut Self::Credit,
    ) -> StdResult<Option<NGValue>> {
        receive_scalar(decoder, self.0.budget(), output)
    }

    fn format(&self, arguments: Arguments<'_>) -> StdResult<String> {
        self.0.format(arguments)
    }

    fn format_staged(&self, arguments: Arguments<'_>) -> StdResult<Self::StagedText> {
        self.0.budget().format(arguments)
    }

    fn merge(&self, credit: &mut Self::Credit) -> StdResult<()> {
        self.0.merge(credit)
    }
}

fn receive_scalar(
    decoder: JsonScalar<'_>,
    original: &ByteBudget,
    output: &mut ByteLease,
) -> StdResult<Option<NGValue>> {
    if !output.is_admitted_by(original) {
        return Err(StdErrorKind::InvalidInput.into());
    }
    decoder.receive_with(
        |peak| {
            original
                .reserve(peak)
                .ok_or(StdErrorKind::OutOfMemory.into())
        },
        |backing, retained| backing.shrink_to(retained) && output.merge(backing),
    )
}

/// A typed request value is borrowed; a JSON conversion owns its new backing.
pub(super) enum PointLogical<'a> {
    /// Original ingress data remains under the real receiving capability.
    Incoming(&'a NGValue),
    /// Newly decoded variable data keeps its independent original-domain lease.
    Received(BackingOwner<NGValue, ByteLease>),
}
impl PointLogical<'_> {
    /// Admit the real decoded point before retaining its wire alias.
    pub(super) fn receive(decoder: JsonScalar<'_>, original: &ByteBudget) -> NGResult<Self> {
        let mut backing = ByteLease::new(original.clone());
        // Only a completed scalar projection can prove a permanent type refusal.
        // A failed allocation must leave a reliable delivery unacknowledged.
        let value = receive_scalar(decoder, original, &mut backing)
            .map_err(|_| NGError::DataAdmission)?
            .ok_or(NGError::PointWriteRejected {
                kind: WritePointErrorKind::TypeMismatch,
                reason: "Value cannot be represented by the point type",
            })?;
        Ok(Self::Received(BackingOwner::new(value, backing)))
    }

    /// Borrow the original exact value without another data conversion or copy.
    pub(super) fn value(&self) -> &NGValue {
        match self {
            Self::Incoming(value) => value,
            Self::Received(value) => value,
        }
    }
    /// Keep the actual source of the wire alias through its native driver handoff.
    pub(super) fn into_backing(self, receiving: &Shared<DataLease>) -> PointBacking {
        match self {
            Self::Incoming(_) => PointBacking::Incoming(receiving.clone()),
            Self::Received(value) => PointBacking::Received(value),
        }
    }
}

/// Concrete point ownership never invents a zero-credit receipt for an unknown alias.
pub(super) enum PointBacking {
    /// This is the real ingress token which already owns the typed input.
    Incoming(Shared<DataLease>),
    /// This value owns the new JSON-to-native payload shared by the wire value.
    Received(BackingOwner<NGValue, ByteLease>),
}
impl PointBacking {
    /// Transfer only into the existing native driver's actual receiving context.
    pub(super) fn transfer(self, receiving: &Shared<DataLease>) -> DriverResult<()> {
        match self {
            Self::Incoming(original) if Shared::ptr_eq(&original, receiving) => Ok(()),
            Self::Incoming(_) => Err(DriverError::DataAdmission),
            Self::Received(value) => {
                let logical = value
                    .transfer(receiving)
                    .map_err(|_| DriverError::DataAdmission)?;
                // The wire value still owns the same complete payload allocation.
                drop(logical);
                Ok(())
            }
        }
    }
}
