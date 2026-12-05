//! Read-only interrogation completion on one original association.
//!
//! IEC60870-5-104 clauses 7.5 and 7.8 distinguish request acceptance, information
//! delivery and interrogation termination. A completed exchange does not prove
//! gateway admission of every information object or an atomic process snapshot.

use crate::{
    asdu::{Cause, Identifier, IDENTIFIER_BYTES},
    command::{
        CounterQualifier, Error as CommandError, Freeze, Message, Request, Value, MAX_BYTES,
    },
};

/// General and counter interrogation have independent application lifecycles.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// C_IC_NA_1, station or group interrogation.
    General,
    /// C_CI_NA_1, read existing counter values without freeze or reset.
    Counter,
}

/// All groups of one service share an exclusion domain on the same station.
/// A later group request cannot inherit the end of an earlier station request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Target {
    /// One nonzero, non-broadcast application common address.
    pub common_address: u16,
    /// General information and integrated totals remain distinct services.
    pub kind: Kind,
}

/// A correlated command response, independent from intervening monitoring data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    /// The peer accepted the original request; information can still be in flight.
    Accepted,
    /// A definitive conclusion of this exact interrogation.
    Finished(Conclusion),
}

/// Acceptance cannot be represented as an interrogation conclusion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conclusion {
    /// The peer terminated the previously accepted interrogation.
    Completed,
    /// A negative confirmation or standard application error rejected the request.
    Rejected(Cause),
}

/// Read scheduling cannot acquire a counter freeze/reset operation implicitly.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Preserve exact native command qualification failures.
    #[error(transparent)]
    Command(#[from] CommandError),
    /// Selection, deactivation and other application services have different owners.
    #[error("IEC104 read interrogation requires a general/counter activation")]
    Request,
    /// Broadcast requests do not have one correlated responder.
    #[error("IEC104 read interrogation requires a nonzero unicast common address")]
    CommonAddress,
    /// Counter freeze and reset require a separately governed write service.
    #[error("IEC104 read interrogation does not admit counter freeze or reset")]
    CounterSideEffect,
}

/// Fixed native request facts and a single acceptance/termination lifecycle.
#[derive(Debug)]
pub struct Transaction {
    target: Target,
    qualifier: u8,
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
        if identifier.transmission.cause != Cause::Activation {
            return Err(Error::Request);
        }
        if matches!(identifier.common_address, 0 | u16::MAX) {
            return Err(Error::CommonAddress);
        }
        let (kind, qualifier) = match message.object().value {
            Value::Interrogation(qualifier) => (Kind::General, qualifier),
            Value::CounterInterrogation(qualifier) => {
                if CounterQualifier::try_from(qualifier)?.freeze() != Freeze::Read {
                    return Err(Error::CounterSideEffect);
                }
                (Kind::Counter, qualifier)
            }
            _ => return Err(Error::Request),
        };
        let mut wire = [0; MAX_BYTES];
        let used = message.write(&mut wire)?;
        Ok(Self {
            target: Target {
                common_address: identifier.common_address,
                kind,
            },
            qualifier,
            wire,
            used,
            accepted: false,
            complete: false,
        })
    }
}

impl Transaction {
    /// The native owner excludes all groups of this service until actual completion.
    pub fn target(&self) -> Target {
        self.target
    }

    /// Preserve the exact QOI or read-only QCC in diagnostics.
    pub fn qualifier(&self) -> u8 {
        self.qualifier
    }

    /// Match complete original Type/VSQ/Test/OA/CA/IOA/qualifier facts.
    /// Monitoring values cannot accept or terminate this exchange. The caller
    /// additionally verifies association identity and actual APCI causality.
    pub fn receive(&mut self, identifier: Identifier, payload: &[u8]) -> Option<Progress> {
        let mut actual = <[u8; IDENTIFIER_BYTES]>::from(identifier);
        actual[2] = (actual[2] & 0x80) | (self.wire[2] & 0x7f);
        if self.complete
            || actual != self.wire[..IDENTIFIER_BYTES]
            || payload != &self.wire[IDENTIFIER_BYTES..self.used]
        {
            return None;
        }
        let transmission = identifier.transmission;
        let conclusion = match transmission.cause {
            Cause::ActivationCon if transmission.negative => {
                Conclusion::Rejected(transmission.cause)
            }
            Cause::ActivationCon if !self.accepted => {
                self.accepted = true;
                return Some(Progress::Accepted);
            }
            Cause::ActivationTerm if self.accepted => {
                if transmission.negative {
                    Conclusion::Rejected(transmission.cause)
                } else {
                    Conclusion::Completed
                }
            }
            Cause::UnknownTypeId | Cause::UnknownCOT | Cause::UnknownCA | Cause::UnknownIOA => {
                Conclusion::Rejected(transmission.cause)
            }
            _ => return None,
        };
        self.complete = true;
        Some(Progress::Finished(conclusion))
    }
}
