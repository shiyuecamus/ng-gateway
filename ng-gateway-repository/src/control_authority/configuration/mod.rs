//! The original configuration writer fence, complete route snapshots and audit changes.

use super::{fingerprint, read::decode::Receiving, ControlAuthorityRepository, JsonLimits};
use crate::{
    control_operation::{
        invalid, native::AuditArguments, uuid, validate_limits, validate_text, ControlError,
    },
    native_text::{self, TextError},
};
use chrono::Utc;
use ng_gateway_domain::{
    domain::control::{
        ControlAuthorityEvent, ControlCapacity, ControlRouteBinding, ControlVerificationState,
    },
    json_copy::{self, Source},
};
use ng_gateway_models::{control::binding::PhysicalAuthorityId, identity::DeviceId};
use ng_gateway_runtime::{
    admission::{ByteLease, DataLease},
    allocation::{Buffer, Shared},
};
use sea_orm::{DatabaseTransaction, DbErr, QueryResult};
use std::{collections::BTreeSet, mem::size_of, ops::Deref};

/// Complete route snapshots keep their variable data and physical array until the last owner.
/// This is a configuration result, not an authorization or writer-lock capability.
pub struct ConfigurationRoutes {
    /// Native route values and actual admitted array capacity retire before payload credit.
    routes: Buffer<ControlRouteBinding>,
    /// Strings and JSON graphs belong to this independent original-domain result.
    backing: ByteLease,
}
impl ConfigurationRoutes {
    /// Begin one concrete received collection without reserving unused payload capacity.
    fn new(receiving: &Shared<DataLease>) -> Self {
        Self {
            routes: Buffer::default(),
            backing: ByteLease::new(receiving.budget().clone()),
        }
    }
    /// Decode every original route field in its native first-error order.
    fn receive(
        &mut self,
        row: &QueryResult,
        receiving: &Shared<DataLease>,
    ) -> Result<ControlRouteBinding, ControlError> {
        if !self.backing.is_admitted_by(receiving.budget()) {
            return Err(ControlError::ReceivingCapacity);
        }
        Receiving::new(&mut self.backing, receiving).route(row)
    }
    /// Publish a decoded route only after its original occupancy check has completed.
    fn push(&mut self, route: ControlRouteBinding) -> Result<(), ControlError> {
        if self.routes.len() == self.routes.capacity() {
            let capacity = self
                .routes
                .capacity()
                .checked_mul(2)
                .map(|n| n.max(4))
                .ok_or(ControlError::ReceivingCapacity)?;
            self.routes
                .try_grow_capacity(self.backing.budget(), capacity)
                .map_err(|_| ControlError::ReceivingCapacity)?;
        }
        self.routes
            .try_push_with(|| route)
            .map_err(|_| ControlError::ReceivingCapacity)
    }
}
impl Deref for ConfigurationRoutes {
    type Target = [ControlRouteBinding];
    fn deref(&self) -> &Self::Target {
        &self.routes
    }
}

/// Deduplication retains the original logarithmic tree lookup and first-encounter order.
/// Business UUID payload is admitted per distinct key. Private standard-library nodes
/// remain count-bounded infrastructure; no exact private-allocation claim is made.
struct Authorities {
    /// Distinct Copy keys retain the original ordered tree behavior.
    keys: BTreeSet<PhysicalAuthorityId>,
    /// Key payload retires before its original-domain charge.
    backing: ByteLease,
}
impl Authorities {
    /// Keep key backing local to this guard, separate from its returned route collection.
    fn new(receiving: &Shared<DataLease>) -> Self {
        Self {
            keys: BTreeSet::new(),
            backing: ByteLease::new(receiving.budget().clone()),
        }
    }
    /// Admit each distinct Copy identifier before the original tree insertion.
    fn insert(&mut self, id: PhysicalAuthorityId) -> Result<bool, ControlError> {
        if self.keys.contains(&id) {
            return Ok(false);
        }
        if !self.backing.grow(size_of::<PhysicalAuthorityId>()) {
            return Err(ControlError::ReceivingCapacity);
        }
        Ok(self.keys.insert(id))
    }
}

impl ControlAuthorityRepository {
    /// Serialize topology changes with the original global writer fence and alias checks.
    pub(crate) async fn guard_configuration_channels(
        transaction: &DatabaseTransaction,
        channel_ids: &BTreeSet<i32>,
        receiving: &Shared<DataLease>,
    ) -> Result<ConfigurationRoutes, ControlError> {
        let locked = AuditArguments::new(receiving)?
            .execute(
                transaction,
                "UPDATE control_operation_capacity SET used_bytes=used_bytes WHERE singleton=1",
            )
            .await?;
        if locked != 1 {
            return Err(ControlError::AuditReservationExhausted);
        }
        let mut routes = ConfigurationRoutes::new(receiving);
        let mut authorities = Authorities::new(receiving);
        for id in channel_ids {
            let mut args = AuditArguments::new(receiving)?;
            args.int(*id)?;
            let rows = args.all(transaction,"SELECT * FROM control_authority_route_binding WHERE channel_id=? ORDER BY device_id").await?;
            for row in rows.iter() {
                let route = routes.receive(row, receiving)?;
                if authorities.insert(route.authority_id)? {
                    ensure_unoccupied(transaction, route.authority_id, receiving).await?;
                }
                routes.push(route)?;
            }
        }
        Ok(routes)
    }

    /// Preserve both writer-fence acquisitions and channel-order discovery for driver mutation.
    pub(crate) async fn guard_driver_mutation(
        transaction: &DatabaseTransaction,
        driver_id: i32,
        receiving: &Shared<DataLease>,
    ) -> Result<ConfigurationRoutes, ControlError> {
        Self::guard_configuration_channels(transaction, &BTreeSet::new(), receiving).await?;
        let mut args = AuditArguments::new(receiving)?;
        args.int(driver_id)?;
        let rows = args
            .all(
                transaction,
                "SELECT id FROM channel WHERE driver_id=? ORDER BY id",
            )
            .await?;
        // Only Copy channel payload is business data; private tree nodes are count-bounded.
        let mut identifiers = ByteLease::new(receiving.budget().clone());
        let mut ids = BTreeSet::new();
        for row in rows.iter() {
            let id: i32 = row.try_get("", "id")?;
            if !ids.contains(&id) {
                if !identifiers.grow(size_of::<i32>()) {
                    return Err(ControlError::ReceivingCapacity);
                }
                ids.insert(id);
            }
        }
        drop(rows);
        Self::guard_configuration_channels(transaction, &ids, receiving).await
    }

    /// Revoke only changed physical configurations, retaining original sequential CAS/audit order.
    pub(crate) async fn invalidate_changed_configuration_routes(
        transaction: &DatabaseTransaction,
        previous_routes: &[ControlRouteBinding],
        principal: &str,
        limits: &ControlCapacity,
        receiving: &Shared<DataLease>,
    ) -> Result<(), ControlError> {
        validate_limits(limits)?;
        validate_text(principal, 512, "engineering principal")?;
        for previous in previous_routes {
            let Some(route) =
                Self::read_route_transaction(transaction, previous.device_id, receiving).await?
            else {
                continue;
            };
            route.consume(|mut route| async move {
                if route.revision != previous.revision { return Err(ControlError::EngineeringConflict { expected:previous.revision.into(), actual:route.revision.into() }); }
                let fingerprint = fingerprint::configuration_fingerprint(transaction,route.channel_id,route.device_id,&JsonLimits::from(limits),receiving).await?;
                if fingerprint == route.configuration_fingerprint { return Ok(()); }
                ensure_unoccupied(transaction,route.authority_id,receiving).await?;
                route.revision = route.revision.checked_next().ok_or_else(super::revision_exhausted)?;
                route.state = ControlVerificationState::Unverified; route.authority_revision = None;
                route.configuration_fingerprint = fingerprint;
                route.verified_by = None; route.verified_at = None; route.verification_evidence = None; route.updated_at = Utc::now();
                json_copy::to_value(receiving,Source::Route(&route))?.consume(|received_snapshot| async {
                    let event = ControlAuthorityEvent { id:0, authority_id:route.authority_id, device_id:Some(route.device_id), kind:"routeProposed".into(), principal:receiving.format(format_args!("{principal}")).map_err(|_| ControlError::ReceivingCapacity)?, reason:"Topology changed the route configuration; explicit engineering verification is required".into(), snapshot:received_snapshot, evidence:None, recorded_at:route.updated_at };
                    super::append_event(transaction,event,limits,receiving).await
                }).await?;
                let mut args=AuditArguments::new(receiving)?;args.long(i64::from(route.revision))?;args.display(format_args!("{}",route.configuration_fingerprint))?;args.timestamp(route.updated_at)?;args.int(i32::from(route.device_id))?;args.long(i64::from(previous.revision))?;
                let changed=args.execute(transaction,"UPDATE control_authority_route_binding SET revision=?,state='unverified',authority_revision=NULL,configuration_fingerprint=?,verified_by=NULL,verified_at=NULL,verification_evidence=NULL,updated_at=? WHERE device_id=? AND revision=?").await?;
                if changed!=1 { return Err(invalid("route changed inside the configuration writer transaction")); }
                Ok(())
            }).await?;
        }
        Ok(())
    }

    /// Detach in the original writer only after the complete snapshot and audit are retained.
    pub(crate) async fn remove_routes(
        transaction: &DatabaseTransaction,
        device_ids: &[DeviceId],
        principal: &str,
        reason: &str,
        limits: &ControlCapacity,
        receiving: &Shared<DataLease>,
    ) -> Result<(), ControlError> {
        validate_limits(limits)?;
        validate_text(principal, 512, "engineering principal")?;
        super::validate_reason(reason, limits)?;
        for id in device_ids {
            let Some(binding) = Self::read_route_transaction(transaction, *id, receiving).await?
            else {
                continue;
            };
            binding
                .consume(|binding| async move {
                    ensure_unoccupied(transaction, binding.authority_id, receiving).await?;
                    json_copy::to_value(receiving, Source::Route(&binding))?
                        .consume(|received_snapshot| async {
                            let event = ControlAuthorityEvent {
                                id: 0,
                                authority_id: binding.authority_id,
                                device_id: Some(binding.device_id),
                                kind: "routeRemoved".into(),
                                principal: receiving
                                    .format(format_args!("{principal}"))
                                    .map_err(|_| ControlError::ReceivingCapacity)?,
                                reason: receiving
                                    .format(format_args!("{}", reason.trim()))
                                    .map_err(|_| ControlError::ReceivingCapacity)?,
                                snapshot: received_snapshot,
                                evidence: None,
                                recorded_at: Utc::now(),
                            };
                            super::append_event(transaction, event, limits, receiving).await
                        })
                        .await?;
                    let mut args = AuditArguments::new(receiving)?;
                    args.int(i32::from(*id))?;
                    args.execute(
                        transaction,
                        "DELETE FROM control_authority_route_binding WHERE device_id=?",
                    )
                    .await?;
                    Ok::<(), ControlError>(())
                })
                .await?;
        }
        Ok(())
    }
}

/// Preserve the exact occupancy SELECT and stored UUID verdict on this locked writer.
pub(in crate::control_authority) async fn ensure_unoccupied(
    transaction: &DatabaseTransaction,
    id: PhysicalAuthorityId,
    receiving: &Shared<DataLease>,
) -> Result<(), ControlError> {
    let mut args = AuditArguments::new(receiving)?;
    args.display(format_args!("{id}"))?;
    if let Some(row) = args
        .one(
            transaction,
            "SELECT operation_id FROM control_operation_occupancy WHERE authority_id=? LIMIT 1",
        )
        .await?
    {
        let text = native_text::text(&row, "operation_id")
            .map_err(|error| match error {
                TextError::Database(error) => ControlError::Database(error),
                _ => ControlError::ReceivingCapacity,
            })?
            .ok_or_else(|| {
                match receiving.format(format_args!(
                    "A null value was encountered while decoding {:?}",
                    "operation_id"
                )) {
                    Ok(text) => ControlError::Database(DbErr::Type(text)),
                    Err(_) => ControlError::ReceivingCapacity,
                }
            })?;
        return Err(ControlError::AuthorityFrozen {
            authority_id: id,
            operation_id: uuid(text)?,
        });
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../../tests/unit/control_authority/configuration.rs"]
mod tests;
