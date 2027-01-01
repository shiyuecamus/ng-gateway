//! Original writer-transaction registration with independent data and native owners.

use super::{
    append, begin_write,
    broker::{Delivery, Outcome},
    encoded_size,
    feedback::Conditions,
    history::{decode::Receiving, typed::BindingReceiving},
    integer, invalid,
    journal::Journal,
    native::AuditArguments,
    nonnegative, snapshot, uuid, ControlError, FingerprintWriter, JsonLimits, RegistrationOutcome,
    SqliteControlOperations, StoredOperation, WriteClass, WriteCommand, WriteCommit,
};
use crate::{
    control_authority::ControlAuthorityRepository,
    native_text::{self, TextError},
};
use chrono::Utc;
use ng_gateway_domain::domain::control::{
    intent::Structure,
    maximum_control_events,
    target::{Format, RegisteredTarget, UserAuthorization},
    ControlCapacity, ControlOperation, ControlRegistration, ControlTransition,
};
use ng_gateway_models::{
    control::{
        binding::{ControlFootprint, PhysicalAuthorityId},
        state::ControlOperationState,
    },
    identity::OperationId,
};
use ng_gateway_runtime::{
    admission::{ByteLease, DataLease},
    allocation::{BackingOwner, Shared},
};
use sea_orm::{DatabaseConnection, DatabaseTransaction, DbErr, QueryResult};
use std::{mem, sync::Arc};

impl SqliteControlOperations {
    /// Schedule authenticated registration under its original input and receiving owners.
    pub async fn register(
        &self,
        registration: Shared<ControlRegistration>,
        limits: &ControlCapacity,
        receiving: &Shared<DataLease>,
    ) -> Result<RegistrationOutcome, ControlError> {
        let bytes = registration
            .principal
            .capacity()
            .saturating_add(registration.scope.capacity())
            .saturating_add(registration.idempotency_key.backing());
        let mut admission = Self::write_admission(WriteClass::Control, bytes);
        let delivery = registration
            .broker
            .as_deref()
            .map(|input| Delivery::prepare(&self.writer, input))
            .transpose()?;
        if let Some(source) = &delivery {
            source.check_caller(&registration.principal, &registration.scope)?;
            admission.charge_bytes(source.backing())?;
            admission.work = admission
                .work
                .checked_add(5)
                .ok_or(ControlError::CapacityExhausted)?;
            self.reclaim_deliveries(source, false).await?;
        }
        let work = self.writer.application_work_limit();
        admission.charge_bytes(registration.client_request.backing())?;
        let mut structure = Structure::default();
        if !structure.observe(
            registration.client_request.text().as_bytes(),
            limits.max_json_depth,
            limits.max_json_nodes,
        ) {
            return Err(invalid("control JSON exceeds depth or node-work budget"));
        }
        admission.work = admission
            .work
            .checked_add(structure.nodes())
            .filter(|n| *n <= work)
            .ok_or(ControlError::CapacityExhausted)?;
        let target = RegisteredTarget {
            format: Format::Resolved,
            resolution: Arc::clone(&registration.target_snapshot),
            user_authorization: registration
                .session
                .map(UserAuthorization::try_from)
                .transpose()
                .map_err(|_| invalid("invalid registration credential"))?,
        };
        let (target_text, nodes) =
            snapshot::encode(&target, &JsonLimits::from(limits), receiving.budget())?;
        admission.charge_bytes(
            target
                .resolution
                .backing()
                .ok_or(ControlError::ReceivingCapacity)?,
        )?;
        admission.charge_bytes(target_text.capacity())?;
        admission.work = admission
            .work
            .checked_add(nodes)
            .filter(|total| *total <= work)
            .ok_or(ControlError::CapacityExhausted)?;
        admission.charge_bytes(
            registration
                .binding
                .footprints
                .capacity()
                .checked_mul(mem::size_of::<ControlFootprint>())
                .ok_or(ControlError::CapacityExhausted)?,
        )?;
        for footprint in &registration.binding.footprints {
            admission.work = admission
                .work
                .checked_add(1)
                .filter(|next| *next <= work)
                .ok_or(ControlError::CapacityExhausted)?;
            match footprint {
                ControlFootprint::Object { space, key } => {
                    admission.charge_bytes(space.capacity())?;
                    admission.charge_bytes(key.capacity())?;
                }
                ControlFootprint::Range { space, .. } => {
                    admission.charge_bytes(space.capacity())?
                }
                ControlFootprint::WholeAuthority => {}
            }
        }
        self.writer
            .submit(admission, || {
                Ok(Register {
                    delivery,
                    registration,
                    target,
                    target_text,
                    limits: *limits,
                    receiving: receiving.clone(),
                })
            })
            .await
    }

    /// Decode the original complete row before returning or comparing any projected field.
    fn receive_registration_row(
        row: QueryResult,
        receiving: &Shared<DataLease>,
    ) -> Result<BackingOwner<ControlOperation, ByteLease>, ControlError> {
        let mut output = ByteLease::new(receiving.budget().clone());
        let operation = Receiving::new(&mut output, receiving).operation(&row)?;
        drop(row);
        Ok(BackingOwner::new(operation, output))
    }

    /// Keep the exact original by-ID SELECT on this writer, including all stored limit checks.
    async fn registration_operation(
        transaction: &DatabaseTransaction,
        id: OperationId,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<BackingOwner<ControlOperation, ByteLease>>, ControlError> {
        let mut arguments = AuditArguments::new(receiving)?;
        arguments.display(format_args!("{id}"))?;
        arguments
            .one(
                transaction,
                "SELECT * FROM control_operation WHERE operation_id=?",
            )
            .await?
            .map(|row| Self::receive_registration_row(row, receiving))
            .transpose()
    }
}

impl AuditArguments {
    /// Bind the original operation and immutable grant witness, with native ownership before every copy.
    pub(super) fn registration(
        stored: &StoredOperation,
        target_snapshot: BackingOwner<String, ByteLease>,
        limits: &ControlCapacity,
        retained_bytes: u64,
        receiving: &Shared<DataLease>,
    ) -> Result<Self, ControlError> {
        let operation = &stored.operation;
        let max_events = stored.max_events;
        let remaining_bytes = stored.remaining_bytes;
        let mut args = AuditArguments::new(receiving)?;
        args.display(format_args!("{}", operation.operation_id))?;
        args.text(&operation.principal)?;
        args.text(&operation.scope)?;
        args.text(operation.idempotency_key.as_ref())?;
        args.text(operation.client_request.text())?;
        args.display(format_args!("{}", operation.fingerprint))?;
        args.retained(target_snapshot)?;
        args.nullable_long(
            operation
                .target_snapshot
                .user_authorization
                .map(|proof| i64::from(proof.credential_generation)),
        )?;
        args.int(operation.channel_id.into())?;
        args.int(operation.device_id.into())?;
        args.display(format_args!("{}", operation.binding.authority_id))?;
        args.long(operation.authority_binding_revision.into())?;
        args.binding(&operation.binding, limits.max_binding_bytes)?;
        args.long(limits.max_footprints as i64)?;
        args.long(integer(limits.max_binding_bytes)?)?;
        args.long(operation.configuration_revision.into())?;
        args.int(i32::from(operation.binding.requires_termination))?;
        args.int(i32::from(operation.binding.requires_release))?;
        args.timestamp(operation.deadline)?;
        args.display(format_args!("{}", operation.state))?;
        args.nullable_text(None)?;
        args.int(0)?;
        args.int(0)?;
        args.long(integer(max_events)?)?;
        args.long(integer(limits.max_event_bytes)?)?;
        args.long(limits.max_json_depth as i64)?;
        args.long(limits.max_json_nodes as i64)?;
        args.long(integer(limits.max_request_bytes)?)?;
        args.long(integer(retained_bytes)?)?;
        args.long(integer(remaining_bytes)?)?;
        args.timestamp(operation.created_at)?;
        args.timestamp(operation.updated_at)?;
        Ok(args)
    }
}

/// Borrow the original footprint without constructing duplicate String columns.
struct FootprintColumns<'a> {
    /// Original native discriminator.
    kind: &'static str,
    /// Original optional coordinate space.
    space: Option<&'a str>,
    /// Original optional object address.
    key: Option<&'a str>,
    /// Original optional signed half-open start.
    start: Option<i64>,
    /// Original optional signed half-open end.
    end: Option<i64>,
}
impl<'a> From<&'a ControlFootprint> for FootprintColumns<'a> {
    fn from(value: &'a ControlFootprint) -> Self {
        match value {
            ControlFootprint::Object { space, key } => Self {
                kind: "object",
                space: Some(space),
                key: Some(key),
                start: None,
                end: None,
            },
            ControlFootprint::Range {
                space,
                start,
                end_exclusive,
            } => Self {
                kind: "range",
                space: Some(space),
                key: None,
                start: Some(*start as i64),
                end: Some(*end_exclusive as i64),
            },
            ControlFootprint::WholeAuthority => Self {
                kind: "wholeAuthority",
                space: None,
                key: None,
                start: None,
                end: None,
            },
        }
    }
}
impl FootprintColumns<'_> {
    /// Preserve all original exclusion predicates and parameter positions on this writer.
    async fn conflict(
        &self,
        transaction: &DatabaseTransaction,
        authority: PhysicalAuthorityId,
        receiving: &Shared<DataLease>,
    ) -> Result<Option<OperationId>, ControlError> {
        let mut args = AuditArguments::new(receiving)?;
        args.display(format_args!("{authority}"))?;
        args.text(self.kind)?;
        args.nullable_text(self.space)?;
        args.text(self.kind)?;
        args.nullable_text(self.key)?;
        args.text(self.kind)?;
        args.nullable_long(self.end)?;
        args.nullable_long(self.start)?;
        let row = args.one(transaction,
            "SELECT operation_id FROM control_operation_occupancy WHERE authority_id=? AND (kind='wholeAuthority' OR ?='wholeAuthority' OR (space=? AND ((kind='object' AND ?='object' AND object_key=?) OR (kind='range' AND ?='range' AND range_start<? AND ?<range_end)))) LIMIT 1"
        ).await?;
        row.map(|row| {
            let text = native_text::text(&row, "operation_id")
                .map_err(|error| match error {
                    TextError::Database(error) => ControlError::Database(error),
                    TextError::Capacity => ControlError::ReceivingCapacity,
                })?
                .ok_or_else(|| {
                    ControlError::Database(DbErr::Type(
                        "A null value was encountered while decoding \"operation_id\"".into(),
                    ))
                })?;
            uuid(text)
        })
        .transpose()
    }

    /// Insert claim before occupancy with the original two distinct native completions.
    async fn insert(
        &self,
        transaction: &DatabaseTransaction,
        operation: &ControlOperation,
        ordinal: usize,
        receiving: &Shared<DataLease>,
    ) -> Result<(), ControlError> {
        let mut args = AuditArguments::new(receiving)?;
        args.display(format_args!("{}", operation.operation_id))?;
        args.int(ordinal as i32)?;
        args.display(format_args!("{}", operation.binding.authority_id))?;
        args.text(self.kind)?;
        args.nullable_text(self.space)?;
        args.nullable_text(self.key)?;
        args.nullable_long(self.start)?;
        args.nullable_long(self.end)?;
        args.execute(transaction,
            "INSERT INTO control_operation_claim(operation_id,ordinal,authority_id,kind,space,object_key,range_start,range_end) VALUES(?,?,?,?,?,?,?,?)"
        ).await?;
        let mut args = AuditArguments::new(receiving)?;
        args.display(format_args!("{}", operation.operation_id))?;
        args.int(ordinal as i32)?;
        args.display(format_args!("{}", operation.binding.authority_id))?;
        args.int(operation.channel_id.into())?;
        args.int(operation.device_id.into())?;
        args.text(self.kind)?;
        args.nullable_text(self.space)?;
        args.nullable_text(self.key)?;
        args.nullable_long(self.start)?;
        args.nullable_long(self.end)?;
        args.execute(transaction,
            "INSERT INTO control_operation_occupancy(operation_id,ordinal,authority_id,channel_id,device_id,kind,space,object_key,range_start,range_end) VALUES(?,?,?,?,?,?,?,?,?,?)"
        ).await?;
        Ok(())
    }
}

/// The already authenticated registration stays owned until its SQLite transaction resolves.
struct Register {
    delivery: Option<Delivery>,
    target: RegisteredTarget,
    target_text: BackingOwner<String, ByteLease>,
    registration: Shared<ControlRegistration>,
    limits: ControlCapacity,
    receiving: Shared<DataLease>,
}

#[async_trait::async_trait]
impl WriteCommand for Register {
    type Output = RegistrationOutcome;
    type Error = ControlError;
    async fn execute(
        self,
        db: &DatabaseConnection,
        commit: WriteCommit,
    ) -> Result<Self::Output, Self::Error> {
        let registration = &*self.registration;
        let limits = &self.limits;
        let receiving = &self.receiving;
        let fingerprint = FingerprintWriter::intent(
            &registration.principal,
            &registration.scope,
            &registration.idempotency_key,
            &registration.client_request,
            limits,
            receiving,
        )?;
        let transaction = begin_write(db).await?;
        let result: Result<_, ControlError> = async {
        let mut arguments = AuditArguments::new(receiving)?;
        arguments.text(&registration.principal)?;
        arguments.text(&registration.scope)?;
        arguments.text(registration.idempotency_key.as_ref())?;
        let existing = arguments.one(&transaction,
            "SELECT * FROM control_operation WHERE principal=? AND scope=? AND idempotency_key=?").await?;
        if let Some(row) = existing {
            let existing = SqliteControlOperations::receive_registration_row(row, receiving)?;
            if existing.fingerprint != fingerprint {
                return Err(ControlError::IdempotencyConflict);
            }
            if registration.operation_id != existing.operation_id
                && SqliteControlOperations::registration_operation(
                    &transaction,
                    registration.operation_id,
                    receiving,
                )
                .await?
                .is_some()
            {
                return Err(ControlError::OperationIdConflict(registration.operation_id));
            }

            if let Some(source) = &self.delivery {
                source.record(&transaction, Outcome::Operation(existing.operation_id)).await?;
            }
            return Ok(RegistrationOutcome::Existing(existing));
        }
        if let Some(source)=&self.delivery{
            source.require_new_intent(&transaction,&registration.idempotency_key).await?;
        }
        if SqliteControlOperations::registration_operation(
            &transaction,
            registration.operation_id,
            receiving,
        )
        .await?
        .is_some()
        {
            return Err(ControlError::OperationIdConflict(registration.operation_id));
        }
        registration.target_snapshot.validate(registration.channel_id, registration.device_id, &registration.binding)
            .map_err(|_| invalid("registered control differs from its resolved target"))?;
        let now = Utc::now();
        if registration.deadline <= now {
            return Err(invalid("new operation deadline has already expired"));
        }
        if let Some(session) = registration.session {
            let principal = receiving
                .budget()
                .format(format_args!("user:{}", session.user_id))
                .map_err(|_| ControlError::ReceivingCapacity)?;
            if registration.principal != *principal {
                return Err(invalid(
                    "registration session differs from control principal",
                ));
            }
            drop(principal);
            let mut arguments = AuditArguments::new(receiving)?;
            arguments.display(format_args!("{}", session.session_id))?;
            arguments.int(session.user_id)?;
            arguments.long(session.credential_generation)?;
            let valid = arguments.one(&transaction,
                "SELECT 1 AS valid FROM auth_session s JOIN auth_user_state a ON a.user_id=s.user_id JOIN user u ON u.id=s.user_id WHERE s.session_id=? AND s.user_id=? AND s.credential_generation=? AND a.generation=s.credential_generation AND a.bootstrap_required=0 AND u.status=0 AND s.revoked_at IS NULL AND s.expires_at>unixepoch()"
            ).await?.is_some();
            if !valid {
                return Err(invalid(
                    "login session expired or was revoked before control registration",
                ));
            }
        } else if !registration.principal.starts_with("app:") {
            return Err(invalid("new human controls require an authenticated login session"));
        }
        let target_snapshot = self.target_text;
        if registration.client_request.text().len()
            .checked_add(target_snapshot.len())
            .is_none_or(|size| size as u64 > limits.max_request_bytes)
        {
            return Err(invalid(
                "client request and resolved target exceed the combined request byte limit",
            ));
        }
        let binding_limit = usize::try_from(limits.max_binding_bytes)
            .map_err(|_| invalid("binding byte limit exceeds this platform"))?;
        let mut binding_credit = ByteLease::new(receiving.budget().clone());
        let mut binding = BindingReceiving::copy(
            &registration.binding,
            limits.max_footprints,
            binding_limit,
            receiving,
        )?
        .normalize(limits.max_footprints, binding_limit, &mut binding_credit)?;
        ControlAuthorityRepository::validate_for_operation(
            &transaction,
            registration.channel_id,
            registration.device_id,
            (&binding).into(),
            registration.authority_binding_revision,
            &JsonLimits::from(limits),
            receiving,
        )
        .await?;
        for index in 0..binding.footprints.len() {
            if let Some(operation_id) = FootprintColumns::from(&binding.footprints[index])
                .conflict(&transaction, binding.authority_id, receiving)
                .await?
            {
                let authority_id = binding.authority_id;
                let footprint = binding.footprints.swap_remove(index);
                let bytes = match &footprint {
                    ControlFootprint::Object { space, key } => {
                        space.capacity().checked_add(key.capacity())
                    }
                    ControlFootprint::Range { space, .. } => Some(space.capacity()),
                    ControlFootprint::WholeAuthority => Some(0),
                }
                .ok_or(ControlError::ReceivingCapacity)?;
                drop(binding);
                if !binding_credit.shrink_to(bytes) || receiving.merge(&mut binding_credit).is_err()
                {
                    drop(footprint);
                    return Err(ControlError::ReceivingCapacity);
                }
                return Err(ControlError::TargetBusy {
                    authority_id,
                    footprint,
                    operation_id,
                });
            }
        }
        let original = receiving.budget();
        let storage = Shared::try_new(original, || {
            DataLease::from(ByteLease::new(original.clone()))
        })
        .map_err(|_| ControlError::ReceivingCapacity)?;
        storage.grow(self.target.resolution.backing().ok_or(ControlError::ReceivingCapacity)?).map_err(|_| ControlError::ReceivingCapacity)?;
        storage.grow(registration.client_request.backing().saturating_add(registration.idempotency_key.backing())).map_err(|_| ControlError::ReceivingCapacity)?;
        let operation = ControlOperation {
            operation_id: registration.operation_id,
            principal: storage
                .format(format_args!("{}", registration.principal))
                .map_err(|_| ControlError::ReceivingCapacity)?,
            scope: storage
                .format(format_args!("{}", registration.scope))
                .map_err(|_| ControlError::ReceivingCapacity)?,
            idempotency_key: registration.idempotency_key.clone(),
            client_request: registration.client_request.clone(),
            fingerprint,
            completion_fingerprint: None,
            cancellation: None,
            target_snapshot: self.target,
            channel_id: registration.channel_id,
            device_id: registration.device_id,
            authority_binding_revision: registration.authority_binding_revision,
            binding,
            configuration_revision: registration.configuration_revision,
            deadline: registration.deadline,
            state: ControlOperationState::Registered,
            phase: None,
            phase_mask: 0,
            event_count: 0,
            created_at: now,
            updated_at: now,
        };
        let feedback=Conditions::resolve(&transaction,&operation,receiving).await?;
        let retained_bytes=encoded_size(&operation,limits.max_bytes)?.checked_add(feedback.retained())
            .ok_or(ControlError::CapacityExhausted)?;
        let max_events = u64::try_from(
            maximum_control_events(
                operation.binding.requires_termination,
                operation.binding.requires_release,
            )
            .ok_or_else(|| invalid("control phase graph is cyclic"))?,
        )
        .map_err(|_| invalid("control event bound exceeds u64"))?;
        let remaining_bytes = max_events
            .checked_mul(limits.max_event_bytes)
            .ok_or(ControlError::CapacityExhausted)?;
        let allocation = retained_bytes
            .checked_add(remaining_bytes)
            .ok_or(ControlError::CapacityExhausted)?;
        let capacity = AuditArguments::new(receiving)?.one(&transaction,
            "SELECT used_operations,used_bytes FROM control_operation_capacity WHERE singleton=1"
        ).await?.ok_or_else(|| invalid("durable capacity row is missing"))?;
        let count = nonnegative(capacity.try_get("", "used_operations")?)?;
        let bytes = nonnegative(capacity.try_get("", "used_bytes")?)?;
        if count >= limits.max_operations
            || bytes
                .checked_add(allocation)
                .is_none_or(|total| total > limits.max_bytes)
        {
            return Err(ControlError::CapacityExhausted);
        }
        let stored = StoredOperation {
            operation,
            max_events,
            max_event_bytes: limits.max_event_bytes,
            remaining_bytes,
            max_json_depth: limits.max_json_depth,
            max_json_nodes: limits.max_json_nodes,
            max_request_bytes: limits.max_request_bytes,
        };
        let arguments = AuditArguments::registration(
            &stored,
            target_snapshot,
            limits,
            retained_bytes,
            receiving,
        )?;
        arguments.execute(&transaction, "INSERT INTO control_operation(operation_id,principal,scope,idempotency_key,client_request,fingerprint,target_snapshot,credential_generation,channel_id,device_id,authority_id,authority_binding_revision,binding_json,max_footprints,max_binding_bytes,configuration_revision,requires_termination,requires_release,deadline,state,phase,phase_mask,event_count,max_events,max_event_bytes,max_json_depth,max_json_nodes,max_request_bytes,retained_bytes,remaining_bytes,created_at,updated_at) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)").await?;
        let feedback = feedback.register(&transaction,stored.operation.operation_id).await?;
        for (ordinal, footprint) in stored.operation.binding.footprints.iter().enumerate() {
            FootprintColumns::from(footprint)
                .insert(&transaction, &stored.operation, ordinal, receiving)
                .await?;
        }
        append(
            &transaction,
            &Journal::from(&stored),
            ControlTransition {
                state: ControlOperationState::Registered,
                reason: "Authenticated control request registered".into(),
                evidence: None,
            },
            None,
            None,
            now,
            receiving,
        )
        .await?;
        let operation = SqliteControlOperations::registration_operation(
            &transaction,
            stored.operation.operation_id,
            receiving,
        )
        .await?
        .ok_or(ControlError::Missing(stored.operation.operation_id))?;

        if let Some(source) = &self.delivery {
            // A refusal, expired source or quota loss must roll back the initial
            // operation, occupancy, feedback rows and all transport evidence.
            if !registration.broker.as_ref().is_some_and(|input| input.timely(Utc::now())) {
                return Err(invalid("expired control delivery"));
            }
            source.record(&transaction, Outcome::Operation(operation.operation_id)).await?;
        }
        drop(stored);
        drop(storage);
        Ok(RegistrationOutcome::Created {operation,feedback})
        }.await;
        commit.conclude(transaction, result).await
    }
}
