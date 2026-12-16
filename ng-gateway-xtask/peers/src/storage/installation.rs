//! SQLite operations restricted to an identified, freshly initialized verification installation.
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
    io::{ErrorKind as StdErrorKind, Read},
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
