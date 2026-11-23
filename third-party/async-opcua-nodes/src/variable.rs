// OPCUA for Rust
// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2017-2024 Adam Lock

//! Variable updates commit complete admitted snapshots and retire previous backing immediately.

use super::{
    base::Base,
    node::{Node, NodeBase},
    value_shape::ValueShape,
    AccessLevel,
};
use opcua_types::{
    admission::{cloning::AdmittedClone, DecodeScope, Decoded},
    array::{values::Values, Array},
    numeric_range::NumericRange,
    AttributeId, DataEncoding, DataTypeId, DataValue, DateTime, EncodingResult, Error, StatusCode,
    TimestampsToReturn, Variant,
};

node_builder_impl!(VariableBuilder, Variable);
node_builder_impl_component_of!(VariableBuilder);
node_builder_impl_property_of!(VariableBuilder);

/// Complete owned initialization inputs; all variable backing is admitted before construction.
#[derive(Debug)]
pub struct VariableSpecification {
    /// Actual original-domain data type identity.
    pub data_type: Decoded<NodeId>,
    /// Whether history is retained by this source.
    pub historizing: bool,
    /// Declared scalar/array rank.
    pub value_rank: i32,
    /// Complete value, status and actual supplied timestamp provenance.
    pub value: Decoded<DataValue>,
    /// Fixed-size current/history access capabilities.
    pub access_level: AccessLevel,
    /// Per-user capabilities, which cannot grant an unavailable general capability.
    pub user_access_level: AccessLevel,
    /// Optional supported maximum dimensions; zero denotes an unknown maximum.
    pub array_dimensions: Option<Decoded<Vec<u32>>>,
    /// Optional exact minimum interval in milliseconds; zero continuous, minus one indeterminate.
    pub minimum_sampling_interval: Option<f64>,
}

impl VariableBuilder {
    /// Retain an actually admitted value snapshot.
    pub fn value(mut self, value: Decoded<Variant>) -> EncodingResult<Self> {
        self.node
            .prepare_data_value(value.map(DataValue::new_now))?
            .commit();
        Ok(self)
    }
    /// Preserve a complete supplied sample without replacing missing source time.
    pub fn data_value(mut self, value: Decoded<DataValue>) -> EncodingResult<Self> {
        self.node.prepare_data_value(value)?.commit();
        Ok(self)
    }
    /// Retain an actual admitted data type identity.
    pub fn data_type(mut self, value: Decoded<NodeId>) -> EncodingResult<Self> {
        self.node.set_data_type(value)?;
        Ok(self)
    }
    /// Set the fixed-size historizing flag.
    pub fn historizing(mut self, value: bool) -> Self {
        self.node.set_historizing(value);
        self
    }
    /// Set the fixed-size general access capabilities.
    pub fn access_level(mut self, value: AccessLevel) -> Self {
        self.node.set_access_level(value);
        self
    }
    /// Set the fixed-size per-user access capabilities.
    pub fn user_access_level(mut self, value: AccessLevel) -> Self {
        self.node.set_user_access_level(value);
        self
    }
    /// Validate and update the rank.
    pub fn value_rank(mut self, value: i32) -> EncodingResult<Self> {
        self.node.set_value_rank(value)?;
        Ok(self)
    }
    /// Retain the actual optional dimension owner.
    pub fn array_dimensions(mut self, value: Option<Decoded<Vec<u32>>>) -> EncodingResult<Self> {
        self.node.set_array_dimensions(value)?;
        Ok(self)
    }
    /// Set the fixed-size write mask.
    pub fn write_mask(mut self, value: WriteMask) -> Self {
        self.node.set_write_mask(value);
        self
    }
    /// Enable current writes in both capability masks.
    pub fn writable(mut self) -> Self {
        let general = self.node.access_level() | AccessLevel::CURRENT_WRITE;
        let user = self.node.user_access_level() | AccessLevel::CURRENT_WRITE;
        self.node.set_access_level(general);
        self.node.set_user_access_level(user);
        self
    }
    /// Enable historical reads in both capability masks.
    pub fn history_readable(mut self) -> Self {
        let general = self.node.access_level() | AccessLevel::HISTORY_READ;
        let user = self.node.user_access_level() | AccessLevel::HISTORY_READ;
        self.node.set_access_level(general);
        self.node.set_user_access_level(user);
        self
    }
    /// Enable historical writes in both capability masks.
    pub fn history_updatable(mut self) -> Self {
        let general = self.node.access_level() | AccessLevel::HISTORY_WRITE;
        let user = self.node.user_access_level() | AccessLevel::HISTORY_WRITE;
        self.node.set_access_level(general);
        self.node.set_user_access_level(user);
        self
    }
    /// Preserve the exact optional minimum interval; never silently clamp the advertised rate.
    pub fn minimum_sampling_interval(mut self, value: Option<f64>) -> EncodingResult<Self> {
        self.node.set_minimum_sampling_interval(value)?;
        Ok(self)
    }
    /// Stage a HasTypeDefinition relationship.
    pub fn has_type_definition(self, target: &NodeId) -> EncodingResult<Self> {
        self.reference(
            target,
            ReferenceTypeId::HasTypeDefinition,
            ReferenceDirection::Forward,
        )
    }
    /// Stage a HasModellingRule relationship.
    pub fn has_modelling_rule(self, target: &NodeId) -> EncodingResult<Self> {
        self.reference(
            target,
            ReferenceTypeId::HasModellingRule,
            ReferenceDirection::Forward,
        )
    }
}

/// A variable retains each mutable physical allocation through its actual final consumer.
#[derive(Debug)]
pub struct Variable {
    pub(super) base: Base,
    pub(super) data_type: Decoded<NodeId>,
    pub(super) historizing: bool,
    pub(super) value_rank: i32,
    pub(super) value: Decoded<DataValue>,
    pub(super) access_level: u8,
    pub(super) user_access_level: u8,
    pub(super) array_dimensions: Option<Decoded<Vec<u32>>>,
    pub(super) minimum_sampling_interval: Option<f64>,
}

/// Complete validated replacement that keeps exclusive access to its real target.
/// Dropping cancels without changing the resident value; commit cannot allocate or fail.
#[must_use = "Commit the prepared value or drop it to cancel"]
pub struct PreparedVariableValue<'a> {
    target: &'a mut Variable,
    value: Decoded<DataValue>,
}

impl PreparedVariableValue<'_> {
    /// Publish the already validated owner before retiring the previous value and its credit.
    pub fn commit(self) {
        self.target.value = self.value;
    }
}

node_base_impl!(Variable);

impl Variable {
    /// Validate complete owned initialization inputs before an admitted publication.
    pub fn new(base: Base, specification: VariableSpecification) -> EncodingResult<Self> {
        if base.node_class() != NodeClass::Variable || specification.data_type.is_null() {
            return Err(Error::new(
                StatusCode::BadNodeAttributesInvalid,
                "Variable class or data type is invalid",
            ));
        }
        base.require_domain(&specification.data_type)?;
        base.require_domain(&specification.value)?;
        if let Some(value) = &specification.array_dimensions {
            base.require_domain(value)?;
        }
        let value = Self::normalize_value(
            specification.value,
            specification.data_type.as_ref(),
            specification.value_rank,
        )?;
        let mut node = Self {
            base,
            data_type: specification.data_type,
            historizing: specification.historizing,
            value_rank: specification.value_rank,
            value,
            access_level: specification.access_level.bits(),
            user_access_level: specification.user_access_level.bits(),
            array_dimensions: specification.array_dimensions,
            minimum_sampling_interval: None,
        };
        node.set_minimum_sampling_interval(specification.minimum_sampling_interval)?;
        node.validate_shape(
            node.value.value.as_ref(),
            node.value_rank,
            node.array_dimensions(),
        )?;
        if node.value_rank <= 0
            && node
                .array_dimensions
                .as_ref()
                .is_some_and(|value| value.is_empty())
        {
            node.array_dimensions = None;
        }
        Ok(node)
    }

    fn normalize_value(
        mut value: Decoded<DataValue>,
        data_type: &NodeId,
        rank: i32,
    ) -> EncodingResult<Decoded<DataValue>> {
        if matches!(rank, -3 | -2 | 1)
            && data_type == &DataTypeId::Byte
            && matches!(&value.value, Some(Variant::ByteString(_)))
        {
            value.reserve_array::<Array>(1).map_err(|status| {
                Error::new(status, "Byte-array metadata exceeds original admission")
            })?;
            return Ok(value.map(|mut sample| {
                if let Some(Variant::ByteString(bytes)) = sample.value.take() {
                    sample.value = Some(Variant::Array(Box::new(Array::from(bytes))));
                }
                sample
            }));
        }
        Ok(value)
    }

    fn validate_shape(
        &self,
        value: Option<&Variant>,
        rank: i32,
        dimensions: Option<&[u32]>,
    ) -> EncodingResult<()> {
        ValueShape {
            rank,
            dimensions,
            value,
        }
        .validate()
        .map_err(|status| Error::new(status, "Variable value conflicts with its declared shape"))
    }

    /// Check a staged variable before the concrete admitted publication conversion.
    pub fn is_valid(&self) -> bool {
        self.base.is_valid()
            && self.base.node_class() == NodeClass::Variable
            && !self.data_type.is_null()
            && self
                .validate_shape(
                    self.value.value.as_ref(),
                    self.value_rank,
                    self.array_dimensions(),
                )
                .is_ok()
    }

    /// Select one owned sample while preserving original status and timestamp provenance.
    pub fn value(
        &self,
        timestamps: TimestampsToReturn,
        range: &NumericRange,
        _encoding: &DataEncoding,
        _max_age: f64,
    ) -> EncodingResult<Decoded<DataValue>> {
        self.value
            .as_ref()
            .select(range, timestamps, self.allocation_budget())
            .map_err(|status| Error::new(status, "Cannot select admitted variable sample"))
    }

    /// Set a server-produced update with current source and receipt timestamps.
    pub fn set_value(&mut self, range: &NumericRange, value: &Variant) -> EncodingResult<()> {
        let now = DateTime::now();
        self.set_value_range(value, range, StatusCode::Good, &now, &now)
    }

    /// Build a complete range update before publishing any value, status or time change.
    pub fn set_value_range(
        &mut self,
        value: &Variant,
        range: &NumericRange,
        status: StatusCode,
        server_time: &DateTime,
        source_time: &DateTime,
    ) -> EncodingResult<()> {
        let updated = self.replacement_for_range(value, range)?;
        self.set_value_direct(updated, status, server_time, source_time)
    }

    /// Construct an independently owned replacement without publishing any part of it.
    fn replacement_for_range(
        &self,
        value: &Variant,
        range: &NumericRange,
    ) -> EncodingResult<Decoded<Variant>> {
        let scope = DecodeScope::new(self.allocation_budget());
        let normalized = if matches!(self.value_rank, -3 | -2 | 1)
            && self.data_type.as_ref() == &DataTypeId::Byte
        {
            if let Variant::ByteString(bytes) = value {
                scope.reserve_array::<Array>(1)?;
                let bytes = bytes.try_clone(&scope)?;
                Some(scope.finish(Variant::Array(Box::new(Array::from(bytes)))))
            } else {
                None
            }
        } else {
            None
        };
        let input = normalized.as_ref().map_or(value, AsRef::as_ref);
        if range.is_none() {
            let scope = DecodeScope::new(self.allocation_budget());
            let copied = input.try_clone(&scope)?;
            Ok(scope.finish(copied))
        } else {
            let current = self.value.value.as_ref().ok_or_else(|| {
                Error::new(
                    StatusCode::BadIndexRangeInvalid,
                    "Variable has no value to replace",
                )
            })?;
            current
                .with_range(range, input, DecodeScope::new(self.allocation_budget()))
                .map_err(|status| {
                    Error::new(
                        status,
                        "Cannot construct complete variable range replacement",
                    )
                })
        }
    }

    /// Replace a complete sample or its range while preserving every supplied optional time field.
    /// New backing is complete before commit; temporary patch backing retires before publication.
    pub fn set_data_value_range(
        &mut self,
        value: Decoded<DataValue>,
        range: &NumericRange,
    ) -> EncodingResult<()> {
        self.base.require_domain(&value)?;
        if range.is_none() {
            self.prepare_data_value(value)?.commit();
            return Ok(());
        }
        let replacement = value.map_owned(|value, _budget| {
            let input = value.value.as_ref().ok_or_else(|| {
                Error::new(
                    StatusCode::BadTypeMismatch,
                    "A range update requires an actual value",
                )
            })?;
            let updated = self.replacement_for_range(input, range)?;
            Ok(updated.map(|updated| DataValue {
                value: Some(updated),
                status: value.status,
                source_timestamp: value.source_timestamp,
                source_picoseconds: value.source_picoseconds,
                server_timestamp: value.server_timestamp,
                server_picoseconds: value.server_picoseconds,
            }))
        })?;
        self.prepare_data_value(replacement)?.commit();
        Ok(())
    }

    /// Retain an already admitted update and the explicitly supplied original timestamps.
    pub fn set_value_direct(
        &mut self,
        value: Decoded<Variant>,
        status: StatusCode,
        server_time: &DateTime,
        source_time: &DateTime,
    ) -> EncodingResult<()> {
        self.prepare_data_value(value.map(|value| DataValue {
            value: Some(value),
            status: Some(status),
            source_timestamp: Some(*source_time),
            server_timestamp: Some(*server_time),
            source_picoseconds: None,
            server_picoseconds: None,
        }))?
        .commit();
        Ok(())
    }

    /// Validate the complete new owner while retaining exclusive access to this target.
    pub fn prepare_data_value(
        &mut self,
        value: Decoded<DataValue>,
    ) -> EncodingResult<PreparedVariableValue<'_>> {
        self.base.require_domain(&value)?;
        let value = Self::normalize_value(value, self.data_type.as_ref(), self.value_rank)?;
        self.validate_shape(
            value.value.as_ref(),
            self.value_rank,
            self.array_dimensions(),
        )?;
        Ok(PreparedVariableValue {
            target: self,
            value,
        })
    }
    /// Read the optional exact minimum interval in milliseconds.
    pub fn minimum_sampling_interval(&self) -> Option<f64> {
        self.minimum_sampling_interval
    }
    /// Validate metadata instead of changing the advertised rate silently.
    pub fn set_minimum_sampling_interval(&mut self, value: Option<f64>) -> EncodingResult<()> {
        if value.is_some_and(|value| !value.is_finite() || value < 0.0 && value != -1.0) {
            return Err(Error::new(
                StatusCode::BadOutOfRange,
                "Minimum sampling interval is invalid",
            ));
        }
        self.minimum_sampling_interval = value;
        Ok(())
    }
    /// Whether current values can be read.
    pub fn is_readable(&self) -> bool {
        self.access_level().contains(AccessLevel::CURRENT_READ)
    }
    /// Whether current values can be written.
    pub fn is_writable(&self) -> bool {
        self.access_level().contains(AccessLevel::CURRENT_WRITE)
    }
    /// Change the fixed-size write capability without allocating.
    pub fn set_writable(&mut self, enabled: bool) {
        let mut level = self.access_level();
        level.set(AccessLevel::CURRENT_WRITE, enabled);
        self.set_access_level(level);
    }
    /// Read general access capabilities.
    pub fn access_level(&self) -> AccessLevel {
        AccessLevel::from_bits_truncate(self.access_level)
    }
    /// Replace fixed-size general capabilities.
    pub fn set_access_level(&mut self, value: AccessLevel) {
        self.access_level = value.bits();
    }
    /// Read per-user access capabilities.
    pub fn user_access_level(&self) -> AccessLevel {
        AccessLevel::from_bits_truncate(self.user_access_level & self.access_level)
    }
    /// Replace fixed-size per-user capabilities.
    pub fn set_user_access_level(&mut self, value: AccessLevel) {
        self.user_access_level = value.bits();
    }
    /// Read the history flag.
    pub fn historizing(&self) -> bool {
        self.historizing
    }
    /// Replace the fixed-size history flag.
    pub fn set_historizing(&mut self, value: bool) {
        self.historizing = value;
    }
    /// Read the rank metadata.
    pub fn value_rank(&self) -> i32 {
        self.value_rank
    }
    /// Validate the new rank against the current snapshot before mutation.
    pub fn set_value_rank(&mut self, value: i32) -> EncodingResult<()> {
        self.validate_shape(self.value.value.as_ref(), value, self.array_dimensions())?;
        self.value_rank = value;
        Ok(())
    }
    /// Borrow optional maximum dimensions without copying their backing.
    pub fn array_dimensions(&self) -> Option<&[u32]> {
        self.array_dimensions
            .as_ref()
            .map(|value| value.as_ref().as_slice())
    }
    /// Commit only a complete valid dimension owner.
    pub fn set_array_dimensions(&mut self, value: Option<Decoded<Vec<u32>>>) -> EncodingResult<()> {
        if let Some(value) = &value {
            self.base.require_domain(value)?;
        }
        self.validate_shape(
            self.value.value.as_ref(),
            self.value_rank,
            value.as_ref().map(|value| value.as_ref().as_slice()),
        )?;
        self.array_dimensions = value.filter(|value| self.value_rank > 0 || !value.is_empty());
        Ok(())
    }
    /// Borrow the data type identifier without an unadmitted clone.
    pub fn data_type(&self) -> &NodeId {
        self.data_type.as_ref()
    }
    /// Replace the actual data type identity owner.
    pub fn set_data_type(&mut self, value: Decoded<NodeId>) -> EncodingResult<()> {
        self.base.require_domain(&value)?;
        if value.is_null() {
            return Err(Error::new(
                StatusCode::BadDataTypeIdUnknown,
                "Variable data type is null",
            ));
        }
        self.data_type = value;
        Ok(())
    }
}

impl TryFrom<Base> for Variable {
    type Error = Error;
    fn try_from(base: Base) -> EncodingResult<Self> {
        if base.node_class() != NodeClass::Variable {
            return Err(Error::new(
                StatusCode::BadNodeClassInvalid,
                "Staged variable has a different class",
            ));
        }
        let type_scope = DecodeScope::new(base.allocation_budget());
        let value_scope = DecodeScope::new(base.allocation_budget());
        // Unpublished builder defaults contain no heap payload and no replacement budget.
        Ok(Self {
            base,
            data_type: type_scope.finish(NodeId::null()),
            historizing: false,
            value_rank: -1,
            value: value_scope.finish(DataValue::from(Variant::Empty)),
            access_level: AccessLevel::CURRENT_READ.bits(),
            user_access_level: AccessLevel::CURRENT_READ.bits(),
            array_dimensions: None,
            minimum_sampling_interval: None,
        })
    }
}

impl Node for Variable {
    fn get_attribute_max_age(
        &self,
        timestamps: TimestampsToReturn,
        attribute: AttributeId,
        range: &NumericRange,
        encoding: &DataEncoding,
        max_age: f64,
    ) -> EncodingResult<Option<Decoded<DataValue>>> {
        match attribute {
            AttributeId::Value => self.value(timestamps, range, encoding, max_age).map(Some),
            AttributeId::DataType => Decoded::<DataValue>::try_from(&self.data_type).map(Some),
            AttributeId::Historizing => {
                let value: Decoded<Variant> = DecodeScope::new(self.allocation_budget())
                    .finish(self.historizing)
                    .into();
                Ok(Some(value.into()))
            }
            AttributeId::ValueRank => {
                let value: Decoded<Variant> = DecodeScope::new(self.allocation_budget())
                    .finish(self.value_rank)
                    .into();
                Ok(Some(value.into()))
            }
            AttributeId::AccessLevel => {
                let value: Decoded<Variant> = DecodeScope::new(self.allocation_budget())
                    .finish(self.access_level)
                    .into();
                Ok(Some(value.into()))
            }
            AttributeId::UserAccessLevel => {
                let value: Decoded<Variant> = DecodeScope::new(self.allocation_budget())
                    .finish(self.user_access_level().bits())
                    .into();
                Ok(Some(value.into()))
            }
            AttributeId::ArrayDimensions => self
                .array_dimensions
                .as_ref()
                .map(Decoded::<DataValue>::try_from)
                .transpose(),
            AttributeId::MinimumSamplingInterval => {
                Ok(self.minimum_sampling_interval.map(|value| {
                    let value: Decoded<Variant> = DecodeScope::new(self.allocation_budget())
                        .finish(value)
                        .into();
                    value.into()
                }))
            }
            _ => self
                .base
                .get_attribute_max_age(timestamps, attribute, range, encoding, max_age),
        }
    }
    fn set_attribute(&mut self, attribute: AttributeId, value: &Variant) -> Result<(), StatusCode> {
        match (attribute, value) {
            (AttributeId::DataType, Variant::NodeId(value)) => {
                let scope = DecodeScope::new(self.allocation_budget());
                let value = value
                    .as_ref()
                    .try_clone(&scope)
                    .map_err(|error| error.status())?;
                self.set_data_type(scope.finish(value))
                    .map_err(|error| error.status())
            }
            (AttributeId::Historizing, Variant::Boolean(value)) => {
                self.historizing = *value;
                Ok(())
            }
            (AttributeId::ValueRank, Variant::Int32(value)) => {
                self.set_value_rank(*value).map_err(|error| error.status())
            }
            (AttributeId::Value, value) => self
                .set_value(&NumericRange::default(), value)
                .map_err(|error| error.status()),
            (AttributeId::AccessLevel, Variant::Byte(value)) => {
                let value = AccessLevel::from_bits(*value).ok_or(StatusCode::BadOutOfRange)?;
                self.set_access_level(value);
                Ok(())
            }
            (AttributeId::UserAccessLevel, Variant::Byte(value)) => {
                let value = AccessLevel::from_bits(*value).ok_or(StatusCode::BadOutOfRange)?;
                self.set_user_access_level(value);
                Ok(())
            }
            (AttributeId::ArrayDimensions, Variant::Empty) => self
                .set_array_dimensions(None)
                .map_err(|error| error.status()),
            (AttributeId::ArrayDimensions, Variant::Array(array))
                if array.dimensions().is_none() =>
            {
                let Values::UInt32(values) = array.values() else {
                    return Err(StatusCode::BadTypeMismatch);
                };
                let scope = DecodeScope::new(self.allocation_budget());
                let values = values.try_clone(&scope).map_err(|error| error.status())?;
                self.set_array_dimensions(Some(scope.finish(values)))
                    .map_err(|error| error.status())
            }
            (AttributeId::MinimumSamplingInterval, Variant::Empty) => self
                .set_minimum_sampling_interval(None)
                .map_err(|error| error.status()),
            (AttributeId::MinimumSamplingInterval, Variant::Double(value)) => self
                .set_minimum_sampling_interval(Some(*value))
                .map_err(|error| error.status()),
            (
                AttributeId::DataType
                | AttributeId::Historizing
                | AttributeId::ValueRank
                | AttributeId::AccessLevel
                | AttributeId::UserAccessLevel
                | AttributeId::ArrayDimensions
                | AttributeId::MinimumSamplingInterval,
                _,
            ) => Err(StatusCode::BadTypeMismatch),
            _ => self.base.set_attribute(attribute, value),
        }
    }
}

#[cfg(test)]
mod owner_tests {
    use super::*;
    use crate::NodeType;
    use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
    use opcua_types::{LocalizedText, QualifiedName};

    fn variable(budget: &ByteBudget, prototype: &DataValue) -> EncodingResult<NodeType> {
        NodeType::try_from({
            let id = DecodeScope::new(budget).finish(NodeId::new(1, 42u32));
            let browse =
                Decoded::cloned(&QualifiedName::new(1, "Value"), DecodeScope::new(budget))?;
            let display =
                Decoded::cloned(&LocalizedText::new("", "Value"), DecodeScope::new(budget))?;
            let base = Base::new_full(
                id,
                NodeClass::Variable,
                browse,
                display,
                None,
                Some(0),
                Some(0),
            )?;
            let value = Decoded::cloned(prototype, DecodeScope::new(budget))?;
            Variable::new(
                base,
                VariableSpecification {
                    data_type: DecodeScope::new(budget).finish(NodeId::from(DataTypeId::String)),
                    historizing: false,
                    value_rank: -1,
                    value,
                    access_level: AccessLevel::CURRENT_READ | AccessLevel::CURRENT_WRITE,
                    user_access_level: AccessLevel::CURRENT_READ | AccessLevel::CURRENT_WRITE,
                    array_dimensions: None,
                    minimum_sampling_interval: Some(-1.0),
                },
            )
        }?)
    }

    #[test]
    fn concrete_node_record_denial_releases_completed_properties() -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let base = Base::new_full(
            DecodeScope::new(&budget).finish(NodeId::new(1, 42u32)),
            NodeClass::Variable,
            Decoded::cloned(&QualifiedName::new(1, "Value"), DecodeScope::new(&budget))?,
            Decoded::cloned(&LocalizedText::new("", "Value"), DecodeScope::new(&budget))?,
            None,
            None,
            None,
        )?;
        let mut value = Variable::try_from(base)?;
        value.set_data_type(DecodeScope::new(&budget).finish(NodeId::from(DataTypeId::String)))?;
        assert!(value.is_valid());
        let occupied = budget.used_bytes();
        let pressure = budget
            .reserve(budget.limit() - occupied)
            .ok_or_else(|| Error::new(StatusCode::BadInternalError, "test pressure admission"))?;
        assert!(matches!(NodeType::try_from(value),
            Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded));
        drop(pressure);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn variable_replacement_retires_actual_old_backing_and_read_owner_recovers(
    ) -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(64 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let original = DataValue::value_only("A".repeat(8192));
        let NodeType::Variable(mut node) = variable(&budget, &original)? else {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "Wrong node fixture class",
            ));
        };
        let metadata = budget.used_bytes() - 8192;
        let next = DataValue::value_only("new");
        node.prepare_data_value(Decoded::cloned(&next, DecodeScope::new(&budget))?)?
            .commit();
        assert_eq!(budget.used_bytes(), metadata + 3);
        let read = node.value(
            TimestampsToReturn::Both,
            &NumericRange::default(),
            &DataEncoding::Binary,
            0.0,
        )?;
        assert_eq!(read.as_ref(), &next);
        assert_eq!(budget.used_bytes(), metadata + 6);
        drop(read);
        assert_eq!(budget.used_bytes(), metadata + 3);
        let other = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let foreign = Decoded::cloned(&DataValue::value_only("foreign"), DecodeScope::new(&other))?;
        assert!(
            matches!(node.prepare_data_value(foreign), Err(error) if error.status() == StatusCode::BadInvalidArgument)
        );
        assert_eq!(
            other.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        assert_eq!(node.value.as_ref(), &next);
        let mut pressure = ByteLease::new(budget.clone());
        assert!(pressure.grow(budget.limit() - budget.used_bytes()));
        assert!(matches!(
            node.set_attribute(AttributeId::Value, &Variant::from("denied")),
            Err(StatusCode::BadEncodingLimitsExceeded)
        ));
        assert_eq!(node.value.as_ref(), &next);
        drop(pressure);
        drop(node);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn variable_range_replacement_is_atomic_and_keeps_explicit_sample_provenance(
    ) -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(64 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let source_time = DateTime::parse_from_rfc3339("2026-10-18T01:02:03.123456789Z")
            .expect("valid source timestamp fixture");
        let server_time = DateTime::parse_from_rfc3339("2026-10-18T01:02:04.987654321Z")
            .expect("valid server timestamp fixture");
        let original = DataValue {
            value: Some(Variant::from("水abcd")),
            status: Some(StatusCode::Good),
            source_timestamp: None,
            source_picoseconds: None,
            server_timestamp: Some(server_time),
            server_picoseconds: None,
        };
        let NodeType::Variable(mut node) = variable(&budget, &original)? else {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "Wrong node fixture class",
            ));
        };
        let baseline = budget.used_bytes();
        let range = NumericRange::try_from(1u32..=2).expect("valid native range fixture");
        let patch = Variant::from("XY");
        let mut pressure = ByteLease::new(budget.clone());
        assert!(pressure.grow(budget.limit() - baseline));
        assert!(
            matches!(node.set_value_range(&patch, &range, StatusCode::Good, &server_time, &source_time), Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
        );
        assert_eq!(node.value.as_ref(), &original);
        drop(pressure);
        node.set_value_range(&patch, &range, StatusCode::Good, &server_time, &source_time)?;
        assert_eq!(budget.used_bytes(), baseline);
        let read = node.value(
            TimestampsToReturn::Both,
            &NumericRange::default(),
            &DataEncoding::Binary,
            0.0,
        )?;
        assert_eq!(read.value, Some(Variant::from("水XYcd")));
        assert_eq!(read.source_timestamp, Some(source_time));
        assert_eq!(read.server_timestamp, Some(server_time));
        drop(read);
        assert_eq!(node.minimum_sampling_interval(), Some(-1.0));
        assert!(
            matches!(node.set_minimum_sampling_interval(Some(f64::NAN)), Err(error) if error.status() == StatusCode::BadOutOfRange)
        );
        assert_eq!(node.minimum_sampling_interval(), Some(-1.0));
        drop(node);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn complete_datavalue_range_preserves_optional_times_retires_patch_and_refuses_atomically(
    ) -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(64 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let server_time = DateTime::parse_from_rfc3339("2026-10-19T01:02:04.987654300Z")
            .expect("valid receipt timestamp fixture");
        let original = DataValue::value_only("水abcd");
        let NodeType::Variable(mut node) = variable(&budget, &original)? else {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "Wrong node fixture class",
            ));
        };
        let baseline = budget.used_bytes();
        let range = NumericRange::try_from(1u32..=2).expect("valid native range fixture");
        let patch = DataValue {
            value: Some(Variant::from("XY")),
            status: Some(StatusCode::Good),
            source_timestamp: None,
            source_picoseconds: None,
            server_timestamp: Some(server_time),
            server_picoseconds: Some(500),
        };
        let admitted = Decoded::cloned(&patch, DecodeScope::new(&budget))?;
        assert_eq!(budget.used_bytes(), baseline + 2);
        let mut pressure = ByteLease::new(budget.clone());
        assert!(pressure.grow(budget.limit() - budget.used_bytes()));
        assert!(matches!(node.set_data_value_range(admitted, &range),
            Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded));
        assert_eq!(node.value.as_ref(), &original);
        assert_eq!(
            budget.used_bytes(),
            budget.limit() - 2,
            "a refused patch must retire its actual temporary backing"
        );
        drop(pressure);
        assert_eq!(budget.used_bytes(), baseline);
        let foreign = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let admitted = Decoded::cloned(&patch, DecodeScope::new(&foreign))?;
        assert!(matches!(node.set_data_value_range(admitted, &range),
            Err(error) if error.status() == StatusCode::BadInvalidArgument));
        assert_eq!(
            foreign.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        assert_eq!(node.value.as_ref(), &original);
        node.set_data_value_range(Decoded::cloned(&patch, DecodeScope::new(&budget))?, &range)?;
        assert_eq!(
            budget.used_bytes(),
            baseline,
            "the resident replacement must not retain phantom credit for the dead patch"
        );
        let read = node.value(
            TimestampsToReturn::Both,
            &NumericRange::default(),
            &DataEncoding::Binary,
            0.0,
        )?;
        assert_eq!(read.value, Some(Variant::from("水XYcd")));
        assert_eq!(read.status, patch.status);
        assert_eq!(read.source_timestamp, None);
        assert_eq!(read.source_picoseconds, None);
        assert_eq!(read.server_timestamp, patch.server_timestamp);
        assert_eq!(read.server_picoseconds, patch.server_picoseconds);
        drop(read);
        let whole = DataValue::value_only("Q");
        node.set_data_value_range(
            Decoded::cloned(&whole, DecodeScope::new(&budget))?,
            &NumericRange::default(),
        )?;
        assert_eq!(node.value.as_ref(), &whole);
        assert_eq!(budget.used_bytes(), baseline - "水abcd".len() + 1);
        drop(node);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
