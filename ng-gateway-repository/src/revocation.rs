//! Complete CRL transactions on the original installed SQLite pool.

use chrono::Utc;
use ng_gateway_sdk::revocation::{CrlGeneration, CrlNumber};
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction, DbErr, Statement,
    TransactionTrait,
};
use std::collections::BTreeSet;

/// One precise rejection remains distinct from a database/commit fault.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// SQLite or persisted-state failure requires the host to fence its admission cache.
    #[error("revocation storage failed: {0}")]
    Storage(#[from] DbErr),
    /// The complete candidate would erase already accepted revocation knowledge.
    #[error("CRL generation rollback")]
    Rollback,
    /// A generation cannot name two different signed originals.
    #[error("CRL generation has conflicting content")]
    Conflict,
    /// No existing scope is evicted to accommodate another issuer.
    #[error("revocation scope capacity exhausted")]
    Capacity,
    /// Unknown/duplicated scope or invalid time facts are not admitted.
    #[error("invalid complete CRL generation set")]
    Invalid,
    /// Persisted malformed evidence cannot be treated as an empty or older floor.
    #[error("persisted CRL generation is corrupt")]
    Corrupt,
}

/// The original boot catalog handle for loading and committing the durable revocation floor.
pub struct RevocationStore {
    db: DatabaseConnection,
}

impl RevocationStore {
    pub(crate) fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }

    /// Load a bounded startup snapshot, preserving expired generations as historical floors.
    pub async fn list(&self, maximum: usize) -> Result<Vec<CrlGeneration>, Error> {
        let rows = self.db.query_all_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
            "SELECT scope,number,fingerprint,this_update,next_update FROM security_crl_generation ORDER BY scope LIMIT ?",
            [i64::try_from(maximum.checked_add(1).ok_or(Error::Capacity)?).map_err(|_| Error::Capacity)?.into()])).await?;
        if rows.len() > maximum {
            return Err(Error::Capacity);
        }
        rows.into_iter()
            .map(|row| {
                let scope = row.try_get::<String>("", "scope")?;
                let fingerprint = row.try_get::<String>("", "fingerprint")?;
                let number = row.try_get::<String>("", "number")?;
                let parsed = number.parse::<CrlNumber>().map_err(|_| Error::Corrupt)?;
                let this_update = row.try_get("", "this_update")?;
                let next_update = row.try_get("", "next_update")?;
                if this_update >= next_update {
                    return Err(Error::Invalid);
                }
                Ok(CrlGeneration {
                    scope: digest(&scope)?,
                    number: parsed,
                    fingerprint: digest(&fingerprint)?,
                    this_update,
                    next_update,
                })
            })
            .collect()
    }

    /// Validate and persist a complete batch in one transaction before the caller publishes it.
    pub async fn admit(&self, generations: &[CrlGeneration], maximum: usize) -> Result<(), Error> {
        let transaction = self.db.begin().await?;
        if let Err(cause) =
            Self::admit_in(&transaction, generations, maximum, Utc::now().timestamp()).await
        {
            transaction.rollback().await?;
            return Err(cause);
        }
        transaction.commit().await?;
        Ok(())
    }

    // Validate all candidates before the first row is updated in this transaction.
    async fn admit_in(
        db: &DatabaseTransaction,
        generations: &[CrlGeneration],
        maximum: usize,
        now: i64,
    ) -> Result<(), Error> {
        if generations.is_empty() || generations.len() > 256 {
            return Err(Error::Invalid);
        }
        let mut scopes = BTreeSet::new();
        let mut changes = Vec::new();
        let count = db
            .query_one_raw(Statement::from_string(
                DatabaseBackend::Sqlite,
                "SELECT COUNT(*) AS count FROM security_crl_generation",
            ))
            .await?
            .ok_or(Error::Invalid)?
            .try_get::<i64>("", "count")?;
        let mut count = usize::try_from(count).map_err(|_| Error::Invalid)?;
        for candidate in generations {
            candidate.validate(now).map_err(|_| Error::Invalid)?;
            if !scopes.insert(candidate.scope) {
                return Err(Error::Corrupt);
            }
            let scope = hex::encode(candidate.scope);
            let previous = db.query_one_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
                "SELECT number,fingerprint,this_update,next_update FROM security_crl_generation WHERE scope=?",[scope.clone().into()])).await?;
            if let Some(previous) = previous {
                let number: CrlNumber = previous
                    .try_get::<String>("", "number")?
                    .parse()
                    .map_err(|_| Error::Corrupt)?;
                let fingerprint: String = previous.try_get("", "fingerprint")?;
                let update: i64 = previous.try_get("", "this_update")?;
                let next: i64 = previous.try_get("", "next_update")?;
                if candidate.number < number || candidate.this_update < update {
                    return Err(Error::Rollback);
                }
                if candidate.number == number {
                    if hex::encode(candidate.fingerprint) != fingerprint
                        || candidate.this_update != update
                        || candidate.next_update != next
                    {
                        return Err(Error::Conflict);
                    }
                    continue;
                }
            } else {
                count = count.checked_add(1).ok_or(Error::Capacity)?;
                if count > maximum {
                    return Err(Error::Capacity);
                }
            }
            changes.push((scope, *candidate));
        }
        for (scope, candidate) in changes {
            db.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
                "INSERT INTO security_crl_generation(scope,number,fingerprint,this_update,next_update) VALUES(?,?,?,?,?) ON CONFLICT(scope) DO UPDATE SET number=excluded.number,fingerprint=excluded.fingerprint,this_update=excluded.this_update,next_update=excluded.next_update",
                [scope.into(),candidate.number.to_string().into(),hex::encode(candidate.fingerprint).into(),candidate.this_update.into(),candidate.next_update.into()])).await?;
        }
        Ok(())
    }
}

/// Reject malformed persisted hashes instead of granting an unverified issuer identity.
fn digest(value: &str) -> Result<[u8; 32], Error> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(Error::Invalid);
    }
    let mut bytes = [0; 32];
    hex::decode_to_slice(value, &mut bytes).map_err(|_| Error::Invalid)?;
    Ok(bytes)
}
