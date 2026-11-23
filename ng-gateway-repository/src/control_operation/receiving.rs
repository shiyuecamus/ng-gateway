//! Contextual diagnostic copies keep the exact original data receipt.

use super::ControlError;
use ng_gateway_error::NGError;
use ng_gateway_runtime::admission::DataLease;
use ng_gateway_sdk::error::DriverError;

impl ControlError {
    /// Preserve the existing gateway error categories while admitting the new text copy.
    pub fn into_received_error(self, receiving: &DataLease) -> NGError {
        if matches!(self, Self::ReceivingCapacity) {
            return NGError::DataAdmission;
        }
        if let Self::Authorization(error) = self {
            return NGError::Authentication(error);
        }
        let make: fn(String) -> NGError = match &self {
            Self::IdempotencyConflict
            | Self::CompletionEvidenceConflict(_)
            | Self::OperationIdConflict(_)
            | Self::TargetBusy { .. }
            | Self::StateConflict { .. }
            | Self::EngineeringConflict { .. }
            | Self::AuthorityFrozen { .. }
            | Self::MixedProtocolScopeRequired(_)
            | Self::CancellationUnavailable(_) => NGError::ConfigurationConflict,
            Self::CapacityExhausted | Self::AuditReservationExhausted => NGError::ResourceExhausted,
            Self::Database(_) => NGError::Error,
            _ => NGError::ConfigurationError,
        };
        match receiving.format(format_args!("{self}")) {
            Ok(message) => make(message),
            Err(_) => NGError::DataAdmission,
        }
    }

    /// Keep configuration's original native DB error and narrower conflict classification.
    pub fn into_received_configuration_error(self, receiving: &DataLease) -> NGError {
        if matches!(self, Self::ReceivingCapacity) {
            return NGError::DataAdmission;
        }
        if let Self::Database(error) = self {
            return error.into();
        }
        let make: fn(String) -> NGError = match &self {
            Self::AuthorityFrozen { .. } | Self::EngineeringConflict { .. } => {
                NGError::ConfigurationConflict
            }
            Self::CapacityExhausted | Self::AuditReservationExhausted => NGError::ResourceExhausted,
            _ => NGError::ConfigurationError,
        };
        match receiving.format(format_args!("{self}")) {
            Ok(message) => make(message),
            Err(_) => NGError::DataAdmission,
        }
    }

    /// Keep the durable progress prefix and execution category without an uncharged format! copy.
    pub fn into_received_driver_error(self, receiving: &DataLease) -> DriverError {
        if matches!(self, Self::ReceivingCapacity) {
            return DriverError::DataAdmission;
        }
        match receiving
            .budget()
            .format(format_args!("Durable control progress failed: {self}"))
        {
            Ok(message) => DriverError::ReceivedExecutionError(message),
            Err(_) => DriverError::DataAdmission,
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/control_operation/receiving.rs"]
mod tests;
