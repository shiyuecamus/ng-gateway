//! Exact process-command confirmation on one already established association.
//!
//! IEC60870-5-104 clause7.7 distinguishes A_EXCO.con from A_COTERM.ind.
//! Neither APCI acknowledgement nor an observed process value is a termination.

use crate::{
    asdu::{Address, Cause, Identifier, IDENTIFIER_BYTES},
    command::{Message, Request, Value, MAX_BYTES},
};

/// Confirmation admission cannot turn another service into a process command.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Native request qualification preserves its exact failure.
    #[error(transparent)]
    Command(#[from] crate::command::Error),
    /// Only explicit process Select, Execute and selection Cancel requests are correlated.
    #[error("IEC104 correlated control requires a process activation or selection deactivation")]
    Operation,
    /// Broadcast and irrelevant addresses cannot have one correlated responder.
    #[error("IEC104 correlated execute requires a nonzero unicast common address")]
    CommonAddress,
}

/// Each phase has its own application confirmation and requires its own host grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    /// ACT_CON acknowledges selection without executing the process command.
    Select,
    /// ACT_CON acknowledges acceptance; ACT_TERM separately completes execution.
    Execute,
    /// DEACT_CON acknowledges release of the original selected command.
    Cancel,
}

impl From<Operation> for &'static str {
    /// Stable native phase names are independent of host dispatch-phase serialization.
    fn from(operation: Operation) -> Self {
        match operation {
            Operation::Select => "select",
            Operation::Execute => "execute",
            Operation::Cancel => "cancel",
        }
    }
}

impl TryFrom<Request> for Operation {
    type Error = Error;

    fn try_from(request: Request) -> Result<Self, Self::Error> {
        let message = Message::from(request);
        let selected = match message.object().value {
            Value::Single(value) => value.select(),
            Value::Double(value) => value.select(),
            Value::Regulating(value) => value.select(),
            Value::Normalized { qualifier, .. }
            | Value::Scaled { qualifier, .. }
            | Value::ShortFloat { qualifier, .. } => qualifier.select(),
            Value::Bitstring(_) if message.identifier().transmission.cause == Cause::Activation => {
                return Ok(Self::Execute);
            }
            _ => return Err(Error::Operation),
        };
        match (message.identifier().transmission.cause, selected) {
            (Cause::Activation, false) => Ok(Self::Execute),
            (Cause::Activation, true) => Ok(Self::Select),
            (Cause::Deactivation, true) => Ok(Self::Cancel),
            _ => Err(Error::Operation),
        }
    }
}

impl TryFrom<(Request, Operation)> for Request {
    type Error = Error;

    /// Derive another phase from the exact admitted value, qualifier and source time.
    /// The association owner separately proves selection ownership and grants each send.
    fn try_from((request, operation): (Request, Operation)) -> Result<Self, Self::Error> {
        Operation::try_from(request)?;
        let message = Message::from(request);
        let mut identifier = message.identifier();
        let mut object = message.object();
        let selected = operation != Operation::Execute;
        let bit = if selected { 0x80 } else { 0 };
        object.value = match object.value {
            Value::Single(value) => {
                Value::Single(crate::command::Single::from((u8::from(value) & 0x7f) | bit))
            }
            Value::Double(value) => {
                Value::Double(crate::command::Double::from((u8::from(value) & 0x7f) | bit))
            }
            Value::Regulating(value) => Value::Regulating(crate::command::Regulating::from(
                (u8::from(value) & 0x7f) | bit,
            )),
            Value::Normalized { value, qualifier } => Value::Normalized {
                value,
                qualifier: crate::command::SetpointQualifier::from(
                    (u8::from(qualifier) & 0x7f) | bit,
                ),
            },
            Value::Scaled { value, qualifier } => Value::Scaled {
                value,
                qualifier: crate::command::SetpointQualifier::from(
                    (u8::from(qualifier) & 0x7f) | bit,
                ),
            },
            Value::ShortFloat { bits, qualifier } => Value::ShortFloat {
                bits,
                qualifier: crate::command::SetpointQualifier::from(
                    (u8::from(qualifier) & 0x7f) | bit,
                ),
            },
            value @ Value::Bitstring(_) if !selected => value,
            _ => return Err(Error::Operation),
        };
        identifier.transmission.cause = if operation == Operation::Cancel {
            Cause::Deactivation
        } else {
            Cause::Activation
        };
        Ok(Self::try_from(Message::try_from((identifier, object))?)?)
    }
}

/// Physical exclusion does not depend on the command's type or value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Target {
    /// A unicast application common address.
    pub common_address: u16,
    /// The complete three-octet process address.
    pub address: Address,
}

/// A matched application response; selection and release never prove execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Confirmation {
    /// ACT_CON/P-N=0 confirmed the exact selection, without authorizing Execute.
    Selected,
    /// DEACT_CON/P-N=0 confirmed cancellation of the exact selection.
    Cancelled,
    /// ACT_CON/P-N=0 accepted this exact execute command.
    Accepted,
    /// A correlated negative ACT_CON/ACT_TERM or standardized error rejected it.
    Rejected(Cause),
    /// ACT_TERM/P-N=0 followed a positive ACT_CON for the same command.
    Terminated,
}

/// One admitted process-command phase, with fixed-size retained native facts.
#[derive(Debug)]
pub struct Transaction {
    operation: Operation,
    target: Target,
    wire: [u8; MAX_BYTES],
    used: usize,
    accepted: bool,
    complete: bool,
}

impl TryFrom<Request> for Transaction {
    type Error = Error;

    fn try_from(request: Request) -> Result<Self, Self::Error> {
        let message = Message::from(request);
        let identifier = message.identifier();
        let object = message.object();
        let operation = Operation::try_from(request)?;
        if matches!(identifier.common_address, 0 | u16::MAX) {
            return Err(Error::CommonAddress);
        }
        let mut wire = [0; MAX_BYTES];
        let used = message.write(&mut wire)?;
        Ok(Self {
            operation,
            target: Target {
                common_address: identifier.common_address,
                address: object.address,
            },
            wire,
            used,
            accepted: false,
            complete: false,
        })
    }
}

impl Transaction {
    /// The association owner excludes every other command to this physical object.
    pub fn target(&self) -> Target {
        self.target
    }

    /// Match complete original Type/VSQ/Test/OA/CA/IOA/value/qualifier/time facts.
    /// Unrelated, duplicated and out-of-order responses cannot change this state.
    /// The caller additionally verifies association and APCI causality.
    pub fn receive(&mut self, identifier: Identifier, payload: &[u8]) -> Option<Confirmation> {
        let mut actual = <[u8; IDENTIFIER_BYTES]>::from(identifier);
        // COT and P/N are response facts; Test remains part of the request identity.
        actual[2] = (actual[2] & 0x80) | (self.wire[2] & 0x7f);
        if self.complete
            || actual != self.wire[..IDENTIFIER_BYTES]
            || payload != &self.wire[IDENTIFIER_BYTES..self.used]
        {
            return None;
        }
        let transmission = identifier.transmission;
        let result = match transmission.cause {
            Cause::ActivationCon if self.operation == Operation::Select => {
                if transmission.negative {
                    Confirmation::Rejected(transmission.cause)
                } else {
                    Confirmation::Selected
                }
            }
            Cause::DeactivationCon if self.operation == Operation::Cancel => {
                if transmission.negative {
                    Confirmation::Rejected(transmission.cause)
                } else {
                    Confirmation::Cancelled
                }
            }
            Cause::ActivationCon
                if self.operation == Operation::Execute && transmission.negative =>
            {
                Confirmation::Rejected(transmission.cause)
            }
            Cause::ActivationCon if self.operation == Operation::Execute && !self.accepted => {
                self.accepted = true;
                return Some(Confirmation::Accepted);
            }
            Cause::ActivationTerm if self.operation == Operation::Execute && self.accepted => {
                if transmission.negative {
                    Confirmation::Rejected(transmission.cause)
                } else {
                    Confirmation::Terminated
                }
            }
            Cause::UnknownTypeId | Cause::UnknownCOT | Cause::UnknownCA | Cause::UnknownIOA => {
                Confirmation::Rejected(transmission.cause)
            }
            _ => return None,
        };
        self.complete = true;
        Some(result)
    }
}
