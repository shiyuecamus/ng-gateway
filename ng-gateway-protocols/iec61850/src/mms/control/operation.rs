//! One association-scoped immediate control attempt and its wire evidence.
//!
//! Grants are events acknowledged by the durable host, not permissions that
//! this kernel can create. The network owner must retain this attempt, its
//! invoke-ID ticket and its association generation until cleanup is confirmed.

use super::{ControlReport, ControlTimestamp, LastApplicationError, Origin};
use crate::{
    error::ProtocolError,
    mms::{
        codec::{Response, WriteResult},
        control::layout::{Checks, ControlObject, Layout, Model, TimestampKind},
        data::{AccessResult, Data},
    },
};

/// A host-authorized physical send stage; each stage is granted at most once.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SendPhase {
    Select,
    SelectWithValue,
    Operate,
    Cancel,
}

/// Definitive protocol result, distinct from a later field observation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResultKind {
    ServiceAccepted,
    ProtocolSucceeded,
    ProtocolRejected,
    SelectionCancelled,
}

/// The exact lifecycle of one command on its owning MMS association.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stage {
    AwaitGrant(SendPhase),
    Granted(SendPhase),
    Sending(SendPhase),
    AwaitResponse(SendPhase),
    SelectedAwaitRecord,
    AcceptedAwaitRecord,
    AwaitTermination,
    Finished(ResultKind),
    LocalFailure,
    Indeterminate,
}

/// Host-visible evidence yielded by a validated response or report.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Effect {
    Selected,
    ServiceAccepted,
    AwaitingTermination,
    ProtocolRejected,
    SelectionCancelled,
    /// A correlated negative Cancel response does not release selection.
    CancelRejected,
    Diagnostic,
    BufferedTermination,
    Terminated {
        succeeded: bool,
    },
    LateTermination {
        succeeded: bool,
    },
    DuplicateTermination,
    UncorrelatedDiagnostic,
    Unchanged,
    LocalFailure,
    Indeterminate,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Termination {
    succeeded: bool,
    error: Option<(i32, i32)>,
}

/// A transient control owner. It never performs IO, advances time or retries.
pub struct Operation {
    object: ControlObject,
    model: Model,
    origin_category: u8,
    origin_identifier: Vec<u8>,
    control_number: Option<u8>,
    timestamp: ControlTimestamp,
    operate_time: Option<TimestampKind>,
    test: bool,
    checks: Checks,
    stage: Stage,
    selection_observed: bool,
    operate_started: bool,
    selection_diagnosis: Option<(i32, i32)>,
    operate_diagnosis: Option<(i32, i32)>,
    cancel_diagnosis: Option<(i32, i32)>,
    termination: Option<Termination>,
}

impl Operation {
    /// Bind the attempt to one previously verified online control layout.
    pub fn new(
        layout: &Layout,
        origin: &Origin<'_>,
        control_number: Option<u8>,
        timestamp: ControlTimestamp,
        test: bool,
        checks: Checks,
    ) -> Result<Self, ProtocolError> {
        if origin.category > 8
            || !layout
                .operate()
                .accepts_origin_identifier(origin.identifier.len())
        {
            return Err(ProtocolError::InvalidMms(
                "control origin is outside IEC bounds",
            ));
        }
        if layout.operate().has_control_number() != control_number.is_some() {
            return Err(ProtocolError::InvalidMms(
                "control number differs from online Oper type",
            ));
        }
        if !matches!(
            (layout.operate().timestamp(), timestamp),
            (TimestampKind::Utc, ControlTimestamp::Utc(_))
                | (TimestampKind::Binary, ControlTimestamp::Binary(_))
        ) {
            return Err(ProtocolError::InvalidMms(
                "control T differs from online Oper type",
            ));
        }
        let initial = match layout.model() {
            Model::DirectNormal | Model::DirectEnhanced => SendPhase::Operate,
            Model::SelectNormal => SendPhase::Select,
            Model::SelectEnhanced => SendPhase::SelectWithValue,
        };
        Ok(Self {
            object: layout.object().clone(),
            model: layout.model(),
            origin_category: origin.category,
            origin_identifier: origin.identifier.to_vec(),
            control_number,
            timestamp,
            operate_time: layout.operate().operate_time(),
            test,
            checks,
            stage: Stage::AwaitGrant(initial),
            selection_observed: false,
            operate_started: false,
            selection_diagnosis: None,
            operate_diagnosis: None,
            cancel_diagnosis: None,
            termination: None,
        })
    }

    /// Current protocol phase; an AwaitGrant phase still needs host persistence.
    pub const fn stage(&self) -> Stage {
        self.stage
    }

    /// Exact additional diagnosis seen before a correlated negative response.
    pub const fn operate_diagnosis(&self) -> Option<(i32, i32)> {
        self.operate_diagnosis
    }

    /// Exact additional diagnosis for SelectWithValue, independent of Operate and Cancel.
    pub const fn selection_diagnosis(&self) -> Option<(i32, i32)> {
        self.selection_diagnosis
    }

    /// Exact LastApplError diagnosis for a rejected Cancel on this selection.
    pub const fn cancel_diagnosis(&self) -> Option<(i32, i32)> {
        self.cancel_diagnosis
    }

    /// Find the owning attempt before validating every reported control field.
    /// A different ctlNum on the same object still reaches `observe` for exact
    /// uncorrelated-diagnostic handling.
    pub fn owns_report_identity(&self, report: &ControlReport<'_>) -> bool {
        match report {
            ControlReport::ApplicationError(error) => self.diagnostic_phase(error).is_some(),
            ControlReport::CommandTermination {
                object, operate, ..
            } => {
                object.domain == self.object.domain()
                    && object.item.strip_suffix("$Oper") == Some(self.object.item())
                    && operate.origin.category == self.origin_category
                    && operate.origin.identifier.as_ref() == self.origin_identifier
            }
        }
    }

    /// Correlate the exact object and origin without allocating a formatted service reference.
    /// ctlNum is deliberately assessed later so another number remains an uncorrelated diagnosis.
    fn diagnostic_phase(&self, error: &LastApplicationError<'_>) -> Option<SendPhase> {
        let (domain, item) = error.object_reference.split_once('/')?;
        let (object, service) = item.rsplit_once('$')?;
        if domain != self.object.domain()
            || object != self.object.item()
            || error.origin.category != self.origin_category
            || error.origin.identifier.as_ref() != self.origin_identifier
        {
            return None;
        }
        match service {
            "SBOw" => Some(SendPhase::SelectWithValue),
            "Oper" => Some(SendPhase::Operate),
            "Cancel" => Some(SendPhase::Cancel),
            _ => None,
        }
    }

    /// A successful host `before_send` is the only event that grants a send.
    pub fn granted(&mut self, phase: SendPhase) -> Result<(), ProtocolError> {
        if self.stage != Stage::AwaitGrant(phase) {
            return Err(ProtocolError::InvalidMms(
                "control send phase lacks its expected host grant",
            ));
        }
        self.stage = Stage::Granted(phase);
        Ok(())
    }

    /// The transport owner calls this only after at least one request byte may
    /// have reached the peer. Subsequent transport loss is always uncertain.
    pub fn send_started(&mut self, phase: SendPhase) -> Result<(), ProtocolError> {
        if self.stage != Stage::Granted(phase) {
            return Err(ProtocolError::InvalidMms(
                "control send started without a durable grant",
            ));
        }
        self.stage = Stage::Sending(phase);
        if phase == SendPhase::Operate {
            self.operate_started = true;
        }
        Ok(())
    }

    /// Complete byte submission is not a service acceptance or physical result.
    pub fn sent(&mut self, phase: SendPhase) -> Result<(), ProtocolError> {
        if self.stage != Stage::Sending(phase) {
            return Err(ProtocolError::InvalidMms(
                "control send completion has another phase",
            ));
        }
        self.stage = Stage::AwaitResponse(phase);
        Ok(())
    }

    /// Classify one invoke-ID-correlated MMS service response.
    pub fn response(&mut self, response: &Response<'_>) -> Result<Effect, ProtocolError> {
        let Stage::AwaitResponse(phase) = self.stage else {
            return Err(ProtocolError::InvalidMms(
                "control service response has no waiting phase",
            ));
        };
        let accepted = match (phase, response) {
            (SendPhase::Select, Response::Read { results, .. }) => match results.as_slice() {
                [AccessResult::Success(Data::VisibleString(reference))] => {
                    if reference.is_empty() {
                        false
                    } else if reference.as_ref()
                        == format!("{}/{}", self.object.domain(), self.object.item())
                    {
                        true
                    } else {
                        self.stage = Stage::Indeterminate;
                        return Err(ProtocolError::InvalidMms(
                            "SBO selected another control object",
                        ));
                    }
                }
                [AccessResult::Failure(_)] => false,
                _ => {
                    self.stage = Stage::Indeterminate;
                    return Err(ProtocolError::InvalidMms(
                        "SBO Select response has another value shape",
                    ));
                }
            },
            (
                SendPhase::SelectWithValue | SendPhase::Operate | SendPhase::Cancel,
                Response::Write { results },
            ) => match results.as_slice() {
                [WriteResult::Success] => true,
                [WriteResult::Failure(_)] => false,
                _ => {
                    self.stage = Stage::Indeterminate;
                    return Err(ProtocolError::InvalidMms(
                        "control Write response has another result count",
                    ));
                }
            },
            _ => {
                self.stage = Stage::Indeterminate;
                return Err(ProtocolError::InvalidMms(
                    "control response service differs from its send phase",
                ));
            }
        };
        if !accepted {
            if self.termination.is_some() {
                self.stage = Stage::Indeterminate;
                return Ok(Effect::Indeterminate);
            }
            if phase == SendPhase::Cancel {
                self.stage = Stage::Indeterminate;
                return Ok(Effect::CancelRejected);
            }
            self.stage = Stage::Finished(ResultKind::ProtocolRejected);
            return Ok(Effect::ProtocolRejected);
        }
        if (phase == SendPhase::SelectWithValue && self.selection_diagnosis.is_some())
            || (phase == SendPhase::Operate && self.operate_diagnosis.is_some())
            || (phase == SendPhase::Cancel && self.cancel_diagnosis.is_some())
        {
            self.stage = Stage::Indeterminate;
            return Ok(Effect::Indeterminate);
        }
        match phase {
            SendPhase::Select | SendPhase::SelectWithValue => {
                self.selection_observed = true;
                self.stage = Stage::SelectedAwaitRecord;
                Ok(Effect::Selected)
            }
            SendPhase::Operate
                if matches!(self.model, Model::DirectNormal | Model::SelectNormal) =>
            {
                self.stage = Stage::Finished(ResultKind::ServiceAccepted);
                Ok(Effect::ServiceAccepted)
            }
            SendPhase::Operate => {
                self.stage = Stage::AcceptedAwaitRecord;
                Ok(Effect::AwaitingTermination)
            }
            SendPhase::Cancel => {
                self.stage = Stage::Finished(ResultKind::SelectionCancelled);
                Ok(Effect::SelectionCancelled)
            }
        }
    }

    /// An invoke-ID-correlated confirmed error is a definite service rejection.
    pub fn service_rejected(&mut self) -> Result<Effect, ProtocolError> {
        let Stage::AwaitResponse(phase) = self.stage else {
            return Err(ProtocolError::InvalidMms(
                "control rejection has no waiting service",
            ));
        };
        if self.termination.is_some() || phase == SendPhase::Cancel {
            self.stage = Stage::Indeterminate;
            return Ok(if phase == SendPhase::Cancel {
                Effect::CancelRejected
            } else {
                Effect::Indeterminate
            });
        }
        self.stage = Stage::Finished(ResultKind::ProtocolRejected);
        Ok(Effect::ProtocolRejected)
    }

    /// Persist selection before any Operate or Cancel grant is requested.
    pub fn selected_recorded(&mut self) -> Result<(), ProtocolError> {
        if self.stage != Stage::SelectedAwaitRecord {
            return Err(ProtocolError::InvalidMms(
                "selection was not accepted by this attempt",
            ));
        }
        self.stage = Stage::AwaitGrant(SendPhase::Operate);
        Ok(())
    }

    /// Replace the next Operate with Cancel while selection is still owned.
    pub fn request_cancel(&mut self) -> Result<(), ProtocolError> {
        if self.stage != Stage::AwaitGrant(SendPhase::Operate) || !self.selection_observed {
            return Err(ProtocolError::InvalidMms(
                "Cancel requires a persisted live selection",
            ));
        }
        self.stage = Stage::AwaitGrant(SendPhase::Cancel);
        Ok(())
    }

    /// Continue a recorded Operate result with a separately authorized release.
    /// The adapter may call this only for an online verified operate-many selection.
    pub fn request_release_after_operate(&mut self) -> Result<(), ProtocolError> {
        if !self.selection_observed
            || !self.operate_started
            || !matches!(
                self.stage,
                Stage::Finished(
                    ResultKind::ServiceAccepted
                        | ResultKind::ProtocolSucceeded
                        | ResultKind::ProtocolRejected
                )
            )
        {
            return Err(ProtocolError::InvalidMms(
                "selection release requires a recorded Operate result",
            ));
        }
        self.stage = Stage::AwaitGrant(SendPhase::Cancel);
        Ok(())
    }

    /// Persist enhanced service acceptance before releasing a termination.
    pub fn accepted_recorded(&mut self) -> Result<Effect, ProtocolError> {
        if self.stage != Stage::AcceptedAwaitRecord {
            return Err(ProtocolError::InvalidMms(
                "enhanced Operate has no accepted service",
            ));
        }
        if let Some(termination) = self.termination {
            self.stage = Stage::Finished(if termination.succeeded {
                ResultKind::ProtocolSucceeded
            } else {
                ResultKind::ProtocolRejected
            });
            Ok(Effect::Terminated {
                succeeded: termination.succeeded,
            })
        } else {
            self.stage = Stage::AwaitTermination;
            Ok(Effect::AwaitingTermination)
        }
    }

    /// Correlate one unconfirmed control report to the exact command intent.
    /// The caller supplies the already verified requested ctlVal for comparison.
    pub fn observe(
        &mut self,
        report: &ControlReport<'_>,
        requested_value: &Data<'_>,
    ) -> Result<Effect, ProtocolError> {
        match report {
            ControlReport::ApplicationError(error) => {
                let phase = self
                    .diagnostic_phase(error)
                    .ok_or(ProtocolError::InvalidMms(
                        "LastApplError belongs to another control intent",
                    ))?;
                if self.control_number != Some(error.control_number) {
                    return Ok(Effect::UncorrelatedDiagnostic);
                }
                let diagnosis = (error.error, error.additional_cause);
                if phase == SendPhase::SelectWithValue {
                    if !matches!(
                        self.stage,
                        Stage::Sending(SendPhase::SelectWithValue)
                            | Stage::AwaitResponse(SendPhase::SelectWithValue)
                    ) {
                        return Err(ProtocolError::InvalidMms(
                            "SBOw LastApplError arrived outside SelectWithValue",
                        ));
                    }
                    if self
                        .selection_diagnosis
                        .is_some_and(|previous| previous != diagnosis)
                    {
                        self.stage = Stage::Indeterminate;
                        return Err(ProtocolError::InvalidMms(
                            "SBOw LastApplError diagnosis changed",
                        ));
                    }
                    self.selection_diagnosis = Some(diagnosis);
                    return Ok(Effect::Diagnostic);
                }
                if phase == SendPhase::Cancel {
                    if !matches!(
                        self.stage,
                        Stage::Sending(SendPhase::Cancel) | Stage::AwaitResponse(SendPhase::Cancel)
                    ) {
                        return Err(ProtocolError::InvalidMms(
                            "Cancel LastApplError arrived outside Cancel",
                        ));
                    }
                    if self
                        .cancel_diagnosis
                        .is_some_and(|previous| previous != diagnosis)
                    {
                        self.stage = Stage::Indeterminate;
                        return Err(ProtocolError::InvalidMms(
                            "Cancel LastApplError diagnosis changed",
                        ));
                    }
                    self.cancel_diagnosis = Some(diagnosis);
                    return Ok(Effect::Diagnostic);
                }
                if !matches!(
                    self.stage,
                    Stage::Sending(SendPhase::Operate)
                        | Stage::AwaitResponse(SendPhase::Operate)
                        | Stage::Finished(ResultKind::ProtocolRejected)
                        | Stage::Indeterminate
                ) || !self.operate_started
                {
                    return Err(ProtocolError::InvalidMms(
                        "LastApplError arrived outside Operate",
                    ));
                }
                if self
                    .operate_diagnosis
                    .is_some_and(|previous| previous != diagnosis)
                {
                    self.stage = Stage::Indeterminate;
                    return Err(ProtocolError::InvalidMms("LastApplError diagnosis changed"));
                }
                self.operate_diagnosis = Some(diagnosis);
                Ok(Effect::Diagnostic)
            }
            ControlReport::CommandTermination {
                object,
                operate,
                error,
            } => {
                if !matches!(self.model, Model::DirectEnhanced | Model::SelectEnhanced) {
                    return Err(ProtocolError::InvalidMms(
                        "normal-security control has no CommandTermination",
                    ));
                }
                if !self.operate_started {
                    return Err(ProtocolError::InvalidMms(
                        "CommandTermination arrived without an Operate send",
                    ));
                }
                if object.domain != self.object.domain()
                    || object.item != format!("{}$Oper", self.object.item())
                    || operate.origin.category != self.origin_category
                    || operate.origin.identifier.as_ref() != self.origin_identifier
                    || operate.control_number != self.control_number
                    || operate.timestamp != self.timestamp
                    || operate.test != self.test
                    || operate.control_value != *requested_value
                {
                    return Err(ProtocolError::InvalidMms(
                        "CommandTermination differs from issued Operate",
                    ));
                }
                let check = operate.check.as_bits()?;
                if check.len() != 2
                    || check.bit(0) != Some(self.checks.synchronism)
                    || check.bit(1) != Some(self.checks.interlocking)
                {
                    return Err(ProtocolError::InvalidMms(
                        "CommandTermination Check differs from Operate",
                    ));
                }
                let expected_operate_time = self.operate_time.map(|kind| match kind {
                    TimestampKind::Utc => ControlTimestamp::Utc([0; 8]),
                    TimestampKind::Binary => ControlTimestamp::Binary([0; 6]),
                });
                if operate.operate_time != expected_operate_time {
                    return Err(ProtocolError::InvalidMms(
                        "CommandTermination operTm differs from immediate control",
                    ));
                }
                let termination = Termination {
                    succeeded: error.is_none(),
                    error: error
                        .as_ref()
                        .map(|error| (error.error, error.additional_cause)),
                };
                if let Some(previous) = self.termination {
                    if previous == termination {
                        return Ok(Effect::DuplicateTermination);
                    }
                    self.stage = Stage::Indeterminate;
                    return Err(ProtocolError::InvalidMms(
                        "conflicting CommandTermination for one operation",
                    ));
                }
                if !matches!(
                    self.stage,
                    Stage::Sending(SendPhase::Operate)
                        | Stage::AwaitResponse(SendPhase::Operate)
                        | Stage::AcceptedAwaitRecord
                        | Stage::AwaitTermination
                        | Stage::Indeterminate
                ) {
                    return Err(ProtocolError::InvalidMms(
                        "CommandTermination arrived before Operate",
                    ));
                }
                self.termination = Some(termination);
                match self.stage {
                    Stage::AwaitTermination => {
                        self.stage = Stage::Finished(if termination.succeeded {
                            ResultKind::ProtocolSucceeded
                        } else {
                            ResultKind::ProtocolRejected
                        });
                        Ok(Effect::Terminated {
                            succeeded: termination.succeeded,
                        })
                    }
                    Stage::Indeterminate => Ok(Effect::LateTermination {
                        succeeded: termination.succeeded,
                    }),
                    _ => Ok(Effect::BufferedTermination),
                }
            }
        }
    }

    /// A lost association or expired deadline cannot authorize a second send.
    pub fn lost(&mut self, request_bytes_may_have_left: bool) -> Effect {
        if matches!(self.stage, Stage::Finished(_)) {
            return Effect::Unchanged;
        }
        let uncertain = request_bytes_may_have_left
            || self.selection_observed
            || matches!(
                self.stage,
                Stage::Sending(_)
                    | Stage::AwaitResponse(_)
                    | Stage::AcceptedAwaitRecord
                    | Stage::AwaitTermination
                    | Stage::Indeterminate
            );
        if uncertain {
            self.stage = Stage::Indeterminate;
            Effect::Indeterminate
        } else {
            self.stage = Stage::LocalFailure;
            Effect::LocalFailure
        }
    }
}
