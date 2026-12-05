//! Native declaration descriptions shared by browse and comparison.

#[cfg(test)]
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::Serialize;
#[cfg(test)]
use std::borrow::Cow;

/// One compact outer-to-inner axis of a native array declaration.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ArrayDimensionView<'a> {
    /// Cardinality of this exact axis, without expanding its elements.
    pub count: Option<u32>,
    /// Observed MMS packing; absent when the source establishes only SCL declarations.
    pub packed: Option<bool>,
    /// Exact symbolic reference and its retained declaration evidence, when present.
    pub count_reference: Option<CountReferenceView<'a>>,
}

/// Count evidence cannot establish a runtime value or write permission.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct CountReferenceView<'a> {
    /// DA/BDA name within the same source type definition.
    pub name: &'a str,
    /// Origin or unresolved condition of the array cardinality.
    pub resolution: CountResolutionView,
    /// Uniform value kind of the underlying declared count evidence.
    pub value_kind: Option<&'a str>,
}

/// Known origins and unknown conditions are separate wire values.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum CountResolutionView {
    /// Template values establish the cardinality.
    TemplateDefault,
    /// Instance overrides establish the cardinality.
    InstanceOverride,
    /// Defaults and overrides establish the same cardinality.
    TemplateAndInstance,
    /// At least one represented instance has no cardinality value.
    MissingValue,
    /// Active setting-group selection is unavailable.
    SettingGroupDependent,
    /// Indexed instances cannot establish one uniform native element type.
    NonUniformInstances,
}

/// Bounded native type descriptor, retaining widths and exact declared identity.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct PrimitiveView<'a> {
    /// Declaration and observation are separate evidence origins.
    pub origin: PrimitiveOriginView,
    /// Protocol type family, not a gateway SDK coercion.
    pub name: &'a str,
    /// Integer/float width in bits, where declared.
    pub width_bits: Option<u8>,
    /// &'a str/octet maximum, where declared.
    pub max_length: Option<u16>,
    /// Exact MMS signed length, including variable constraints; never narrowed to u16.
    pub wire_length: Option<i32>,
    /// Actual MMS floating exponent width, where observed.
    pub exponent_width_bits: Option<u8>,
    /// Actual MMS TimeOfDay date choice, where observed.
    pub binary_time_date: Option<bool>,
}

/// A type nameplate does not replace the device's actual wire specification.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PrimitiveOriginView {
    Declared,
    Observed,
}

/// Objects, structures and native values remain different declaration roles.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DataDeclarationView<'a> {
    /// An object carries its declared CDC; this is not a live conformance result.
    DataObject { cdc: Option<&'a str> },
    /// A structured DA/BDA; its children retain native order and inherited FC.
    Structure,
    /// Native primitive metadata without an inferred gateway coercion.
    Value { data_type: PrimitiveView<'a> },
    /// Enum identity remains separate from its paginated ordinal/label entries.
    Enumeration { type_id: &'a str },
}

/// Independent observed wire projection; union child order never substitutes for it.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ObservedProjectionView<'a, Dimensions> {
    pub functional_constraint: &'a str,
    pub array_dimensions: Dimensions,
    pub structure_packed: Option<bool>,
    /// Local wire component count; complete order remains in retained source evidence.
    pub component_count: usize,
}

/// Native report buffering mode.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ReportKindView {
    Buffered,
    Unbuffered,
}

/// Exact list owner, independently of the report control block's owner.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ReportDataSetView<'a> {
    pub domain: &'a str,
    pub logical_node: &'a str,
    pub name: &'a str,
}

/// Source qualification prevents a live diagnostic from becoming an allocation claim.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReportEvidenceView<'a> {
    Declared {
        template_name: &'a str,
        instance_number: Option<u32>,
    },
    Observed {
        enabled: bool,
        reservation: Option<bool>,
        sequence_number: u16,
        general_interrogation: bool,
        purge_buffer: Option<bool>,
        entry_id_hex: Option<&'a str>,
        time_of_entry_hex: Option<&'a str>,
        reservation_time_seconds: Option<i16>,
        owner_hex: Option<&'a str>,
    },
}

/// Exact MMS object scope; association and VMD names never acquire a synthetic domain.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ObjectNameView<'a> {
    Domain { domain: &'a str, item: &'a str },
    Vmd { item: &'a str },
    Association { item: &'a str },
}

/// One ordered member's complete wire reference and access description.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct VariableView<'a, Alternate> {
    pub name: ObjectNameView<'a>,
    pub alternate_access: Option<Alternate>,
}

/// Access alternatives remain ordered, recursive and unexpanded.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct AlternateAccessView<Entries> {
    pub entries: Entries,
}

/// Named output components are distinct from the selected input component.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct AccessEntryView<'a, Alternate> {
    pub component_name: Option<&'a str>,
    pub selection: AccessSelectionView<'a>,
    pub nested: Option<Alternate>,
}

/// Exact range cardinality and all-elements semantics survive engineering browsing.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AccessSelectionView<'a> {
    Component { name: &'a str },
    Index { index: u32 },
    IndexRange { low_index: u32, count: u32 },
    AllElements,
}

/// Give recursive alternate access a stable schema identity before discovering its children.
#[cfg(test)]
#[derive(Serialize)]
#[serde(transparent)]
pub(in crate::management::engineering) struct AlternateSchema<'a>(
    pub AlternateAccessView<Vec<AccessEntryView<'a, Self>>>,
);

#[cfg(test)]
impl JsonSchema for AlternateSchema<'_> {
    fn schema_name() -> Cow<'static, str> {
        "NativeAlternateAccess".into()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        AlternateAccessView::<Vec<AccessEntryView<'_, Self>>>::json_schema(generator)
    }
}
