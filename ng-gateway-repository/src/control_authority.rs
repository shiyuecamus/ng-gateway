//! Explicit engineering verification and global unresolved-control identity fences.

use super::control_operation::{
    begin_write, canonical_json, encoded_size, integer, invalid, nonnegative, positive, statement,
    uuid, validate_limits, validate_text, ControlError,
};
use chrono::Utc;
use ng_gateway_models::domain::{
    control::{
        ControlAuthority, ControlAuthorityEvent, ControlCapacity, ControlRouteBinding,
        ControlRouteProposal, ControlVerification, ControlVerificationState,
    },
    driver::DriverArtifactIdentity,
};
use ng_gateway_sdk::control_binding::{ControlBinding, ControlFootprint, PhysicalAuthorityId};
use sea_orm::{
    ActiveEnum, ConnectionTrait, DatabaseConnection, DatabaseTransaction, FromQueryResult,
    QueryResult,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

pub(crate) struct JsonLimits {
    pub max_bytes: u64,
    pub max_depth: usize,
    pub max_nodes: usize,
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
pub struct ControlAuthorityRepository;

impl ControlAuthorityRepository {
    pub async fn get<C: ConnectionTrait>(
        db: &C,
        id: PhysicalAuthorityId,
    ) -> Result<Option<ControlAuthority>, ControlError> {
        db.query_one(statement(
            "SELECT * FROM control_authority WHERE authority_id=?",
            vec![id.to_string().into()],
        ))
        .await?
        .map(authority_from_row)
        .transpose()
    }

    pub async fn get_route<C: ConnectionTrait>(
        db: &C,
        device_id: i32,
    ) -> Result<Option<ControlRouteBinding>, ControlError> {
        db.query_one(statement(
            "SELECT * FROM control_authority_route_binding WHERE device_id=?",
            vec![device_id.into()],
        ))
        .await?
        .map(route_from_row)
        .transpose()
    }

    /// Engineering identity creation is unverified even when a network address is known.
    pub async fn create(
        db: &DatabaseConnection,
        id: PhysicalAuthorityId,
        label: String,
        principal: &str,
        limits: &ControlCapacity,
    ) -> Result<ControlAuthority, ControlError> {
        validate_limits(limits)?;
        validate_text(&label, 512, "authority label")?;
        validate_text(principal, 512, "engineering principal")?;
        let transaction = begin_write(db).await?;
        if let Some(existing) = Self::get(&transaction, id).await? {
            let creator = transaction.query_one(statement(
                "SELECT principal FROM control_authority_event WHERE authority_id=? AND kind='authorityCreated' ORDER BY id LIMIT 1",
                vec![id.to_string().into()],
            )).await?.ok_or_else(|| invalid("physical authority creation evidence is missing"))?;
            let same_intent =
                existing.label == label && creator.try_get::<String>("", "principal")? == principal;
            transaction.rollback().await?;
            if same_intent {
                return Ok(existing);
            }
            return Err(ControlError::EngineeringConflict {
                expected: 0,
                actual: existing.revision,
            });
        }
        let now = Utc::now();
        let authority = ControlAuthority {
            authority_id: id,
            label,
            state: ControlVerificationState::Unverified,
            revision: 1,
            created_at: now,
            updated_at: now,
        };
        transaction.execute(statement("INSERT INTO control_authority(authority_id,label,state,revision,created_at,updated_at) VALUES(?,?,'unverified',1,?,?)",
            vec![id.to_string().into(), authority.label.clone().into(), now.to_rfc3339().into(), now.to_rfc3339().into()])).await?;
        append_event(
            &transaction,
            ControlAuthorityEvent {
                id: 0,
                authority_id: id,
                device_id: None,
                kind: "authorityCreated".into(),
                principal: principal.into(),
                reason: "Engineering physical authority created without verification".into(),
                snapshot: serde_json::to_value(&authority)?,
                evidence: None,
                recorded_at: now,
            },
            limits,
        )
        .await?;
        transaction.commit().await?;
        Ok(authority)
    }

    /// Verify an engineering identity using authenticated, retained evidence.
    pub async fn verify(
        db: &DatabaseConnection,
        id: PhysicalAuthorityId,
        expected_revision: u64,
        verification: ControlVerification,
        limits: &ControlCapacity,
    ) -> Result<ControlAuthority, ControlError> {
        change_authority(
            db,
            id,
            expected_revision,
            ControlVerificationState::Verified,
            verification,
            limits,
        )
        .await
    }

    /// Revoke engineering verification without changing the immutable physical identity.
    pub async fn invalidate(
        db: &DatabaseConnection,
        id: PhysicalAuthorityId,
        expected_revision: u64,
        verification: ControlVerification,
        limits: &ControlCapacity,
    ) -> Result<ControlAuthority, ControlError> {
        change_authority(
            db,
            id,
            expected_revision,
            ControlVerificationState::Unverified,
            verification,
            limits,
        )
        .await
    }

    /// Proposing or editing a route always requires explicit verification again.
    pub async fn propose_route(
        db: &DatabaseConnection,
        proposal: ControlRouteProposal,
        principal: &str,
        reason: &str,
        limits: &ControlCapacity,
    ) -> Result<ControlRouteBinding, ControlError> {
        validate_limits(limits)?;
        validate_text(principal, 512, "engineering principal")?;
        validate_reason(reason, limits)?;
        if !proposal.route_snapshot.is_object() {
            return Err(invalid("engineering route snapshot must be an object"));
        }
        let snapshot = canonical_json(
            &proposal.route_snapshot,
            limits.max_binding_bytes,
            limits.max_json_depth,
            limits.max_json_nodes,
        )?;
        let transaction = begin_write(db).await?;
        required_authority(&transaction, proposal.authority_id).await?;
        Self::ensure_unoccupied(&transaction, proposal.authority_id).await?;
        let previous = Self::get_route(&transaction, proposal.device_id).await?;
        let revision = match &previous {
            Some(previous) => {
                Self::ensure_unoccupied(&transaction, previous.authority_id).await?;
                if proposal.expected_revision != Some(previous.revision) {
                    return Err(ControlError::EngineeringConflict {
                        expected: proposal.expected_revision.unwrap_or(0),
                        actual: previous.revision,
                    });
                }
                next_revision(previous.revision)?
            }
            None if proposal.expected_revision.is_none() => {
                let row = transaction.query_one(statement(
                    "SELECT COALESCE(MAX(CAST(json_extract(snapshot,'$.revision') AS INTEGER)),0) AS revision FROM control_authority_event WHERE device_id=?",
                    vec![proposal.device_id.into()],
                )).await?.ok_or_else(|| invalid("route revision history is unavailable"))?;
                next_revision(nonnegative(row.try_get("", "revision")?)?)?
            }
            None => return Err(ControlError::RouteBindingMissing(proposal.device_id)),
        };
        let fingerprint = configuration_fingerprint(
            &transaction,
            proposal.channel_id,
            proposal.device_id,
            &JsonLimits::from(limits),
        )
        .await?;
        let binding = ControlRouteBinding {
            authority_id: proposal.authority_id,
            channel_id: proposal.channel_id,
            device_id: proposal.device_id,
            revision,
            authority_revision: None,
            state: ControlVerificationState::Unverified,
            route_snapshot: serde_json::from_str(&snapshot)?,
            configuration_fingerprint: fingerprint,
            verified_by: None,
            verified_at: None,
            verification_evidence: None,
            updated_at: Utc::now(),
        };
        if let Some(previous) = &previous {
            if previous.authority_id != binding.authority_id {
                append_event(
                    &transaction,
                    ControlAuthorityEvent {
                        id: 0,
                        authority_id: previous.authority_id,
                        device_id: Some(previous.device_id),
                        kind: "routeRemoved".into(),
                        principal: principal.into(),
                        reason: reason.trim().into(),
                        snapshot: serde_json::to_value(previous)?,
                        evidence: Some(json!({"reassignedToAuthority": binding.authority_id})),
                        recorded_at: binding.updated_at,
                    },
                    limits,
                )
                .await?;
            }
        }
        append_event(
            &transaction,
            ControlAuthorityEvent {
                id: 0,
                authority_id: binding.authority_id,
                device_id: Some(binding.device_id),
                kind: "routeProposed".into(),
                principal: principal.into(),
                reason: reason.trim().into(),
                snapshot: serde_json::to_value(&binding)?,
                evidence: None,
                recorded_at: binding.updated_at,
            },
            limits,
        )
        .await?;
        match previous {
            Some(_) => {
                transaction.execute(statement("UPDATE control_authority_route_binding SET channel_id=?,authority_id=?,revision=?,authority_revision=NULL,state='unverified',route_snapshot=?,configuration_fingerprint=?,verified_by=NULL,verified_at=NULL,verification_evidence=NULL,updated_at=? WHERE device_id=?",
                    vec![binding.channel_id.into(), binding.authority_id.to_string().into(), integer(binding.revision)?.into(), snapshot.into(), binding.configuration_fingerprint.clone().into(), binding.updated_at.to_rfc3339().into(), binding.device_id.into()])).await?;
            }
            None => {
                transaction.execute(statement("INSERT INTO control_authority_route_binding(device_id,channel_id,authority_id,revision,state,route_snapshot,configuration_fingerprint,updated_at) VALUES(?,?,?,?,'unverified',?,?,?)",
                    vec![binding.device_id.into(),binding.channel_id.into(),binding.authority_id.to_string().into(),integer(binding.revision)?.into(),snapshot.into(),binding.configuration_fingerprint.clone().into(),binding.updated_at.to_rfc3339().into()])).await?;
            }
        }
        transaction.commit().await?;
        Ok(binding)
    }

    /// Verify the exact candidate and the current channel/device configuration fingerprint.
    pub async fn verify_route(
        db: &DatabaseConnection,
        device_id: i32,
        expected_revision: u64,
        verification: ControlVerification,
        limits: &ControlCapacity,
    ) -> Result<ControlRouteBinding, ControlError> {
        validate_verification(&verification, limits)?;
        let transaction = begin_write(db).await?;
        let mut binding = Self::get_route(&transaction, device_id)
            .await?
            .ok_or(ControlError::RouteBindingMissing(device_id))?;
        if binding.revision != expected_revision {
            return Err(ControlError::EngineeringConflict {
                expected: expected_revision,
                actual: binding.revision,
            });
        }
        Self::ensure_unoccupied(&transaction, binding.authority_id).await?;
        let authority = required_authority(&transaction, binding.authority_id).await?;
        if authority.state != ControlVerificationState::Verified {
            return Err(ControlError::AuthorityUnverified(binding.authority_id));
        }
        let fingerprint = configuration_fingerprint(
            &transaction,
            binding.channel_id,
            binding.device_id,
            &JsonLimits::from(limits),
        )
        .await?;
        if fingerprint != binding.configuration_fingerprint {
            return Err(ControlError::RouteBindingUnverified(device_id));
        }
        binding.revision = next_revision(binding.revision)?;
        binding.state = ControlVerificationState::Verified;
        binding.authority_revision = Some(authority.revision);
        binding.verified_by = Some(verification.principal.clone());
        binding.verified_at = Some(Utc::now());
        binding.verification_evidence = Some(verification.evidence.clone());
        binding.updated_at = Utc::now();
        append_event(
            &transaction,
            ControlAuthorityEvent {
                id: 0,
                authority_id: binding.authority_id,
                device_id: Some(device_id),
                kind: "routeVerified".into(),
                principal: verification.principal.clone(),
                reason: verification.reason.trim().into(),
                snapshot: serde_json::to_value(&binding)?,
                evidence: Some(verification.evidence.clone()),
                recorded_at: binding.updated_at,
            },
            limits,
        )
        .await?;
        transaction.execute(statement("UPDATE control_authority_route_binding SET revision=?,authority_revision=?,state='verified',verified_by=?,verified_at=?,verification_evidence=?,updated_at=? WHERE device_id=?",
            vec![integer(binding.revision)?.into(),integer(authority.revision)?.into(),verification.principal.into(),binding.verified_at.map(|time|time.to_rfc3339()).into(),serde_json::to_string(&verification.evidence)?.into(),binding.updated_at.to_rfc3339().into(),device_id.into()])).await?;
        transaction.commit().await?;
        Ok(binding)
    }

    /// Serialize topology changes with operation registration and freeze every physical alias.
    /// The caller retains this writer transaction until topology and audit changes commit.
    pub async fn guard_configuration_channels(
        transaction: &DatabaseTransaction,
        channel_ids: &BTreeSet<i32>,
    ) -> Result<Vec<ControlRouteBinding>, ControlError> {
        let locked = transaction
            .execute(statement(
                "UPDATE control_operation_capacity SET used_bytes=used_bytes WHERE singleton=1",
                vec![],
            ))
            .await?;
        if locked.rows_affected() != 1 {
            return Err(ControlError::AuditReservationExhausted);
        }
        let mut routes = Vec::new();
        let mut authorities = BTreeSet::new();
        for id in channel_ids {
            for row in transaction.query_all(statement(
                "SELECT * FROM control_authority_route_binding WHERE channel_id=? ORDER BY device_id",
                vec![(*id).into()],
            )).await? {
                let route = route_from_row(row)?;
                if authorities.insert(route.authority_id) {
                    Self::ensure_unoccupied(transaction, route.authority_id).await?;
                }
                routes.push(route);
            }
        }
        Ok(routes)
    }

    /// Serialize driver mutation with global claims held through any protocol alias.
    pub async fn guard_driver_mutation(
        transaction: &DatabaseTransaction,
        driver_id: i32,
    ) -> Result<Vec<ControlRouteBinding>, ControlError> {
        Self::guard_configuration_channels(transaction, &BTreeSet::new()).await?;
        let rows = transaction
            .query_all(statement(
                "SELECT id FROM channel WHERE driver_id=? ORDER BY id",
                vec![driver_id.into()],
            ))
            .await?;
        let ids = rows
            .into_iter()
            .map(|row| row.try_get("", "id"))
            .collect::<Result<BTreeSet<i32>, _>>()?;
        Self::guard_configuration_channels(transaction, &ids).await
    }

    /// Revoke verification when the committed candidate changes physical route configuration.
    /// Names and monitoring settings do not manufacture a new physical identity or revision.
    pub async fn invalidate_changed_configuration_routes(
        transaction: &DatabaseTransaction,
        previous_routes: &[ControlRouteBinding],
        principal: &str,
        limits: &ControlCapacity,
    ) -> Result<(), ControlError> {
        validate_limits(limits)?;
        validate_text(principal, 512, "engineering principal")?;
        for previous in previous_routes {
            let Some(mut route) = Self::get_route(transaction, previous.device_id).await? else {
                // An explicit removal in this transaction already retained its audit.
                continue;
            };
            if route.revision != previous.revision {
                return Err(ControlError::EngineeringConflict {
                    expected: previous.revision,
                    actual: route.revision,
                });
            }
            let fingerprint = configuration_fingerprint(
                transaction,
                route.channel_id,
                route.device_id,
                &JsonLimits::from(limits),
            )
            .await?;
            if fingerprint == route.configuration_fingerprint {
                continue;
            }
            Self::ensure_unoccupied(transaction, route.authority_id).await?;
            route.revision = next_revision(route.revision)?;
            route.state = ControlVerificationState::Unverified;
            route.authority_revision = None;
            route.configuration_fingerprint = fingerprint;
            route.verified_by = None;
            route.verified_at = None;
            route.verification_evidence = None;
            route.updated_at = Utc::now();
            append_event(transaction, ControlAuthorityEvent {
                id: 0, authority_id: route.authority_id, device_id: Some(route.device_id),
                kind: "routeProposed".into(), principal: principal.into(),
                reason: "Topology changed the route configuration; explicit engineering verification is required".into(),
                snapshot: serde_json::to_value(&route)?, evidence: None, recorded_at: route.updated_at,
            }, limits).await?;
            let changed = transaction.execute(statement(
                "UPDATE control_authority_route_binding SET revision=?,state='unverified',authority_revision=NULL,configuration_fingerprint=?,verified_by=NULL,verified_at=NULL,verification_evidence=NULL,updated_at=? WHERE device_id=? AND revision=?",
                vec![integer(route.revision)?.into(), route.configuration_fingerprint.into(),
                    route.updated_at.to_rfc3339().into(), route.device_id.into(), integer(previous.revision)?.into()],
            )).await?;
            if changed.rows_affected() != 1 {
                return Err(invalid(
                    "route changed inside the configuration writer transaction",
                ));
            }
        }
        Ok(())
    }

    /// Detach routes inside the same configuration transaction that deletes/moves devices.
    /// Immutable engineering events and control-operation snapshots survive this deletion.
    pub async fn remove_routes(
        transaction: &DatabaseTransaction,
        device_ids: &[i32],
        principal: &str,
        reason: &str,
        limits: &ControlCapacity,
    ) -> Result<(), ControlError> {
        validate_limits(limits)?;
        validate_text(principal, 512, "engineering principal")?;
        validate_reason(reason, limits)?;
        for id in device_ids {
            let Some(binding) = Self::get_route(transaction, *id).await? else {
                continue;
            };
            Self::ensure_unoccupied(transaction, binding.authority_id).await?;
            append_event(
                transaction,
                ControlAuthorityEvent {
                    id: 0,
                    authority_id: binding.authority_id,
                    device_id: Some(*id),
                    kind: "routeRemoved".into(),
                    principal: principal.into(),
                    reason: reason.trim().into(),
                    snapshot: serde_json::to_value(&binding)?,
                    evidence: None,
                    recorded_at: Utc::now(),
                },
                limits,
            )
            .await?;
            transaction
                .execute(statement(
                    "DELETE FROM control_authority_route_binding WHERE device_id=?",
                    vec![(*id).into()],
                ))
                .await?;
        }
        Ok(())
    }

    /// A physical authority is frozen regardless of which route/channel holds the operation.
    pub async fn has_unresolved<C: ConnectionTrait>(
        db: &C,
        id: PhysicalAuthorityId,
    ) -> Result<bool, ControlError> {
        Ok(db
            .query_one(statement(
                "SELECT operation_id FROM control_operation_occupancy WHERE authority_id=? LIMIT 1",
                vec![id.to_string().into()],
            ))
            .await?
            .is_some())
    }

    pub async fn ensure_unoccupied<C: ConnectionTrait>(
        db: &C,
        id: PhysicalAuthorityId,
    ) -> Result<(), ControlError> {
        if let Some(row) = db
            .query_one(statement(
                "SELECT operation_id FROM control_operation_occupancy WHERE authority_id=? LIMIT 1",
                vec![id.to_string().into()],
            ))
            .await?
        {
            return Err(ControlError::AuthorityFrozen {
                authority_id: id,
                operation_id: uuid(&row.try_get::<String>("", "operation_id")?)?,
            });
        }
        Ok(())
    }

    /// Immutable verification evidence in original append order.
    pub async fn events<C: ConnectionTrait>(
        db: &C,
        id: PhysicalAuthorityId,
    ) -> Result<Vec<ControlAuthorityEvent>, ControlError> {
        db.query_all(statement(
            "SELECT * FROM control_authority_event WHERE authority_id=? ORDER BY id",
            vec![id.to_string().into()],
        ))
        .await?
        .into_iter()
        .map(|row| {
            Ok(ControlAuthorityEvent {
                id: positive(row.try_get("", "id")?)?,
                authority_id: row.try_get::<String>("", "authority_id")?.parse()?,
                device_id: row.try_get("", "device_id")?,
                kind: row.try_get("", "kind")?,
                principal: row.try_get("", "principal")?,
                reason: row.try_get("", "reason")?,
                snapshot: serde_json::from_str(&row.try_get::<String>("", "snapshot")?)?,
                evidence: row
                    .try_get::<Option<String>>("", "evidence")?
                    .map(|value| serde_json::from_str(&value))
                    .transpose()?,
                recorded_at: row.try_get("", "recorded_at")?,
            })
        })
        .collect()
    }

    /// Different driver coordinate spaces have no proven cross-protocol alias mapping.
    /// Until such mapping exists, a successfully resolved control must reserve the whole authority.
    pub async fn requires_whole_authority<C: ConnectionTrait>(
        db: &C,
        authority_id: PhysicalAuthorityId,
    ) -> Result<bool, ControlError> {
        let row = db.query_one(statement(
            "SELECT COUNT(DISTINCT c.driver_id) AS driver_count FROM control_authority_route_binding r JOIN channel c ON c.id=r.channel_id WHERE r.authority_id=?",
            vec![authority_id.to_string().into()],
        )).await?.ok_or_else(|| invalid("physical authority route query returned no aggregate"))?;
        Ok(nonnegative(row.try_get("", "driver_count")?)? > 1)
    }

    pub(crate) async fn validate_for_operation<C: ConnectionTrait>(
        db: &C,
        channel_id: i32,
        device_id: i32,
        physical: &ControlBinding,
        expected_revision: u64,
        limits: &JsonLimits,
    ) -> Result<ControlRouteBinding, ControlError> {
        let binding = Self::get_route(db, device_id)
            .await?
            .ok_or(ControlError::RouteBindingMissing(device_id))?;
        if binding.revision != expected_revision {
            return Err(ControlError::EngineeringConflict {
                expected: expected_revision,
                actual: binding.revision,
            });
        }
        let authority = required_authority(db, physical.authority_id).await?;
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
        let current = configuration_fingerprint(db, channel_id, device_id, limits).await?;
        if current != binding.configuration_fingerprint {
            return Err(ControlError::RouteBindingUnverified(device_id));
        }
        if Self::requires_whole_authority(db, physical.authority_id).await?
            && !matches!(
                physical.footprints.as_slice(),
                [ControlFootprint::WholeAuthority]
            )
        {
            return Err(ControlError::MixedProtocolScopeRequired(
                physical.authority_id,
            ));
        }
        Ok(binding)
    }
}

async fn change_authority(
    db: &DatabaseConnection,
    id: PhysicalAuthorityId,
    expected_revision: u64,
    state: ControlVerificationState,
    verification: ControlVerification,
    limits: &ControlCapacity,
) -> Result<ControlAuthority, ControlError> {
    validate_verification(&verification, limits)?;
    let transaction = begin_write(db).await?;
    let mut authority = required_authority(&transaction, id).await?;
    if authority.revision != expected_revision {
        return Err(ControlError::EngineeringConflict {
            expected: expected_revision,
            actual: authority.revision,
        });
    }
    ControlAuthorityRepository::ensure_unoccupied(&transaction, id).await?;
    authority.revision = next_revision(authority.revision)?;
    authority.state = state;
    authority.updated_at = Utc::now();
    append_event(
        &transaction,
        ControlAuthorityEvent {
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
            reason: verification.reason.trim().into(),
            snapshot: serde_json::to_value(&authority)?,
            evidence: Some(verification.evidence),
            recorded_at: authority.updated_at,
        },
        limits,
    )
    .await?;
    transaction
        .execute(statement(
            "UPDATE control_authority SET revision=?,state=?,updated_at=? WHERE authority_id=?",
            vec![
                integer(authority.revision)?.into(),
                state.to_value().into(),
                authority.updated_at.to_rfc3339().into(),
                id.to_string().into(),
            ],
        ))
        .await?;
    transaction.commit().await?;
    Ok(authority)
}

async fn required_authority<C: ConnectionTrait>(
    db: &C,
    id: PhysicalAuthorityId,
) -> Result<ControlAuthority, ControlError> {
    ControlAuthorityRepository::get(db, id)
        .await?
        .ok_or(ControlError::AuthorityMissing(id))
}

fn next_revision(revision: u64) -> Result<u64, ControlError> {
    revision
        .checked_add(1)
        .filter(|revision| *revision <= i64::MAX as u64)
        .ok_or_else(|| invalid("engineering control revision exhausted"))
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
) -> Result<(), ControlError> {
    validate_limits(limits)?;
    validate_text(&value.principal, 512, "engineering principal")?;
    validate_reason(&value.reason, limits)?;
    if value.evidence.is_null() {
        return Err(invalid("engineering verification evidence is required"));
    }
    canonical_json(
        &value.evidence,
        limits.max_binding_bytes,
        limits.max_json_depth,
        limits.max_json_nodes,
    )?;
    Ok(())
}

async fn append_event<C: ConnectionTrait>(
    db: &C,
    event: ControlAuthorityEvent,
    limits: &ControlCapacity,
) -> Result<(), ControlError> {
    let size = encoded_size(&event, limits.max_event_bytes)?;
    let used = db
        .query_one(statement(
            "SELECT used_bytes FROM control_operation_capacity WHERE singleton=1",
            vec![],
        ))
        .await?
        .ok_or_else(|| invalid("durable control capacity row is missing"))?;
    if nonnegative(used.try_get("", "used_bytes")?)?
        .checked_add(size)
        .is_none_or(|next| next > limits.max_bytes)
    {
        return Err(ControlError::CapacityExhausted);
    }
    db.execute(statement("INSERT INTO control_authority_event(authority_id,device_id,kind,principal,reason,snapshot,evidence,recorded_at,encoded_bytes) VALUES(?,?,?,?,?,?,?,?,?)",
        vec![event.authority_id.to_string().into(),event.device_id.into(),event.kind.into(),event.principal.into(),event.reason.into(),serde_json::to_string(&event.snapshot)?.into(),event.evidence.map(|value|serde_json::to_string(&value)).transpose()?.into(),event.recorded_at.to_rfc3339().into(),integer(size)?.into()])).await?;
    Ok(())
}

async fn configuration_fingerprint<C: ConnectionTrait>(
    db: &C,
    channel_id: i32,
    device_id: i32,
    limits: &JsonLimits,
) -> Result<String, ControlError> {
    let size = db.query_one(statement("SELECT length(CAST(COALESCE(c.driver_config,'null') AS BLOB))+length(CAST(COALESCE(d.driver_config,'null') AS BLOB))+length(CAST(COALESCE(a.checksum,'')||COALESCE(a.driver_type,'')||COALESCE(a.version,'')||COALESCE(a.sdk_version,'') AS BLOB)) AS config_bytes FROM device d JOIN channel c ON c.id=d.channel_id LEFT JOIN driver a ON a.id=c.driver_id WHERE d.id=? AND c.id=?",vec![device_id.into(),channel_id.into()])).await?
        .ok_or_else(|| invalid("engineering device does not belong to the channel"))?;
    if nonnegative(size.try_get("", "config_bytes")?)? > limits.max_bytes {
        return Err(invalid(
            "engineering route configuration exceeds control request budget",
        ));
    }
    let row = db.query_one(statement("SELECT c.driver_id,c.driver_config AS channel_config,d.driver_config AS device_config FROM device d JOIN channel c ON c.id=d.channel_id WHERE d.id=? AND c.id=?",vec![device_id.into(),channel_id.into()])).await?
        .ok_or_else(|| invalid("engineering route disappeared during verification"))?;
    let channel: Value = serde_json::from_str(&row.try_get::<String>("", "channel_config")?)?;
    let device: Value = row
        .try_get::<Option<String>>("", "device_config")?
        .map(|value| serde_json::from_str(&value))
        .transpose()?
        .unwrap_or(Value::Null);
    let driver_id = row.try_get::<i32>("", "driver_id")?;
    let registered = db.query_one(statement(
        "SELECT checksum,driver_type,version,boot_contract,sdk_version,os_type,os_arch,size FROM driver WHERE id=?",
        vec![driver_id.into()],
    )).await?.ok_or_else(|| invalid("physical route has no registered driver artifact"))?;
    let artifact = DriverArtifactIdentity::from_query_result(&registered, "")?;
    artifact
        .validate()
        .map_err(|error| invalid(&error.to_string()))?;
    let value = json!({"driverId":driver_id,"artifact":artifact,"channel":channel,"device":device});
    Ok(hex::encode(Sha256::digest(
        canonical_json(&value, limits.max_bytes, limits.max_depth, limits.max_nodes)?.as_bytes(),
    )))
}

fn authority_from_row(row: QueryResult) -> Result<ControlAuthority, ControlError> {
    Ok(ControlAuthority {
        authority_id: row.try_get::<String>("", "authority_id")?.parse()?,
        label: row.try_get("", "label")?,
        state: row.try_get("", "state")?,
        revision: positive(row.try_get("", "revision")?)?,
        created_at: row.try_get("", "created_at")?,
        updated_at: row.try_get("", "updated_at")?,
    })
}

fn route_from_row(row: QueryResult) -> Result<ControlRouteBinding, ControlError> {
    Ok(ControlRouteBinding {
        authority_id: row.try_get::<String>("", "authority_id")?.parse()?,
        device_id: row.try_get("", "device_id")?,
        channel_id: row.try_get("", "channel_id")?,
        revision: positive(row.try_get("", "revision")?)?,
        authority_revision: row
            .try_get::<Option<i64>>("", "authority_revision")?
            .map(positive)
            .transpose()?,
        state: row.try_get("", "state")?,
        route_snapshot: serde_json::from_str(&row.try_get::<String>("", "route_snapshot")?)?,
        configuration_fingerprint: row.try_get("", "configuration_fingerprint")?,
        verified_by: row.try_get("", "verified_by")?,
        verified_at: row.try_get("", "verified_at")?,
        verification_evidence: row
            .try_get::<Option<String>>("", "verification_evidence")?
            .map(|value| serde_json::from_str(&value))
            .transpose()?,
        updated_at: row.try_get("", "updated_at")?,
    })
}
