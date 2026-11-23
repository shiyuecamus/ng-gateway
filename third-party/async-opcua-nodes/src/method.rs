// OPCUA for Rust
// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2017-2024 Adam Lock

//! Method state is fixed-size; admitted Argument properties use the normal node transaction.

use super::{
    base::Base,
    node::{Node, NodeBase},
};
use opcua_types::{
    admission::{DecodeScope, Decoded},
    numeric_range::NumericRange,
    AttributeId, DataEncoding, DataValue, EncodingResult, Error, StatusCode, TimestampsToReturn,
    Variant,
};

node_builder_impl!(MethodBuilder, Method);
node_builder_impl_component_of!(MethodBuilder);
node_builder_impl_generates_event!(MethodBuilder);

impl MethodBuilder {
    /// Set the fixed-size executable flag.
    pub fn executable(mut self, value: bool) -> Self {
        self.node.set_executable(value);
        self
    }
    /// Set the fixed-size per-user executable flag.
    pub fn user_executable(mut self, value: bool) -> Self {
        self.node.set_user_executable(value);
        self
    }
    /// Set the fixed-size write mask.
    pub fn write_mask(mut self, value: WriteMask) -> Self {
        self.node.set_write_mask(value);
        self
    }
}

/// A method retains guarded common properties and explicit execution flags.
#[derive(Debug)]
pub struct Method {
    pub(super) base: Base,
    pub(super) executable: bool,
    pub(super) user_executable: bool,
}

node_base_impl!(Method);

impl Method {
    /// Validate the method class before it can become an admitted node.
    pub fn new(base: Base, executable: bool, user_executable: bool) -> EncodingResult<Self> {
        if base.node_class() != NodeClass::Method {
            return Err(Error::new(
                StatusCode::BadNodeClassInvalid,
                "Common properties have a different method class",
            ));
        }
        Ok(Self {
            base,
            executable,
            user_executable,
        })
    }

    /// Check this complete method before publication.
    pub fn is_valid(&self) -> bool {
        self.base.is_valid() && self.base.node_class() == NodeClass::Method
    }
    /// Read the fixed-size executable flag.
    pub fn executable(&self) -> bool {
        self.executable
    }
    /// Update the fixed-size executable flag.
    pub fn set_executable(&mut self, value: bool) {
        self.executable = value;
    }
    /// Per-user permission cannot grant execution when the method itself is disabled.
    pub fn user_executable(&self) -> bool {
        self.executable && self.user_executable
    }
    /// Update the fixed-size per-user executable flag.
    pub fn set_user_executable(&mut self, value: bool) {
        self.user_executable = value;
    }
}

impl TryFrom<Base> for Method {
    type Error = Error;
    fn try_from(base: Base) -> EncodingResult<Self> {
        Self::new(base, true, true)
    }
}

impl Node for Method {
    fn get_attribute_max_age(
        &self,
        timestamps_to_return: TimestampsToReturn,
        attribute_id: AttributeId,
        index_range: &NumericRange,
        data_encoding: &DataEncoding,
        max_age: f64,
    ) -> EncodingResult<Option<Decoded<DataValue>>> {
        match attribute_id {
            AttributeId::Executable => {
                let value: Decoded<Variant> = DecodeScope::new(self.allocation_budget())
                    .finish(self.executable())
                    .into();
                Ok(Some(value.into()))
            }
            AttributeId::UserExecutable => {
                let value: Decoded<Variant> = DecodeScope::new(self.allocation_budget())
                    .finish(self.user_executable())
                    .into();
                Ok(Some(value.into()))
            }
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
            (AttributeId::Executable, Variant::Boolean(value)) => {
                self.executable = *value;
                Ok(())
            }
            (AttributeId::UserExecutable, Variant::Boolean(value)) => {
                self.user_executable = *value;
                Ok(())
            }
            (AttributeId::Executable | AttributeId::UserExecutable, _) => {
                Err(StatusCode::BadTypeMismatch)
            }
            _ => self.base.set_attribute(attribute_id, value),
        }
    }
}
