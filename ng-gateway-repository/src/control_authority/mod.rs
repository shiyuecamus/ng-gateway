//! Explicit engineering verification and global unresolved-control identity fences.

/// Transactional configuration route snapshots and receiving ownership.
pub(crate) mod configuration;
mod fingerprint;
mod read;

use super::control_operation::{
    begin_write, canonical_json, encoded_size, integer, invalid, native::AuditArguments,
    nonnegative, validate_limits, validate_text, ControlError,
};
#[cfg(test)]
use super::control_operation::{positive, statement};
#[cfg(test)]
use crate::persistence::control_verification::ControlVerificationState as ControlVerificationControlVerificationState;
use crate::{
    control_authority::read::decode::Receiving,
    writer::{SqliteWriter, WriteAdmission, WriteClass, WriteCommand, WriteCommit},
};
use async_trait::async_trait;
use chrono::Utc;
use ng_gateway_domain::{
    domain::control::{
        ControlAuthority, ControlAuthorityEvent, ControlCapacity, ControlRouteBinding,
        ControlRouteProposal, ControlVerification, ControlVerificationState,
    },
    error::{NGError, NGResult},
    json_copy::{self, Source},
    ports::control_binding::{ControlAuthorityStore, ControlBindingReader},
    web::input::InputRetention,
};
use ng_gateway_models::{
    control::binding::{ControlBinding, ControlFootprint, PhysicalAuthorityId},
    identity::{AuthorityRevision, BindingRevision, ChannelId, DeviceId},
};
use ng_gateway_runtime::{
    admission::{ByteLease, DataLease},
    allocation::{BackingOwner, Shared},
};
#[cfg(test)]
use sea_orm::ConnectionTrait;
use sea_orm::{DatabaseConnection, DatabaseTransaction, QueryResult};
use serde_json::{json, Value};
use std::sync::Arc;

/// Retain the original installed SQLite pool for control authority and route operations.
pub(super) struct SqliteControlBindings {
    db: DatabaseConnection,
    writer: Arc<SqliteWriter>,
}

impl SqliteControlBindings {
    pub(super) fn new(db: DatabaseConnection, writer: Arc<SqliteWriter>) -> Self {
        Self { db, writer }
    }
}

#[async_trait]
impl ControlBindingReader for SqliteControlBindings {
    async fn read_authority(
        &self,
        id: PhysicalAuthorityId,
        retention: &InputRetention,
    ) -> NGResult<Option<ControlAuthority>> {
        let receiving = retention.storage_credit();
        let result = ControlAuthorityRepository::read_authority(&self.db, id, receiving)
            .await
            .map_err(|error| error.into_received_error(receiving))?;
        result
            .map(|value| value.transfer(receiving))
            .transpose()
            .map_err(|_| NGError::DataAdmission)
    }

    async fn read_route(
        &self,
        device_id: DeviceId,
        retention: &InputRetention,
    ) -> NGResult<Option<ControlRouteBinding>> {
        let receiving = retention.storage_credit();
        let result = ControlAuthorityRepository::read_route(&self.db, device_id, receiving)
            .await
            .map_err(|error| error.into_received_error(receiving))?;
        result
            .map(|value| value.transfer(receiving))
            .transpose()
            .map_err(|_| NGError::DataAdmission)
    }
}

#[async_trait]
impl ControlAuthorityStore for SqliteControlBindings {
    async fn create(
        &self,
        id: PhysicalAuthorityId,
        label: String,
        principal: &str,
        limits: &ControlCapacity,
        receiving: &Shared<DataLease>,
    ) -> NGResult<ControlAuthority> {
        let mut admission = WriteAdmission {
            class: WriteClass::Control,
            bytes: 0,
            work: 1,
            deadline: None,
        };
        admission.charge_bytes(label.capacity().saturating_add(principal.len()))?;
        let result = self
            .writer
            .submit(admission, || {
                Ok(AuthorityWrite {
                    mutation: AuthorityMutation::Create {
                        id,
                        label,
                        principal: principal.to_owned(),
                    },
                    limits: *limits,
                    receiving: receiving.clone(),
                    _credit: self.writer.retain_input(principal.len())?,
                })
            })
            .await;
        result.map_err(|error: ControlError| error.into_received_error(receiving))
    }

    async fn verify(
        &self,
        id: PhysicalAuthorityId,
        revision: AuthorityRevision,
        verification: ControlVerification,
        limits: &ControlCapacity,
        receiving: &Shared<DataLease>,
    ) -> NGResult<ControlAuthority> {
        let mut admission = WriteAdmission {
            class: WriteClass::Control,
            bytes: 0,
            work: 1,
            deadline: None,
        };
        admission.charge_bytes(
            verification
                .reason
                .capacity()
                .saturating_add(verification.principal.capacity()),
        )?;
        admission.charge_json(&verification.evidence, self.writer.application_work_limit())?;
        let result = self
            .writer
            .submit(admission, || {
                Ok(AuthorityWrite {
                    mutation: AuthorityMutation::Verify {
                        id,
                        revision,
                        verification,
                        invalidate: false,
                    },
                    limits: *limits,
                    receiving: receiving.clone(),
                    _credit: self.writer.retain_input(0)?,
                })
            })
            .await;
        result.map_err(|error: ControlError| error.into_received_error(receiving))
    }

    async fn invalidate(
        &self,
        id: PhysicalAuthorityId,
        revision: AuthorityRevision,
        verification: ControlVerification,
        limits: &ControlCapacity,
        receiving: &Shared<DataLease>,
    ) -> NGResult<ControlAuthority> {
        let mut admission = WriteAdmission {
            class: WriteClass::Control,
            bytes: 0,
            work: 1,
            deadline: None,
        };
        admission.charge_bytes(
            verification
                .reason
                .capacity()
                .saturating_add(verification.principal.capacity()),
        )?;
        admission.charge_json(&verification.evidence, self.writer.application_work_limit())?;
        let result = self
            .writer
            .submit(admission, || {
                Ok(AuthorityWrite {
                    mutation: AuthorityMutation::Verify {
                        id,
                        revision,
                        verification,
                        invalidate: true,
                    },
                    limits: *limits,
                    receiving: receiving.clone(),
                    _credit: self.writer.retain_input(0)?,
                })
            })
            .await;
        result.map_err(|error: ControlError| error.into_received_error(receiving))
    }

    async fn propose_route(
        &self,
        proposal: ControlRouteProposal,
        principal: &str,
        reason: &str,
        limits: &ControlCapacity,
        receiving: &Shared<DataLease>,
    ) -> NGResult<ControlRouteBinding> {
        let mut admission = WriteAdmission {
            class: WriteClass::Control,
            bytes: 0,
            work: 1,
            deadline: None,
        };
        admission.charge_bytes(principal.len().saturating_add(reason.len()))?;
        admission.charge_json(
            &proposal.route_snapshot,
            self.writer.application_work_limit(),
        )?;
        let result = self
            .writer
            .submit(admission, || {
                Ok(RouteWrite {
                    mutation: RouteMutation::Propose {
                        proposal,
                        principal: principal.to_owned(),
                        reason: reason.to_owned(),
                    },
                    limits: *limits,
                    receiving: receiving.clone(),
                    _credit: self
                        .writer
                        .retain_input(principal.len().saturating_add(reason.len()))?,
                })
            })
            .await;
        result.map_err(|error: ControlError| error.into_received_error(receiving))
    }

    async fn verify_route(
        &self,
        device_id: DeviceId,
        revision: BindingRevision,
        verification: ControlVerification,
        limits: &ControlCapacity,
        receiving: &Shared<DataLease>,
    ) -> NGResult<ControlRouteBinding> {
        let mut admission = WriteAdmission {
            class: WriteClass::Control,
            bytes: 0,
            work: 1,
            deadline: None,
        };
        admission.charge_bytes(
            verification
                .reason
                .capacity()
                .saturating_add(verification.principal.capacity()),
        )?;
        admission.charge_json(&verification.evidence, self.writer.application_work_limit())?;
        let result = self
            .writer
            .submit(admission, || {
                Ok(RouteWrite {
                    mutation: RouteMutation::Verify {
                        device_id,
                        revision,
                        verification,
                    },
                    limits: *limits,
                    receiving: receiving.clone(),
                    _credit: self.writer.retain_input(0)?,
                })
            })
            .await;
        result.map_err(|error: ControlError| error.into_received_error(receiving))
    }

    async fn retained_route(
        &self,
        device_id: DeviceId,
        receiving: &Shared<DataLease>,
    ) -> NGResult<Option<BackingOwner<ControlRouteBinding, ByteLease>>> {
        Ok(ControlAuthorityRepository::read_route(&self.db, device_id, receiving).await?)
    }

    async fn requires_whole_authority(
        &self,
        id: PhysicalAuthorityId,
        receiving: &Shared<DataLease>,
    ) -> NGResult<bool> {
        Ok(ControlAuthorityRepository::requires_whole_authority(&self.db, id, receiving).await?)
    }
}

#[derive(PartialEq, Eq)]
pub(crate) struct JsonLimits {
    pub max_bytes: u64,
    pub max_depth: usize,
    pub max_nodes: usize,
}

impl JsonLimits {
    /// Admit canonicalization before preserving the original validation and diagnostic order.
    pub(crate) fn canonical(
        &self,
        value: &Value,
        receiving: &Shared<DataLease>,
    ) -> Result<BackingOwner<String, ByteLease>, ControlError> {
        let mut work = json_copy::canonical_credit(receiving.budget(), value)?;
        match canonical_json(value, self.max_bytes, self.max_depth, self.max_nodes) {
            Ok(text) => {
                if !work.shrink_to(text.capacity()) {
                    drop(text);
                    return Err(ControlError::ReceivingCapacity);
                }
                Ok(BackingOwner::new(text, work))
            }
            Err(error) => {
                // Canonical work has retired; keep only the actual surviving project text.
                if let ControlError::InvalidInput(text) = &error {
                    if !work.shrink_to(text.capacity()) {
                        drop(error);
                        return Err(ControlError::ReceivingCapacity);
                    }
                }
                receiving
                    .merge(&mut work)
                    .map_err(|_| ControlError::ReceivingCapacity)?;
                Err(error)
            }
        }
    }
}

impl From<&ControlCapacity> for JsonLimits {
    fn from(value: &ControlCapacity) -> Self {
        Self {
            max_bytes: value.max_request_bytes,
            max_depth: value.max_json_depth,
            max_nodes: value.max_json_nodes,
        }
    }
}

/// Verification changes are transactional and freeze against every channel alias.
pub(crate) struct ControlAuthorityRepository;

/// Physical authority and coverage are the only immutable binding facts needed
/// for a grant. No JSON footprint list is consulted after registration.
#[derive(Clone, Copy)]
pub(crate) struct AuthorityScope {
    pub(crate) authority_id: PhysicalAuthorityId,
    pub(crate) whole: bool,
}
impl From<&ControlBinding> for AuthorityScope {
    fn from(binding: &ControlBinding) -> Self {
        Self {
            authority_id: binding.authority_id,
            whole: matches!(
                binding.footprints.as_slice(),
                [ControlFootprint::WholeAuthority]
            ),
        }
    }
}

impl ControlAuthorityRepository {
    #[cfg(test)]
    pub async fn get<C: ConnectionTrait>(
        db: &C,
        id: PhysicalAuthorityId,
    ) -> Result<Option<ControlAuthority>, ControlError> {
        db.query_one_raw(statement(
            "SELECT * FROM control_authority WHERE authority_id=?",
            vec![id.to_string().into()],
        ))
        .await?
        .map(authority_from_row)
        .transpose()
    }

    #[cfg(test)]
    pub async fn get_route<C: ConnectionTrait>(
        db: &C,
        device_id: DeviceId,
    ) -> Result<Option<ControlRouteBinding>, ControlError> {
        db.query_one_raw(statement(
            "SELECT * FROM control_authority_route_binding WHERE device_id=?",
            vec![i32::from(device_id).into()],
        ))
        .await?
        .map(route_from_row)
        .transpose()
    }

    /// Engineering identity creation is unverified even when a network address is known.
    pub(crate) async fn create(
        db: &DatabaseTransaction,
        id: PhysicalAuthorityId,
        label: String,
        principal: &str,
        limits: &ControlCapacity,
        receiving: &Shared<DataLease>,
    ) -> Result<ControlAuthority, ControlError> {
        validate_limits(limits)?;
        validate_text(&label, 512, "authority label")?;
        validate_text(principal, 512, "engineering principal")?;
        let transaction = db;
        if let Some(existing) = Self::read_authority_transaction(transaction, id, receiving).await?
        {
            let mut args = AuditArguments::new(receiving)?;
            args.display(format_args!("{id}"))?;
            let creator = args.one(transaction,
                "SELECT principal FROM control_authority_event WHERE authority_id=? AND kind='authorityCreated' ORDER BY id LIMIT 1"
            ).await?.ok_or_else(|| invalid("physical authority creation evidence is missing"))?;
            let same_intent =
                same_creation_intent(&existing.label, &label, &creator, principal, receiving)?;
            if same_intent {
                return existing
                    .transfer(receiving)
                    .map_err(|_| ControlError::ReceivingCapacity);
            }
            return Err(ControlError::EngineeringConflict {
                expected: 0,
                actual: existing.revision.into(),
            });
        }
        let now = Utc::now();
        let authority = ControlAuthority {
            authority_id: id,
            label,
            state: ControlVerificationState::Unverified,
            revision: AuthorityRevision::try_from(1_i64).map_err(|_| revision_exhausted())?,
            created_at: now,
            updated_at: now,
        };
        let mut args = AuditArguments::new(receiving)?;
        args.display(format_args!("{id}"))?;
        args.text(&authority.label)?;
        args.timestamp(now)?;
        args.timestamp(now)?;
        args.execute(transaction,"INSERT INTO control_authority(authority_id,label,state,revision,created_at,updated_at) VALUES(?,?,'unverified',1,?,?)").await?;
        json_copy::to_value(receiving, Source::Authority(&authority))?
            .consume(|received_snapshot| async {
                let event = ControlAuthorityEvent {
                    id: 0,
                    authority_id: id,
                    device_id: None,
                    kind: "authorityCreated".into(),
                    principal: receiving
                        .format(format_args!("{principal}"))
                        .map_err(|_| ControlError::ReceivingCapacity)?,
                    reason: "Engineering physical authority created without verification".into(),
                    snapshot: received_snapshot,
                    evidence: None,
                    recorded_at: now,
                };
                append_event(transaction, event, limits, receiving).await
            })
            .await?;
        Ok(authority)
    }

    /// Verify an engineering identity using authenticated, retained evidence.
    pub(crate) async fn verify(
        db: &DatabaseTransaction,
        id: PhysicalAuthorityId,
        expected_revision: AuthorityRevision,
        verification: ControlVerification,
        limits: &ControlCapacity,
        receiving: &Shared<DataLease>,
    ) -> Result<ControlAuthority, ControlError> {
        change_authority(
            db,
            id,
            expected_revision,
            ControlVerificationState::Verified,
            verification,
            limits,
            receiving,
        )
        .await
    }

    /// Revoke engineering verification without changing the immutable physical identity.
    async fn invalidate(
        db: &DatabaseTransaction,
        id: PhysicalAuthorityId,
        expected_revision: AuthorityRevision,
        verification: ControlVerification,
        limits: &ControlCapacity,
        receiving: &Shared<DataLease>,
    ) -> Result<ControlAuthority, ControlError> {
        change_authority(
            db,
            id,
            expected_revision,
            ControlVerificationState::Unverified,
            verification,
            limits,
            receiving,
        )
        .await
    }

    /// Proposing or editing a route always requires explicit verification again.
    pub(crate) async fn propose_route(
        db: &DatabaseTransaction,
        proposal: ControlRouteProposal,
        principal: &str,
        reason: &str,
        limits: &ControlCapacity,
        receiving: &Shared<DataLease>,
    ) -> Result<ControlRouteBinding, ControlError> {
        validate_limits(limits)?;
        validate_text(principal, 512, "engineering principal")?;
        validate_reason(reason, limits)?;
        if !proposal.route_snapshot.is_object() {
            return Err(invalid("engineering route snapshot must be an object"));
        }
        let snapshot = JsonLimits {
            max_bytes: limits.max_binding_bytes,
            max_depth: limits.max_json_depth,
            max_nodes: limits.max_json_nodes,
        }
        .canonical(&proposal.route_snapshot, receiving)?;
        let transaction = db;
        required_authority(transaction, proposal.authority_id, receiving).await?;
        configuration::ensure_unoccupied(transaction, proposal.authority_id, receiving).await?;
        let previous =
            Self::read_route_transaction(transaction, proposal.device_id, receiving).await?;
        let revision = match &previous {
            Some(previous) => {
                configuration::ensure_unoccupied(transaction, previous.authority_id, receiving)
                    .await?;
                if proposal.expected_revision != Some(previous.revision) {
                    return Err(ControlError::EngineeringConflict {
                        expected: proposal.expected_revision.map_or(0, u64::from),
                        actual: previous.revision.into(),
                    });
                }
                previous
                    .revision
                    .checked_next()
                    .ok_or_else(revision_exhausted)?
            }
            None if proposal.expected_revision.is_none() => {
                let mut args = AuditArguments::new(receiving)?;
                args.int(i32::from(proposal.device_id))?;
                let row = args.one(transaction,
                    "SELECT COALESCE(MAX(CAST(json_extract(snapshot,'$.revision') AS INTEGER)),0) AS revision FROM control_authority_event WHERE device_id=?"
                ).await?.ok_or_else(|| invalid("route revision history is unavailable"))?;
                BindingRevision::try_from(
                    nonnegative(row.try_get("", "revision")?)?
                        .checked_add(1)
                        .ok_or_else(revision_exhausted)?,
                )
                .map_err(|_| revision_exhausted())?
            }
            None => return Err(ControlError::RouteBindingMissing(proposal.device_id)),
        };
        let fingerprint = fingerprint::configuration_fingerprint(
            transaction,
            proposal.channel_id,
            proposal.device_id,
            &JsonLimits::from(limits),
            receiving,
        )
        .await?;
        let binding = ControlRouteBinding {
            authority_id: proposal.authority_id,
            channel_id: proposal.channel_id,
            device_id: proposal.device_id,
            revision,
            authority_revision: None,
            state: ControlVerificationState::Unverified,
            route_snapshot: json_copy::parse(receiving, &snapshot)?
                .transfer(receiving)
                .map_err(|_| ControlError::ReceivingCapacity)?,
            configuration_fingerprint: fingerprint,
            verified_by: None,
            verified_at: None,
            verification_evidence: None,
            updated_at: Utc::now(),
        };
        if let Some(previous) = &previous {
            if previous.authority_id != binding.authority_id {
                json_copy::to_value(receiving, Source::Route(previous))?
                    .consume(|received_snapshot| async {
                        let event = ControlAuthorityEvent {
                            id: 0,
                            authority_id: previous.authority_id,
                            device_id: Some(previous.device_id),
                            kind: "routeRemoved".into(),
                            principal: receiving
                                .format(format_args!("{principal}"))
                                .map_err(|_| ControlError::ReceivingCapacity)?,
                            reason: receiving
                                .format(format_args!("{}", reason.trim()))
                                .map_err(|_| ControlError::ReceivingCapacity)?,
                            snapshot: received_snapshot,
                            evidence: Some(json!({"reassignedToAuthority": binding.authority_id})),
                            recorded_at: binding.updated_at,
                        };
                        append_event(transaction, event, limits, receiving).await
                    })
                    .await?;
            }
        }
        json_copy::to_value(receiving, Source::Route(&binding))?
            .consume(|received_snapshot| async {
                let event = ControlAuthorityEvent {
                    id: 0,
                    authority_id: binding.authority_id,
                    device_id: Some(binding.device_id),
                    kind: "routeProposed".into(),
                    principal: receiving
                        .format(format_args!("{principal}"))
                        .map_err(|_| ControlError::ReceivingCapacity)?,
                    reason: receiving
                        .format(format_args!("{}", reason.trim()))
                        .map_err(|_| ControlError::ReceivingCapacity)?,
                    snapshot: received_snapshot,
                    evidence: None,
                    recorded_at: binding.updated_at,
                };
                append_event(transaction, event, limits, receiving).await
            })
            .await?;
        match previous {
            Some(_) => {
                let mut args = AuditArguments::new(receiving)?;
                args.int(i32::from(binding.channel_id))?;
                args.display(format_args!("{}", binding.authority_id))?;
                args.long(i64::from(binding.revision))?;
                args.retained(snapshot)?;
                args.display(format_args!("{}", binding.configuration_fingerprint))?;
                args.timestamp(binding.updated_at)?;
                args.int(i32::from(binding.device_id))?;
                args.execute(transaction, "UPDATE control_authority_route_binding SET channel_id=?,authority_id=?,revision=?,authority_revision=NULL,state='unverified',route_snapshot=?,configuration_fingerprint=?,verified_by=NULL,verified_at=NULL,verification_evidence=NULL,updated_at=? WHERE device_id=?").await?;
            }
            None => {
                let mut args = AuditArguments::new(receiving)?;
                args.int(i32::from(binding.device_id))?;
                args.int(i32::from(binding.channel_id))?;
                args.display(format_args!("{}", binding.authority_id))?;
                args.long(i64::from(binding.revision))?;
                args.retained(snapshot)?;
                args.display(format_args!("{}", binding.configuration_fingerprint))?;
                args.timestamp(binding.updated_at)?;
                args.execute(transaction, "INSERT INTO control_authority_route_binding(device_id,channel_id,authority_id,revision,state,route_snapshot,configuration_fingerprint,updated_at) VALUES(?,?,?,?,'unverified',?,?,?)").await?;
            }
        }
        Ok(binding)
    }

    /// Verify the exact candidate and the current channel/device configuration fingerprint.
    pub(crate) async fn verify_route(
        db: &DatabaseTransaction,
        device_id: DeviceId,
        expected_revision: BindingRevision,
        verification: ControlVerification,
        limits: &ControlCapacity,
        receiving: &Shared<DataLease>,
    ) -> Result<ControlRouteBinding, ControlError> {
        validate_verification(&verification, limits, receiving)?;
        let transaction = db;
        let binding = Self::read_route_transaction(transaction, device_id, receiving)
            .await?
            .ok_or(ControlError::RouteBindingMissing(device_id))?;
        if binding.revision != expected_revision {
            return Err(ControlError::EngineeringConflict {
                expected: expected_revision.into(),
                actual: binding.revision.into(),
            });
        }
        configuration::ensure_unoccupied(transaction, binding.authority_id, receiving).await?;
        let authority = required_authority(transaction, binding.authority_id, receiving).await?;
        if authority.state != ControlVerificationState::Verified {
            return Err(ControlError::AuthorityUnverified(binding.authority_id));
        }
        let fingerprint = fingerprint::configuration_fingerprint(
            transaction,
            binding.channel_id,
            binding.device_id,
            &JsonLimits::from(limits),
            receiving,
        )
        .await?;
        if fingerprint != binding.configuration_fingerprint {
            return Err(ControlError::RouteBindingUnverified(device_id));
        }
        let mut binding = binding
            .transfer(receiving)
            .map_err(|_| ControlError::ReceivingCapacity)?;
        binding.revision = binding
            .revision
            .checked_next()
            .ok_or_else(revision_exhausted)?;
        binding.state = ControlVerificationState::Verified;
        binding.authority_revision = Some(authority.revision);
        binding.verified_by = Some(
            receiving
                .format(format_args!("{}", verification.principal))
                .map_err(|_| ControlError::ReceivingCapacity)?,
        );
        binding.verified_at = Some(Utc::now());
        binding.verification_evidence = Some(
            json_copy::copy_value(receiving, &verification.evidence)?
                .transfer(receiving)
                .map_err(|_| ControlError::ReceivingCapacity)?,
        );
        binding.updated_at = Utc::now();
        json_copy::copy_value(receiving, &verification.evidence)?
            .consume(|received_evidence| async {
                json_copy::to_value(receiving, Source::Route(&binding))?
                    .consume(|received_snapshot| async {
                        let event = ControlAuthorityEvent {
                            id: 0,
                            authority_id: binding.authority_id,
                            device_id: Some(device_id),
                            kind: "routeVerified".into(),
                            principal: receiving
                                .format(format_args!("{}", verification.principal))
                                .map_err(|_| ControlError::ReceivingCapacity)?,
                            reason: receiving
                                .format(format_args!("{}", verification.reason.trim()))
                                .map_err(|_| ControlError::ReceivingCapacity)?,
                            snapshot: received_snapshot,
                            evidence: Some(received_evidence),
                            recorded_at: binding.updated_at,
                        };
                        append_event(transaction, event, limits, receiving).await
                    })
                    .await?;
                Ok::<_, ControlError>(())
            })
            .await?;
        let mut args = AuditArguments::new(receiving)?;
        args.long(i64::from(binding.revision))?;
        args.long(i64::from(authority.revision))?;
        args.text(&verification.principal)?;
        match binding.verified_at {
            Some(time) => args.timestamp(time)?,
            None => args.nullable_text(None)?,
        }
        args.retained(json_copy::to_string(receiving, &verification.evidence)?)?;
        args.timestamp(binding.updated_at)?;
        args.int(i32::from(device_id))?;
        args.execute(transaction,"UPDATE control_authority_route_binding SET revision=?,authority_revision=?,state='verified',verified_by=?,verified_at=?,verification_evidence=?,updated_at=? WHERE device_id=?").await?;
        Ok(binding)
    }

    /// Validate the original writer snapshot while complete temporary results own their backing.
    /// All three callers discard the result; no route DTO escapes this validation boundary.
    pub(crate) async fn validate_for_operation(
        db: &DatabaseTransaction,
        channel_id: ChannelId,
        device_id: DeviceId,
        physical: AuthorityScope,
        expected_revision: BindingRevision,
        limits: &JsonLimits,
        receiving: &Shared<DataLease>,
    ) -> Result<(), ControlError> {
        let binding = Self::read_route_transaction(db, device_id, receiving)
            .await?
            .ok_or(ControlError::RouteBindingMissing(device_id))?;
        if binding.revision != expected_revision {
            return Err(ControlError::EngineeringConflict {
                expected: expected_revision.into(),
                actual: binding.revision.into(),
            });
        }
        let authority = Self::read_authority_transaction(db, physical.authority_id, receiving)
            .await?
            .ok_or(ControlError::AuthorityMissing(physical.authority_id))?;
        if authority.state != ControlVerificationState::Verified {
            return Err(ControlError::AuthorityUnverified(physical.authority_id));
        }
        if binding.channel_id != channel_id
            || binding.authority_id != physical.authority_id
            || binding.state != ControlVerificationState::Verified
            || binding.authority_revision != Some(authority.revision)
        {
            return Err(ControlError::RouteBindingUnverified(device_id));
        }
        drop(authority);
        let current =
            fingerprint::configuration_fingerprint(db, channel_id, device_id, limits, receiving)
                .await?;
        if current != binding.configuration_fingerprint {
            return Err(ControlError::RouteBindingUnverified(device_id));
        }
        drop(binding);
        let mut arguments = AuditArguments::new(receiving)?;
        arguments.display(format_args!("{}", physical.authority_id))?;
        let row = arguments.one(db,
            "SELECT COUNT(DISTINCT c.driver_id) AS driver_count FROM control_authority_route_binding r JOIN channel c ON c.id=r.channel_id WHERE r.authority_id=?"
        ).await?.ok_or_else(|| invalid("physical authority route query returned no aggregate"))?;
        let whole = nonnegative(row.try_get("", "driver_count")?)? > 1;
        if whole && !physical.whole {
            return Err(ControlError::MixedProtocolScopeRequired(
                physical.authority_id,
            ));
        }
        Ok(())
    }
}

async fn change_authority(
    db: &DatabaseTransaction,
    id: PhysicalAuthorityId,
    expected_revision: AuthorityRevision,
    state: ControlVerificationState,
    verification: ControlVerification,
    limits: &ControlCapacity,
    receiving: &Shared<DataLease>,
) -> Result<ControlAuthority, ControlError> {
    validate_verification(&verification, limits, receiving)?;
    let transaction = db;
    let authority = required_authority(transaction, id, receiving).await?;
    if authority.revision != expected_revision {
        return Err(ControlError::EngineeringConflict {
            expected: expected_revision.into(),
            actual: authority.revision.into(),
        });
    }
    configuration::ensure_unoccupied(transaction, id, receiving).await?;
    let mut authority = authority
        .transfer(receiving)
        .map_err(|_| ControlError::ReceivingCapacity)?;
    authority.revision = authority
        .revision
        .checked_next()
        .ok_or_else(revision_exhausted)?;
    authority.state = state;
    authority.updated_at = Utc::now();
    json_copy::to_value(receiving, Source::Authority(&authority))?
        .consume(|received_snapshot| async {
            let event = ControlAuthorityEvent {
                id: 0,
                authority_id: id,
                device_id: None,
                kind: if state == ControlVerificationState::Verified {
                    "authorityVerified"
                } else {
                    "authorityUnverified"
                }
                .into(),
                principal: verification.principal,
                reason: receiving
                    .format(format_args!("{}", verification.reason.trim()))
                    .map_err(|_| ControlError::ReceivingCapacity)?,
                snapshot: received_snapshot,
                evidence: Some(verification.evidence),
                recorded_at: authority.updated_at,
            };
            append_event(transaction, event, limits, receiving).await
        })
        .await?;
    let mut args = AuditArguments::new(receiving)?;
    args.long(i64::from(authority.revision))?;
    args.text(match state {
        ControlVerificationState::Unverified => "unverified",
        ControlVerificationState::Verified => "verified",
    })?;
    args.timestamp(authority.updated_at)?;
    args.display(format_args!("{id}"))?;
    args.execute(
        transaction,
        "UPDATE control_authority SET revision=?,state=?,updated_at=? WHERE authority_id=?",
    )
    .await?;
    Ok(authority)
}

/// Preserve creator validation only on the original equal-label branch.
fn same_creation_intent(
    existing: &str,
    label: &str,
    creator: &QueryResult,
    principal: &str,
    receiving: &Shared<DataLease>,
) -> Result<bool, ControlError> {
    let mut borrowed = ByteLease::new(receiving.budget().clone());
    Ok(existing == label
        && Receiving::new(&mut borrowed, receiving).text(creator, "principal")? == principal)
}

/// Read every authority field on the original locked writer before requiring its presence.
async fn required_authority(
    db: &DatabaseTransaction,
    id: PhysicalAuthorityId,
    receiving: &Shared<DataLease>,
) -> Result<BackingOwner<ControlAuthority, ByteLease>, ControlError> {
    ControlAuthorityRepository::read_authority_transaction(db, id, receiving)
        .await?
        .ok_or(ControlError::AuthorityMissing(id))
}

fn revision_exhausted() -> ControlError {
    invalid("engineering control revision exhausted")
}

fn validate_reason(reason: &str, limits: &ControlCapacity) -> Result<(), ControlError> {
    if reason.trim().is_empty() {
        return Err(invalid("engineering verification reason is required"));
    }
    encoded_size(&reason, limits.max_event_bytes)?;
    Ok(())
}

fn validate_verification(
    value: &ControlVerification,
    limits: &ControlCapacity,
    receiving: &Shared<DataLease>,
) -> Result<(), ControlError> {
    validate_limits(limits)?;
    validate_text(&value.principal, 512, "engineering principal")?;
    validate_reason(&value.reason, limits)?;
    if value.evidence.is_null() {
        return Err(invalid("engineering verification evidence is required"));
    }
    drop(
        JsonLimits {
            max_bytes: limits.max_binding_bytes,
            max_depth: limits.max_json_depth,
            max_nodes: limits.max_json_nodes,
        }
        .canonical(&value.evidence, receiving)?,
    );
    Ok(())
}

async fn append_event(
    db: &DatabaseTransaction,
    event: ControlAuthorityEvent,
    limits: &ControlCapacity,
    receiving: &Shared<DataLease>,
) -> Result<(), ControlError> {
    let size = encoded_size(&event, limits.max_event_bytes)?;
    let used = AuditArguments::new(receiving)?
        .one(
            db,
            "SELECT used_bytes FROM control_operation_capacity WHERE singleton=1",
        )
        .await?
        .ok_or_else(|| invalid("durable control capacity row is missing"))?;
    if nonnegative(used.try_get("", "used_bytes")?)?
        .checked_add(size)
        .is_none_or(|next| next > limits.max_bytes)
    {
        return Err(ControlError::CapacityExhausted);
    }
    let mut args = AuditArguments::new(receiving)?;
    args.display(format_args!("{}", event.authority_id))?;
    args.nullable_int(event.device_id.map(i32::from))?;
    args.text(&event.kind)?;
    args.text(&event.principal)?;
    args.text(&event.reason)?;
    args.retained(json_copy::to_string(receiving, &event.snapshot)?)?;
    match event.evidence {
        Some(value) => args.retained(json_copy::to_string(receiving, &value)?)?,
        None => args.nullable_text(None)?,
    }
    args.timestamp(event.recorded_at)?;
    args.long(integer(size)?)?;
    args.execute(db, "INSERT INTO control_authority_event(authority_id,device_id,kind,principal,reason,snapshot,evidence,recorded_at,encoded_bytes) VALUES(?,?,?,?,?,?,?,?,?)").await?;
    Ok(())
}

#[cfg(test)]
fn authority_from_row(row: QueryResult) -> Result<ControlAuthority, ControlError> {
    Ok(ControlAuthority {
        authority_id: row.try_get::<String>("", "authority_id")?.parse()?,
        label: row.try_get("", "label")?,
        state: row
            .try_get::<ControlVerificationControlVerificationState>("", "state")?
            .into(),
        revision: positive(row.try_get("", "revision")?)?
            .try_into()
            .map_err(|_| revision_exhausted())?,
        created_at: row.try_get("", "created_at")?,
        updated_at: row.try_get("", "updated_at")?,
    })
}

#[cfg(test)]
fn route_from_row(row: QueryResult) -> Result<ControlRouteBinding, ControlError> {
    Ok(ControlRouteBinding {
        authority_id: row.try_get::<String>("", "authority_id")?.parse()?,
        device_id: row
            .try_get::<i32>("", "device_id")?
            .try_into()
            .map_err(|_| invalid("invalid route device_id"))?,
        channel_id: row
            .try_get::<i32>("", "channel_id")?
            .try_into()
            .map_err(|_| invalid("invalid route channel_id"))?,
        revision: positive(row.try_get("", "revision")?)?
            .try_into()
            .map_err(|_| revision_exhausted())?,
        authority_revision: row
            .try_get::<Option<i64>>("", "authority_revision")?
            .map(|n| AuthorityRevision::try_from(positive(n)?).map_err(|_| revision_exhausted()))
            .transpose()?,
        state: row
            .try_get::<ControlVerificationControlVerificationState>("", "state")?
            .into(),
        route_snapshot: serde_json::from_str(&row.try_get::<String>("", "route_snapshot")?)?,
        configuration_fingerprint: row
            .try_get::<String>("", "configuration_fingerprint")?
            .parse()
            .map_err(|_| invalid("invalid route configuration fingerprint"))?,
        verified_by: row.try_get("", "verified_by")?,
        verified_at: row.try_get("", "verified_at")?,
        verification_evidence: row
            .try_get::<Option<String>>("", "verification_evidence")?
            .map(|value| serde_json::from_str(&value))
            .transpose()?,
        updated_at: row.try_get("", "updated_at")?,
    })
}

#[cfg(test)]
#[path = "../../tests/unit/control_authority/fingerprint/mod.rs"]
mod fingerprint_tests;

#[cfg(test)]
#[path = "../../tests/unit/control_authority/event_baseline.rs"]
mod event_baseline;

#[cfg(test)]
#[path = "../../tests/unit/control_authority/route_transactions.rs"]
mod route_transactions;

enum AuthorityMutation {
    Create {
        id: PhysicalAuthorityId,
        label: String,
        principal: String,
    },
    Verify {
        id: PhysicalAuthorityId,
        revision: AuthorityRevision,
        verification: ControlVerification,
        invalidate: bool,
    },
}
struct AuthorityWrite {
    mutation: AuthorityMutation,
    limits: ControlCapacity,
    receiving: Shared<DataLease>,
    _credit: ByteLease,
}
#[async_trait]
impl WriteCommand for AuthorityWrite {
    type Output = ControlAuthority;
    type Error = ControlError;
    async fn execute(
        self,
        db: &DatabaseConnection,
        commit: WriteCommit,
    ) -> Result<ControlAuthority, ControlError> {
        let tx = begin_write(db).await?;
        let result = match self.mutation {
            AuthorityMutation::Create {
                id,
                label,
                principal,
            } => {
                ControlAuthorityRepository::create(
                    &tx,
                    id,
                    label,
                    &principal,
                    &self.limits,
                    &self.receiving,
                )
                .await
            }
            AuthorityMutation::Verify {
                id,
                revision,
                verification,
                invalidate: false,
            } => {
                ControlAuthorityRepository::verify(
                    &tx,
                    id,
                    revision,
                    verification,
                    &self.limits,
                    &self.receiving,
                )
                .await
            }
            AuthorityMutation::Verify {
                id,
                revision,
                verification,
                invalidate: true,
            } => {
                ControlAuthorityRepository::invalidate(
                    &tx,
                    id,
                    revision,
                    verification,
                    &self.limits,
                    &self.receiving,
                )
                .await
            }
        };
        commit.conclude(tx, result).await
    }
}
enum RouteMutation {
    Propose {
        proposal: ControlRouteProposal,
        principal: String,
        reason: String,
    },
    Verify {
        device_id: DeviceId,
        revision: BindingRevision,
        verification: ControlVerification,
    },
}
struct RouteWrite {
    mutation: RouteMutation,
    limits: ControlCapacity,
    receiving: Shared<DataLease>,
    _credit: ByteLease,
}
#[async_trait]
impl WriteCommand for RouteWrite {
    type Output = ControlRouteBinding;
    type Error = ControlError;
    async fn execute(
        self,
        db: &DatabaseConnection,
        commit: WriteCommit,
    ) -> Result<ControlRouteBinding, ControlError> {
        let tx = begin_write(db).await?;
        let result = match self.mutation {
            RouteMutation::Propose {
                proposal,
                principal,
                reason,
            } => {
                ControlAuthorityRepository::propose_route(
                    &tx,
                    proposal,
                    &principal,
                    &reason,
                    &self.limits,
                    &self.receiving,
                )
                .await
            }
            RouteMutation::Verify {
                device_id,
                revision,
                verification,
            } => {
                ControlAuthorityRepository::verify_route(
                    &tx,
                    device_id,
                    revision,
                    verification,
                    &self.limits,
                    &self.receiving,
                )
                .await
            }
        };
        commit.conclude(tx, result).await
    }
}
