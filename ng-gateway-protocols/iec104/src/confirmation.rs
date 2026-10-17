//! Exact execute-command confirmation on one already established association.
//!
//! IEC60870-5-104 clause7.7 distinguishes A_EXCO.con from A_COTERM.ind.
//! Neither APCI acknowledgement nor an observed process value is a termination.

use crate::{
    asdu::{Address, Cause, Identifier, IDENTIFIER_BYTES},
    command::{Message, Request, Value, MAX_BYTES},
};

/// Confirmation admission cannot turn another service into an execute command.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Native request qualification preserves its exact failure.
    #[error(transparent)]
    Command(#[from] crate::command::Error),
    /// Selection, deactivation and system services have different completion contracts.
    #[error("IEC104 correlated execute requires a process activation with SE=0")]
    Execute,
    /// Broadcast and irrelevant addresses cannot have one correlated responder.
    #[error("IEC104 correlated execute requires a nonzero unicast common address")]
    CommonAddress,
}

/// Physical exclusion does not depend on the command's type or value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Target {
    /// A unicast application common address.
    pub common_address: u16,
    /// The complete three-octet process address.
    pub address: Address,
}

/// A matched application response; only Terminated proves positive completion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Confirmation {
    /// ACT_CON/P-N=0 accepted this exact execute command.
    Accepted,
    /// A correlated negative ACT_CON/ACT_TERM or standardized error rejected it.
    Rejected(Cause),
    /// ACT_TERM/P-N=0 followed a positive ACT_CON for the same command.
    Terminated,
}

/// One admitted immediate execute command, with fixed-size retained native facts.
#[derive(Debug)]
pub struct Transaction {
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
        let execute = match object.value {
            Value::Single(value) => !value.select(),
            Value::Double(value) => !value.select(),
            Value::Regulating(value) => !value.select(),
            Value::Normalized { qualifier, .. }
            | Value::Scaled { qualifier, .. }
            | Value::ShortFloat { qualifier, .. } => !qualifier.select(),
            Value::Bitstring(_) => true,
            _ => false,
        };
        if !execute || identifier.transmission.cause != Cause::Activation {
            return Err(Error::Execute);
        }
        if matches!(identifier.common_address, 0 | u16::MAX) {
            return Err(Error::CommonAddress);
        }
        let mut wire = [0; MAX_BYTES];
        let used = message.write(&mut wire)?;
        Ok(Self {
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
            Cause::ActivationCon if transmission.negative => {
                Confirmation::Rejected(transmission.cause)
            }
            Cause::ActivationCon if !self.accepted => {
                self.accepted = true;
                return Some(Confirmation::Accepted);
            }
            Cause::ActivationTerm if self.accepted => {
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
