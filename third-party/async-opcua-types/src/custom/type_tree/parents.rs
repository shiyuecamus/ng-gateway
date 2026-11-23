//! Native type-cache parents operations retain the canonical original-domain owners.

use super::*;

impl ParentIds {
    /// Start an allocation-free hierarchy in the original type-cache domain.
    pub fn new(budget: &ByteBudget) -> Self {
        Self {
            parent_ids: HashMap::new(),
            backing: ByteLease::new(budget.clone()),
            scope: DecodeScope::new(budget),
        }
    }

    /// Borrow the resource domain retained by this hierarchy.
    pub fn allocation_budget(&self) -> &ByteBudget {
        self.backing.budget()
    }

    /// Add one relation after admitting backing and native identifier copies.
    /// Failure consumes the unfinished hierarchy, so no partially built cache can be published.
    pub fn add_type(mut self, node_id: &NodeId, parent_id: &NodeId) -> Result<Self, Error> {
        if let Some(existing) = self.parent_ids.get(node_id) {
            return if existing == parent_id {
                Ok(self)
            } else {
                Err(Error::new(
                    StatusCode::BadDecodingError,
                    "Conflicting immediate type parents",
                ))
            };
        }
        if node_id == parent_id {
            return Err(Error::new(
                StatusCode::BadDecodingError,
                "Self-referencing type parent",
            ));
        }
        storage::reserve_map(&mut self.parent_ids, &mut self.backing, 1)?;
        let node_id = node_id.try_clone(&self.scope)?;
        let parent_id = parent_id.try_clone(&self.scope)?;
        self.parent_ids.insert(node_id, parent_id);
        Ok(self)
    }

    /// Reject cycles with linear traversal and explicitly admitted temporary visitation storage.
    pub(super) fn validate(&self) -> Result<(), Error> {
        if self.parent_ids.is_empty() {
            return Ok(());
        }
        let mut backing = ByteLease::new(self.allocation_budget().clone());
        let mut states = HashMap::<&NodeId, u8>::new();
        let count = self
            .parent_ids
            .len()
            .checked_mul(2)
            .and_then(|n| n.checked_add(1))
            .ok_or_else(|| {
                Error::new(
                    StatusCode::BadEncodingLimitsExceeded,
                    "Type validation count overflow",
                )
            })?;
        storage::reserve_map(&mut states, &mut backing, count)?;
        for start in self.parent_ids.keys() {
            if states.get(start) == Some(&2) {
                continue;
            }
            let mut current = start;
            loop {
                match states.get(current) {
                    Some(1) => {
                        return Err(Error::new(
                            StatusCode::BadDecodingError,
                            "Cyclic type parent hierarchy",
                        ))
                    }
                    Some(2) => break,
                    _ => {
                        states.insert(current, 1);
                    }
                }
                match self.parent_ids.get(current) {
                    Some(parent) => current = parent,
                    None => break,
                }
            }
            let mut current = start;
            while states.get(current) == Some(&1) {
                states.insert(current, 2);
                match self.parent_ids.get(current) {
                    Some(parent) => current = parent,
                    None => break,
                }
            }
        }
        Ok(())
    }

    /// Get the data type variant, essentially checking if it needs special treatment,
    /// by traversing up the hierarchy until we hit a known type.
    pub fn get_data_type_variant(&self, id: &NodeId) -> Option<DataTypeVariant> {
        let mut id = id;
        for _ in 0..=self.parent_ids.len() {
            if let Ok(t) = id.as_data_type_id() {
                match t {
                    crate::DataTypeId::Boolean
                    | crate::DataTypeId::SByte
                    | crate::DataTypeId::Byte
                    | crate::DataTypeId::Int16
                    | crate::DataTypeId::UInt16
                    | crate::DataTypeId::Int32
                    | crate::DataTypeId::UInt32
                    | crate::DataTypeId::Int64
                    | crate::DataTypeId::UInt64
                    | crate::DataTypeId::Float
                    | crate::DataTypeId::Double
                    | crate::DataTypeId::String
                    | crate::DataTypeId::DateTime
                    | crate::DataTypeId::Guid
                    | crate::DataTypeId::ByteString
                    | crate::DataTypeId::XmlElement
                    | crate::DataTypeId::NodeId
                    | crate::DataTypeId::ExpandedNodeId
                    | crate::DataTypeId::StatusCode
                    | crate::DataTypeId::QualifiedName
                    | crate::DataTypeId::LocalizedText
                    | crate::DataTypeId::DataValue
                    | crate::DataTypeId::DiagnosticInfo
                    | crate::DataTypeId::BaseDataType => return Some(DataTypeVariant::Primitive),
                    crate::DataTypeId::Structure | crate::DataTypeId::Decimal => {
                        return Some(DataTypeVariant::Structure)
                    }
                    crate::DataTypeId::Enumeration => return Some(DataTypeVariant::Enumeration),
                    _ => (),
                }
            }

            id = self.parent_ids.get(id)?;
        }
        None
    }

    /// Get the variant type for the given `id` by recursively traversing up
    /// the hierarchy until we hit a known type.
    pub fn get_builtin_type(&self, id: &NodeId) -> Option<VariantScalarTypeId> {
        let mut id = id;
        for _ in 0..=self.parent_ids.len() {
            if let Ok(t) = id.as_data_type_id() {
                match t {
                    crate::DataTypeId::Boolean => return Some(VariantScalarTypeId::Boolean),
                    crate::DataTypeId::SByte => return Some(VariantScalarTypeId::SByte),
                    crate::DataTypeId::Byte => return Some(VariantScalarTypeId::Byte),
                    crate::DataTypeId::Int16 => return Some(VariantScalarTypeId::Int16),
                    crate::DataTypeId::UInt16 => return Some(VariantScalarTypeId::UInt16),
                    crate::DataTypeId::Int32 => return Some(VariantScalarTypeId::Int32),
                    crate::DataTypeId::UInt32 => return Some(VariantScalarTypeId::UInt32),
                    crate::DataTypeId::Int64 => return Some(VariantScalarTypeId::Int64),
                    crate::DataTypeId::UInt64 => return Some(VariantScalarTypeId::UInt64),
                    crate::DataTypeId::Float => return Some(VariantScalarTypeId::Float),
                    crate::DataTypeId::Double => return Some(VariantScalarTypeId::Double),
                    crate::DataTypeId::String => return Some(VariantScalarTypeId::String),
                    crate::DataTypeId::DateTime => return Some(VariantScalarTypeId::DateTime),
                    crate::DataTypeId::Guid => return Some(VariantScalarTypeId::Guid),
                    crate::DataTypeId::ByteString => return Some(VariantScalarTypeId::ByteString),
                    crate::DataTypeId::XmlElement => return Some(VariantScalarTypeId::XmlElement),
                    crate::DataTypeId::NodeId => return Some(VariantScalarTypeId::NodeId),
                    crate::DataTypeId::ExpandedNodeId => {
                        return Some(VariantScalarTypeId::ExpandedNodeId)
                    }
                    crate::DataTypeId::StatusCode => return Some(VariantScalarTypeId::StatusCode),
                    crate::DataTypeId::QualifiedName => {
                        return Some(VariantScalarTypeId::QualifiedName)
                    }
                    crate::DataTypeId::LocalizedText => {
                        return Some(VariantScalarTypeId::LocalizedText)
                    }
                    // ExtensionObject in this context just means "Structure", which is what
                    // the base type in the type hierarchy is.
                    crate::DataTypeId::Structure | crate::DataTypeId::Decimal => {
                        return Some(VariantScalarTypeId::ExtensionObject)
                    }
                    crate::DataTypeId::DataValue => return Some(VariantScalarTypeId::DataValue),
                    crate::DataTypeId::DiagnosticInfo => {
                        return Some(VariantScalarTypeId::DiagnosticInfo)
                    }
                    crate::DataTypeId::Enumeration => return Some(VariantScalarTypeId::Int32),
                    // Not sure if this is actually correct, it's the only thing that really makes sense.
                    crate::DataTypeId::BaseDataType => return Some(VariantScalarTypeId::Variant),
                    _ => (),
                }
            }
            id = self.parent_ids.get(id)?;
        }
        None
    }
}
