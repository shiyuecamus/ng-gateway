//! Original-domain acknowledgements survive cancelled Publish observers and stale replies.

use super::{state::SubscriptionState, NotificationDispatch};
use ng_gateway_runtime::admission::ByteBudget;
use opcua_core::sync::Mutex;
use opcua_nodes::allocation::table::AdmittedTable;
use opcua_types::{
    admission::{DecodeScope, Decoded},
    EncodingResult, Error, PublishResponse, StatusCode, SubscriptionAcknowledgement,
};
use std::{collections::hash_map::RandomState, hash::BuildHasher};

/// Copy identifiers and an incarnation distinguish a reused wire key from an old request.
#[derive(Clone, Copy)]
struct Record {
    subscription_id: u32,
    sequence_number: u32,
    serial: u64,
    generation: u64,
    in_flight: bool,
}

impl Record {
    fn corresponds(&self, other: &Self) -> bool {
        self.subscription_id == other.subscription_id
            && self.sequence_number == other.sequence_number
            && self.serial == other.serial
            && self.generation == other.generation
    }
}

/// One original Publish request owns the selected acknowledgements until its
/// response or cancellation. No lock is held across encoding or transport I/O.
#[must_use]
pub(super) struct PublishLease<'a> {
    owner: &'a Mutex<SubscriptionState>,
    pub(super) snapshot: AcknowledgementSnapshot,
    pending: bool,
}

impl<'a> PublishLease<'a> {
    pub(super) fn reserve(owner: &'a Mutex<SubscriptionState>) -> EncodingResult<Self> {
        let mut state = owner.lock();
        state.ensure_available()?;
        let snapshot = state.acknowledgements.claim()?;
        Ok(Self {
            owner,
            snapshot,
            pending: true,
        })
    }

    /// Validate the response and prepare the next delivery under one cache lock.
    /// Application callbacks run only after this function releases the state.
    pub(super) fn complete(
        mut self,
        response: &PublishResponse,
    ) -> EncodingResult<Option<NotificationDispatch>> {
        let mut state = self.owner.lock();
        let checked = state.ensure_available().and_then(|()| {
            state
                .acknowledgements
                .commit(&self.snapshot, response.results.as_deref().unwrap_or(&[]))
        });
        self.pending = false;
        if let Err(error) = checked {
            state.acknowledgements.release(&self.snapshot);
            return Err(error);
        }
        state.prepare_notification(
            response.subscription_id,
            &response.notification_message,
            response
                .available_sequence_numbers
                .as_deref()
                .unwrap_or(&[]),
        )
    }
}

impl Drop for PublishLease<'_> {
    fn drop(&mut self) {
        if self.pending && !self.snapshot.records.is_empty() {
            self.owner.lock().acknowledgements.release(&self.snapshot);
        }
    }
}

/// One immutable, admitted request snapshot; dropping it does not remove pending work.
pub(crate) struct AcknowledgementSnapshot {
    generation: u64,
    records: Decoded<Vec<Record>>,
}

impl AcknowledgementSnapshot {
    /// Construct the actual wire vector under original admission before copying identifiers.
    pub(crate) fn request_values(
        &self,
    ) -> EncodingResult<Decoded<Vec<SubscriptionAcknowledgement>>> {
        let scope = DecodeScope::new(self.records.allocation_budget());
        let mut values = scope.vector::<SubscriptionAcknowledgement>(self.records.len())?;
        for record in self.records.iter() {
            values.push(SubscriptionAcknowledgement {
                subscription_id: record.subscription_id,
                sequence_number: record.sequence_number,
            });
        }
        Ok(scope.finish(values))
    }
}

/// The table and every snapshot retain the actual originating allocation domain.
pub(crate) struct Acknowledgements {
    values: AdmittedTable<Record>,
    hashes: RandomState,
    limit: usize,
    generation: Option<u64>,
    next_serial: Option<u64>,
}

impl Acknowledgements {
    /// Bind empty inline state; zero array limit derives a finite bound from the actual byte pool.
    pub(crate) fn new(budget: &ByteBudget, array_limit: usize) -> Self {
        Self {
            values: AdmittedTable::new(budget),
            hashes: RandomState::new(),
            limit: if array_limit == 0 {
                budget.limit() / std::mem::size_of::<Record>()
            } else {
                array_limit
            },
            generation: Some(0),
            next_serial: Some(0),
        }
    }

    /// Deduplicate before allocation; resource refusal never forgets an existing acknowledgement.
    pub(crate) fn insert(
        &mut self,
        subscription_id: u32,
        sequence_number: u32,
    ) -> EncodingResult<bool> {
        if subscription_id == 0 || sequence_number == 0 {
            return Err(Error::new(
                StatusCode::BadSequenceNumberInvalid,
                "Invalid acknowledgement identity",
            ));
        }
        let hash = self.hashes.hash_one((subscription_id, sequence_number));
        let generation = self.generation.ok_or_else(|| {
            Error::new(
                StatusCode::BadInvalidState,
                "Acknowledgement generation exhausted",
            )
        })?;
        if let Some(record) = self.values.find(hash, |value| {
            value.subscription_id == subscription_id && value.sequence_number == sequence_number
        }) {
            if record.generation != generation {
                return Err(Error::new(
                    StatusCode::BadInvalidState,
                    "Retired delivery has not been transferred into this session",
                ));
            }
            return Ok(false);
        }
        if self.generation.is_none() || self.values.len() >= self.limit {
            return Err(Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "Pending acknowledgements exceed the original count bound",
            ));
        }
        let serial = self.next_serial.ok_or_else(|| {
            Error::new(
                StatusCode::BadInvalidState,
                "Acknowledgement identities exhausted",
            )
        })?;
        let hashes = &self.hashes;
        self.values.insert_with(
            hash,
            |value| hashes.hash_one((value.subscription_id, value.sequence_number)),
            || {
                Ok(Record {
                    subscription_id,
                    sequence_number,
                    serial,
                    generation,
                    in_flight: false,
                })
            },
        )?;
        self.next_serial = serial.checked_add(1);
        Ok(true)
    }

    /// Capture before native queueing without destructively removing pending work.
    pub(crate) fn snapshot(&self) -> EncodingResult<AcknowledgementSnapshot> {
        let generation = self.generation.ok_or_else(|| {
            Error::new(
                StatusCode::BadInvalidState,
                "Acknowledgement generation exhausted",
            )
        })?;
        let scope = DecodeScope::new(self.values.allocation_budget());
        let count = self
            .values
            .iter()
            .filter(|record| record.generation == generation && !record.in_flight)
            .count();
        let mut records = scope.vector::<Record>(count)?;
        records.extend(
            self.values
                .iter()
                .filter(|record| record.generation == generation && !record.in_flight)
                .copied(),
        );
        Ok(AcknowledgementSnapshot {
            generation,
            records: scope.finish(records),
        })
    }

    /// Admit all storage before assigning exclusive request ownership. A
    /// cancellation leaves the same serial in its original allocation domain.
    fn claim(&mut self) -> EncodingResult<AcknowledgementSnapshot> {
        let snapshot = self.snapshot()?;
        for key in snapshot.records.iter() {
            let hash = self
                .hashes
                .hash_one((key.subscription_id, key.sequence_number));
            let Some(entry) = self.values.find_mut(hash, |value| value.corresponds(key)) else {
                self.release(&snapshot);
                return Err(Error::new(
                    StatusCode::BadInvalidState,
                    "Missing acknowledgement during claim",
                ));
            };
            entry.in_flight = true;
        }
        Ok(snapshot)
    }

    fn release(&mut self, snapshot: &AcknowledgementSnapshot) {
        for key in snapshot.records.iter() {
            let hash = self
                .hashes
                .hash_one((key.subscription_id, key.sequence_number));
            if let Some(entry) = self.values.find_mut(hash, |value| value.corresponds(key)) {
                entry.in_flight = false;
            }
        }
    }

    /// Validate the complete shape before committing only definite acknowledgement outcomes.
    pub(crate) fn commit(
        &mut self,
        snapshot: &AcknowledgementSnapshot,
        results: &[StatusCode],
    ) -> EncodingResult<()> {
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            snapshot.records.allocation_budget(),
            self.values.allocation_budget(),
        ) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Acknowledgement snapshot belongs to another allocation domain",
            ));
        }
        if self.generation != Some(snapshot.generation) {
            return Err(Error::new(
                StatusCode::BadSessionIdInvalid,
                "Stale acknowledgement response",
            ));
        }
        if results.len() != snapshot.records.len() {
            return Err(Error::new(
                StatusCode::BadUnexpectedError,
                "Publish acknowledgement result count differs from its original request",
            ));
        }
        for (record, status) in snapshot.records.iter().zip(results) {
            let hash = self
                .hashes
                .hash_one((record.subscription_id, record.sequence_number));
            if status.is_good()
                || *status == StatusCode::BadSequenceNumberUnknown
                || *status == StatusCode::BadSubscriptionIdInvalid
            {
                self.values.remove(hash, |value| value.corresponds(record));
            } else if let Some(entry) = self
                .values
                .find_mut(hash, |value| value.corresponds(record))
            {
                entry.in_flight = false;
            }
        }
        Ok(())
    }

    /// A deleted subscription cannot leak acknowledgements into a reused server identifier.
    pub(crate) fn remove_subscription(&mut self, subscription_id: u32) {
        self.values
            .retain(|record| record.subscription_id != subscription_id);
    }

    /// Retire only wire authority. Delivered-unconfirmed records retain their actual bounded storage.
    /// They are invisible to new-session Publish until a successful transfer proves their wire binding.
    pub(crate) fn retire_session(&mut self) {
        self.generation = self.generation.and_then(|value| value.checked_add(1));
    }

    /// Retain only unread advertised sequences for explicit Republish, without acknowledging them.
    pub(crate) fn transfer_replay_sequences(
        &self,
        ids: &[u32],
        results: &[opcua_types::TransferResult],
    ) -> EncodingResult<Decoded<Vec<(u32, u32)>>> {
        if ids.len() != results.len() {
            return Err(Error::from(StatusCode::BadUnexpectedError));
        }
        let known = |id: u32, sequence: u32| {
            self.values
                .find(self.hashes.hash_one((id, sequence)), |value| {
                    value.subscription_id == id && value.sequence_number == sequence
                })
                .is_some()
        };
        let mut count = 0usize;
        for (id, result) in ids
            .iter()
            .zip(results)
            .filter(|(_, result)| result.status_code.is_good())
        {
            for sequence in result.available_sequence_numbers.as_deref().unwrap_or(&[]) {
                if *sequence == 0 {
                    return Err(Error::from(StatusCode::BadUnexpectedError));
                }
                if !known(*id, *sequence) {
                    count = count
                        .checked_add(1)
                        .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
                }
            }
        }
        let scope = DecodeScope::new(self.values.allocation_budget());
        let mut unread = scope.vector::<(u32, u32)>(count)?;
        let mut seen = AdmittedTable::<(u32, u32)>::new(self.values.allocation_budget());
        let hashes = self.hashes.clone();
        for (id, result) in ids
            .iter()
            .zip(results)
            .filter(|(_, result)| result.status_code.is_good())
        {
            for sequence in result.available_sequence_numbers.as_deref().unwrap_or(&[]) {
                let key = (*id, *sequence);
                let hash = hashes.hash_one(key);
                if !known(*id, *sequence) && seen.find(hash, |value| *value == key).is_none() {
                    seen.insert_with(hash, |value| hashes.hash_one(*value), || Ok(key))?;
                    unread.push(key);
                }
            }
        }
        Ok(scope.finish(unread))
    }

    /// Reactivate only already delivered messages still advertised by the transferred subscription.
    /// Unread available messages are deliberately absent from ACK requests and remain caller Republish work.
    pub(crate) fn transferred(
        &mut self,
        ids: &[u32],
        results: &[opcua_types::TransferResult],
    ) -> EncodingResult<()> {
        if ids.len() != results.len()
            || results.iter().any(|result| {
                result.status_code.is_good()
                    && result
                        .available_sequence_numbers
                        .as_deref()
                        .unwrap_or(&[])
                        .contains(&0)
            })
        {
            return Err(Error::new(
                StatusCode::BadUnexpectedError,
                "Invalid transferred sequence correspondence",
            ));
        }
        let generation = self.generation.ok_or(StatusCode::BadInvalidState)?;
        let scope = DecodeScope::new(self.values.allocation_budget());
        let mut records = scope.vector::<Record>(self.values.len())?;
        records.extend(self.values.iter().copied());
        let hashes = self.hashes.clone();
        for record in &records {
            let Some((_, result)) = ids.iter().zip(results).rev().find(|(id, result)| {
                **id == record.subscription_id && result.status_code.is_good()
            }) else {
                continue;
            };
            let hash = hashes.hash_one((record.subscription_id, record.sequence_number));
            if result
                .available_sequence_numbers
                .as_deref()
                .unwrap_or(&[])
                .contains(&record.sequence_number)
            {
                if let Some(current) = self.values.find_mut(hash, |value| {
                    value.subscription_id == record.subscription_id
                        && value.sequence_number == record.sequence_number
                        && value.serial == record.serial
                }) {
                    if current.generation != generation {
                        current.in_flight = false;
                        current.generation = generation;
                    }
                }
            } else {
                self.values.remove(hash, |value| {
                    value.subscription_id == record.subscription_id
                        && value.sequence_number == record.sequence_number
                        && value.serial == record.serial
                });
            }
        }
        drop(scope.finish(records));
        Ok(())
    }

    /// Reset session authority without reusing generation or record identities.
    pub(crate) fn reset(&mut self) {
        self.retire_session();
        self.values = AdmittedTable::new(self.values.allocation_budget());
    }
}

#[cfg(test)]
mod ownership_tests {
    use super::*;
    use crate::publication::PublicationDemand;
    use std::{num::NonZeroUsize, time::Duration};

    fn fixture() -> EncodingResult<Mutex<SubscriptionState>> {
        let budget = ByteBudget::try_new(128 * 1024).expect("test acknowledgement owner");
        let demand = PublicationDemand::new(&budget, NonZeroUsize::MIN)?;
        Ok(Mutex::new(SubscriptionState::new(
            Duration::from_millis(1),
            demand,
            &budget,
            4,
        )))
    }

    fn result(status: StatusCode) -> PublishResponse {
        PublishResponse {
            results: Some(vec![status]),
            ..Default::default()
        }
    }

    #[test]
    fn overlapping_publish_requests_partition_deliveries_and_recover_cancelled_ownership(
    ) -> EncodingResult<()> {
        let cache = fixture()?;
        cache.lock().acknowledgements.insert(7, 41)?;
        let first = PublishLease::reserve(&cache)?;
        assert_eq!(first.snapshot.request_values()?[0].sequence_number, 41);
        assert!(!cache.lock().acknowledgements.insert(7, 41)?);
        cache.lock().acknowledgements.insert(7, 42)?;
        let second = PublishLease::reserve(&cache)?;
        let next = second.snapshot.request_values()?;
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].sequence_number, 42);
        assert!(PublishLease::reserve(&cache)?
            .snapshot
            .request_values()?
            .is_empty());
        second.complete(&result(StatusCode::Good))?;
        drop(first);
        let retry = PublishLease::reserve(&cache)?;
        assert_eq!(retry.snapshot.request_values()?[0].sequence_number, 41);
        assert!(
            matches!(retry.complete(&PublishResponse::default()),Err(e) if e.status()==StatusCode::BadUnexpectedError)
        );
        let retry = PublishLease::reserve(&cache)?;
        assert_eq!(retry.snapshot.request_values()?.len(), 1);
        retry.complete(&result(StatusCode::BadUnexpectedError))?;
        let retry = PublishLease::reserve(&cache)?;
        assert_eq!(retry.snapshot.request_values()?[0].sequence_number, 41);
        retry.complete(&result(StatusCode::Good))?;
        assert!(cache.lock().acknowledgements.values.is_empty());
        Ok(())
    }

    #[test]
    fn a_retired_or_reused_ack_cannot_free_the_new_in_flight_owner() -> EncodingResult<()> {
        let cache = fixture()?;
        cache.lock().acknowledgements.insert(7, 41)?;
        let first = PublishLease::reserve(&cache)?;
        {
            let mut state = cache.lock();
            state.acknowledgements.retire_session();
            state.acknowledgements.transferred(
                &[7],
                &[opcua_types::TransferResult {
                    status_code: StatusCode::Good,
                    available_sequence_numbers: Some(vec![41, 42]),
                }],
            )?;
        }
        let transferred = PublishLease::reserve(&cache)?;
        let wire = transferred.snapshot.request_values()?;
        assert_eq!(wire.len(), 1);
        assert_eq!(wire[0].sequence_number, 41);
        assert!(
            matches!(first.complete(&result(StatusCode::Good)),Err(e) if e.status()==StatusCode::BadSessionIdInvalid)
        );
        assert!(PublishLease::reserve(&cache)?
            .snapshot
            .request_values()?
            .is_empty());
        cache.lock().acknowledgements.remove_subscription(7);
        cache.lock().acknowledgements.insert(7, 41)?;
        let reused = PublishLease::reserve(&cache)?;
        drop(transferred);
        assert!(PublishLease::reserve(&cache)?
            .snapshot
            .request_values()?
            .is_empty());
        reused.complete(&result(StatusCode::BadSequenceNumberUnknown))?;
        assert!(cache.lock().acknowledgements.values.is_empty());
        Ok(())
    }

    /// Full original-domain snapshots refuse before copying while pending keys survive and retry.
    #[test]
    fn original_acknowledgement_domain_refusal_duplicate_and_last_snapshot_owner(
    ) -> EncodingResult<()> {
        let denied = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(0).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut empty = Acknowledgements::new(&denied, 4);
        assert!(
            matches!(empty.insert(7,41),Err(error)if error.status()==StatusCode::BadEncodingLimitsExceeded)
        );
        assert!(empty.snapshot()?.request_values()?.is_empty());
        assert_eq!(
            denied.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut owner = Acknowledgements::new(&budget, 4);
        owner.insert(7, 41)?;
        let table_bytes = budget.used_bytes();
        let fill = budget
            .reserve(budget.limit() - table_bytes)
            .ok_or_else(|| Error::new(StatusCode::BadOutOfMemory, "Fill original test pool"))?;
        owner.insert(7, 41)?;
        assert_eq!(budget.used_bytes(), budget.limit());
        assert!(
            matches!(owner.snapshot(),Err(error)if error.status()==StatusCode::BadEncodingLimitsExceeded)
        );
        drop(fill);
        let snapshot = owner.snapshot()?;
        let wire = snapshot.request_values()?;
        assert_eq!(wire.len(), 1);
        assert_eq!((wire[0].subscription_id, wire[0].sequence_number), (7, 41));
        owner.reset();
        drop(owner);
        assert!(budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
        drop(snapshot);
        assert!(budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
        drop(wire);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// Dropping a cancelled request snapshot never destructively removes its pending wire keys.
    #[test]
    fn cancelled_ack_snapshot_and_malformed_reply_preserve_pending_records() -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut owner = Acknowledgements::new(&budget, 4);
        owner.insert(7, 41)?;
        let cancelled = owner.snapshot()?;
        drop(cancelled.request_values()?);
        drop(cancelled);
        let retry = owner.snapshot()?;
        assert_eq!(retry.request_values()?.len(), 1);
        assert!(
            matches!(owner.commit(&retry,&[]),Err(error)if error.status()==StatusCode::BadUnexpectedError)
        );
        assert_eq!(owner.snapshot()?.request_values()?.len(), 1);
        owner.commit(&retry, &[StatusCode::BadUnexpectedError])?;
        assert_eq!(owner.snapshot()?.request_values()?.len(), 1);
        owner.commit(&retry, &[StatusCode::Good])?;
        assert!(owner.snapshot()?.request_values()?.is_empty());
        drop(retry);
        drop(owner);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// Old replies cannot consume new session records or a reused subscription/sequence pair.
    #[test]
    fn stale_ack_session_and_reused_wire_identity_never_remove_new_authority() -> EncodingResult<()>
    {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut owner = Acknowledgements::new(&budget, 4);
        owner.insert(7, 41)?;
        let old = owner.snapshot()?;
        owner.remove_subscription(7);
        owner.insert(7, 41)?;
        owner.commit(&old, &[StatusCode::Good])?;
        assert_eq!(owner.snapshot()?.request_values()?.len(), 1);
        owner.reset();
        owner.insert(7, 41)?;
        assert!(
            matches!(owner.commit(&old,&[StatusCode::Good]),Err(error)if error.status()==StatusCode::BadSessionIdInvalid)
        );
        let current = owner.snapshot()?;
        assert_eq!(current.request_values()?.len(), 1);
        owner.commit(&current, &[StatusCode::BadSequenceNumberUnknown])?;
        assert!(owner.snapshot()?.request_values()?.is_empty());
        drop(old);
        drop(current);
        drop(owner);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// Count and foreign-domain rejection happen without disturbing the original table.
    #[test]
    fn acknowledgement_count_and_foreign_snapshot_refusal_preserve_original_pending_work(
    ) -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let other = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut owner = Acknowledgements::new(&budget, 1);
        owner.insert(7, 41)?;
        let baseline = budget.used_bytes();
        assert!(
            matches!(owner.insert(7,42),Err(error)if error.status()==StatusCode::BadEncodingLimitsExceeded)
        );
        assert_eq!(budget.used_bytes(), baseline);
        let mut foreign = Acknowledgements::new(&other, 1);
        foreign.insert(7, 41)?;
        let snapshot = foreign.snapshot()?;
        assert!(
            matches!(owner.commit(&snapshot,&[StatusCode::Good]),Err(error)if error.status()==StatusCode::BadInvalidArgument)
        );
        assert_eq!(owner.snapshot()?.request_values()?.len(), 1);
        drop(snapshot);
        drop(foreign);
        drop(owner);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        assert_eq!(
            other.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
    /// Session retirement retains delivered credit without leaking old ACKs or acknowledging unread data.
    #[test]
    fn retired_delivery_keys_only_reactivate_after_corresponding_transfer_and_reject_old_commit(
    ) -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut owner = Acknowledgements::new(&budget, 8);
        assert!(owner.insert(7, 41)?);
        assert!(!owner.insert(7, 41)?);
        let before = owner.snapshot()?;
        let retained = budget.used_bytes();
        owner.retire_session();
        assert!(owner.snapshot()?.request_values()?.is_empty());
        assert!(budget.used_bytes() >= retained);
        assert!(
            matches!(owner.insert(7,41),Err(error)if error.status()==StatusCode::BadInvalidState)
        );
        let result = opcua_types::TransferResult {
            status_code: StatusCode::Good,
            available_sequence_numbers: Some(vec![41, 42]),
        };
        owner.transferred(&[7], &[result])?;
        let current = owner.snapshot()?;
        let wire = current.request_values()?;
        assert_eq!(wire.len(), 1);
        assert_eq!((wire[0].subscription_id, wire[0].sequence_number), (7, 41));
        assert!(
            !wire.iter().any(|item| item.sequence_number == 42),
            "unread transferred data was acknowledged"
        );
        assert!(
            matches!(owner.commit(&before,&[StatusCode::Good]),Err(error)if error.status()==StatusCode::BadSessionIdInvalid)
        );
        assert_eq!(owner.snapshot()?.request_values()?.len(), 1);
        owner.commit(&current, &[StatusCode::Good])?;
        assert!(owner.snapshot()?.request_values()?.is_empty());
        drop(wire);
        drop(current);
        drop(before);
        drop(owner);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// Failed or malformed transfer preserves retired delivery, while definitive recreation clears the reused ID.
    #[test]
    fn retired_delivery_refusal_preserves_records_and_recreation_never_inherits_old_wire_keys(
    ) -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut owner = Acknowledgements::new(&budget, 8);
        owner.insert(7, 41)?;
        owner.retire_session();
        assert!(
            matches!(owner.transferred(&[7],&[]),Err(error)if error.status()==StatusCode::BadUnexpectedError)
        );
        owner.transferred(
            &[7],
            &[opcua_types::TransferResult {
                status_code: StatusCode::BadUserAccessDenied,
                ..Default::default()
            }],
        )?;
        assert!(owner.snapshot()?.request_values()?.is_empty());
        let bad = opcua_types::TransferResult {
            status_code: StatusCode::Good,
            available_sequence_numbers: Some(vec![0, 41]),
        };
        assert!(
            matches!(owner.transferred(&[7],&[bad]),Err(error)if error.status()==StatusCode::BadUnexpectedError)
        );
        assert!(owner.snapshot()?.request_values()?.is_empty());
        assert!(
            matches!(owner.insert(7,41),Err(error)if error.status()==StatusCode::BadInvalidState)
        );
        owner.remove_subscription(7);
        assert!(owner.insert(7, 41)?);
        assert_eq!(owner.snapshot()?.request_values()?.len(), 1);
        drop(owner);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
