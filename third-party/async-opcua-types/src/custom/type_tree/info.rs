//! Native type-cache info operations retain the canonical original-domain owners.

use super::*;
use crate::{
    admission::Decoded, extension_object::body::ExtensionBody, EnumDefinition, StructureDefinition,
};

impl ParsedStructureField {
    /// Parse this from a structure field.
    fn from_field(
        f: &StructureField,
        scalar_type: VariantScalarTypeId,
        scope: &DecodeScope,
    ) -> Result<Self, Error> {
        if f.name.is_empty() || f.name.is_null() {
            return Err(Error::new(
                StatusCode::BadDecodingError,
                "Field has null name",
            ));
        }
        if f.name.as_ref().chars().count() > 512
            || f.name
                .as_ref()
                .chars()
                .any(|c| matches!(c as u32,0..=31|127..=159))
        {
            return Err(Error::new(
                StatusCode::BadDecodingError,
                "Invalid structure field name",
            ));
        }
        scope.reserve_array::<u8>(f.name.as_ref().len())?;
        scope.reserve_array::<u32>(f.array_dimensions.as_ref().map_or(0, Vec::len))?;
        let type_id = f.data_type.try_clone(scope)?;
        Ok(Self {
            name: f.name.as_ref().to_owned(),
            type_id,
            value_rank: f.value_rank,
            array_dimensions: f.array_dimensions.clone(),
            is_optional: f.is_optional,
            scalar_type,
        })
    }

    /// Validate that `value` could be this field.
    pub fn validate(&self, value: &Variant) -> Result<(), Error> {
        // A scalar Variant field is a complete value carrier, including arrays and null.
        // It does not require or permit a nested scalar-Variant runtime value.
        if self.scalar_type == VariantScalarTypeId::Variant && self.value_rank <= 0 {
            return Ok(());
        }
        let ty = match value.type_id() {
            VariantTypeId::ReservedScalar(_) | VariantTypeId::ReservedArray(_, _) => {
                return Err(Error::new(
                    StatusCode::BadInvalidArgument,
                    "Reserved binary identity cannot satisfy a known typed field",
                ))
            }
            VariantTypeId::Empty => {
                if !self.is_optional {
                    return Err(Error::new(
                        StatusCode::BadInvalidArgument,
                        format!("Got null value for non-nullable field {}", self.name),
                    ));
                } else {
                    return Ok(());
                }
            }
            VariantTypeId::Scalar(ty) => {
                if self.value_rank > 0 {
                    return Err(Error::new(
                        StatusCode::BadInvalidArgument,
                        format!(
                            "Field {} requires an array with rank {}",
                            self.name, self.value_rank
                        ),
                    ));
                }
                ty
            }
            VariantTypeId::Array(ty, dims) => {
                let rank = dims.map(|d| d.len()).unwrap_or(1);
                if rank as i32 != self.value_rank {
                    return Err(Error::new(
                        StatusCode::BadInvalidArgument,
                    format!("Invalid dimensions, array dimensions {:?} length must match field value rank {}",
                        dims, self.value_rank)));
                }
                ty
            }
        };
        if ty != self.scalar_type {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                format!(
                    "Invalid type for field {}. Got {}, expected {}",
                    self.name, ty, self.scalar_type
                ),
            ));
        }
        Ok(())
    }
}

impl StructTypeInfo {
    /// Get a field by index.
    pub fn get_field(&self, idx: usize) -> Option<&ParsedStructureField> {
        self.fields.get(idx)
    }

    /// Get a field by name.
    pub fn get_field_by_name(&self, idx: &str) -> Option<&ParsedStructureField> {
        self.field_index(idx)
            .and_then(|index| self.fields.get(index))
    }

    /// Borrow the original domain retained by this metadata handle.
    pub fn allocation_budget(&self) -> &ByteBudget {
        self.data.allocation_budget()
    }

    /// Resolve a field name without allocating or cloning its native backing.
    pub fn field_index(&self, name: &str) -> Option<usize> {
        self.index_by_name
            .find(self.hash.hash_one(name), |&index| {
                self.fields[index].name == name
            })
            .copied()
    }

    /// Return whether this struct is supported by the current version of the library.
    /// Unsupported values fail at codec boundaries before payload I/O or result allocation.
    ///
    /// Currently this is only structures and unions with subtyped values.
    pub fn is_supported(&self) -> bool {
        !matches!(
            self.structure_type,
            StructureType::StructureWithSubtypedValues | StructureType::UnionWithSubtypedValues
        )
    }
}

impl StructTypeInfo {
    /// Build metadata from an original admitted definition, name and encoding identities.
    /// New field backing is admitted before cloning; the source body remains charged throughout.
    pub fn from_definition(
        definition: ExtensionBody<StructureDefinition>,
        name: Decoded<String>,
        encoding_ids: Decoded<EncodingIds>,
        is_abstract: bool,
        node_id: &NodeId,
        parent_ids: &ParentIds,
    ) -> Result<Self, Error> {
        let budget = parent_ids.allocation_budget();
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            definition.allocation_budget(),
            budget,
        ) || !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            name.allocation_budget(),
            budget,
        ) || !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            encoding_ids.allocation_budget(),
            budget,
        ) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Foreign structure definition inputs",
            ));
        }
        let input = name
            .merge(encoding_ids, |name, ids| (name, ids))
            .map_err(|status| Error::new(status, "Structure input domain changed"))?;
        let data = SharedDecoded::build(DecodeScope::new(budget), |scope| {
            let (name, encoding_ids) = scope.adopt(input)?;
            let binary_optional_fields = if definition.structure_type
                == StructureType::StructureWithOptionalFields
            {
                let optional_count = definition
                    .fields
                    .iter()
                    .flatten()
                    .filter(|field| field.is_optional)
                    .take(33)
                    .count();
                crate::encoding::optional_fields::OptionalFieldMask::try_from((0, optional_count))
            } else {
                Ok(crate::encoding::optional_fields::OptionalFieldMask::default())
            };
            let count = definition.fields.as_ref().map_or(0, Vec::len);
            scope.reserve_array::<ParsedStructureField>(count)?;
            let mut fields: Vec<ParsedStructureField> = Vec::new();
            fields.try_reserve_exact(count).map_err(|_| {
                Error::new(StatusCode::BadOutOfMemory, "type field allocation failed")
            })?;
            if fields.capacity() != count {
                return Err(Error::new(
                    StatusCode::BadInternalError,
                    "type field backing differs from admission",
                ));
            }
            let mut index_lease = ByteLease::new(budget.clone());
            let mut index = HashTable::<usize>::new();
            let hash = RandomState::new();
            storage::reserve_table(&mut index, &mut index_lease, count, |&position| {
                hash.hash_one(fields[position].name.as_str())
            })?;
            for field in definition.fields.iter().flatten() {
                let scalar = parent_ids
                    .get_builtin_type(&field.data_type)
                    .ok_or_else(|| {
                        Error::new(
                            StatusCode::BadDecodingError,
                            "Unresolved structure field type",
                        )
                    })?;
                let field = ParsedStructureField::from_field(field, scalar, scope)?;
                let key = hash.hash_one(field.name.as_str());
                if index
                    .find(key, |&position| fields[position].name == field.name)
                    .is_some()
                {
                    return Err(Error::new(
                        StatusCode::BadDecodingError,
                        "Duplicate structure field name",
                    ));
                }
                let position = fields.len();
                fields.push(field);
                index.insert_unique(key, position, |&position| {
                    hash.hash_one(fields[position].name.as_str())
                });
            }
            let node_id = node_id.try_clone(scope)?;
            Ok(StructTypeData {
                structure_type: definition.structure_type,
                binary_optional_fields,
                fields,
                index_by_name: index,
                hash,
                _index_lease: index_lease,
                encoding_ids,
                is_abstract,
                node_id,
                name,
            })
        })?;
        Ok(Self { data })
    }
}

impl TryFrom<ExtensionBody<EnumDefinition>> for EnumTypeInfo {
    type Error = Error;

    fn try_from(definition: ExtensionBody<EnumDefinition>) -> Result<Self, Error> {
        let budget = definition.allocation_budget().clone();
        let data = SharedDecoded::build(DecodeScope::new(&budget), |scope| {
            let count = definition.fields.as_ref().map_or(0, Vec::len);
            let mut index_lease = ByteLease::new(budget.clone());
            let mut variants = HashMap::<i64, EnumField>::new();
            storage::reserve_map(&mut variants, &mut index_lease, count)?;
            let mut name_lease = ByteLease::new(budget.clone());
            let mut names = HashTable::<i64>::new();
            let hash = RandomState::new();
            storage::reserve_table(&mut names, &mut name_lease, count, |value| {
                hash.hash_one(variants[value].name.as_ref())
            })?;
            for field in definition.fields.iter().flatten() {
                if field.name.as_ref().is_empty()
                    || variants.contains_key(&field.value)
                    || names
                        .find(hash.hash_one(field.name.as_ref()), |value| {
                            variants[value].name == field.name
                        })
                        .is_some()
                {
                    return Err(Error::decoding("Duplicate or missing enum field identity"));
                }
                for text in [
                    &field.name,
                    &field.display_name.locale,
                    &field.display_name.text,
                    &field.description.locale,
                    &field.description.text,
                ] {
                    scope.reserve_array::<u8>(text.as_ref().len())?;
                }
                let field = field.clone();
                let key = hash.hash_one(field.name.as_ref());
                let value = field.value;
                variants.insert(value, field);
                names.insert_unique(key, value, |value| {
                    hash.hash_one(variants[value].name.as_ref())
                });
            }
            drop(names);
            drop(name_lease);
            Ok(EnumTypeData {
                variants,
                _index_lease: index_lease,
            })
        })?;
        Ok(Self { data })
    }
}
