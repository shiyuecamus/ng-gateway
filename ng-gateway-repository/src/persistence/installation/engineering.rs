//! The sole engineering catalog baseline for an empty boot database.

use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseTransaction, DbErr, Statement};

/// Install the immutable source catalog without any previous-schema migration.
pub(super) async fn create(db: &DatabaseTransaction) -> Result<(), DbErr> {
    for sql in [
        "CREATE TABLE engineering_asset (digest TEXT PRIMARY KEY NOT NULL CHECK(length(digest)=64 AND digest NOT GLOB '*[^0-9a-f]*'), size_bytes INTEGER NOT NULL CHECK(size_bytes>0), source_json TEXT NOT NULL CHECK(length(CAST(source_json AS BLOB))<=4096 AND json_valid(source_json) AND json_extract(source_json,'$.kind') IN ('scl','mms','draftMms','nsd','document')), imported_by TEXT NOT NULL CHECK(length(imported_by)>0 AND length(imported_by)<=256), created_at TEXT NOT NULL)",
        "CREATE TRIGGER engineering_asset_immutable BEFORE UPDATE ON engineering_asset BEGIN SELECT RAISE(ABORT,'engineering source identity is immutable'); END",
        "CREATE TABLE engineering_publication_capacity (singleton INTEGER PRIMARY KEY NOT NULL CHECK(singleton=1), used_count INTEGER NOT NULL CHECK(typeof(used_count)='integer' AND used_count>=0), used_bytes INTEGER NOT NULL CHECK(typeof(used_bytes)='integer' AND used_bytes>=0))",
        "INSERT INTO engineering_publication_capacity(singleton,used_count,used_bytes) VALUES(1,0,0)",
        "CREATE TABLE engineering_publication (channel_id INTEGER NOT NULL REFERENCES channel(id) ON DELETE CASCADE, desired_revision INTEGER NOT NULL CHECK(typeof(desired_revision)='integer' AND desired_revision>0), base_revision INTEGER NULL CHECK(base_revision IS NULL OR (typeof(base_revision)='integer' AND base_revision>0 AND base_revision+1=desired_revision)), source_digest TEXT NOT NULL REFERENCES engineering_asset(digest) ON DELETE RESTRICT, preview_digest TEXT NOT NULL CHECK(length(preview_digest)=64 AND preview_digest NOT GLOB '*[^0-9a-f]*'), published_by TEXT NOT NULL CHECK(length(published_by)>0 AND length(CAST(published_by AS BLOB))<=256), worksheet_id TEXT NOT NULL REFERENCES commissioning_iec61850(source_id) ON DELETE RESTRICT, contract_json TEXT NOT NULL CHECK(json_valid(contract_json) AND length(CAST(contract_json AS BLOB))<=131072), charged_bytes INTEGER NOT NULL CHECK(typeof(charged_bytes)='integer' AND charged_bytes>=length(CAST(contract_json AS BLOB))+length(CAST(published_by AS BLOB))+512), created_at TEXT NOT NULL CHECK(julianday(created_at) IS NOT NULL), PRIMARY KEY(channel_id,desired_revision))",
        "CREATE TRIGGER engineering_publication_revision BEFORE INSERT ON engineering_publication WHEN NOT EXISTS(SELECT 1 FROM channel_configuration WHERE channel_id=NEW.channel_id AND desired_revision=NEW.desired_revision AND state='pending') BEGIN SELECT RAISE(ABORT,'publication requires its committed candidate desired revision'); END",
        "CREATE TRIGGER engineering_publication_immutable BEFORE UPDATE ON engineering_publication BEGIN SELECT RAISE(ABORT,'engineering publication evidence is immutable'); END",
        "CREATE TRIGGER engineering_publication_documents BEFORE INSERT ON engineering_publication WHEN EXISTS(SELECT 1 FROM json_each(NEW.contract_json,'$.documents') d WHERE NOT EXISTS(SELECT 1 FROM engineering_asset a WHERE a.digest=json_extract(d.value,'$.digest') AND (json_extract(a.source_json,'$.kind')='document' OR (json_extract(a.source_json,'$.kind')='nsd' AND json_type(d.value,'$.roles')='array' AND json_array_length(d.value,'$.roles')=1 AND json_extract(d.value,'$.roles[0]')='standardReference')))) BEGIN SELECT RAISE(ABORT,'IED declarations require durable supporting documents or explicit NSD standard references'); END",
        "CREATE TABLE engineering_publication_document (channel_id INTEGER NOT NULL, desired_revision INTEGER NOT NULL, digest TEXT NOT NULL REFERENCES engineering_asset(digest) ON DELETE RESTRICT, PRIMARY KEY(channel_id,desired_revision,digest), FOREIGN KEY(channel_id,desired_revision) REFERENCES engineering_publication(channel_id,desired_revision) ON DELETE CASCADE)",
        "CREATE TRIGGER engineering_publication_document_immutable BEFORE UPDATE ON engineering_publication_document BEGIN SELECT RAISE(ABORT,'IED document references are immutable'); END",
        "CREATE TRIGGER engineering_publication_document_delete BEFORE DELETE ON engineering_publication_document WHEN EXISTS(SELECT 1 FROM engineering_publication WHERE channel_id=OLD.channel_id AND desired_revision=OLD.desired_revision) BEGIN SELECT RAISE(ABORT,'IED document references remain owned by their publication'); END",
        "CREATE TRIGGER engineering_publication_document_declared BEFORE INSERT ON engineering_publication_document WHEN NOT EXISTS(SELECT 1 FROM engineering_publication p,json_each(p.contract_json,'$.documents') d WHERE p.channel_id=NEW.channel_id AND p.desired_revision=NEW.desired_revision AND json_extract(d.value,'$.digest')=NEW.digest) BEGIN SELECT RAISE(ABORT,'IED document must belong to the exact published contract'); END",
        "CREATE TABLE engineering_publication_dependency (channel_id INTEGER NOT NULL, desired_revision INTEGER NOT NULL, digest TEXT NOT NULL REFERENCES engineering_asset(digest) ON DELETE RESTRICT, source_json TEXT NOT NULL CHECK(json_valid(source_json) AND length(CAST(source_json AS BLOB))<=4096), PRIMARY KEY(channel_id,desired_revision,digest), FOREIGN KEY(channel_id,desired_revision) REFERENCES engineering_publication(channel_id,desired_revision) ON DELETE CASCADE)",
        "CREATE TRIGGER engineering_publication_dependency_immutable BEFORE UPDATE ON engineering_publication_dependency BEGIN SELECT RAISE(ABORT,'publication source dependencies are immutable'); END",
        "CREATE TRIGGER engineering_publication_dependency_original BEFORE INSERT ON engineering_publication_dependency WHEN NOT EXISTS(SELECT 1 FROM engineering_asset a WHERE a.digest=NEW.digest AND a.source_json=NEW.source_json) BEGIN SELECT RAISE(ABORT,'publication dependency must retain exact durable original provenance'); END",
        "CREATE TRIGGER engineering_publication_dependency_delete BEFORE DELETE ON engineering_publication_dependency WHEN EXISTS(SELECT 1 FROM engineering_publication WHERE channel_id=OLD.channel_id AND desired_revision=OLD.desired_revision) BEGIN SELECT RAISE(ABORT,'source dependencies remain owned by their publication'); END",
        "CREATE TRIGGER engineering_publication_delete AFTER DELETE ON engineering_publication BEGIN UPDATE engineering_publication_capacity SET used_count=used_count-1,used_bytes=used_bytes-OLD.charged_bytes WHERE singleton=1; END",
    ] {
        db.execute_raw(Statement::from_string(DatabaseBackend::Sqlite, sql)).await?;
    }
    db.execute_unprepared(
        r#"
CREATE TABLE engineering_asset_usage (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    assets INTEGER NOT NULL DEFAULT 0 CHECK(assets>=0),
    bytes INTEGER NOT NULL DEFAULT 0 CHECK(bytes>=0)
) STRICT;
INSERT INTO engineering_asset_usage(singleton) VALUES(1);
CREATE TRIGGER retain_engineering_usage BEFORE DELETE ON engineering_asset_usage
BEGIN SELECT RAISE(ABORT,'engineering storage owner is permanent'); END;
CREATE TRIGGER register_engineering_usage AFTER INSERT ON engineering_asset
BEGIN
    UPDATE engineering_asset_usage SET assets=assets+1,bytes=bytes+NEW.size_bytes WHERE singleton=1;
    SELECT RAISE(ABORT,'missing engineering storage owner') WHERE changes()<>1;
END;
CREATE TRIGGER release_engineering_usage AFTER DELETE ON engineering_asset
BEGIN
    UPDATE engineering_asset_usage SET assets=assets-1,bytes=bytes-OLD.size_bytes WHERE singleton=1;
    SELECT RAISE(ABORT,'missing engineering storage owner') WHERE changes()<>1;
END;
"#,
    )
    .await?;
    Ok(())
}
