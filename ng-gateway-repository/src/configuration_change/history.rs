//! Immutable channel versions shared by maintenance and commissioning.
//! Only the caller committing the matching, validated topology can seal a version.

use super::ChannelTopology;
use crate::{
    persistence::driver::{Column, Entity},
    writer::fingerprint::bounded_json,
};
use ng_gateway_domain::{
    domain::commissioning::{check_public_config, published_sources},
    error::{
        engineering::EngineeringError,
        storage::{StorageError, WriterError},
        NGError, NGResult,
    },
};
use ng_gateway_models::commissioning::Protocol;
use ng_gateway_runtime::admission::ByteLease;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseTransaction, EntityTrait, QueryFilter,
    QuerySelect, Statement,
};
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Instant,
};

/// Preserve only protocols with an engineering version lifecycle.
pub(crate) async fn drivers(
    tx: &DatabaseTransaction,
    ids: BTreeSet<i32>,
) -> NGResult<BTreeMap<i32, Protocol>> {
    let mut protocols = BTreeMap::new();
    for group in ids.into_iter().collect::<Vec<_>>().chunks(256) {
        let rows = Entity::find()
            .select_only()
            .columns([Column::Id, Column::DriverType])
            .filter(Column::Id.is_in(group.iter().copied()))
            .into_tuple::<(i32, String)>()
            .all(tx)
            .await
            .map_err(StorageError::database)?;
        protocols.extend(
            rows.into_iter().filter_map(|(id, kind)| {
                kind.parse::<Protocol>().ok().map(|protocol| (id, protocol))
            }),
        );
    }
    Ok(protocols)
}

/// A version is independent of native handles. Credentials must remain local references.
#[derive(Serialize)]
pub(crate) struct Revision<'a, O, G> {
    pub(crate) topology: &'a ChannelTopology,
    pub(crate) origins: &'a [O],
    pub(crate) grants: &'a [G],
}

impl<O: Serialize, G: Serialize> Revision<'_, O, G> {
    /// The byte lease is owned through submission, including when an HTTP waiter disappears.
    pub(crate) fn encode(
        self,
        protocol: Protocol,
        credit: &mut ByteLease,
        limit: usize,
        deadline: Option<Instant>,
    ) -> NGResult<Archive> {
        let (digest, bytes) = bounded_json(&self, limit).map_err(|_| WriterError::TooLarge)?;
        published_sources(protocol, &self.topology.channel.driver_config)?;
        for (device, points, _) in &self.topology.devices {
            if let Some(config) = device.driver_config.as_ref() {
                check_public_config(config)?;
            }
            for point in points {
                check_public_config(&point.driver_config)?;
            }
        }
        let mut original = credit
            .budget()
            .reserve(bytes)
            .ok_or(WriterError::Capacity)?;
        let mut content = Vec::new();
        content
            .try_reserve_exact(bytes)
            .map_err(|_| WriterError::Capacity)?;
        serde_json::to_writer(&mut content, &self)?;
        if content.len() != bytes {
            return Err(WriterError::TooLarge.into());
        }
        let checkpoint = || {
            if deadline.is_some_and(|end| Instant::now() >= end) {
                Err(EngineeringError::Deadline.into())
            } else {
                Ok(())
            }
        };
        let stored = if let Some(frame) =
            crate::commissioning::archive::compress(&content, credit.budget(), checkpoint)?
        {
            let data = frame.as_ref();
            if !credit.grow(data.len()) {
                return Err(WriterError::Capacity.into());
            }
            let mut stored = Vec::new();
            stored
                .try_reserve_exact(data.len())
                .map_err(|_| WriterError::Capacity)?;
            stored.extend_from_slice(data);
            stored
        } else {
            if !credit.merge(&mut original) {
                return Err(WriterError::Capacity.into());
            }
            content
        };
        checkpoint()?;
        Ok(Archive {
            content: stored,
            digest,
            original_bytes: bytes,
        })
    }
}

/// Complete bytes prepared outside the SQLite writer transaction.
pub(crate) struct Archive {
    content: Vec<u8>,
    original_bytes: usize,
    digest: [u8; 32],
}

impl Archive {
    /// Actual BLOB length charged by SQLite, distinct from retained vector capacity.
    pub(crate) fn stored_bytes(&self) -> usize {
        self.content.len()
    }

    pub(crate) fn bytes(&self) -> usize {
        self.content.capacity()
    }

    /// Insert only. A conflicting revision invalidates and rolls back the whole change.
    pub(crate) async fn seal(
        self,
        tx: &DatabaseTransaction,
        channel: i32,
        revision: i64,
        fingerprint: [u8; 32],
        restored_from: Option<i64>,
    ) -> NGResult<()> {
        // Preserve ownership of the large BLOB. SeaQuery 1.0.2 raw_query!
        // borrows and clones every binding before constructing its Statement.
        let bytes = i64::try_from(self.original_bytes)?;
        let now = crate::commissioning::now_ms();
        let result=tx.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,r#"
            INSERT INTO channel_revision(
                channel_id,revision,topology_digest,content_digest,content,content_bytes,created_ms,restored_from)
            VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
        "#,[
            channel.into(),revision.into(),fingerprint.to_vec().into(),self.digest.to_vec().into(),
            self.content.into(),bytes.into(),now.into(),restored_from.into()
        ])).await.map_err(StorageError::database)?;
        if result.rows_affected() != 1 {
            return Err(NGError::ConfigurationConflict(
                "channel revision was not sealed".into(),
            ));
        }
        Ok(())
    }
}
