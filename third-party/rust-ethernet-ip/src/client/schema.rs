//! Bounded public metadata work under the original logical operation.
use crate::protocol::cip::symbol::SymbolPage;
use crate::{
    error::{EtherNetIpError, Result},
    udt::{TagAttributes, UdtDefinition},
};
use std::mem::size_of;

/// Independent cumulative metadata wire, examined-record, and exchange limits.
/// These do not claim to measure allocator internals or whole-process RSS.
#[derive(Debug, Clone, Copy)]
pub struct SchemaLimits {
    /// Cumulative complete CPF request and response body bytes per logical operation.
    pub max_bytes: usize,
    /// Cumulative examined Symbol and Template member records per logical operation.
    pub max_entries: usize,
    /// Physical metadata requests issued under the original authority and deadline.
    pub max_exchanges: usize,
}
impl Default for SchemaLimits {
    fn default() -> Self {
        Self {
            max_bytes: 1024 * 1024,
            max_entries: 16_384,
            max_exchanges: 256,
        }
    }
}
impl SchemaLimits {
    /// Reject zero capacities before registration or metadata work.
    pub fn validate(self) -> Result<Self> {
        if self.max_bytes == 0 || self.max_entries == 0 || self.max_exchanges == 0 {
            return Err(EtherNetIpError::Protocol(
                "Zero native schema capacity".into(),
            ));
        }
        Ok(self)
    }
    /// Reserve retained public cache data plus one full old/new model replacement peak.
    /// Wire buffers, operation counters and caller-owned returned values are separate domains.
    pub fn storage_bytes(self) -> Result<usize> {
        self.validate()?;
        self.max_bytes
            .checked_mul(2)
            .and_then(|bytes| {
                bytes.checked_add(
                    size_of::<std::sync::Mutex<CacheUsage>>()
                        + size_of::<tokio::sync::Mutex<Option<super::controller::Revision>>>()
                        + size_of::<std::sync::Mutex<super::qualified::QualifiedMetadata>>()
                        + 6 * size_of::<usize>(),
                )
            })
            .ok_or_else(|| {
                EtherNetIpError::Protocol("Schema cache storage capacity overflow".into())
            })
    }

    pub(super) fn template_model(
        self,
        data: &[u8],
        members: usize,
        tag_name: &str,
    ) -> Result<usize> {
        let member_bytes = members.checked_mul(8).ok_or_else(overflow)?;
        let names = data
            .get(member_bytes..)
            .ok_or_else(|| EtherNetIpError::Protocol("Truncated template member section".into()))?;
        let mut bytes = (size_of::<UdtDefinition>() + size_of::<String>())
            .checked_add(tag_name.len().checked_mul(2).ok_or_else(overflow)?)
            .and_then(|bytes| bytes.checked_add(member_bytes))
            .ok_or_else(overflow)?;
        for (index, name) in names.split(|byte| *byte == 0).enumerate() {
            std::str::from_utf8(name).map_err(|_| {
                EtherNetIpError::Protocol("Invalid UTF-8 in template metadata name".into())
            })?;
            // Official parser materializes every NUL-separated string before selecting members.
            bytes = bytes
                .checked_add(3 * size_of::<String>())
                .and_then(|bytes| {
                    bytes.checked_add(name.len().checked_mul(if index == 0 { 2 } else { 1 })?)
                })
                .ok_or_else(overflow)?;
            if index > 0 && index <= members {
                bytes = bytes
                    .checked_add(3 * size_of::<crate::udt::UdtMember>())
                    .ok_or_else(overflow)?;
            }
            if bytes > self.max_bytes {
                return Err(EtherNetIpError::MetadataCapacity {
                    resource: "template model bytes",
                    limit: self.max_bytes,
                });
            }
        }
        Ok(bytes)
    }

    pub(super) fn template(
        self,
        bytes: usize,
        members: usize,
        structure_bytes: usize,
    ) -> Result<()> {
        if bytes > self.max_bytes || structure_bytes > self.max_bytes {
            return Err(EtherNetIpError::MetadataCapacity {
                resource: "template bytes",
                limit: self.max_bytes,
            });
        }
        if members > self.max_entries {
            return Err(EtherNetIpError::MetadataCapacity {
                resource: "template members",
                limit: self.max_entries,
            });
        }
        if members
            .checked_mul(8)
            .is_none_or(|required| required > bytes)
        {
            return Err(EtherNetIpError::Protocol(
                "Template member records exceed definition bytes".into(),
            ));
        }
        Ok(())
    }
}
#[derive(Default, Clone, Copy)]
pub(super) struct Work {
    bytes: usize,
    entries: usize,
    exchanges: usize,
    model_bytes: usize,
}
impl Work {
    pub(super) fn admit_model(&mut self, limits: SchemaLimits, bytes: usize) -> Result<()> {
        let total = self
            .model_bytes
            .checked_add(bytes)
            .filter(|total| *total <= limits.max_bytes)
            .ok_or(EtherNetIpError::MetadataCapacity {
                resource: "metadata model work bytes",
                limit: limits.max_bytes,
            })?;
        self.model_bytes = total;
        Ok(())
    }
    pub(super) fn admit(
        &mut self,
        limits: SchemaLimits,
        exchanges: usize,
        bytes: usize,
        entries: usize,
    ) -> Result<()> {
        let next = |used: usize, add: usize, limit: usize, resource| {
            used.checked_add(add)
                .filter(|value| *value <= limit)
                .ok_or(EtherNetIpError::MetadataCapacity { resource, limit })
        };
        let new_bytes = next(self.bytes, bytes, limits.max_bytes, "wire bytes")?;
        let new_entries = next(
            self.entries,
            entries,
            limits.max_entries,
            "examined records",
        )?;
        let new_exchanges = next(self.exchanges, exchanges, limits.max_exchanges, "exchanges")?;
        self.bytes = new_bytes;
        self.entries = new_entries;
        self.exchanges = new_exchanges;
        Ok(())
    }
}

/// Actual native cache owners; no detached residency registry.
#[derive(Clone, Copy)]
pub(super) enum CacheFamily {
    Tags,
    Udt,
    Arrays,
    Qualified,
}
impl CacheFamily {
    fn index(self) -> usize {
        match self {
            Self::Tags => 0,
            Self::Udt => 1,
            Self::Arrays => 2,
            Self::Qualified => 3,
        }
    }
}
#[derive(Clone, Copy, Default)]
pub(super) struct Footprint {
    bytes: usize,
    entries: usize,
}
impl Footprint {
    pub(super) fn new(bytes: usize, entries: usize) -> Self {
        Self { bytes, entries }
    }
    pub(super) fn bytes(self) -> usize {
        self.bytes
    }
    pub(super) fn subtract(self, other: Self) -> Result<Self> {
        Ok(Self {
            bytes: self.bytes.checked_sub(other.bytes).ok_or_else(overflow)?,
            entries: self
                .entries
                .checked_sub(other.entries)
                .ok_or_else(overflow)?,
        })
    }
    pub(super) fn sum(self, other: Self) -> Result<Self> {
        Ok(Self {
            bytes: self.bytes.checked_add(other.bytes).ok_or_else(overflow)?,
            entries: self
                .entries
                .checked_add(other.entries)
                .ok_or_else(overflow)?,
        })
    }
}
fn overflow() -> EtherNetIpError {
    EtherNetIpError::Protocol("Schema public data layout overflow".into())
}
/// The payload of every retained entry is charged before clone/insert; unrelated family
/// usage remains held while an invalidated owner is waiting for its actual clear.
#[derive(Default)]
pub(super) struct CacheUsage {
    families: [Footprint; 4],
}
impl CacheUsage {
    pub(super) fn replace(
        &mut self,
        limits: SchemaLimits,
        family: CacheFamily,
        removed: Footprint,
        added: Footprint,
    ) -> Result<()> {
        let index = family.index();
        let current = self.families[index];
        let replacement = Footprint {
            bytes: current
                .bytes
                .checked_sub(removed.bytes)
                .ok_or_else(overflow)?
                .checked_add(added.bytes)
                .ok_or_else(overflow)?,
            entries: current
                .entries
                .checked_sub(removed.entries)
                .ok_or_else(overflow)?
                .checked_add(added.entries)
                .ok_or_else(overflow)?,
        };
        let total = self
            .families
            .iter()
            .enumerate()
            .try_fold(Footprint::default(), |sum, (i, value)| {
                sum.sum(if i == index { replacement } else { *value })
            })?;
        if total.bytes > limits.max_bytes {
            return Err(EtherNetIpError::MetadataCapacity {
                resource: "retained cache bytes",
                limit: limits.max_bytes,
            });
        }
        if total.entries > limits.max_entries {
            return Err(EtherNetIpError::MetadataCapacity {
                resource: "retained cache entries",
                limit: limits.max_entries,
            });
        }
        self.families[index] = replacement;
        Ok(())
    }
    pub(super) fn clear(&mut self, family: CacheFamily) {
        self.families[family.index()] = Footprint::default();
    }
}
pub(super) fn attributes(value: &TagAttributes) -> Result<Footprint> {
    let scope = if let crate::udt::TagScope::Program(name) = &value.scope {
        name.len()
    } else {
        0
    };
    let bytes = (size_of::<TagAttributes>() + size_of::<String>())
        .checked_add(2usize.checked_mul(value.name.len()).ok_or_else(overflow)?)
        .and_then(|bytes| bytes.checked_add(value.data_type_name.len()))
        .and_then(|bytes| bytes.checked_add(scope))
        .and_then(|bytes| bytes.checked_add(value.dimensions.len().checked_mul(size_of::<u32>())?))
        .ok_or_else(overflow)?;
    Ok(Footprint::new(bytes, 1))
}
pub(super) fn definition(value: &UdtDefinition) -> Result<Footprint> {
    let bytes = value.members.iter().try_fold(
        (size_of::<UdtDefinition>() + size_of::<String>())
            .checked_add(value.name.len().checked_mul(2).ok_or_else(overflow)?)
            .ok_or_else(overflow)?,
        |bytes, member| {
            bytes
                .checked_add(size_of::<crate::udt::UdtMember>())
                .and_then(|bytes| bytes.checked_add(member.name.len()))
                .ok_or_else(overflow)
        },
    )?;
    Ok(Footprint::new(
        bytes,
        value.members.len().checked_add(1).ok_or_else(overflow)?,
    ))
}

/// Public tag model and owned vector/string payload; private HashMap buckets are outside B.
pub(super) fn tag(name: &str, value: &crate::tag_manager::TagMetadata) -> Result<Footprint> {
    let array_dimensions = value
        .array_info
        .as_ref()
        .map_or(0, |array| array.dimensions.len());
    let dimensions = value
        .dimensions
        .len()
        .checked_add(array_dimensions)
        .and_then(|count| count.checked_mul(size_of::<u32>()))
        .ok_or_else(overflow)?;
    Ok(Footprint::new(
        (size_of::<crate::tag_manager::TagMetadata>() + size_of::<String>())
            .checked_add(name.len())
            .and_then(|bytes| bytes.checked_add(dimensions))
            .ok_or_else(overflow)?,
        1,
    ))
}

/// The legacy TagManager format has a leading count; inspect before its owned parser/drill-down.
impl SchemaLimits {
    /// Admit original parser/cache/dedup growth from complete native records, not a count prefix.
    pub(super) fn symbol_page_model(self, page: SymbolPage<'_>) -> Result<usize> {
        if page.record_count() > self.max_entries {
            return Err(EtherNetIpError::MetadataCapacity {
                resource: "examined records",
                limit: self.max_entries,
            });
        }
        page.records().try_fold(0usize, |bytes, record| {
            if record.name.len() > crate::tag_manager::SYMBOL_METADATA_NAME_BYTES {
                return Err(EtherNetIpError::Protocol(
                    "Symbol metadata name exceeds original capacity".into(),
                ));
            }
            // Owned page/cache vectors and global/page name keys coexist at publication.
            bytes
                .checked_add(6 * size_of::<(String, crate::tag_manager::TagMetadata)>())
                .and_then(|bytes| bytes.checked_add(record.name.len().checked_mul(3)?))
                .ok_or_else(overflow)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn model_work_is_cumulative_atomic_and_separate_from_wire_work() -> Result<()> {
        let limits = SchemaLimits {
            max_bytes: 8,
            max_entries: 2,
            max_exchanges: 1,
        };
        let mut work = Work::default();
        work.admit(limits, 1, 8, 1)?;
        work.admit_model(limits, 4)?;
        assert!(matches!(
            work.admit_model(limits, 5),
            Err(EtherNetIpError::MetadataCapacity {
                resource: "metadata model work bytes",
                ..
            })
        ));
        work.admit_model(limits, 4)?;
        assert!(work.admit_model(limits, usize::MAX).is_err());
        Ok(())
    }

    #[test]
    fn retained_families_share_limits_and_only_cleared_owner_recovers() -> Result<()> {
        let limits = SchemaLimits {
            max_bytes: 8,
            max_entries: 2,
            max_exchanges: 1,
        };
        let mut usage = CacheUsage::default();
        usage.replace(
            limits,
            CacheFamily::Udt,
            Footprint::default(),
            Footprint::new(4, 1),
        )?;
        usage.replace(
            limits,
            CacheFamily::Arrays,
            Footprint::default(),
            Footprint::new(4, 1),
        )?;
        assert!(
            usage
                .replace(
                    limits,
                    CacheFamily::Tags,
                    Footprint::default(),
                    Footprint::new(1, 1)
                )
                .is_err()
        );
        usage.clear(CacheFamily::Tags);
        assert!(
            usage
                .replace(
                    limits,
                    CacheFamily::Tags,
                    Footprint::default(),
                    Footprint::new(1, 1)
                )
                .is_err()
        );
        usage.clear(CacheFamily::Udt);
        usage.replace(
            limits,
            CacheFamily::Tags,
            Footprint::default(),
            Footprint::new(4, 1),
        )?;
        assert!(
            usage
                .replace(
                    limits,
                    CacheFamily::Arrays,
                    Footprint::new(4, 1),
                    Footprint::new(5, 1)
                )
                .is_err()
        );
        usage.replace(
            limits,
            CacheFamily::Arrays,
            Footprint::new(4, 1),
            Footprint::new(4, 1),
        )?;
        Ok(())
    }

    #[test]
    fn failed_admission_is_atomic_and_all_dimensions_are_hard() -> Result<()> {
        let limits = SchemaLimits {
            max_bytes: 8,
            max_entries: 2,
            max_exchanges: 1,
        };
        let mut work = Work::default();
        work.admit(limits, 1, 4, 1)?;
        for (exchanges, bytes, entries) in [(1, 0, 0), (0, 5, 0), (0, 0, 2), (0, usize::MAX, 0)] {
            assert!(matches!(
                work.admit(limits, exchanges, bytes, entries),
                Err(EtherNetIpError::MetadataCapacity { .. })
            ));
        }
        work.admit(limits, 0, 4, 1)?;
        Ok(())
    }
}
