use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseTransaction, DbErr, Statement};

pub(super) async fn create(db: &DatabaseTransaction) -> Result<(), DbErr> {
    for sql in STATEMENTS {
        db.execute_raw(Statement::from_string(DatabaseBackend::Sqlite, *sql))
            .await?;
    }
    Ok(())
}

const STATEMENTS: &[&str] = &[
    r#"CREATE TABLE control_authority (
        authority_id TEXT PRIMARY KEY NOT NULL CHECK(length(authority_id)=36),
        label TEXT NOT NULL CHECK(length(trim(label))>0 AND length(CAST(label AS BLOB))<=512),
        state TEXT NOT NULL CHECK(state IN ('unverified','verified')),
        revision INTEGER NOT NULL CHECK(typeof(revision)='integer' AND revision>0),
        created_at TEXT NOT NULL CHECK(julianday(created_at) IS NOT NULL),
        updated_at TEXT NOT NULL CHECK(julianday(updated_at) IS NOT NULL)
    )"#,
    r#"CREATE TABLE control_authority_event (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        authority_id TEXT NOT NULL REFERENCES control_authority(authority_id) ON DELETE RESTRICT,
        device_id INTEGER NULL,
        kind TEXT NOT NULL CHECK(kind IN ('authorityCreated','authorityVerified','authorityUnverified','routeProposed','routeVerified','routeRemoved')),
        principal TEXT NOT NULL CHECK(length(trim(principal))>0 AND length(CAST(principal AS BLOB))<=512),
        reason TEXT NOT NULL CHECK(length(trim(reason))>0),
        snapshot TEXT NOT NULL CHECK(json_valid(snapshot)),
        evidence TEXT NULL CHECK(evidence IS NULL OR json_valid(evidence)),
        recorded_at TEXT NOT NULL CHECK(julianday(recorded_at) IS NOT NULL),
        encoded_bytes INTEGER NOT NULL CHECK(typeof(encoded_bytes)='integer' AND encoded_bytes>0),
        CHECK(kind NOT IN ('authorityVerified','routeVerified') OR (evidence IS NOT NULL AND json_type(evidence)!='null'))
    )"#,
    r#"CREATE TABLE control_authority_route_binding (
        device_id INTEGER PRIMARY KEY NOT NULL REFERENCES device(id) ON DELETE RESTRICT,
        channel_id INTEGER NOT NULL REFERENCES channel(id) ON DELETE RESTRICT,
        authority_id TEXT NOT NULL REFERENCES control_authority(authority_id) ON DELETE RESTRICT,
        revision INTEGER NOT NULL CHECK(typeof(revision)='integer' AND revision>0),
        authority_revision INTEGER NULL CHECK(authority_revision IS NULL OR (typeof(authority_revision)='integer' AND authority_revision>0)),
        state TEXT NOT NULL CHECK(state IN ('unverified','verified')),
        route_snapshot TEXT NOT NULL CHECK(json_valid(route_snapshot) AND json_type(route_snapshot)='object'),
        configuration_fingerprint TEXT NOT NULL CHECK(length(configuration_fingerprint)=64 AND configuration_fingerprint NOT GLOB '*[^0-9a-f]*'),
        verified_by TEXT NULL,
        verified_at TEXT NULL,
        verification_evidence TEXT NULL CHECK(verification_evidence IS NULL OR json_valid(verification_evidence)),
        updated_at TEXT NOT NULL CHECK(julianday(updated_at) IS NOT NULL),
        CHECK((state='unverified' AND authority_revision IS NULL AND verified_by IS NULL AND verified_at IS NULL AND verification_evidence IS NULL)
            OR (state='verified' AND authority_revision IS NOT NULL AND verified_by IS NOT NULL AND verified_at IS NOT NULL AND length(trim(verified_by))>0 AND julianday(verified_at) IS NOT NULL
                AND verification_evidence IS NOT NULL AND json_type(verification_evidence)!='null'))
    )"#,
    "CREATE INDEX control_route_authority ON control_authority_route_binding(authority_id)",
    r#"CREATE TABLE control_operation_capacity (
        singleton INTEGER PRIMARY KEY CHECK(singleton=1),
        used_operations INTEGER NOT NULL CHECK(typeof(used_operations)='integer' AND used_operations>=0),
        used_bytes INTEGER NOT NULL CHECK(typeof(used_bytes)='integer' AND used_bytes>=0)
    )"#,
    "INSERT INTO control_operation_capacity VALUES(1,0,0)",
    r#"CREATE TABLE control_operation (
        operation_id TEXT PRIMARY KEY NOT NULL CHECK(length(operation_id)=36),
        principal TEXT NOT NULL CHECK(length(CAST(principal AS BLOB)) BETWEEN 1 AND 512),
        scope TEXT NOT NULL CHECK(length(CAST(scope AS BLOB)) BETWEEN 1 AND 256),
        idempotency_key TEXT NOT NULL CHECK(length(CAST(idempotency_key AS BLOB)) BETWEEN 1 AND 256),
        client_request TEXT NOT NULL CHECK(json_valid(client_request)),
        fingerprint TEXT NOT NULL CHECK(length(fingerprint)=64 AND fingerprint NOT GLOB '*[^0-9a-f]*'),
        completion_fingerprint TEXT NULL CHECK(completion_fingerprint IS NULL OR (length(completion_fingerprint)=64 AND completion_fingerprint NOT GLOB '*[^0-9a-f]*')),
        cancellation_json TEXT NULL CHECK(cancellation_json IS NULL OR (json_valid(cancellation_json) AND json_type(cancellation_json)='object' AND length(CAST(cancellation_json AS BLOB))<=max_event_bytes)),
        target_snapshot TEXT NOT NULL CHECK(json_valid(target_snapshot)),
        credential_generation INTEGER CHECK(credential_generation IS NULL OR (typeof(credential_generation)='integer' AND credential_generation>0)),
        channel_id INTEGER NOT NULL CHECK(typeof(channel_id)='integer' AND channel_id>0),
        device_id INTEGER NOT NULL CHECK(typeof(device_id)='integer' AND device_id>0),
        authority_id TEXT NOT NULL REFERENCES control_authority(authority_id) ON DELETE RESTRICT,
        authority_binding_revision INTEGER NOT NULL CHECK(typeof(authority_binding_revision)='integer' AND authority_binding_revision>0),
        binding_json TEXT NOT NULL CHECK(json_valid(binding_json) AND length(CAST(binding_json AS BLOB))<=max_binding_bytes),
        max_footprints INTEGER NOT NULL CHECK(typeof(max_footprints)='integer' AND max_footprints>0),
        max_binding_bytes INTEGER NOT NULL CHECK(typeof(max_binding_bytes)='integer' AND max_binding_bytes>0),
        configuration_revision INTEGER NOT NULL CHECK(typeof(configuration_revision)='integer' AND configuration_revision>0),
        requires_termination INTEGER NOT NULL CHECK(typeof(requires_termination)='integer' AND requires_termination IN (0,1)),
        requires_release INTEGER NOT NULL CHECK(typeof(requires_release)='integer' AND requires_release IN (0,1)),
        deadline TEXT NOT NULL CHECK(julianday(deadline) IS NOT NULL),
        state TEXT NOT NULL CHECK(state IN ('registered','dispatching','selected','releasePending','releasePendingLate','awaitingTermination','serviceAccepted','partialServiceAccepted','partialProtocolCompleted','protocolSucceeded','protocolRejected','failedBeforeDispatch','cancelled','expired','indeterminate','resolvedByOperator')),
        phase TEXT NULL CHECK(phase IS NULL OR phase IN ('parameterWrite','action','select','selectWithValue','operate','cancel')),
        phase_mask INTEGER NOT NULL CHECK(typeof(phase_mask)='integer' AND phase_mask IN (0,1,2,4,8,16,20,24,36,40,52,56)),
        event_count INTEGER NOT NULL CHECK(typeof(event_count)='integer' AND event_count>=0 AND event_count<=max_events),
        max_events INTEGER NOT NULL CHECK(typeof(max_events)='integer' AND max_events BETWEEN 1 AND 32),
        max_event_bytes INTEGER NOT NULL CHECK(typeof(max_event_bytes)='integer' AND max_event_bytes>0),
        max_json_depth INTEGER NOT NULL CHECK(typeof(max_json_depth)='integer' AND max_json_depth BETWEEN 1 AND 64),
        max_json_nodes INTEGER NOT NULL CHECK(typeof(max_json_nodes)='integer' AND max_json_nodes>0),
        max_request_bytes INTEGER NOT NULL CHECK(typeof(max_request_bytes)='integer' AND max_request_bytes>0),
        retained_bytes INTEGER NOT NULL CHECK(typeof(retained_bytes)='integer' AND retained_bytes>0),
        remaining_bytes INTEGER NOT NULL CHECK(typeof(remaining_bytes)='integer' AND remaining_bytes>=0),
        created_at TEXT NOT NULL CHECK(julianday(created_at) IS NOT NULL),
        created_at_key TEXT GENERATED ALWAYS AS (substr(created_at,1,19) || substr((CASE WHEN substr(created_at,20,1)='.' THEN substr(created_at,21,instr(substr(created_at,21),'+')-1) ELSE '' END) || '000000000',1,9)) VIRTUAL,
        updated_at TEXT NOT NULL CHECK(julianday(updated_at) IS NOT NULL),
        UNIQUE(principal,scope,idempotency_key),
        CHECK((credential_generation IS NULL AND principal GLOB 'app:*' AND json_extract(target_snapshot,'$.userAuthorization') IS NULL)
           OR (credential_generation IS NOT NULL AND principal IS 'user:'||json_extract(target_snapshot,'$.userAuthorization.userId')
               AND CAST(credential_generation AS TEXT) IS json_extract(target_snapshot,'$.userAuthorization.credentialGeneration'))),
        CHECK((phase IS NULL AND phase_mask=0) OR (phase IS NOT NULL AND phase_mask>0)),
        CHECK(state NOT IN ('dispatching','selected','releasePending','releasePendingLate','awaitingTermination') OR phase IS NOT NULL),
        CHECK(state!='registered' OR (phase IS NULL AND phase_mask=0)),
        CHECK(state NOT IN ('serviceAccepted','partialServiceAccepted') OR requires_termination=0),
        CHECK(state!='partialServiceAccepted' OR phase IN ('action','parameterWrite')),
        CHECK(state!='partialProtocolCompleted' OR (requires_termination=1 AND requires_release=0 AND phase IN ('action','operate'))),
        CHECK(json_extract(binding_json,'$.authorityId')=authority_id AND json_extract(binding_json,'$.requiresTermination')=requires_termination AND json_extract(binding_json,'$.requiresRelease')=requires_release),
        CHECK(json_array_length(binding_json,'$.footprints')>0 AND json_array_length(binding_json,'$.footprints')<=max_footprints)
    )"#,
    "CREATE UNIQUE INDEX control_cancellation_identity ON control_operation(json_extract(cancellation_json,'$.principal'),json_extract(cancellation_json,'$.idempotencyKey')) WHERE cancellation_json IS NOT NULL",
    r#"CREATE TABLE control_operation_claim (
        operation_id TEXT NOT NULL REFERENCES control_operation(operation_id) ON DELETE RESTRICT,
        ordinal INTEGER NOT NULL CHECK(typeof(ordinal)='integer' AND ordinal>=0),
        authority_id TEXT NOT NULL REFERENCES control_authority(authority_id) ON DELETE RESTRICT,
        kind TEXT NOT NULL CHECK(kind IN ('object','range','wholeAuthority')),
        space TEXT NULL,
        object_key TEXT NULL,
        range_start INTEGER NULL,
        range_end INTEGER NULL,
        PRIMARY KEY(operation_id,ordinal),
        CHECK((kind='wholeAuthority' AND space IS NULL AND object_key IS NULL AND range_start IS NULL AND range_end IS NULL)
            OR (kind='object' AND space IS NOT NULL AND object_key IS NOT NULL AND length(space)>0 AND length(object_key)>0 AND range_start IS NULL AND range_end IS NULL)
            OR (kind='range' AND space IS NOT NULL AND length(space)>0 AND object_key IS NULL AND typeof(range_start)='integer' AND typeof(range_end)='integer' AND range_start>=0 AND range_start<range_end))
    )"#,
    r#"CREATE TABLE control_operation_occupancy (
        operation_id TEXT NOT NULL,
        ordinal INTEGER NOT NULL,
        authority_id TEXT NOT NULL REFERENCES control_authority(authority_id) ON DELETE RESTRICT,
        channel_id INTEGER NOT NULL REFERENCES channel(id) ON DELETE RESTRICT,
        device_id INTEGER NOT NULL REFERENCES device(id) ON DELETE RESTRICT,
        kind TEXT NOT NULL,
        space TEXT NULL,
        object_key TEXT NULL,
        range_start INTEGER NULL,
        range_end INTEGER NULL,
        PRIMARY KEY(operation_id,ordinal),
        FOREIGN KEY(operation_id,ordinal) REFERENCES control_operation_claim(operation_id,ordinal) ON DELETE RESTRICT
    )"#,
    "CREATE INDEX control_occupancy_ranges ON control_operation_occupancy(authority_id,space,kind,range_start,range_end)",
    "CREATE UNIQUE INDEX control_occupancy_objects ON control_operation_occupancy(authority_id,space,object_key) WHERE kind='object'",
    "CREATE UNIQUE INDEX control_occupancy_whole ON control_operation_occupancy(authority_id) WHERE kind='wholeAuthority'",
    r#"CREATE TABLE control_operation_event (
        operation_id TEXT NOT NULL REFERENCES control_operation(operation_id) ON DELETE RESTRICT,
        sequence INTEGER NOT NULL CHECK(typeof(sequence)='integer' AND sequence>0),
        completion_fingerprint TEXT NULL CHECK(completion_fingerprint IS NULL OR (length(completion_fingerprint)=64 AND completion_fingerprint NOT GLOB '*[^0-9a-f]*')),
        cancellation_json TEXT NULL CHECK(cancellation_json IS NULL OR (json_valid(cancellation_json) AND json_type(cancellation_json)='object')),
        previous_state TEXT NULL,
        state TEXT NOT NULL,
        phase TEXT NULL,
        phase_mask INTEGER NOT NULL CHECK(typeof(phase_mask)='integer' AND phase_mask BETWEEN 0 AND 63),
        actor TEXT NULL CHECK(actor IS NULL OR length(CAST(actor AS BLOB)) BETWEEN 1 AND 512),
        reason TEXT NOT NULL CHECK(length(trim(reason))>0),
        evidence TEXT NULL CHECK(evidence IS NULL OR json_valid(evidence)),
        recorded_at TEXT NOT NULL CHECK(julianday(recorded_at) IS NOT NULL),
        encoded_bytes INTEGER NOT NULL CHECK(typeof(encoded_bytes)='integer' AND encoded_bytes>0),
        PRIMARY KEY(operation_id,sequence)
    )"#,
    "CREATE UNIQUE INDEX control_completion_once ON control_operation_event(operation_id) WHERE completion_fingerprint IS NOT NULL",
    "CREATE UNIQUE INDEX control_late_selection_once ON control_operation_event(operation_id) WHERE state='indeterminate' AND phase IN ('select','selectWithValue') AND json_type(evidence,'$.lateSelection') IS NOT NULL",
    "CREATE INDEX control_operation_channel_state ON control_operation(channel_id,state)",
    r#"CREATE TRIGGER control_driver_guard_update BEFORE UPDATE ON driver
        BEGIN
            SELECT CASE WHEN NEW.id!=OLD.id THEN RAISE(ABORT,'driver identity cannot be reassigned') END;
            SELECT CASE WHEN EXISTS(SELECT 1 FROM control_authority_route_binding r JOIN channel c ON c.id=r.channel_id
                JOIN control_operation_occupancy o ON o.authority_id=r.authority_id WHERE c.driver_id=OLD.id)
                THEN RAISE(ABORT,'unresolved physical control freezes driver artifacts') END;
        END"#,
    r#"CREATE TRIGGER control_driver_guard_delete BEFORE DELETE ON driver
        BEGIN
            SELECT CASE WHEN EXISTS(SELECT 1 FROM channel WHERE driver_id=OLD.id)
                THEN RAISE(ABORT,'configured channel prevents driver deletion') END;
            SELECT CASE WHEN EXISTS(SELECT 1 FROM control_authority_route_binding r JOIN channel c ON c.id=r.channel_id
                JOIN control_operation_occupancy o ON o.authority_id=r.authority_id WHERE c.driver_id=OLD.id)
                THEN RAISE(ABORT,'unresolved physical control freezes driver artifacts') END;
        END"#,
    r#"CREATE TRIGGER control_channel_driver_insert BEFORE INSERT ON channel
        BEGIN SELECT CASE WHEN NOT EXISTS(SELECT 1 FROM driver WHERE id=NEW.driver_id)
            THEN RAISE(ABORT,'channel requires an existing driver artifact') END; END"#,
    r#"CREATE TRIGGER control_channel_driver_update BEFORE UPDATE OF driver_id ON channel
        BEGIN SELECT CASE WHEN NOT EXISTS(SELECT 1 FROM driver WHERE id=NEW.driver_id)
            THEN RAISE(ABORT,'channel requires an existing driver artifact') END; END"#,
    r#"CREATE TRIGGER control_operation_no_delete BEFORE DELETE ON control_operation
        BEGIN SELECT RAISE(ABORT,'control operation identity and audit are permanent'); END"#,
    r#"CREATE TRIGGER control_event_no_update BEFORE UPDATE ON control_operation_event
        BEGIN SELECT RAISE(ABORT,'control event history is append only'); END"#,
    r#"CREATE TRIGGER control_event_no_delete BEFORE DELETE ON control_operation_event
        BEGIN SELECT RAISE(ABORT,'control event history is append only'); END"#,
    r#"CREATE TRIGGER control_capacity_no_delete BEFORE DELETE ON control_operation_capacity
        BEGIN SELECT RAISE(ABORT,'control capacity accounting is permanent'); END"#,
    r#"CREATE TRIGGER control_operation_initial BEFORE INSERT ON control_operation
        BEGIN SELECT CASE WHEN NEW.completion_fingerprint IS NOT NULL OR NEW.cancellation_json IS NOT NULL OR NEW.state!='registered' OR NEW.event_count!=0
            THEN RAISE(ABORT,'new control operation has no historical evidence') END; END"#,
    r#"CREATE TRIGGER control_operation_account_insert AFTER INSERT ON control_operation
        BEGIN UPDATE control_operation_capacity SET used_operations=used_operations+1,
            used_bytes=used_bytes+NEW.retained_bytes+NEW.remaining_bytes WHERE singleton=1; END"#,
    r#"CREATE TRIGGER control_operation_account_update AFTER UPDATE OF retained_bytes,remaining_bytes ON control_operation
        BEGIN UPDATE control_operation_capacity SET used_bytes=used_bytes+NEW.retained_bytes+NEW.remaining_bytes-OLD.retained_bytes-OLD.remaining_bytes WHERE singleton=1; END"#,
    r#"CREATE TRIGGER control_operation_guard_update BEFORE UPDATE ON control_operation
        BEGIN
            SELECT CASE WHEN NEW.operation_id IS NOT OLD.operation_id OR NEW.principal IS NOT OLD.principal
                OR NEW.scope IS NOT OLD.scope OR NEW.idempotency_key IS NOT OLD.idempotency_key
                OR NEW.client_request IS NOT OLD.client_request OR NEW.fingerprint IS NOT OLD.fingerprint
                OR NEW.credential_generation IS NOT OLD.credential_generation
                OR NEW.target_snapshot IS NOT OLD.target_snapshot OR NEW.channel_id IS NOT OLD.channel_id
                OR NEW.device_id IS NOT OLD.device_id OR NEW.authority_id IS NOT OLD.authority_id
                OR NEW.authority_binding_revision IS NOT OLD.authority_binding_revision OR NEW.binding_json IS NOT OLD.binding_json
                OR NEW.max_footprints IS NOT OLD.max_footprints OR NEW.max_binding_bytes IS NOT OLD.max_binding_bytes
                OR NEW.configuration_revision IS NOT OLD.configuration_revision
                OR NEW.requires_termination IS NOT OLD.requires_termination OR NEW.requires_release IS NOT OLD.requires_release OR NEW.deadline IS NOT OLD.deadline OR NEW.max_events IS NOT OLD.max_events
                OR NEW.max_event_bytes IS NOT OLD.max_event_bytes OR NEW.max_json_depth IS NOT OLD.max_json_depth
                OR NEW.max_json_nodes IS NOT OLD.max_json_nodes OR NEW.max_request_bytes IS NOT OLD.max_request_bytes OR NEW.created_at IS NOT OLD.created_at
                THEN RAISE(ABORT,'control operation identity is immutable') END;
            SELECT CASE WHEN OLD.cancellation_json IS NOT NULL AND NEW.cancellation_json IS NOT OLD.cancellation_json
                THEN RAISE(ABORT,'operator cancellation intent is immutable') END;
            SELECT CASE WHEN NEW.cancellation_json IS NOT OLD.cancellation_json AND NOT EXISTS(
                SELECT 1 FROM control_operation_event e WHERE e.operation_id=OLD.operation_id AND e.sequence=NEW.event_count
                AND e.cancellation_json=NEW.cancellation_json AND e.actor=OLD.principal)
                THEN RAISE(ABORT,'cancellation projection requires its authenticated audit event') END;
            SELECT CASE WHEN NEW.event_count != OLD.event_count+1 OR NOT EXISTS(
                SELECT 1 FROM control_operation_event e WHERE e.operation_id=OLD.operation_id
                AND e.sequence=NEW.event_count AND e.state=NEW.state AND e.phase IS NEW.phase
                AND e.phase_mask=NEW.phase_mask AND e.recorded_at=NEW.updated_at
                AND ((e.completion_fingerprint IS NULL AND NEW.completion_fingerprint IS OLD.completion_fingerprint)
                    OR (e.completion_fingerprint IS NOT NULL AND OLD.completion_fingerprint IS NULL AND NEW.completion_fingerprint=e.completion_fingerprint)))
                THEN RAISE(ABORT,'control state requires its appended audit event') END;
        END"#,
    r#"CREATE TRIGGER control_claim_no_update BEFORE UPDATE ON control_operation_claim
        BEGIN SELECT RAISE(ABORT,'historical control footprints are immutable'); END"#,
    r#"CREATE TRIGGER control_claim_no_delete BEFORE DELETE ON control_operation_claim
        BEGIN SELECT RAISE(ABORT,'historical control footprints are permanent'); END"#,
    r#"CREATE TRIGGER control_claim_guard_insert BEFORE INSERT ON control_operation_claim
        BEGIN SELECT CASE WHEN NOT EXISTS(SELECT 1 FROM control_operation o WHERE o.operation_id=NEW.operation_id
            AND o.state='registered' AND o.event_count=0 AND o.authority_id=NEW.authority_id
            AND ((SELECT COUNT(DISTINCT channel.driver_id) FROM control_authority_route_binding r JOIN channel ON channel.id=r.channel_id WHERE r.authority_id=o.authority_id)<=1
                OR (json_array_length(o.binding_json,'$.footprints')=1 AND json_extract(o.binding_json,'$.footprints[0].kind')='wholeAuthority'))
            AND NEW.ordinal<json_array_length(o.binding_json,'$.footprints')
            AND json_extract(o.binding_json,'$.footprints['||NEW.ordinal||'].kind')=NEW.kind
            AND json_extract(o.binding_json,'$.footprints['||NEW.ordinal||'].space') IS NEW.space
            AND json_extract(o.binding_json,'$.footprints['||NEW.ordinal||'].key') IS NEW.object_key
            AND CAST(json_extract(o.binding_json,'$.footprints['||NEW.ordinal||'].start') AS INTEGER) IS NEW.range_start
            AND CAST(json_extract(o.binding_json,'$.footprints['||NEW.ordinal||'].endExclusive') AS INTEGER) IS NEW.range_end)
            THEN RAISE(ABORT,'claim does not match immutable control binding') END; END"#,
    r#"CREATE TRIGGER control_occupancy_guard_insert BEFORE INSERT ON control_operation_occupancy
        BEGIN
            SELECT CASE WHEN NOT EXISTS(SELECT 1 FROM control_operation_claim c JOIN control_operation o USING(operation_id)
                WHERE c.operation_id=NEW.operation_id AND c.ordinal=NEW.ordinal AND c.authority_id=NEW.authority_id
                AND c.kind=NEW.kind AND c.space IS NEW.space AND c.object_key IS NEW.object_key
                AND c.range_start IS NEW.range_start AND c.range_end IS NEW.range_end
                AND o.channel_id=NEW.channel_id AND o.device_id=NEW.device_id AND o.state='registered' AND o.event_count=0)
                THEN RAISE(ABORT,'occupancy must match its registered historical claim') END;
            SELECT CASE WHEN EXISTS(SELECT 1 FROM control_operation_occupancy c WHERE c.authority_id=NEW.authority_id
                AND (c.kind='wholeAuthority' OR NEW.kind='wholeAuthority'
                    OR (c.space=NEW.space AND ((c.kind='object' AND NEW.kind='object' AND c.object_key=NEW.object_key)
                        OR (c.kind='range' AND NEW.kind='range' AND c.range_start<NEW.range_end AND NEW.range_start<c.range_end)))))
                THEN RAISE(ABORT,'physical control footprint overlaps unresolved operation') END;
        END"#,
    r#"CREATE TRIGGER control_occupancy_no_update BEFORE UPDATE ON control_operation_occupancy
        BEGIN SELECT RAISE(ABORT,'control occupancy cannot be reassigned'); END"#,
    r#"CREATE TRIGGER control_occupancy_guard_delete BEFORE DELETE ON control_operation_occupancy
        BEGIN SELECT CASE WHEN EXISTS(SELECT 1 FROM control_operation o WHERE o.operation_id=OLD.operation_id
            AND o.state IN ('registered','dispatching','selected','awaitingTermination','indeterminate'))
            THEN RAISE(ABORT,'unresolved control occupancy cannot be released') END; END"#,
    r#"CREATE TRIGGER control_event_guard BEFORE INSERT ON control_operation_event
        WHEN NEW.completion_fingerprint IS NULL AND NEW.cancellation_json IS NULL
        BEGIN
            SELECT CASE WHEN (NEW.state IN ('partialServiceAccepted','partialProtocolCompleted','selected','awaitingTermination','protocolSucceeded','protocolRejected')
                OR (NEW.state='cancelled' AND NEW.phase='cancel')
                OR (NEW.state='indeterminate' AND NEW.previous_state='registered'))
                AND (NEW.evidence IS NULL OR json_type(NEW.evidence)='null')
                THEN RAISE(ABORT,'protocol outcome requires retained evidence') END;
            SELECT CASE WHEN NOT EXISTS(SELECT 1 FROM control_operation o WHERE o.operation_id=NEW.operation_id
                AND NEW.sequence=o.event_count+1 AND NEW.sequence<=o.max_events
                AND NEW.encoded_bytes<=o.max_event_bytes AND NEW.encoded_bytes<=o.remaining_bytes-CASE WHEN o.completion_fingerprint IS NULL THEN o.max_event_bytes ELSE 0 END
                AND (NEW.state!='dispatching' OR (SELECT COUNT(DISTINCT channel.driver_id) FROM control_authority_route_binding r JOIN channel ON channel.id=r.channel_id WHERE r.authority_id=o.authority_id)<=1
                    OR (json_array_length(o.binding_json,'$.footprints')=1 AND json_extract(o.binding_json,'$.footprints[0].kind')='wholeAuthority'))
                AND ((o.event_count=0 AND NEW.state='registered' AND NEW.previous_state IS NULL AND NEW.phase IS NULL AND NEW.phase_mask=0
                    AND (SELECT COUNT(*) FROM control_operation_claim c WHERE c.operation_id=o.operation_id)=json_array_length(o.binding_json,'$.footprints')
                    AND (SELECT COUNT(*) FROM control_operation_occupancy c WHERE c.operation_id=o.operation_id)=json_array_length(o.binding_json,'$.footprints'))
                OR (o.event_count>0 AND NEW.previous_state=o.state AND (
                    (NEW.state='dispatching' AND NEW.phase IS NOT NULL
                        AND (o.cancellation_json IS NULL OR NEW.phase='cancel')
                        AND NEW.phase_mask=(o.phase_mask | CASE NEW.phase WHEN 'parameterWrite' THEN 1 WHEN 'action' THEN 2 WHEN 'select' THEN 4 WHEN 'selectWithValue' THEN 8 WHEN 'operate' THEN 16 WHEN 'cancel' THEN 32 ELSE 0 END)
                        AND (o.phase_mask & CASE NEW.phase WHEN 'parameterWrite' THEN 1 WHEN 'action' THEN 2 WHEN 'select' THEN 4 WHEN 'selectWithValue' THEN 8 WHEN 'operate' THEN 16 WHEN 'cancel' THEN 32 ELSE 0 END)=0
                        AND ((o.state='registered' AND NEW.phase IN ('parameterWrite','action','select','selectWithValue','operate'))
                            OR (o.state='selected' AND o.phase IN ('select','selectWithValue') AND NEW.phase IN ('operate','cancel'))
                            OR (o.state='releasePending' AND o.requires_release=1 AND o.phase='operate' AND NEW.phase='cancel')))
                    OR (NEW.phase IS o.phase AND NEW.phase_mask=o.phase_mask AND (
                        (o.state='registered' AND NEW.state IN ('failedBeforeDispatch','cancelled','expired','indeterminate'))
                        OR (o.state='dispatching' AND o.phase IN ('select','selectWithValue') AND NEW.state IN ('selected','protocolRejected','failedBeforeDispatch','indeterminate'))
                        OR (o.state='dispatching' AND o.phase='cancel' AND
                            (NEW.state='indeterminate' OR (NEW.state='cancelled' AND (o.phase_mask & 16)=0)
                                OR (o.requires_release=1 AND (o.phase_mask & 16)!=0 AND NEW.state IN ('serviceAccepted','protocolSucceeded','protocolRejected'))))
                        OR (o.state='dispatching' AND o.phase IN ('parameterWrite','action','operate') AND
                            (NEW.state='indeterminate'
                                OR (NEW.state='protocolRejected' AND (o.phase!='operate' OR o.requires_release=0))
                                OR (o.requires_termination=0 AND (o.phase!='operate' OR o.requires_release=0) AND NEW.state='serviceAccepted')
                                OR (o.requires_termination=0 AND o.phase IN ('action','parameterWrite') AND NEW.state='partialServiceAccepted')
                                OR (NEW.state='protocolSucceeded' AND (o.phase!='operate' OR o.requires_release=0))
                                OR (o.requires_termination=1 AND o.requires_release=0 AND o.phase IN ('action','operate') AND NEW.state='partialProtocolCompleted')
                                OR NEW.state='awaitingTermination'
                                OR (o.requires_release=1 AND o.phase='operate' AND (o.phase_mask & 12)!=0 AND NEW.state='releasePending')
                                OR (NEW.state='failedBeforeDispatch' AND (o.phase_mask & 12)=0)))
                        OR (o.state='selected' AND NEW.state='indeterminate')
                        OR (o.state='releasePending' AND NEW.state='indeterminate')
                        OR (o.state='releasePendingLate' AND NEW.state='resolvedByOperator' AND NEW.actor IS NOT NULL AND NEW.evidence IS NOT NULL)
                        OR (o.state='awaitingTermination' AND
                            (NEW.state='indeterminate' OR (o.requires_release=0 AND NEW.state IN ('protocolSucceeded','protocolRejected','partialProtocolCompleted'))
                                OR (o.requires_release=1 AND NEW.state='releasePending')))
                        OR (o.state='indeterminate' AND NEW.evidence IS NOT NULL AND
                            ((NEW.state='resolvedByOperator' AND NEW.actor IS NOT NULL)
                                OR (o.phase IN ('select','selectWithValue') AND (o.phase_mask & 48)=0
                                    AND NEW.state='indeterminate' AND NEW.actor IS NULL
                                    AND json_type(NEW.evidence,'$.lateSelection') IS NOT NULL AND json_type(NEW.evidence,'$.lateSelection')!='null')
                                OR (o.requires_release=1 AND o.phase='operate' AND NEW.state='releasePendingLate')
                                OR (o.phase IS NOT NULL AND ((o.phase!='operate' OR o.requires_release=0) AND NEW.state IN ('protocolRejected','protocolSucceeded','partialProtocolCompleted')
                                    OR (o.phase IN ('action','parameterWrite','operate') AND o.requires_release=0 AND (o.phase_mask & 12)=0 AND NEW.state='failedBeforeDispatch')
                                    OR (o.phase='cancel' AND NEW.state='cancelled')
                                    OR (o.phase='cancel' AND o.requires_release=1 AND (o.phase_mask & 16)!=0 AND NEW.state='serviceAccepted')))))
                    ))
                )))) THEN RAISE(ABORT,'illegal control event or exhausted audit reservation') END;
        END"#,
    r#"CREATE TRIGGER control_cancellation_guard BEFORE INSERT ON control_operation_event
        WHEN NEW.cancellation_json IS NOT NULL
        BEGIN
            SELECT CASE WHEN NEW.completion_fingerprint IS NOT NULL OR NEW.evidence IS NOT NULL OR NEW.actor IS NULL
                THEN RAISE(ABORT,'operator cancellation cannot impersonate protocol completion') END;
            SELECT CASE WHEN NOT EXISTS(SELECT 1 FROM control_operation o WHERE o.operation_id=NEW.operation_id
                AND o.cancellation_json IS NULL AND NEW.sequence=o.event_count+1 AND NEW.sequence<=o.max_events
                AND NEW.actor=o.principal AND json_extract(NEW.cancellation_json,'$.principal')=o.principal
                AND length(json_extract(NEW.cancellation_json,'$.requestId'))=36
                AND length(CAST(json_extract(NEW.cancellation_json,'$.idempotencyKey') AS BLOB)) BETWEEN 1 AND 256
                AND length(CAST(json_extract(NEW.cancellation_json,'$.reason') AS BLOB)) BETWEEN 1 AND 512
                AND length(trim(json_extract(NEW.cancellation_json,'$.reason')))>0
                AND replace(json_extract(NEW.cancellation_json,'$.requestedAt'),'Z','+00:00')=NEW.recorded_at
                AND julianday(o.deadline)>julianday(NEW.recorded_at) AND (o.phase_mask & 48)=0
                AND o.principal GLOB 'user:*' AND o.scope='control'
                AND ((json_array_length(o.binding_json,'$.footprints')=1
                    AND json_extract(o.binding_json,'$.footprints[0].kind')='object'
                    AND json_extract(o.binding_json,'$.footprints[0].space')='iec61850.mms.control')
                    OR (o.requires_termination=1 AND o.requires_release=0
                        AND json_array_length(o.binding_json,'$.footprints')>0
                        AND NOT EXISTS(SELECT 1 FROM json_each(o.binding_json,'$.footprints') f
                            WHERE json_extract(f.value,'$.kind') IS NOT 'object'
                                OR json_extract(f.value,'$.space') IS NOT 'iec104.ca-ioa')))
                AND NEW.previous_state=o.state AND NEW.phase IS o.phase AND NEW.phase_mask=o.phase_mask
                AND ((o.state='registered' AND o.phase IS NULL AND o.phase_mask=0 AND NEW.state='cancelled')
                    OR (o.state IN ('dispatching','selected') AND o.phase IN ('select','selectWithValue') AND NEW.state=o.state))
                AND NEW.encoded_bytes<=o.max_event_bytes
                AND NEW.encoded_bytes<=o.remaining_bytes-CASE WHEN o.completion_fingerprint IS NULL THEN o.max_event_bytes ELSE 0 END)
                THEN RAISE(ABORT,'operator cancellation is stale, unsupported or unreserved') END;
        END"#,
    r#"CREATE TRIGGER control_completion_guard BEFORE INSERT ON control_operation_event
        WHEN NEW.completion_fingerprint IS NOT NULL
        BEGIN
            SELECT CASE WHEN NEW.evidence IS NULL OR json_type(NEW.evidence)='null' OR NEW.actor IS NOT NULL OR NEW.cancellation_json IS NOT NULL
                THEN RAISE(ABORT,'driver completion requires non-null evidence without operator impersonation') END;
            SELECT CASE WHEN NOT EXISTS(SELECT 1 FROM control_operation o WHERE o.operation_id=NEW.operation_id
                AND o.completion_fingerprint IS NULL AND o.event_count>0
                AND NEW.sequence=o.event_count+1 AND NEW.sequence<=o.max_events
                AND NEW.previous_state=o.state AND NEW.state=o.state
                AND NEW.phase IS o.phase AND NEW.phase_mask=o.phase_mask
                AND NEW.encoded_bytes<=o.max_event_bytes AND o.remaining_bytes>=o.max_event_bytes)
                THEN RAISE(ABORT,'completion must preserve state and consume its unique reserved slot') END;
        END"#,
    r#"CREATE TRIGGER control_event_apply AFTER INSERT ON control_operation_event
        BEGIN
            UPDATE control_operation SET state=NEW.state,phase=NEW.phase,phase_mask=NEW.phase_mask,
                event_count=NEW.sequence,updated_at=NEW.recorded_at,
                completion_fingerprint=COALESCE(NEW.completion_fingerprint,completion_fingerprint),
                cancellation_json=COALESCE(NEW.cancellation_json,cancellation_json),
                retained_bytes=retained_bytes+NEW.encoded_bytes,
                remaining_bytes=CASE WHEN NEW.state IN ('serviceAccepted','partialServiceAccepted','partialProtocolCompleted','protocolSucceeded','protocolRejected','failedBeforeDispatch','cancelled','expired','resolvedByOperator')
                    THEN CASE WHEN NEW.completion_fingerprint IS NULL AND completion_fingerprint IS NULL THEN max_event_bytes ELSE 0 END
                    WHEN NEW.completion_fingerprint IS NOT NULL THEN remaining_bytes-max_event_bytes
                    ELSE remaining_bytes-NEW.encoded_bytes END
                WHERE operation_id=NEW.operation_id;
            DELETE FROM control_operation_occupancy WHERE operation_id=NEW.operation_id
                AND NEW.completion_fingerprint IS NULL AND NEW.state IN ('serviceAccepted','partialServiceAccepted','partialProtocolCompleted','protocolSucceeded','protocolRejected','failedBeforeDispatch','cancelled','expired','resolvedByOperator');
        END"#,
    r#"CREATE TRIGGER control_authority_no_delete BEFORE DELETE ON control_authority
        BEGIN SELECT RAISE(ABORT,'physical authority identity is permanent'); END"#,
    r#"CREATE TRIGGER control_authority_initial BEFORE INSERT ON control_authority
        BEGIN SELECT CASE WHEN NEW.state!='unverified' OR NEW.revision!=1 THEN RAISE(ABORT,'new authority is unverified') END; END"#,
    r#"CREATE TRIGGER control_authority_guard_update BEFORE UPDATE ON control_authority
        BEGIN
            SELECT CASE WHEN NEW.authority_id IS NOT OLD.authority_id OR NEW.created_at IS NOT OLD.created_at OR NEW.revision!=OLD.revision+1
                THEN RAISE(ABORT,'authority identity/revision is immutable or stale') END;
            SELECT CASE WHEN EXISTS(SELECT 1 FROM control_operation_occupancy WHERE authority_id=OLD.authority_id)
                THEN RAISE(ABORT,'unresolved control freezes authority changes') END;
            SELECT CASE WHEN NOT EXISTS(SELECT 1 FROM control_authority_event e WHERE e.authority_id=OLD.authority_id
                AND e.device_id IS NULL AND e.kind=CASE NEW.state WHEN 'verified' THEN 'authorityVerified' ELSE 'authorityUnverified' END
                AND json_extract(e.snapshot,'$.revision')=CAST(NEW.revision AS TEXT))
                THEN RAISE(ABORT,'authority changes require engineering audit') END;
        END"#,
    r#"CREATE TRIGGER control_authority_event_account AFTER INSERT ON control_authority_event
        BEGIN UPDATE control_operation_capacity SET used_bytes=used_bytes+NEW.encoded_bytes WHERE singleton=1; END"#,
    r#"CREATE TRIGGER control_authority_event_no_update BEFORE UPDATE ON control_authority_event
        BEGIN SELECT RAISE(ABORT,'engineering control evidence is append only'); END"#,
    r#"CREATE TRIGGER control_authority_event_no_delete BEFORE DELETE ON control_authority_event
        BEGIN SELECT RAISE(ABORT,'engineering control evidence is permanent'); END"#,
    r#"CREATE TRIGGER control_route_initial BEFORE INSERT ON control_authority_route_binding
        BEGIN
            SELECT CASE WHEN NEW.state!='unverified' THEN RAISE(ABORT,'new route binding is unverified') END;
            SELECT CASE WHEN NOT EXISTS(SELECT 1 FROM control_authority_event e WHERE e.id=(SELECT MAX(id) FROM control_authority_event WHERE device_id=NEW.device_id)
                AND e.kind='routeProposed' AND e.authority_id=NEW.authority_id AND json_extract(e.snapshot,'$.revision')=CAST(NEW.revision AS TEXT)
                AND NEW.revision=1+(SELECT COALESCE(MAX(CAST(json_extract(prior.snapshot,'$.revision') AS INTEGER)),0) FROM control_authority_event prior WHERE prior.device_id=NEW.device_id AND prior.id!=e.id))
                THEN RAISE(ABORT,'route creation must advance its permanent revision history') END;
            SELECT CASE WHEN NOT EXISTS(SELECT 1 FROM device WHERE id=NEW.device_id AND channel_id=NEW.channel_id)
                THEN RAISE(ABORT,'route device does not belong to channel') END;
            SELECT CASE WHEN EXISTS(SELECT 1 FROM control_operation_occupancy WHERE authority_id=NEW.authority_id)
                THEN RAISE(ABORT,'unresolved control freezes authority routes') END;
        END"#,
    r#"CREATE TRIGGER control_route_guard_update BEFORE UPDATE ON control_authority_route_binding
        BEGIN
            SELECT CASE WHEN NEW.device_id!=OLD.device_id OR NEW.revision!=OLD.revision+1 THEN RAISE(ABORT,'route binding revision is stale') END;
            SELECT CASE WHEN NOT EXISTS(SELECT 1 FROM device WHERE id=NEW.device_id AND channel_id=NEW.channel_id)
                THEN RAISE(ABORT,'route device does not belong to channel') END;
            SELECT CASE WHEN EXISTS(SELECT 1 FROM control_operation_occupancy WHERE authority_id IN (OLD.authority_id,NEW.authority_id))
                THEN RAISE(ABORT,'unresolved control freezes authority routes') END;
            SELECT CASE WHEN NEW.state='verified' AND NOT EXISTS(SELECT 1 FROM control_authority a WHERE a.authority_id=NEW.authority_id AND a.state='verified' AND a.revision=NEW.authority_revision)
                THEN RAISE(ABORT,'route requires a verified current physical authority') END;
            SELECT CASE WHEN NOT EXISTS(SELECT 1 FROM control_authority_event e WHERE e.authority_id=NEW.authority_id AND e.device_id=NEW.device_id
                AND e.kind=CASE NEW.state WHEN 'verified' THEN 'routeVerified' ELSE 'routeProposed' END
                AND json_extract(e.snapshot,'$.revision')=CAST(NEW.revision AS TEXT))
                THEN RAISE(ABORT,'route changes require engineering audit') END;
        END"#,
    r#"CREATE TRIGGER control_route_guard_delete BEFORE DELETE ON control_authority_route_binding
        BEGIN
            SELECT CASE WHEN EXISTS(SELECT 1 FROM control_operation_occupancy WHERE authority_id=OLD.authority_id)
                THEN RAISE(ABORT,'unresolved control freezes authority routes') END;
            SELECT CASE WHEN NOT EXISTS(SELECT 1 FROM control_authority_event e WHERE e.authority_id=OLD.authority_id AND e.device_id=OLD.device_id
                AND e.kind='routeRemoved' AND json_extract(e.snapshot,'$.revision')=CAST(OLD.revision AS TEXT))
                THEN RAISE(ABORT,'unbinding requires engineering audit') END;
        END"#,
    r#"CREATE TABLE broker_ingress (
        receipt_id TEXT PRIMARY KEY NOT NULL CHECK(length(receipt_id)=36),
        application_id INTEGER NOT NULL CHECK(application_id>0),
        app_revision INTEGER NOT NULL CHECK(app_revision>0),
        position TEXT NOT NULL CHECK(json_valid(position) AND length(CAST(position AS BLOB)) BETWEEN 1 AND 8192),
        payload_digest TEXT NOT NULL CHECK(length(payload_digest)=64 AND payload_digest NOT GLOB '*[^0-9a-f]*'),
        payload_bytes INTEGER NOT NULL CHECK(payload_bytes>=0),
        operation_id TEXT REFERENCES control_operation(operation_id) ON DELETE RESTRICT,
        refusal TEXT CHECK(refusal IN ('malformed','missing_business_key','invalid_control','permission_denied','conflicting_intent','expired')),
        denied_key BLOB CHECK(denied_key IS NULL OR length(denied_key)=32),
        attempts INTEGER NOT NULL CHECK(attempts>0),
        accepted_ms INTEGER NOT NULL CHECK(accepted_ms>0),
        expires_ms INTEGER NOT NULL CHECK(expires_ms>accepted_ms),
        retained_bytes INTEGER NOT NULL CHECK(retained_bytes>=length(CAST(position AS BLOB))+256),
        CHECK((operation_id IS NULL)<>(refusal IS NULL)),
        CHECK(denied_key IS NULL OR (refusal IS NOT NULL AND refusal IN ('permission_denied','invalid_control'))),
        CHECK(refusal IS NOT 'permission_denied' OR denied_key IS NOT NULL),
        CHECK(denied_key IS NULL OR retained_bytes>=length(CAST(position AS BLOB))+288),
        UNIQUE(application_id,app_revision,position)
    ) STRICT, WITHOUT ROWID"#,
    r#"CREATE TABLE broker_ingress_usage (
        refusals INTEGER PRIMARY KEY CHECK(refusals IN (0,1)),
        records INTEGER NOT NULL CHECK(records>=0),
        retained_bytes INTEGER NOT NULL CHECK(retained_bytes>=0)
    ) STRICT"#,
    r#"CREATE INDEX broker_ingress_denied_key ON broker_ingress(application_id,denied_key,expires_ms) WHERE denied_key IS NOT NULL"#,
    r#"CREATE INDEX broker_ingress_expiration ON broker_ingress((refusal IS NOT NULL),expires_ms,receipt_id)"#,
    r#"CREATE INDEX broker_ingress_operation ON broker_ingress(operation_id) WHERE operation_id IS NOT NULL"#,
    r#"CREATE TRIGGER broker_ingress_account AFTER INSERT ON broker_ingress BEGIN
        UPDATE broker_ingress_usage SET records=records+1,retained_bytes=retained_bytes+NEW.retained_bytes
        WHERE refusals=(NEW.refusal IS NOT NULL);
    END"#,
    r#"CREATE TRIGGER broker_ingress_release AFTER DELETE ON broker_ingress BEGIN
        UPDATE broker_ingress_usage SET records=records-1,retained_bytes=retained_bytes-OLD.retained_bytes
        WHERE refusals=(OLD.refusal IS NOT NULL);
    END"#,
    r#"CREATE TRIGGER broker_ingress_immutable BEFORE UPDATE ON broker_ingress WHEN
        NEW.receipt_id<>OLD.receipt_id OR NEW.application_id<>OLD.application_id OR NEW.app_revision<>OLD.app_revision
        OR NEW.position<>OLD.position OR NEW.payload_digest<>OLD.payload_digest OR NEW.payload_bytes<>OLD.payload_bytes
        OR NEW.operation_id IS NOT OLD.operation_id OR NEW.refusal IS NOT OLD.refusal OR NEW.accepted_ms<>OLD.accepted_ms
        OR NEW.denied_key IS NOT OLD.denied_key
        OR NEW.expires_ms<>OLD.expires_ms OR NEW.retained_bytes<>OLD.retained_bytes OR NEW.attempts<>OLD.attempts+1
        BEGIN SELECT RAISE(ABORT,'immutable broker evidence'); END"#,
    "INSERT INTO broker_ingress_usage VALUES(0,0,0),(1,0,0)",
];
