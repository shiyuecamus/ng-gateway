//! SQLite operations restricted to an identified, freshly initialized verification installation.
pub(crate) mod events;

use super::{identify, read_only, FileId};
use anyhow::{ensure, Context, Result as AnyhowResult};
use rusqlite::{
    types::FromSqlError, Connection, OpenFlags, Result as SqliteResult, TransactionBehavior,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    env::{self, consts},
    fs::{self, File},
    io::{BufWriter, ErrorKind as StdErrorKind, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Role {
    Driver,
    Plugin,
}

impl Role {
    pub(crate) const ALL: [Self; 2] = [Self::Driver, Self::Plugin];
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Driver => "driver",
            Self::Plugin => "plugin",
        }
    }
    pub(crate) fn binary(self) -> String {
        let base = match self {
            Self::Driver => "libng_driver_modbus",
            Self::Plugin => "libng_plugin_thingsboard",
        };
        format!("{base}{}", consts::DLL_SUFFIX)
    }
    pub(crate) fn folder(self) -> PathBuf {
        PathBuf::from(format!("{}s/custom", self.name()))
    }
}

#[derive(Serialize, Deserialize, Eq, PartialEq)]
pub(crate) struct Installed {
    pub(crate) id: i64,
    pub(crate) path: String,
    pub(crate) sha256: String,
}

pub(crate) struct Installation {
    root: PathBuf,
    file: PathBuf,
    id: FileId,
}

fn digest(file: &Path) -> AnyhowResult<String> {
    let mut data = File::open(file)?;
    let mut sha = Sha256::new();
    let mut buffer = [0; 65536];
    loop {
        let n = data.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        sha.update(&buffer[..n]);
    }
    Ok(hex::encode(sha.finalize()))
}

impl Installation {
    pub(crate) fn open(device: u64, inode: u64, owner: &str) -> AnyhowResult<Self> {
        let root = env::current_dir()?;
        let id = Uuid::parse_str(owner)?;
        let marker = root.join(".verification-installation");
        ensure!(
            id.simple().to_string() == owner
                && root.file_name().is_some_and(|s| s == owner)
                && marker.canonicalize()? == marker
                && marker.metadata()?.len() == 32
                && fs::read_to_string(&marker)? == owner,
            "Missing private installation owner"
        );
        let file = root.join("data/ng-gateway.db");
        identify(&file, device, inode)?;
        Ok(Self {
            root,
            file,
            id: FileId { device, inode },
        })
    }
    fn writable(&self) -> AnyhowResult<Connection> {
        identify(&self.file, self.id.device, self.id.inode)?;
        let db = Connection::open_with_flags(
            &self.file,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NOFOLLOW
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        db.busy_timeout(Duration::from_secs(5))?;
        identify(&self.file, self.id.device, self.id.inode)?;
        Ok(db)
    }
    pub(crate) fn rows(&self, role: Role, sha: &str) -> AnyhowResult<Option<Installed>> {
        let db = read_only(&self.file, self.id)?;
        let query = format!(
            "SELECT id,path,checksum FROM {} WHERE checksum=?1 AND source=1 LIMIT 2",
            role.name()
        );
        let result = {
            let mut stmt = db.prepare(&query)?;
            let mut records = stmt.query([sha])?;
            let record = records
                .next()?
                .map(|row| -> SqliteResult<Installed> {
                    Ok(Installed {
                        id: row.get(0)?,
                        path: row.get(1)?,
                        sha256: row.get(2)?,
                    })
                })
                .transpose()?;
            ensure!(records.next()?.is_none(), "Duplicate native registration");
            record
        };
        if let Some(item) = &result {
            let path = self.root.join(&item.path);
            ensure!(
                item.id > 0
                    && item.sha256 == sha
                    && path.parent() == Some(self.root.join(role.folder()).as_path())
                    && path.canonicalize()? == path
                    && digest(&path)? == sha,
                "Registered native artifact is absent or changed"
            );
        }
        Ok(result)
    }
    pub(crate) fn hold(&self, role: Role) -> AnyhowResult<Lock> {
        let db = self.writable()?;
        db.execute_batch("BEGIN IMMEDIATE")?;
        let lock = Lock { db, role };
        lock.uncommitted()?;
        Ok(lock)
    }

    /// Deliberately corrupt one value, never a schema. Capture everything needed for
    /// compensation before releasing the write transaction.
    pub(crate) fn corrupt(&self) -> AnyhowResult<Corruption> {
        let mut db = self.writable()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let schema = catalogue(&tx)?;
        let prior = revision(&tx)?;
        let (id,text):(i64,String)=tx.query_row(
            "SELECT p.id,p.v1 FROM casbin p JOIN role r ON r.code=p.v0 WHERE r.status=0 AND typeof(p.v1)='text' ORDER BY p.id LIMIT 1",
            [],|r|Ok((r.get(0)?,r.get(1)?)))?;
        ensure!(
            tx.execute("UPDATE casbin SET v1=CAST(x'ff' AS TEXT) WHERE id=?1", [id])? == 1,
            "Missing test rule"
        );
        let changed = revision(&tx)?;
        ensure!(changed > prior, "Policy revision did not advance");
        tx.commit()?;
        Ok(Corruption {
            db,
            id,
            text,
            schema,
            prior,
            changed,
        })
    }
    pub(crate) fn malformed(&self, fault: &Corruption) -> AnyhowResult<()> {
        let reader = read_only(&self.file, self.id)?;
        let (kind, bytes): (String, String) = reader.query_row(
            "SELECT typeof(v1),hex(v1) FROM casbin WHERE id=?1",
            [fault.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        ensure!(
            kind == "text" && bytes == "FF",
            "The isolated policy was not malformed text"
        );
        let mut stmt = reader.prepare("SELECT v1 FROM casbin WHERE id=?1")?;
        let mut rows = stmt.query([fault.id])?;
        let row = rows.next()?.context("No changed rule")?;
        ensure!(
            matches!(row.get_ref(0)?.as_str(), Err(FromSqlError::Utf8Error(_))),
            "Invalid policy unexpectedly decoded"
        );
        Ok(())
    }
    pub(crate) fn spool(role: Role) -> AnyhowResult<u64> {
        let mut total = 0u64;
        let folder = role.folder();
        if !folder.try_exists()? {
            return Ok(0);
        }
        ensure!(
            folder.canonicalize()? == env::current_dir()?.join(&folder),
            "Spool directory redirected"
        );
        for file in folder.read_dir()? {
            let item = file?;
            if item
                .file_name()
                .as_encoded_bytes()
                .starts_with(format!("ng-{}-", role.name()).as_bytes())
            {
                match item.path().symlink_metadata() {
                    Ok(meta) => {
                        ensure!(meta.is_file(), "Invalid multipart spool");
                        total = total.checked_add(meta.len()).context("Oversized upload")?;
                    }
                    Err(e) if e.kind() == StdErrorKind::NotFound => continue,
                    Err(e) => return Err(e.into()),
                }
            }
        }
        Ok(total)
    }
}

pub(crate) struct Lock {
    db: Connection,
    role: Role,
}

impl Lock {
    pub(crate) fn uncommitted(&self) -> AnyhowResult<()> {
        let count: i64 = self.db.query_row(
            &format!("SELECT count(*) FROM {} WHERE source=1", self.role.name()),
            [],
            |r| r.get(0),
        )?;
        ensure!(
            !self.db.is_autocommit() && count == 0,
            "An installation was already committed"
        );
        Ok(())
    }
    pub(crate) fn release(self) -> AnyhowResult<()> {
        self.db.execute_batch("ROLLBACK")?;
        self.db.close().map_err(|(_, e)| e.into())
    }
}

fn revision(db: &Connection) -> AnyhowResult<i64> {
    Ok(db.query_row(
        "SELECT revision FROM auth_policy_state WHERE id=1",
        [],
        |r| r.get(0),
    )?)
}

type Catalog = Vec<(String, String, String, Option<String>)>;

fn catalogue(db: &Connection) -> AnyhowResult<Catalog> {
    let mut stmt =
        db.prepare("SELECT type,name,tbl_name,sql FROM sqlite_schema ORDER BY type,name")?;
    let rows = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<SqliteResult<Vec<_>>>()?;
    Ok(rows)
}

pub(crate) struct Corruption {
    db: Connection,
    id: i64,
    text: String,
    schema: Catalog,
    pub(crate) prior: i64,
    pub(crate) changed: i64,
}

impl Corruption {
    pub(crate) fn restore(mut self) -> AnyhowResult<i64> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure!(
            tx.execute(
                "UPDATE casbin SET v1=?1 WHERE id=?2 AND typeof(v1)='text' AND hex(v1)='FF'",
                rusqlite::params![self.text, self.id]
            )? == 1,
            "Refusing to replace unrelated rule bytes"
        );
        let restored = revision(&tx)?;
        let original: String =
            tx.query_row("SELECT v1 FROM casbin WHERE id=?1", [self.id], |r| r.get(0))?;
        ensure!(
            restored > self.changed && original == self.text && catalogue(&tx)? == self.schema,
            "Policy compensation differs from original"
        );
        tx.commit()?;
        Ok(restored)
    }
}

impl Installation {
    /// Capture independent SQL coordinates from the installed channel, not the draft.
    pub(crate) fn commissioning_coordinates(
        &self,
        points: u32,
        file: &Path,
        control_port: Option<u16>,
        polling_ports: &[u16],
    ) -> AnyhowResult<Option<i32>> {
        let db = read_only(
            &self.file,
            FileId {
                device: self.id.device,
                inode: self.id.inode,
            },
        )?;
        let mut file = BufWriter::new(File::create_new(file)?);
        let mut statement=db.prepare("
            SELECT c.id,d.id,p.id,c.driver_config ->> '$.port',d.driver_config ->> '$.ca',
                   p.driver_config ->> '$.ioa',p.driver_config ->> '$.typeId',
                   p.data_type,p.access_mode,p.key,c.name,d.device_name,
                   c.driver_config ->> '$.host',p.driver_config ->> '$.write.ioa',
                   p.driver_config ->> '$.write.typeId',p.driver_config ->> '$.write.controlMode',
                   driver.driver_type,c.driver_config ->> '$.connection.port',d.driver_config ->> '$.slaveId',
                   p.driver_config ->> '$.address',p.driver_config ->> '$.functionCode',
                   p.driver_config ->> '$.quantity',c.driver_config ->> '$.connection.host'
              FROM point p JOIN device d ON d.id=p.device_id JOIN channel c ON c.id=d.channel_id
              JOIN driver ON driver.id=c.driver_id
             WHERE c.status=0 AND d.status=0 ORDER BY p.id LIMIT 100001")?;
        let mut rows = statement.query([])?;
        let mut count = 0u32;
        let mut controlled = None;
        while let Some(row) = rows.next()? {
            let channel: i32 = row.get(0)?;
            let device: i32 = row.get(1)?;
            let point: i32 = row.get(2)?;
            let scalar: i32 = row.get(7)?;
            let access: i32 = row.get(8)?;
            let key: String = row.get(9)?;
            let (port, station_address, position): (u16, u16, u32) =
                match row.get::<_, String>(16)?.as_str() {
                    "iec104" => {
                        ensure!(
                            row.get::<_, i32>(6)? == 11
                                && scalar == 3
                                && row.get::<_, String>(12)? == "127.0.0.1"
                                && !polling_ports.contains(&row.get(3)?),
                            "Unexpected IEC station or point type"
                        );
                        (row.get(3)?, row.get(4)?, row.get(5)?)
                    }
                    "modbus" => {
                        ensure!(
                            row.get::<_, i32>(20)? == 3
                                && row.get::<_, i32>(21)? == 1
                                && scalar == 4
                                && access == 0
                                && row.get::<_, String>(22)? == "127.0.0.1"
                                && polling_ports.contains(&row.get(17)?),
                            "Unregistered polling endpoint or register type"
                        );
                        (row.get(17)?, row.get(18)?, row.get(19)?)
                    }
                    other => anyhow::bail!("Unexpected driver {other}"),
                };
            let write = row.get::<_, Option<i32>>(13)?;
            match control_port {
                Some(p) if key == "p_0_0_1" => {
                    ensure!(
                        access == 2
                            && p == port
                            && station_address == 100
                            && position == 1
                            && write == Some(65001)
                            && row.get::<_, i32>(14)? == 49
                            && row.get::<_, String>(15)? == "direct"
                            && controlled.replace(point).is_none(),
                        "Unexpected installed loopback setpoint"
                    );
                }
                _ => ensure!(
                    access == 0 && write.is_none(),
                    "Unapproved writable coordinate"
                ),
            }
            let name = row.get::<_, String>(10)?;
            let station = row.get::<_, String>(11)?;
            ensure!(
                [&key, &name, &station]
                    .into_iter()
                    .all(|s| s.len() <= 64
                        && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')),
                "Malformed installed coordinate"
            );
            writeln!(
                file,
                "{}\t{}\t{}\t{}\t{}\t{}\t{key}\t{name}\t{station}",
                channel, device, point, port, station_address, position
            )?;
            count += 1;
        }
        file.flush()?;
        drop(rows);
        drop(statement);
        db.close().map_err(|(_, error)| error)?;
        identify(&self.file, self.id.device, self.id.inode)?;
        ensure!(
            count == points,
            "Installed {count} points, expected {points}"
        );
        ensure!(
            controlled.is_some() == control_port.is_some(),
            "Missing local control fixture"
        );
        Ok(controlled)
    }
}

/// Resolve the actual committed change and every installed coordinate a second
/// time after the drain. An HTTP response alone cannot prove an in-session edit.
#[derive(Serialize)]
pub(crate) struct Extension {
    change_id: Uuid,
    draft_id: Uuid,
    draft_rev: u64,
    preview_id: Uuid,
    preview_digest: String,
    committed_ms: u64,
    source: Uuid,
    boot_id: Uuid,
    run_id: Uuid,
    strategy: String,
    channel: i32,
    device: i32,
    point: i32,
    station: i32,
    ioa: i32,
    key: String,
}

impl Installation {
    pub(crate) fn extension(&self, change_id: Uuid) -> AnyhowResult<Extension> {
        let db = read_only(
            &self.file,
            FileId {
                device: self.id.device,
                inode: self.id.inode,
            },
        )?;
        let mut query = db.prepare(
            "SELECT c.strategy, c.channel_id, d.id AS device, p.id AS point,
                    json_extract(d.driver_config,'$.ca') AS station,
                    json_extract(p.driver_config,'$.ioa') AS ioa, p.key,
                    r.change_id, r.draft_id, r.draft_revision, r.preview_id,
                    r.preview_digest, r.committed_ms, m.source_id, a.boot_id, v.run_id
               FROM configuration_change AS r
               JOIN configuration_change_channel AS c USING (change_id)
               JOIN channel_configuration AS h ON h.channel_id=c.channel_id
               JOIN configuration_member AS m ON c.channel_id=m.channel_id AND c.change_id=m.change_id
               JOIN commissioning_source AS s ON s.source_id=m.source_id AND s.draft_id=r.draft_id
               JOIN point AS p ON p.id=m.target_id AND p.device_id=m.device_id
               JOIN device AS d ON d.id=m.device_id AND d.channel_id=c.channel_id
               JOIN verification_run AS v ON v.change_id=c.change_id AND v.channel_id=c.channel_id
                    AND v.revision=c.desired
               JOIN activation_attempt AS a ON a.channel_id=v.channel_id
                    AND a.revision=v.revision AND a.attempt=v.attempt
              WHERE c.change_id=? AND c.prior_desired=1 AND c.prior_applied=1 AND c.desired=2
                AND h.desired_revision=2 AND h.applied_revision=2 AND h.state='active'
                AND m.kind='point' AND m.collect=1 AND m.rebind=0 AND m.ordinal=1
                AND s.sealed=1 AND s.entries=1 AND a.attempt=1 AND a.phase='active'
                AND v.predecessor IS NULL AND v.expected=1 AND v.observed=0 AND v.gaps=0
                AND p.access_mode=0 AND p.data_type=3 AND json_extract(p.driver_config,'$.typeId')=11
              LIMIT 2"
        )?;
        let mut rows = query.query([change_id.to_string()])?;
        let row = rows.next()?.context("Missing extension revision")?;
        let result = Extension {
            change_id: row.get::<_, String>("change_id")?.parse()?,
            draft_id: row.get::<_, String>("draft_id")?.parse()?,
            draft_rev: u64::try_from(row.get::<_, i64>("draft_revision")?)?,
            preview_id: row.get::<_, String>("preview_id")?.parse()?,
            preview_digest: hex::encode(row.get::<_, [u8; 32]>("preview_digest")?),
            committed_ms: u64::try_from(row.get::<_, i64>("committed_ms")?)?,
            source: row.get::<_, String>("source_id")?.parse()?,
            boot_id: row.get::<_, String>("boot_id")?.parse()?,
            run_id: row.get::<_, String>("run_id")?.parse()?,
            strategy: row.get("strategy")?,
            channel: row.get("channel_id")?,
            device: row.get("device")?,
            point: row.get("point")?,
            station: row.get("station")?,
            ioa: row.get("ioa")?,
            key: row.get("key")?,
        };
        ensure!(rows.next()?.is_none(), "Ambiguous extension receipt");
        drop(rows);
        drop(query);
        db.close().map_err(|(_, e)| e)?;
        identify(&self.file, self.id.device, self.id.inode)?;
        Ok(result)
    }
}
