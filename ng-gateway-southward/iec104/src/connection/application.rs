//! One native writer/correlation boundary for physical commands and read services.

use super::{
    confirmation,
    interrogation::{self, Boundary},
    TransportWritten,
};
use crate::connection::{
    confirmation::Pending as ConfirmationPending, interrogation::Pending as InterrogationPending,
};
use ng_proto_iec104::{
    asdu::{Asdu, TypeId},
    confirmation::Target as ControlTarget,
    frame::Sequence,
    interrogation::Target as InterrogationTarget,
};
use std::collections::HashMap;

/// Distinct exclusion domains never alias a process object with a read service.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Target {
    Control(ControlTarget),
    Interrogation(InterrogationTarget),
}

/// The box moves from the outbound queue into this association without reallocating.
#[derive(Debug)]
pub(super) enum Pending {
    Control(ConfirmationPending),
    Interrogation(InterrogationPending),
}

impl Pending {
    /// Both writer admission and response routing use this exact native key.
    pub(super) fn target(&self) -> Target {
        match self {
            Self::Control(pending) => Target::Control(pending.target()),
            Self::Interrogation(pending) => Target::Interrogation(pending.target()),
        }
    }

    /// A complete local write establishes cumulative APCI causality, not application success.
    pub(super) fn written(&mut self, receipt: TransportWritten, ordinal: u64) {
        match self {
            Self::Control(pending) => pending.written(receipt, ordinal),
            Self::Interrogation(pending) => pending.written(receipt, ordinal),
        }
    }
}

/// Native state and its reservations cannot survive replacement of this transport.
pub(super) type Owners = HashMap<Target, Box<Pending>>;

/// Application confirmations precede lossy monitoring admission; information stays
/// on the ordinary source path and cannot impersonate transaction completion.
pub(super) fn receive(
    owners: &mut Owners,
    asdu: &Asdu,
    send: Sequence,
    receive: Sequence,
    acknowledged_count: u64,
    boundary: Boundary,
) -> bool {
    if matches!(
        asdu.identifier.type_id,
        TypeId::C_IC_NA_1 | TypeId::C_CI_NA_1
    ) {
        interrogation::receive(owners, asdu, send, receive, acknowledged_count, boundary)
    } else {
        confirmation::receive(owners, asdu, send, receive, acknowledged_count)
    }
}
