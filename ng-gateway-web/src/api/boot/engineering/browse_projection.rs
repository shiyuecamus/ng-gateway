//! Project native browse data without duplicating the admitted page or its collections.

use ng_gateway_contracts::management::{
    channel::Sha256Digest,
    engineering::browse::{
        declaration::{
            AccessEntryView, AccessSelectionView, AlternateAccessView, ArrayDimensionView,
            CountReferenceView, CountResolutionView, DataDeclarationView, ObjectNameView,
            ObservedProjectionView, PrimitiveOriginView, PrimitiveView, ReportDataSetView,
            ReportEvidenceView, ReportKindView, VariableView,
        },
        location::{BrowseComponent, BrowseLocation as LocationView},
        BrowseDeclarationView, BrowseNodeView, BrowsePageView,
    },
};
use ng_gateway_domain::domain::engineering::{
    ArrayDimension, BrowseDeclaration, BrowseLocation, BrowseNode, BrowsePage, CountResolution,
    DataDeclaration, NativeAccessEntry, NativeAccessSelection, NativeAlternateAccess,
    NativeObjectName, NativeVariableDefinition, NodeComponent, ObservedProjection, PrimitiveOrigin,
    ReportDataSetView as ReportDataSet, ReportEvidenceView as ReportEvidence, ReportKind,
};
use serde::{ser::SerializeSeq, Serialize, Serializer};

/// Keep the admitted native page alive while writing the management view.
pub(super) struct BrowseBody(pub BrowsePage);

impl Serialize for BrowseBody {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        BrowsePageView {
            digest: Sha256Digest(self.0.digest.into()),
            location: location(&self.0.location),
            total: self.0.total,
            offset: self.0.offset,
            nodes: SliceView(&self.0.nodes, node),
        }
        .serialize(serializer)
    }
}

/// Serialize each projected element from its existing admitted backing.
pub(super) struct SliceView<'a, Item, View>(pub &'a [Item], pub fn(&'a Item) -> View);

impl<'a, Item, View: Serialize> Serialize for SliceView<'a, Item, View> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut output = serializer.serialize_seq(Some(self.0.len()))?;
        for element in self.0 {
            output.serialize_element(&(self.1)(element))?;
        }
        output.end()
    }
}

type Component<'a> = BrowseComponent<&'a str, &'a [u32]>;
type Components<'a> = SliceView<'a, NodeComponent, Component<'a>>;
type Location<'a> = LocationView<&'a str, Components<'a>>;
pub(super) type Dimensions<'a> = SliceView<'a, ArrayDimension, ArrayDimensionView<'a>>;
type Projections<'a> =
    SliceView<'a, ObservedProjection, ObservedProjectionView<'a, Dimensions<'a>>>;
type Declaration<'a> =
    BrowseDeclarationView<'a, Components<'a>, Projections<'a>, Dimensions<'a>, AlternateAccess<'a>>;

fn component(component: &NodeComponent) -> Component<'_> {
    BrowseComponent {
        name: &component.name,
        indices: &component.indices,
    }
}

fn location(location: &BrowseLocation) -> Location<'_> {
    match location {
        BrowseLocation::DataSets {
            server,
            domain,
            logical_node,
        } => LocationView::DataSets {
            server: *server,
            domain,
            logical_node,
        },
        BrowseLocation::ReportControls {
            server,
            domain,
            logical_node,
        } => LocationView::ReportControls {
            server: *server,
            domain,
            logical_node,
        },
        BrowseLocation::DataSetMembers {
            server,
            domain,
            logical_node,
            data_set,
        } => LocationView::DataSetMembers {
            server: *server,
            domain,
            logical_node,
            data_set,
        },
        BrowseLocation::AccessPoints { server } => LocationView::AccessPoints { server: *server },
        BrowseLocation::NetworkAddresses {
            server,
            access_point,
        } => LocationView::NetworkAddresses {
            server: *server,
            access_point,
        },
        BrowseLocation::AddressParameters {
            server,
            access_point,
            network,
        } => LocationView::AddressParameters {
            server: *server,
            access_point,
            network: *network,
        },
        BrowseLocation::LogicalDevices { server } => {
            LocationView::LogicalDevices { server: *server }
        }
        BrowseLocation::LogicalNodes { server, domain } => LocationView::LogicalNodes {
            server: *server,
            domain,
        },
        BrowseLocation::Data {
            server,
            domain,
            logical_node,
            path,
        } => LocationView::Data {
            server: *server,
            domain,
            logical_node,
            path: SliceView(path, component),
        },
        BrowseLocation::EnumerationValues {
            server,
            domain,
            logical_node,
            path,
        } => LocationView::EnumerationValues {
            server: *server,
            domain,
            logical_node,
            path: SliceView(path, component),
        },
    }
}

fn node(node: &BrowseNode) -> BrowseNodeView<'_, Declaration<'_>, Location<'_>> {
    BrowseNodeView {
        name: &node.name,
        declaration: declaration(&node.declaration),
        child_count: node.child_count,
        target: node.target.as_ref().map(location),
    }
}

fn declaration(value: &BrowseDeclaration) -> Declaration<'_> {
    match value {
        BrowseDeclaration::DataSet { observed_deletable } => BrowseDeclarationView::DataSet {
            observed_deletable: *observed_deletable,
        },
        BrowseDeclaration::ReportControl {
            report_kind,
            report_id,
            evidence,
            conf_rev,
            data_set: set,
        } => BrowseDeclarationView::ReportControl {
            report_kind: report_mode(*report_kind),
            report_id: report_id.as_deref(),
            evidence: report_evidence(evidence),
            conf_rev: *conf_rev,
            data_set: set.as_ref().map(data_set),
        },
        BrowseDeclaration::DataSetMember {
            member_index,
            variable: member,
        } => BrowseDeclarationView::DataSetMember {
            member_index: *member_index,
            variable: variable(member),
        },
        BrowseDeclaration::AccessPoint => BrowseDeclarationView::AccessPoint,
        BrowseDeclaration::NetworkAddress { index } => {
            BrowseDeclarationView::NetworkAddress { index: *index }
        }
        BrowseDeclaration::AddressParameter { value } => {
            BrowseDeclarationView::AddressParameter { value }
        }
        BrowseDeclaration::LogicalDevice {
            domain,
            declared_instance,
        } => BrowseDeclarationView::LogicalDevice {
            domain,
            declared_instance: declared_instance.as_deref(),
        },
        BrowseDeclaration::LogicalNode { declared_class } => BrowseDeclarationView::LogicalNode {
            declared_class: declared_class.as_deref(),
        },
        BrowseDeclaration::Data {
            domain,
            path,
            functional_constraint,
            functional_constraints,
            projections,
            definition,
            array_dimensions,
            indices,
        } => BrowseDeclarationView::Data {
            domain,
            path: SliceView(path, component),
            functional_constraint: functional_constraint.as_deref(),
            functional_constraints,
            projections: SliceView(projections, projection),
            definition: data_declaration(definition),
            array_dimensions: SliceView(array_dimensions, dimension),
            indices,
        },
        BrowseDeclaration::EnumerationValue { ordinal } => {
            BrowseDeclarationView::EnumerationValue { ordinal: *ordinal }
        }
    }
}

fn projection(value: &ObservedProjection) -> ObservedProjectionView<'_, Dimensions<'_>> {
    ObservedProjectionView {
        functional_constraint: &value.functional_constraint,
        array_dimensions: SliceView(&value.array_dimensions, dimension),
        structure_packed: value.structure_packed,
        component_count: value.component_count,
    }
}

pub(super) fn dimension(value: &ArrayDimension) -> ArrayDimensionView<'_> {
    ArrayDimensionView {
        count: value.count,
        packed: value.packed,
        count_reference: value
            .count_reference
            .as_ref()
            .map(|count| CountReferenceView {
                name: &count.name,
                resolution: match count.resolution {
                    CountResolution::TemplateDefault => CountResolutionView::TemplateDefault,
                    CountResolution::InstanceOverride => CountResolutionView::InstanceOverride,
                    CountResolution::TemplateAndInstance => {
                        CountResolutionView::TemplateAndInstance
                    }
                    CountResolution::MissingValue => CountResolutionView::MissingValue,
                    CountResolution::SettingGroupDependent => {
                        CountResolutionView::SettingGroupDependent
                    }
                    CountResolution::NonUniformInstances => {
                        CountResolutionView::NonUniformInstances
                    }
                },
                value_kind: count.value_kind.as_deref(),
            }),
    }
}

pub(super) fn data_declaration(value: &DataDeclaration) -> DataDeclarationView<'_> {
    match value {
        DataDeclaration::DataObject { cdc } => DataDeclarationView::DataObject {
            cdc: cdc.as_deref(),
        },
        DataDeclaration::Structure => DataDeclarationView::Structure,
        DataDeclaration::Value { data_type } => DataDeclarationView::Value {
            data_type: PrimitiveView {
                origin: match data_type.origin {
                    PrimitiveOrigin::Declared => PrimitiveOriginView::Declared,
                    PrimitiveOrigin::Observed => PrimitiveOriginView::Observed,
                },
                name: &data_type.name,
                width_bits: data_type.width_bits,
                max_length: data_type.max_length,
                wire_length: data_type.wire_length,
                exponent_width_bits: data_type.exponent_width_bits,
                binary_time_date: data_type.binary_time_date,
            },
        },
        DataDeclaration::Enumeration { type_id } => DataDeclarationView::Enumeration { type_id },
    }
}

pub(super) fn data_set(value: &ReportDataSet) -> ReportDataSetView<'_> {
    ReportDataSetView {
        domain: &value.domain,
        logical_node: &value.logical_node,
        name: &value.name,
    }
}

pub(super) fn report_mode(value: ReportKind) -> ReportKindView {
    match value {
        ReportKind::Buffered => ReportKindView::Buffered,
        ReportKind::Unbuffered => ReportKindView::Unbuffered,
    }
}

pub(super) fn report_evidence(value: &ReportEvidence) -> ReportEvidenceView<'_> {
    match value {
        ReportEvidence::Declared {
            template_name,
            instance_number,
        } => ReportEvidenceView::Declared {
            template_name,
            instance_number: *instance_number,
        },
        ReportEvidence::Observed {
            enabled,
            reservation,
            sequence_number,
            general_interrogation,
            purge_buffer,
            entry_id_hex,
            time_of_entry_hex,
            reservation_time_seconds,
            owner_hex,
        } => ReportEvidenceView::Observed {
            enabled: *enabled,
            reservation: *reservation,
            sequence_number: *sequence_number,
            general_interrogation: *general_interrogation,
            purge_buffer: *purge_buffer,
            entry_id_hex: entry_id_hex.as_deref(),
            time_of_entry_hex: time_of_entry_hex.as_deref(),
            reservation_time_seconds: *reservation_time_seconds,
            owner_hex: owner_hex.as_deref(),
        },
    }
}

pub(super) struct AlternateAccess<'a>(&'a NativeAlternateAccess);

impl Serialize for AlternateAccess<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        AlternateAccessView {
            entries: SliceView(&self.0.entries, access_entry),
        }
        .serialize(serializer)
    }
}

fn access_entry(value: &NativeAccessEntry) -> AccessEntryView<'_, AlternateAccess<'_>> {
    AccessEntryView {
        component_name: value.component_name.as_deref(),
        selection: match &value.selection {
            NativeAccessSelection::Component { name } => AccessSelectionView::Component { name },
            NativeAccessSelection::Index { index } => AccessSelectionView::Index { index: *index },
            NativeAccessSelection::IndexRange { low_index, count } => {
                AccessSelectionView::IndexRange {
                    low_index: *low_index,
                    count: *count,
                }
            }
            NativeAccessSelection::AllElements => AccessSelectionView::AllElements,
        },
        nested: value.nested.as_ref().map(AlternateAccess),
    }
}

pub(super) fn variable(value: &NativeVariableDefinition) -> VariableView<'_, AlternateAccess<'_>> {
    VariableView {
        name: match &value.name {
            NativeObjectName::Domain { domain, item } => ObjectNameView::Domain { domain, item },
            NativeObjectName::Vmd { item } => ObjectNameView::Vmd { item },
            NativeObjectName::Association { item } => ObjectNameView::Association { item },
        },
        alternate_access: value.alternate_access.as_ref().map(AlternateAccess),
    }
}
