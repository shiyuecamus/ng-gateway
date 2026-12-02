//! Account for the storage that remains in the immutable compiled graph.

use super::{
    AddressParameter, ArrayDimension, DataNode, DeclaredValue, LogicalNode, Model, NodeKind,
    ReportControl, ReportEvidence,
};
use crate::{
    error::ProtocolError,
    mms::{
        alternate::{AlternateAccess, Selection},
        codec::{ObjectName, VariableDefinition},
        data::{AccessResult, Data},
    },
};
use std::{borrow::Cow, mem::size_of};

impl Model {
    /// Measure the complete retained graph under its original construction allowance.
    pub fn retained_bytes(&self, maximum: usize) -> Result<usize, ProtocolError> {
        let mut budget = Retention { bytes: 0, maximum };
        budget.charge(size_of::<Self>())?;
        budget.vector(&self.servers)?;
        for server in &self.servers {
            budget.charge(server.ied_name.as_deref().map_or(0, str::len))?;
            budget.vector(&server.access_points)?;
            for point in &server.access_points {
                budget.charge(point.name.len())?;
                budget.vector(&point.addresses)?;
                for address in &point.addresses {
                    budget.charge(address.subnetwork.len())?;
                    budget.address_parameters(&address.parameters)?;
                }
            }
            budget.slice::<usize>(server.device_indices.len())?;
            budget.vector(&server.logical_devices)?;
            for device in &server.logical_devices {
                budget.charge(device.declared_instance.as_deref().map_or(0, str::len))?;
                budget.charge(device.domain.len())?;
                budget.slice::<usize>(device.node_indices.len())?;
                if let Some(directory) = &device.observed_directory {
                    let names = directory.names();
                    budget.slice::<Box<str>>(names.len())?;
                    for name in names {
                        budget.charge(name.len())?;
                    }
                }
                budget.vector(&device.logical_nodes)?;
                for node in &device.logical_nodes {
                    budget.logical_node(node)?;
                }
            }
        }
        Ok(budget.bytes)
    }
}

struct Retention {
    bytes: usize,
    maximum: usize,
}

impl Retention {
    fn limit(&self) -> ProtocolError {
        ProtocolError::LimitExceeded {
            resource: "retained compiled model bytes",
            limit: self.maximum,
        }
    }

    fn charge(&mut self, bytes: usize) -> Result<(), ProtocolError> {
        self.bytes = self
            .bytes
            .checked_add(bytes)
            .filter(|total| *total <= self.maximum)
            .ok_or_else(|| self.limit())?;
        Ok(())
    }

    fn slice<T>(&mut self, count: usize) -> Result<(), ProtocolError> {
        self.charge(
            count
                .checked_mul(size_of::<T>())
                .ok_or_else(|| self.limit())?,
        )
    }

    fn vector<T>(&mut self, values: &Vec<T>) -> Result<(), ProtocolError> {
        self.slice::<T>(values.capacity())
    }

    fn address_parameters(
        &mut self,
        parameters: &Vec<AddressParameter>,
    ) -> Result<(), ProtocolError> {
        self.vector(parameters)?;
        for parameter in parameters {
            self.charge(parameter.kind.len())?;
            self.charge(parameter.value.len())?;
        }
        Ok(())
    }

    fn logical_node(&mut self, node: &LogicalNode) -> Result<(), ProtocolError> {
        self.charge(node.name.len())?;
        self.charge(node.declared_class.as_deref().map_or(0, str::len))?;
        self.slice::<usize>(node.object_indices.len())?;
        self.vector(&node.objects)?;
        for object in &node.objects {
            self.data_node(object)?;
        }
        self.slice::<usize>(node.instance_value_indices.len())?;
        self.vector(&node.instance_values)?;
        for instance in &node.instance_values {
            self.vector(&instance.path)?;
            for step in &instance.path {
                self.charge(step.name.len())?;
                self.vector(&step.indices)?;
            }
            self.declared_values(&instance.values)?;
            self.charge(instance.short_address.as_deref().map_or(0, str::len))?;
        }
        self.vector(&node.data_sets)?;
        for set in &node.data_sets {
            self.charge(set.name.len())?;
            self.vector(&set.members)?;
            for member in &set.members {
                self.variable(&member.variable)?;
            }
        }
        self.vector(&node.reports)?;
        for report in &node.reports {
            self.report(report)?;
        }
        self.vector(&node.goose)?;
        for control in &node.goose {
            self.charge(control.name.len())?;
            self.charge(control.go_id.len())?;
            self.vector(&control.addresses)?;
            for address in &control.addresses {
                self.charge(address.access_point.len())?;
                self.charge(address.subnetwork.len())?;
                self.charge(address.minimum_time_ms.as_deref().map_or(0, str::len))?;
                self.charge(address.maximum_time_ms.as_deref().map_or(0, str::len))?;
                self.address_parameters(&address.parameters)?;
            }
        }
        Ok(())
    }

    fn report(&mut self, report: &ReportControl) -> Result<(), ProtocolError> {
        self.charge(report.name.len())?;
        self.charge(report.report_id.as_deref().map_or(0, str::len))?;
        if let Some(set) = &report.data_set {
            self.charge(set.domain.len())?;
            self.charge(set.logical_node.len())?;
            self.charge(set.name.len())?;
        }
        match &report.evidence {
            ReportEvidence::Declared {
                template_name,
                client,
                ..
            } => {
                self.charge(template_name.len())?;
                if let Some(client) = client {
                    self.charge(client.ied_name.len())?;
                    self.charge(client.access_point.as_deref().map_or(0, str::len))?;
                    self.charge(client.logical_device_instance.len())?;
                    self.charge(client.logical_node.len())?;
                }
            }
            ReportEvidence::Observed(state) => {
                self.charge(state.entry_id.as_deref().map_or(0, <[u8]>::len))?;
                self.charge(state.owner.as_deref().map_or(0, <[u8]>::len))?;
            }
        }
        Ok(())
    }

    fn data_node(&mut self, node: &DataNode) -> Result<(), ProtocolError> {
        self.charge(node.name.len())?;
        match &node.kind {
            NodeKind::DataObject { cdc, .. } => self.charge(cdc.as_deref().map_or(0, str::len))?,
            NodeKind::Enumeration { type_id, values } => {
                self.charge(type_id.len())?;
                self.vector(values)?;
                for value in values {
                    self.charge(value.label.len())?;
                }
            }
            NodeKind::Structure | NodeKind::Value(_) => {}
        }
        self.dimensions(&node.array_dimensions)?;
        self.vector(&node.projections)?;
        for projection in &node.projections {
            self.dimensions(&projection.array_dimensions)?;
            self.slice::<usize>(projection.child_order.len())?;
        }
        self.vector(&node.observed_reads)?;
        for read in &node.observed_reads {
            if let AccessResult::Success(value) = &read.result {
                self.observed_value(value)?;
            }
        }
        self.declared_values(&node.default_values)?;
        self.slice::<usize>(node.child_indices.len())?;
        self.vector(&node.children)?;
        for child in &node.children {
            self.data_node(child)?;
        }
        Ok(())
    }

    fn dimensions(&mut self, dimensions: &[ArrayDimension]) -> Result<(), ProtocolError> {
        self.slice::<ArrayDimension>(dimensions.len())?;
        for dimension in dimensions {
            if let Some(reference) = &dimension.count_reference {
                self.charge(reference.name.len())?;
            }
        }
        Ok(())
    }

    fn declared_values(&mut self, values: &Vec<DeclaredValue>) -> Result<(), ProtocolError> {
        self.vector(values)?;
        for value in values {
            self.charge(value.lexical.len())?;
        }
        Ok(())
    }

    fn observed_value(&mut self, value: &Data<'_>) -> Result<(), ProtocolError> {
        match value {
            Data::Array(values) | Data::Structure(values) => {
                self.vector(values)?;
                for value in values {
                    self.observed_value(value)?;
                }
            }
            Data::VisibleString(text) | Data::MmsString(text) => self.texts([text])?,
            Data::OctetString(Cow::Owned(bytes)) => self.vector(bytes)?,
            Data::BitString(bits) | Data::BooleanArray(bits) => {
                self.charge(bits.owned_capacity())?
            }
            Data::ObjectIdentifier(identifier) => self.charge(identifier.owned_capacity())?,
            Data::OctetString(Cow::Borrowed(_))
            | Data::Boolean(_)
            | Data::Integer(_)
            | Data::Unsigned(_)
            | Data::Float(_)
            | Data::BinaryTime(_)
            | Data::UtcTime(_) => {}
        }
        Ok(())
    }

    fn variable(&mut self, variable: &VariableDefinition<'_>) -> Result<(), ProtocolError> {
        match &variable.name {
            ObjectName::Vmd(item) | ObjectName::Association(item) => self.texts([item])?,
            ObjectName::Domain { domain, item } => self.texts([domain, item])?,
        }
        if let Some(access) = &variable.alternate_access {
            self.access(access)?;
        }
        Ok(())
    }

    fn access(&mut self, access: &AlternateAccess<'_>) -> Result<(), ProtocolError> {
        self.vector(&access.entries)?;
        for entry in &access.entries {
            if let Some(name) = &entry.component_name {
                self.texts([name])?;
            }
            if let Selection::Component(name) = &entry.selection {
                self.texts([name])?;
            }
            if let Some(nested) = &entry.nested {
                self.access(nested)?;
            }
        }
        Ok(())
    }

    fn texts<'a>(
        &mut self,
        texts: impl IntoIterator<Item = &'a Cow<'a, str>>,
    ) -> Result<(), ProtocolError> {
        for text in texts {
            if let Cow::Owned(text) = text {
                self.charge(text.capacity())?;
            }
        }
        Ok(())
    }
}
