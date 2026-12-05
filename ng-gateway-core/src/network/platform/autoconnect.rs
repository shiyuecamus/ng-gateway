//! Durable, original-domain recovery records for temporary autoconnect suppression.

use super::{settings_data, settings_reply::SettingsReply};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{Buffer, PreparedShared, Shared},
};
use nix::libc;
use serde::{
    de::{DeserializeSeed, Error as DeserializeError, IgnoredAny, SeqAccess, Visitor},
    ser::SerializeSeq,
    Deserialize, Deserializer, Serialize, Serializer,
};
use serde_json::Deserializer as SerdeJsonDeserializer;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::{
    alloc::Layout,
    fmt::{Formatter, Result as FmtResult},
    fs::{self, File, OpenOptions},
    io::{Error as IoError, ErrorKind as StdErrorKind, Read, Result as StdResult, Write},
    mem,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

#[derive(Deserialize)]
struct StoredProfile {
    settings_path: String,
    connection_uuid: Option<String>,
    previous_autoconnect: bool,
    cleanup_bytes: usize,
}

/// Large profile metadata and its reusable receiving capacity share one physical owner.
pub(super) struct PendingProfile {
    pub(super) settings_path: String,
    pub(super) connection_uuid: Option<String>,
    pub(super) previous_autoconnect: bool,
    pub(super) receiving: DataLease,
    pending: AtomicBool,
    _fields: ByteLease,
}

impl PendingProfile {
    pub(super) fn pending(&self) -> bool {
        self.pending.load(Ordering::Acquire)
    }
    pub(super) fn acknowledge(&self) {
        self.pending.store(false, Ordering::Release);
    }
    pub(super) fn retry(&self) {
        self.pending.store(true, Ordering::Release);
    }
}

struct StoredView<'a>(&'a PendingProfile);
impl Serialize for StoredView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Fields<'a> {
            settings_path: &'a str,
            connection_uuid: Option<&'a str>,
            previous_autoconnect: bool,
            cleanup_bytes: usize,
        }
        Fields {
            settings_path: &self.0.settings_path,
            connection_uuid: self.0.connection_uuid.as_deref(),
            previous_autoconnect: self.0.previous_autoconnect,
            cleanup_bytes: self.0.receiving.bytes(),
        }
        .serialize(serializer)
    }
}
struct StoredRows<'a>(&'a [Shared<PendingProfile>]);
impl Serialize for StoredRows<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut sequence =
            serializer.serialize_seq(Some(self.0.iter().filter(|row| row.pending()).count()))?;
        for row in self.0.iter().filter(|row| row.pending()) {
            sequence.serialize_element(&StoredView(row))?;
        }
        sequence.end()
    }
}

struct CountBytes(usize);
impl Write for CountBytes {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        self.0 = self
            .0
            .checked_add(bytes.len())
            .ok_or(StdErrorKind::OutOfMemory)?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}
struct BoundedBytes<'a>(&'a mut Vec<u8>);
impl Write for BoundedBytes<'_> {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        let next = self
            .0
            .len()
            .checked_add(bytes.len())
            .ok_or(StdErrorKind::OutOfMemory)?;
        if next > self.0.capacity() {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}

struct CountRows;
impl<'de> Visitor<'de> for CountRows {
    type Value = usize;
    fn expecting(&self, output: &mut Formatter<'_>) -> FmtResult {
        output.write_str("autoconnect recovery records")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut values: A) -> Result<usize, A::Error> {
        let mut count = 0usize;
        while values.next_element::<IgnoredAny>()?.is_some() {
            count = count
                .checked_add(1)
                .ok_or_else(|| DeserializeError::custom("recovery count overflow"))?;
        }
        Ok(count)
    }
}
struct ReadRows(Vec<StoredProfile>);
impl<'de> DeserializeSeed<'de> for ReadRows {
    type Value = Vec<StoredProfile>;
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct Rows(Vec<StoredProfile>);
        impl<'de> Visitor<'de> for Rows {
            type Value = Vec<StoredProfile>;
            fn expecting(&self, output: &mut Formatter<'_>) -> FmtResult {
                output.write_str("autoconnect recovery records")
            }
            fn visit_seq<A: SeqAccess<'de>>(
                mut self,
                mut values: A,
            ) -> Result<Self::Value, A::Error> {
                while let Some(value) = values.next_element::<StoredProfile>()? {
                    if self.0.len() == self.0.capacity() {
                        return Err(DeserializeError::custom("recovery record capacity changed"));
                    }
                    self.0.push(value);
                }
                Ok(self.0)
            }
        }
        deserializer.deserialize_seq(Rows(self.0))
    }
}

/// All record/control/byte capacity is acquired before the corresponding native changes.
pub(super) struct AutoconnectJournal {
    profiles: Buffer<Shared<PendingProfile>>,
    bytes: Vec<u8>,
    wire_credit: ByteLease,
    loaded: bool,
}

impl AutoconnectJournal {
    pub(super) fn new(original: &ByteBudget) -> Self {
        Self {
            profiles: Buffer::default(),
            bytes: Vec::new(),
            wire_credit: ByteLease::new(original.clone()),
            loaded: false,
        }
    }
    pub(super) fn len(&self) -> usize {
        self.profiles.len()
    }
    pub(super) fn profile(&self, index: usize) -> Shared<PendingProfile> {
        self.profiles[index].clone()
    }
    pub(super) fn has_pending(&self) -> bool {
        self.profiles.iter().any(|profile| profile.pending())
    }

    pub(super) fn retire_completed(&mut self) {
        if !self.has_pending() {
            self.profiles = Buffer::default();
        }
    }

    fn reserve_slot(&mut self) -> StdResult<()> {
        if self.profiles.len() == self.profiles.capacity() {
            let next = self
                .profiles
                .capacity()
                .checked_mul(2)
                .ok_or(StdErrorKind::OutOfMemory)?
                .max(4);
            self.profiles
                .try_grow_capacity(self.wire_credit.budget(), next)?;
        }
        Ok(())
    }

    pub(super) fn add(
        &mut self,
        path: &str,
        uuid: Option<&str>,
        previous: bool,
        settings: SettingsReply,
    ) -> StdResult<()> {
        if self.profiles.iter().any(|profile| {
            profile.pending()
                && match (profile.connection_uuid.as_deref(), uuid) {
                    (Some(left), Some(right)) => left == right,
                    (None, None) => profile.settings_path == path,
                    _ => false,
                }
        }) {
            return Ok(());
        }
        self.reserve_slot()?;
        let original = self.wire_credit.budget().clone();
        let prepared = PreparedShared::try_new(&original)?;
        let mut fields = ByteLease::new(original);
        let settings_path = settings_data::text(&mut fields, path)?;
        let connection_uuid = uuid
            .map(|value| settings_data::text(&mut fields, value))
            .transpose()?;
        let receiving = settings.prepare_autoconnect_cleanup()?;
        let profile = prepared.initialize(PendingProfile {
            settings_path,
            connection_uuid,
            previous_autoconnect: previous,
            receiving,
            pending: AtomicBool::new(true),
            _fields: fields,
        })?;
        self.profiles.try_push_with(move || profile)
    }

    /// Pre-reserve even a later usize capacity increase, so progress writes reuse the same buffer.
    pub(super) fn prepare_write(&mut self) -> StdResult<()> {
        let mut count = CountBytes(0);
        serde_json::to_writer(&mut count, &StoredRows(&self.profiles)).map_err(IoError::other)?;
        let growth = self
            .profiles
            .len()
            .checked_mul(usize::MAX.ilog10() as usize + 1)
            .ok_or(StdErrorKind::OutOfMemory)?;
        let capacity = count
            .0
            .checked_add(growth)
            .ok_or(StdErrorKind::OutOfMemory)?;
        if self.bytes.capacity() >= capacity {
            return Ok(());
        }
        let credit = self
            .wire_credit
            .budget()
            .reserve(capacity)
            .ok_or(StdErrorKind::OutOfMemory)?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(capacity)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        if bytes.capacity() != capacity {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        drop(mem::replace(&mut self.bytes, bytes));
        self.wire_credit = credit;
        Ok(())
    }

    /// Called inside the existing native job; atomic replacement keeps the prior durable intent
    /// until the complete new snapshot and directory entry have reached the filesystem.
    pub(super) fn persist(
        &mut self,
        path: &Path,
        temporary: &Path,
        directory: &Path,
    ) -> StdResult<()> {
        self.bytes.clear();
        serde_json::to_writer(BoundedBytes(&mut self.bytes), &StoredRows(&self.profiles))
            .map_err(IoError::other)?;
        fs::create_dir_all(directory)?;
        match fs::symlink_metadata(temporary) {
            Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {
                fs::remove_file(temporary)?
            }
            Ok(_) => return Err(StdErrorKind::InvalidInput.into()),
            Err(error) if error.kind() == StdErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(temporary)?;
        file.write_all(&self.bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(temporary, path)?;
        File::open(directory)?.sync_all()
    }

    pub(super) fn load(&mut self, path: &Path) -> StdResult<()> {
        if self.loaded {
            return Ok(());
        }
        let mut options = OpenOptions::new();
        options.read(true).custom_flags(libc::O_NONBLOCK);
        let mut file = match options.open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == StdErrorKind::NotFound => {
                self.loaded = true;
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(StdErrorKind::InvalidData.into());
        }
        let len = usize::try_from(metadata.len()).map_err(|_| StdErrorKind::OutOfMemory)?;
        let maximum = len.checked_add(1).ok_or(StdErrorKind::OutOfMemory)?;
        let original = self.wire_credit.budget().clone();
        let _working = original.reserve(maximum).ok_or(StdErrorKind::OutOfMemory)?;
        let mut fields = original
            .reserve(len.checked_mul(2).ok_or(StdErrorKind::OutOfMemory)?)
            .ok_or(StdErrorKind::OutOfMemory)?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(maximum)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        if bytes.capacity() != maximum {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        bytes.resize(maximum, 0);
        let mut read = 0;
        while read < maximum {
            let count = file.read(&mut bytes[read..])?;
            if count == 0 {
                break;
            }
            read += count;
        }
        if read > len {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        let bytes = &bytes[..read];
        let mut decoder = SerdeJsonDeserializer::from_slice(bytes);
        let count = (&mut decoder)
            .deserialize_seq(CountRows)
            .map_err(IoError::other)?;
        decoder.end().map_err(IoError::other)?;
        let _records = original
            .reserve(
                Layout::array::<StoredProfile>(count)
                    .map_err(|_| StdErrorKind::OutOfMemory)?
                    .size(),
            )
            .ok_or(StdErrorKind::OutOfMemory)?;
        let mut rows = Vec::new();
        rows.try_reserve_exact(count)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        if rows.capacity() != count {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        let mut decoder = SerdeJsonDeserializer::from_slice(bytes);
        let rows = ReadRows(rows)
            .deserialize(&mut decoder)
            .map_err(IoError::other)?;
        decoder.end().map_err(IoError::other)?;
        let mut profiles = Buffer::try_with_capacity(&original, rows.len())?;
        for row in rows {
            let prepared = PreparedShared::try_new(&original)?;
            let length = row
                .settings_path
                .capacity()
                .checked_add(row.connection_uuid.as_ref().map_or(0, String::capacity))
                .ok_or(StdErrorKind::OutOfMemory)?;
            let credit = fields.split(length).ok_or(StdErrorKind::OutOfMemory)?;
            let cleanup_bytes = row.cleanup_bytes;
            // Couple the parsed strings to their receipt before another admission may fail.
            let profile = PendingProfile {
                settings_path: row.settings_path,
                connection_uuid: row.connection_uuid,
                previous_autoconnect: row.previous_autoconnect,
                receiving: DataLease::from(ByteLease::new(original.clone())),
                pending: AtomicBool::new(true),
                _fields: credit,
            };
            profile.receiving.grow(cleanup_bytes)?;
            let profile = prepared.initialize(profile)?;
            profiles.try_push_with(move || profile)?;
        }
        self.profiles = profiles;
        self.loaded = true;
        self.prepare_write()
    }
}

#[cfg(test)]
mod native_input_tests {
    use super::*;
    use ::zbus::{message::Body, Message};
    use ng_gateway_domain::error::{network::NetworkAdmissionError, NGError};
    use std::{
        collections::HashMap,
        env,
        error::Error,
        io::{ErrorKind as StdErrorKind, Result as StdResult},
        path::PathBuf,
        process,
        time::{SystemTime, UNIX_EPOCH},
    };
    use zbus::{OwnedVariant, Variant};

    struct TemporaryJournal(PathBuf);
    impl TemporaryJournal {
        fn new() -> Result<Self, Box<dyn Error>> {
            let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
            let path = env::temp_dir().join(format!("ng-autoconnect17-{}-{nonce}", process::id()));
            fs::create_dir(&path)?;
            Ok(Self(path))
        }
        fn persist(&self, journal: &mut AutoconnectJournal) -> StdResult<()> {
            journal.persist(
                &self.0.join("recovery.json"),
                &self.0.join("recovery.tmp"),
                &self.0,
            )
        }
    }
    impl Drop for TemporaryJournal {
        fn drop(&mut self) {
            if let Err(error) = fs::remove_dir_all(&self.0) {
                eprintln!("temporary autoconnect journal cleanup failed: {error}");
            }
        }
    }

    fn body(id: &str, autoconnect: Option<bool>) -> Result<Body, Box<dyn Error>> {
        let mut connection = HashMap::from([
            (
                "type".to_string(),
                OwnedVariant::try_from(Variant::from("802-11-wireless"))?,
            ),
            (
                "uuid".to_string(),
                OwnedVariant::try_from(Variant::from(id))?,
            ),
            (
                "id".to_string(),
                OwnedVariant::try_from(Variant::from("office fixture"))?,
            ),
        ]);
        if let Some(value) = autoconnect {
            connection.insert("autoconnect".to_string(), OwnedVariant::from(value));
        }
        let values = HashMap::from([
            ("connection".to_string(), connection),
            (
                "ipv4".to_string(),
                HashMap::from([
                    (
                        "method".to_string(),
                        OwnedVariant::try_from(Variant::from("manual"))?,
                    ),
                    (
                        "gateway".to_string(),
                        OwnedVariant::try_from(Variant::from("192.0.2.1"))?,
                    ),
                ]),
            ),
        ]);
        Ok(
            Message::signal("/settings", "org.ng_gateway.Settings", "Changed")
                .build(&values)?
                .body(),
        )
    }

    fn add(
        journal: &mut AutoconnectJournal,
        original: &ByteBudget,
        id: &str,
        path: &str,
    ) -> Result<(), Box<dyn Error>> {
        let body = body(id, None)?;
        let settings = SettingsReply::receive(original, &body)?.ok_or("settings absent")?;
        journal.add(path, Some(id), true, settings)?;
        Ok(())
    }

    #[test]
    fn reserved_fresh_cleanup_survives_full_original_pressure_without_stale_replay(
    ) -> Result<(), Box<dyn Error>> {
        let original = ByteBudget::try_new(128 * 1024)?;
        let before = original.used_bytes();
        let mut journal = AutoconnectJournal::new(&original);
        add(&mut journal, &original, "uuid-1", "/connection/1")?;
        journal.prepare_write()?;
        let profile = journal.profile(0);
        let receiving = Shared::map(profile.clone(), |profile| &profile.receiving);
        let fresh = body("uuid-1", Some(false))?;
        let pressure = original
            .reserve(original.limit() - original.used_bytes())
            .ok_or("pressure fixture")?;
        let used = original.used_bytes();
        let mut decoded =
            SettingsReply::receive_reserved(receiving, &fresh)?.ok_or("fresh settings absent")?;
        decoded.set_autoconnect(true)?;
        assert_eq!(
            decoded
                .get("ipv4")
                .and_then(|value| value.get("gateway"))
                .and_then(|value| value.downcast_ref::<&str>().ok()),
            Some("192.0.2.1")
        );
        assert_eq!(
            decoded
                .get("connection")
                .and_then(|value| value.get("autoconnect"))
                .and_then(|value| value.downcast_ref::<bool>().ok()),
            Some(true)
        );
        assert_eq!(original.used_bytes(), used);
        drop(journal);
        drop(profile);
        assert!(original.used_bytes() > before + pressure.bytes());
        assert!(decoded.get("ipv4").is_some());
        drop(decoded);
        assert_eq!(original.used_bytes(), before + pressure.bytes());
        drop(pressure);
        assert_eq!(original.used_bytes(), before);
        Ok(())
    }

    #[test]
    fn larger_fresh_result_refusal_keeps_pending_then_recovers_same_domain(
    ) -> Result<(), Box<dyn Error>> {
        let original = ByteBudget::try_new(256 * 1024)?;
        let mut journal = AutoconnectJournal::new(&original);
        add(&mut journal, &original, "uuid-2", "/connection/2")?;
        journal.prepare_write()?;
        let profile = journal.profile(0);
        let large_id = "x".repeat(16 * 1024);
        let fresh = body(&large_id, Some(false))?;
        let pressure = original
            .reserve(original.limit() - original.used_bytes())
            .ok_or("pressure fixture")?;
        let used = original.used_bytes();
        let receiving = Shared::map(profile.clone(), |profile| &profile.receiving);
        assert!(matches!(
            SettingsReply::receive_reserved(receiving, &fresh),
            Err(NGError::NetworkAdmission(NetworkAdmissionError::Capacity(
                _
            )))
        ));
        assert!(profile.pending());
        assert_eq!(original.used_bytes(), used);
        drop(pressure);
        let receiving = Shared::map(profile.clone(), |profile| &profile.receiving);
        let decoded = SettingsReply::receive_reserved(receiving, &fresh)?
            .ok_or("larger result did not recover")?;
        assert!(decoded.get("connection").is_some());
        assert!(profile.pending());
        Ok(())
    }

    #[test]
    fn durable_partial_progress_reloads_only_unacknowledged_profiles() -> Result<(), Box<dyn Error>>
    {
        let temp = TemporaryJournal::new()?;
        let original = ByteBudget::try_new(256 * 1024)?;
        let before = original.used_bytes();
        let mut journal = AutoconnectJournal::new(&original);
        add(&mut journal, &original, "uuid-1", "/connection/1")?;
        add(&mut journal, &original, "uuid-2", "/connection/2")?;
        journal.prepare_write()?;
        temp.persist(&mut journal)?;
        journal.profile(0).acknowledge();
        temp.persist(&mut journal)?;
        drop(journal);
        assert_eq!(original.used_bytes(), before);
        let mut restored = AutoconnectJournal::new(&original);
        restored.load(&temp.0.join("recovery.json"))?;
        assert_eq!(restored.len(), 1);
        assert_eq!(
            restored.profile(0).connection_uuid.as_deref(),
            Some("uuid-2")
        );
        assert!(restored.has_pending());
        restored.profile(0).acknowledge();
        temp.persist(&mut restored)?;
        restored.retire_completed();
        assert!(!restored.has_pending());
        drop(restored);
        assert_eq!(fs::read(temp.0.join("recovery.json"))?, b"[]");
        assert_eq!(original.used_bytes(), before);
        Ok(())
    }

    #[test]
    fn prepared_progress_snapshot_needs_no_new_data_admission_under_pressure(
    ) -> Result<(), Box<dyn Error>> {
        let temp = TemporaryJournal::new()?;
        let original = ByteBudget::try_new(256 * 1024)?;
        let mut journal = AutoconnectJournal::new(&original);
        add(&mut journal, &original, "uuid-1", "/connection/1")?;
        journal.prepare_write()?;
        temp.persist(&mut journal)?;
        let pressure = original
            .reserve(original.limit() - original.used_bytes())
            .ok_or("pressure fixture")?;
        let used = original.used_bytes();
        journal.profile(0).acknowledge();
        temp.persist(&mut journal)?;
        assert_eq!(original.used_bytes(), used);
        assert_eq!(fs::read(temp.0.join("recovery.json"))?, b"[]");
        drop(pressure);
        Ok(())
    }

    #[test]
    fn failed_progress_write_preserves_previous_durable_intent_and_retry_record(
    ) -> Result<(), Box<dyn Error>> {
        let temp = TemporaryJournal::new()?;
        let original = ByteBudget::try_new(256 * 1024)?;
        let mut journal = AutoconnectJournal::new(&original);
        add(&mut journal, &original, "uuid-1", "/connection/1")?;
        journal.prepare_write()?;
        temp.persist(&mut journal)?;
        let before = fs::read(temp.0.join("recovery.json"))?;
        let profile = journal.profile(0);
        profile.acknowledge();
        let refused = journal.persist(&temp.0.join("recovery.json"), &temp.0, &temp.0);
        assert!(refused.is_err());
        profile.retry();
        assert!(profile.pending());
        assert_eq!(fs::read(temp.0.join("recovery.json"))?, before);
        Ok(())
    }

    #[test]
    fn invalid_and_refused_cold_load_publish_no_partial_records() -> Result<(), Box<dyn Error>> {
        let temp = TemporaryJournal::new()?;
        let path = temp.0.join("recovery.json");
        let original = ByteBudget::try_new(256 * 1024)?;
        let mut prepared = AutoconnectJournal::new(&original);
        add(&mut prepared, &original, "uuid-1", "/connection/1")?;
        prepared.prepare_write()?;
        temp.persist(&mut prepared)?;
        drop(prepared);
        let before = original.used_bytes();
        let mut restored = AutoconnectJournal::new(&original);
        let pressure = original
            .reserve(original.limit() - before)
            .ok_or("pressure fixture")?;
        let used = original.used_bytes();
        assert!(restored.load(&path).is_err());
        assert_eq!(restored.len(), 0);
        assert_eq!(original.used_bytes(), used);
        drop(pressure);
        fs::write(&path, b"[{broken")?;
        assert!(restored.load(&path).is_err());
        assert_eq!(restored.len(), 0);
        assert_eq!(original.used_bytes(), before);
        Ok(())
    }

    #[test]
    fn cold_load_cleanup_growth_refusal_retires_parsed_records_and_credit_together(
    ) -> Result<(), Box<dyn Error>> {
        let temp = TemporaryJournal::new()?;
        let path = temp.0.join("recovery.json");
        let original = ByteBudget::try_new(64 * 1024)?;
        let before = original.used_bytes();
        let value = serde_json::json!([{
            "settings_path": "/connection/1", "connection_uuid": "uuid-1",
            "previous_autoconnect": true, "cleanup_bytes": original.limit(),
        }]);
        fs::write(&path, serde_json::to_vec(&value)?)?;
        let mut restored = AutoconnectJournal::new(&original);
        let error = restored
            .load(&path)
            .err()
            .ok_or("oversized cleanup receiving was published")?;
        assert_eq!(error.kind(), StdErrorKind::OutOfMemory);
        assert_eq!(restored.len(), 0);
        assert!(!restored.loaded);
        assert_eq!(original.used_bytes(), before);
        Ok(())
    }
}
