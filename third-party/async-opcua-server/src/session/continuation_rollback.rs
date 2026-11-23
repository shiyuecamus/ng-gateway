//! Roll back only newly prepared service tokens; retire custom provider state outside Session locks.

use super::{continuation_points::ContinuationPoint, instance::Session};
use crate::node_manager::{BrowseContinuationPoint, QueryContinuationPoint};
use ng_gateway_runtime::admission::ByteBudget;
use opcua_types::{
    admission::{buffer::StagedVec, DecodeScope},
    ByteString, EncodingResult, Error, StatusCode,
};
use parking_lot::RwLock;
use std::sync::Arc;

#[derive(Clone, Copy)]
pub(crate) enum ContinuationKind {
    Browse,
    History,
    Query,
}

enum RetiredContinuation {
    Browse(BrowseContinuationPoint),
    History(ContinuationPoint),
    Query(QueryContinuationPoint),
}

impl RetiredContinuation {
    fn retire(self) {
        match self {
            Self::Browse(value) => drop(value),
            Self::History(value) => drop(value),
            Self::Query(value) => drop(value),
        }
    }
}

/// One token per original input plus one invariant-failure slot is admitted before provider work.
pub(crate) struct ContinuationRollback {
    inserted: StagedVec<(ContinuationKind, [u8; 6])>,
    retired: StagedVec<Option<RetiredContinuation>>,
    failed_entry: Option<(ContinuationKind, [u8; 6])>,
    armed: bool,
    session: Arc<RwLock<Session>>,
}

impl ContinuationRollback {
    pub(crate) fn new(
        session: &Arc<RwLock<Session>>,
        budget: &ByteBudget,
        count: usize,
    ) -> EncodingResult<Self> {
        let scope = DecodeScope::new(budget);
        let mut inserted = StagedVec::new(&scope, count)?;
        inserted.reserve(count)?;
        let retire_limit = count
            .checked_add(1)
            .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
        let mut retired = StagedVec::new(&scope, retire_limit)?;
        retired.fill_with(retire_limit, || Ok(None))?;
        Ok(Self {
            inserted,
            retired,
            failed_entry: None,
            armed: true,
            session: Arc::clone(session),
        })
    }

    /// Call only after the corresponding new token was accepted by its registry.
    pub(crate) fn remember(
        &mut self,
        kind: ContinuationKind,
        key: &ByteString,
    ) -> EncodingResult<()> {
        let value: [u8; 6] = key.as_ref().try_into().map_err(|_| {
            Error::new(
                StatusCode::BadInternalError,
                "Native continuation token has an unexpected shape",
            )
        })?;
        if let Err(error) = self.inserted.push_with(|| Ok((kind, value))) {
            self.failed_entry = Some((kind, value));
            return Err(error);
        }
        Ok(())
    }

    /// Encoding has produced the complete response body that can carry these actual tokens.
    pub(crate) fn commit(&mut self) {
        self.armed = false;
    }
}

impl Drop for ContinuationRollback {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut session = self.session.write();
        for (index, (kind, key)) in self
            .inserted
            .as_slice()
            .iter()
            .chain(self.failed_entry.iter())
            .enumerate()
        {
            let value = match kind {
                ContinuationKind::Browse => session
                    .browse_continuation_points
                    .remove(key)
                    .map(RetiredContinuation::Browse),
                ContinuationKind::History => session
                    .history_continuation_points
                    .remove(key)
                    .map(RetiredContinuation::History),
                ContinuationKind::Query => session
                    .query_continuation_points
                    .remove(key)
                    .map(RetiredContinuation::Query),
            };
            if let Some(slot) = self.retired.as_mut().get_mut(index) {
                *slot = value;
            } else {
                // The constructor admitted one slot per possible insertion and one failed entry.
                // Even an invariant failure cannot run a custom destructor while locked.
                drop(session);
                tracing::error!("Continuation rollback exceeded its preadmitted retirement slots");
                drop(value);
                return;
            }
        }
        drop(session);
        for value in self.retired.as_mut().iter_mut().filter_map(Option::take) {
            value.retire();
        }
    }
}
