// OPCUA for Rust
// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2017-2024 Adam Lock

//! Reference type inverse names retain their own exact replacement owners.

use super::{
    base::Base,
    node::{Node, NodeBase},
};
use opcua_types::{
    admission::{cloning::AdmittedClone, DecodeScope, Decoded},
    numeric_range::NumericRange,
    AttributeId, DataEncoding, DataValue, EncodingResult, Error, StatusCode, TimestampsToReturn,
    Variant,
};

node_builder_impl!(ReferenceTypeBuilder, ReferenceType);
node_builder_impl_subtype!(ReferenceTypeBuilder);

impl ReferenceTypeBuilder {
    /// Set the fixed-size abstract flag.
    pub fn is_abstract(mut self, value: bool) -> Self {
        self.node.set_is_abstract(value);
        self
    }
    /// Set the fixed-size write mask.
    pub fn write_mask(mut self, value: WriteMask) -> Self {
        self.node.set_write_mask(value);
        self
    }
    /// Set the fixed-size symmetric flag.
    pub fn symmetric(mut self, value: bool) -> Self {
        self.node.set_symmetric(value);
        self
    }
    /// Replace the actual admitted inverse name.
    pub fn inverse_name(mut self, value: Decoded<LocalizedText>) -> EncodingResult<Self> {
        self.node.set_inverse_name(value)?;
        Ok(self)
    }
}

/// A reference type owns its common properties and optional inverse-name backing.
#[derive(Debug)]
pub struct ReferenceType {
    pub(super) base: Base,
    pub(super) symmetric: bool,
    pub(super) is_abstract: bool,
    pub(super) inverse_name: Option<Decoded<LocalizedText>>,
}

node_base_impl!(ReferenceType);

impl ReferenceType {
    /// Validate the class and all original property owners.
    pub fn new(
        base: Base,
        symmetric: bool,
        is_abstract: bool,
        inverse_name: Option<Decoded<LocalizedText>>,
    ) -> EncodingResult<Self> {
        if base.node_class() != NodeClass::ReferenceType {
            return Err(Error::new(
                StatusCode::BadNodeClassInvalid,
                "Common properties have a different reference type class",
            ));
        }
        if let Some(value) = &inverse_name {
            base.require_domain(value)?;
        }
        Ok(Self {
            base,
            symmetric,
            is_abstract,
            inverse_name,
        })
    }

    /// Check this complete node before publication.
    pub fn is_valid(&self) -> bool {
        self.base.is_valid() && self.base.node_class() == NodeClass::ReferenceType
    }
    /// Read the fixed-size symmetric flag.
    pub fn symmetric(&self) -> bool {
        self.symmetric
    }
    /// Update the fixed-size symmetric flag.
    pub fn set_symmetric(&mut self, value: bool) {
        self.symmetric = value;
    }
    /// Read the fixed-size abstract flag.
    pub fn is_abstract(&self) -> bool {
        self.is_abstract
    }
    /// Update the fixed-size abstract flag.
    pub fn set_is_abstract(&mut self, value: bool) {
        self.is_abstract = value;
    }
    /// Borrow the inverse name without creating an unadmitted copy.
    pub fn inverse_name(&self) -> Option<&LocalizedText> {
        self.inverse_name.as_ref().map(AsRef::as_ref)
    }

    /// Retire the previous inverse name and its credit only after the new owner is validated.
    pub fn set_inverse_name(&mut self, value: Decoded<LocalizedText>) -> EncodingResult<()> {
        self.base.require_domain(&value)?;
        self.inverse_name = Some(value);
        Ok(())
    }
}

impl TryFrom<Base> for ReferenceType {
    type Error = Error;
    fn try_from(base: Base) -> EncodingResult<Self> {
        Self::new(base, false, false, None)
    }
}

impl Node for ReferenceType {
    fn get_attribute_max_age(
        &self,
        timestamps_to_return: TimestampsToReturn,
        attribute_id: AttributeId,
        index_range: &NumericRange,
        data_encoding: &DataEncoding,
        max_age: f64,
    ) -> EncodingResult<Option<Decoded<DataValue>>> {
        match attribute_id {
            AttributeId::Symmetric => {
                let value: Decoded<Variant> = DecodeScope::new(self.allocation_budget())
                    .finish(self.symmetric)
                    .into();
                Ok(Some(value.into()))
            }
            AttributeId::IsAbstract => {
                let value: Decoded<Variant> = DecodeScope::new(self.allocation_budget())
                    .finish(self.is_abstract)
                    .into();
                Ok(Some(value.into()))
            }
            AttributeId::InverseName => self
                .inverse_name
                .as_ref()
                .map(Decoded::<DataValue>::try_from)
                .transpose(),
            _ => self.base.get_attribute_max_age(
                timestamps_to_return,
                attribute_id,
                index_range,
                data_encoding,
                max_age,
            ),
        }
    }

    fn set_attribute(
        &mut self,
        attribute_id: AttributeId,
        value: &Variant,
    ) -> Result<(), StatusCode> {
        match (attribute_id, value) {
            (AttributeId::Symmetric, Variant::Boolean(value)) => {
                self.symmetric = *value;
                Ok(())
            }
            (AttributeId::IsAbstract, Variant::Boolean(value)) => {
                self.is_abstract = *value;
                Ok(())
            }
            (AttributeId::InverseName, Variant::LocalizedText(value)) => {
                let scope = DecodeScope::new(self.allocation_budget());
                let name = value
                    .as_ref()
                    .try_clone(&scope)
                    .map_err(|error| error.status())?;
                self.set_inverse_name(scope.finish(name))
                    .map_err(|error| error.status())
            }
            (AttributeId::Symmetric | AttributeId::IsAbstract | AttributeId::InverseName, _) => {
                Err(StatusCode::BadTypeMismatch)
            }
            _ => self.base.set_attribute(attribute_id, value),
        }
    }
}
