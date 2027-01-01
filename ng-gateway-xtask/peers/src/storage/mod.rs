//! Read bounded facts from the disposable host's own SQLite file.
use anyhow::{ensure, Context, Result as AnyhowResult};
use rusqlite::{types::ValueRef, Connection, OpenFlags, MAIN_DB};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{self, OpenOptions},
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    str,
    time::Duration,
};
use uuid::Uuid;

pub(super) mod installation;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Point {
    device: u64,
    inode: u64,
    point: i64,
}

fn identify(path: &Path, device: u64, inode: u64) -> AnyhowResult<()> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_file()
            && path.canonicalize()? == path
            && meta.dev() == device
            && meta.ino() == inode,
        "The selected file does not belong to this run"
    );
    Ok(())
}

/// Caller provides kernel identity and point number. The path and SELECT are fixed.
pub(super) fn inspect_point() -> AnyhowResult<()> {
    let request: Point = request()?;
    ensure!(request.point > 0, "Invalid point number");
    let file = env::current_dir()?.join("data/ng-gateway.db");
    let db = read_only(
        &file,
        FileId {
            device: request.device,
            inode: request.inode,
        },
    )?;
    let result = {
        let mut statement =
            db.prepare("SELECT unit,min_value,max_value,driver_config FROM point WHERE id=?1")?;
        let mut rows = statement.query([request.point])?;
        let row = rows.next()?.context("No installed point")?;
        let config = match row.get_ref(3)? {
            ValueRef::Text(bytes) | ValueRef::Blob(bytes) if bytes.len() <= 65536 => {
                serde_json::from_slice::<Value>(bytes)?
            }
            _ => anyhow::bail!("Invalid point configuration"),
        };
        let endpoint = |index: usize| -> AnyhowResult<Value> {
            let stored = row.get::<_, String>(index)?;
            if let Some(text) = stored.strip_prefix("i:") {
                ensure!(
                    text.parse::<i128>()?.to_string() == text,
                    "Non-canonical integer bound"
                );
                Ok(json!(text))
            } else {
                let text = stored
                    .strip_prefix("f:")
                    .context("Invalid bound encoding")?;
                let bits = u64::from_str_radix(text, 16)?;
                let n = f64::from_bits(bits);
                ensure!(
                    n.is_finite() && format!("{bits:016x}") == text,
                    "Invalid real bound"
                );
                Ok(json!(n))
            }
        };
        let observed = json!({"unit":row.get::<_,String>(0)?,"min_value":endpoint(1)?,
            "max_value":endpoint(2)?,"driver_config":config});
        ensure!(rows.next()?.is_none(), "Duplicate point identity");
        observed
    };
    db.close().map_err(|(_, error)| error)?;
    identify(&file, request.device, request.inode)?;
    println!("{}", serde_json::to_string(&result)?);
    Ok(())
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileId {
    device: u64,
    inode: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    database: FileId,
    source: FileId,
}

/// At most the active run and one prior run can be resident in the lifecycle journal.
pub(super) fn lifecycle_rows(
    file: &Path,
    device: u64,
    inode: u64,
) -> AnyhowResult<Vec<(u8, String, Option<u64>)>> {
    let db = read_only(file, FileId { device, inode })?;
    let mut results = Vec::new();
    {
        let mut rows = db.prepare(
            "SELECT slot,run_id,publication_wakes FROM gateway_run ORDER BY slot LIMIT 3",
        )?;
        let mut selected = rows.query([])?;
        while let Some(row) = selected.next()? {
            let slot = row.get::<_, u8>(0)?;
            let key = row.get::<_, String>(1)?;
            let wakes = row
                .get::<_, Option<i64>>(2)?
                .map(u64::try_from)
                .transpose()?;
            ensure!(
                slot <= 1
                    && usize::from(slot) == results.len()
                    && Uuid::parse_str(&key)?.to_string() == key
                    && results.iter().all(|(_, id, _)| id != &key),
                "Invalid lifecycle record"
            );
            results.push((slot, key, wakes));
        }
    }
    db.close().map_err(|(_, error)| error)?;
    identify(file, device, inode)?;
    Ok(results)
}

pub(super) fn gateway_runs() -> AnyhowResult<()> {
    let input: FileId = request()?;
    let file = env::current_dir()?.join("data/ng-gateway.db");
    println!(
        "{}",
        serde_json::to_string(&lifecycle_rows(&file, input.device, input.inode)?)?
    );
    Ok(())
}

fn read_only(file: &Path, id: FileId) -> AnyhowResult<Connection> {
    identify(file, id.device, id.inode)?;
    let db = Connection::open_with_flags(
        file,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NOFOLLOW
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    ensure!(
        db.is_readonly(MAIN_DB)?,
        "Unexpected writable SQLite connection"
    );
    db.busy_timeout(Duration::from_secs(2))?;
    identify(file, id.device, id.inode)?;
    Ok(db)
}

pub(super) fn request<T: DeserializeOwned>() -> AnyhowResult<T> {
    const REQUEST_BYTES: u64 = 1024;
    let mut raw = Vec::new();
    io::stdin().take(REQUEST_BYTES + 1).read_to_end(&mut raw)?;
    ensure!(
        raw.len() as u64 <= REQUEST_BYTES,
        "Oversized storage request"
    );
    Ok(serde_json::from_slice(&raw)?)
}

/// Match the writer's startup TOML limit independently and reject a replacement during observation.
fn source_hash(path: &Path, id: FileId) -> AnyhowResult<[u8; 32]> {
    const MAX_CONFIG_BYTES: u64 = 4 * 1024 * 1024;
    identify(path, id.device, id.inode)?;
    let source = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = source.metadata()?;
    ensure!(
        meta.is_file()
            && meta.dev() == id.device
            && meta.ino() == id.inode
            && meta.len() <= MAX_CONFIG_BYTES,
        "Invalid journal source"
    );
    let mut data = Vec::new();
    source.take(MAX_CONFIG_BYTES + 1).read_to_end(&mut data)?;
    ensure!(
        data.len() as u64 == meta.len(),
        "Quota source changed during observation"
    );
    identify(path, id.device, id.inode)?;
    Ok(Sha256::digest(&data).into())
}

#[derive(Serialize)]
struct Change {
    operation_id: String,
    actor_id: i64,
    request_id: String,
    phase: i64,
    intent: String,
    applied_owner: Option<String>,
    applied_revision: Option<String>,
    created_at_ms: i64,
    updated_at_ms: i64,
}

/// The disposable installation has a single edit. Observe the second row to reject contamination.
pub(super) fn quota_journal() -> AnyhowResult<()> {
    let Journal { database, source } = request()?;
    let root = env::current_dir()?;
    let config = root.join("gateway.toml");
    let file = root.join("data/ng-gateway.db");
    let hash = source_hash(&config, source)?;
    let db = read_only(&file, database)?;
    let mut changes = Vec::new();
    {
        let mut query=db.prepare("SELECT operation_id,actor_id,request_id,phase,intent,applied_owner,
            applied_revision,created_at_ms,updated_at_ms FROM resource_quota_change ORDER BY operation_id LIMIT 2")?;
        let mut rows = query.query([])?;
        if let Some(row) = rows.next()? {
            for (column, max_chars) in [(0, 36), (2, 36), (4, 4096), (5, 36), (6, 20)] {
                match row.get_ref(column)? {
                    ValueRef::Text(s)
                        if s.len() <= max_chars * 4
                            && str::from_utf8(s)?.chars().count() <= max_chars => {}
                    ValueRef::Null if matches!(column, 5 | 6) => {}
                    _ => anyhow::bail!("Invalid quota journal field {column}"),
                }
            }
            changes.push(Change {
                operation_id: row.get(0)?,
                actor_id: row.get(1)?,
                request_id: row.get(2)?,
                phase: row.get(3)?,
                intent: row.get(4)?,
                applied_owner: row.get(5)?,
                applied_revision: row.get(6)?,
                created_at_ms: row.get(7)?,
                updated_at_ms: row.get(8)?,
            });
            ensure!(
                rows.next()?.is_none(),
                "Multiple quota changes in the isolated journal"
            );
        }
    }
    db.close().map_err(|(_, error)| error)?;
    identify(&file, database.device, database.inode)?;
    ensure!(
        source_hash(&config, source)? == hash,
        "Quota source changed during query"
    );
    println!("{}", json!({"sourceHash":hex::encode(hash),"rows":changes}));
    Ok(())
}
