use std::{io, mem::size_of};

use bytes::Bytes;

use super::{
    proto::{EncryptionKeys, KeyValue},
    Metadata,
};
use crate::executor::PayloadAdmission;

#[derive(Clone, Copy)]
pub(crate) enum BackingMeasure {
    Existing,
    Cloned,
}

impl BackingMeasure {
    fn bytes(self, len: usize, capacity: usize) -> usize {
        match self {
            Self::Existing => capacity,
            Self::Cloned => len,
        }
    }

    fn string(self, value: &String) -> usize {
        self.bytes(value.len(), value.capacity())
    }

    fn vector<T>(self, value: &Vec<T>) -> Option<usize> {
        self.bytes(value.len(), value.capacity())
            .checked_mul(size_of::<T>())
    }

    fn properties(self, properties: &Vec<KeyValue>) -> Option<usize> {
        properties.iter().try_fold(
            self.vector(properties)?,
            |bytes, KeyValue { key, value }| {
                bytes
                    .checked_add(self.string(key))?
                    .checked_add(self.string(value))
            },
        )
    }
}

impl Metadata {
    /// Measure the retained allocations or the allocations created by the generated Clone.
    pub(crate) fn heap_bytes(&self, measure: BackingMeasure) -> Option<usize> {
        let Self {
            producer_name,
            properties,
            replicated_from,
            partition_key,
            replicate_to,
            encryption_keys,
            encryption_algo,
            encryption_param,
            schema_version,
            ordering_key,
            uuid,
            sequence_id: _,
            publish_time: _,
            compression: _,
            uncompressed_size: _,
            num_messages_in_batch: _,
            event_time: _,
            partition_key_b64_encoded: _,
            deliver_at_time: _,
            marker_type: _,
            txnid_least_bits: _,
            txnid_most_bits: _,
            highest_sequence_id: _,
            null_value: _,
            num_chunks_from_msg: _,
            total_chunk_msg_size: _,
            chunk_id: _,
            null_partition_key: _,
        } = self;
        let mut bytes = [
            measure.string(producer_name),
            measure.properties(properties)?,
            replicated_from
                .as_ref()
                .map_or(0, |value| measure.string(value)),
            partition_key
                .as_ref()
                .map_or(0, |value| measure.string(value)),
            encryption_algo
                .as_ref()
                .map_or(0, |value| measure.string(value)),
            encryption_param
                .as_ref()
                .map_or(Some(0), |value| measure.vector(value))?,
            schema_version
                .as_ref()
                .map_or(Some(0), |value| measure.vector(value))?,
            ordering_key
                .as_ref()
                .map_or(Some(0), |value| measure.vector(value))?,
            uuid.as_ref().map_or(0, |value| measure.string(value)),
            measure.vector(replicate_to)?,
            measure.vector(encryption_keys)?,
        ]
        .into_iter()
        .try_fold(0usize, usize::checked_add)?;
        for target in replicate_to {
            bytes = bytes.checked_add(measure.string(target))?;
        }
        for EncryptionKeys {
            key,
            value,
            metadata,
        } in encryption_keys
        {
            bytes = bytes
                .checked_add(measure.string(key))?
                .checked_add(measure.vector(value)?)?
                .checked_add(measure.properties(metadata)?)?;
        }
        Some(bytes)
    }
}

pub(crate) fn admit_metadata(
    admission: Option<&PayloadAdmission>,
    bytes: impl FnOnce() -> Option<usize>,
) -> io::Result<Option<Bytes>> {
    let Some(admit) = admission else {
        return Ok(None);
    };
    let bytes = bytes().ok_or_else(|| io::Error::from(io::ErrorKind::OutOfMemory))?;
    if bytes == 0 {
        return Ok(None);
    }
    admit(bytes).map(Some)
}
