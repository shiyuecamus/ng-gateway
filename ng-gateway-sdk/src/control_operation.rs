//! One control-operation state owner shared by durable host logic and SDK responses.

use crate::control::ControlSendPhase;
use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};

// Literal tags are shared by serde, Display and SQLite partial-index predicates.
macro_rules! terminal_sql_literal {
    ($tag:literal, open) => {
        ""
    };
    ($tag:literal, terminal) => {
        concat!(",'", $tag, "'")
    };
}

macro_rules! terminal_state {
    (open) => {
        false
    };
    (terminal) => {
        true
    };
}

macro_rules! control_operation_states {
    ($($(#[$doc:meta])* $state:ident => $tag:literal, $kind:ident;)+) => {
        /// Host-owned state; connectivity and observed process values are separate evidence.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        pub enum ControlOperationState {
            $($(#[$doc])* #[serde(rename = $tag)] $state,)+
        }

        impl ControlOperationState {
            /// Fixed SQL literals for terminal states in gateway SQLite partial indexes.
            pub const TERMINAL_SQL_VALUES: &str =
                concat!($(terminal_sql_literal!($tag, $kind)),+).split_at(1).1;

            /// Terminal evidence releases object occupancy, while preserving the audit forever.
            pub const fn is_terminal(self) -> bool {
                match self {
                    $(Self::$state => terminal_state!($kind),)+
                }
            }
        }

        impl fmt::Display for ControlOperationState {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(match self {
                    $(Self::$state => $tag,)+
                })
            }
        }
    };
}

control_operation_states! {
    Registered => "registered", open;
    Dispatching => "dispatching", open;
    Selected => "selected", open;
    /// Operate has a durable result, but the remote operate-many selection remains held.
    ReleasePending => "releasePending", open;
    /// Verified after the send deadline; the retained selection cannot authorize Cancel.
    ReleasePendingLate => "releasePendingLate", open;
    AwaitingTermination => "awaitingTermination", open;
    ServiceAccepted => "serviceAccepted", terminal;
    /// Every item has a definite result: at least one accepted and one known nonaccepted.
    /// Proven NotAttempted items are recorded separately from remote rejection.
    /// This does not assert atomic application or a field observation.
    PartialServiceAccepted => "partialServiceAccepted", terminal;
    /// Positive completions and rejected/unsent items; every effect is known.
    PartialProtocolCompleted => "partialProtocolCompleted", terminal;
    ProtocolSucceeded => "protocolSucceeded", terminal;
    ProtocolRejected => "protocolRejected", terminal;
    FailedBeforeDispatch => "failedBeforeDispatch", terminal;
    Cancelled => "cancelled", terminal;
    Expired => "expired", terminal;
    Indeterminate => "indeterminate", open;
    ResolvedByOperator => "resolvedByOperator", terminal;
}

impl FromStr for ControlOperationState {
    type Err = serde::de::value::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::deserialize(serde::de::value::StrDeserializer::<Self::Err>::new(value))
    }
}

impl ControlOperationState {
    /// Baseline immediate controls can be stopped only before an Operate grant.
    /// A dispatched Select must be received and its live selection released separately.
    pub fn permits_operator_cancel(self, phase: Option<ControlSendPhase>, mask: u8) -> bool {
        if mask & (ControlSendPhase::Operate.bit() | ControlSendPhase::Cancel.bit()) != 0 {
            return false;
        }
        match self {
            Self::Registered => phase.is_none() && mask == 0,
            Self::Dispatching | Self::Selected => matches!(
                phase,
                Some(ControlSendPhase::Select | ControlSendPhase::SelectWithValue)
            ),
            _ => false,
        }
    }
    /// Validate a fresh phase grant without permitting retries of a previous grant.
    pub fn permits_dispatch(
        self,
        previous: Option<ControlSendPhase>,
        mask: u8,
        next: ControlSendPhase,
        requires_release: bool,
    ) -> bool {
        if mask & next.bit() != 0 {
            return false;
        }
        match self {
            Self::Registered => previous.is_none() && mask == 0 && next != ControlSendPhase::Cancel,
            Self::Selected => {
                matches!(
                    previous,
                    Some(ControlSendPhase::Select | ControlSendPhase::SelectWithValue)
                ) && matches!(next, ControlSendPhase::Operate | ControlSendPhase::Cancel)
            }
            Self::ReleasePending => {
                requires_release
                    && previous == Some(ControlSendPhase::Operate)
                    && mask & ControlSendPhase::Operate.bit() != 0
                    && next == ControlSendPhase::Cancel
            }
            _ => false,
        }
    }

    /// Validate evidence transitions; Dispatching is available only through a phase grant.
    pub fn permits_transition(
        self,
        phase: Option<ControlSendPhase>,
        mask: u8,
        next: Self,
        requires_termination: bool,
        requires_release: bool,
    ) -> bool {
        if self == Self::Indeterminate && next == Self::FailedBeforeDispatch {
            return !requires_release
                && mask
                    & (ControlSendPhase::Select.bit() | ControlSendPhase::SelectWithValue.bit())
                    == 0
                && matches!(
                    phase,
                    Some(
                        ControlSendPhase::Action
                            | ControlSendPhase::ParameterWrite
                            | ControlSendPhase::Operate
                    )
                );
        }
        if next == Self::PartialProtocolCompleted {
            return matches!(
                self,
                Self::Dispatching | Self::AwaitingTermination | Self::Indeterminate
            ) && requires_termination
                && !requires_release
                && matches!(
                    phase,
                    Some(ControlSendPhase::Action | ControlSendPhase::Operate)
                );
        }
        if next == Self::PartialServiceAccepted {
            return self == Self::Dispatching
                && !requires_termination
                && matches!(
                    phase,
                    Some(ControlSendPhase::Action | ControlSendPhase::ParameterWrite)
                );
        }
        if requires_termination && next == Self::ServiceAccepted {
            return false;
        }
        if requires_release
            && matches!(
                self,
                Self::Dispatching | Self::AwaitingTermination | Self::Indeterminate
            )
            && phase == Some(ControlSendPhase::Operate)
            && matches!(
                next,
                Self::ServiceAccepted | Self::ProtocolSucceeded | Self::ProtocolRejected
            )
        {
            return false;
        }
        match self {
            Self::Registered => matches!(
                next,
                Self::FailedBeforeDispatch | Self::Cancelled | Self::Expired | Self::Indeterminate
            ),
            Self::Dispatching => match phase {
                Some(ControlSendPhase::Select | ControlSendPhase::SelectWithValue) => matches!(
                    next,
                    Self::Selected
                        | Self::ProtocolRejected
                        | Self::FailedBeforeDispatch
                        | Self::Indeterminate
                ),
                Some(ControlSendPhase::Cancel) => {
                    next == Self::Indeterminate
                        || (next == Self::Cancelled
                            && (!requires_release || mask & ControlSendPhase::Operate.bit() == 0))
                        || (requires_release
                            && mask & ControlSendPhase::Operate.bit() != 0
                            && matches!(
                                next,
                                Self::ServiceAccepted
                                    | Self::ProtocolSucceeded
                                    | Self::ProtocolRejected
                            ))
                }
                Some(
                    ControlSendPhase::Operate
                    | ControlSendPhase::ParameterWrite
                    | ControlSendPhase::Action,
                ) => {
                    matches!(
                        next,
                        Self::ServiceAccepted
                            | Self::ProtocolSucceeded
                            | Self::ProtocolRejected
                            | Self::AwaitingTermination
                            | Self::ReleasePending
                            | Self::Indeterminate
                    ) && (next != Self::ReleasePending
                        || (requires_release
                            && mask
                                & (ControlSendPhase::Select.bit()
                                    | ControlSendPhase::SelectWithValue.bit())
                                != 0))
                        || (next == Self::FailedBeforeDispatch
                            && mask
                                & (ControlSendPhase::Select.bit()
                                    | ControlSendPhase::SelectWithValue.bit())
                                == 0)
                }
                None => false,
            },
            Self::Selected => next == Self::Indeterminate,
            Self::ReleasePending => next == Self::Indeterminate,
            Self::ReleasePendingLate => next == Self::ResolvedByOperator,
            Self::AwaitingTermination => {
                matches!(
                    next,
                    Self::ProtocolSucceeded | Self::ProtocolRejected | Self::Indeterminate
                ) || (requires_release && next == Self::ReleasePending)
            }
            Self::Indeterminate => {
                if phase.is_none() {
                    return next == Self::ResolvedByOperator;
                }
                matches!(
                    next,
                    Self::ProtocolSucceeded | Self::ProtocolRejected | Self::ResolvedByOperator
                ) || (requires_release
                    && phase == Some(ControlSendPhase::Operate)
                    && next == Self::ReleasePendingLate)
                    || (requires_release
                        && phase == Some(ControlSendPhase::Cancel)
                        && mask & ControlSendPhase::Operate.bit() != 0
                        && next == Self::ServiceAccepted)
                    || (phase == Some(ControlSendPhase::Cancel)
                        && next == Self::Cancelled
                        && (!requires_release || mask & ControlSendPhase::Operate.bit() == 0))
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Late evidence is not a graph edge and cannot reopen any sending phase.
    #[test]
    fn late_selection_facts_preserve_unknown_without_rearming_dispatch() {
        for phase in [ControlSendPhase::Select, ControlSendPhase::SelectWithValue] {
            assert!(!ControlOperationState::Indeterminate.permits_transition(
                Some(phase),
                phase.bit(),
                ControlOperationState::Indeterminate,
                true,
                false
            ));
            assert!(!ControlOperationState::Indeterminate.permits_transition(
                Some(phase),
                phase.bit(),
                ControlOperationState::Selected,
                true,
                false
            ));
            for next in [ControlSendPhase::Operate, ControlSendPhase::Cancel] {
                assert!(!ControlOperationState::Indeterminate.permits_dispatch(
                    Some(phase),
                    phase.bit(),
                    next,
                    false
                ));
            }
        }
        assert!(!ControlOperationState::Indeterminate.permits_transition(
            Some(ControlSendPhase::Operate),
            ControlSendPhase::Operate.bit(),
            ControlOperationState::Indeterminate,
            true,
            false
        ));
    }

    #[test]
    fn partial_service_acceptance_is_terminal_only_for_normal_batch_write_phases() {
        let next = ControlOperationState::PartialServiceAccepted;
        assert!(next.is_terminal());
        for phase in [ControlSendPhase::Action, ControlSendPhase::ParameterWrite] {
            assert!(ControlOperationState::Dispatching.permits_transition(
                Some(phase),
                phase.bit(),
                next,
                false,
                false
            ));
            assert!(!ControlOperationState::Dispatching.permits_transition(
                Some(phase),
                phase.bit(),
                next,
                true,
                false
            ));
        }
        assert!(!ControlOperationState::Dispatching.permits_transition(
            Some(ControlSendPhase::Operate),
            16,
            next,
            false,
            false
        ));
        assert!(!ControlOperationState::Indeterminate.permits_transition(
            Some(ControlSendPhase::Action),
            2,
            next,
            false,
            false
        ));
    }
    /// An Operate batch can close only with definite termination and no retained selection.
    #[test]
    fn partial_protocol_completion_admits_action_and_operate_but_not_selection_or_release() {
        for phase in [
            ControlSendPhase::Action,
            ControlSendPhase::Operate,
            ControlSendPhase::Select,
            ControlSendPhase::Cancel,
            ControlSendPhase::ParameterWrite,
        ] {
            for termination in [false, true] {
                for release in [false, true] {
                    assert_eq!(
                        ControlOperationState::Dispatching.permits_transition(
                            Some(phase),
                            phase.bit(),
                            ControlOperationState::PartialProtocolCompleted,
                            termination,
                            release
                        ),
                        termination
                            && !release
                            && matches!(
                                phase,
                                ControlSendPhase::Action | ControlSendPhase::Operate
                            )
                    );
                }
            }
        }
    }
}

/// Durable protocol evidence returned to a control client; never an observed field value.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlReceipt {
    pub operation_id: uuid::Uuid,
    pub state: ControlOperationState,
    pub phase: Option<ControlSendPhase>,
    pub reason: String,
    pub evidence: Option<serde_json::Value>,
}
