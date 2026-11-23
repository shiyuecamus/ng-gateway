//! Validate a Read field and retain its actual independently admitted body owner.

use opcua_types::{
    admission::Decoded, DataTypeDefinition, DataValue, EnumDefinition, Error, StatusCode,
    StructureDefinition, Variant,
};

/// One exact field of an already correlated, admitted native Read response.
pub(super) struct DefinitionRead<'a> {
    /// The outer response may retire independently after the body view is cloned.
    pub(super) reply: &'a Decoded<Vec<DataValue>>,
    /// Exact response position requested by the original acquisition window.
    pub(super) index: usize,
    /// The hierarchy determines the required native definition kind.
    pub(super) structured: bool,
}

impl TryFrom<DefinitionRead<'_>> for DataTypeDefinition {
    type Error = Error;

    fn try_from(input: DefinitionRead<'_>) -> Result<Self, Error> {
        let value = input.reply.get(input.index).ok_or_else(|| {
            Error::new(
                StatusCode::BadDecodingError,
                "Type Read result index missing",
            )
        })?;
        let status = value.status.unwrap_or(StatusCode::Good);
        if !status.is_good() {
            return Err(Error::new(
                status,
                "Required type definition did not have good status",
            ));
        }
        let Some(Variant::ExtensionObject(object)) = &value.value else {
            return Err(Error::new(
                StatusCode::BadTypeMismatch,
                "DataTypeDefinition is not an ExtensionObject",
            ));
        };
        let matches = if input.structured {
            object.inner_is::<StructureDefinition>()
        } else {
            object.inner_is::<EnumDefinition>()
        };
        if !matches {
            return Err(Error::new(
                StatusCode::BadTypeMismatch,
                "Definition native kind differs from hierarchy",
            ));
        }
        DataTypeDefinition::try_from(object.clone())
            .map_err(|status| Error::new(status, "Definition body lost its concrete type"))
    }
}
