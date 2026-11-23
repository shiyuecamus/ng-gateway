//! Native type-cache builder operations retain the canonical original-domain owners.

use super::*;

impl TypeTreeBuilder {
    /// Start a cache in the original hierarchy domain without allocating lookup backing.
    pub fn new(parent_ids: ParentIds) -> Self {
        let budget = parent_ids.allocation_budget().clone();
        Self {
            data: TypeTreeData {
                struct_types: HashMap::new(),
                enum_types: HashMap::new(),
                other_types: HashMap::new(),
                parent_ids,
                encoding_to_structure: HashMap::new(),
                struct_backing: ByteLease::new(budget.clone()),
                enum_backing: ByteLease::new(budget.clone()),
                other_backing: ByteLease::new(budget.clone()),
                encoding_backing: ByteLease::new(budget.clone()),
            },
            scope: DecodeScope::new(&budget),
        }
    }

    /// Borrow the complete parent hierarchy used to parse structure field types.
    pub fn parent_ids(&self) -> &ParentIds {
        &self.data.parent_ids
    }

    /// Add a relation while retaining consuming failure semantics for the unfinished cache.
    pub fn add_parent(mut self, child: &NodeId, parent: &NodeId) -> Result<Self, Error> {
        let budget = self.data.parent_ids.allocation_budget().clone();
        let old = std::mem::replace(&mut self.data.parent_ids, ParentIds::new(&budget));
        self.data.parent_ids = old.add_type(child, parent)?;
        Ok(self)
    }

    /// Add admitted metadata; duplicate type or encoding identities reject the unfinished cache.
    pub fn add_type(mut self, id: &NodeId, info: impl Into<TypeInfo>) -> Result<Self, Error> {
        if self.data.struct_types.contains_key(id)
            || self.data.enum_types.contains_key(id)
            || self.data.other_types.contains_key(id)
        {
            return Err(Error::new(
                StatusCode::BadDecodingError,
                "Duplicate data type identity",
            ));
        }
        let budget = self.data.parent_ids.allocation_budget();
        let key = id.try_clone(&self.scope)?;
        match info.into() {
            TypeInfo::Struct(info) => {
                if &info.node_id != id {
                    return Err(Error::new(
                        StatusCode::BadInvalidArgument,
                        "Structure metadata identity differs from its lookup key",
                    ));
                }
                if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                    budget,
                    info.allocation_budget(),
                ) {
                    return Err(Error::new(
                        StatusCode::BadInvalidArgument,
                        "Foreign structure metadata domain",
                    ));
                }
                storage::reserve_map(
                    &mut self.data.struct_types,
                    &mut self.data.struct_backing,
                    1,
                )?;
                for encoding in [
                    &info.encoding_ids.binary_id,
                    &info.encoding_ids.xml_id,
                    &info.encoding_ids.json_id,
                ] {
                    if encoding.is_null() {
                        continue;
                    }
                    if self.data.encoding_to_structure.contains_key(encoding) {
                        return Err(Error::new(
                            StatusCode::BadDecodingError,
                            "Duplicate type encoding identity",
                        ));
                    }
                    storage::reserve_map(
                        &mut self.data.encoding_to_structure,
                        &mut self.data.encoding_backing,
                        1,
                    )?;
                    let encoding = encoding.try_clone(&self.scope)?;
                    self.data
                        .encoding_to_structure
                        .insert(encoding, info.clone());
                }
                self.data.struct_types.insert(key, info);
            }
            TypeInfo::Enum(info) => {
                if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                    budget,
                    info.data.allocation_budget(),
                ) {
                    return Err(Error::new(
                        StatusCode::BadInvalidArgument,
                        "Foreign enum metadata domain",
                    ));
                }
                storage::reserve_map(&mut self.data.enum_types, &mut self.data.enum_backing, 1)?;
                self.data.enum_types.insert(key, info);
            }
            TypeInfo::Primitive(info) => {
                storage::reserve_map(&mut self.data.other_types, &mut self.data.other_backing, 1)?;
                self.data.other_types.insert(key, info);
            }
        }
        Ok(self)
    }

    /// Publish a single immutable cache after admitting its final shared-owner allocation.
    pub fn finish(self) -> Result<DataTypeTree, Error> {
        self.data.parent_ids.validate()?;
        let Self { data, scope } = self;
        Ok(DataTypeTree {
            data: SharedDecoded::from(scope.finish(data)),
        })
    }
}

impl DataTypeTree {
    /// Borrow the original resident-cache resource domain.
    pub fn allocation_budget(&self) -> &ByteBudget {
        self.data.allocation_budget()
    }

    /// Borrow native type metadata without exposing raw shared pointers.
    pub fn get_type(&self, id: &NodeId) -> Option<TypeInfoRef<'_>> {
        if let Some(info) = self.data.struct_types.get(id) {
            Some(TypeInfoRef::Struct(info))
        } else if let Some(info) = self.data.enum_types.get(id) {
            Some(TypeInfoRef::Enum(info))
        } else {
            self.data.other_types.get(id).map(TypeInfoRef::Primitive)
        }
    }

    /// Borrow a shareable, admitted structure metadata handle.
    pub fn get_struct_type(&self, id: &NodeId) -> Option<&StructTypeInfo> {
        self.data.struct_types.get(id)
    }

    /// Borrow the immutable native parent hierarchy.
    pub fn parent_ids(&self) -> &ParentIds {
        &self.data.parent_ids
    }

    /// Validate that a structure handle belongs to this exact immutable schema snapshot.
    pub(crate) fn owns_structure(&self, info: &StructTypeInfo) -> bool {
        self.get_struct_type(&info.node_id)
            .is_some_and(|registered| SharedDecoded::ptr_eq(&registered.data, &info.data))
    }

    /// Borrow the exact metadata registered for an encoding without copying its data type ID.
    pub fn get_struct_type_for_encoding(&self, id: &NodeId) -> Option<&StructTypeInfo> {
        self.data.encoding_to_structure.get(id)
    }
}
