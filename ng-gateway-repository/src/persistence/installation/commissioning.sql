CREATE TABLE commissioning_draft (
    serial INTEGER PRIMARY KEY AUTOINCREMENT,
    draft_id TEXT NOT NULL UNIQUE CHECK(length(draft_id)=36),
    installation_id TEXT NOT NULL CHECK(length(installation_id)=36),
    owner INTEGER NOT NULL CHECK(owner>0),
    request_id TEXT NOT NULL CHECK(length(request_id)=36),
    request_digest BLOB NOT NULL CHECK(length(request_digest)=32),
    protocol TEXT CHECK(protocol IN ('opcua','iec104','iec61850')),
    channel_id INTEGER CHECK(channel_id>0),
    device_id INTEGER CHECK(device_id IS NULL OR (device_id>0 AND channel_id IS NOT NULL)),
    base_revision INTEGER CHECK(base_revision>0),
    revision INTEGER NOT NULL CHECK(revision>0),
    state TEXT NOT NULL CHECK(state IN ('editing','published','closed')),
    target TEXT NOT NULL CHECK(json_valid(target) AND length(CAST(target AS BLOB))<=262144),
    created_ms INTEGER NOT NULL CHECK(created_ms>0),
    expires_ms INTEGER NOT NULL CHECK(expires_ms>created_ms),
    CHECK((channel_id IS NULL)=(base_revision IS NULL)),
    CHECK(protocol IS NOT NULL OR (channel_id IS NULL AND revision=1)),
    UNIQUE(owner,request_id)
) STRICT;
CREATE INDEX commissioning_recent ON commissioning_draft(owner,installation_id,serial DESC)
    WHERE state='published' AND protocol IS NOT NULL;
CREATE INDEX commissioning_open ON commissioning_draft(owner,installation_id,expires_ms,serial DESC)
    WHERE state='editing' AND protocol IS NOT NULL;
CREATE INDEX commissioning_expiry ON commissioning_draft(state,expires_ms);
CREATE TABLE commissioning_source (
    source_id TEXT PRIMARY KEY CHECK(length(source_id)=36),
    draft_id TEXT NOT NULL REFERENCES commissioning_draft(draft_id) ON DELETE CASCADE,
    draft_revision INTEGER NOT NULL CHECK(draft_revision>0),
    sealed INTEGER NOT NULL CHECK(sealed IN (0,1)),
    kind TEXT NOT NULL CHECK(kind IN ('manual','workbook','engineering','scl','mms','observation','isolated','revision')),
    label TEXT NOT NULL CHECK(length(label) BETWEEN 1 AND 256),
    digest BLOB NOT NULL CHECK(length(digest)=32),
    asset_digest TEXT REFERENCES engineering_asset(digest) ON DELETE RESTRICT,
    scope TEXT NOT NULL CHECK(json_valid(scope) AND length(CAST(scope AS BLOB))<=65536),
    entries INTEGER NOT NULL CHECK(entries BETWEEN 0 AND 1000000),
    retired INTEGER NOT NULL DEFAULT 0 CHECK(retired BETWEEN 0 AND entries),
    charged_bytes INTEGER NOT NULL CHECK(charged_bytes>=0),
    complete INTEGER NOT NULL CHECK(complete IN (0,1)),
    gaps INTEGER NOT NULL CHECK(gaps>=0 AND (gaps=0 OR complete=0)),
    created_ms INTEGER NOT NULL,
    CHECK((kind IN ('engineering','workbook','scl','mms'))=(asset_digest IS NOT NULL)),
    UNIQUE(draft_id,source_id)
) STRICT, WITHOUT ROWID;
CREATE INDEX commissioning_source_asset ON commissioning_source(asset_digest) WHERE asset_digest IS NOT NULL;
CREATE INDEX commissioning_source_hidden ON commissioning_source(source_id,draft_id)
    WHERE sealed=0;
CREATE TABLE commissioning_iec61850 (
    draft_id TEXT PRIMARY KEY NOT NULL REFERENCES commissioning_draft(draft_id) ON DELETE CASCADE,
    source_id TEXT NOT NULL UNIQUE,
    intent BLOB NOT NULL CHECK(length(intent)=32),
    binding BLOB NOT NULL CHECK(length(binding)=32),
    proposal TEXT NOT NULL CHECK(json_valid(proposal) AND json_type(proposal)='object' AND length(CAST(proposal AS BLOB)) BETWEEN 2 AND 67108864),
    FOREIGN KEY(draft_id,source_id) REFERENCES commissioning_source(draft_id,source_id) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;
CREATE TABLE commissioning_candidate (
    source_id TEXT NOT NULL REFERENCES commissioning_source ON DELETE CASCADE,
    ordinal INTEGER NOT NULL CHECK(ordinal>0),
    parent TEXT NOT NULL,
    native_id TEXT NOT NULL CHECK(length(native_id) BETWEEN 1 AND 4096),
    purpose TEXT NOT NULL CHECK(purpose IN ('device','service','branch','point','action')),
    bulk_read INTEGER NOT NULL CHECK(bulk_read IN (0,1) AND (bulk_read=0 OR purpose='point')),
    label TEXT NOT NULL CHECK(length(label) BETWEEN 1 AND 1024),
    descriptor TEXT NOT NULL CHECK(json_valid(descriptor) AND length(CAST(descriptor AS BLOB))<=131072),
    charge INTEGER GENERATED ALWAYS AS (
        length(CAST(descriptor AS BLOB)) + 2*length(CAST(parent AS BLOB)) +
        2*length(CAST(native_id AS BLOB)) + length(CAST(label AS BLOB)) + 128
    ) VIRTUAL,
    PRIMARY KEY(source_id,ordinal)
) STRICT, WITHOUT ROWID;
CREATE INDEX commissioning_children ON commissioning_candidate(source_id,parent,ordinal);
CREATE INDEX commissioning_identity ON commissioning_candidate(source_id,native_id,purpose,ordinal);
CREATE INDEX commissioning_readable ON commissioning_candidate(source_id,ordinal) WHERE bulk_read=1;
CREATE TABLE commissioning_intent (
    draft_id TEXT NOT NULL,
    source_id TEXT NOT NULL,
    block INTEGER NOT NULL CHECK(block>=0),
    selected INTEGER NOT NULL CHECK(selected BETWEEN 1 AND 512),
    first_slot INTEGER NOT NULL CHECK(first_slot BETWEEN 0 AND 511),
    positions TEXT NOT NULL CHECK(
        length(CAST(positions AS BLOB))<=2049 AND json_valid(positions) AND json_type(positions)='array'
        AND json_array_length(positions) BETWEEN selected AND 512-first_slot
        AND coalesce(json_extract(positions,'$[0]'),0)>0 AND coalesce(json_extract(positions,'$[#-1]'),0)>0),
    choices TEXT NOT NULL CHECK(json_valid(choices) AND json_array_length(choices) BETWEEN 1 AND 512 AND length(CAST(choices AS BLOB))<=1048576),
    PRIMARY KEY(draft_id,source_id,block),
    FOREIGN KEY(draft_id,source_id) REFERENCES commissioning_source(draft_id,source_id) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;
-- Compact field decisions are the sole copy of the operator's per-row intent.
-- They become evidence with the original approved target in the publication transaction.
CREATE TRIGGER retain_published_target BEFORE DELETE ON commissioning_draft
WHEN OLD.state='published'
BEGIN SELECT RAISE(ABORT,'published target cannot be deleted'); END;
CREATE TRIGGER retain_published_source BEFORE DELETE ON commissioning_source
WHEN OLD.sealed=1 AND EXISTS(
    SELECT 1 FROM commissioning_draft WHERE draft_id=OLD.draft_id AND state='published')
BEGIN SELECT RAISE(ABORT,'published original cannot be deleted'); END;
CREATE TRIGGER immutable_published_target BEFORE UPDATE ON commissioning_draft
WHEN OLD.state='published'
BEGIN SELECT RAISE(ABORT,'published target is immutable'); END;
CREATE TRIGGER protect_selection_insert BEFORE INSERT ON commissioning_intent
WHEN EXISTS(SELECT 1 FROM commissioning_draft
             WHERE draft_id IN (NEW.draft_id) AND state='published')
BEGIN SELECT RAISE(ABORT,'published selection is immutable'); END;
CREATE TRIGGER protect_selection_update BEFORE UPDATE ON commissioning_intent
WHEN EXISTS(SELECT 1 FROM commissioning_draft
             WHERE draft_id IN (OLD.draft_id,NEW.draft_id) AND state='published')
BEGIN SELECT RAISE(ABORT,'published selection is immutable'); END;
CREATE TRIGGER protect_selection_delete BEFORE DELETE ON commissioning_intent
WHEN EXISTS(SELECT 1 FROM commissioning_draft
             WHERE draft_id IN (OLD.draft_id) AND state='published')
BEGIN SELECT RAISE(ABORT,'published selection is immutable'); END;
CREATE TRIGGER protect_worksheet_insert BEFORE INSERT ON commissioning_iec61850
WHEN EXISTS(SELECT 1 FROM commissioning_draft
             WHERE draft_id IN (NEW.draft_id) AND state='published')
BEGIN SELECT RAISE(ABORT,'published worksheet is immutable'); END;
CREATE TRIGGER protect_worksheet_update BEFORE UPDATE ON commissioning_iec61850
WHEN EXISTS(SELECT 1 FROM commissioning_draft
             WHERE draft_id IN (OLD.draft_id,NEW.draft_id) AND state='published')
BEGIN SELECT RAISE(ABORT,'published worksheet is immutable'); END;
CREATE TRIGGER protect_worksheet_delete BEFORE DELETE ON commissioning_iec61850
WHEN EXISTS(SELECT 1 FROM commissioning_draft
             WHERE draft_id IN (OLD.draft_id) AND state='published')
BEGIN SELECT RAISE(ABORT,'published worksheet is immutable'); END;
-- A publication and all its restores pin a single original proposal.
CREATE INDEX publication_worksheet ON engineering_publication(worksheet_id);
CREATE TRIGGER publication_worksheet_source BEFORE INSERT ON engineering_publication
WHEN NOT EXISTS(
    SELECT 1 FROM commissioning_iec61850 AS w
    JOIN commissioning_source AS s ON s.draft_id=w.draft_id AND s.source_id=w.source_id
    JOIN commissioning_draft AS d ON d.draft_id=w.draft_id
    WHERE w.source_id=NEW.worksheet_id AND s.sealed=1 AND s.kind IN ('scl','mms')
      AND s.asset_digest=NEW.source_digest AND d.protocol='iec61850'
      AND (d.channel_id IS NULL OR d.channel_id=NEW.channel_id)
      AND d.state IN ('editing','published')
      AND NEW.charged_bytes>=octet_length(w.proposal)+octet_length(NEW.contract_json)
          +octet_length(NEW.published_by)+512)
BEGIN SELECT RAISE(ABORT,'publication has no matching engineering worksheet'); END;
CREATE TABLE commissioning_preview (
    preview_id TEXT PRIMARY KEY CHECK(length(preview_id)=36),
    draft_id TEXT NOT NULL UNIQUE REFERENCES commissioning_draft(draft_id) ON DELETE CASCADE,
    revision INTEGER NOT NULL CHECK(revision>0),
    quick INTEGER NOT NULL CHECK(quick IN (0,1)),
    scope_digest BLOB NOT NULL CHECK(length(scope_digest)=32),
    digest BLOB NOT NULL CHECK(length(digest)=32),
    impact TEXT NOT NULL CHECK(json_valid(impact) AND length(CAST(impact AS BLOB))<=262144),
    expires_ms INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
CREATE TRIGGER require_preview_owner BEFORE INSERT ON commissioning_preview
WHEN NEW.quick<>(SELECT protocol IS NULL FROM commissioning_draft WHERE draft_id=NEW.draft_id)
BEGIN SELECT RAISE(ABORT,'wrong preview owner'); END;
CREATE INDEX commissioning_preview_deadline ON commissioning_preview(expires_ms);
CREATE TABLE commissioning_edit (
    preview_id TEXT PRIMARY KEY NOT NULL REFERENCES commissioning_preview ON DELETE CASCADE,
    policy_revision INTEGER NOT NULL CHECK(policy_revision>0),
    command BLOB NOT NULL CHECK(length(command)>0),
    content_digest BLOB NOT NULL CHECK(length(content_digest)=32),
    CHECK(json_valid(CAST(command AS TEXT)))
) STRICT, WITHOUT ROWID;
CREATE TABLE commissioning_comparison (
    preview_id TEXT NOT NULL REFERENCES commissioning_preview(preview_id) ON DELETE CASCADE,
    category TEXT NOT NULL CHECK(category IN ('added','changed','retained','outside','unseen','removed','conflict','scope')),
    start INTEGER NOT NULL CHECK(start>=0),
    items INTEGER NOT NULL CHECK(items BETWEEN 1 AND 64),
    digest BLOB NOT NULL CHECK(length(digest)=32),
    body TEXT NOT NULL CHECK(json_valid(body) AND json_type(body)='array' AND json_array_length(body)=items AND length(CAST(body AS BLOB))<=262144),
    PRIMARY KEY(preview_id,category,start)
) STRICT, WITHOUT ROWID;
CREATE TABLE configuration_change (
    change_id TEXT PRIMARY KEY CHECK(length(change_id)=36),
    owner INTEGER NOT NULL CHECK(owner>0),
    draft_id TEXT NOT NULL REFERENCES commissioning_draft(draft_id) ON DELETE RESTRICT,
    draft_revision INTEGER NOT NULL CHECK(draft_revision>0),
    preview_id TEXT NOT NULL CHECK(length(preview_id)=36),
    preview_digest BLOB NOT NULL CHECK(length(preview_digest)=32),
    intent_digest BLOB NOT NULL CHECK(length(intent_digest)=32),
    committed_ms INTEGER NOT NULL,
    UNIQUE(draft_id,draft_revision)
) STRICT, WITHOUT ROWID;
CREATE TABLE channel_revision (
    channel_id INTEGER NOT NULL CHECK(channel_id>0),
    revision INTEGER NOT NULL CHECK(revision>0),
    topology_digest BLOB NOT NULL CHECK(length(topology_digest)=32),
    content_digest BLOB NOT NULL CHECK(length(content_digest)=32),
    content BLOB NOT NULL CHECK(length(content)>0),
    content_bytes INTEGER NOT NULL CHECK(content_bytes BETWEEN length(content) AND 67108864),
    created_ms INTEGER NOT NULL,
    restored_from INTEGER CHECK(restored_from>0 AND restored_from<revision),
    PRIMARY KEY(channel_id,revision),
    FOREIGN KEY(channel_id,restored_from) REFERENCES channel_revision(channel_id,revision) ON DELETE RESTRICT
) STRICT, WITHOUT ROWID;
CREATE TRIGGER immutable_channel_revision BEFORE UPDATE ON channel_revision BEGIN SELECT RAISE(ABORT,'channel revision is immutable'); END;
CREATE TRIGGER retain_channel_revision BEFORE DELETE ON channel_revision
BEGIN
    SELECT RAISE(ABORT,'configuration history is immutable');
END;
CREATE TABLE configuration_change_channel (
    change_id TEXT NOT NULL REFERENCES configuration_change ON DELETE RESTRICT,
    channel_id INTEGER NOT NULL,
    desired INTEGER NOT NULL,
    applications TEXT NOT NULL CHECK(json_valid(applications) AND json_array_length(applications)<=1024 AND length(CAST(applications AS BLOB))<=65536),
    prior_desired INTEGER CHECK(prior_desired>0 AND prior_desired<desired),
    prior_applied INTEGER CHECK(prior_applied IS NULL OR (prior_desired IS NOT NULL AND prior_applied BETWEEN 1 AND prior_desired)),
    strategy TEXT NOT NULL CHECK(strategy IN ('disabled','start','metadata','in_session','reconnect','removed')),
    PRIMARY KEY(change_id,channel_id),
    UNIQUE(channel_id,desired),
    UNIQUE(change_id,channel_id,desired),
    FOREIGN KEY(channel_id,desired) REFERENCES channel_revision(channel_id,revision) ON DELETE RESTRICT
) STRICT, WITHOUT ROWID;
CREATE TABLE activation_attempt (
    channel_id INTEGER NOT NULL CHECK(channel_id>0),
    revision INTEGER NOT NULL CHECK(revision>0),
    attempt INTEGER NOT NULL CHECK(attempt>0),
    boot_id TEXT NOT NULL CHECK(length(boot_id)=36),
    phase TEXT NOT NULL CHECK(phase IN ('activating','active','disabled','failed','interrupted')),
    diagnostic TEXT CHECK(length(CAST(diagnostic AS BLOB))<=4096),
    started_ms INTEGER NOT NULL,
    finished_ms INTEGER,
    PRIMARY KEY(channel_id,revision,attempt),
    CHECK((phase='activating')=(finished_ms IS NULL))
) STRICT, WITHOUT ROWID;
CREATE UNIQUE INDEX activation_owner ON activation_attempt(channel_id) WHERE phase='activating';
CREATE TABLE control_exposure (
    device_id INTEGER NOT NULL REFERENCES device(id) ON DELETE CASCADE,
    target_kind TEXT NOT NULL CHECK(target_kind IN ('point','action')),
    target_id INTEGER NOT NULL CHECK(target_id>0),
    application_id INTEGER NOT NULL REFERENCES app(id) ON DELETE CASCADE CHECK(application_id>0),
    app_revision INTEGER NOT NULL CHECK(app_revision>0),
    revision INTEGER NOT NULL CHECK(revision>0),
    binding_digest BLOB NOT NULL CHECK(length(binding_digest)=32),
    PRIMARY KEY(device_id,target_kind,target_id,application_id)
) STRICT, WITHOUT ROWID;
CREATE INDEX exposure_app ON control_exposure(application_id);
CREATE TABLE control_exposure_event (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    device_id INTEGER NOT NULL CHECK(device_id>0),
    target_kind TEXT NOT NULL CHECK(target_kind IN ('point','action')),
    target_id INTEGER NOT NULL CHECK(target_id>0),
    revision INTEGER NOT NULL CHECK(revision>0),
    owner INTEGER NOT NULL CHECK(owner>0),
    previous_digest BLOB NOT NULL CHECK(length(previous_digest)=32),
    applications TEXT NOT NULL CHECK(json_valid(applications) AND json_array_length(applications)<=128),
    feedback TEXT NOT NULL CHECK(json_valid(feedback) AND json_array_length(feedback)<=8 AND length(CAST(feedback AS BLOB))<=65536),
    reason TEXT NOT NULL CHECK(length(reason) BETWEEN 1 AND 512),
    registered_ms INTEGER NOT NULL
) STRICT;
CREATE INDEX exposure_history ON control_exposure_event(device_id,target_kind,target_id,sequence);
CREATE TRIGGER retire_point_grants_update AFTER UPDATE ON point WHEN
    old.device_id<>new.device_id OR old.key<>new.key OR old.type<>new.type
    OR old.data_type<>new.data_type OR old.driver_config IS NOT new.driver_config
    OR old.access_mode<>new.access_mode OR old.transform_data_type IS NOT new.transform_data_type
    OR old.transform_negate<>new.transform_negate OR old.transform_scale IS NOT new.transform_scale
    OR old.transform_offset IS NOT new.transform_offset OR old.unit IS NOT new.unit
    OR old.min_value IS NOT new.min_value OR old.max_value IS NOT new.max_value
    BEGIN DELETE FROM control_exposure WHERE target_kind='point' AND target_id=old.id AND device_id=old.device_id; END;
CREATE TRIGGER retire_point_grants_delete AFTER DELETE ON point BEGIN DELETE FROM control_exposure WHERE target_kind='point' AND target_id=old.id AND device_id=old.device_id; END;
CREATE TRIGGER retire_action_grants_update AFTER UPDATE ON action
    WHEN old.command<>new.command OR old.device_id<>new.device_id OR old.inputs IS NOT new.inputs OR old.target IS NOT new.target
    BEGIN DELETE FROM control_exposure WHERE target_kind='action' AND target_id=old.id AND device_id=old.device_id; END;
CREATE TRIGGER retire_action_grants_delete AFTER DELETE ON action BEGIN DELETE FROM control_exposure WHERE target_kind='action' AND target_id=old.id AND device_id=old.device_id; END;
CREATE TRIGGER retire_device_grants AFTER UPDATE OF channel_id,driver_config,device_name ON device WHEN new.device_name<>old.device_name OR new.channel_id<>old.channel_id OR new.driver_config IS NOT old.driver_config BEGIN DELETE FROM control_exposure WHERE device_id=old.id; END;
CREATE TRIGGER retire_channel_grants AFTER UPDATE OF driver_id,driver_config,name ON channel WHEN new.name<>old.name OR new.driver_id<>old.driver_id OR new.driver_config IS NOT old.driver_config BEGIN DELETE FROM control_exposure WHERE device_id IN (SELECT id FROM device WHERE channel_id=old.id); END;
CREATE TABLE feedback_definition (
    device_id INTEGER NOT NULL REFERENCES device(id) ON DELETE CASCADE,
    target_kind TEXT NOT NULL CHECK(target_kind IN ('point','action')),
    target_id INTEGER NOT NULL CHECK(target_id>0),
    point_id INTEGER NOT NULL CHECK(point_id>0),
    condition TEXT NOT NULL CHECK(json_valid(condition) AND length(CAST(condition AS BLOB))<=4096),
    stale INTEGER NOT NULL DEFAULT 0 CHECK(stale IN (0,1)),
    PRIMARY KEY(device_id,target_kind,target_id,point_id)
) STRICT, WITHOUT ROWID;
CREATE INDEX feedback_sources ON feedback_definition(point_id);
CREATE TRIGGER validate_feedback_insert BEFORE INSERT ON feedback_definition WHEN
    (new.target_kind='point' AND NOT EXISTS(SELECT 1 FROM point WHERE id=new.target_id AND device_id=new.device_id AND (new.stale=1 OR access_mode IN (1,2))))
    OR (new.target_kind='action' AND NOT EXISTS(SELECT 1 FROM action WHERE id=new.target_id AND device_id=new.device_id))
    OR (new.stale=0 AND NOT EXISTS(SELECT 1 FROM point WHERE id=new.point_id AND device_id=new.device_id AND access_mode IN (0,2)))
    BEGIN SELECT RAISE(ABORT,'invalid feedback binding'); END;
CREATE TRIGGER validate_feedback_update BEFORE UPDATE OF device_id,target_kind,target_id,point_id,stale ON feedback_definition WHEN
    (new.target_kind='point' AND NOT EXISTS(SELECT 1 FROM point WHERE id=new.target_id AND device_id=new.device_id AND (new.stale=1 OR access_mode IN (1,2))))
    OR (new.target_kind='action' AND NOT EXISTS(SELECT 1 FROM action WHERE id=new.target_id AND device_id=new.device_id))
    OR (new.stale=0 AND NOT EXISTS(SELECT 1 FROM point WHERE id=new.point_id AND device_id=new.device_id AND access_mode IN (0,2)))
    BEGIN SELECT RAISE(ABORT,'invalid feedback binding'); END;
CREATE TRIGGER stale_feedback_point AFTER UPDATE ON point WHEN
    old.device_id<>new.device_id OR old.key<>new.key OR old.type<>new.type
    OR old.data_type<>new.data_type OR old.driver_config IS NOT new.driver_config
    OR old.access_mode<>new.access_mode OR old.transform_data_type IS NOT new.transform_data_type
    OR old.transform_negate<>new.transform_negate OR old.transform_scale IS NOT new.transform_scale
    OR old.transform_offset IS NOT new.transform_offset OR old.unit IS NOT new.unit
    OR old.min_value IS NOT new.min_value OR old.max_value IS NOT new.max_value
    BEGIN
    UPDATE feedback_definition SET stale=1, device_id=new.device_id WHERE device_id=old.device_id AND target_kind='point' AND target_id=old.id AND (stale=0 OR old.device_id<>new.device_id);
    UPDATE feedback_definition SET stale=1 WHERE point_id=old.id AND stale=0;
END;
CREATE TRIGGER stale_feedback_device AFTER UPDATE OF channel_id,driver_config,device_name ON device WHEN old.device_name<>new.device_name OR old.channel_id<>new.channel_id OR old.driver_config IS NOT new.driver_config BEGIN UPDATE feedback_definition SET stale=1 WHERE device_id=old.id; END;
CREATE TRIGGER stale_feedback_channel AFTER UPDATE OF driver_id,driver_config,name ON channel WHEN new.name<>old.name OR new.driver_id<>old.driver_id OR new.driver_config IS NOT old.driver_config BEGIN UPDATE feedback_definition SET stale=1 WHERE device_id IN (SELECT id FROM device WHERE channel_id=old.id); END;
CREATE TRIGGER stale_feedback_action AFTER UPDATE ON action WHEN old.command<>new.command OR old.device_id<>new.device_id OR old.inputs IS NOT new.inputs OR old.target IS NOT new.target BEGIN UPDATE feedback_definition SET stale=1, device_id=new.device_id WHERE device_id=old.device_id AND target_kind='action' AND target_id=old.id AND (stale=0 OR old.device_id<>new.device_id); END;
CREATE TRIGGER remove_feedback_point AFTER DELETE ON point BEGIN DELETE FROM feedback_definition WHERE device_id=old.device_id AND target_kind='point' AND target_id=old.id; UPDATE feedback_definition SET stale=1 WHERE point_id=old.id AND stale=0; END;
CREATE TRIGGER remove_feedback_action AFTER DELETE ON action BEGIN DELETE FROM feedback_definition WHERE device_id=old.device_id AND target_kind='action' AND target_id=old.id; END;
CREATE TABLE operation_feedback (
    operation_id TEXT NOT NULL REFERENCES control_operation(operation_id) ON DELETE RESTRICT,
    point_id INTEGER NOT NULL CHECK(point_id>0),
    baseline TEXT CHECK(baseline IS NULL OR (json_valid(baseline) AND length(CAST(baseline AS BLOB))<=8192)),
    condition TEXT NOT NULL CHECK(json_valid(condition) AND length(CAST(condition AS BLOB))<=4096),
    deadline_ms INTEGER,
    verdict TEXT NOT NULL CHECK(verdict IN ('waiting','not_sent','pending','satisfied','already_met','uncertain','mismatch','expired')),
    observation TEXT CHECK(observation IS NULL OR (json_valid(observation) AND length(CAST(observation AS BLOB))<=8192)),
    PRIMARY KEY(operation_id,point_id),
    CHECK((baseline IS NULL)=(deadline_ms IS NULL)),
    CHECK((verdict IN ('waiting','not_sent'))=(baseline IS NULL)),
    CHECK(verdict NOT IN ('satisfied','already_met','mismatch') OR observation IS NOT NULL)
) STRICT, WITHOUT ROWID;
CREATE INDEX pending_feedback ON operation_feedback(point_id,deadline_ms) WHERE verdict IN ('waiting','pending');
CREATE UNIQUE INDEX active_feedback_point ON operation_feedback(point_id) WHERE verdict='pending';
CREATE TRIGGER feedback_not_sent AFTER UPDATE OF state ON control_operation WHEN new.state IN ('failedBeforeDispatch','cancelled','expired','protocolRejected','indeterminate','resolvedByOperator') BEGIN UPDATE operation_feedback SET verdict='not_sent' WHERE operation_id=new.operation_id AND verdict='waiting'; END;
CREATE TRIGGER immutable_feedback BEFORE UPDATE ON operation_feedback WHEN
    new.operation_id<>old.operation_id OR new.point_id<>old.point_id OR new.condition<>old.condition
    OR old.verdict NOT IN ('waiting','pending') OR (old.verdict='waiting' AND new.verdict NOT IN ('pending','not_sent'))
    OR (old.verdict='pending' AND (new.verdict IN ('waiting','not_sent','pending') OR new.baseline IS NOT old.baseline OR new.deadline_ms IS NOT old.deadline_ms))
    BEGIN SELECT RAISE(ABORT,'feedback evidence is immutable'); END;
CREATE TRIGGER retain_feedback BEFORE DELETE ON operation_feedback BEGIN SELECT RAISE(ABORT,'operation feedback is permanent'); END;
CREATE TABLE configuration_member (
    change_id TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK(revision>0),
    channel_id INTEGER NOT NULL,
    device_id INTEGER NOT NULL CHECK(device_id>0),
    kind TEXT NOT NULL CHECK(kind IN ('point','action')),
    target_id INTEGER NOT NULL CHECK(target_id>0),
    source_id TEXT,
    ordinal INTEGER CHECK(ordinal>0),
    business_key TEXT NOT NULL CHECK(length(CAST(business_key AS BLOB)) BETWEEN 1 AND 4096),
    rebind INTEGER NOT NULL CHECK(rebind IN (0,1)),
    collect INTEGER NOT NULL CHECK(collect IN (0,1) AND (collect=0 OR kind='point')),
    CHECK((source_id IS NOT NULL AND ordinal IS NOT NULL)
       OR (source_id IS NULL AND ordinal IS NULL AND collect=1 AND rebind=0)),
    PRIMARY KEY(change_id,channel_id,kind,target_id),
    FOREIGN KEY(change_id,channel_id,revision) REFERENCES configuration_change_channel(change_id,channel_id,desired) ON DELETE RESTRICT,
    FOREIGN KEY(source_id,ordinal) REFERENCES commissioning_candidate ON DELETE RESTRICT
) STRICT, WITHOUT ROWID;
CREATE INDEX member_acquisition ON configuration_member(source_id,ordinal) WHERE source_id IS NOT NULL;
CREATE TABLE commissioning_prune (
    source_id TEXT PRIMARY KEY NOT NULL REFERENCES commissioning_source ON DELETE CASCADE,
    high INTEGER NOT NULL DEFAULT 0 CHECK(high>=0),
    remaining INTEGER NOT NULL CHECK(remaining BETWEEN 1 AND 1000000)
) STRICT, WITHOUT ROWID;
CREATE TRIGGER queue_published_candidates AFTER UPDATE OF state ON commissioning_draft
WHEN OLD.state='editing' AND NEW.state='published' AND NEW.protocol IS NOT NULL
BEGIN
    INSERT INTO commissioning_prune(source_id,remaining)
    SELECT source_id,entries FROM commissioning_source
     WHERE draft_id=NEW.draft_id AND sealed=1 AND entries>0
       AND (asset_digest IS NOT NULL OR kind='revision')
       AND entries>(SELECT count(DISTINCT m.ordinal) FROM configuration_member AS m
                    WHERE m.source_id=commissioning_source.source_id);
END;
CREATE UNIQUE INDEX member_baseline ON configuration_member(channel_id,kind,target_id,revision DESC);
CREATE TRIGGER immutable_configuration_member BEFORE UPDATE ON configuration_member BEGIN SELECT RAISE(ABORT,'configuration provenance is immutable'); END;
CREATE TRIGGER retain_configuration_member BEFORE DELETE ON configuration_member
BEGIN SELECT RAISE(ABORT,'configuration provenance cannot be deleted'); END;
CREATE TRIGGER immutable_change_scope BEFORE UPDATE ON configuration_change_channel
BEGIN SELECT RAISE(ABORT,'configuration scope is immutable'); END;
CREATE INDEX member_collection ON configuration_member(change_id,channel_id,target_id,device_id) WHERE collect=1;
-- Logical accounting follows the actual owner rows, including cascade deletion.
-- Candidate pages update one source total after validating their exact charges.
-- Engineering originals and verification evidence retain independent quota owners.
CREATE TABLE commissioning_storage (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    drafts INTEGER NOT NULL DEFAULT 0 CHECK(drafts>=0),
    sources INTEGER NOT NULL DEFAULT 0 CHECK(sources>=0),
    worksheets INTEGER NOT NULL DEFAULT 0 CHECK(worksheets>=0),
    selections INTEGER NOT NULL DEFAULT 0 CHECK(selections>=0),
    previews INTEGER NOT NULL DEFAULT 0 CHECK(previews>=0),
    edits INTEGER NOT NULL DEFAULT 0 CHECK(edits>=0),
    history INTEGER NOT NULL DEFAULT 0 CHECK(history>=0),
    -- Subtotal only. Published sources still own their original charges, and
    -- no permanent record may masquerade as an active onboarding reservation.
    published INTEGER NOT NULL DEFAULT 0 CHECK(published BETWEEN 0 AND drafts+sources+worksheets+selections),
    used INTEGER GENERATED ALWAYS AS
        (drafts+sources+worksheets+selections+previews+edits+history) VIRTUAL
        CHECK(typeof(used)='integer' AND used>=0)
) STRICT;
INSERT INTO commissioning_storage(singleton) VALUES(1);
CREATE TRIGGER retain_commissioning_storage BEFORE DELETE ON commissioning_storage
BEGIN SELECT RAISE(ABORT,'commissioning storage owner is permanent'); END;
CREATE TRIGGER account_commissioning_draft_insert AFTER INSERT ON commissioning_draft
BEGIN
    UPDATE commissioning_storage
       SET published=published+CASE WHEN NEW.state='published' THEN octet_length(NEW.target)+256 ELSE 0 END,
           drafts=drafts+CASE WHEN NOT (NEW.protocol IS NULL AND NEW.state<>'published') THEN length(CAST(NEW.target AS BLOB))+256 ELSE 0 END,
           edits=edits+CASE WHEN NEW.protocol IS NULL AND NEW.state<>'published' THEN length(CAST(NEW.target AS BLOB))+256 ELSE 0 END
     WHERE singleton=1;
    SELECT RAISE(ABORT,'missing commissioning storage owner') WHERE changes()<>1;
END;
CREATE TRIGGER account_commissioning_draft_update AFTER UPDATE OF target,state,protocol ON commissioning_draft
BEGIN
    UPDATE commissioning_storage
       SET published=published+CASE WHEN OLD.state='editing' AND NEW.state='published' THEN
               octet_length(NEW.target)+256
               +coalesce((SELECT sum(charged_bytes) FROM commissioning_source
                           WHERE draft_id=NEW.draft_id AND sealed=1),0)
               +coalesce((SELECT octet_length(proposal)+128 FROM commissioning_iec61850
                           WHERE draft_id=NEW.draft_id),0)
               +coalesce((SELECT sum(octet_length(positions)+octet_length(choices)+128)
                            FROM commissioning_intent WHERE draft_id=NEW.draft_id),0)
               ELSE 0 END,
           drafts=drafts-CASE WHEN NOT (OLD.protocol IS NULL AND OLD.state<>'published') THEN length(CAST(OLD.target AS BLOB))+256 ELSE 0 END+CASE WHEN NOT (NEW.protocol IS NULL AND NEW.state<>'published') THEN length(CAST(NEW.target AS BLOB))+256 ELSE 0 END,
           edits=edits-CASE WHEN OLD.protocol IS NULL AND OLD.state<>'published' THEN length(CAST(OLD.target AS BLOB))+256 ELSE 0 END+CASE WHEN NEW.protocol IS NULL AND NEW.state<>'published' THEN length(CAST(NEW.target AS BLOB))+256 ELSE 0 END
     WHERE singleton=1;
    SELECT RAISE(ABORT,'missing commissioning storage owner') WHERE changes()<>1;
END;
CREATE TRIGGER account_commissioning_draft_delete AFTER DELETE ON commissioning_draft
BEGIN
    UPDATE commissioning_storage
       SET drafts=drafts-CASE WHEN NOT (OLD.protocol IS NULL AND OLD.state<>'published') THEN length(CAST(OLD.target AS BLOB))+256 ELSE 0 END,
           edits=edits-CASE WHEN OLD.protocol IS NULL AND OLD.state<>'published' THEN length(CAST(OLD.target AS BLOB))+256 ELSE 0 END
     WHERE singleton=1;
    SELECT RAISE(ABORT,'missing commissioning storage owner') WHERE changes()<>1;
END;
CREATE TRIGGER account_commissioning_source_insert AFTER INSERT ON commissioning_source
BEGIN
    UPDATE commissioning_storage
       SET sources=sources+NEW.charged_bytes,
           published=published+CASE WHEN NEW.sealed=1 AND EXISTS(
               SELECT 1 FROM commissioning_draft WHERE draft_id=NEW.draft_id AND state='published')
               THEN NEW.charged_bytes ELSE 0 END
     WHERE singleton=1;
    SELECT RAISE(ABORT,'missing commissioning storage owner') WHERE changes()<>1;
END;
CREATE TRIGGER account_commissioning_source_update AFTER UPDATE OF charged_bytes ON commissioning_source
BEGIN
    UPDATE commissioning_storage
       SET sources=sources-OLD.charged_bytes+NEW.charged_bytes,
           published=published+CASE WHEN OLD.sealed=1 AND EXISTS(
               SELECT 1 FROM commissioning_draft WHERE draft_id=OLD.draft_id AND state='published')
               THEN NEW.charged_bytes-OLD.charged_bytes ELSE 0 END
     WHERE singleton=1;
    SELECT RAISE(ABORT,'missing commissioning storage owner') WHERE changes()<>1;
END;
CREATE TRIGGER account_commissioning_source_delete AFTER DELETE ON commissioning_source
BEGIN
    UPDATE commissioning_storage SET sources=sources-(OLD.charged_bytes) WHERE singleton=1;
    SELECT RAISE(ABORT,'missing commissioning storage owner') WHERE changes()<>1;
END;
CREATE TRIGGER account_commissioning_iec61850_insert AFTER INSERT ON commissioning_iec61850
BEGIN
    UPDATE commissioning_storage SET worksheets=worksheets+(length(CAST(NEW.proposal AS BLOB))+128) WHERE singleton=1;
    SELECT RAISE(ABORT,'missing commissioning storage owner') WHERE changes()<>1;
END;
CREATE TRIGGER account_commissioning_iec61850_update AFTER UPDATE OF proposal ON commissioning_iec61850
BEGIN
    UPDATE commissioning_storage SET worksheets=worksheets-(length(CAST(OLD.proposal AS BLOB))+128)+(length(CAST(NEW.proposal AS BLOB))+128) WHERE singleton=1;
    SELECT RAISE(ABORT,'missing commissioning storage owner') WHERE changes()<>1;
END;
CREATE TRIGGER account_commissioning_iec61850_delete AFTER DELETE ON commissioning_iec61850
BEGIN
    UPDATE commissioning_storage SET worksheets=worksheets-(length(CAST(OLD.proposal AS BLOB))+128) WHERE singleton=1;
    SELECT RAISE(ABORT,'missing commissioning storage owner') WHERE changes()<>1;
END;
CREATE TRIGGER account_commissioning_intent_insert AFTER INSERT ON commissioning_intent
BEGIN
    UPDATE commissioning_storage SET selections=selections+(length(CAST(NEW.positions AS BLOB))+length(CAST(NEW.choices AS BLOB))+128) WHERE singleton=1;
    SELECT RAISE(ABORT,'missing commissioning storage owner') WHERE changes()<>1;
END;
CREATE TRIGGER account_commissioning_intent_update AFTER UPDATE OF positions,choices ON commissioning_intent
BEGIN
    UPDATE commissioning_storage SET selections=selections-(length(CAST(OLD.positions AS BLOB))+length(CAST(OLD.choices AS BLOB))+128)+(length(CAST(NEW.positions AS BLOB))+length(CAST(NEW.choices AS BLOB))+128) WHERE singleton=1;
    SELECT RAISE(ABORT,'missing commissioning storage owner') WHERE changes()<>1;
END;
CREATE TRIGGER account_commissioning_intent_delete AFTER DELETE ON commissioning_intent
BEGIN
    UPDATE commissioning_storage SET selections=selections-(length(CAST(OLD.positions AS BLOB))+length(CAST(OLD.choices AS BLOB))+128) WHERE singleton=1;
    SELECT RAISE(ABORT,'missing commissioning storage owner') WHERE changes()<>1;
END;
CREATE TRIGGER account_commissioning_preview_insert AFTER INSERT ON commissioning_preview
BEGIN
    UPDATE commissioning_storage
       SET previews=previews+CASE WHEN NOT (NEW.quick=1) THEN length(CAST(NEW.impact AS BLOB))+192 ELSE 0 END,
           edits=edits+CASE WHEN NEW.quick=1 THEN length(CAST(NEW.impact AS BLOB))+192 ELSE 0 END
     WHERE singleton=1;
    SELECT RAISE(ABORT,'missing commissioning storage owner') WHERE changes()<>1;
END;
CREATE TRIGGER account_commissioning_preview_update AFTER UPDATE OF impact,quick ON commissioning_preview
BEGIN
    UPDATE commissioning_storage
       SET previews=previews-CASE WHEN NOT (OLD.quick=1) THEN length(CAST(OLD.impact AS BLOB))+192 ELSE 0 END+CASE WHEN NOT (NEW.quick=1) THEN length(CAST(NEW.impact AS BLOB))+192 ELSE 0 END,
           edits=edits-CASE WHEN OLD.quick=1 THEN length(CAST(OLD.impact AS BLOB))+192 ELSE 0 END+CASE WHEN NEW.quick=1 THEN length(CAST(NEW.impact AS BLOB))+192 ELSE 0 END
     WHERE singleton=1;
    SELECT RAISE(ABORT,'missing commissioning storage owner') WHERE changes()<>1;
END;
CREATE TRIGGER account_commissioning_preview_delete AFTER DELETE ON commissioning_preview
BEGIN
    UPDATE commissioning_storage
       SET previews=previews-CASE WHEN NOT (OLD.quick=1) THEN length(CAST(OLD.impact AS BLOB))+192 ELSE 0 END,
           edits=edits-CASE WHEN OLD.quick=1 THEN length(CAST(OLD.impact AS BLOB))+192 ELSE 0 END
     WHERE singleton=1;
    SELECT RAISE(ABORT,'missing commissioning storage owner') WHERE changes()<>1;
END;
CREATE TRIGGER account_commissioning_comparison_insert AFTER INSERT ON commissioning_comparison
BEGIN
    UPDATE commissioning_storage SET previews=previews+(length(CAST(NEW.body AS BLOB))+128) WHERE singleton=1;
    SELECT RAISE(ABORT,'missing commissioning storage owner') WHERE changes()<>1;
END;
CREATE TRIGGER account_commissioning_comparison_update AFTER UPDATE OF body ON commissioning_comparison
BEGIN
    UPDATE commissioning_storage SET previews=previews-(length(CAST(OLD.body AS BLOB))+128)+(length(CAST(NEW.body AS BLOB))+128) WHERE singleton=1;
    SELECT RAISE(ABORT,'missing commissioning storage owner') WHERE changes()<>1;
END;
CREATE TRIGGER account_commissioning_comparison_delete AFTER DELETE ON commissioning_comparison
BEGIN
    UPDATE commissioning_storage SET previews=previews-(length(CAST(OLD.body AS BLOB))+128) WHERE singleton=1;
    SELECT RAISE(ABORT,'missing commissioning storage owner') WHERE changes()<>1;
END;
CREATE TRIGGER account_commissioning_edit_insert AFTER INSERT ON commissioning_edit
BEGIN
    UPDATE commissioning_storage SET edits=edits+(length(NEW.command)+96) WHERE singleton=1;
    SELECT RAISE(ABORT,'missing commissioning storage owner') WHERE changes()<>1;
END;
CREATE TRIGGER account_commissioning_edit_update AFTER UPDATE OF command ON commissioning_edit
BEGIN
    UPDATE commissioning_storage SET edits=edits-(length(OLD.command)+96)+(length(NEW.command)+96) WHERE singleton=1;
    SELECT RAISE(ABORT,'missing commissioning storage owner') WHERE changes()<>1;
END;
CREATE TRIGGER account_commissioning_edit_delete AFTER DELETE ON commissioning_edit
BEGIN
    UPDATE commissioning_storage SET edits=edits-(length(OLD.command)+96) WHERE singleton=1;
    SELECT RAISE(ABORT,'missing commissioning storage owner') WHERE changes()<>1;
END;
CREATE TRIGGER account_channel_revision_insert AFTER INSERT ON channel_revision
BEGIN
    UPDATE commissioning_storage SET history=history+(length(NEW.content)+160) WHERE singleton=1;
    SELECT RAISE(ABORT,'missing commissioning storage owner') WHERE changes()<>1;
END;
CREATE TRIGGER account_configuration_member_insert AFTER INSERT ON configuration_member
BEGIN
    UPDATE commissioning_storage SET history=history+(length(CAST(NEW.business_key AS BLOB))+coalesce(length(NEW.source_id),0)+128) WHERE singleton=1;
    SELECT RAISE(ABORT,'missing commissioning storage owner') WHERE changes()<>1;
END;
CREATE TRIGGER account_configuration_change_insert AFTER INSERT ON configuration_change
BEGIN
    UPDATE commissioning_storage SET history=history+(256) WHERE singleton=1;
    SELECT RAISE(ABORT,'missing commissioning storage owner') WHERE changes()<>1;
END;
CREATE TRIGGER account_configuration_change_channel_insert AFTER INSERT ON configuration_change_channel
BEGIN
    UPDATE commissioning_storage SET history=history+(length(CAST(NEW.applications AS BLOB))+128) WHERE singleton=1;
    SELECT RAISE(ABORT,'missing commissioning storage owner') WHERE changes()<>1;
END;
CREATE TRIGGER immutable_published_change BEFORE UPDATE ON configuration_change
BEGIN SELECT RAISE(ABORT,'published change is immutable'); END;
CREATE TRIGGER retain_published_change BEFORE DELETE ON configuration_change
BEGIN SELECT RAISE(ABORT,'published change cannot be deleted'); END;
CREATE TRIGGER retain_change_scope BEFORE DELETE ON configuration_change_channel
BEGIN SELECT RAISE(ABORT,'configuration scope cannot be deleted'); END;
CREATE TABLE verification_storage (
    owner INTEGER PRIMARY KEY CHECK(owner=1),
    used INTEGER NOT NULL CHECK(used>=0)
) STRICT;
CREATE TABLE verification_run (
    run_id TEXT PRIMARY KEY CHECK(length(run_id)=36),
    change_id TEXT NOT NULL,
    channel_id INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    attempt INTEGER NOT NULL,
    predecessor TEXT REFERENCES verification_run ON DELETE RESTRICT,
    started_ms INTEGER NOT NULL,
    deadline_ms INTEGER NOT NULL CHECK(deadline_ms>started_ms),
    scope TEXT NOT NULL CHECK(json_valid(scope) AND length(CAST(scope AS BLOB))<=262144),
    expected INTEGER NOT NULL CHECK(expected BETWEEN 1 AND 1000000),
    observed INTEGER NOT NULL DEFAULT 0 CHECK(observed BETWEEN 0 AND expected),
    qualified INTEGER NOT NULL DEFAULT 0 CHECK(qualified BETWEEN 0 AND observed),
    retained_bytes INTEGER NOT NULL DEFAULT 0 CHECK(retained_bytes>=0),
    state TEXT NOT NULL CHECK(state IN ('active','complete','partial','interrupted')),
    gaps INTEGER NOT NULL CHECK(gaps>=0),
    finished_ms INTEGER,
    CHECK((state='active')=(finished_ms IS NULL)),
    CHECK(state<>'complete' OR (expected=qualified AND gaps=0)),
    FOREIGN KEY(change_id,channel_id,revision) REFERENCES configuration_change_channel(change_id,channel_id,desired) ON DELETE RESTRICT,
    FOREIGN KEY(channel_id,revision,attempt) REFERENCES activation_attempt(channel_id,revision,attempt) ON DELETE RESTRICT
) STRICT, WITHOUT ROWID;
CREATE INDEX verification_change ON verification_run(change_id,channel_id,started_ms DESC,run_id DESC);
CREATE UNIQUE INDEX verification_owner ON verification_run(channel_id) WHERE state='active';
CREATE TABLE verification_evidence (
    seq INTEGER PRIMARY KEY,
    run_id TEXT NOT NULL REFERENCES verification_run ON DELETE RESTRICT,
    point_id INTEGER NOT NULL CHECK(point_id>0),
    app_id INTEGER NOT NULL CHECK(app_id>=0),
    field TEXT NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('first','qualified','delivery','observed','conflict','gap')),
    sample_key TEXT NOT NULL CHECK(length(sample_key) BETWEEN 1 AND 256),
    qualified INTEGER NOT NULL CHECK(qualified IN (0,1) AND (qualified=0 OR kind IN ('first','qualified'))),
    fact BLOB NOT NULL CHECK(length(fact)>0),
    content_bytes INTEGER NOT NULL CHECK(content_bytes BETWEEN length(fact) AND 262144),
    content_digest TEXT NOT NULL CHECK(length(content_digest)=64 AND content_digest NOT GLOB '*[^0-9a-f]*'),
    delivery_id TEXT CHECK(delivery_id IS NULL OR length(delivery_id)=36),
    encoding TEXT NOT NULL DEFAULT 'pending' CHECK(encoding IN ('pending','literal','zstd')),
    charge INTEGER GENERATED ALWAYS AS (length(fact)+length(CAST(field AS BLOB))+length(CAST(sample_key AS BLOB))+256) VIRTUAL,
    observed_ms INTEGER NOT NULL,
    CHECK((kind IN ('first','qualified'))=(app_id=0 AND field='')),
    CHECK(kind<>'qualified' OR qualified=1),
    CHECK((kind='delivery')=(delivery_id IS NOT NULL)),
    CHECK((encoding='zstd')=(length(fact)<content_bytes)),
    CHECK(encoding='zstd' OR json_valid(CAST(fact AS TEXT))),
    CHECK(delivery_id IS NULL OR encoding='zstd' OR delivery_id IS json_extract(CAST(fact AS TEXT),'$.delivery_id')),
    UNIQUE(run_id,point_id,app_id,field,kind,sample_key)
) STRICT;
CREATE UNIQUE INDEX verification_samples ON verification_evidence(run_id,point_id,kind) WHERE app_id=0;
CREATE INDEX verification_paths ON verification_evidence(run_id,app_id,kind,point_id);
CREATE UNIQUE INDEX inspection_identity ON verification_evidence(run_id,sample_key)
    WHERE app_id>0 AND instr(sample_key,'/')=0;
CREATE INDEX verification_pending ON verification_evidence(run_id,seq) WHERE encoding='pending';
CREATE TABLE verification_compaction (
    run_id TEXT PRIMARY KEY NOT NULL REFERENCES verification_run ON DELETE RESTRICT
) STRICT, WITHOUT ROWID;
CREATE TRIGGER queue_verification_compaction AFTER UPDATE OF state ON verification_run
WHEN OLD.state='active' AND NEW.state<>'active'
BEGIN
    INSERT INTO verification_compaction(run_id) VALUES(NEW.run_id);
END;
CREATE TRIGGER protect_verification_evidence BEFORE UPDATE ON verification_evidence
WHEN OLD.encoding<>'pending' OR NEW.encoding='pending' OR NEW.seq<>OLD.seq
    OR NEW.run_id<>OLD.run_id OR NEW.point_id<>OLD.point_id OR NEW.app_id<>OLD.app_id
    OR NEW.field<>OLD.field OR NEW.kind<>OLD.kind OR NEW.sample_key<>OLD.sample_key
    OR NEW.qualified<>OLD.qualified OR NEW.observed_ms<>OLD.observed_ms
    OR NEW.content_bytes<>OLD.content_bytes OR NEW.content_digest<>OLD.content_digest
    OR NEW.delivery_id IS NOT OLD.delivery_id OR (NEW.encoding='literal' AND NEW.fact<>OLD.fact)
    OR NOT EXISTS(SELECT 1 FROM verification_run AS r WHERE r.run_id=OLD.run_id AND r.state<>'active')
BEGIN
    SELECT RAISE(ABORT,'verification original is immutable');
END;
CREATE TRIGGER retain_verification_evidence BEFORE DELETE ON verification_evidence
BEGIN
    SELECT RAISE(ABORT,'verification history is immutable');
END;
